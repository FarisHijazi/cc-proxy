//! Anthropic Messages -> the Antigravity `streamGenerateContent` envelope.
//!
//! The body is Gemini `generateContent` wrapped in the envelope the agy CLI sends.
//! Tool schemas go out verbatim as `parametersJsonSchema`: the endpoint took Claude
//! Code's schemas unchanged there, while `parameters` refuses `$schema` and
//! `exclusiveMinimum` (both measured live).

use std::collections::HashMap;

use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use super::{SignedPart, carried};
use crate::anthropic::schema::MessagesRequest;
use crate::provider::{ProviderError, ProviderErrorKind};
use crate::providers::translate_shared::{
    ContentBlock, ImageInput, InputSupport, ProxyReasoning, apply_tool_changes, document_to_text,
    flatten_system_text, is_anthropic_advisor_tool, normalize_content, tool_reference_text,
};

/// Google's documented signature for a `functionCall` the model never issued, such
/// as another backend's history. Without one the request is a 400.
const FOREIGN_CALL_SIGNATURE: &str = "skip_thought_signature_validator";

const SUPPORT: InputSupport = InputSupport {
    backend: "agy-api",
    images: ImageInput::Base64,
    tool_result_images: ImageInput::Base64,
    tool_result_documents_as_text: true,
};

/// Anthropic sampling fields and their Gemini `generationConfig` names.
const SAMPLING: [(&str, &str); 4] = [
    ("temperature", "temperature"),
    ("top_p", "topP"),
    ("top_k", "topK"),
    ("stop_sequences", "stopSequences"),
];

struct Turn {
    role: &'static str,
    parts: Vec<Value>,
}

pub fn translate_request(
    body: &MessagesRequest,
    model: &str,
    session_id: &str,
    system_as_user: bool,
) -> Result<Value, ProviderError> {
    let body = &*apply_tool_changes(body);
    SUPPORT
        .ensure(body)
        .map_err(|error| invalid(error.to_string()))?;

    let mut turns = Vec::new();
    let mut tool_names = HashMap::new();
    for message in &body.messages {
        let blocks = normalize_content(&message.content, json!({}));
        if message.role == "assistant" {
            push_turn(&mut turns, "model", model_parts(&blocks, &mut tool_names));
        } else {
            push_turn(&mut turns, "user", user_parts(&blocks, &tool_names)?);
        }
    }
    sign_foreign_calls(&mut turns);
    let mut system = flatten_system_text(body.extra.get("system"));
    if system_as_user && let Some(text) = system.take() {
        let part = json!({ "text": text });
        match turns.first_mut() {
            Some(first) if first.role == "user" => first.parts.insert(0, part),
            _ => turns.insert(
                0,
                Turn {
                    role: "user",
                    parts: vec![part],
                },
            ),
        }
    }

    let contents: Vec<Value> = turns
        .into_iter()
        .map(|turn| json!({ "role": turn.role, "parts": turn.parts }))
        .collect();
    let mut request = Map::new();
    request.insert("contents".into(), Value::Array(contents));
    request.insert("sessionId".into(), json!(session_id));
    if let Some(system) = system {
        request.insert(
            "systemInstruction".into(),
            json!({ "parts": [{ "text": system }] }),
        );
    }
    if let Some(config) = generation_config(body) {
        request.insert("generationConfig".into(), config);
    }
    if let Some(declarations) = function_declarations(body.extra.get("tools")) {
        request.insert(
            "tools".into(),
            json!([{ "functionDeclarations": declarations }]),
        );
        if let Some(config) = tool_config(body.extra.get("tool_choice"), model) {
            request.insert("toolConfig".into(), config);
        }
    }

    Ok(json!({
        "model": model,
        "userAgent": "antigravity",
        "requestType": "agent",
        "requestId": format!("agent-{}", uuid::Uuid::new_v4()),
        "request": request,
    }))
}

fn invalid(message: String) -> ProviderError {
    ProviderError::new(
        StatusCode::BAD_REQUEST,
        ProviderErrorKind::InvalidRequest,
        message,
    )
}

/// Consecutive turns of one role become one; a turn with no parts never exists.
fn push_turn(turns: &mut Vec<Turn>, role: &'static str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    match turns.last_mut() {
        Some(last) if last.role == role => last.parts.extend(parts),
        _ => turns.push(Turn { role, parts }),
    }
}

