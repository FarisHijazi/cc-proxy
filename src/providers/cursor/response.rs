use std::collections::{BTreeSet, HashMap};

use crate::anthropic::schema::MessagesRequest;
use crate::providers::cursor::client::{
    CursorUpstreamResponse, decode_frame_payload, decode_upstream_frames,
};
use crate::providers::cursor::connect::{ConnectEndError, FLAG_END, parse_connect_error};
use crate::providers::cursor::proto::AgentServerMessage;
use crate::providers::cursor::request::{KnownFile, known_files};
use crate::providers::cursor::tool_bridge::advertised_tool_names;

/// A decoded event from the Cursor upstream response stream.
#[derive(Debug, Clone)]
pub enum CursorStreamEvent {
    Session {
        session_id: String,
    },
    ThinkingDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    /// A call the model made to one of Cursor's own tools, as the Claude Code
    /// tool that does the same thing.
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    /// Cursor's edit tool sends a snippet, not the file: its server reads the file,
    /// applies the snippet, and writes the result. `new_text` is that write, when the
    /// proxy could answer the read; `RequestTools::resolve` turns this into a Claude Code tool.
    NativeEdit {
        call_id: String,
        path: String,
        new_text: Option<String>,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    },
    End,
}

#[derive(Debug, Clone)]
pub enum CursorDecodeError {
    ConnectEnd(ConnectEndError),
    Decode(String),
}

impl CursorDecodeError {
    pub fn status(&self) -> Option<u16> {
        match self {
            CursorDecodeError::ConnectEnd(err) => Some(err.status),
            CursorDecodeError::Decode(_) => None,
        }
    }
}

impl std::fmt::Display for CursorDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CursorDecodeError::ConnectEnd(err) => write!(f, "{err}"),
            CursorDecodeError::Decode(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for CursorDecodeError {}

/// Decode upstream response bytes into a sequence of CursorStreamEvents.
///
/// Returns both the events and the final usage for the response, since the
/// upstream may send multiple update frames.
pub fn decode_upstream_response(body: &[u8]) -> Result<Vec<CursorStreamEvent>, CursorDecodeError> {
    let frames =
        decode_upstream_frames(body).map_err(|e| CursorDecodeError::Decode(e.to_string()))?;
    let mut events = Vec::new();
    let mut writes = HashMap::new();

    for frame in &frames {
        if frame.flags & FLAG_END != 0 {
            // Check for Connect error in end frame
            if !frame.payload.is_empty()
                && let Some(err) = parse_connect_error(&frame.payload)
            {
                return Err(CursorDecodeError::ConnectEnd(err));
            }
            events.push(CursorStreamEvent::End);
            continue;
        }

        let decompressed;
        let payload = if frame.flags & crate::providers::cursor::connect::FLAG_GZIP != 0 {
            decompressed = crate::providers::cursor::connect::decode_gzip_frame(&frame.payload)
                .map_err(|error| CursorDecodeError::Decode(format!("gzip decompress: {error}")))?;
            &decompressed[..]
        } else {
            &frame.payload[..]
        };
        if let Some((call_id, NativeExec::Write { text, .. })) = native_exec(payload) {
            writes.insert(call_id, text);
            continue;
        }
        if events_from_current_payload(payload, &mut events) {
            continue;
        }

        let msg = match decode_frame_payload(frame) {
            Ok(message) => message,
            Err(_) => continue,
        };

        events_from_message(&msg, &mut events);
    }

    drop_follow_ups(&mut events);
    for event in &mut events {
        if let CursorStreamEvent::NativeEdit {
            call_id, new_text, ..
        } = event
        {
            *new_text = writes.remove(call_id);
        }
    }
    Ok(events)
}

static FOLLOW_UPS: once_cell::sync::Lazy<regex_lite::Regex> = once_cell::sync::Lazy::new(|| {
    regex_lite::Regex::new(
        r"\s*\n\s*\n(?:\*\*)?Follow-ups?:[^\n]*(?:\n\s*(?:\d+[.)]|[-*•])[^\n]*)*\s*$",
    )
    .expect("follow-ups regex")
});

/// Cursor's agent prompt has the model close with a "Follow-ups:" line of next steps for its
/// own UI; it arrives as ordinary text deltas, so the trailing block is cut from the text.
fn drop_follow_ups(events: &mut Vec<CursorStreamEvent>) {
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            CursorStreamEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let Some(found) = FOLLOW_UPS.find(&text) else {
        return;
    };
    let mut keep = found.start();
    events.retain_mut(|event| {
        let CursorStreamEvent::TextDelta { text } = event else {
            return true;
        };
        let len = text.len();
        text.truncate(keep.min(len));
        keep = keep.saturating_sub(len);
        !text.is_empty()
    });
}

/// Build an accumulated Anthropic response JSON from upstream bytes for
/// non-streaming mode.
pub fn decode_cursor_upstream(
    upstream: &CursorUpstreamResponse,
    message_id: &str,
    model: &str,
    tools: &RequestTools,
) -> Result<serde_json::Value, CursorDecodeError> {
    let events = tools.resolve(decode_upstream_response(&upstream.body)?);

    let mut text_content = String::new();
    let mut tool_uses = Vec::new();
    let mut final_input_tokens: u64 = 0;
    let mut final_output_tokens: u64 = 0;

    for event in &events {
        match event {
            CursorStreamEvent::TextDelta { text } => text_content.push_str(text),
            CursorStreamEvent::ToolUse { id, name, input } => tool_uses.push(
                serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input}),
            ),
            CursorStreamEvent::Usage {
                input_tokens,
                output_tokens,
                ..
            } => {
                final_input_tokens = *input_tokens;
                final_output_tokens = *output_tokens;
            }
            CursorStreamEvent::End => break,
            _ => {}
        }
    }

    let input_tokens = final_input_tokens.max(estimate_input_tokens(&text_content));
    let stop_reason = if tool_uses.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    let mut content = Vec::new();
    if !text_content.is_empty() || tool_uses.is_empty() {
        content.push(serde_json::json!({"type": "text", "text": text_content}));
    }
    content.extend(tool_uses);

    Ok(serde_json::json!({
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "content": content,
        "model": model,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": final_output_tokens,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0
        }
    }))
}

