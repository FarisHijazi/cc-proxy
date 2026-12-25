//! Anthropic Messages -> Cursor's `aiserver.v1.InferenceStreamRequest`.
//!
//! Claude Code's tools go upstream verbatim and its own history replays as structured
//! calls and results, so Cursor is a plain model here: the client runs every tool.

use std::collections::HashMap;

use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};

use super::proto::{bytes_field, string_field, structure, value, varint_field};
use crate::anthropic::schema::MessagesRequest;
use crate::providers::translate_shared::{
    ContentBlock, ImageInput, InputSupport, apply_tool_changes, flatten_system_text,
    is_anthropic_advisor_tool, normalize_content, public_history_text, tool_reference_text,
};

/// Cursor takes base64 images; it cannot fetch a URL. Tool-result images ride in the
/// next user message: in the result's own content parts they never reached the model
/// (2026-12-11, input tokens unchanged).
const INPUT_SUPPORT: InputSupport = InputSupport {
    backend: "cursor",
    images: ImageInput::Base64,
    tool_result_images: ImageInput::Base64,
    tool_result_documents_as_text: false,
};

/// `InferenceMessageRole`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User = 1,
    Assistant = 2,
    Tool = 3,
    System = 4,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text { text: String },
    Image { data: String, mime_type: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolResult {
    pub id: String,
    pub name: String,
    pub result: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<ToolResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct InferenceRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub max_tokens: Option<u64>,
}

pub fn translate_request(req: &MessagesRequest) -> anyhow::Result<InferenceRequest> {
    let req = &*apply_tool_changes(req);
    INPUT_SUPPORT.ensure(req)?;
    let mut messages = Vec::new();
    if let Some(system) = flatten_system_text(req.extra.get("system")) {
        messages.push(text_message(Role::System, system));
    }
    let mut tool_names = HashMap::new();
    for message in &req.messages {
        let blocks = blocks(&message.content);
        if message.role == "assistant" {
            push_assistant(&mut messages, &blocks, &mut tool_names);
        } else {
            push_user(&mut messages, &blocks, &tool_names);
        }
    }
    Ok(InferenceRequest {
        messages,
        tools: tools(req.extra.get("tools")),
        max_tokens: req.max_tokens.map(u64::from),
    })
}

fn text_message(role: Role, text: String) -> Message {
    Message {
        role,
        parts: vec![Part::Text { text }],
        tool_calls: Vec::new(),
        tool_result: None,
    }
}

/// Hosted search and advisor records become their public text, in place.
fn blocks(content: &Value) -> Vec<ContentBlock> {
    let Some(items) = content.as_array() else {
        return normalize_content(content, json!({}));
    };
    items
        .iter()
        .flat_map(|item| match public_history_text(item) {
            Some(text) => vec![ContentBlock::Text { text }],
            None => normalize_content(&Value::Array(vec![item.clone()]), json!({})),
        })
        .collect()
}

/// Thinking is not replayed: Cursor continues without it (measured with grok and composer).
fn push_assistant(
    messages: &mut Vec<Message>,
    blocks: &[ContentBlock],
    tool_names: &mut HashMap<String, String>,
) {
    let mut text = Vec::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text: part } if !part.is_empty() => text.push(part.clone()),
            ContentBlock::ToolUse { id, name, input } => {
                tool_names.insert(id.clone(), name.clone());
                tool_calls.push(ToolCall {
                    id: upstream_call_id(id),
                    name: name.clone(),
                    args: input.clone(),
                });
            }
            _ => {}
        }
    }
    if text.is_empty() && tool_calls.is_empty() {
        return;
    }
    messages.push(Message {
        role: Role::Assistant,
        parts: (!text.is_empty())
            .then(|| Part::Text {
                text: text.join("\n\n"),
            })
            .into_iter()
            .collect(),
        tool_calls,
        tool_result: None,
    });
}