/// Only reasoning this backend wrote replays, as a thought part; its carried
/// signature goes back on the part it rode on.
fn model_parts(blocks: &[ContentBlock], tool_names: &mut HashMap<String, String>) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut call_signature = None;
    for block in blocks {
        match block {
            ContentBlock::Thinking {
                thinking,
                signature,
            } if ProxyReasoning::AgyApi.wrote(signature.as_deref()) => {
                if !thinking.is_empty() {
                    parts.push(json!({ "thought": true, "text": thinking }));
                }
                match signature.as_deref().and_then(carried) {
                    Some((SignedPart::FunctionCall, signature)) => call_signature = Some(signature),
                    Some((SignedPart::Text, signature)) => {
                        parts.push(json!({ "text": "", "thoughtSignature": signature }));
                    }
                    None => {}
                }
            }
            ContentBlock::Text { text } if !text.is_empty() => parts.push(json!({ "text": text })),
            ContentBlock::ToolUse { id, name, input } => {
                tool_names.insert(id.clone(), name.clone());
                let mut part = json!({ "functionCall": { "name": name, "args": input, "id": id } });
                if let Some(signature) = call_signature.take() {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
            _ => {}
        }
    }
    parts
}

/// Tool results lead the turn, then the images they returned, then the user's own
/// blocks in order.
fn user_parts(
    blocks: &[ContentBlock],
    tool_names: &HashMap<String, String>,
) -> Result<Vec<Value>, ProviderError> {
    let mut parts = Vec::new();
    let mut result_images = Vec::new();
    for block in blocks {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        else {
            continue;
        };
        let name = tool_names.get(tool_use_id).ok_or_else(|| {
            invalid(format!(
                "agy-api tool_result {tool_use_id} has no earlier tool_use"
            ))
        })?;
        let key = if is_error.unwrap_or(false) {
            "error"
        } else {
            "output"
        };
        parts.push(json!({ "functionResponse": {
            "name": name,
            "id": tool_use_id,
            "response": { key: tool_result_text(content) },
        }}));
        result_images.extend(
            content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("image"))
                .map(|image| {
                    json!({ "inlineData": {
                        "mimeType": image["source"]["media_type"],
                        "data": image["source"]["data"],
                    }})
                }),
        );
    }
    parts.extend(result_images);
    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => parts.push(json!({ "text": text })),
            ContentBlock::Image { source } => parts.push(json!({
                "inlineData": { "mimeType": source.media_type, "data": source.data }
            })),
            _ => {}
        }
    }
    Ok(parts)
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                Some("tool_reference") => block
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(tool_reference_text),
                Some("document") => document_to_text(block).ok(),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The first call of a model turn must carry a signature; history this backend did
/// not write gets the documented bypass.
fn sign_foreign_calls(turns: &mut [Turn]) {
    for turn in turns.iter_mut().filter(|turn| turn.role == "model") {
        if let Some(call) = turn
            .parts
            .iter_mut()
            .find(|part| part.get("functionCall").is_some())
            && call.get("thoughtSignature").is_none()
        {
            call["thoughtSignature"] = json!(FOREIGN_CALL_SIGNATURE);
        }
    }
}

fn generation_config(body: &MessagesRequest) -> Option<Value> {
    let mut config = Map::new();
    if let Some(max_tokens) = body.max_tokens {
        config.insert("maxOutputTokens".into(), json!(max_tokens));
    }
    for (anthropic, gemini) in SAMPLING {
        if let Some(value) = body.extra.get(anthropic).filter(|value| !value.is_null()) {
            config.insert(gemini.into(), value.clone());
        }
    }
    let thinking = body
        .extra
        .get("thinking")
        .and_then(|thinking| thinking.get("type"));
    if matches!(
        thinking.and_then(Value::as_str),
        Some("enabled" | "adaptive")
    ) {
        config.insert("thinkingConfig".into(), json!({ "includeThoughts": true }));
    }
    (!config.is_empty()).then_some(Value::Object(config))
}

