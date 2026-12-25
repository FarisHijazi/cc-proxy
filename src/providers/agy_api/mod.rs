//! `agy-api`: Antigravity's Cloud Code endpoint, called directly with the `agy`
//! CLI's own stored login.
//!
//! Unlike the `agy` backend, which spawns the CLI and lets it run its own tools,
//! this is a stateless translator: Claude Code's tools go upstream and real
//! `tool_use` blocks come back. The session file stays the CLI's; the proxy
//! refreshes it in place (`session`) and never deletes it.

pub mod client;
pub mod models;
pub mod session;
pub mod translate;

use std::future::Future;

use async_trait::async_trait;
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::anthropic::{
    accumulate::accumulate_response,
    error::json_error,
    schema::{CountTokensResponse, MessagesRequest},
};
use crate::monitor::usage_from_anthropic_sse;
use crate::provider::{
    Availability, CliHandlers, Generation, GenerationBody, Provider, ProviderError,
    ProviderErrorKind, RequestContext,
};
use crate::providers::gemini::{SseTranslator, stream_translated_response};

use self::client::AgyApiClient;
use self::models::Requested;
use self::session::{AgySessionManager, SessionError, SessionState};
use self::translate::request::translate_request;
use self::translate::stream::StreamTranslator;

const KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Default)]
pub struct AgyApiProvider;

impl AgyApiProvider {
    pub fn new() -> Self {
        Self
    }
}

/// Runs `call` with a fresh access token; a 401 forces one refresh and one retry.
///
/// A dead session, or a 401 that survives the refresh, becomes a 503: a 401 on a
/// provider step never walks a fallback chain, a 5xx does.
pub(crate) async fn authorized<T, F, Fut>(
    session: &AgySessionManager,
    call: F,
) -> Result<T, ProviderError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<T, ProviderError>>,
{
    let token = session
        .access_token()
        .await
        .map_err(|error| session_unavailable(session, &error))?;
    match call(token.clone()).await {
        Err(error) if error.kind == ProviderErrorKind::Authentication => {
            let token = session
                .force_refresh(&token)
                .await
                .map_err(|error| session_unavailable(session, &error))?;
            call(token).await.map_err(|error| {
                if error.kind == ProviderErrorKind::Authentication {
                    unavailable(format!(
                        "Antigravity rejected the refreshed session ({}); run `agy` and sign in \
                         again (session file {})",
                        error.message,
                        session.path().display()
                    ))
                } else {
                    error
                }
            })
        }
        result => result,
    }
}

fn session_unavailable(session: &AgySessionManager, error: &SessionError) -> ProviderError {
    unavailable(format!(
        "agy-api: {error} (session file {})",
        session.path().display()
    ))
}

fn unavailable(message: String) -> ProviderError {
    ProviderError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        ProviderErrorKind::Api,
        message,
    )
}

/// Cloud Code's `sessionId`: a positive int64 as a decimal string, stable per
/// conversation when the caller names one.
fn session_id(conversation: Option<&str>) -> String {
    let bytes: [u8; 8] = match conversation {
        Some(id) => Sha256::digest(id.as_bytes())[..8]
            .try_into()
            .expect("eight bytes"),
        None => uuid::Uuid::new_v4().as_bytes()[..8]
            .try_into()
            .expect("eight bytes"),
    };
    (u64::from_be_bytes(bytes) >> 1).max(1).to_string()
}

impl SseTranslator for StreamTranslator {
    fn push_bytes(&mut self, chunk: &[u8]) -> Vec<u8> {
        StreamTranslator::push_bytes(self, chunk)
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        StreamTranslator::finish(self, out);
    }

    fn is_finished(&self) -> bool {
        StreamTranslator::is_finished(self)
    }

    /// Cloud Code sends no end marker: a stream that just ends is whole once a
    /// frame arrived and the model answered. Anything else is no reply, because
    /// a client retries an error where it would accept an empty message.
    fn incomplete_end(&self) -> Option<String> {
        if !self.saw_frame() {
            Some("Antigravity ended the stream without sending a reply".into())
        } else if self.is_empty_reply() {
            Some("Antigravity returned an empty reply".into())
        } else {
            None
        }
    }
}

struct Prepared {
    model: String,
    envelope: Value,
    estimated_input_tokens: u64,
}

