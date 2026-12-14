//! Spike: the OpenRouter row of the vendor table served through the `opencode-ai` crate
//! as `oc-openrouter/<model>`. Anthropic Messages in, crate types out; crate events in,
//! Anthropic SSE out.

use crate::anthropic::{CountTokensResponse, MessagesRequest, accumulate_response, json_error};
use crate::provider::{Availability, CliHandlers, Provider as ProxyProvider, RequestContext};
use crate::providers::openai_vendors::OPENROUTER;
use crate::providers::translate_shared::{ProxyReasoning, is_anthropic_advisor_tool};
use anyhow::{anyhow, bail};
use async_trait::async_trait;
use axum::{
    Json,
    body::Body,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use opencode_ai::*;
use serde_json::{Value, json};
use std::collections::HashMap;

pub const NAME: &str = "oc-openrouter";
pub const PREFIX: &str = "oc-openrouter/";

pub struct OpencodeProvider;

fn client() -> &'static Client {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(Client::default_http)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn cached<T>(block: &Value, part: T, cache: impl Fn(T, CacheHint) -> T) -> T {
    if block.get("cache_control").is_some() {
        cache(part, CacheHint::ephemeral())
    } else {
        part
    }
}

fn blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(items) => items.clone(),
        _ => Vec::new(),
    }
}

fn tool_result(block: &Value, names: &HashMap<String, String>) -> anyhow::Result<Message> {
    let id = text(&block["tool_use_id"]);
    let mut out = String::new();
    for part in blocks(&block["content"]) {
        match part["type"].as_str() {
            Some("text") => out.push_str(part["text"].as_str().unwrap_or_default()),
            other => bail!("{NAME}: unsupported tool_result content {other:?}"),
        }
    }
    let value = if block["is_error"] == true {
        ToolResultValue::error(out)
    } else {
        ToolResultValue::text(out)
    };
    let name = names.get(&id).cloned().unwrap_or_default();
    Ok(Message::tool(ToolResultPart::new(id, name, value)))
}

fn translate(body: &MessagesRequest) -> anyhow::Result<Request> {
    let model_id = body
        .model
        .as_deref()
        .and_then(|m| m.strip_prefix(PREFIX))
        .ok_or_else(|| anyhow!("{NAME}: model must start with {PREFIX}"))?;
    let key = OPENROUTER
        .api_key()
        .ok_or_else(|| anyhow!("no {} API key is configured", OPENROUTER.label))?;
    let model = Provider::builder("openrouter")
        .base_url(crate::config::openai_vendor_base_url(&OPENROUTER))
        .api(apis::chat_completions())
        .header(
            "user-agent",
            concat!("cc-proxy/", env!("CARGO_PKG_VERSION")),
        )
        .build()?
        .api_key(key)
        .try_model(model_id)?;

    let mut names = HashMap::new();
    let mut messages = Vec::new();
    for message in &body.messages {
        if message.role == "assistant" {
            let mut parts = Vec::new();
            for block in blocks(&message.content) {
                match block["type"].as_str() {
                    Some("text") => parts.push(AssistantContentPart::Text(TextPart::new(text(
                        &block["text"],
                    )))),
                    Some("tool_use") => {
                        let (id, name) = (text(&block["id"]), text(&block["name"]));
                        names.insert(id.clone(), name.clone());
                        parts.push(AssistantContentPart::ToolCall(ToolCallPart::new(
                            id,
                            name,
                            block["input"].clone(),
                        )));
                    }
                    Some("thinking" | "redacted_thinking") => {}
                    other => bail!("{NAME}: unsupported assistant block {other:?}"),
                }
            }
            messages.push(Message::assistant_parts(parts));
            continue;
        }
        let mut parts = Vec::new();
        for block in blocks(&message.content) {
            match block["type"].as_str() {
                Some("text") => parts.push(UserContentPart::Text(cached(
                    &block,
                    TextPart::new(text(&block["text"])),
                    TextPart::cache,
                ))),
                Some("image") if block["source"]["type"] == "base64" => parts.push(
                    UserContentPart::Media(MediaPart::new(MediaAsset::from_base64(
                        text(&block["source"]["data"]),
                        text(&block["source"]["media_type"]),
                    ))),
                ),
                Some("tool_result") => messages.push(tool_result(&block, &names)?),
                other => bail!("{NAME}: unsupported user block {other:?}"),
            }
        }
        if !parts.is_empty() {
            messages.push(Message::user_parts(parts));
        }
    }

    let system = blocks(body.extra.get("system").unwrap_or(&Value::Null))
        .iter()
        .map(|b| cached(b, SystemPart::new(text(&b["text"])), SystemPart::cache))
        .collect::<Vec<_>>();
    let tools = body
        .extra
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| t.get("input_schema").is_some() && !is_anthropic_advisor_tool(t))
        .map(|t| {
            ToolDefinition::new(
                text(&t["name"]),
                text(&t["description"]),
                t["input_schema"].clone(),
            )
        })
        .collect::<Vec<_>>();

    let mut request = Request::messages(model, messages).system_parts(system);
    if !tools.is_empty() {
        request = request.tools(tools);
    }
    if let Some(choice) = body.extra.get("tool_choice") {
        request = request.tool_choice(match choice["type"].as_str() {
            Some("any") => ToolChoice::required(),
            Some("none") => ToolChoice::none(),
            Some("tool") => ToolChoice::tool(text(&choice["name"])),
            _ => ToolChoice::auto(),
        });
    }
    if let Some(max) = body.max_tokens {
        request = request.max_tokens(max.into());
    }
    if let Some(t) = body.extra.get("temperature").and_then(Value::as_f64) {
        request = request.temperature(t);
    }
    Ok(request)
}

