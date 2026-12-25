//! The `agy` CLI's stored Antigravity session: read, refresh, write back.
//!
//! The CLI owns the file and rewrites it whenever it refreshes, so every call
//! re-reads it and nothing is cached in memory. A refresh runs under one
//! process-wide lock and re-reads the file first; the write-back edits only the
//! token fields and never replaces a session the user signed into meanwhile.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::Mutex as AsyncMutex;

const REFRESH_MARGIN: time::Duration = time::Duration::minutes(5);
const SIGNED_OUT_COOLDOWN: Duration = Duration::from_secs(5 * 60);

static REFRESH_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));
/// Terminal refresh verdicts by refresh token, so a dead session is not hammered.
static SIGNED_OUT: LazyLock<Mutex<HashMap<String, (Instant, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, PartialEq, Eq)]
pub struct AgyToken {
    pub access_token: String,
    pub refresh_token: String,
    pub expiry: OffsetDateTime,
}

impl fmt::Debug for AgyToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgyToken")
            .field("access_token", &redact(&self.access_token))
            .field("refresh_token", &redact(&self.refresh_token))
            .field("expiry", &self.expiry)
            .finish()
    }
}

fn redact(secret: &str) -> String {
    format!("{}…", secret.chars().take(6).collect::<String>())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgySession {
    pub token: AgyToken,
    pub email: Option<String>,
    pub auth_method: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error(
        "Antigravity is switched off; set CCP_AGY_API_ENABLED=1 (or agyApi.enabled in config.json) to use it"
    )]
    Disabled,
    #[error(
        "the Antigravity OAuth client is not configured; set CCP_AGY_API_CLIENT_ID and \
         CCP_AGY_API_CLIENT_SECRET (or agyApi.clientId and agyApi.clientSecret in config.json) \
         to the values from your own Antigravity install"
    )]
    NoClient,
    #[error("no Antigravity session at {}; run `agy` once and sign in", .0.display())]
    NoSession(PathBuf),
    #[error("cannot read the Antigravity session at {}: {}", .0.display(), .1)]
    Unreadable(PathBuf, String),
    #[error("the Antigravity session is signed out ({0}); run `agy` and sign in again")]
    SignedOut(String),
    #[error("refreshing the Antigravity session failed: {0}")]
    RefreshFailed(String),
    #[error("cannot save the refreshed Antigravity session to {}: {}", .0.display(), .1)]
    WriteFailed(PathBuf, String),
}