fn estimate_input_tokens(_content: &str) -> u64 {
    // Rough upper bound: 4 chars per token for input estimation
    (_content.len() / 4) as u64
}

struct ProtoField<'a> {
    number: u64,
    wire_type: u8,
    data: &'a [u8],
    value: u64,
}

fn read_varint(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    let mut shift = 0;
    for (index, byte) in bytes.iter().copied().enumerate() {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[index + 1..]));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn proto_fields(mut bytes: &[u8]) -> impl Iterator<Item = ProtoField<'_>> {
    std::iter::from_fn(move || {
        let (tag, rest) = read_varint(bytes)?;
        bytes = rest;
        let number = tag >> 3;
        let wire_type = (tag & 7) as u8;
        match wire_type {
            0 => {
                let (value, rest) = read_varint(bytes)?;
                bytes = rest;
                Some(ProtoField {
                    number,
                    wire_type,
                    data: &[],
                    value,
                })
            }
            1 if bytes.len() >= 8 => {
                bytes = &bytes[8..];
                Some(ProtoField {
                    number,
                    wire_type,
                    data: &[],
                    value: 0,
                })
            }
            2 => {
                let (length, rest) = read_varint(bytes)?;
                let length = usize::try_from(length).ok()?;
                if rest.len() < length {
                    return None;
                }
                let data = &rest[..length];
                bytes = &rest[length..];
                Some(ProtoField {
                    number,
                    wire_type,
                    data,
                    value: 0,
                })
            }
            5 if bytes.len() >= 4 => {
                bytes = &bytes[4..];
                Some(ProtoField {
                    number,
                    wire_type,
                    data: &[],
                    value: 0,
                })
            }
            _ => None,
        }
    })
}

fn nested_text(payload: &[u8], update_type: u64) -> Option<String> {
    let interaction =
        proto_fields(payload).find(|field| field.number == 1 && field.wire_type == 2)?;
    let update = proto_fields(interaction.data)
        .find(|field| field.number == update_type && field.wire_type == 2)?;
    let text = proto_fields(update.data).find(|field| field.number == 1 && field.wire_type == 2)?;
    let text = std::str::from_utf8(text.data).ok()?;
    (!text.is_empty()).then(|| text.to_string())
}

fn current_usage(payload: &[u8]) -> Option<(u64, u64, u64, u64)> {
    let interaction =
        proto_fields(payload).find(|field| field.number == 1 && field.wire_type == 2)?;
    let ended =
        proto_fields(interaction.data).find(|field| field.number == 14 && field.wire_type == 2)?;
    let mut usage = [0; 4];
    for field in proto_fields(ended.data) {
        if field.wire_type == 0 && (1..=4).contains(&field.number) {
            usage[field.number as usize - 1] = field.value;
        }
    }
    Some((usage[0], usage[1], usage[2], usage[3]))
}

pub(crate) fn message_field(bytes: &[u8], number: u64) -> Option<&[u8]> {
    proto_fields(bytes)
        .find(|field| field.number == number && field.wire_type == 2)
        .map(|field| field.data)
}

fn string_field(bytes: &[u8], number: u64) -> Option<&str> {
    std::str::from_utf8(message_field(bytes, number)?).ok()
}

pub(crate) fn varint_field(bytes: &[u8], number: u64) -> Option<u64> {
    proto_fields(bytes)
        .find(|field| field.number == number && field.wire_type == 0)
        .map(|field| field.value)
}

/// `interaction_update.tool_call_started` (field 2) is the model's own call,
/// before Cursor splits it into the exec steps its client would run.
/// Its `ToolCall` holds one variant, each wrapping its args in field 1.
fn tool_call_started(payload: &[u8]) -> Option<CursorStreamEvent> {
    let started = message_field(message_field(payload, 1)?, 2)?;
    let tool_call = message_field(started, 2)?;
    let variant = proto_fields(tool_call).find(|field| field.wire_type == 2)?;
    let args = message_field(variant.data, 1).unwrap_or_default();
    if variant.number == 12
        && let Some(path) = string_field(args, 1)
    {
        return Some(CursorStreamEvent::NativeEdit {
            call_id: string_field(started, 1).unwrap_or_default().to_string(),
            path: path.to_string(),
            new_text: None,
        });
    }
    Some(match native_tool_input(variant.number, args) {
        Some((name, input)) => tool_use(name, input),
        None => text_note(format!(
            "its native tool #{} has no Claude Code equivalent here",
            variant.number
        )),
    })
}

fn tool_use(name: &str, input: serde_json::Value) -> CursorStreamEvent {
    CursorStreamEvent::ToolUse {
        id: format!("toolu_{}", uuid::Uuid::new_v4().simple()),
        name: name.to_string(),
        input,
    }
}

fn text_note(note: String) -> CursorStreamEvent {
    CursorStreamEvent::TextDelta {
        text: format!("\n[cursor: {note}]\n"),
    }
}