fn sse(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

struct Sse {
    id: String,
    index: usize,
    open: Option<(&'static str, String)>,
}

impl Sse {
    fn start(&mut self, out: &mut String, kind: &'static str, id: String, block: Value) {
        self.close(out);
        out.push_str(&sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": self.index, "content_block": block}),
        ));
        self.open = Some((kind, id));
    }

    fn delta(&self, out: &mut String, delta: Value) {
        out.push_str(&sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": self.index, "delta": delta}),
        ));
    }

    fn close(&mut self, out: &mut String) {
        let Some((kind, _)) = self.open.take() else {
            return;
        };
        if kind == "thinking" {
            let signature = ProxyReasoning::Gemini.sign(&self.id, self.index);
            self.delta(
                out,
                json!({"type": "signature_delta", "signature": signature}),
            );
        }
        out.push_str(&sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": self.index}),
        ));
        self.index += 1;
    }

    fn is_open(&self, kind: &str) -> bool {
        self.open.as_ref().is_some_and(|(k, _)| *k == kind)
    }

    fn on(&mut self, event: Result<StreamEvent>) -> String {
        let mut out = String::new();
        match event {
            Ok(StreamEvent::TextDelta(d)) => {
                if !self.is_open("text") {
                    self.start(&mut out, "text", d.id, json!({"type": "text", "text": ""}));
                }
                self.delta(&mut out, json!({"type": "text_delta", "text": d.text}));
            }
            Ok(StreamEvent::ReasoningDelta(d)) => {
                if !self.is_open("thinking") {
                    let block = json!({"type": "thinking", "thinking": ""});
                    self.start(&mut out, "thinking", d.id, block);
                }
                self.delta(&mut out, json!({"type": "thinking_delta", "thinking": d.text}));
            }
            Ok(StreamEvent::ToolInputStart(t)) => {
                let block = json!({"type": "tool_use", "id": t.id, "name": t.name, "input": {}});
                self.start(&mut out, "tool_use", t.id, block);
            }
            Ok(StreamEvent::ToolInputDelta(t)) => {
                self.delta(&mut out, json!({"type": "input_json_delta", "partial_json": t.text}));
            }
            Ok(StreamEvent::ToolCall(t)) => {
                if self.open.as_ref().is_some_and(|(_, id)| *id == t.id) {
                    self.close(&mut out);
                    return out;
                }
                let block = json!({"type": "tool_use", "id": t.id, "name": t.name, "input": {}});
                self.start(&mut out, "tool_use", t.id, block);
                let partial = t.input.to_string();
                self.delta(&mut out, json!({"type": "input_json_delta", "partial_json": partial}));
                self.close(&mut out);
            }
            Ok(StreamEvent::Finish(f)) => {
                self.close(&mut out);
                let stop = match f.finish.reason {
                    FinishReason::Length => "max_tokens",
                    FinishReason::ToolCalls => "tool_use",
                    _ => "end_turn",
                };
                let usage = f.usage.unwrap_or_default();
                out.push_str(&sse(
                    "message_delta",
                    json!({"type": "message_delta",
                        "delta": {"stop_reason": stop, "stop_sequence": null},
                        "usage": {"input_tokens": usage.input_tokens.unwrap_or(0),
                            "output_tokens": usage.output_tokens.unwrap_or(0),
                            "cache_read_input_tokens": usage.cache_read_input_tokens.unwrap_or(0)}}),
                ));
                out.push_str(&sse("message_stop", json!({"type": "message_stop"})));
            }
            Ok(_) => {}
            Err(error) => out.push_str(&sse(
                "error",
                json!({"type": "error", "error": {"type": "api_error", "message": error.message()}}),
            )),
        }
        out
    }
}

