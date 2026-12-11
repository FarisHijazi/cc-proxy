//! API-key vendors that serve the Anthropic Messages API themselves (Z.ai GLM, MiniMax, DeepSeek):
//! the request is relayed as JSON with only the vendor's key attached. The caller's Claude
//! credentials, cookies and session headers never leave the proxy.

use async_trait::async_trait;
use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderValue, StatusCode};
use serde_json::Value;

use crate::anthropic::error::json_error;
use crate::anthropic::schema::MessagesRequest;
use crate::logging::create_logger;
use crate::provider::{Availability, CliHandlers, Provider, RequestContext};
use crate::providers::translate_shared::{ProxyReasoning, public_history_text};

/// One keyed vendor. Its keys are `<config dir>/<name>/api_key`, one per line, tried in order.
pub struct Vendor {
    pub name: &'static str,
    /// The company, in key and connection messages.
    pub vendor: &'static str,
    /// The backend's display name, in availability messages and the provider catalog.
    pub label: &'static str,
    pub default_base_url: &'static str,
    pub base_url_env: &'static str,
    /// Only what is listed; `registry::provider_for_model` routes the vendor's whole id prefix.
    pub models: &'static [&'static str],
    pub reasoning: ProxyReasoning,
    /// Vendor error codes for a spent quota, plan or balance, treated like a rejected key.
    pub unusable_codes: &'static [&'static str],
}

/// Ids Z.ai lists at `/v1/models` and answered for the owner's key on 2026-11-24.
pub static ZAI: Vendor = Vendor {
    name: "zai",
    vendor: "Z.ai",
    label: "Z.ai GLM",
    default_base_url: "https://api.z.ai/api/anthropic",
    base_url_env: "CCP_ZAI_BASE_URL",
    models: &[
        "glm-4.5",
        "glm-4.5-air",
        "glm-4.6",
        "glm-4.7",
        "glm-5",
        "glm-5-turbo",
        "glm-5.1",
        "glm-5.2",
        "glm-5.3",
        "glm-5.3-flash",
        "glm-5.4",
    ],
    reasoning: ProxyReasoning::Zai,
    unusable_codes: &["1113", "1309", "1311"],
};

/// Ids that answered on the owner's Coding Plan key on 2026-12-08. M2 and M2.1 are still
/// listed at `/v1/models` but answer 404 "no longer available (2069)".
pub static MINIMAX: Vendor = Vendor {
    name: "minimax",
    vendor: "MiniMax",
    label: "MiniMax",
    default_base_url: "https://api.minimax.io/anthropic",
    base_url_env: "CCP_MINIMAX_BASE_URL",
    models: &[
        "MiniMax-M4",
        "MiniMax-M3.1-Flash",
        "MiniMax-M3",
        "MiniMax-M2.7",
        "MiniMax-M2.7-highspeed",
        "MiniMax-M2.5",
        "MiniMax-M2.5-highspeed",
    ],
    reasoning: ProxyReasoning::Minimax,
    // platform.minimax.io/docs/api-reference/errorcode: key (1004, 2049, 2057), balance or credit
    // (1008, 2053, 2067), the 5-hour plan window (2056), model outside the plan (2061, 2068).
    unusable_codes: &[
        "1004", "1008", "2049", "2053", "2056", "2057", "2061", "2067", "2068",
    ],
};

/// Ids DeepSeek's `/models` listed and that answered on 2026-12-11.
pub static DEEPSEEK: Vendor = Vendor {
    name: "deepseek",
    vendor: "DeepSeek",
    label: "DeepSeek",
    default_base_url: "https://api.deepseek.com/anthropic",
    base_url_env: "CCP_DEEPSEEK_BASE_URL",
    models: &["deepseek-v4-pro", "deepseek-flash"],
    reasoning: ProxyReasoning::Deepseek,
    unusable_codes: &[],
};

pub const VENDORS: [&Vendor; 3] = [&ZAI, &MINIMAX, &DEEPSEEK];

/// Cooldown for a rejected key, a spent balance or a model outside the plan.
const UNUSABLE_RETRY_AFTER: &str = "300";
const RATE_LIMIT_RETRY_AFTER: &str = "5";