/// Server tools (web search, code execution, the advisor) carry no input schema:
/// Anthropic runs them, so there is nothing to declare.
fn function_declarations(tools: Option<&Value>) -> Option<Vec<Value>> {
    let declarations: Vec<Value> = tools?
        .as_array()?
        .iter()
        .filter(|tool| !is_anthropic_advisor_tool(tool))
        .filter_map(|tool| {
            let schema = tool.get("input_schema")?;
            let mut declaration = json!({
                "name": tool.get("name")?.as_str()?,
                "parametersJsonSchema": schema,
            });
            if let Some(description) = tool.get("description").and_then(Value::as_str) {
                declaration["description"] = json!(description);
            }
            Some(declaration)
        })
        .collect();
    (!declarations.is_empty()).then_some(declarations)
}

/// Antigravity's Claude models refuse a forced choice with a 400, so there it
/// degrades to AUTO. Gemini models take NONE as advice only (both measured live).
fn tool_config(choice: Option<&Value>, model: &str) -> Option<Value> {
    let choice = choice?;
    let mut config = match choice.get("type")?.as_str()? {
        "auto" => json!({ "mode": "AUTO" }),
        "any" => json!({ "mode": "ANY" }),
        "none" => json!({ "mode": "NONE" }),
        "tool" => json!({
            "mode": "ANY",
            "allowedFunctionNames": [choice.get("name")?.as_str()?],
        }),
        _ => return None,
    };
    if model.starts_with("claude-") && config["mode"] == "ANY" {
        config = json!({ "mode": "AUTO" });
    }
    Some(json!({ "functionCallingConfig": config }))
}

#[cfg(test)]
mod tests {
    use super::super::carry;
    use super::*;

    fn try_translate(body: Value) -> Result<Value, ProviderError> {
        try_translate_as(body, "gemini-3.5-flash-lite")
    }

    fn try_translate_as(body: Value, model: &str) -> Result<Value, ProviderError> {
        let mut body = body;
        body["model"] = json!(format!("agy-api:{model}"));
        translate_request(
            &serde_json::from_value(body).expect("request"),
            model,
            "77",
            false,
        )
    }

    fn translate(body: Value) -> Value {
        try_translate(body).unwrap_or_else(|error| panic!("{}", error.message))
    }

    fn contents(messages: Value) -> Value {
        translate(json!({ "messages": messages }))["request"]["contents"].clone()
    }

    fn refusal(body: Value) -> String {
        let error = try_translate(body).expect_err("must be refused");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        error.message
    }