/// Tool results first, one message each, then a user message with the images they
/// returned and the user's own text and images.
fn push_user(
    messages: &mut Vec<Message>,
    blocks: &[ContentBlock],
    tool_names: &HashMap<String, String>,
) {
    let mut parts = Vec::new();
    for block in blocks {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        else {
            continue;
        };
        messages.push(Message {
            role: Role::Tool,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_result: Some(ToolResult {
                id: upstream_call_id(tool_use_id),
                name: tool_names.get(tool_use_id).cloned().unwrap_or_default(),
                result: tool_result_text(content),
                is_error: is_error.unwrap_or(false),
            }),
        });
        for image in content.as_array().into_iter().flatten() {
            if image.get("type").and_then(Value::as_str) == Some("image") {
                parts.push(Part::Text {
                    text: format!("Image returned by tool call {tool_use_id}:"),
                });
                parts.push(Part::Image {
                    data: image["source"]["data"].as_str().unwrap_or("").to_string(),
                    mime_type: image["source"]["media_type"]
                        .as_str()
                        .unwrap_or("image/png")
                        .to_string(),
                });
            }
        }
    }
    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                parts.push(Part::Text { text: text.clone() })
            }
            ContentBlock::Image { source } => parts.push(Part::Image {
                data: source.data.clone(),
                mime_type: source.media_type.clone(),
            }),
            _ => {}
        }
    }
    if !parts.is_empty() {
        messages.push(Message {
            role: Role::User,
            parts,
            tool_calls: Vec::new(),
            tool_result: None,
        });
    }
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| {
                public_history_text(block).or_else(|| {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => block.get("text")?.as_str().map(str::to_string),
                        Some("tool_reference") => {
                            block.get("tool_name")?.as_str().map(tool_reference_text)
                        }
                        _ => None,
                    }
                })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Server tools (web search, the advisor) carry no input schema: Anthropic runs them.
fn tools(tools: Option<&Value>) -> Vec<Tool> {
    tools
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tool| !is_anthropic_advisor_tool(tool))
        .filter_map(|tool| {
            Some(Tool {
                name: tool.get("name")?.as_str()?.to_string(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                schema: tool.get("input_schema")?.clone(),
            })
        })
        .collect()
}

/// Cursor's call ids hold a newline (`call-...\nfc_...`), which Anthropic refuses in a
/// `tool_use` id. They go to the client base64url-encoded behind this prefix and come
/// back verbatim, so no state is kept between turns.
const CALL_ID_PREFIX: &str = "toolu_ccur_";

pub fn client_call_id(upstream: &str) -> String {
    if upstream
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && !upstream.starts_with(CALL_ID_PREFIX)
    {
        return upstream.to_string();
    }
    format!(
        "{CALL_ID_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(upstream)
    )
}

fn upstream_call_id(client: &str) -> String {
    client
        .strip_prefix(CALL_ID_PREFIX)
        .and_then(|encoded| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(encoded)
                .ok()
        })
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_else(|| client.to_string())
}

impl InferenceRequest {
    /// The `InferenceStreamRequest` bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for message in &self.messages {
            out.extend(bytes_field(1, &message.encode()));
        }
        for tool in &self.tools {
            let mut encoded = string_field(1, &tool.name);
            encoded.extend(string_field(2, &tool.description));
            encoded.extend(bytes_field(
                3,
                &structure(&json!({ "jsonSchema": tool.schema })),
            ));
            out.extend(bytes_field(2, &encoded));
        }
        if let Some(max_tokens) = self.max_tokens {
            out.extend(bytes_field(4, &varint_field(1, max_tokens)));
        }
        out
    }
}

