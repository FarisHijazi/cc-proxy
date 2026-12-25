//! The agy-api session (the `agy` CLI's token file) and the Cloud Code client,
//! against one-shot mock servers and temp files. Never reads the real `~/.gemini`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use claude_codex::provider::ProviderErrorKind;
use claude_codex::providers::agy_api::client::AgyApiClient;
use claude_codex::providers::agy_api::session::{AgySessionManager, SessionError, SessionState};
use futures_util::StreamExt;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

static ENV_LOCK: Mutex<()> = Mutex::new(());
const TOY_CLIENT_ID: &str = "toy-client-id";
const TOY_CLIENT_SECRET: &str = "toy-client-secret";

/// Applies `vars` (None unsets) only while `build` runs, so no lock is held across an await.
fn with_env<T>(vars: &[(&str, Option<&str>)], build: impl FnOnce() -> T) -> T {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old: Vec<_> = vars
        .iter()
        .map(|(key, _)| (*key, std::env::var_os(key)))
        .collect();
    for (key, value) in vars {
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
    let built = build();
    for (key, value) in old {
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
    built
}

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::TempDir::new().unwrap(),
        }
    }

    fn token_file(&self) -> PathBuf {
        self.dir.path().join("antigravity-oauth-token")
    }

    fn manager(&self, token_url: &str) -> AgySessionManager {
        let config = self.dir.path().to_string_lossy().into_owned();
        let file = self.token_file().to_string_lossy().into_owned();
        with_env(
            &[
                ("CCP_CONFIG_DIR", Some(&config)),
                ("CCP_AGY_API_TOKEN_FILE", Some(&file)),
                ("CCP_AGY_API_TOKEN_URL", Some(token_url)),
                ("CCP_AGY_API_ENABLED", Some("1")),
                ("CCP_AGY_API_CLIENT_ID", Some(TOY_CLIENT_ID)),
                ("CCP_AGY_API_CLIENT_SECRET", Some(TOY_CLIENT_SECRET)),
            ],
            AgySessionManager::from_config,
        )
        .unwrap()
    }

    fn write_session(&self, access: &str, refresh: &str, expiry: OffsetDateTime) {
        let doc = json!({
            "token": {
                "access_token": access,
                "token_type": "Bearer",
                "refresh_token": refresh,
                "expiry": expiry.format(&Rfc3339).unwrap(),
                "expires_in": 3599,
                "id_token": "toy-id-token"
            },
            "auth_method": "consumer",
            "id_token_email": "user@example.com",
            "project_id": "toy-project"
        });
        std::fs::write(self.token_file(), serde_json::to_vec(&doc).unwrap()).unwrap();
    }

    fn read(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.token_file()).unwrap()).unwrap()
    }
}

fn expired() -> OffsetDateTime {
    OffsetDateTime::now_utc() - time::Duration::minutes(1)
}

fn fresh() -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::minutes(50)
}

/// An address nothing listens on: any call to it fails fast.
fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/token", listener.local_addr().unwrap())
}

struct Mock {
    url: String,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
}

