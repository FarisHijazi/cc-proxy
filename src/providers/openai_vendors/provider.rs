//! A vendor row served through the `opencode-ai` crate's chat-completions client: Anthropic
//! Messages in, crate request out; crate events in, Anthropic SSE out. The crate's HTTP goes
//! through [`ReqwestTransport`], the proxy's own reqwest.

use super::Vendor;
use crate::anthropic::{CountTokensResponse, MessagesRequest, accumulate_response, json_error};
use crate::monitor::MonitorHandle;
use crate::provider::{
    Availability, CliHandlers, Generation, GenerationBody, Provider as ProxyProvider,
    ProviderError, ProviderErrorKind, RequestContext,
};
use crate::providers::gemini::client::{GeminiError, normalize_base_url};
use crate::providers::gemini::gemini_provider_error;
use crate::providers::gemini::translate::request::{DEFAULT_MAX_TOKENS, tool_result_text};
use crate::providers::translate_shared::{
    ContentBlock, ImageInput, InputSupport, ProxyReasoning, flatten_system_text,
    image_block_to_url, image_source_to_url, is_anthropic_advisor_tool, normalize_content,
    parallel_tool_calls,
};
use async_trait::async_trait;
use axum::{
    Json,
    body::Body,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{Stream, StreamExt};
use opencode_ai::transport::{BoxFuture, HttpRequest, HttpResponse, RedirectMode, Transport};
use opencode_ai::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::result::Result;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub struct VendorProvider {
    vendor: &'static Vendor,
}

impl VendorProvider {
    pub fn new(vendor: &'static Vendor) -> Self {
        Self { vendor }
    }
}

struct ReqwestTransport(reqwest::Client);

impl Transport for ReqwestTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            if request.redirect == RedirectMode::Manual {
                return Err(TransportError::new("manual redirects are not supported"));
            }
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|error| TransportError::new(error.to_string()))?;
            let mut builder = self.0.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name, value);
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            let failed = |error: reqwest::Error| match error.is_timeout() {
                true => TransportError::timeout(error.to_string()),
                false => TransportError::new(error.to_string()),
            };
            let response = builder.send().await.map_err(failed)?;
            let headers: BTreeMap<String, String> = response
                .headers()
                .iter()
                .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.into())))
                .collect();
            Ok(HttpResponse {
                status: response.status().as_u16(),
                headers,
                body: Box::pin(
                    response
                        .bytes_stream()
                        .map(move |chunk| chunk.map_err(failed)),
                ),
            })
        })
    }
}

fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            .tcp_nodelay(true)
            // Cloudflare in front of some vendors (Zro) refuses a request with no User-Agent (error 1010).
            .user_agent(concat!("cc-proxy/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("vendor http client");
        Client::builder()
            .transport(Arc::new(ReqwestTransport(http)))
            .build()
            .expect("vendor client")
    })
}

fn media(url: String) -> MediaAsset {
    MediaAsset::from_data_url(&url)
        .unwrap_or_else(|_| MediaAsset::from_url(url).media_type("image/png"))
}

fn model(vendor: &Vendor, id: &str) -> anyhow::Result<Model> {
    let provider = Provider::builder(vendor.name)
        .base_url(normalize_base_url(&crate::config::openai_vendor_base_url(
            vendor,
        )))
        .api(apis::chat_completions())
        .build()?;
    let provider = match vendor.api_key() {
        Some(key) => provider.api_key(key),
        None => provider.no_auth(),
    };
    let definition = ModelDefinition::default()
        .capabilities(Capabilities {
            strict_tools: Some(false),
            ..Capabilities::default()
        })
        .compatibility(Compatibility {
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            require_reasoning: Some(false),
            ..Compatibility::default()
        });
    Ok(provider.try_model_with(id, definition)?)
}