impl Vendor {
    fn key_path(&self) -> std::path::PathBuf {
        crate::paths::vendor_api_key_file(&crate::paths::DirResolverEnv::default(), self.name)
    }

    fn api_keys(&self) -> Vec<String> {
        read_keys(&self.key_path())
    }
}

fn read_keys(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

pub struct KeyedProvider {
    vendor: &'static Vendor,
    client: reqwest::Client,
    base_url: String,
}

impl KeyedProvider {
    pub fn new(vendor: &'static Vendor) -> Self {
        Self {
            vendor,
            client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .read_timeout(std::time::Duration::from_secs(300))
                .build()
                .unwrap_or_else(|_| panic!("failed to build {} client", vendor.vendor)),
            base_url: crate::config::keyed_base_url(vendor)
                .trim_end_matches('/')
                .to_string(),
        }
    }

    async fn relay(&self, path: &str, body: MessagesRequest, ctx: RequestContext) -> Response {
        let vendor = self.vendor;
        let keys = vendor.api_keys();
        if keys.is_empty() {
            return unusable(&format!("no {} API key is configured", vendor.vendor));
        }
        let mut request = match serde_json::to_value(&body) {
            Ok(value) => value,
            Err(error) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    error.to_string(),
                );
            }
        };
        prepare_request(&mut request, vendor.reasoning);
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.upstream_started(&ctx.req_id);
        }
        let headers = ctx.passthrough.as_ref().map(|p| &p.headers);
        let header = |name: &str| headers.and_then(|h| h.get(name)).cloned();
        let mut upstream = None;
        for (index, key) in keys.iter().enumerate() {
            let mut outgoing = self
                .client
                .post(format!("{}{path}", self.base_url))
                .header("x-api-key", key)
                .header(
                    "anthropic-version",
                    header("anthropic-version").unwrap_or(HeaderValue::from_static("2023-06-01")),
                )
                .json(&request);
            if let Some(beta) = header("anthropic-beta") {
                outgoing = outgoing.header("anthropic-beta", beta);
            }
            let reply = match outgoing.send().await {
                Ok(response) => response,
                Err(_) => {
                    return json_error(
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        format!("{} upstream connection failed", vendor.vendor),
                    );
                }
            };
            let status = reply.status();
            if status.is_success() {
                upstream = Some(reply);
                break;
            }
            let retry_after = reply.headers().get(http::header::RETRY_AFTER).cloned();
            let text = reply.text().await.unwrap_or_default();
            let error = upstream_error(vendor, status, &text, retry_after, &ctx.req_id);
            let next_key = index + 1 < keys.len();
            if !(next_key && error.status() == StatusCode::TOO_MANY_REQUESTS) {
                return error;
            }
        }
        let Some(upstream) = upstream else {
            return unusable(&format!("no {} API key answered", vendor.vendor));
        };
        let status = upstream.status();
        let content_type = upstream
            .headers()
            .get(http::header::CONTENT_TYPE)
            .cloned()
            .unwrap_or(HeaderValue::from_static("application/json"));
        let streamed = content_type
            .to_str()
            .is_ok_and(|value| value.starts_with("text/event-stream"));
        let body = if streamed {
            let mut lines = LineMarker::new(vendor.reasoning);
            let stream = upstream.bytes_stream().map(move |chunk| {
                chunk
                    .map(|bytes| lines.push(&bytes))
                    .map_err(std::io::Error::other)
            });
            Body::from_stream(stream)
        } else {
            match upstream.bytes().await {
                Ok(bytes) => Body::from(mark_json(&bytes, vendor.reasoning)),
                Err(_) => {
                    return json_error(
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        format!("{} upstream response was interrupted", vendor.vendor),
                    );
                }
            }
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        response
            .headers_mut()
            .insert(http::header::CONTENT_TYPE, content_type);
        response
    }
}