/// Cursor's `agent.v1.ToolCall` variants (field numbers from the cursor-agent bundle's
/// descriptors, arg shapes captured live) as the Claude Code tool that does the same.
fn native_tool_input(variant: u64, args: &[u8]) -> Option<(&'static str, serde_json::Value)> {
    let text = |number| string_field(args, number).filter(|value| !value.is_empty());
    let count = |number| varint_field(args, number).filter(|value| *value > 0);
    let flag = |number| {
        varint_field(args, number)
            .filter(|value| *value != 0)
            .map(|_| true)
    };
    let mut input = serde_json::Map::new();
    let name = match variant {
        1 => {
            input.insert("command".into(), text(1)?.into());
            "Bash"
        }
        3 => {
            input.insert(
                "command".into(),
                format!("rm -- {}", shell_quote(text(1)?)).into(),
            );
            "Bash"
        }
        4 => {
            input.insert("pattern".into(), recursive_glob(text(2)?).into());
            put(&mut input, "path", text(1));
            "Glob"
        }
        5 => {
            input.insert("pattern".into(), text(1)?.into());
            put(&mut input, "path", text(2));
            put(&mut input, "glob", text(3));
            put(&mut input, "output_mode", text(4));
            put(&mut input, "-B", count(5));
            put(&mut input, "-A", count(6));
            put(&mut input, "-C", count(7));
            put(&mut input, "-i", flag(8));
            put(&mut input, "type", text(9));
            put(&mut input, "head_limit", count(10));
            put(&mut input, "multiline", flag(11));
            put(&mut input, "offset", count(16));
            "Grep"
        }
        // Always the whole file: once its text is in the history, `run_agent` answers
        // the next native read of it in the stream (any range), which ends the re-read loop.
        8 => {
            input.insert("file_path".into(), text(1)?.into());
            "Read"
        }
        13 => {
            input.insert(
                "command".into(),
                format!("ls -la -- {}", shell_quote(text(1)?)).into(),
            );
            "Bash"
        }
        _ => return None,
    };
    Some((name, input.into()))
}

fn put(
    input: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: Option<impl Into<serde_json::Value>>,
) {
    if let Some(value) = value {
        input.insert(key.into(), value.into());
    }
}