fn push_message(out: &mut Vec<Message>, role: &str, content: &Value) {
    let blocks = normalize_content(content, json!({}));
    let mut images = Vec::new();
    for block in &blocks {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        {
            let text = tool_result_text(content, *is_error);
            out.push(Message::tool(ToolResultPart::new(
                tool_use_id.clone(),
                String::new(),
                ToolResultValue::text(text),
            )));
            for image in content.as_array().into_iter().flatten() {
                if image.get("type").and_then(Value::as_str) == Some("image") {
                    images.push(media(image_block_to_url(image)));
                }
            }
        }
    }
    let mut texts = Vec::new();
    let mut calls = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => texts.push(text),
            ContentBlock::Image { source } => images.push(media(image_source_to_url(&source))),
            ContentBlock::ToolUse { id, name, input } => {
                calls.push(ToolCallPart::new(id, name, input))
            }
            ContentBlock::Thinking { .. } | ContentBlock::ToolResult { .. } => {}
        }
    }
    let text = texts.join("\n\n");
    if role == "assistant" {
        if text.is_empty() && calls.is_empty() {
            return;
        }
        let text = (!text.is_empty()).then(|| AssistantContentPart::Text(TextPart::new(text)));
        out.push(Message::assistant_parts(
            text.into_iter()
                .chain(calls.into_iter().map(AssistantContentPart::ToolCall)),
        ));
        return;
    }
    let text = (!text.is_empty()).then(|| UserContentPart::Text(TextPart::new(text)));
    let parts: Vec<_> = text
        .into_iter()
        .chain(
            images
                .into_iter()
                .map(|asset| UserContentPart::Media(MediaPart::new(asset))),
        )
        .collect();
    if !parts.is_empty() {
        out.push(Message::user_parts(parts));
    }
}

fn translate(
    vendor: &Vendor,
    body: &MessagesRequest,
    upstream_model: &str,
) -> anyhow::Result<Request> {
    InputSupport {
        backend: vendor.name,
        images: ImageInput::Any,
        tool_result_images: ImageInput::Any,
        tool_result_documents_as_text: false,
    }
    .ensure(body)?;
    let mut messages = Vec::new();
    for message in &body.messages {
        push_message(&mut messages, &message.role, &message.content);
    }
    let mut request = Request::messages(model(vendor, upstream_model)?, messages)
        .max_tokens(body.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).into());
    if let Some(system) = flatten_system_text(body.extra.get("system")) {
        request = request.system(system);
    }
    let tools: Vec<_> = body
        .extra
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tool| tool.get("input_schema").is_some() && !is_anthropic_advisor_tool(tool))
        .map(|tool| {
            let text = |key| tool[key].as_str().unwrap_or_default().to_string();
            ToolDefinition::new(
                text("name"),
                text("description"),
                tool["input_schema"].clone(),
            )
        })
        .collect();
    if !tools.is_empty() {
        request = request.tools(tools);
    }
    let choice = body.extra.get("tool_choice");
    let choice = match choice.and_then(|c| c["type"].as_str()) {
        Some("auto") => Some(ToolChoice::auto()),
        Some("any") => Some(ToolChoice::required()),
        Some("none") => Some(ToolChoice::none()),
        Some("tool") => choice
            .and_then(|c| c["name"].as_str())
            .map(ToolChoice::tool),
        _ => None,
    };
    let choice = match (choice, parallel_tool_calls(body)) {
        (Some(choice), Some(parallel)) => Some(choice.disable_parallel_tool_use(!parallel)),
        (None, Some(parallel)) => Some(ToolChoice::auto().disable_parallel_tool_use(!parallel)),
        (choice, None) => choice,
    };
    if let Some(choice) = choice {
        request = request.tool_choice(choice);
    }
    if let Some(temperature) = body.extra.get("temperature").and_then(Value::as_f64) {
        request = request.temperature(temperature);
    }
    Ok(request)
}

