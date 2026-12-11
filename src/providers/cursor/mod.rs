pub mod auth;
pub mod client;
pub mod connect;
pub mod messages;
pub mod model;
pub mod proto;
pub mod request;
pub mod response;
pub mod sse;
#[cfg(test)]
pub(crate) mod test_frames;

use async_trait::async_trait;
use axum::Json;
use axum::response::{IntoResponse, Response};
use http::StatusCode;

use crate::anthropic::error::json_error;
use crate::anthropic::schema::{CountTokensResponse, MessagesRequest};
use crate::monitor::usage_from_anthropic_sse;
use crate::provider::{
    CliHandlers, Generation, GenerationBody, Provider, ProviderError, ProviderErrorKind,
    RequestContext,
};
use crate::providers::cursor::auth::{
    clear_cursor_auth, expired_auth_message, load_cursor_auth, missing_auth_message,
    run_cursor_login,
};
use crate::providers::cursor::client::CursorHttpClient;
use crate::providers::cursor::model::resolve_cursor_model;
use crate::providers::cursor::request::translate_request;
use crate::providers::cursor::response::{CursorDecodeError, decode_upstream_response};

/// A plain model on Cursor's `RunInference`: Claude Code's tools go upstream verbatim and
/// structured calls come back as `tool_use`. With a configured Messages broker every
/// inference path goes through it instead.
pub struct CursorProvider {
    broker: Option<Result<messages::Broker, String>>,
}

impl Default for CursorProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorProvider {
    pub fn new() -> Self {
        Self {
            broker: messages::from_env(),
        }
    }

    /// The whole reply as Anthropic SSE, plus the resolved model id.
    async fn buffered_sse(
        &self,
        body: &MessagesRequest,
        ctx: &RequestContext,
        message_id: &str,
    ) -> Result<(Vec<u8>, String), ProviderError> {
        let invalid = |message: String| {
            ProviderError::new(
                StatusCode::BAD_REQUEST,
                ProviderErrorKind::InvalidRequest,
                message,
            )
        };
        let request = translate_request(body).map_err(|error| invalid(error.to_string()))?;
        let model = body.model.clone().unwrap_or_else(|| "cursor".to_string());
        let resolved = resolve_cursor_model(&model)
            .map_err(|error| invalid(format!("Model \"{model}\" is not supported: {error}")))?;
        // RunInference is a plain model: Cursor no longer enforces a read-only mode, so the
        // caller's own tool permissions are all there is. The broker refuses them the same way.
        if resolved.mode != model::CursorAgentMode::Agent {
            return Err(invalid(
                "ask and plan modes are not supported by the Cursor model API; use cursor:<id>, \
                 with client-side tool permissions"
                    .to_string(),
            ));
        }
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.model_resolved(&ctx.req_id, &resolved.model_id);
        }
        let auth = load_cursor_auth()
            .map_err(|error| unauthorized(format!("Cursor auth failed: {error}")))?
            .ok_or_else(|| unauthorized(missing_auth_message()))?;
        if matches!(auth.expires, Some(expires) if expires <= now_ms() + 60_000) {
            return Err(unauthorized(expired_auth_message(&auth)));
        }
        if let Some(traffic) = ctx.traffic.as_ref() {
            traffic.write_json("020-upstream-request", &serde_json::json!(&request));
        }
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.upstream_started(&ctx.req_id);
        }
        let upstream = CursorHttpClient::new()
            .run_inference(&auth.access_token, &request, &model)
            .await
            .map_err(cursor_provider_error)?;
        if let Some(traffic) = ctx.traffic.as_ref() {
            traffic.write_bytes("032-upstream-response-body.bin", &upstream);
        }
        let events =
            decode_upstream_response(&upstream).map_err(|error| decode_error(error, &model))?;
        let sse = sse::frame_cursor_stream(&events, message_id, &model);
        if let Some(monitor) = ctx.monitor.as_ref() {
            let (input_tokens, output_tokens) = usage_from_anthropic_sse(&sse);
            monitor.stream_progress(
                &ctx.req_id,
                sse.len() as u64,
                String::from_utf8_lossy(&sse).matches("event:").count() as u64,
                input_tokens,
                output_tokens,
            );
        }
        Ok((sse, resolved.model_id))
    }
}