impl AgyApiProvider {
    async fn prepare(
        &self,
        body: &MessagesRequest,
        ctx: &RequestContext,
    ) -> Result<Prepared, ProviderError> {
        let model = match requested(body)? {
            Requested::Model(model) => model,
            Requested::Default => models::default_model().await.map_err(|why| {
                unavailable(format!(
                    "agy-api has no default model: {why}; name one as agy-api:<model>"
                ))
            })?,
        };
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.model_resolved(&ctx.req_id, &model);
        }
        let envelope = translate_request(
            body,
            &model,
            &session_id(ctx.session_id.as_deref()),
            crate::config::agy_api_system_as_user(),
        )?;
        if let Some(traffic) = ctx.traffic.as_ref() {
            traffic.write_json("020-upstream-request", &envelope);
        }
        Ok(Prepared {
            model,
            envelope,
            estimated_input_tokens: crate::providers::kimi::count_tokens::count_tokens(body),
        })
    }

    async fn open_stream(
        &self,
        envelope: &Value,
        ctx: &RequestContext,
    ) -> Result<impl Stream<Item = Result<Bytes, ProviderError>> + Send + use<>, ProviderError>
    {
        let session = AgySessionManager::from_config()
            .map_err(|error| unavailable(format!("agy-api: {error}")))?;
        let client = AgyApiClient::new(
            crate::config::agy_api_base_url(),
            crate::config::agy_api_user_agent(),
        )?;
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.upstream_started(&ctx.req_id);
        }
        authorized(&session, |token| {
            let client = &client;
            async move { client.stream_generate(&token, envelope).await }
        })
        .await
    }

    /// The whole reply as Anthropic SSE, for the non-streaming and OpenAI paths.
    async fn buffered_sse(
        &self,
        body: &MessagesRequest,
        ctx: &RequestContext,
        message_id: &str,
    ) -> Result<(Vec<u8>, String), ProviderError> {
        let prepared = self.prepare(body, ctx).await?;
        let mut upstream = Box::pin(self.open_stream(&prepared.envelope, ctx).await?);
        let mut bytes = Vec::new();
        while let Some(chunk) = upstream.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        if let Some(traffic) = ctx.traffic.as_ref() {
            traffic.write_bytes("032-upstream-response-body.sse", &bytes);
        }
        let mut translator = StreamTranslator::new(message_id, &prepared.model)
            .with_fallback_input_tokens(prepared.estimated_input_tokens);
        let mut sse = translator.push_bytes(&bytes);
        translator.finish(&mut sse);
        if let Some(reason) = translator.incomplete_end() {
            return Err(ProviderError::new(
                StatusCode::BAD_GATEWAY,
                ProviderErrorKind::Api,
                reason,
            ));
        }
        Ok((sse, prepared.model))
    }
}

fn requested(body: &MessagesRequest) -> Result<Requested, ProviderError> {
    let raw = body.model.as_deref().unwrap_or(models::BARE);
    models::parse_model(raw).ok_or_else(|| {
        ProviderError::new(
            StatusCode::BAD_REQUEST,
            ProviderErrorKind::InvalidRequest,
            format!("\"{raw}\" is not an agy-api model; use agy-api, agy-api:<model>, or a discovered model name"),
        )
    })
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

#[async_trait]
impl Provider for AgyApiProvider {
    fn availability(&self) -> Availability {
        if !crate::config::agy_api_enabled() {
            return Availability::unavailable(SessionError::Disabled.to_string());
        }
        if !crate::config::agy_api_listed() {
            return Availability::unavailable(
                "agy-api is not listed because Cloud Code refuses Claude Code's own system \
                 prompt; set CCP_AGY_API_LIST=1 to list it anyway",
            );
        }
        if crate::config::agy_api_client_id().is_none()
            || crate::config::agy_api_client_secret().is_none()
        {
            return Availability::unavailable(SessionError::NoClient.to_string());
        }
        Availability::from_file(
            &crate::config::agy_api_token_file(),
            "install the Antigravity CLI and sign in with `claude-codex agy-api auth login`",
        )
    }

    fn name(&self) -> &'static str {
        "agy-api"
    }

    fn supported_models(&self) -> Vec<String> {
        vec![models::BARE.to_string()]
    }

    fn cli(&self) -> &'static dyn CliHandlers {
        &AGY_API_CLI
    }

    async fn handle_messages(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        if !body.stream {
            let (sse, model) = match self.buffered_sse(&body, &ctx, &message_id).await {
                Ok(reply) => reply,
                Err(error) => return error_response(&error),
            };
            return match accumulate_response(&sse, &message_id, &model) {
                Ok(value) => {
                    if let Some(monitor) = ctx.monitor.as_ref() {
                        monitor.usage_updated(
                            &ctx.req_id,
                            value.pointer("/usage/input_tokens").and_then(Value::as_u64),
                            value
                                .pointer("/usage/output_tokens")
                                .and_then(Value::as_u64),
                        );
                    }
                    (StatusCode::OK, Json(value)).into_response()
                }
                Err(error) => json_error(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    format!("Accumulation error: {error}"),
                ),
            };
        }
        let prepared = match self.prepare(&body, &ctx).await {
            Ok(prepared) => prepared,
            Err(error) => return error_response(&error),
        };
        let upstream = match self.open_stream(&prepared.envelope, &ctx).await {
            Ok(upstream) => upstream,
            Err(error) => return error_response(&error),
        };
        stream_translated_response(
            Box::pin(upstream),
            StreamTranslator::new(message_id, prepared.model)
                .with_fallback_input_tokens(prepared.estimated_input_tokens),
            ctx.monitor.clone(),
            ctx.req_id.clone(),
            Some(KEEPALIVE),
        )
    }

    async fn handle_count_tokens(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        let model = match requested(&body) {
            Ok(Requested::Model(model)) => model,
            Ok(Requested::Default) => models::BARE.to_string(),
            Err(error) => return error_response(&error),
        };
        if let Err(error) =
            translate_request(&body, &model, "1", crate::config::agy_api_system_as_user())
        {
            return error_response(&error);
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
        mut body: MessagesRequest,
        ctx: RequestContext,
    ) -> Result<Generation, ProviderError> {
        body.stream = true;
        let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let (sse, model) = self.buffered_sse(&body, &ctx, &message_id).await?;
        if let Some(traffic) = ctx.traffic.as_ref() {
            traffic.write_bytes("050-anthropic-intermediate.sse", &sse);
        }
        if let Some(monitor) = ctx.monitor.as_ref() {
            let (input_tokens, output_tokens) = usage_from_anthropic_sse(&sse);
            monitor.stream_progress(
                &ctx.req_id,
                sse.len() as u64,
                sse.windows(6)
                    .filter(|window| **window == b"event:"[..])
                    .count() as u64,
                input_tokens,
                output_tokens,
            );
        }
        Ok(Generation {
            body: GenerationBody::BufferedSse(sse.into()),
            resolved_model: model,
        })
    }
}