impl SessionError {
    /// Only a sign-in fixes a terminal error; every other one may pass on retry.
    pub fn is_terminal(&self) -> bool {
        matches!(self, SessionError::SignedOut(_) | SessionError::Disabled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    NoSession,
    Unreadable(String),
    Fresh,
    NeedsRefresh,
    SignedOut(String),
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionState::NoSession => f.write_str("no session: run `agy` and sign in"),
            SessionState::Unreadable(why) => write!(f, "unreadable: {why}"),
            SessionState::Fresh => f.write_str("signed in"),
            SessionState::NeedsRefresh => f.write_str("signed in, refreshes on next use"),
            SessionState::SignedOut(why) => write!(f, "signed out ({why}): run `agy` and sign in"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub path: PathBuf,
    pub email: Option<String>,
    pub auth_method: Option<String>,
    pub expiry: Option<OffsetDateTime>,
    pub state: SessionState,
}

pub struct AgySessionManager {
    path: PathBuf,
    token_url: String,
    client_id: String,
    client_secret: String,
    http: reqwest::Client,
}

impl AgySessionManager {
    pub fn from_config() -> Result<Self, SessionError> {
        if !crate::config::agy_api_enabled() {
            return Err(SessionError::Disabled);
        }
        let (Some(client_id), Some(client_secret)) = (
            crate::config::agy_api_client_id(),
            crate::config::agy_api_client_secret(),
        ) else {
            return Err(SessionError::NoClient);
        };
        Ok(Self {
            path: crate::config::agy_api_token_file(),
            token_url: crate::config::agy_api_token_url(),
            client_id,
            client_secret,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("failed to create the Antigravity OAuth client"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<AgySession>, SessionError> {
        let Some(doc) = self.read_doc()? else {
            return Ok(None);
        };
        parse_session(&doc)
            .map(Some)
            .map_err(|why| SessionError::Unreadable(self.path.clone(), why))
    }

    pub async fn access_token(&self) -> Result<String, SessionError> {
        let session = self.require()?;
        if is_fresh(&session.token) {
            return Ok(session.token.access_token);
        }
        let _guard = REFRESH_LOCK.lock().await;
        let session = self.require()?;
        if is_fresh(&session.token) {
            return Ok(session.token.access_token);
        }
        Ok(self.refresh_locked(session).await?.token.access_token)
    }

    /// The 401 retry hook: refreshes unless the file already moved past `rejected_access`.
    pub async fn force_refresh(&self, rejected_access: &str) -> Result<String, SessionError> {
        let _guard = REFRESH_LOCK.lock().await;
        let session = self.require()?;
        if session.token.access_token != rejected_access {
            return Ok(session.token.access_token);
        }
        Ok(self.refresh_locked(session).await?.token.access_token)
    }

    pub async fn refresh_now(&self) -> Result<AgySession, SessionError> {
        let _guard = REFRESH_LOCK.lock().await;
        let session = self.require()?;
        self.refresh_locked(session).await
    }

    pub async fn status(&self) -> SessionStatus {
        let mut status = SessionStatus {
            path: self.path.clone(),
            email: None,
            auth_method: None,
            expiry: None,
            state: SessionState::NoSession,
        };
        match self.load() {
            Ok(None) => {}
            Err(err) => status.state = SessionState::Unreadable(err.to_string()),
            Ok(Some(session)) => {
                status.state = match signed_out_verdict(&session.token.refresh_token) {
                    Some(why) => SessionState::SignedOut(why),
                    None if is_fresh(&session.token) => SessionState::Fresh,
                    None => SessionState::NeedsRefresh,
                };
                status.email = session.email;
                status.auth_method = session.auth_method;
                status.expiry = Some(session.token.expiry);
            }
        }
        status
    }

    fn require(&self) -> Result<AgySession, SessionError> {
        self.load()?
            .ok_or_else(|| SessionError::NoSession(self.path.clone()))
    }

    fn read_doc(&self) -> Result<Option<Value>, SessionError> {
        let raw = match std::fs::read(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(SessionError::Unreadable(self.path.clone(), err.to_string())),
        };
        serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|err| SessionError::Unreadable(self.path.clone(), format!("not JSON: {err}")))
    }

    async fn refresh_locked(&self, session: AgySession) -> Result<AgySession, SessionError> {
        let refresh_token = session.token.refresh_token.clone();
        if let Some(why) = signed_out_verdict(&refresh_token) {
            return Err(SessionError::SignedOut(why));
        }
        match self.request_grant(&refresh_token).await {
            Ok(grant) => self.write_back(session, grant),
            Err(Refusal::Transient(why)) => {
                tracing::warn!(path = %self.path.display(), "agy session refresh failed: {why}");
                Err(SessionError::RefreshFailed(why))
            }
            Err(Refusal::Terminal(why)) => {
                if let Some(latest) = self.load()?
                    && latest.token.refresh_token != refresh_token
                {
                    return Ok(latest);
                }
                tracing::warn!(path = %self.path.display(), "agy session signed out: {why}");
                if let Ok(mut verdicts) = SIGNED_OUT.lock() {
                    verdicts.insert(refresh_token, (Instant::now(), why.clone()));
                }
                Err(SessionError::SignedOut(why))
            }
        }
    }

    async fn request_grant(&self, refresh_token: &str) -> Result<Grant, Refusal> {
        let form = [
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];
        let response = self
            .http
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .map_err(|err| Refusal::Transient(format!("token endpoint unreachable: {err}")))?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .map_err(|err| Refusal::Transient(format!("token response cut off: {err}")))?;
        classify_grant(status, &body)
    }

    fn write_back(&self, session: AgySession, grant: Grant) -> Result<AgySession, SessionError> {
        let mut doc = self.read_doc()?.unwrap_or(Value::Null);
        let token = doc
            .get_mut("token")
            .and_then(Value::as_object_mut)
            .filter(|token| {
                token.get("refresh_token").and_then(Value::as_str)
                    == Some(session.token.refresh_token.as_str())
            });
        let Some(token) = token else {
            // The user signed in again while this refresh ran: theirs is the session now.
            return self.require();
        };
        let expiry = OffsetDateTime::now_utc() + time::Duration::seconds(grant.expires_in);
        let expiry_text = expiry
            .format(&Rfc3339)
            .map_err(|err| SessionError::WriteFailed(self.path.clone(), err.to_string()))?;
        token.insert("access_token".into(), grant.access_token.clone().into());
        token.insert("expiry".into(), expiry_text.into());
        token.insert("expires_in".into(), grant.expires_in.into());
        if let Some(refresh_token) = &grant.refresh_token {
            token.insert("refresh_token".into(), refresh_token.clone().into());
        }
        write_atomic(&self.path, &doc)
            .map_err(|err| SessionError::WriteFailed(self.path.clone(), err.to_string()))?;
        tracing::info!(path = %self.path.display(), %expiry, "agy session refreshed");
        Ok(AgySession {
            token: AgyToken {
                access_token: grant.access_token,
                refresh_token: grant.refresh_token.unwrap_or(session.token.refresh_token),
                expiry,
            },
            ..session
        })
    }
}

fn is_fresh(token: &AgyToken) -> bool {
    token.expiry - OffsetDateTime::now_utc() > REFRESH_MARGIN
}

fn signed_out_verdict(refresh_token: &str) -> Option<String> {
    let verdicts = SIGNED_OUT.lock().ok()?;
    let (at, why) = verdicts.get(refresh_token)?;
    (at.elapsed() < SIGNED_OUT_COOLDOWN).then(|| why.clone())
}

fn parse_session(doc: &Value) -> Result<AgySession, String> {
    let text = |pointer: &str| doc.pointer(pointer).and_then(Value::as_str);
    let required = |pointer: &str| {
        text(pointer)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("{pointer} is missing; run `agy` and sign in again"))
    };
    Ok(AgySession {
        token: AgyToken {
            access_token: required("/token/access_token")?,
            refresh_token: required("/token/refresh_token")?,
            // Missing or unparseable means expired: the next use refreshes it.
            expiry: text("/token/expiry")
                .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok())
                .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        },
        email: text("/id_token_email").map(str::to_string),
        auth_method: text("/auth_method").map(str::to_string),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Grant {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    Terminal(String),
    Transient(String),
}

fn classify_grant(status: u16, body: &[u8]) -> Result<Grant, Refusal> {
    #[derive(Deserialize)]
    struct Success {
        access_token: String,
        expires_in: i64,
        refresh_token: Option<String>,
    }
    #[derive(Deserialize)]
    struct Failure {
        error: String,
        error_description: Option<String>,
    }

    if (200..300).contains(&status) {
        return match serde_json::from_slice::<Success>(body) {
            Ok(ok) if !ok.access_token.is_empty() && ok.expires_in > 0 => Ok(Grant {
                access_token: ok.access_token,
                expires_in: ok.expires_in,
                refresh_token: ok.refresh_token.filter(|token| !token.is_empty()),
            }),
            _ => Err(Refusal::Transient(format!(
                "token endpoint returned {status} without a usable access token"
            ))),
        };
    }
    let failure = serde_json::from_slice::<Failure>(body).ok();
    let Some(Failure {
        error,
        error_description,
    }) = failure.filter(|_| matches!(status, 400 | 401 | 403))
    else {
        return Err(Refusal::Transient(format!(
            "token endpoint returned {status}"
        )));
    };
    let description = error_description.unwrap_or_default();
    let lower = description.to_ascii_lowercase();
    match error.as_str() {
        "invalid_grant" if lower.contains("expired") || lower.contains("revoked") => {
            Err(Refusal::Terminal(format!("invalid_grant: {description}")))
        }
        "invalid_grant" => Err(Refusal::Terminal(format!(
            "invalid_grant, revocation unconfirmed: {description}"
        ))),
        "invalid_client"
        | "unauthorized_client"
        | "invalid_rapt"
        | "token_revoked"
        | "refresh_token_expired" => Err(Refusal::Terminal(format!("{error}: {description}"))),
        _ => Err(Refusal::Transient(format!(
            "token endpoint returned {status} {error}: {description}"
        ))),
    }
}

/// Temp file beside the target, mode 600, then rename: readers see the old or the new file.
fn write_atomic(path: &Path, doc: &Value) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = options.open(&tmp).and_then(|mut file| {
        file.write_all(&serde_json::to_vec(doc)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_accepts_nanoseconds_and_offsets() {
        let doc = serde_json::json!({
            "token": {"access_token": "a", "refresh_token": "r",
                      "expiry": "2026-12-06T19:30:10.487323298-05:00"},
            "auth_method": "consumer", "id_token_email": "user@example.com"
        });
        let session = parse_session(&doc).unwrap();
        assert_eq!(session.token.expiry.unix_timestamp(), 1_796_603_410);
        assert_eq!(session.token.expiry.nanosecond(), 487_323_298);
        assert_eq!(session.email.as_deref(), Some("user@example.com"));
        assert_eq!(session.auth_method.as_deref(), Some("consumer"));
    }

    #[test]
    fn missing_or_bad_expiry_reads_as_expired() {
        for expiry in [Value::Null, Value::from("yesterday")] {
            let doc = serde_json::json!({"token": {"access_token": "a", "refresh_token": "r", "expiry": expiry}});
            let token = parse_session(&doc).unwrap().token;
            assert_eq!(token.expiry, OffsetDateTime::UNIX_EPOCH);
            assert!(!is_fresh(&token));
        }
    }

    #[test]
    fn missing_tokens_are_reported_not_panicked() {
        let err = parse_session(&serde_json::json!({"token": {"access_token": "a"}})).unwrap_err();
        assert!(err.contains("/token/refresh_token"), "{err}");
        assert!(parse_session(&serde_json::json!([1, 2])).is_err());
    }

    #[test]
    fn grant_failures_split_into_terminal_and_transient() {
        let terminal = |status, body: &str| {
            matches!(
                classify_grant(status, body.as_bytes()),
                Err(Refusal::Terminal(_))
            )
        };
        assert!(terminal(
            400,
            r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#
        ));
        assert!(terminal(401, r#"{"error":"invalid_client"}"#));
        assert!(terminal(403, r#"{"error":"invalid_rapt"}"#));
        assert!(terminal(400, r#"{"error":"refresh_token_expired"}"#));
        assert_eq!(
            classify_grant(400, br#"{"error":"invalid_grant"}"#),
            Err(Refusal::Terminal(
                "invalid_grant, revocation unconfirmed: ".into()
            ))
        );
        assert!(!terminal(400, r#"{"error":"invalid_request"}"#));
        assert!(!terminal(500, r#"{"error":"invalid_grant"}"#));
        assert!(!terminal(503, "<html>"));
        assert!(!terminal(200, r#"{"token_type":"Bearer"}"#));
    }

    #[test]
    fn grant_keeps_a_rotated_refresh_token_only_when_present() {
        let grant = classify_grant(200, br#"{"access_token":"new","expires_in":3599}"#).unwrap();
        assert_eq!(grant.refresh_token, None);
        let grant = classify_grant(
            200,
            br#"{"access_token":"new","expires_in":3599,"refresh_token":"next"}"#,
        )
        .unwrap();
        assert_eq!(grant.refresh_token.as_deref(), Some("next"));
    }

    #[tokio::test]
    async fn a_caller_waiting_on_the_lock_rereads_the_file_and_skips_its_refresh() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("session");
        let write = |access: &str, expiry: OffsetDateTime| {
            let doc = serde_json::json!({"token": {"access_token": access, "refresh_token": "toy-refresh-waiter",
                "expiry": expiry.format(&Rfc3339).unwrap()}});
            std::fs::write(&path, doc.to_string()).unwrap();
        };
        write("stale", OffsetDateTime::UNIX_EPOCH);
        let manager = std::sync::Arc::new(AgySessionManager {
            path: path.clone(),
            token_url: "http://127.0.0.1:1/never-called".into(),
            client_id: "toy".into(),
            client_secret: "toy".into(),
            http: reqwest::Client::new(),
        });

        let held = REFRESH_LOCK.lock().await;
        let waiter = tokio::spawn({
            let manager = manager.clone();
            async move { manager.access_token().await }
        });
        tokio::task::yield_now().await;
        write(
            "renewed-elsewhere",
            OffsetDateTime::now_utc() + time::Duration::hours(1),
        );
        drop(held);

        assert_eq!(waiter.await.unwrap().unwrap(), "renewed-elsewhere");
    }

    #[test]
    fn debug_never_prints_whole_tokens() {
        let token = AgyToken {
            access_token: "toy-secret-access".into(),
            refresh_token: "toy-secret-refresh".into(),
            expiry: OffsetDateTime::UNIX_EPOCH,
        };
        let shown = format!("{token:?}");
        assert!(!shown.contains("secret"), "{shown}");
    }
}