    #[test]
    fn envelope_carries_model_session_and_system_instruction() {
        let envelope = translate(json!({
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=1" },
                { "type": "text", "text": "be terse" }
            ],
            "messages": [{ "role": "user", "content": "hi" }]
        }));
        assert_eq!(envelope["model"], "gemini-3.5-flash-lite");
        assert_eq!(envelope["userAgent"], "antigravity");
        assert_eq!(envelope["requestType"], "agent");
        let request_id = envelope["requestId"].as_str().unwrap();
        assert!(
            uuid::Uuid::parse_str(request_id.strip_prefix("agent-").unwrap()).is_ok(),
            "{request_id}"
        );
        assert_eq!(
            envelope["request"],
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }],
                "sessionId": "77",
                "systemInstruction": { "parts": [{ "text": "be terse" }] }
            })
        );
        let bare = translate(json!({ "messages": [{ "role": "user", "content": "hi" }] }));
        assert!(bare["request"].get("systemInstruction").is_none());
    }

    fn system_as_user(body: Value) -> Value {
        let mut body = body;
        body["model"] = json!("agy-api:gemini-3.5-flash-lite");
        translate_request(
            &serde_json::from_value(body).expect("request"),
            "gemini-3.5-flash-lite",
            "77",
            true,
        )
        .unwrap_or_else(|error| panic!("{}", error.message))
    }

    #[test]
    fn system_as_user_leads_the_first_user_turn_instead_of_system_instruction() {
        let envelope = system_as_user(json!({
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=1" },
                { "type": "text", "text": "be terse" }
            ],
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": "hello" }
            ]
        }));
        assert!(envelope["request"].get("systemInstruction").is_none());
        assert_eq!(
            envelope["request"]["contents"],
            json!([
                { "role": "user", "parts": [{ "text": "be terse" }, { "text": "hi" }] },
                { "role": "model", "parts": [{ "text": "hello" }] }
            ])
        );
    }

    #[test]
    fn system_as_user_opens_a_user_turn_ahead_of_a_leading_model_turn() {
        let envelope = system_as_user(json!({
            "system": "be terse",
            "messages": [
                { "role": "assistant", "content": "earlier" },
                { "role": "user", "content": "go on" }
            ]
        }));
        assert!(envelope["request"].get("systemInstruction").is_none());
        assert_eq!(
            envelope["request"]["contents"],
            json!([
                { "role": "user", "parts": [{ "text": "be terse" }] },
                { "role": "model", "parts": [{ "text": "earlier" }] },
                { "role": "user", "parts": [{ "text": "go on" }] }
            ])
        );
    }

    #[test]
    fn system_as_user_without_a_system_prompt_changes_nothing() {
        let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        assert_eq!(
            system_as_user(body.clone())["request"],
            translate(body)["request"]
        );
    }

    #[test]
    fn consecutive_turns_of_one_role_merge() {
        assert_eq!(
            contents(json!([
                { "role": "user", "content": "a" },
                { "role": "user", "content": [{ "type": "text", "text": "b" }] },
                { "role": "assistant", "content": "c" },
                { "role": "assistant", "content": [{ "type": "text", "text": "d" }] }
            ])),
            json!([
                { "role": "user", "parts": [{ "text": "a" }, { "text": "b" }] },
                { "role": "model", "parts": [{ "text": "c" }, { "text": "d" }] }
            ])
        );
    }

    #[test]
    fn tool_results_answer_their_calls_by_the_name_in_history() {
        let turns = contents(json!([
            { "role": "user", "content": "find it" },
            { "role": "assistant", "content": [
                { "type": "text", "text": "checking" },
                { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "/a" } },
                { "type": "tool_use", "id": "t2", "name": "Grep", "input": { "pattern": "x" } }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t2", "is_error": true,
                  "content": [{ "type": "text", "text": "no match" }] },
                { "type": "tool_result", "tool_use_id": "t1", "content": "contents" },
                { "type": "text", "text": "go on" }
            ]}
        ]));
        assert_eq!(
            turns[1]["parts"],
            json!([
                { "text": "checking" },
                { "functionCall": { "name": "Read", "args": { "file_path": "/a" }, "id": "t1" },
                  "thoughtSignature": FOREIGN_CALL_SIGNATURE },
                { "functionCall": { "name": "Grep", "args": { "pattern": "x" }, "id": "t2" } }
            ])
        );
        assert_eq!(
            turns[2]["parts"],
            json!([
                { "functionResponse": { "name": "Grep", "id": "t2", "response": { "error": "no match" } } },
                { "functionResponse": { "name": "Read", "id": "t1", "response": { "output": "contents" } } },
                { "text": "go on" }
            ])
        );
    }

    #[test]
    fn a_tool_result_with_no_earlier_call_is_refused() {
        let message = refusal(json!({ "messages": [{ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "ghost", "content": "x" }
        ]}]}));
        assert!(message.contains("ghost"), "{message}");
    }

    #[test]
    fn images_become_inline_data_and_tool_result_images_follow_the_results() {
        let png = |data: &str| json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": data } });
        let turns = contents(json!([
            { "role": "user", "content": [{ "type": "text", "text": "what" }, png("QUJD")] },
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "t1", "name": "Read", "input": {} }
            ]},
            { "role": "user", "content": [
                { "type": "text", "text": "explain" },
                { "type": "tool_result", "tool_use_id": "t1", "content": [
                    { "type": "text", "text": "shot" },
                    { "type": "tool_reference", "tool_name": "Read" },
                    png("REVG")
                ]}
            ]}
        ]));
        assert_eq!(
            turns[0]["parts"],
            json!([{ "text": "what" }, { "inlineData": { "mimeType": "image/png", "data": "QUJD" } }])
        );
        assert_eq!(
            turns[2]["parts"],
            json!([
                { "functionResponse": { "name": "Read", "id": "t1", "response": {
                    "output": format!("shot\n{}", tool_reference_text("Read"))
                }}},
                { "inlineData": { "mimeType": "image/png", "data": "REVG" } },
                { "text": "explain" }
            ])
        );
    }

    #[test]
    fn only_this_backends_reasoning_replays_and_never_as_visible_text() {
        let own = ProxyReasoning::AgyApi.sign("msg_1", 0);
        for signature in [
            json!(own),
            json!(ProxyReasoning::Agy.sign("msg_1", 0)),
            json!(ProxyReasoning::Gemini.sign("msg_1", 0)),
            json!("EqQBsig=="),
            json!(""),
            Value::Null,
        ] {
            let turns = contents(json!([
                { "role": "user", "content": "q" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "step one", "signature": signature },
                    { "type": "text", "text": "answer" }
                ]}
            ]));
            let expected = if signature == json!(own) {
                json!([{ "thought": true, "text": "step one" }, { "text": "answer" }])
            } else {
                json!([{ "text": "answer" }])
            };
            assert_eq!(turns[1]["parts"], expected, "{signature}");
        }
    }

    #[test]
    fn an_assistant_turn_left_empty_by_dropped_thinking_never_reaches_the_wire() {
        assert_eq!(
            contents(json!([
                { "role": "user", "content": "q" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "foreign", "signature": "EqQBsig==" },
                    { "type": "redacted_thinking", "data": "opaque" }
                ]},
                { "role": "user", "content": "again" }
            ])),
            json!([{ "role": "user", "parts": [{ "text": "q" }, { "text": "again" }] }])
        );
    }

    #[test]
    fn carried_signatures_return_to_the_part_they_rode_on() {
        let call = carry(SignedPart::FunctionCall, "SIG_CALL");
        let text = carry(SignedPart::Text, "SIG_TEXT");
        let turns = contents(json!([
            { "role": "user", "content": "q" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "", "signature": call },
                { "type": "tool_use", "id": "a", "name": "Read", "input": {} },
                { "type": "tool_use", "id": "b", "name": "Read", "input": {} }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "a", "content": "1" },
                { "type": "tool_result", "tool_use_id": "b", "content": "2" }
            ]},
            { "role": "assistant", "content": [
                { "type": "text", "text": "both read" },
                { "type": "thinking", "thinking": "", "signature": text },
                { "type": "thinking", "thinking": "", "signature": carry(SignedPart::FunctionCall, "SIG_UNUSED") }
            ]}
        ]));
        assert_eq!(
            turns[1]["parts"],
            json!([
                { "functionCall": { "name": "Read", "args": {}, "id": "a" }, "thoughtSignature": "SIG_CALL" },
                { "functionCall": { "name": "Read", "args": {}, "id": "b" } }
            ])
        );
        assert_eq!(
            turns[3]["parts"],
            json!([{ "text": "both read" }, { "text": "", "thoughtSignature": "SIG_TEXT" }])
        );
    }

    #[test]
    fn tools_are_declared_verbatim_and_server_tools_are_left_out() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": { "limit": { "type": "integer", "exclusiveMinimum": 0 } }
        });
        let request = &translate(json!({
            "tools": [
                { "name": "Read", "description": "read a file", "input_schema": schema },
                { "name": "Ping", "input_schema": { "type": "object" } },
                { "type": "web_search_20250305", "name": "web_search", "max_uses": 5 },
                { "type": "advisor_20260301", "name": "advisor", "model": "claude-opus-5" }
            ],
            "tool_choice": { "type": "auto" },
            "messages": [{ "role": "user", "content": "hi" }]
        }))["request"];
        assert_eq!(
            request["tools"],
            json!([{ "functionDeclarations": [
                { "name": "Read", "description": "read a file", "parametersJsonSchema": schema },
                { "name": "Ping", "parametersJsonSchema": { "type": "object" } }
            ]}])
        );
        let server_only = &translate(json!({
            "tools": [{ "type": "web_search_20250305", "name": "web_search" }],
            "tool_choice": { "type": "any" },
            "messages": [{ "role": "user", "content": "hi" }]
        }))["request"];
        assert!(server_only.get("tools").is_none(), "{server_only}");
        assert!(server_only.get("toolConfig").is_none(), "{server_only}");
    }

    #[test]
    fn tool_choice_maps_to_function_calling_config() {
        for (choice, expected) in [
            (json!({ "type": "auto" }), json!({ "mode": "AUTO" })),
            (json!({ "type": "any" }), json!({ "mode": "ANY" })),
            (json!({ "type": "none" }), json!({ "mode": "NONE" })),
            (
                json!({ "type": "tool", "name": "Read", "disable_parallel_tool_use": true }),
                json!({ "mode": "ANY", "allowedFunctionNames": ["Read"] }),
            ),
        ] {
            let request = &translate(json!({
                "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
                "tool_choice": choice,
                "messages": [{ "role": "user", "content": "hi" }]
            }))["request"];
            assert_eq!(
                request["toolConfig"],
                json!({ "functionCallingConfig": expected }),
                "{choice}"
            );
        }
        let unset = &translate(json!({
            "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
            "messages": [{ "role": "user", "content": "hi" }]
        }))["request"];
        assert!(unset.get("toolConfig").is_none());
    }

    #[test]
    fn forced_tool_choice_stays_advisory_on_claude_models() {
        let mode = |model: &str, choice: Value| {
            try_translate_as(
                json!({
                    "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
                    "tool_choice": choice,
                    "messages": [{ "role": "user", "content": "hi" }]
                }),
                model,
            )
            .unwrap()["request"]["toolConfig"]["functionCallingConfig"]["mode"]
                .clone()
        };
        for choice in [
            json!({ "type": "any" }),
            json!({ "type": "tool", "name": "Read" }),
        ] {
            assert_eq!(
                mode("claude-sonnet-5-5-low", choice.clone()),
                "AUTO",
                "{choice}"
            );
            assert_eq!(
                mode("gemini-3.5-flash-lite", choice.clone()),
                "ANY",
                "{choice}"
            );
        }
        assert_eq!(
            mode("claude-sonnet-5-5-low", json!({ "type": "none" })),
            "NONE"
        );
    }

    #[test]
    fn generation_config_carries_limits_sampling_and_thinking() {
        let request = &translate(json!({
            "max_tokens": 512, "temperature": 0.2, "top_p": 0.9, "top_k": 40,
            "stop_sequences": ["END"], "thinking": { "type": "enabled", "budget_tokens": 2048 },
            "messages": [{ "role": "user", "content": "hi" }]
        }))["request"];
        assert_eq!(
            request["generationConfig"],
            json!({
                "maxOutputTokens": 512, "temperature": 0.2, "topP": 0.9, "topK": 40,
                "stopSequences": ["END"], "thinkingConfig": { "includeThoughts": true }
            })
        );
        for (thinking, include) in [
            (json!({ "type": "adaptive" }), true),
            (json!({ "type": "disabled" }), false),
        ] {
            let config = &translate(json!({
                "max_tokens": 64, "thinking": thinking,
                "messages": [{ "role": "user", "content": "hi" }]
            }))["request"]["generationConfig"];
            assert_eq!(
                config.get("thinkingConfig").is_some(),
                include,
                "{thinking}"
            );
        }
        let unset =
            &translate(json!({ "messages": [{ "role": "user", "content": "hi" }] }))["request"];
        assert!(unset.get("generationConfig").is_none(), "{unset}");
    }

    #[test]
    fn unsupported_content_is_refused_before_anything_is_sent() {
        let user = |block: Value| json!({ "messages": [{ "role": "user", "content": [block] }] });
        assert_eq!(
            refusal(user(json!({ "type": "audio", "source": {} }))),
            "agy-api does not support audio content in user messages"
        );
        assert_eq!(
            refusal(user(
                json!({ "type": "image", "source": { "type": "url", "url": "https://example.invalid/a.png" } })
            )),
            "agy-api does not support url image content"
        );
        assert_eq!(
            refusal(user(
                json!({ "type": "document", "source": { "type": "text", "data": "x" } })
            )),
            "agy-api does not support document content in user messages"
        );
        let with_result = |document: Value| {
            json!({ "messages": [
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "Read", "input": {} }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": [document] }] }
            ]})
        };
        let pdf = json!({ "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": "JVBERg==" } });
        assert!(try_translate(with_result(pdf)).is_err());
        let text = json!({ "type": "document", "title": "notes", "source": { "type": "text", "media_type": "text/plain", "data": "plain words" } });
        let turns = translate(with_result(text))["request"]["contents"].clone();
        assert_eq!(
            turns[1]["parts"][0]["functionResponse"]["response"]["output"],
            "Document title: notes\nplain words"
        );
    }
}