/// The vendor's own reasoning signatures go back to it unwrapped; `max_tokens` is omitted when unset.
/// Vendors parse Anthropic's schema strictly (DeepSeek answers 422 to `advisor_20260301`), and none can run
/// Anthropic's hosted tools, so only the client's own tools go out and a hosted call already in the history
/// is replayed as its public text.
fn prepare_request(request: &mut Value, reasoning: ProxyReasoning) {
    if let Some(object) = request.as_object_mut() {
        if object.get("max_tokens").is_some_and(Value::is_null) {
            object.remove("max_tokens");
        }
        if let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| {
                tool.get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| kind == "custom")
            });
            if tools.is_empty() {
                object.remove("tools");
            }
        }
    }
    let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let prefix = reasoning.prefix();
    for block in messages
        .iter_mut()
        .filter_map(|message| message.get_mut("content")?.as_array_mut())
        .flatten()
    {
        if let Some(text) = public_history_text(block) {
            *block = serde_json::json!({ "type": "text", "text": text });
        }
        if let Some(Value::String(signature)) = block.get_mut("signature")
            && let Some(own) = signature.strip_prefix(prefix)
        {
            *signature = own.to_string();
        }
    }
}

/// Mark the vendor's reasoning signatures as this proxy's, so Anthropic never receives one
/// (it rejects a signature it did not issue) and the vendor gets its own back.
fn mark_signatures(value: &mut Value, reasoning: ProxyReasoning) {
    match value {
        Value::Object(object) => {
            let signed = matches!(
                object.get("type").and_then(Value::as_str),
                Some("thinking" | "signature_delta")
            );
            for (key, child) in object.iter_mut() {
                match child {
                    Value::String(signature)
                        if signed && key == "signature" && !signature.is_empty() =>
                    {
                        *signature = format!("{}{signature}", reasoning.prefix());
                    }
                    _ => mark_signatures(child, reasoning),
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| mark_signatures(item, reasoning)),
        _ => {}
    }
}

fn mark_json(bytes: &[u8], reasoning: ProxyReasoning) -> Bytes {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(mut value) => {
            mark_signatures(&mut value, reasoning);
            serde_json::to_vec(&value).map_or_else(|_| Bytes::copy_from_slice(bytes), Bytes::from)
        }
        Err(_) => Bytes::copy_from_slice(bytes),
    }
}

/// Rewrites signed SSE `data:` lines as they complete; everything else passes through.
struct LineMarker {
    reasoning: ProxyReasoning,
    pending: Vec<u8>,
    signed_blocks: std::collections::HashSet<u64>,
}

impl LineMarker {
    fn new(reasoning: ProxyReasoning) -> Self {
        Self {
            reasoning,
            pending: Vec::new(),
            signed_blocks: std::collections::HashSet::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Bytes {
        self.pending.extend_from_slice(chunk);
        let Some(end) = self.pending.iter().rposition(|byte| *byte == b'\n') else {
            return Bytes::new();
        };
        let complete: Vec<u8> = self.pending.drain(..=end).collect();
        let mut out = Vec::with_capacity(complete.len());
        for line in complete.split_inclusive(|byte| *byte == b'\n') {
            out.extend_from_slice(&self.mark_line(line));
        }
        Bytes::from(out)
    }

    fn mark_line(&mut self, line: &[u8]) -> Vec<u8> {
        let Some(data) = line.strip_prefix(b"data:") else {
            return line.to_vec();
        };
        if !data.windows(11).any(|window| window == b"\"signature\"") {
            return line.to_vec();
        }
        let ending = if line.ends_with(b"\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        match serde_json::from_slice::<Value>(data) {
            Ok(mut value) => {
                let index = value["index"].as_u64();
                let block = match value["type"].as_str() {
                    Some("content_block_start") => value.get_mut("content_block"),
                    Some("content_block_delta") => value.get_mut("delta"),
                    _ => None,
                };
                if let (Some(index), Some(block)) = (index, block)
                    && matches!(block["type"].as_str(), Some("thinking" | "signature_delta"))
                    && block["signature"].as_str().is_some_and(|s| !s.is_empty())
                    && self.signed_blocks.insert(index)
                {
                    mark_signatures(block, self.reasoning);
                }
                format!("data: {value}{ending}").into_bytes()
            }
            Err(_) => line.to_vec(),
        }
    }
}

/// A bad key (401-403) and the vendor's quota, plan and balance codes (Z.ai sends them as
/// 429 with `error.code`; MiniMax ends `error.message` with `(code)`) all become a plain 429
/// so the fallback chain answers instead; the vendor's billing text is logged, never shown.
fn upstream_error(
    vendor: &Vendor,
    status: StatusCode,
    text: &str,
    retry_after: Option<HeaderValue>,
    req_id: &str,
) -> Response {
    let code = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|reply| error_code(&reply["error"]));
    let unusable = matches!(status.as_u16(), 401..=403)
        || code
            .as_deref()
            .is_some_and(|code| vendor.unusable_codes.contains(&code));
    if !unusable && status != StatusCode::TOO_MANY_REQUESTS {
        if status.is_server_error() {
            return json_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                format!("{} upstream error", vendor.vendor),
            );
        }
        let mut response = Response::new(Body::from(text.to_string()));
        *response.status_mut() = status;
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return response;
    }
    let mut fields = serde_json::Map::new();
    fields.insert("reqId".into(), Value::String(req_id.to_string()));
    fields.insert("status".into(), Value::from(status.as_u16()));
    fields.insert(
        format!("{}Error", vendor.name),
        code.clone().map_or(Value::Null, Value::String),
    );
    create_logger(vendor.name).warn(&format!("{} unavailable", vendor.name), Some(fields));
    let mut response = if unusable {
        unusable_response(&format!(
            "{} is unavailable for this key (credential, plan or balance)",
            vendor.label
        ))
    } else {
        json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            format!("{} is rate limited", vendor.label),
        )
    };
    let retry_after = match (unusable, retry_after) {
        (false, Some(value)) => value,
        (false, None) => HeaderValue::from_static(RATE_LIMIT_RETRY_AFTER),
        (true, _) => HeaderValue::from_static(UNUSABLE_RETRY_AFTER),
    };
    response
        .headers_mut()
        .insert(http::header::RETRY_AFTER, retry_after);
    response
}