/// The crate's failure, as the old chat-completions client reported it, so the fallback
/// contract (`gemini_provider_error`) stays one mapping for every OpenAI-compatible backend.
fn provider_error(error: &AiError) -> ProviderError {
    let status = error
        .status()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .unwrap_or(match error.reason() {
            AiErrorReason::RateLimit { .. } | AiErrorReason::QuotaExceeded { .. } => {
                StatusCode::TOO_MANY_REQUESTS
            }
            AiErrorReason::Authentication => StatusCode::UNAUTHORIZED,
            _ => StatusCode::BAD_GATEWAY,
        });
    gemini_provider_error(GeminiError {
        status,
        message: error.body().unwrap_or(error.message()).to_string(),
        retry_after: error
            .http()
            .and_then(|http| http.headers.get("retry-after").cloned()),
    })
}

fn error_response(error: &ProviderError) -> Response {
    let mut response = json_error(error.status, error.error_type(), error.message.clone());
    if let Some(value) = error
        .retry_after
        .as_deref()
        .and_then(|value| header::HeaderValue::from_str(value).ok())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn sse(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// Folds crate events into Anthropic SSE. Text and thinking close when another block
/// opens; each tool block stays open until its own `ToolCall`, so interleaved calls keep
/// their own index.
struct Sse {
    id: String,
    next: usize,
    open: Option<(&'static str, usize)>,
    tools: HashMap<String, usize>,
    saw_tool: bool,
    output_chars: u64,
    estimated_input: u64,
    monitor: Option<MonitorHandle>,
    req_id: String,
}

impl Sse {
    fn start(&mut self, out: &mut String, block: Value) -> usize {
        let index = self.next;
        self.next += 1;
        out.push_str(&sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": block}),
        ));
        index
    }

    fn delta(out: &mut String, index: usize, delta: Value) {
        out.push_str(&sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        ));
    }

    fn stop(out: &mut String, index: usize) {
        out.push_str(&sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
    }

    fn close(&mut self, out: &mut String) {
        if let Some((kind, index)) = self.open.take() {
            if kind == "thinking" {
                let signature = ProxyReasoning::Gemini.sign(&self.id, index);
                Self::delta(
                    out,
                    index,
                    json!({"type": "signature_delta", "signature": signature}),
                );
            }
            Self::stop(out, index);
        }
    }

    fn text(&mut self, out: &mut String, kind: &'static str, text: String) {
        self.output_chars += text.chars().count() as u64;
        let index = match self.open {
            Some((open, index)) if open == kind => index,
            _ => {
                self.close(out);
                let index = self.start(out, json!({"type": kind, kind: ""}));
                self.open = Some((kind, index));
                index
            }
        };
        let field = if kind == "text" { "text" } else { "thinking" };
        Self::delta(
            out,
            index,
            json!({"type": format!("{kind}_delta"), field: text}),
        );
    }

    fn tool_start(&mut self, out: &mut String, id: String, name: String) -> usize {
        self.close(out);
        self.saw_tool = true;
        let index = self.start(
            out,
            json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
        );
        self.tools.insert(id, index);
        index
    }

    fn tool_args(&mut self, out: &mut String, index: usize, partial: String) {
        self.output_chars += partial.chars().count() as u64;
        Self::delta(
            out,
            index,
            json!({"type": "input_json_delta", "partial_json": partial}),
        );
    }

    fn finish(&mut self, out: &mut String, reason: FinishReason, usage: Option<Usage>) {
        self.close(out);
        let mut open: Vec<_> = self.tools.drain().map(|(_, index)| index).collect();
        open.sort_unstable();
        for index in open {
            Self::stop(out, index);
        }
        let stop = match reason {
            _ if self.saw_tool => "tool_use",
            FinishReason::ToolCalls => "tool_use",
            FinishReason::Length => "max_tokens",
            _ => "end_turn",
        };
        let usage = usage.unwrap_or_default();
        let input = usage
            .input_tokens
            .filter(|n| *n > 0)
            .unwrap_or(self.estimated_input);
        let output = match usage.output_tokens.filter(|n| *n > 0) {
            Some(n) => n,
            None if self.output_chars > 0 => (self.output_chars / 4).max(1),
            None => 0,
        };
        if let Some(monitor) = self.monitor.as_ref() {
            monitor.usage_updated(&self.req_id, Some(input), Some(output));
        }
        out.push_str(&sse(
            "message_delta",
            json!({"type": "message_delta",
                "delta": {"stop_reason": stop, "stop_sequence": null},
                "usage": {"input_tokens": input, "output_tokens": output}}),
        ));
        out.push_str(&sse("message_stop", json!({"type": "message_stop"})));
    }

    fn on(&mut self, event: StreamEvent) -> String {
        let mut out = String::new();
        match event {
            StreamEvent::TextDelta(d) => self.text(&mut out, "text", d.text),
            StreamEvent::ReasoningDelta(d) => self.text(&mut out, "thinking", d.text),
            StreamEvent::ToolInputStart(t) => {
                self.tool_start(&mut out, t.id, t.name);
            }
            StreamEvent::ToolInputDelta(t) => {
                if let Some(index) = self.tools.get(&t.id).copied() {
                    self.tool_args(&mut out, index, t.text);
                }
            }
            StreamEvent::ToolCall(t) => {
                let index = match self.tools.remove(&t.id) {
                    Some(index) => index,
                    None => {
                        let index = self.tool_start(&mut out, t.id.clone(), t.name);
                        self.tools.remove(&t.id);
                        self.tool_args(&mut out, index, t.input.to_string());
                        index
                    }
                };
                Self::stop(&mut out, index);
            }
            StreamEvent::Finish(f) => self.finish(&mut out, f.finish.reason, f.usage),
            _ => {}
        }
        out
    }
}

struct Prepared {
    request: Request,
    upstream_model: String,
    sse: Sse,
}

impl VendorProvider {
    fn prepare(
        &self,
        body: &MessagesRequest,
        ctx: &RequestContext,
    ) -> Result<Prepared, ProviderError> {
        let requested = body.model.as_deref().unwrap_or_default();
        let upstream_model = requested
            .strip_prefix(&format!("{}/", self.vendor.name))
            .unwrap_or(requested)
            .to_string();
        if !self.vendor.configured() {
            return Err(ProviderError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                ProviderErrorKind::Api,
                format!("no {} API key is configured", self.vendor.label),
            ));
        }
        let request = translate(self.vendor, body, &upstream_model).map_err(|error| {
            ProviderError::new(
                StatusCode::BAD_REQUEST,
                ProviderErrorKind::InvalidRequest,
                error.to_string(),
            )
        })?;
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.model_resolved(&ctx.req_id, &upstream_model);
        }
        if let (Some(traffic), Ok(compiled)) =
            (ctx.traffic.as_ref(), client().compile_request(&request))
        {
            traffic.write_json("020-upstream-request", &Value::Object(compiled.body));
        }
        Ok(Prepared {
            request,
            upstream_model,
            sse: Sse {
                id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
                next: 0,
                open: None,
                tools: HashMap::new(),
                saw_tool: false,
                output_chars: 0,
                estimated_input: crate::providers::kimi::count_tokens::count_tokens(body),
                monitor: ctx.monitor.clone(),
                req_id: ctx.req_id.clone(),
            },
        })
    }

    async fn open(
        &self,
        body: &MessagesRequest,
        ctx: &RequestContext,
    ) -> Result<
        (
            String,
            Sse,
            impl Stream<Item = opencode_ai::Result<StreamEvent>> + use<>,
        ),
        ProviderError,
    > {
        let prepared = self.prepare(body, ctx)?;
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.upstream_started(&ctx.req_id);
        }
        let events = client()
            .stream(prepared.request)
            .await
            .map_err(|error| provider_error(&error))?;
        let start = sse(
            "message_start",
            json!({"type": "message_start", "message": {"id": prepared.sse.id,
                "type": "message", "role": "assistant", "model": prepared.upstream_model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        );
        Ok((start, prepared.sse, events))
    }

    /// The whole reply as Anthropic SSE, or the first upstream error.
    async fn buffered(
        &self,
        body: &MessagesRequest,
        ctx: &RequestContext,
    ) -> Result<(String, String, String), ProviderError> {
        let (mut all, mut state, events) = self.open(body, ctx).await?;
        let mut events = std::pin::pin!(events);
        while let Some(event) = events.next().await {
            all.push_str(&state.on(event.map_err(|error| provider_error(&error))?));
        }
        let model = body.model.clone().unwrap_or_default();
        let model = model
            .strip_prefix(&format!("{}/", self.vendor.name))
            .unwrap_or(&model)
            .to_string();
        Ok((all, state.id, model))
    }
}

#[async_trait]
impl ProxyProvider for VendorProvider {
    fn name(&self) -> &'static str {
        self.vendor.name
    }

    fn supported_models(&self) -> Vec<String> {
        self.vendor
            .models
            .iter()
            .map(|model| format!("{}/{}", self.vendor.name, model))
            .collect()
    }

    fn cli(&self) -> &'static dyn CliHandlers {
        &crate::providers::gemini::GEMINI_CLI
    }

    fn availability(&self) -> Availability {
        match self.vendor.configured() {
            true => Availability::Ready,
            false => Availability::unavailable(format!(
                "put a {} key in {}",
                self.vendor.label,
                self.vendor.key_path().display()
            )),
        }
    }

    async fn handle_messages(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        if !body.stream {
            return match self.buffered(&body, &ctx).await {
                Ok((sse, id, model)) => match accumulate_response(sse.as_bytes(), &id, &model) {
                    Ok(value) => (StatusCode::OK, Json(value)).into_response(),
                    Err(error) => {
                        json_error(StatusCode::BAD_GATEWAY, "api_error", error.to_string())
                    }
                },
                Err(error) => error_response(&error),
            };
        }
        let (start, mut state, events) = match self.open(&body, &ctx).await {
            Ok(opened) => opened,
            Err(error) => return error_response(&error),
        };
        let (monitor, req_id) = (ctx.monitor.clone(), ctx.req_id.clone());
        let mut started = false;
        let events = events.map(move |event| match event {
            Ok(event) => {
                if !started {
                    started = true;
                    if let Some(monitor) = monitor.as_ref() {
                        monitor.generation_started(&req_id);
                    }
                }
                let out = state.on(event);
                if let Some(monitor) = monitor.as_ref() {
                    monitor.stream_progress(&req_id, out.len() as u64, 1, None, None);
                }
                out
            }
            Err(error) => {
                let error = provider_error(&error);
                sse(
                    "error",
                    json!({"type": "error", "error": {"type": error.error_type(), "message": error.message}}),
                )
            }
        });
        let stream = futures_util::stream::once(async move { start })
            .chain(events)
            .map(Ok::<_, std::convert::Infallible>);
        (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            Body::from_stream(stream),
        )
            .into_response()
    }

    async fn handle_count_tokens(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        let input_tokens = crate::providers::kimi::count_tokens::count_tokens(&body);
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.usage_updated(&ctx.req_id, Some(input_tokens), None);
        }
        Json(CountTokensResponse { input_tokens }).into_response()
    }

    async fn generate_anthropic_stream(
        &self,
        body: MessagesRequest,
        ctx: RequestContext,
    ) -> Result<Generation, ProviderError> {
        let (sse, _, model) = self.buffered(&body, &ctx).await?;
        Ok(Generation {
            body: GenerationBody::BufferedSse(sse.into()),
            resolved_model: model,
        })
    }
}
