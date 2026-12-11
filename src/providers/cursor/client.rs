use bytes::Bytes;
use futures_util::StreamExt;
use prost::Message;
use tokio::sync::mpsc;

use crate::config;
use crate::providers::cursor::connect::{
    ConnectFrame, ConnectFrameDecoder, FLAG_END, FLAG_GZIP, encode_connect_frame,
    parse_connect_error,
};
use crate::providers::cursor::model::CursorModelResolution;
use crate::providers::cursor::proto;
use crate::providers::cursor::request::{CursorSelectedImage, KnownFile};
use crate::providers::cursor::response::{NativeExec, RequestTools};

/// Upstream response from the Cursor API.
///
/// Contains the raw response bytes (or body bytes for streaming) and the
/// HTTP status.
pub struct CursorUpstreamResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub error_detail: Option<String>,
}

impl CursorUpstreamResponse {
    pub fn is_success(&self) -> bool {
        self.status >= 200 && self.status < 300
    }
}

/// HTTP/2 client for the Cursor AgentService/Run endpoint.
pub struct CursorHttpClient {
    client: reqwest::Client,
    base_url: String,
}

impl Default for CursorHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorHttpClient {
    pub fn new() -> Self {
        // Use HTTP/2 prior knowledge for cleartext URLs (mock testing) and
        // standard TLS for https URLs.
        let base_url = config::cursor_base_url();
        let is_cleartext = base_url.starts_with("http://");

        let mut builder = reqwest::Client::builder()
            .http2_keep_alive_timeout(std::time::Duration::from_secs(30))
            .http2_keep_alive_while_idle(true);

        if is_cleartext {
            builder = builder.http2_prior_knowledge();
        }

        let client = builder.build().expect("CursorHttpClient: reqwest client");

        Self { client, base_url }
    }

