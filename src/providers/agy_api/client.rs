//! HTTP client for Antigravity's Cloud Code endpoint (`<base>/v1internal:<method>`).
//!
//! The caller supplies the access token per call; the client holds no credentials.
//! Streams are returned as raw body bytes and are never bounded by an overall timeout.

use std::time::Duration;

use futures_util::{Stream, StreamExt};
use http::{HeaderMap, StatusCode};
use serde_json::Value;

use crate::provider::{ProviderError, ProviderErrorKind};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

pub struct AgyApiClient {
    http: reqwest::Client,
    base_url: String,
    user_agent: String,
}

impl AgyApiClient {
    pub fn new(
        base_url: impl Into<String>,
        user_agent: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .tcp_nodelay(true)
            .build()
            .map_err(|err| upstream(format!("cannot build the Antigravity client: {err}")))?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            user_agent: user_agent.into(),
        })
    }

    pub async fn fetch_available_models(&self, token: &str) -> Result<Value, ProviderError> {
        let response = self
            .post("fetchAvailableModels", token, &serde_json::json!({}))
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
            .map_err(|err| upstream(format!("cannot reach Antigravity: {err}")))?;
        let response = ensure_success(response).await?;
        response
            .json()
            .await
            .map_err(|err| upstream(format!("Antigravity model list is not JSON: {err}")))
    }

    pub async fn stream_generate(
        &self,
        token: &str,
        envelope: &Value,
    ) -> Result<impl Stream<Item = Result<bytes::Bytes, ProviderError>> + Send + use<>, ProviderError>
    {
        let response = self
            .post("streamGenerateContent?alt=sse", token, envelope)
            .send()
            .await
            .map_err(|err| upstream(format!("cannot reach Antigravity: {err}")))?;
        let response = ensure_success(response).await?;
        Ok(response.bytes_stream().map(|chunk| {
            chunk.map_err(|err| upstream(format!("Antigravity stream failed: {err}")))
        }))
    }

    fn post(&self, method: &str, token: &str, body: &Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}/v1internal:{method}", self.base_url))
            .bearer_auth(token)
            .header(http::header::USER_AGENT, &self.user_agent)
            .json(body)
    }
}

async fn ensure_success(response: reqwest::Response) -> Result<reqwest::Response, ProviderError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.bytes().await.unwrap_or_default();
    Err(error_from_response(status, &headers, &body))
}

fn upstream(message: String) -> ProviderError {
    ProviderError::new(StatusCode::BAD_GATEWAY, ProviderErrorKind::Api, message)
}

/// Maps a non-2xx Cloud Code reply (`{"error":{"code","message","status","details"}}`).
pub fn error_from_response(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> ProviderError {
    let error = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|doc| doc.get("error").cloned())
        .unwrap_or(Value::Null);
    let detail = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Antigravity returned {status}"));
    let (status_out, kind) = match status.as_u16() {
        401 => (StatusCode::UNAUTHORIZED, ProviderErrorKind::Authentication),
        403 | 429 => (StatusCode::TOO_MANY_REQUESTS, ProviderErrorKind::RateLimit),
        400..=499 => (StatusCode::BAD_REQUEST, ProviderErrorKind::InvalidRequest),
        _ => (StatusCode::BAD_GATEWAY, ProviderErrorKind::Api),
    };
    let mut out = ProviderError::new(status_out, kind, format!("Antigravity {status}: {detail}"));
    out.code = error
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string);
    if status == StatusCode::TOO_MANY_REQUESTS {
        out.retry_after = headers
            .get(http::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .or_else(|| retry_delay_secs(&error));
    }
    out
}

/// `google.rpc.RetryInfo.retryDelay` ("3.5s"), rounded up to whole seconds.
fn retry_delay_secs(error: &Value) -> Option<String> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .filter(|detail| {
            detail
                .get("@type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.ends_with("RetryInfo"))
        })
        .find_map(|detail| {
            detail
                .get("retryDelay")?
                .as_str()?
                .strip_suffix('s')?
                .parse::<f64>()
                .ok()
        })
        .map(|secs| (secs.ceil() as u64).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(status: u16, headers: &[(&str, &str)], body: &str) -> ProviderError {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        error_from_response(StatusCode::from_u16(status).unwrap(), &map, body.as_bytes())
    }

    #[test]
    fn status_classes_map_to_provider_errors() {
        let unauthorized = map(
            401,
            &[],
            r#"{"error":{"code":401,"message":"Request had invalid authentication credentials.","status":"UNAUTHENTICATED"}}"#,
        );
        assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);
        assert_eq!(unauthorized.kind, ProviderErrorKind::Authentication);
        assert!(unauthorized.message.contains("invalid authentication"));
        assert_eq!(unauthorized.code.as_deref(), Some("UNAUTHENTICATED"));

        let forbidden = map(
            403,
            &[],
            r#"{"error":{"code":403,"message":"Terms of service violation","status":"PERMISSION_DENIED"}}"#,
        );
        assert_eq!(forbidden.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(forbidden.kind, ProviderErrorKind::RateLimit);
        assert!(forbidden.message.contains("Terms of service"));

        let bad = map(400, &[], r#"{"error":{"message":"bad schema"}}"#);
        assert_eq!(
            (bad.status, bad.kind),
            (StatusCode::BAD_REQUEST, ProviderErrorKind::InvalidRequest)
        );

        let down = map(503, &[], "<html>unavailable</html>");
        assert_eq!(
            (down.status, down.kind),
            (StatusCode::BAD_GATEWAY, ProviderErrorKind::Api)
        );
        assert!(down.message.contains("503"));

        let redirect = map(302, &[("location", "https://example.com/")], "");
        assert_eq!(redirect.kind, ProviderErrorKind::Api);
    }

    #[test]
    fn rate_limit_carries_retry_after_from_header_or_retry_info() {
        let header = map(429, &[("retry-after", "17")], "{}");
        assert_eq!(header.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(header.kind, ProviderErrorKind::RateLimit);
        assert_eq!(header.retry_after.as_deref(), Some("17"));

        let body = map(
            429,
            &[],
            r#"{"error":{"code":429,"message":"Resource exhausted","status":"RESOURCE_EXHAUSTED",
                "details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"3.2s"}]}}"#,
        );
        assert_eq!(body.retry_after.as_deref(), Some("4"));
        assert_eq!(body.code.as_deref(), Some("RESOURCE_EXHAUSTED"));
    }
}