#[async_trait]
impl Provider for CursorProvider {
    /// Signed in through this proxy, or borrowing the Cursor CLI's or Grok Build CLI's
    /// session: any is enough, so a working CLI login needs no second login.
    fn availability(&self) -> crate::provider::Availability {
        match &self.broker {
            Some(Ok(broker)) => return broker.availability(),
            Some(Err(error)) => return crate::provider::Availability::unavailable(error.clone()),
            None => {}
        }
        match auth::load_cursor_auth() {
            Ok(Some(_)) => crate::provider::Availability::Ready,
            _ => crate::provider::Availability::unavailable(
                "run `cursor-agent login`, or `claude-codex cursor login`",
            ),
        }
    }
    fn name(&self) -> &'static str {
        "cursor"
    }

    fn supported_models(&self) -> Vec<String> {
        model::cursor_supported_models()
    }

    fn cli(&self) -> &'static dyn CliHandlers {
        &CURSOR_CLI
    }

    async fn handle_messages(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        match &self.broker {
            Some(Ok(broker)) => return broker.messages(body, ctx).await,
            Some(Err(error)) => return messages::config_error(error),
            None => {}
        }
        let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let model = body.model.clone().unwrap_or_else(|| "cursor".to_string());
        let sse = match self.buffered_sse(&body, &ctx, &message_id).await {
            Ok((sse, _)) => sse,
            Err(error) => return error_response(&error),
        };
        if body.stream {
            let headers = [
                (http::header::CONTENT_TYPE, "text/event-stream"),
                (http::header::CACHE_CONTROL, "no-cache"),
            ];
            return (headers, sse).into_response();
        }
        match crate::anthropic::accumulate_response(&sse, &message_id, &model) {
            Ok(json) => {
                if let Some(monitor) = ctx.monitor.as_ref() {
                    monitor.usage_updated(
                        &ctx.req_id,
                        json.pointer("/usage/input_tokens").and_then(|v| v.as_u64()),
                        json.pointer("/usage/output_tokens")
                            .and_then(|v| v.as_u64()),
                    );
                }
                (StatusCode::OK, Json(json)).into_response()
            }
            Err(error) => json_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                format!("Accumulation error: {error}"),
            ),
        }
    }

    async fn handle_count_tokens(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        match &self.broker {
            Some(Ok(broker)) => return broker.count_tokens(body, ctx).await,
            Some(Err(error)) => return messages::config_error(error),
            None => {}
        }
        if let Err(error) = translate_request(&body) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                error.to_string(),
            );
        }
        let tokens = crate::providers::kimi::count_tokens::count_tokens(&body);
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.usage_updated(&ctx.req_id, Some(tokens), None);
        }
        (
            StatusCode::OK,
            Json(CountTokensResponse {
                input_tokens: tokens,
            }),
        )
            .into_response()
    }

    async fn generate_anthropic_stream(
        &self,
        body: MessagesRequest,
        ctx: RequestContext,
    ) -> Result<Generation, ProviderError> {
        match &self.broker {
            Some(Ok(broker)) => return broker.generate(body, ctx).await,
            Some(Err(error)) => {
                return Err(ProviderError::new(
                    StatusCode::BAD_REQUEST,
                    ProviderErrorKind::InvalidRequest,
                    format!("Cursor Messages broker: {error}"),
                ));
            }
            None => {}
        }
        let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let (sse, resolved_model) = self.buffered_sse(&body, &ctx, &message_id).await?;
        if let Some(traffic) = ctx.traffic.as_ref() {
            traffic.write_bytes("050-anthropic-intermediate.sse", &sse);
        }
        Ok(Generation {
            body: GenerationBody::BufferedSse(sse.into()),
            resolved_model,
        })
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

fn unauthorized(message: String) -> ProviderError {
    ProviderError::new(
        StatusCode::UNAUTHORIZED,
        ProviderErrorKind::Authentication,
        message,
    )
}

fn status_error(status: u16, message: String, retry_after: Option<String>) -> ProviderError {
    let (code, kind) = match status {
        401 | 403 => (StatusCode::UNAUTHORIZED, ProviderErrorKind::Authentication),
        429 => (StatusCode::TOO_MANY_REQUESTS, ProviderErrorKind::RateLimit),
        _ => (StatusCode::BAD_GATEWAY, ProviderErrorKind::Api),
    };
    let mut error = ProviderError::new(code, kind, message);
    if status == 429 {
        error.retry_after = Some(retry_after.unwrap_or_else(|| "60".to_string()));
    }
    error
}

fn cursor_provider_error(err: client::CursorError) -> ProviderError {
    // A Connect error can also arrive as an HTTP error body holding the END frame's JSON.
    if let Some(error) = err
        .detail
        .as_deref()
        .and_then(|detail| connect::parse_connect_error(detail.as_bytes()))
    {
        return status_error(error.status, error.to_string(), err.retry_after);
    }
    status_error(
        err.status,
        err.detail.unwrap_or(err.message),
        err.retry_after,
    )
}

/// An unknown model is a 4xx, so fallback stops and the caller sees the bad id instead of
/// another backend's answer. A usage limit (`resource_exhausted`) is a 429, so the chain walks on.
fn decode_error(err: CursorDecodeError, model: &str) -> ProviderError {
    if err.status() == 404 {
        return ProviderError::new(
            StatusCode::BAD_REQUEST,
            ProviderErrorKind::InvalidRequest,
            format!(
                "Model \"{model}\" is not supported: Cursor answered {err}. `cursor-agent --list-models` lists the ids it serves."
            ),
        );
    }
    status_error(err.status(), format!("Cursor: {err}"), None)
}

fn error_response(error: &ProviderError) -> Response {
    let mut response = json_error(error.status, error.error_type(), error.message.clone());
    if let Some(retry_after) = error
        .retry_after
        .as_deref()
        .and_then(|value| http::HeaderValue::from_str(value).ok())
    {
        response
            .headers_mut()
            .insert(http::header::RETRY_AFTER, retry_after);
    }
    response
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

pub(crate) struct CursorCli;

impl CliHandlers for CursorCli {
    fn login(&self) -> Result<(), anyhow::Error> {
        let auth = run_cursor_login()?.ok_or_else(|| anyhow::anyhow!("Cursor login timed out"))?;
        println!("Cursor auth saved in {}", auth.source);
        if let Some(ref user_id) = auth.user_id {
            println!("User: {user_id}");
        }
        if let Some(ref email) = auth.email {
            println!("Email: {email}");
        }
        Ok(())
    }

    fn device(&self) -> Result<(), anyhow::Error> {
        anyhow::bail!("cursor: device login not yet implemented");
    }

    fn status(&self) -> Result<(), anyhow::Error> {
        match load_cursor_auth()? {
            Some(auth) => {
                println!("Auth source: {}", auth.source);
                if let Some(ref user_id) = auth.user_id {
                    println!("User: {user_id}");
                }
                if let Some(ref email) = auth.email {
                    println!("Email: {email}");
                }
                if let Some(expires) = auth.expires {
                    let remaining = expires.saturating_sub(now_ms()) / 1000;
                    println!("Access token expires in: {remaining}s");
                } else {
                    println!("Access token expiry: unknown");
                }
                Ok(())
            }
            None => {
                anyhow::bail!("Not authenticated");
            }
        }
    }

    fn logout(&self) -> Result<(), anyhow::Error> {
        clear_cursor_auth()?;
        println!(
            "Cursor persistent auth cleared. Unset CCP_CURSOR_AUTH_TOKEN or CURSOR_AUTH_TOKEN if using env auth."
        );
        Ok(())
    }
}

pub(crate) static CURSOR_CLI: CursorCli = CursorCli;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_models_includes_legacy_and_agent() {
        let provider = CursorProvider::new();
        let models = provider.supported_models();
        assert!(models.contains(&"cursor".to_string()));
        assert!(models.contains(&"cursor-agent".to_string()));
        assert!(models.contains(&"cursor-plan".to_string()));
        assert!(models.contains(&"cursor-ask".to_string()));
    }

    #[test]
    fn cursor_cli_logout_does_not_error() {
        let result = CURSOR_CLI.logout();
        assert!(result.is_ok());
    }
}