    /// Run the Cursor agent with the given prompt and token.
    ///
    /// Opens a bidirectional Connect stream, sends the agent request frames,
    /// and keeps the request body alive while collecting the response frames.
    pub async fn run_agent(
        &self,
        token: &str,
        prompt: &str,
        model: &str,
        images: &[CursorSelectedImage],
        tools: &RequestTools,
    ) -> Result<CursorUpstreamResponse, CursorError> {
        let resolved = super::model::resolve_cursor_model(model)
            .map_err(|e| CursorError::internal(format!("model resolution: {e}")))?;
        super::model::prepare_catalog(token).await;
        let resolved = super::model::apply_catalog(resolved, &super::model::catalog());

        let request_id = uuid::Uuid::new_v4().to_string();
        let frames = build_run_frames(prompt, &resolved, images, &request_id);
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
        let replies = tx.clone();
        let sender = tokio::spawn(async move {
            for (index, frame) in frames.into_iter().enumerate() {
                if tx.send(Ok(frame)).await.is_err() {
                    return;
                }
                let delay = match index {
                    0 => std::time::Duration::from_millis(1500),
                    1 => std::time::Duration::from_millis(800),
                    _ => std::time::Duration::from_millis(400),
                };
                tokio::time::sleep(delay).await;
            }

            let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(5));
            heartbeat.tick().await;
            loop {
                heartbeat.tick().await;
                if tx.send(Ok(heartbeat_frame())).await.is_err() {
                    return;
                }
            }
        });
        let body =
            reqwest::Body::wrap_stream(futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }));

        let url = format!(
            "{}/agent.v1.AgentService/Run",
            self.base_url.trim_end_matches('/')
        );
        let client_version = config::cursor_client_version();

        let response = self
            .client
            .post(&url)
            .bearer_auth(token)
            .header("content-type", "application/connect+proto")
            .header("connect-protocol-version", "1")
            .header("connect-accept-encoding", "gzip,br")
            .header("user-agent", "connect-es/1.6.1")
            .header("x-cursor-client-type", "cli")
            .header("x-cursor-client-version", &client_version)
            .header("x-ghost-mode", "true")
            .header("x-request-id", &request_id)
            .header("x-original-request-id", &request_id)
            .header("x-cursor-streaming", "true")
            .header("te", "trailers")
            .body(body)
            .send()
            .await
            .map_err(CursorError::from_reqwest)?;

        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let error_detail = response
            .headers()
            .get("grpc-message")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut stream = response.bytes_stream();
        let mut body_bytes = Vec::new();
        let mut answered = std::collections::HashSet::new();
        let mut kv = KvReplies::default();
        // An exec left for Claude Code to run: Cursor waits on it and never ends the turn.
        let mut waiting_on_caller = false;

        loop {
            // With every RPC answered Cursor ends the turn itself (turn_ended, END), however long it thinks.
            let timeout = if waiting_on_caller {
                CALLER_EXEC_GRACE
            } else {
                FIRST_REPLY_TIMEOUT
            };
            match tokio::time::timeout(timeout, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    let kv_replies = match kv.push(&chunk) {
                        Ok(frames) => frames,
                        Err(error) => {
                            sender.abort();
                            return Err(error);
                        }
                    };
                    // A closed request side is Cursor's choice; the response stream still decides the turn.
                    for frame in kv_replies {
                        send_within(&replies, frame, REPLY_SEND_TIMEOUT).await;
                    }
                    body_bytes.extend_from_slice(&chunk);
                    if contains_end_frame(&body_bytes) {
                        break;
                    }
                    let mut stop = false;
                    for exec in super::response::native_execs(&body_bytes) {
                        match exec {
                            NativeExec::Read {
                                exec_id,
                                path,
                                for_edit,
                                offset,
                                limit,
                            } if !answered.contains(&exec_id) => {
                                let frame = if for_edit {
                                    tools
                                        .files
                                        .get(&path)
                                        .and_then(|known| read_reply(exec_id, &path, known))
                                } else if !tools.can("Read") {
                                    Some(unavailable_read_reply(exec_id, &path))
                                } else if let Some(KnownFile::Content(text)) =
                                    tools.files.get(&path)
                                {
                                    read_reply(
                                        exec_id,
                                        &path,
                                        &KnownFile::Content(line_range(text, offset, limit)),
                                    )
                                } else {
                                    // Claude Code's Read runs it; the next turn answers it from the history.
                                    continue;
                                };
                                let Some(frame) = frame else {
                                    stop = true;
                                    continue;
                                };
                                if !send_within(&replies, frame, REPLY_SEND_TIMEOUT).await {
                                    stop = true;
                                }
                                answered.insert(exec_id);
                            }
                            NativeExec::Write { .. } => stop = true,
                            NativeExec::Read { .. } => {}
                        }
                    }
                    if stop {
                        break;
                    }
                    waiting_on_caller = super::response::exec_ids(&body_bytes)
                        .iter()
                        .any(|id| !answered.contains(id));
                }
                Ok(Some(Err(error))) => {
                    sender.abort();
                    return Err(CursorError::internal(format!("read body: {error}")));
                }
                Ok(None) | Err(_) => break,
            }
        }
        sender.abort();

        if status >= 400 {
            let detail = parse_error_body(&body_bytes, &headers);
            return Err(CursorError::new(status, "Cursor upstream error", detail));
        }
        if model_output_count(&body_bytes) == Some(0) {
            let size = prompt.len() / 1024;
            if contains_end_frame(&body_bytes) {
                // Cursor ends a turn itself, with usage and no error, when it will not serve the model
                // (2026-12-10: every non-Composer model, in 0.6 s). Nothing in the stream says why, so
                // it is treated as a rate limit: the fallback chain walks on and the target cools down.
                let mut ended = CursorError::new(
                    429,
                    format!("Cursor ended the turn without a reply to this {size} KB prompt"),
                    None,
                );
                ended.retry_after = Some(EMPTY_TURN_RETRY_AFTER.to_string());
                return Err(ended);
            }
            return Err(CursorError::internal(format!(
                "Cursor sent no reply to this {size} KB prompt: the stream ended or stayed silent for {} s",
                FIRST_REPLY_TIMEOUT.as_secs()
            )));
        }

        Ok(CursorUpstreamResponse {
            status,
            body: body_bytes,
            error_detail,
        })
    }
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn field_bytes(field: u64, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 4);
    encode_varint((field << 3) | 2, &mut out);
    encode_varint(value.len() as u64, &mut out);
    out.extend_from_slice(value);
    out
}

fn field_string(field: u64, value: &str) -> Vec<u8> {
    field_bytes(field, value.as_bytes())
}

fn field_varint(field: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    encode_varint(field << 3, &mut out);
    encode_varint(value, &mut out);
    out
}