fn grep_command(input: &serde_json::Value) -> String {
    let mode = input["output_mode"]
        .as_str()
        .unwrap_or("files_with_matches");
    let mut command = format!(
        "rg --hidden {}",
        match mode {
            "content" => "-n",
            "count" => "-c",
            _ => "-l",
        }
    );
    for (key, flag) in [("-i", "-i"), ("multiline", "-U")] {
        if input[key].as_bool() == Some(true) {
            command.push_str(&format!(" {flag}"));
        }
    }
    for (key, flag) in [("glob", "-g"), ("type", "--type")] {
        if let Some(value) = input[key].as_str() {
            command.push_str(&format!(" {flag} {}", shell_quote(value)));
        }
    }
    for key in ["-A", "-B", "-C"] {
        if let Some(value) = input[key].as_u64() {
            command.push_str(&format!(" {key} {value}"));
        }
    }
    command.push_str(&format!(
        " -- {} {}",
        shell_quote(input["pattern"].as_str().unwrap_or_default()),
        shell_quote(input["path"].as_str().unwrap_or("."))
    ));
    let offset = input["offset"].as_u64().unwrap_or(0);
    let limit = input["head_limit"].as_u64().unwrap_or(0);
    if offset > 0 || limit > 0 {
        let end = if limit == 0 {
            "$".to_string()
        } else {
            offset.saturating_add(limit).to_string()
        };
        command = format!(
            "set -o pipefail; {command} | sed -n '{},{end}p'",
            offset.saturating_add(1)
        );
    }
    command
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Cursor's server runs a glob as a ripgrep glob with `**/` in front (`*.md` became
/// `**/*.md` in the capture); Claude Code's Glob anchors a bare `*.md` at the root.
fn recursive_glob(pattern: &str) -> String {
    if pattern.starts_with("**/") || pattern.starts_with('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    }
}

/// The call id of an edit tool's `tool_call_started`.
fn edit_call_id(payload: &[u8]) -> Option<String> {
    let started = message_field(message_field(payload, 1)?, 2)?;
    message_field(message_field(started, 2)?, 12)?;
    Some(string_field(started, 1)?.to_string())
}

/// The exec steps of Cursor's own tools that the proxy answers or watches for:
/// file reads, and the write that ends an edit call.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeExec {
    Read {
        exec_id: u64,
        path: String,
        /// The read Cursor's server makes before applying an edit snippet.
        for_edit: bool,
        /// `read_args` offset (4, 1-based line) and limit (5).
        offset: u64,
        limit: u64,
    },
    Write {
        call_id: String,
        text: String,
    },
}

/// `exec_server_message` (field 2): `read_args` (7) carries path and tool call id
/// in fields 1 and 2, `write_args` (3) carries path, file text and tool call id in 1-3.
fn native_exec(payload: &[u8]) -> Option<(String, NativeExec)> {
    let exec = message_field(payload, 2)?;
    if let Some(read) = message_field(exec, 7) {
        return Some((
            string_field(read, 2)?.to_string(),
            NativeExec::Read {
                exec_id: varint_field(exec, 1)?,
                path: string_field(read, 1)?.to_string(),
                for_edit: false,
                offset: varint_field(read, 4).unwrap_or(0),
                limit: varint_field(read, 5).unwrap_or(0),
            },
        ));
    }
    let write = message_field(exec, 3)?;
    let call_id = string_field(write, 3)?.to_string();
    let text = string_field(write, 2).unwrap_or_default().to_string();
    Some((call_id.clone(), NativeExec::Write { call_id, text }))
}

/// The ids of every `exec_server_message` in `body` except `request_context_args` (10),
/// which `build_run_frames` answers up front.
pub fn exec_ids(body: &[u8]) -> Vec<u64> {
    let Ok(frames) = decode_upstream_frames(body) else {
        return Vec::new();
    };
    frames
        .iter()
        .filter(|frame| frame.flags & FLAG_END == 0)
        .filter_map(|frame| {
            let payload = if frame.flags & crate::providers::cursor::connect::FLAG_GZIP != 0 {
                crate::providers::cursor::connect::decode_gzip_frame(&frame.payload).ok()?
            } else {
                frame.payload.to_vec()
            };
            let exec = message_field(&payload, 2)?;
            message_field(exec, 10)
                .is_none()
                .then(|| varint_field(exec, 1).unwrap_or(0))
        })
        .collect()
}

/// The native exec steps in `body`, in order. Only an edit call's write is kept:
/// a plain write is Cursor's Write-equivalent, mapped from its `tool_call_started`.
pub fn native_execs(body: &[u8]) -> Vec<NativeExec> {
    let Ok(frames) = decode_upstream_frames(body) else {
        return Vec::new();
    };
    let mut edits = BTreeSet::new();
    let mut execs = Vec::new();
    for frame in frames.iter().filter(|frame| frame.flags & FLAG_END == 0) {
        let payload = if frame.flags & crate::providers::cursor::connect::FLAG_GZIP != 0 {
            match crate::providers::cursor::connect::decode_gzip_frame(&frame.payload) {
                Ok(payload) => payload,
                Err(_) => continue,
            }
        } else {
            frame.payload.to_vec()
        };
        if let Some(call_id) = edit_call_id(&payload) {
            edits.insert(call_id);
            continue;
        }
        match native_exec(&payload) {
            Some((
                call_id,
                NativeExec::Read {
                    exec_id,
                    path,
                    offset,
                    limit,
                    ..
                },
            )) => execs.push(NativeExec::Read {
                exec_id,
                path,
                for_edit: edits.contains(&call_id),
                offset,
                limit,
            }),
            Some((call_id, write)) if edits.contains(&call_id) => execs.push(write),
            _ => {}
        }
    }
    execs
}

/// What the request lets a native call become: only tools it advertises, and the
/// file texts its history holds for answering an edit's read.
#[derive(Debug, Default)]
pub struct RequestTools {
    pub allowed: Option<BTreeSet<String>>,
    pub files: HashMap<String, KnownFile>,
}

impl RequestTools {
    pub fn of(body: &MessagesRequest) -> Self {
        Self {
            allowed: advertised_tool_names(body),
            files: known_files(body),
        }
    }

    /// Whether `run_agent` answers a native read of `path` in the stream: from the
    /// caller's own earlier Read of it, or with an error when Read is not advertised.
    pub fn answers_read(&self, path: &str) -> bool {
        !self.can("Read") || matches!(self.files.get(path), Some(KnownFile::Content(_)))
    }

    pub fn can(&self, name: &str) -> bool {
        self.allowed
            .as_ref()
            .is_some_and(|names| names.contains(name))
    }

    /// A call to a tool the request does not advertise becomes visible text: a
    /// `tool_use` the client cannot run would end the turn with nothing.
    pub fn resolve(&self, events: Vec<CursorStreamEvent>) -> Vec<CursorStreamEvent> {
        events
            .into_iter()
            .flat_map(|event| match event {
                // `run_agent` answered it in the stream, as the real client would.
                CursorStreamEvent::ToolUse {
                    ref name,
                    ref input,
                    ..
                } if name == "Read"
                    && self.answers_read(input["file_path"].as_str().unwrap_or_default()) =>
                {
                    vec![]
                }
                CursorStreamEvent::ToolUse { ref name, ref input, .. }
                    if name == "Glob" && !self.can(name) && self.can("Bash") => {
                    let pattern = input["pattern"].as_str().unwrap_or("**/*");
                    let path = input["path"].as_str().unwrap_or(".");
                    vec![tool_use("Bash", serde_json::json!({
                        "command": format!("rg --files --hidden -g {} -- {}", shell_quote(pattern), shell_quote(path))
                    }))]
                }
                CursorStreamEvent::ToolUse { ref name, ref input, .. }
                    if name == "Grep" && !self.can(name) && self.can("Bash") => {
                    vec![tool_use("Bash", serde_json::json!({"command": grep_command(input)}))]
                }
                CursorStreamEvent::ToolUse { ref name, .. } if !self.can(name) => vec![text_note(
                    format!("its {name} call has no tool in this request"),
                )],
                CursorStreamEvent::NativeEdit { path, new_text, .. } => {
                    self.edit(path, new_text)
                }
                other => vec![other],
            })
            .collect()
    }

    /// No file text yet: Read it, so the next turn can answer Cursor's read. With
    /// the text: the change Cursor's server made, as one Edit (or a Write for a new file).
    fn edit(&self, path: String, new_text: Option<String>) -> Vec<CursorStreamEvent> {
        match (self.files.get(&path), new_text) {
            // Without the note the model sees its edit answered by a plain Read and decides it
            // did not save (composer-2.5 then gave up, 2026-12-10).
            (None, None) if self.can("Read") => vec![
                text_note(format!(
                    "reading {path} so its edit can be applied; the edit was not applied yet, send it again"
                )),
                tool_use("Read", serde_json::json!({ "file_path": path })),
            ],
            (Some(KnownFile::Content(old)), Some(new)) if self.can("Edit") && !old.is_empty() => {
                vec![match edit_input(&path, old, &new) {
                    Some(input) => tool_use("Edit", input),
                    None => text_note(format!("its edit left {path} unchanged")),
                }]
            }
            (Some(KnownFile::Missing | KnownFile::Content(_)), Some(new)) if self.can("Write") => {
                vec![tool_use(
                    "Write",
                    serde_json::json!({ "file_path": path, "content": new }),
                )]
            }
            _ => vec![text_note(format!(
                "its edit of {path} could not be applied here"
            ))],
        }
    }
}

fn occurrences(text: &str, needle: &str) -> usize {
    (0..=text.len().saturating_sub(needle.len()))
        .filter(|&at| text.is_char_boundary(at) && text[at..].starts_with(needle))
        .count()
}

/// The changed lines with as much surrounding context as makes `old_string` unique.
fn edit_input(path: &str, old: &str, new: &str) -> Option<serde_json::Value> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let room = old_lines.len().min(new_lines.len()) - prefix;
    let suffix = old_lines
        .iter()
        .rev()
        .zip(new_lines.iter().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    if prefix == old_lines.len() && prefix == new_lines.len() {
        return None;
    }
    let (mut start, mut old_end, mut new_end) =
        (prefix, old_lines.len() - suffix, new_lines.len() - suffix);
    loop {
        let old_string = old_lines[start..old_end].join("\n");
        let whole = start == 0 && old_end == old_lines.len();
        // Both sides need a line: replacing a deleted line with "" would leave its newline behind.
        if !old_string.is_empty()
            && (new_end > start || whole)
            && occurrences(old, &old_string) == 1
        {
            return Some(serde_json::json!({
                "file_path": path,
                "old_string": old_string,
                "new_string": new_lines[start..new_end].join("\n"),
                "replace_all": false,
            }));
        }
        if start == 0 && old_end == old_lines.len() {
            return None;
        }
        start = start.saturating_sub(1);
        if old_end < old_lines.len() {
            old_end += 1;
            new_end += 1;
        }
    }
}

fn events_from_current_payload(payload: &[u8], events: &mut Vec<CursorStreamEvent>) -> bool {
    if let Some(tool_use) = tool_call_started(payload) {
        events.push(tool_use);
        return true;
    }
    let mut decoded = false;
    if let Some(text) = nested_text(payload, 4) {
        events.push(CursorStreamEvent::ThinkingDelta { text });
        decoded = true;
    }
    if let Some(text) = nested_text(payload, 1) {
        events.push(CursorStreamEvent::TextDelta { text });
        decoded = true;
    }
    if let Some((input_tokens, output_tokens, cache_read_tokens, cache_write_tokens)) =
        current_usage(payload)
    {
        events.push(CursorStreamEvent::Usage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
        });
        events.push(CursorStreamEvent::End);
        decoded = true;
    }
    decoded
}