impl Message {
    /// `InferenceCoreMessage`: plain text in `text` (2), anything with an image in `parts` (3).
    fn encode(&self) -> Vec<u8> {
        let mut out = varint_field(1, self.role as u64);
        match self.parts.as_slice() {
            [] => {}
            [Part::Text { text }] => out.extend(string_field(2, text)),
            parts => {
                let encoded: Vec<u8> = parts
                    .iter()
                    .flat_map(|part| {
                        let part = match part {
                            Part::Text { text } => bytes_field(1, &string_field(1, text)),
                            Part::Image { data, mime_type } => {
                                let mut image = string_field(1, data);
                                image.extend(string_field(2, mime_type));
                                bytes_field(2, &image)
                            }
                        };
                        bytes_field(1, &part)
                    })
                    .collect();
                out.extend(bytes_field(3, &encoded));
            }
        }
        for call in &self.tool_calls {
            let mut encoded = string_field(1, &call.id);
            encoded.extend(string_field(2, &call.name));
            encoded.extend(bytes_field(3, &structure(&call.args)));
            out.extend(bytes_field(4, &encoded));
        }
        if let Some(result) = &self.tool_result {
            let mut part = string_field(1, &result.id);
            part.extend(string_field(2, &result.name));
            part.extend(bytes_field(
                3,
                &value(&Value::String(result.result.clone())),
            ));
            part.extend(varint_field(7, u64::from(result.is_error)));
            out.extend(bytes_field(6, &bytes_field(1, &part)));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: Value) -> MessagesRequest {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn tool_round_trip_matches_the_reference_client() {
        let req = request(json!({
            "model": "cursor:composer-2.5", "max_tokens": 1024,
            "system": [{"type": "text", "text": "x-anthropic-billing-header: drop"}, {"type": "text", "text": "Be brief."}],
            "tools": [{"name": "get_weather", "description": "Weather.", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "Paris?"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "PRIVATE", "signature": ""},
                    {"type": "tool_use", "id": client_call_id("call-1\nfc_1"), "name": "get_weather", "input": {"city": "Paris"}}
                ]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": client_call_id("call-1\nfc_1"), "content": "Sunny"}]}
            ]
        }));
        let translated = translate_request(&req).unwrap();
        let text = serde_json::to_string(&translated).unwrap();
        assert!(!text.contains("PRIVATE") && !text.contains("billing"));
        let encoded = translated.encode();
        // replay.py: system, user, assistant call, tool result, then the tool and max_tokens.
        let mut expected = Vec::new();
        for message in [
            [varint_field(1, 4), string_field(2, "Be brief.")].concat(),
            [varint_field(1, 1), string_field(2, "Paris?")].concat(),
            [
                varint_field(1, 2),
                bytes_field(
                    4,
                    &[
                        string_field(1, "call-1\nfc_1"),
                        string_field(2, "get_weather"),
                        bytes_field(3, &structure(&json!({"city": "Paris"}))),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
            [
                varint_field(1, 3),
                bytes_field(
                    6,
                    &bytes_field(
                        1,
                        &[
                            string_field(1, "call-1\nfc_1"),
                            string_field(2, "get_weather"),
                            bytes_field(3, &value(&json!("Sunny"))),
                            varint_field(7, 0),
                        ]
                        .concat(),
                    ),
                ),
            ]
            .concat(),
        ] {
            expected.extend(bytes_field(1, &message));
        }
        expected.extend(bytes_field(
            2,
            &[
                string_field(1, "get_weather"),
                string_field(2, "Weather."),
                bytes_field(3, &structure(&json!({"jsonSchema": {"type": "object"}}))),
            ]
            .concat(),
        ));
        expected.extend(bytes_field(4, &varint_field(1, 1024)));
        assert_eq!(encoded, expected);
    }

    #[test]
    fn call_ids_are_anthropic_safe_and_reversible() {
        let id = client_call_id("call-1\nfc_2");
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
        assert_eq!(upstream_call_id(&id), "call-1\nfc_2");
        assert_eq!(client_call_id("call_1"), "call_1");
        assert_eq!(upstream_call_id("toolu_01abc"), "toolu_01abc");
    }

    #[test]
    fn images_and_tool_result_images_reach_a_user_message_as_parts() {
        let png = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}});
        let req = request(json!({
            "model": "cursor:composer-2.5", "max_tokens": 64,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "look"}, png]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "shot", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": [{"type": "text", "text": "done"}, png]}]}
            ]
        }));
        let messages = translate_request(&req).unwrap().messages;
        assert!(
            matches!(&messages[0].parts[1], Part::Image { data, mime_type } if data == "QUJD" && mime_type == "image/png")
        );
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_result.as_ref().unwrap().result, "done");
        assert_eq!(messages[3].role, Role::User);
        assert!(matches!(&messages[3].parts[1], Part::Image { data, .. } if data == "QUJD"));
    }

    #[test]
    fn server_and_advisor_tools_are_left_out() {
        let req = request(json!({
            "model": "cursor:composer-2.5", "max_tokens": 64,
            "tools": [
                {"name": "Read", "input_schema": {"type": "object"}},
                {"type": "web_search_20250305", "name": "web_search"},
                {"type": "advisor_20260301", "name": "advisor"}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let tools = translate_request(&req).unwrap().tools;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "Read");
    }
}