fn model_message(resolved: &CursorModelResolution) -> Vec<u8> {
    let mut out = field_string(1, &resolved.model_id);
    let fast = [("fast".to_string(), resolved.fast.to_string())];
    for (id, value) in resolved.parameters.as_deref().unwrap_or(&fast) {
        let mut parameter = field_string(1, id);
        parameter.extend(field_string(2, value));
        out.extend(field_bytes(3, &parameter));
    }
    out
}

fn mode_value(resolved: &CursorModelResolution) -> u64 {
    match resolved.mode {
        super::model::CursorAgentMode::Agent => 1,
        super::model::CursorAgentMode::Ask => 2,
        super::model::CursorAgentMode::Plan => 3,
    }
}

fn selected_context(images: &[CursorSelectedImage]) -> Option<Vec<u8>> {
    if images.is_empty() {
        return None;
    }

    let mut context = Vec::new();
    for image in images {
        let data = crate::providers::translate_shared::decode_image_data(&image.data)
            .expect("image data validated before Cursor request serialization");
        let mut selected = field_string(2, &image.uuid);
        selected.extend(field_string(3, &image.path));
        selected.extend(field_string(7, &image.mime_type));
        selected.extend(field_bytes(8, &data));
        context.extend(field_bytes(1, &selected));
    }
    Some(context)
}

fn build_run_frames(
    prompt: &str,
    resolved: &CursorModelResolution,
    images: &[CursorSelectedImage],
    request_id: &str,
) -> Vec<Bytes> {
    let conversation_id = uuid::Uuid::new_v4().to_string();
    let mut user_message = field_string(1, prompt);
    user_message.extend(field_string(2, request_id));
    if let Some(context) = selected_context(images) {
        user_message.extend(field_bytes(3, &context));
    } else {
        user_message.extend(field_bytes(3, &[]));
    }
    user_message.extend(field_varint(4, mode_value(resolved)));

    let action = field_bytes(1, &field_bytes(1, &user_message));
    let mut request = field_bytes(1, &[]);
    request.extend(field_bytes(2, &action));
    request.extend(field_bytes(4, &[]));
    request.extend(field_string(5, &conversation_id));
    request.extend(field_bytes(9, &model_message(resolved)));
    request.extend(field_varint(12, 0));
    request.extend(field_bytes(14, &field_string(1, "default")));
    request.extend(field_bytes(14, &model_message(resolved)));
    request.extend(field_string(16, &conversation_id));
    let first = encode_connect_frame(field_bytes(1, &request), 0);

    let cwd = std::env::current_dir()
        .ok()
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_default();
    let mut environment = field_string(1, std::env::consts::OS);
    environment.extend(field_string(2, &cwd));
    environment.extend(field_string(
        3,
        if cfg!(windows) { "powershell" } else { "bash" },
    ));
    environment.extend(field_string(10, "UTC"));
    environment.extend(field_string(11, &cwd));
    environment.extend(field_varint(14, 1));
    environment.extend(field_varint(16, 1));
    environment.extend(field_varint(19, 0));
    environment.extend(field_varint(20, 0));
    environment.extend(field_string(21, &cwd));
    environment.extend(field_varint(22, 0));
    let context = field_bytes(
        2,
        &field_bytes(
            10,
            &field_bytes(1, &field_bytes(1, &field_bytes(4, &environment))),
        ),
    );

    let mut frames = vec![first, encode_connect_frame(context, 0)];
    frames.push(encode_connect_frame(
        field_bytes(5, &field_string(1, "")),
        0,
    ));
    frames
}

// Cursor's per-stream blob protocol, not filesystem access. Field numbers come from
// cursor-agent's KvServerMessage/KvClientMessage descriptors.
#[derive(Default)]
struct KvReplies {
    decoder: ConnectFrameDecoder,
    blobs: std::collections::HashMap<Vec<u8>, Vec<u8>>,
    bytes: usize,
}