fn events_from_message(msg: &AgentServerMessage, events: &mut Vec<CursorStreamEvent>) {
    // Check for exec_server_message with session info
    if let Some(ref exec) = msg.exec_server_message
        && let Some(ref session_id) = exec.notes_session_id
        && !session_id.is_empty()
    {
        events.push(CursorStreamEvent::Session {
            session_id: session_id.clone(),
        });
    }

    if let Some(ref update) = msg.interaction_update {
        // Thinking delta
        if let Some(ref td) = update.thinking_delta
            && !td.text.is_empty()
        {
            events.push(CursorStreamEvent::ThinkingDelta {
                text: td.text.clone(),
            });
        }

        // Text delta
        if let Some(ref td) = update.text_delta
            && !td.text.is_empty()
        {
            events.push(CursorStreamEvent::TextDelta {
                text: td.text.clone(),
            });
        }

        // Turn ended (usage + end)
        if let Some(ref te) = update.turn_ended {
            events.push(CursorStreamEvent::Usage {
                input_tokens: te.input_tokens,
                output_tokens: te.output_tokens,
                cache_read_tokens: te.cache_read_tokens,
                cache_write_tokens: te.cache_write_tokens,
            });
            events.push(CursorStreamEvent::End);
        }
    }
}

/// Extract an estimate of input tokens from a MessagesRequest for usage
/// reporting. This is a rough heuristic based on JSON string length.
pub fn estimate_request_input_tokens(req: &MessagesRequest) -> u64 {
    let prompt = super::request::render_cursor_prompt(req).unwrap_or_default();
    (prompt.len() / 4).max(1) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::cursor::connect::encode_connect_frame;
    use crate::providers::cursor::proto::*;
    use crate::providers::cursor::test_frames;
    use prost::Message;

    fn text_after_follow_ups_cut(chunks: &[&str]) -> String {
        let mut events: Vec<_> = chunks
            .iter()
            .map(|text| CursorStreamEvent::TextDelta {
                text: text.to_string(),
            })
            .collect();
        drop_follow_ups(&mut events);
        events
            .iter()
            .map(|event| match event {
                CursorStreamEvent::TextDelta { text } => text.as_str(),
                _ => "",
            })
            .collect()
    }

    #[test]
    fn follow_ups_tail_is_cut_from_the_text() {
        assert_eq!(
            text_after_follow_ups_cut(&["hi", "\n\n**", "Follow", "-ups:**", " a · b"]),
            "hi"
        );
        assert_eq!(
            text_after_follow_ups_cut(&["hi\n\nFollow-up:\n1. Ask\n2. Explore a file\n"]),
            "hi"
        );
        let kept = "Follow-ups:\n- ship it\n\nThat is all.";
        assert_eq!(text_after_follow_ups_cut(&[kept]), kept);
    }

    #[test]
    fn decodes_text_and_usage_events() {
        let mut body = Vec::new();
        body.extend_from_slice(&test_frames::text_frame("Hello"));
        body.extend_from_slice(&test_frames::text_frame(" world"));
        body.extend_from_slice(&test_frames::usage_frame(10, 5));
        body.extend_from_slice(&test_frames::end_frame());

        let events = decode_upstream_response(&body).unwrap();
        assert_eq!(events.len(), 5);
        assert!(matches!(events[0], CursorStreamEvent::TextDelta { .. }));
        assert!(matches!(events[1], CursorStreamEvent::TextDelta { .. }));
        assert!(matches!(events[2], CursorStreamEvent::Usage { .. }));
        assert!(matches!(events[3], CursorStreamEvent::End));
        assert!(matches!(events[4], CursorStreamEvent::End));
    }

    #[test]
    fn decodes_thinking_delta() {
        let body = test_frames::thinking_frame("thinking...");

        let events = decode_upstream_response(&body).unwrap();
        assert_eq!(events.len(), 1);
        if let CursorStreamEvent::ThinkingDelta { text } = &events[0] {
            assert_eq!(text, "thinking...");
        } else {
            panic!("expected ThinkingDelta");
        }
    }

    #[test]
    fn decodes_session_event() {
        let msg = AgentServerMessage {
            interaction_update: None,
            exec_server_message: Some(ExecServerMessage {
                notes_session_id: Some("session-123".to_string()),
            }),
        };
        let mut payload = Vec::new();
        msg.encode(&mut payload).unwrap();
        let body = encode_connect_frame(&payload, 0).to_vec();

        let events = decode_upstream_response(&body).unwrap();
        assert_eq!(events.len(), 1);
        if let CursorStreamEvent::Session { session_id } = &events[0] {
            assert_eq!(session_id, "session-123");
        } else {
            panic!("expected Session");
        }
    }

    #[test]
    fn accumulate_response_produces_anthropic_json() {
        let mut body = Vec::new();
        body.extend_from_slice(&test_frames::text_frame("Hello world"));
        body.extend_from_slice(&test_frames::usage_frame(15, 3));
        body.extend_from_slice(&test_frames::end_frame());

        let upstream = CursorUpstreamResponse {
            status: 200,
            body,
            error_detail: None,
        };

        let json = decode_cursor_upstream(
            &upstream,
            "msg_test",
            "cursor-test",
            &RequestTools::default(),
        )
        .unwrap();
        assert_eq!(json["id"], "msg_test");
        assert_eq!(json["content"][0]["text"], "Hello world");
        assert_eq!(json["usage"]["input_tokens"].as_u64(), Some(15));
        assert_eq!(json["usage"]["output_tokens"].as_u64(), Some(3));
        assert_eq!(
            json["usage"]["cache_creation_input_tokens"].as_u64(),
            Some(0)
        );
        assert_eq!(json["usage"]["cache_read_input_tokens"].as_u64(), Some(0));
        assert_eq!(json["stop_reason"], "end_turn");
    }

    #[test]
    fn empty_upstream_produces_empty_response() {
        let upstream = CursorUpstreamResponse {
            status: 200,
            body: Vec::new(),
            error_detail: None,
        };
        let json = decode_cursor_upstream(
            &upstream,
            "msg_empty",
            "cursor-test",
            &RequestTools::default(),
        )
        .unwrap();
        assert_eq!(json["content"][0]["text"], "");
    }

    #[test]
    fn connect_end_frame_with_error_is_rejected() {
        let json_err = serde_json::json!({
            "error": {"code": "resource_exhausted", "message": "quota exceeded"}
        });
        let payload = serde_json::to_vec(&json_err).unwrap();
        let frame = encode_connect_frame(&payload, FLAG_END);
        let result = decode_upstream_response(&frame);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.status(), Some(429));
        assert!(err.to_string().contains("quota exceeded"));
    }

    #[test]
    fn native_tool_call_id_is_not_decoded_as_text() {
        let call_id = "call-00000000-0000-0000-0000-000000000000-composer_call_toy\nfc_toy_0";
        let mut body = test_frames::thinking_frame("The user wants me to run it.");
        body.extend_from_slice(&test_frames::shell_tool_call_started_frame(
            call_id, "echo ok",
        ));

        let events = decode_upstream_response(&body).unwrap();
        let text: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                CursorStreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.is_empty(), "tool call id leaked as text: {text:?}");
    }

    fn tool_uses(events: &[CursorStreamEvent]) -> Vec<(String, serde_json::Value)> {
        events
            .iter()
            .filter_map(|e| match e {
                CursorStreamEvent::ToolUse { id, name, input } => {
                    assert!(id.starts_with("toolu_"), "{id}");
                    Some((name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn native_tool_calls_become_claude_code_tool_uses() {
        use test_frames::{args, tool_call_started_frame as started};
        let mut body = test_frames::shell_tool_call_started_frame("call-a", "echo ok");
        // Arg shapes as captured from cursor-agent on 2026-12-10.
        body.extend(started(
            "c",
            8,
            &args(&[(1, "/w/big.py")], &[(2, 18), (3, 15)]),
        ));
        body.extend(started(
            "c",
            5,
            &args(
                &[(1, r"\bf7\b"), (2, "/w/big.py"), (4, "content")],
                &[(7, 5), (8, 0), (11, 0), (16, 0)],
            ),
        ));
        body.extend(started("c", 4, &args(&[(1, "/w"), (2, "*.md")], &[])));
        body.extend(started("c", 3, &args(&[(1, "/w/it's.tmp"), (2, "c")], &[])));
        body.extend(started("c", 13, &args(&[(1, "/w/sub")], &[])));

        let events = decode_upstream_response(&body).unwrap();
        assert_eq!(
            tool_uses(&events),
            vec![
                ("Bash".into(), serde_json::json!({"command": "echo ok"})),
                ("Read".into(), serde_json::json!({"file_path": "/w/big.py"})),
                (
                    "Grep".into(),
                    serde_json::json!({"pattern": r"\bf7\b", "path": "/w/big.py", "output_mode": "content", "-C": 5})
                ),
                (
                    "Glob".into(),
                    serde_json::json!({"pattern": "**/*.md", "path": "/w"})
                ),
                (
                    "Bash".into(),
                    serde_json::json!({"command": r"rm -- '/w/it'\''s.tmp'"})
                ),
                (
                    "Bash".into(),
                    serde_json::json!({"command": "ls -la -- '/w/sub'"})
                ),
            ]
        );
    }

    fn edit_body(write: bool) -> Vec<u8> {
        let mut body =
            test_frames::edit_tool_call_started_frame("e1", "/w/a.py", "def b():\n    return 2");
        body.extend(test_frames::read_exec_frame(3, "e1", "/w/a.py"));
        if write {
            body.extend(test_frames::write_exec_frame(
                4,
                "e1",
                "/w/a.py",
                "def a():\n    return 1\n\ndef b():\n    return 2\n",
            ));
        }
        body
    }

    fn tools(names: &[&str], files: &[(&str, KnownFile)]) -> RequestTools {
        RequestTools {
            allowed: Some(names.iter().map(|name| name.to_string()).collect()),
            files: files
                .iter()
                .map(|(path, known)| (path.to_string(), known.clone()))
                .collect(),
        }
    }

    #[test]
    fn edit_reads_first_then_becomes_one_edit_of_what_cursor_wrote() {
        let all = ["Read", "Edit", "Write"];
        let resolve = |tools: RequestTools, write| {
            tools.resolve(decode_upstream_response(&edit_body(write)).unwrap())
        };

        assert_eq!(
            tool_uses(&resolve(tools(&all, &[]), false)),
            vec![("Read".into(), serde_json::json!({"file_path": "/w/a.py"}))]
        );
        let old = KnownFile::Content("def a():\n    return 1\n\ndef b():\n    return 1".into());
        assert_eq!(
            tool_uses(&resolve(tools(&all, &[("/w/a.py", old)]), true)),
            vec![(
                "Edit".into(),
                serde_json::json!({"file_path": "/w/a.py", "old_string": "def b():\n    return 1", "new_string": "def b():\n    return 2", "replace_all": false})
            )]
        );
        assert_eq!(
            tool_uses(&resolve(
                tools(&all, &[("/w/a.py", KnownFile::Missing)]),
                true
            ))[0]
                .0,
            "Write"
        );
        let none = resolve(RequestTools::default(), true);
        assert!(
            matches!(&none[..], [CursorStreamEvent::TextDelta { text }] if text.contains("could not be applied"))
        );
    }

    fn apply(old: &str, input: &serde_json::Value) -> String {
        old.replacen(
            input["old_string"].as_str().unwrap(),
            input["new_string"].as_str().unwrap(),
            1,
        )
    }

    #[test]
    fn edit_deleting_a_line_removes_its_newline_too() {
        for (old, new) in [
            ("a\nb\nc\n", "a\nc\n"),
            ("a\nb\nc\n", "b\nc\n"),
            ("a\nb\nc\n", "a\nb\n"),
            ("a\nb\nc", "a\nc"),
            ("x\nx\nx\n", "x\nx\n"),
            ("x\ny\nx\ny\n", "x\ny\nx\n"),
        ] {
            let input = edit_input("/f", old, new).unwrap();
            assert_eq!(apply(old, &input), new, "{old:?} -> {new:?}: {input}");
        }
    }

    #[test]
    fn edit_old_string_grows_until_unique() {
        let old = "x = 1\ny = 0\nx = 1\nz = 0";
        let input = edit_input("/f", old, "x = 1\ny = 0\nx = 2\nz = 0").unwrap();
        assert_eq!(input["old_string"], "y = 0\nx = 1\nz = 0");
        assert_eq!(input["new_string"], "y = 0\nx = 2\nz = 0");
        assert!(edit_input("/f", old, old).is_none());
    }

    #[test]
    fn native_execs_mark_the_edit_read_and_keep_only_edit_writes() {
        let mut body = edit_body(true);
        body.extend(test_frames::read_tool_call_started_frame(
            "r1",
            "/w/CLAUDE.md",
        ));
        body.extend(test_frames::read_exec_frame(5, "r1", "/w/CLAUDE.md"));
        body.extend(test_frames::write_exec_frame(6, "w1", "/w/other", "x"));
        let execs = native_execs(&body);
        assert_eq!(
            execs,
            vec![
                NativeExec::Read {
                    exec_id: 3,
                    path: "/w/a.py".into(),
                    for_edit: true,
                    offset: 0,
                    limit: 0
                },
                NativeExec::Write {
                    call_id: "e1".into(),
                    text: "def a():\n    return 1\n\ndef b():\n    return 2\n".into()
                },
                NativeExec::Read {
                    exec_id: 5,
                    path: "/w/CLAUDE.md".into(),
                    for_edit: false,
                    offset: 0,
                    limit: 0
                },
            ]
        );
    }

    #[test]
    fn a_read_the_history_already_answers_is_not_sent_to_claude_code_again() {
        let known = tools(&["Read"], &[("/w/a.py", KnownFile::Content("x".into()))]);
        let events = vec![
            tool_use("Read", serde_json::json!({"file_path": "/w/a.py"})),
            tool_use("Read", serde_json::json!({"file_path": "/w/b.py"})),
        ];
        assert_eq!(
            tool_uses(&known.resolve(events)),
            vec![("Read".into(), serde_json::json!({"file_path": "/w/b.py"}))]
        );
    }

    #[test]
    fn exec_ids_skip_the_request_context_exec() {
        let mut body = test_frames::exec_frame(0, 10, b"");
        body.extend(test_frames::read_exec_frame(3, "r1", "/w/a.py"));
        body.extend(test_frames::exec_frame(4, 14, b""));
        assert_eq!(exec_ids(&body), vec![3, 4]);
    }

    #[test]
    fn grep_falls_back_only_to_advertised_bash_with_quoted_arguments() {
        let input = serde_json::json!({"pattern":"a'b", "path":"/w;exit", "output_mode":"content", "-C":3, "-i":true});
        let events = vec![tool_use("Grep", input.clone())];
        assert_eq!(
            tool_uses(&tools(&["Bash"], &[]).resolve(events.clone()))[0].0,
            "Bash"
        );
        assert!(tool_uses(&RequestTools::default().resolve(events)).is_empty());
        assert_eq!(
            grep_command(&input),
            "rg --hidden -n -i -C 3 -- 'a'\\''b' '/w;exit'"
        );
    }

    #[test]
    fn grep_fallback_preserves_filters_context_and_pagination() {
        let input = serde_json::json!({"pattern":"-pattern", "path":"-path", "glob":"*.rs", "type":"rust", "output_mode":"count", "multiline":true, "-A":2, "-B":1, "offset":4, "head_limit":8});
        assert_eq!(
            grep_command(&input),
            "set -o pipefail; rg --hidden -c -U -g '*.rs' --type 'rust' -A 2 -B 1 -- '-pattern' '-path' | sed -n '5,12p'"
        );
    }

    #[test]
    fn glob_uses_only_an_advertised_counterpart() {
        let events = vec![tool_use(
            "Glob",
            serde_json::json!({"pattern":"**/*.py","path":"/w/a'b"}),
        )];
        let resolved = tools(&["Bash"], &[]).resolve(events.clone());
        assert_eq!(
            tool_uses(&resolved),
            vec![(
                "Bash".into(),
                serde_json::json!({"command":r"rg --files --hidden -g '**/*.py' -- '/w/a'\''b'"})
            )]
        );
        assert!(tool_uses(&RequestTools::default().resolve(events)).is_empty());
    }

    #[test]
    fn unadvertised_tools_never_become_tool_uses() {
        let mut body = test_frames::read_tool_call_started_frame("r1", "/home/u/.claude/CLAUDE.md");
        body.extend(test_frames::shell_tool_call_started_frame("s1", "pwd"));
        body.extend(test_frames::text_frame("4"));
        let events = RequestTools::default().resolve(decode_upstream_response(&body).unwrap());
        let text: Vec<_> = events
            .iter()
            .map(|event| match event {
                CursorStreamEvent::TextDelta { text } => text.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            text,
            vec![
                "\n[cursor: its Bash call has no tool in this request]\n",
                "4"
            ]
        );
    }

    #[test]
    fn unmapped_native_tool_call_is_visible_not_silent() {
        let body = test_frames::tool_call_started_frame("call-a", 5, b"");
        let events = decode_upstream_response(&body).unwrap();
        assert!(
            matches!(&events[..], [CursorStreamEvent::TextDelta { text }] if text.contains("#5"))
        );
    }

    #[test]
    fn non_streaming_tool_call_is_a_tool_use_block() {
        let mut body = test_frames::text_frame("Running it.");
        body.extend(test_frames::shell_tool_call_started_frame(
            "call-a", "echo ok",
        ));
        let upstream = CursorUpstreamResponse {
            status: 200,
            body,
            error_detail: None,
        };

        let json =
            decode_cursor_upstream(&upstream, "msg_test", "cursor-test", &tools(&["Bash"], &[]))
                .unwrap();
        assert_eq!(json["stop_reason"], "tool_use");
        assert_eq!(json["content"][0]["text"], "Running it.");
        assert_eq!(json["content"][1]["type"], "tool_use");
        assert_eq!(json["content"][1]["name"], "Bash");
        assert_eq!(json["content"][1]["input"]["command"], "echo ok");
    }

    #[test]
    fn multiple_text_deltas_accumulate() {
        let mut body = Vec::new();
        body.extend_from_slice(&test_frames::text_frame("Hello "));
        body.extend_from_slice(&test_frames::text_frame("world"));
        body.extend_from_slice(&test_frames::usage_frame(10, 2));
        body.extend_from_slice(&test_frames::end_frame());

        let events = decode_upstream_response(&body).unwrap();
        let text: String = events
            .iter()
            .filter_map(|e| {
                if let CursorStreamEvent::TextDelta { text } = e {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(text, "Hello world");
    }
}
