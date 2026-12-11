use futures_util::StreamExt;

use crate::config;
use crate::providers::cursor::connect::{ConnectFrameDecoder, FLAG_END, encode_connect_frame};
use crate::providers::cursor::model::CursorModelResolution;
use crate::providers::cursor::proto::{bytes_field, string_field, varint_field};
use crate::providers::cursor::request::InferenceRequest;
use crate::providers::cursor::response::{CursorDecodeError, decode_upstream_response};

/// Longest silence between two chunks of a reply. Cursor streams thinking as it goes, so a
/// longer gap means the stream is stuck, not that the model is thinking.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Connecting, the TLS handshake and the response headers. The reply itself is bounded by
/// `IDLE_TIMEOUT` only, since a long generation is silent between chunks.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const HEADERS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// HTTP/2 client for `aiserver.v1.InferenceService/RunInference`.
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
        // HTTP/2 prior knowledge for cleartext URLs (mock testing), TLS ALPN for https.
        let base_url = config::cursor_base_url();
        let mut builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
        if base_url.starts_with("http://") {
            builder = builder.http2_prior_knowledge();
        }
        let client = builder.build().expect("CursorHttpClient: reqwest client");
        Self { client, base_url }
    }

    pub fn url(&self) -> String {
        format!(
            "{}/aiserver.v1.InferenceService/RunInference",
            self.base_url.trim_end_matches('/')
        )
    }

    /// One model invocation: run request, invoke, finish, then the whole reply up to its END
    /// frame. The client runs every tool, so Cursor asks nothing back on the stream. The body is
    /// the Connect frames, for [`decode_upstream_response`].
    pub async fn run_inference(
        &self,
        token: &str,
        request: &InferenceRequest,
        model: &str,
    ) -> Result<Vec<u8>, CursorError> {
        let resolved = super::model::resolve_cursor_model(model)
            .map_err(|e| CursorError::internal(format!("model resolution: {e}")))?;
        super::model::prepare_catalog(token).await;
        let resolved = super::model::apply_catalog(resolved, &super::model::catalog());
        let request_id = uuid::Uuid::new_v4().to_string();

        let response = self
            .client
            .post(self.url())
            .bearer_auth(token)
            .header("content-type", "application/connect+proto")
            .header("connect-protocol-version", "1")
            .header("connect-accept-encoding", "gzip")
            .header("user-agent", "connect-es/1.6.1")
            .header("x-cursor-client-type", "cli")
            .header("x-cursor-client-version", config::cursor_client_version())
            .header("x-ghost-mode", "true")
            .header("x-cursor-streaming", "true")
            .header("x-request-id", &request_id)
            .header("x-original-request-id", &request_id)
            .body(run_frames(&resolved, &request.encode()))
            .send();
        let response = tokio::time::timeout(HEADERS_TIMEOUT, response)
            .await
            .map_err(|_| {
                CursorError::internal(format!(
                    "Cursor sent no response headers for {} s",
                    HEADERS_TIMEOUT.as_secs()
                ))
            })?
            .map_err(CursorError::from_reqwest)?;

        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(http::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        let mut frames = ConnectFrameDecoder::new();
        loop {
            match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    body.extend_from_slice(&chunk);
                    let ended = frames
                        .push(&chunk)
                        .is_ok_and(|frames| frames.iter().any(|frame| frame.flags & FLAG_END != 0));
                    if status < 400 && ended {
                        break;
                    }
                }
                Ok(Some(Err(error))) => {
                    return cut(body, format!("Cursor stream broke: {error}"));
                }
                Ok(None) => break,
                Err(_) => {
                    let silent = IDLE_TIMEOUT.as_secs();
                    return cut(body, format!("Cursor sent nothing for {silent} s"));
                }
            }
        }
        if status >= 400 {
            let mut error = CursorError::new(
                status,
                "Cursor upstream error",
                Some(String::from_utf8_lossy(&body).into_owned()),
            );
            error.retry_after = retry_after;
            return Err(error);
        }
        Ok(body)
    }
}

/// A stream that broke or went silent. If what arrived is already a refusal (usage and no
/// reply) it goes on to be decoded as one; anything else is a broken transport.
fn cut(body: Vec<u8>, why: String) -> Result<Vec<u8>, CursorError> {
    match decode_upstream_response(&body) {
        Err(CursorDecodeError::Refused) => Ok(body),
        _ => Err(CursorError::internal(why)),
    }
}

/// `InferenceRequestedModel`: the catalog name plus the variant's parameter values.
fn model_message(resolved: &CursorModelResolution) -> Vec<u8> {
    let mut out = string_field(1, &resolved.model_id);
    let fast = [("fast".to_string(), resolved.fast.to_string())];
    for (id, value) in resolved.parameters.as_deref().unwrap_or(&fast) {
        let mut parameter = string_field(1, id);
        parameter.extend(string_field(2, value));
        out.extend(bytes_field(3, &parameter));
    }
    out
}

/// `RunInferenceClientMessage`s: `run_request` (1), `invoke_model` (2), `finish_run` (4).
pub fn run_frames(resolved: &CursorModelResolution, request: &[u8]) -> Vec<u8> {
    let mut run = string_field(1, &uuid::Uuid::new_v4().to_string());
    run.extend(bytes_field(3, &model_message(resolved)));
    run.extend(string_field(5, "agent"));
    let mut invoke = string_field(1, &uuid::Uuid::new_v4().to_string());
    invoke.extend(bytes_field(2, request));
    [
        encode_connect_frame(bytes_field(1, &run), 0),
        encode_connect_frame(bytes_field(2, &invoke), 0),
        encode_connect_frame(bytes_field(4, &varint_field(2, 1)), 0),
    ]
    .concat()
}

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
        Self::new(502, message, None)
    }

    pub fn from_reqwest(e: reqwest::Error) -> Self {
        Self::new(e.status().map_or(502, |s| s.as_u16()), e.to_string(), None)
    }
}

impl std::fmt::Display for CursorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cursor error {}: {}", self.status, self.message)
    }
}

impl std::error::Error for CursorError {}