fn error_code(error: &Value) -> Option<String> {
    match &error["code"] {
        Value::String(code) => return Some(code.clone()),
        Value::Number(code) => return Some(code.to_string()),
        _ => {}
    }
    let digits = error["message"]
        .as_str()?
        .trim_end()
        .strip_suffix(')')?
        .rsplit_once('(')?
        .1;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.to_string())
}

fn unusable_response(message: &str) -> Response {
    json_error(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", message)
}

fn unusable(message: &str) -> Response {
    let mut response = unusable_response(message);
    response.headers_mut().insert(
        http::header::RETRY_AFTER,
        HeaderValue::from_static(UNUSABLE_RETRY_AFTER),
    );
    response
}

#[async_trait]
impl Provider for KeyedProvider {
    fn preserves_native_tool_documents(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        self.vendor.name
    }

    fn supported_models(&self) -> Vec<String> {
        self.vendor
            .models
            .iter()
            .map(|model| (*model).to_string())
            .collect()
    }

    fn cli(&self) -> &'static dyn CliHandlers {
        self.vendor
    }

    fn availability(&self) -> Availability {
        let path = self.vendor.key_path();
        Availability::from_file(
            &path,
            format!("put a {} API key in {}", self.vendor.vendor, path.display()),
        )
    }

    async fn handle_messages(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        self.relay("/v1/messages", body, ctx).await
    }

    async fn handle_count_tokens(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        self.relay("/v1/messages/count_tokens", body, ctx).await
    }
}