/// Serves every connection with `respond(hit, request)`: chunks written apart in time.
fn mock(respond: impl Fn(usize, &str) -> Vec<Vec<u8>> + Send + 'static) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (server_hits, server_requests) = (hits.clone(), requests.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let request = read_request(&mut stream);
            let hit = server_hits.fetch_add(1, Ordering::SeqCst);
            server_requests.lock().unwrap().push(request.clone());
            for (index, chunk) in respond(hit, &request).iter().enumerate() {
                if index > 0 {
                    std::thread::sleep(Duration::from_millis(40));
                }
                if stream
                    .write_all(chunk)
                    .and_then(|_| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    Mock {
        url,
        hits,
        requests,
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let read = stream.read(&mut buf).unwrap();
        raw.extend_from_slice(&buf[..read]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if raw.len() >= end + 4 + length || read == 0 {
                return text;
            }
        } else if read == 0 {
            return text;
        }
    }
}

fn reply(status: &str, extra_headers: &str, body: &str) -> Vec<Vec<u8>> {
    vec![
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    ]
}

fn grant(access: &str) -> String {
    json!({"access_token": access, "expires_in": 3599, "id_token": "toy", "scope": "openid", "token_type": "Bearer"})
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_concurrent_callers_share_one_refresh_and_keep_foreign_keys() {
    let fixture = Fixture::new();
    fixture.write_session("old-access", "toy-refresh-concurrent", expired());
    let server = mock(|_, _| {
        std::thread::sleep(Duration::from_millis(200));
        reply("200 OK", "", &grant("new-access"))
    });
    let manager = Arc::new(fixture.manager(&format!("{}/token", server.url)));

    let callers: Vec<_> = (0..20)
        .map(|_| {
            let manager = manager.clone();
            tokio::spawn(async move { manager.access_token().await })
        })
        .collect();
    for caller in futures_util::future::join_all(callers).await {
        assert_eq!(caller.unwrap().unwrap(), "new-access");
    }

    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    let request = server.requests.lock().unwrap()[0].clone();
    assert!(request.starts_with("POST /token "), "{request}");
    for field in [
        "grant_type=refresh_token",
        "refresh_token=toy-refresh-concurrent",
        "client_id=toy-client-id",
        "client_secret=toy-client-secret",
    ] {
        assert!(request.contains(field), "missing {field}");
    }

    let doc = fixture.read();
    assert_eq!(doc["token"]["access_token"], "new-access");
    assert_eq!(doc["token"]["refresh_token"], "toy-refresh-concurrent");
    assert_eq!(doc["token"]["expires_in"], 3599);
    assert_eq!(doc["token"]["token_type"], "Bearer");
    assert_eq!(doc["token"]["id_token"], "toy-id-token");
    assert_eq!(doc["project_id"], "toy-project");
    assert_eq!(doc["id_token_email"], "user@example.com");
    let expiry = OffsetDateTime::parse(doc["token"]["expiry"].as_str().unwrap(), &Rfc3339).unwrap();
    assert!(expiry > OffsetDateTime::now_utc() + time::Duration::minutes(55));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(fixture.token_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let leftovers = std::fs::read_dir(fixture.dir.path()).unwrap().count();
    assert_eq!(leftovers, 1, "no temp file is left beside the session");
}

#[tokio::test]
async fn a_fresh_token_needs_no_network_and_no_write() {
    let fixture = Fixture::new();
    fixture.write_session("fresh-access", "toy-refresh-fresh", fresh());
    let before = std::fs::read(fixture.token_file()).unwrap();
    let manager = fixture.manager(&dead_url());

    assert_eq!(manager.access_token().await.unwrap(), "fresh-access");
    assert_eq!(std::fs::read(fixture.token_file()).unwrap(), before);
    let status = manager.status().await;
    assert_eq!(status.state, SessionState::Fresh);
    assert_eq!(status.email.as_deref(), Some("user@example.com"));
    assert_eq!(status.auth_method.as_deref(), Some("consumer"));
}

#[tokio::test]
async fn force_refresh_returns_a_token_another_process_already_replaced() {
    let fixture = Fixture::new();
    fixture.write_session("replaced-access", "toy-refresh-replaced", fresh());
    let manager = fixture.manager(&dead_url());

    assert_eq!(
        manager.force_refresh("rejected-access").await.unwrap(),
        "replaced-access"
    );
}

#[tokio::test]
async fn force_refresh_refreshes_the_rejected_token_even_when_unexpired() {
    let fixture = Fixture::new();
    fixture.write_session("rejected-access", "toy-refresh-rejected", fresh());
    let server = mock(|_, _| reply("200 OK", "", &grant("after-401")));
    let manager = fixture.manager(&format!("{}/token", server.url));

    assert_eq!(
        manager.force_refresh("rejected-access").await.unwrap(),
        "after-401"
    );
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.read()["token"]["access_token"], "after-401");
}

#[tokio::test]
async fn a_sign_in_during_the_refresh_wins_and_is_not_overwritten() {
    let fixture = Fixture::new();
    fixture.write_session("old-access", "toy-refresh-before-signin", expired());
    let token_file = fixture.token_file();
    let server = mock(move |_, _| {
        let doc = json!({"token": {"access_token": "signed-in-access", "refresh_token": "toy-refresh-after-signin",
            "expiry": fresh().format(&Rfc3339).unwrap()}, "auth_method": "consumer"});
        std::fs::write(&token_file, serde_json::to_vec(&doc).unwrap()).unwrap();
        reply("200 OK", "", &grant("lost-race-access"))
    });
    let manager = fixture.manager(&format!("{}/token", server.url));

    assert_eq!(manager.access_token().await.unwrap(), "signed-in-access");
    let doc = fixture.read();
    assert_eq!(doc["token"]["access_token"], "signed-in-access");
    assert_eq!(doc["token"]["refresh_token"], "toy-refresh-after-signin");
}

#[tokio::test]
async fn a_revoked_refresh_token_signs_out_without_a_refresh_storm() {
    let fixture = Fixture::new();
    fixture.write_session("old-access", "toy-refresh-revoked", expired());
    let before = std::fs::read(fixture.token_file()).unwrap();
    let server = mock(|_, _| {
        reply(
            "400 Bad Request",
            "",
            r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
        )
    });
    let manager = fixture.manager(&format!("{}/token", server.url));

    for _ in 0..3 {
        let err = manager.access_token().await.unwrap_err();
        assert!(err.is_terminal(), "{err}");
        assert!(matches!(err, SessionError::SignedOut(ref why) if why.contains("revoked")));
    }
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    assert!(matches!(
        manager.status().await.state,
        SessionState::SignedOut(_)
    ));
    assert_eq!(std::fs::read(fixture.token_file()).unwrap(), before);

    fixture.write_session("new-login-access", "toy-refresh-new-login", fresh());
    assert_eq!(manager.access_token().await.unwrap(), "new-login-access");
}

#[tokio::test]
async fn a_bare_invalid_grant_is_terminal_but_says_unconfirmed() {
    let fixture = Fixture::new();
    fixture.write_session("old-access", "toy-refresh-bare-grant", expired());
    let server = mock(|_, _| reply("400 Bad Request", "", r#"{"error":"invalid_grant"}"#));
    let manager = fixture.manager(&format!("{}/token", server.url));

    let err = manager.access_token().await.unwrap_err();
    assert!(err.is_terminal());
    assert!(err.to_string().contains("unconfirmed"), "{err}");
}

#[tokio::test]
async fn a_server_error_is_retried_on_the_next_call() {
    let fixture = Fixture::new();
    fixture.write_session("old-access", "toy-refresh-5xx", expired());
    let server = mock(|hit, _| match hit {
        0 => reply("503 Service Unavailable", "", "{}"),
        _ => reply("200 OK", "", &grant("recovered-access")),
    });
    let manager = fixture.manager(&format!("{}/token", server.url));

    let err = manager.access_token().await.unwrap_err();
    assert!(matches!(err, SessionError::RefreshFailed(_)), "{err}");
    assert!(!err.is_terminal());
    assert_eq!(manager.access_token().await.unwrap(), "recovered-access");
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_missing_file_is_no_session() {
    let fixture = Fixture::new();
    let manager = fixture.manager(&dead_url());

    assert_eq!(manager.load().unwrap(), None);
    let err = manager.access_token().await.unwrap_err();
    assert_eq!(err, SessionError::NoSession(fixture.token_file()));
    assert_eq!(manager.status().await.state, SessionState::NoSession);
    assert!(!fixture.token_file().exists());
}

#[tokio::test]
async fn malformed_json_is_unreadable_and_left_alone() {
    let fixture = Fixture::new();
    std::fs::write(fixture.token_file(), b"{\"token\": ").unwrap();
    let manager = fixture.manager(&dead_url());

    assert!(matches!(
        manager.access_token().await,
        Err(SessionError::Unreadable(..))
    ));
    assert!(matches!(
        manager.status().await.state,
        SessionState::Unreadable(_)
    ));
    assert_eq!(
        std::fs::read(fixture.token_file()).unwrap(),
        b"{\"token\": "
    );
}

#[test]
fn settings_come_from_env_then_config_json_then_defaults() {
    use claude_codex::config::{
        agy_api_base_url, agy_api_client_id, agy_api_client_secret, agy_api_listed,
        agy_api_system_as_user, agy_api_token_file, agy_api_user_agent,
    };
    let fixture = Fixture::new();
    let config = fixture.dir.path().to_string_lossy().into_owned();
    std::fs::write(
        fixture.dir.path().join("config.json"),
        r#"{"agyApi": {"enabled": true, "baseUrl": "http://from-file/", "tokenFile": "/from/file", "list": true, "systemAsUser": true, "clientId": "file-client-id", "clientSecret": "file-client-secret"}}"#,
    )
    .unwrap();

    let file_only = [
        ("CCP_CONFIG_DIR", Some(config.as_str())),
        ("CCP_AGY_API_ENABLED", None),
        ("CCP_AGY_API_BASE_URL", None),
        ("CCP_AGY_API_TOKEN_FILE", None),
        ("CCP_AGY_API_USER_AGENT", None),
        ("CCP_AGY_API_LIST", None),
        ("CCP_AGY_API_SYSTEM_AS_USER", None),
        ("CCP_AGY_API_CLIENT_ID", None),
        ("CCP_AGY_API_CLIENT_SECRET", None),
    ];
    let (base, file, agent, listed, system_as_user, client) = with_env(&file_only, || {
        (
            agy_api_base_url(),
            agy_api_token_file(),
            agy_api_user_agent(),
            agy_api_listed(),
            agy_api_system_as_user(),
            (agy_api_client_id(), agy_api_client_secret()),
        )
    });
    assert_eq!(
        client,
        (
            Some("file-client-id".to_string()),
            Some("file-client-secret".to_string())
        )
    );
    assert_eq!(base, "http://from-file");
    assert_eq!(file, Path::new("/from/file"));
    assert!(agent.starts_with("antigravity/"), "{agent}");
    assert!(listed, "config.json agyApi.list");
    assert!(system_as_user, "config.json agyApi.systemAsUser");

    let listed = with_env(
        &[
            ("CCP_CONFIG_DIR", Some(&config)),
            ("CCP_AGY_API_LIST", Some("0")),
        ],
        agy_api_listed,
    );
    assert!(!listed, "the environment wins over config.json");

    let system_as_user = with_env(
        &[
            ("CCP_CONFIG_DIR", Some(&config)),
            ("CCP_AGY_API_SYSTEM_AS_USER", Some("off")),
        ],
        agy_api_system_as_user,
    );
    assert!(!system_as_user, "the environment wins over config.json");

    let base = with_env(
        &[
            ("CCP_CONFIG_DIR", Some(&config)),
            ("CCP_AGY_API_BASE_URL", Some("http://from-env")),
        ],
        agy_api_base_url,
    );
    assert_eq!(base, "http://from-env");

    let empty = tempfile::TempDir::new().unwrap();
    let empty = empty.path().to_string_lossy().into_owned();
    let defaults = [
        ("CCP_CONFIG_DIR", Some(empty.as_str())),
        ("CCP_AGY_API_ENABLED", None),
        ("HOME", Some("/home/toy")),
        ("CCP_AGY_API_BASE_URL", None),
        ("CCP_AGY_API_TOKEN_FILE", None),
        ("CCP_AGY_API_LIST", None),
        ("CCP_AGY_API_SYSTEM_AS_USER", None),
        ("CCP_AGY_API_CLIENT_ID", None),
        ("CCP_AGY_API_CLIENT_SECRET", None),
    ];
    let (base, file, listed, system_as_user, client) = with_env(&defaults, || {
        (
            agy_api_base_url(),
            agy_api_token_file(),
            agy_api_listed(),
            agy_api_system_as_user(),
            (agy_api_client_id(), agy_api_client_secret()),
        )
    });
    assert_eq!(client, (None, None), "no OAuth client is built in");
    assert!(matches!(
        with_env(&defaults, AgySessionManager::from_config),
        Err(SessionError::Disabled)
    ));
    assert_eq!(base, "https://daily-cloudcode-pa.googleapis.com");
    assert_eq!(
        file,
        Path::new("/home/toy/.gemini/antigravity-cli/antigravity-oauth-token")
    );
    assert!(!listed, "off by default");
    assert!(!system_as_user, "off by default");
}

#[tokio::test]
async fn stream_generate_passes_the_body_through_across_chunk_boundaries() {
    let frames = [
        "data: {\"response\": {\"candidates\": [{\"content\": {\"role\": \"model\", \"parts\": [{\"text\": \"po",
        "ng\"}]}}]}}\n\ndata: {\"response\": {\"candidates\": [{\"content\": {\"role\": \"model\", \"parts\": []}, \"finishReason\": \"STOP\"}]}}\n",
        "\n",
    ];
    let server = mock(move |_, _| {
        let mut chunks = vec![
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
                .to_vec(),
        ];
        chunks.extend(frames.iter().map(|frame| frame.as_bytes().to_vec()));
        chunks
    });
    let client = AgyApiClient::new(format!("{}/", server.url), "antigravity/toy").unwrap();
    let envelope = json!({"model": "toy-model", "request": {"contents": []}});

    let stream = client
        .stream_generate("toy-access", &envelope)
        .await
        .unwrap();
    let chunks: Vec<_> = stream.map(|chunk| chunk.unwrap()).collect().await;

    assert!(chunks.len() >= 2, "expected several chunks, got {chunks:?}");
    assert_eq!(chunks.concat(), frames.concat().as_bytes());
    let request = server.requests.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        request.starts_with("post /v1internal:streamgeneratecontent?alt=sse "),
        "{request}"
    );
    assert!(request.contains("authorization: bearer toy-access"));
    assert!(request.contains("user-agent: antigravity/toy"));
    assert!(request.contains("content-type: application/json"));
    assert!(request.contains("\"model\":\"toy-model\""));
}

#[tokio::test]
async fn fetch_available_models_returns_the_json() {
    let server = mock(|_, _| {
        reply(
            "200 OK",
            "",
            r#"{"models":{"toy":{"displayName":"Toy"}},"defaultAgentModelId":"toy"}"#,
        )
    });
    let client = AgyApiClient::new(server.url.clone(), "antigravity/toy").unwrap();

    let models = client.fetch_available_models("toy-access").await.unwrap();
    assert_eq!(models["defaultAgentModelId"], "toy");
    let request = server.requests.lock().unwrap()[0].clone();
    assert!(request.starts_with("POST /v1internal:fetchAvailableModels "));
    assert!(request.ends_with("{}"));
}

#[tokio::test]
async fn upstream_errors_map_over_the_wire_and_redirects_are_not_followed() {
    let server = mock(|hit, _| match hit {
        0 => reply(
            "429 Too Many Requests",
            "retry-after: 42\r\n",
            r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#,
        ),
        1 => reply(
            "401 Unauthorized",
            "",
            r#"{"error":{"code":401,"message":"bad token","status":"UNAUTHENTICATED"}}"#,
        ),
        _ => reply(
            "302 Found",
            "location: http://127.0.0.1:1/elsewhere\r\n",
            "",
        ),
    });
    let client = AgyApiClient::new(server.url.clone(), "antigravity/toy").unwrap();
    let envelope = json!({});

    let limited = client
        .stream_generate("toy", &envelope)
        .await
        .err()
        .unwrap();
    assert_eq!(limited.kind, ProviderErrorKind::RateLimit);
    assert_eq!(limited.status.as_u16(), 429);
    assert_eq!(limited.retry_after.as_deref(), Some("42"));

    let rejected = client.fetch_available_models("toy").await.unwrap_err();
    assert_eq!(rejected.kind, ProviderErrorKind::Authentication);
    assert_eq!(rejected.status.as_u16(), 401);

    let redirected = client.fetch_available_models("toy").await.unwrap_err();
    assert_eq!(redirected.kind, ProviderErrorKind::Api);
    assert_eq!(server.hits.load(Ordering::SeqCst), 3);
}

/// Live, non-destructive: point `CCP_AGY_API_TOKEN_FILE` at a COPY of the real session.
#[tokio::test]
#[ignore = "talks to Google with a copied agy session"]
async fn live_refresh_then_list_models_on_a_session_copy() {
    let manager = AgySessionManager::from_config().expect("the OAuth client is configured");
    assert!(
        !manager.path().to_string_lossy().contains("/.gemini/"),
        "refusing to write the real agy session; set CCP_AGY_API_TOKEN_FILE to a copy"
    );
    let before = manager.load().unwrap().expect("session copy present");
    let session = manager.refresh_now().await.unwrap();
    assert_ne!(session.token.access_token, before.token.access_token);
    assert!(session.token.expiry > before.token.expiry);
    let on_disk = manager.load().unwrap().unwrap();
    assert_eq!(on_disk.token, session.token);

    let client = AgyApiClient::new(
        claude_codex::config::agy_api_base_url(),
        claude_codex::config::agy_api_user_agent(),
    )
    .unwrap();
    let models = client
        .fetch_available_models(&manager.access_token().await.unwrap())
        .await
        .unwrap();
    let count = models["models"]
        .as_object()
        .map_or(0, |models| models.len());
    assert!(count > 0, "no models listed");
    println!(
        "refreshed; expiry {} -> {}; {count} models; default {}",
        before.token.expiry, session.token.expiry, models["defaultAgentModelId"]
    );
}