fn error_response(error: &AiError) -> Response {
    let (status, kind) = match error.status() {
        Some(401..=403 | 429) => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
        Some(400 | 404) => (StatusCode::BAD_REQUEST, "invalid_request_error"),
        _ => (StatusCode::BAD_GATEWAY, "api_error"),
    };
    let mut response = json_error(status, kind, error.message().to_string());
    if status == StatusCode::TOO_MANY_REQUESTS {
        let secs = error.retry_after().map_or(60, |d| d.as_secs().max(1));
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, secs.into());
    }
    response
}

#[async_trait]
impl ProxyProvider for OpencodeProvider {
    fn name(&self) -> &'static str {
        NAME
    }

    fn supported_models(&self) -> Vec<String> {
        OPENROUTER
            .models
            .iter()
            .map(|m| format!("{PREFIX}{m}"))
            .collect()
    }

    fn cli(&self) -> &'static dyn CliHandlers {
        &crate::providers::gemini::GEMINI_CLI
    }

    fn availability(&self) -> Availability {
        match OPENROUTER.configured() {
            true => Availability::Ready,
            false => Availability::unavailable(format!(
                "put a {} key in {}",
                OPENROUTER.label,
                OPENROUTER.key_path().display()
            )),
        }
    }

    async fn handle_messages(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        let request = match translate(&body) {
            Ok(request) => request,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    error.to_string(),
                );
            }
        };
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.upstream_started(&ctx.req_id);
        }
        let upstream = match client().stream(request).await {
            Ok(stream) => stream,
            Err(error) => return error_response(&error),
        };
        let model = body.model.clone().unwrap_or_default();
        let id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let start = sse(
            "message_start",
            json!({"type": "message_start", "message": {"id": id, "type": "message",
                "role": "assistant", "model": model, "content": [], "stop_reason": null,
                "stop_sequence": null, "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        );
        let mut state = Sse {
            id: id.clone(),
            index: 0,
            open: None,
        };
        let events = upstream.map(move |event| state.on(event));
        if !body.stream {
            let all: String = events.collect::<Vec<_>>().await.concat();
            return match accumulate_response((start + &all).as_bytes(), &id, &model) {
                Ok(value) => (StatusCode::OK, Json(value)).into_response(),
                Err(error) => json_error(StatusCode::BAD_GATEWAY, "api_error", error.to_string()),
            };
        }
        let stream = futures_util::stream::once(async move { start })
            .chain(events)
            .map(Ok::<_, std::convert::Infallible>);
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }

    async fn handle_count_tokens(&self, body: MessagesRequest, _ctx: RequestContext) -> Response {
        let input_tokens = crate::providers::kimi::count_tokens::count_tokens(&body);
        Json(CountTokensResponse { input_tokens }).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_events_fold_into_a_valid_anthropic_reply() {
        let mut state = Sse {
            id: "msg_1".into(),
            index: 0,
            open: None,
        };
        let events = [
            json!({"type": "reasoning-delta", "id": "r", "text": "hmm"}),
            json!({"type": "text-delta", "id": "t", "text": "Hi"}),
            json!({"type": "tool-input-start", "id": "c1", "name": "get_weather"}),
            json!({"type": "tool-input-delta", "id": "c1", "name": "get_weather", "text": "{\"city\":"}),
            json!({"type": "tool-input-delta", "id": "c1", "name": "get_weather", "text": "\"Paris\"}"}),
            json!({"type": "tool-call", "id": "c1", "name": "get_weather", "input": {"city": "Paris"}}),
            json!({"type": "finish", "reason": "tool-calls", "usage": {"inputTokens": 7, "outputTokens": 3}}),
        ];
        let sse: String = events
            .into_iter()
            .map(|e| state.on(Ok(serde_json::from_value(e).unwrap())))
            .collect();
        let reply = accumulate_response(sse.as_bytes(), "msg_1", "m").unwrap();
        let kinds: Vec<_> = reply["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["thinking", "text", "tool_use"]);
        assert_eq!(reply["content"][2]["input"], json!({"city": "Paris"}));
        assert!(ProxyReasoning::Gemini.wrote(reply["content"][0]["signature"].as_str()));
        assert_eq!(reply["stop_reason"], "tool_use");
        assert_eq!(reply["usage"]["output_tokens"], 3);
    }
}