impl CliHandlers for Vendor {
    fn login(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "{} uses an API key: write it to {} (mode 600)",
            self.vendor,
            self.key_path().display()
        )
    }
    fn device(&self) -> anyhow::Result<()> {
        self.login()
    }
    fn status(&self) -> anyhow::Result<()> {
        println!("Key path: {}", self.key_path().display());
        println!("Keys configured: {}", self.api_keys().len());
        Ok(())
    }
    fn logout(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "Delete {} to remove the {} key",
            self.key_path().display(),
            self.vendor
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn own_signatures_round_trip_and_mark_as_proxy_reasoning() {
        let mut reply = json!({"content": [
            {"type": "thinking", "thinking": "t", "signature": "aa7681f1ff8c44bc"},
            {"type": "text", "text": "pong", "signature": "untouched"}
        ]});
        mark_signatures(&mut reply, ProxyReasoning::Zai);
        let marked = reply["content"][0]["signature"].as_str().unwrap();
        assert_eq!(ProxyReasoning::of(marked), Some(ProxyReasoning::Zai));
        assert_eq!(reply["content"][1]["signature"], "untouched");

        let mut request = json!({"model": "glm-4.6", "max_tokens": null, "messages": [
            {"role": "assistant", "content": [reply["content"][0].clone()]}
        ]});
        prepare_request(&mut request, ProxyReasoning::Zai);
        assert_eq!(
            request["messages"][0]["content"][0]["signature"],
            "aa7681f1ff8c44bc"
        );
        assert!(request.get("max_tokens").is_none());
    }

    #[test]
    fn only_the_clients_own_tools_go_out_and_hosted_history_is_text() {
        let call =
            json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "advisor", "input": {}});
        let mut request = json!({"model": "deepseek-v4-pro", "tools": [
            {"name": "Bash", "description": "run", "input_schema": {"type": "object"}},
            {"type": "custom", "name": "Read", "description": "read", "input_schema": {"type": "object"}},
            {"type": "advisor_20260301", "name": "advisor"},
            {"type": "web_search_20250305", "name": "web_search", "max_uses": 3}
        ], "messages": [
            {"role": "assistant", "content": [call.clone()]},
            {"role": "user", "content": [
                {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_1", "content": {"encrypted_content": "opaque"}},
                {"type": "text", "text": "thanks"}
            ]}
        ]});
        prepare_request(&mut request, ProxyReasoning::Deepseek);
        assert_eq!(
            request["tools"],
            json!([
                {"name": "Bash", "description": "run", "input_schema": {"type": "object"}},
                {"type": "custom", "name": "Read", "description": "read", "input_schema": {"type": "object"}}
            ])
        );
        assert_eq!(request["messages"][0]["content"][0]["type"], "text");
        assert!(
            request["messages"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("srvtoolu_1")
        );
        let result = &request["messages"][1]["content"][0];
        assert_eq!(result["type"], "text");
        let public = result["text"].as_str().unwrap();
        assert!(public.contains("srvtoolu_1") && !public.contains("encrypted_content"));
        assert_eq!(request["messages"][1]["content"][1]["text"], "thanks");

        let mut hosted_only =
            json!({"tools": [{"type": "advisor_20260301", "name": "advisor"}], "messages": []});
        prepare_request(&mut hosted_only, ProxyReasoning::Zai);
        assert!(hosted_only.get("tools").is_none());
    }

    #[test]
    fn each_vendor_marks_and_unwraps_only_its_own_signatures() {
        let signature = "3f".repeat(32);
        let mut reply =
            json!({"content": [{"type": "thinking", "thinking": "t", "signature": signature}]});
        mark_signatures(&mut reply, MINIMAX.reasoning);
        let marked = reply["content"][0]["signature"].as_str().unwrap();
        assert_eq!(marked, format!("ccp:minimax:v1:{signature}"));
        assert_eq!(ProxyReasoning::of(marked), Some(ProxyReasoning::Minimax));

        let request =
            json!({"messages": [{"role": "assistant", "content": [reply["content"][0].clone()]}]});
        let mut for_zai = request.clone();
        prepare_request(&mut for_zai, ZAI.reasoning);
        assert_eq!(for_zai, request);
        let mut for_minimax = request;
        prepare_request(&mut for_minimax, MINIMAX.reasoning);
        assert_eq!(
            for_minimax["messages"][0]["content"][0]["signature"],
            signature
        );
    }

    #[test]
    fn sse_signature_lines_are_marked_across_chunk_boundaries() {
        let mut marker = LineMarker::new(ProxyReasoning::Zai);
        let first = marker.push(b"event: content_block_delta\ndata: {\"type\": \"content_block_delta\", \"index\": 0, \"delta\": {\"type\": \"signature_delta\", \"sig");
        let second = marker.push(b"nature\": \"abc\"}}\n\ndata: {\"type\": \"ping\"}\n");
        let text = String::from_utf8([first, second].concat()).unwrap();
        assert!(text.starts_with("event: content_block_delta\n"));
        let data: Value = serde_json::from_str(
            text.lines()
                .find(|line| line.contains("signature"))
                .unwrap()
                .strip_prefix("data: ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(data["delta"]["signature"], "ccp:zai:v1:abc");
        assert!(text.ends_with("\n\ndata: {\"type\": \"ping\"}\n"));
    }

    #[test]
    fn split_signature_is_prefixed_once_per_block_and_round_trips() {
        for initial in ["", "start"] {
            let mut marker = LineMarker::new(ProxyReasoning::Zai);
            let mut signatures = [String::new(), String::new()];
            for index in [0, 1] {
                let events = [
                    json!({"type":"content_block_start", "index":index,
                        "content_block":{"type":"thinking", "thinking":"", "signature":initial}}),
                    json!({"type":"content_block_delta", "index":index,
                        "delta":{"type":"signature_delta", "signature":"abc"}}),
                    json!({"type":"content_block_delta", "index":index,
                        "delta":{"type":"signature_delta", "signature":"def"}}),
                ];
                for event in events {
                    let bytes = marker.push(format!("data: {event}\n\n").as_bytes());
                    let text = String::from_utf8(bytes.to_vec()).unwrap();
                    let parsed: Value =
                        serde_json::from_str(text.trim().strip_prefix("data: ").unwrap()).unwrap();
                    signatures[index] += parsed["content_block"]["signature"]
                        .as_str()
                        .or_else(|| parsed["delta"]["signature"].as_str())
                        .unwrap();
                }
            }
            for signature in signatures {
                assert_eq!(signature, format!("ccp:zai:v1:{initial}abcdef"));
                let mut request = json!({"messages":[{"role":"assistant", "content":[
                    {"type":"thinking", "thinking":"t", "signature":signature}
                ]}]});
                prepare_request(&mut request, ProxyReasoning::Zai);
                assert_eq!(
                    request["messages"][0]["content"][0]["signature"],
                    format!("{initial}abcdef")
                );
            }
        }
    }

    async fn error_parts(status: u16, body: Value) -> (StatusCode, Option<String>, String) {
        vendor_error_parts(&ZAI, status, body).await
    }

    async fn vendor_error_parts(
        vendor: &Vendor,
        status: u16,
        body: Value,
    ) -> (StatusCode, Option<String>, String) {
        let response = upstream_error(
            vendor,
            StatusCode::from_u16(status).unwrap(),
            &body.to_string(),
            None,
            "req",
        );
        let status = response.status();
        let retry = response
            .headers()
            .get(http::header::RETRY_AFTER)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, retry, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn billing_and_credential_failures_become_a_plain_rate_limit() {
        for (status, code) in [(429, "1113"), (429, "1309"), (429, "1311"), (401, "401")] {
            let body = json!({"error": {"type": "rate_limit_error", "code": code,
                "message": "Insufficient balance or no resource package. Please recharge."}});
            let (status, retry, text) = error_parts(status, body).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{code}");
            assert_eq!(retry.as_deref(), Some(UNUSABLE_RETRY_AFTER));
            assert!(!text.contains("recharge"), "{text}");
        }
        let (status, retry, _) = error_parts(429, json!({"error": {"code": "1302"}})).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry.as_deref(), Some(RATE_LIMIT_RETRY_AFTER));
    }

    #[tokio::test]
    async fn minimax_codes_in_the_message_tail_decide_the_failure_class() {
        let reply = |kind: &str, message: &str| {
            json!({"type": "error",
            "error": {"type": kind, "message": message}, "request_id": "r"})
        };
        for (status, message) in [
            (429, "insufficient balance, please recharge (1008)"),
            (429, "usage limit exceeded, please recharge (2056)"),
            (
                401,
                "login fail: Please carry the API secret key in the 'X-Api-Key' field",
            ),
        ] {
            let (status, retry, text) =
                vendor_error_parts(&MINIMAX, status, reply("rate_limit_error", message)).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{message}");
            assert_eq!(retry.as_deref(), Some(UNUSABLE_RETRY_AFTER));
            assert!(text.contains("MiniMax is unavailable"), "{text}");
            assert!(!text.contains("recharge"), "{text}");
        }
        let (status, retry, _) = vendor_error_parts(
            &MINIMAX,
            429,
            reply("rate_limit_error", "rate limit exceeded (1002)"),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry.as_deref(), Some(RATE_LIMIT_RETRY_AFTER));
        let (status, _, text) = vendor_error_parts(
            &MINIMAX,
            404,
            reply(
                "not_found_error",
                "The model \"MiniMax-M2\" is no longer available. (2069)",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(text.contains("(2069)"));
        let (_, retry, _) =
            vendor_error_parts(&ZAI, 429, reply("rate_limit_error", "balance (1008)")).await;
        assert_eq!(
            retry.as_deref(),
            Some(RATE_LIMIT_RETRY_AFTER),
            "codes are per vendor"
        );
    }

    #[tokio::test]
    async fn invalid_requests_pass_through_and_server_errors_are_generic() {
        let (status, _, text) =
            error_parts(400, json!({"error": {"message": "prompt is too long"}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(text.contains("prompt is too long"));
        let (status, _, _) = error_parts(503, json!({})).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn key_file_is_trimmed_and_empty_means_absent() {
        let dir = std::env::temp_dir().join(format!("ccp-zai-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("zai")).unwrap();
        let deps = crate::paths::DirResolverEnv {
            platform: "linux".into(),
            home: "/nonexistent".into(),
            env: [("CCP_CONFIG_DIR".to_string(), dir.display().to_string())].into(),
        };
        let path = crate::paths::vendor_api_key_file(&deps, ZAI.name);
        assert_eq!(path, dir.join("zai").join("api_key"));
        assert_eq!(
            crate::paths::vendor_api_key_file(&deps, MINIMAX.name),
            dir.join("minimax").join("api_key")
        );
        std::fs::write(&path, "  secret-value\n\n second \n").unwrap();
        assert_eq!(read_keys(&path), ["secret-value", "second"]);
        std::fs::write(&path, "\n").unwrap();
        assert!(read_keys(&path).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    static SPARE: Vendor = Vendor {
        name: "spare-key-test",
        vendor: "Spare",
        label: "Spare",
        default_base_url: "",
        base_url_env: "CCP_SPARE_KEY_TEST_BASE_URL",
        models: &["spare-1"],
        reasoning: ProxyReasoning::Zai,
        unusable_codes: &["1113"],
    };

    /// A spent first key hands the same request to the next key; the last key's refusal is the reply.
    #[tokio::test]
    async fn a_spent_key_hands_over_to_the_next_key_in_the_file() {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        let app = Router::new().route(
            "/v1/messages",
            post(|headers: HeaderMap| async move {
                match headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
                    Some("good") => (
                        StatusCode::OK,
                        Json(json!({"type": "message", "content": []})),
                    ),
                    _ => (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error": {"code": "1113", "message": "balance"}})),
                    ),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(SPARE.name)).unwrap();
        let key_file = dir.path().join(SPARE.name).join("api_key");
        // SAFETY: tests run single-threaded (CLAUDE.md, Build and test).
        unsafe {
            std::env::set_var("CCP_CONFIG_DIR", dir.path());
            std::env::set_var(SPARE.base_url_env, format!("http://{addr}"));
        }
        let provider = KeyedProvider::new(&SPARE);
        let request: MessagesRequest = serde_json::from_value(json!({
            "model": "spare-1", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let context = || RequestContext {
            req_id: "r".into(),
            session_id: None,
            session_seq: None,
            provider: SPARE.name.into(),
            traffic: None,
            monitor: None,
            passthrough: None,
        };
        std::fs::write(&key_file, "spent\ngood\n").unwrap();
        let reply = provider.handle_messages(request.clone(), context()).await;
        assert_eq!(reply.status(), StatusCode::OK);
        std::fs::write(&key_file, "spent\nspent\n").unwrap();
        let reply = provider.handle_messages(request, context()).await;
        assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            reply.headers()[http::header::RETRY_AFTER],
            UNUSABLE_RETRY_AFTER
        );
        unsafe {
            std::env::remove_var("CCP_CONFIG_DIR");
            std::env::remove_var(SPARE.base_url_env);
        }
    }
}