impl KvReplies {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<Bytes>, CursorError> {
        use super::response::{message_field, varint_field};
        let frames = self
            .decoder
            .push(chunk)
            .map_err(|e| CursorError::internal(e.to_string()))?;
        let mut replies = Vec::new();
        for frame in frames {
            if frame.flags & FLAG_END != 0 {
                continue;
            }
            let payload = if frame.flags & FLAG_GZIP != 0 {
                super::connect::decode_gzip_frame(&frame.payload)
                    .map_err(|e| CursorError::internal(e.to_string()))?
            } else {
                frame.payload.to_vec()
            };
            let Some(kv) = message_field(&payload, 4) else {
                continue;
            };
            let mut result = field_varint(1, varint_field(kv, 1).unwrap_or(0));
            if let Some(set) = message_field(kv, 3) {
                let key = message_field(set, 1).unwrap_or_default();
                let data = message_field(set, 2).unwrap_or_default();
                let old_len = self.blobs.get(key).map_or(0, Vec::len);
                self.bytes = self.bytes - old_len + data.len();
                if self.bytes > 64 * 1024 * 1024 {
                    return Err(CursorError::internal(
                        "Cursor stream blob storage exceeded 64 MiB",
                    ));
                }
                self.blobs.insert(key.to_vec(), data.to_vec());
                result.extend(field_bytes(3, &[]));
            } else if let Some(get) = message_field(kv, 2) {
                let key = message_field(get, 1).unwrap_or_default();
                let data = self.blobs.get(key).ok_or_else(|| {
                    CursorError::internal("Cursor requested an unknown stream blob")
                })?;
                result.extend(field_bytes(2, &field_bytes(1, data)));
            } else {
                continue;
            }
            replies.push(encode_connect_frame(field_bytes(3, &result), 0));
        }
        Ok(replies)
    }
}

const FIRST_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a reply may wait for room on the request stream before the turn gives up on it.
const REPLY_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Sends `frame` unless the request stream is closed or stays full past `limit`.
async fn send_within(
    replies: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    frame: Bytes,
    limit: std::time::Duration,
) -> bool {
    matches!(
        tokio::time::timeout(limit, replies.send(Ok(frame))).await,
        Ok(Ok(()))
    )
}

/// After an exec the caller must run, how long to keep collecting parallel tool calls.
const CALLER_EXEC_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a fallback chain skips a Cursor model that ended a turn with no reply.
const EMPTY_TURN_RETRY_AFTER: &str = "60";

/// What the model produced for the caller. Usage, session and end frames do not count: a turn
/// Cursor will not serve ends with usage and nothing else. `None` when the stream is a Connect
/// error (an END frame holding JSON), which the decoder maps itself.
fn model_output_count(body: &[u8]) -> Option<usize> {
    let events = super::response::decode_upstream_response(body).ok()?;
    Some(
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    super::response::CursorStreamEvent::TextDelta { .. }
                        | super::response::CursorStreamEvent::ThinkingDelta { .. }
                        | super::response::CursorStreamEvent::ToolUse { .. }
                        | super::response::CursorStreamEvent::NativeEdit { .. }
                )
            })
            .count(),
    )
}