pub(crate) struct AgyApiCli;

impl CliHandlers for AgyApiCli {
    /// The session belongs to the `agy` CLI, so signing in is the CLI's own login.
    fn login(&self) -> anyhow::Result<()> {
        let binary = crate::providers::agy::agy_binary();
        let status = std::process::Command::new(&binary)
            .args(["acp", "--login"])
            .status();
        match status {
            Ok(status) if status.success() => {
                println!("Signed in. Check with `claude-codex agy-api auth status`.");
                Ok(())
            }
            Ok(status) => anyhow::bail!(
                "`{binary} acp --login` exited with {status}. Run `agy` once and sign in with \
                 Google, then `claude-codex agy-api auth status`."
            ),
            Err(error) => anyhow::bail!(
                "cannot run `{binary}` ({error}). Install the Antigravity CLI with its official \
                 script (https://antigravity.google/cli/install.sh), run `agy` once and sign in, \
                 then `claude-codex agy-api auth status`."
            ),
        }
    }

    fn device(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "agy-api uses the agy CLI's own session; sign in with `claude-codex agy-api auth login` \
             or by running `agy`."
        )
    }

    fn status(&self) -> anyhow::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let session = AgySessionManager::from_config()?;
            let status = session.status().await;
            println!("Session file: {}", status.path.display());
            println!("State: {}", status.state);
            println!(
                "Auth method: {}",
                status.auth_method.as_deref().unwrap_or("unknown")
            );
            if let Some(expiry) = status.expiry {
                println!("Access token expires: {expiry}");
            }
            match status.state {
                SessionState::Fresh => Ok(()),
                SessionState::NeedsRefresh => {
                    let refreshed = session.refresh_now().await?;
                    println!(
                        "Refreshed; access token expires: {}",
                        refreshed.token.expiry
                    );
                    Ok(())
                }
                state => anyhow::bail!("{state}"),
            }
        })
    }

    fn logout(&self) -> anyhow::Result<()> {
        println!(
            "agy-api uses the agy CLI's session and never deletes it; run /logout inside `agy` \
             instead."
        );
        Ok(())
    }
}

pub(crate) static AGY_API_CLI: AgyApiCli = AgyApiCli;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_is_a_positive_int64_and_stable_per_conversation() {
        for conversation in [None, Some(""), Some("toy-session"), Some("another")] {
            for _ in 0..64 {
                let id: i64 = session_id(conversation).parse().expect("int64");
                assert!(id > 0, "{conversation:?}: {id}");
            }
        }
        assert_eq!(
            session_id(Some("toy-session")),
            session_id(Some("toy-session"))
        );
        assert_ne!(session_id(Some("toy-session")), session_id(Some("another")));
    }
}