/// Lines `offset..offset + limit` (1-based; 0 means from the start / to the end).
fn line_range(text: &str, offset: u64, limit: u64) -> String {
    let skip = offset.saturating_sub(1) as usize;
    let take = if limit == 0 {
        usize::MAX
    } else {
        limit as usize
    };
    text.lines()
        .skip(skip)
        .take(take)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `exec_client_message` (field 2) the real client sends for a read: `read_result`
/// (7) holding `success` (1: path, content, total lines, size) or `file_not_found` (4).
fn read_reply(exec_id: u64, path: &str, known: &KnownFile) -> Option<Bytes> {
    let result = match known {
        KnownFile::Content(text) => {
            let mut success = field_string(1, path);
            success.extend(field_string(2, text));
            success.extend(field_varint(3, text.lines().count() as u64));
            success.extend(field_varint(4, text.len() as u64));
            field_bytes(1, &success)
        }
        KnownFile::Missing => field_bytes(4, &field_string(1, path)),
        KnownFile::Unreadable => return None,
    };
    let mut exec = field_varint(1, exec_id);
    exec.extend(field_bytes(7, &result));
    Some(encode_connect_frame(field_bytes(2, &exec), 0))
}

// No host filesystem access: an unadvertised Read is a protocol error, not a missing file.
fn unavailable_read_reply(exec_id: u64, path: &str) -> Bytes {
    let mut error = field_string(1, path);
    error.extend(field_string(
        2,
        "Read unavailable: the caller did not advertise Read. Answer without reading files.",
    ));
    let mut exec = field_varint(1, exec_id);
    exec.extend(field_bytes(7, &field_bytes(2, &error)));
    encode_connect_frame(field_bytes(2, &exec), 0)
}

fn heartbeat_frame() -> Bytes {
    encode_connect_frame(field_bytes(7, &[]), 0)
}

fn contains_end_frame(body: &[u8]) -> bool {
    let mut offset = 0;
    while body.len().saturating_sub(offset) >= 5 {
        let length = u32::from_be_bytes([
            body[offset + 1],
            body[offset + 2],
            body[offset + 3],
            body[offset + 4],
        ]) as usize;
        if body.len().saturating_sub(offset) < 5 + length {
            return false;
        }
        if body[offset] & FLAG_END != 0 {
            return true;
        }
        offset += 5 + length;
    }
    false
}

fn parse_error_body(body_bytes: &[u8], _headers: &reqwest::header::HeaderMap) -> Option<String> {
    if body_bytes.len() < 5 {
        return None;
    }
    // Try to parse as Connect end frame with JSON error
    if body_bytes.len() >= 5 {
        let flags = body_bytes[0];
        let len = u32::from_be_bytes([body_bytes[1], body_bytes[2], body_bytes[3], body_bytes[4]])
            as usize;
        if flags & FLAG_END != 0 && body_bytes.len() >= 5 + len {
            let payload = &body_bytes[5..5 + len];
            let err = parse_connect_error(payload);
            if err.is_some() {
                return err.map(|e| e.detail);
            }
        }
    }

    // Try plain text error
    if let Ok(text) = String::from_utf8(body_bytes.to_vec())
        && !text.is_empty()
    {
        return Some(text);
    }
    None
}

/// Decode upstream response bytes into Connect frames containing
/// AgentServerMessage values.
pub fn decode_upstream_frames(body: &[u8]) -> Result<Vec<ConnectFrame>, CursorError> {
    let mut decoder = ConnectFrameDecoder::new();
    let frames = decoder
        .push(body)
        .map_err(|e| CursorError::internal(format!("frame decode: {e}")))?;
    Ok(frames)
}

/// Decode a single Connect frame payload into an AgentServerMessage.
/// Handles gzip decompression if the FLAG_GZIP bit is set.
pub fn decode_frame_payload(
    frame: &ConnectFrame,
) -> Result<proto::AgentServerMessage, CursorError> {
    let payload = if frame.flags & FLAG_GZIP != 0 {
        super::connect::decode_gzip_frame(&frame.payload)
            .map_err(|e| CursorError::internal(format!("gzip decompress: {e}")))?
    } else {
        frame.payload.to_vec()
    };

    proto::AgentServerMessage::decode(&payload[..])
        .map_err(|e| CursorError::internal(format!("prost decode: {e}")))
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CursorError {
    pub status: u16,
    pub message: String,
    pub detail: Option<String>,
    pub retry_after: Option<String>,
}

impl CursorError {
    pub fn new(status: u16, message: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            status,
            message: message.into(),
            detail,
            retry_after: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 502,
            message: message.into(),
            detail: None,
            retry_after: None,
        }
    }

    pub fn from_reqwest(e: reqwest::Error) -> Self {
        let status = e.status().map(|s| s.as_u16()).unwrap_or(502);
        Self {
            status,
            message: e.to_string(),
            detail: None,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for CursorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cursor error {}: {}", self.status, self.message)
    }
}

impl std::error::Error for CursorError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::cursor::request::{cursor_selected_images, render_cursor_prompt};
    use serde_json::json;

    #[tokio::test]
    async fn a_reply_to_a_blocked_request_stream_gives_up_at_its_deadline() {
        let (tx, mut rx) = mpsc::channel(1);
        assert!(
            send_within(
                &tx,
                Bytes::from_static(b"a"),
                std::time::Duration::from_millis(50)
            )
            .await
        );
        let started = std::time::Instant::now();
        assert!(
            !send_within(
                &tx,
                Bytes::from_static(b"b"),
                std::time::Duration::from_millis(50)
            )
            .await
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        rx.close();
        assert!(
            !send_within(
                &tx,
                Bytes::from_static(b"c"),
                std::time::Duration::from_millis(50)
            )
            .await
        );
    }

    #[test]
    fn line_range_is_one_based_and_zero_means_unbounded() {
        let text = "a\nb\nc\nd";
        assert_eq!(line_range(text, 0, 0), text);
        assert_eq!(line_range(text, 2, 2), "b\nc");
        assert_eq!(line_range(text, 3, 0), "c\nd");
    }

    #[test]
    fn stream_blobs_are_acknowledged_and_replayed_without_disk_access() {
        let mut state = KvReplies::default();
        let mut set = field_bytes(1, b"id");
        set.extend(field_bytes(2, b"opaque file text"));
        let mut kv = field_varint(1, 19);
        kv.extend(field_bytes(3, &set));
        let frame = encode_connect_frame(field_bytes(4, &kv), 0);
        assert!(state.push(&frame[..3]).unwrap().is_empty());
        let mut ack = field_varint(1, 19);
        ack.extend(field_bytes(3, &[]));
        assert_eq!(
            state.push(&frame[3..]).unwrap(),
            vec![encode_connect_frame(field_bytes(3, &ack), 0)]
        );
        let mut get = field_varint(1, 20);
        get.extend(field_bytes(2, &field_bytes(1, b"id")));
        let mut result = field_varint(1, 20);
        result.extend(field_bytes(2, &field_bytes(1, b"opaque file text")));
        assert_eq!(
            state
                .push(&encode_connect_frame(field_bytes(4, &get), 0))
                .unwrap(),
            vec![encode_connect_frame(field_bytes(3, &result), 0)]
        );
    }

    #[test]
    fn unadvertised_read_returns_error_even_for_an_existing_host_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let frame = unavailable_read_reply(7, path);
        let frames = decode_upstream_frames(&frame).unwrap();
        let mut error = field_string(1, path);
        error.extend(field_string(
            2,
            "Read unavailable: the caller did not advertise Read. Answer without reading files.",
        ));
        let mut exec = field_varint(1, 7);
        exec.extend(field_bytes(7, &field_bytes(2, &error)));
        assert_eq!(frames[0].payload.as_ref(), field_bytes(2, &exec));
        assert!(!String::from_utf8_lossy(&frame).contains("[package]"));
    }

    #[test]
    fn read_reply_has_the_captured_client_shape() {
        let frame = read_reply(3, "/w/a.py", &KnownFile::Content("a\nb".into())).unwrap();
        let mut success = field_string(1, "/w/a.py");
        success.extend(field_string(2, "a\nb"));
        success.extend(field_varint(3, 2));
        success.extend(field_varint(4, 3));
        let mut exec = field_varint(1, 3);
        exec.extend(field_bytes(7, &field_bytes(1, &success)));
        assert_eq!(frame, encode_connect_frame(field_bytes(2, &exec), 0));

        let missing = read_reply(5, "/x", &KnownFile::Missing).unwrap();
        let mut exec = field_varint(1, 5);
        exec.extend(field_bytes(7, &field_bytes(4, &field_string(1, "/x"))));
        assert_eq!(missing, encode_connect_frame(field_bytes(2, &exec), 0));
        assert!(read_reply(6, "/x", &KnownFile::Unreadable).is_none());
    }

    #[derive(Clone, PartialEq, Message)]
    struct WireContext {
        #[prost(message, repeated, tag = "1")]
        images: Vec<WireImage>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct WireImage {
        #[prost(string, tag = "7")]
        media_type: String,
        #[prost(bytes = "vec", tag = "8")]
        data: Vec<u8>,
    }

    #[test]
    fn accepted_base64_spellings_reach_selected_context_as_the_actual_image_bytes() {
        for data in ["QQ", "Q Q==", "QQ==\n"] {
            for nested in [false, true] {
                let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}});
                let content = if nested {
                    json!([{"type":"tool_result","tool_use_id":"t","content":[image]}])
                } else {
                    json!([image])
                };
                let req = serde_json::from_value(json!({"model":"cursor:gpt-5.5","messages":[{"role":"user","content":content}]})).unwrap();
                render_cursor_prompt(&req).unwrap();
                let images = cursor_selected_images(&req);
                let serialized = selected_context(&images).unwrap();
                let wire = WireContext::decode(serialized.as_slice()).unwrap();
                assert_eq!(wire.images.len(), 1, "{data} nested={nested}");
                assert_eq!(wire.images[0].media_type, "image/png");
                assert_eq!(wire.images[0].data, b"A", "{data} nested={nested}");
            }
        }
    }
}
