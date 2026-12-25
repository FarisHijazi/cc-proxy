//! agy-api end to end through the real router, against in-process mock upstreams
//! (Cloud Code and the OAuth token endpoint) and a toy session file.
//!
//! Every test holds `ENV_LOCK` while it runs: the provider reads its endpoints and
//! session path from the environment, so the file passes under the parallel runner.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use claude_codex::{registry::Registry, server::app};
use http::StatusCode;
use serde_json::{Value, json};
use tower::ServiceExt;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const TOOL_TURN: &str = include_str!("fixtures/agy_api/gemini-tool-turn.sse");
const TEXT_TURN: &str = include_str!("fixtures/agy_api/gemini-text-turn.sse");
const UNAUTHENTICATED: &str = r#"{"error":{"code":401,"message":"Request had invalid authentication credentials.","status":"UNAUTHENTICATED"}}"#;

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.to_string(),
    }
}

/// One scripted upstream: replies are served in order per route, every call recorded.
#[derive(Default)]
struct Script {
    generate: VecDeque<Reply>,
    token: VecDeque<Reply>,
    calls: Vec<Call>,
}

#[derive(Clone, Debug)]
struct Call {
    path: String,
    authorization: String,
    body: String,
}

struct World {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    old_env: Vec<(&'static str, Option<std::ffi::OsString>)>,
    dir: tempfile::TempDir,
    script: Arc<Mutex<Script>>,
    server: tokio::task::JoinHandle<()>,
}

impl World {
    async fn new() -> Self {
        let lock = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let script = Arc::new(Mutex::new(Script::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().fallback({
            let script = script.clone();
            move |request: axum::extract::Request| {
                let script = script.clone();
                async move { serve(&script, request).await }
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let vars = [
            ("HOME", home.display().to_string()),
            (
                "CCP_CONFIG_DIR",
                dir.path().join("config").display().to_string(),
            ),
            (
                "CCP_AGY_API_TOKEN_FILE",
                dir.path().join("session").display().to_string(),
            ),
            ("CCP_AGY_API_BASE_URL", format!("http://{address}")),
            ("CCP_AGY_API_TOKEN_URL", format!("http://{address}/token")),
            ("CCP_AGY_API_ENABLED", "1".into()),
            ("CCP_AGY_API_CLIENT_ID", "toy-client-id".into()),
            ("CCP_AGY_API_CLIENT_SECRET", "toy-client-secret".into()),
            ("CCP_SHOW_ALL_MODELS", "1".into()),
            ("NO_PROXY", "127.0.0.1,localhost".into()),
            ("no_proxy", "127.0.0.1,localhost".into()),
        ];
        let mut old_env = Vec::new();
        for (key, value) in vars {
            old_env.push((key, std::env::var_os(key)));
            unsafe { std::env::set_var(key, value) };
        }
        Self {
            _lock: lock,
            old_env,
            dir,
            script,
            server,
        }
    }

    /// A toy session; each test names its own refresh token, so the process-wide
    /// signed-out verdicts of one test never reach another.
    fn session(&self, access: &str, refresh: &str, fresh: bool) {
        let expiry = if fresh {
            "2999-01-01T00:00:00Z"
        } else {
            "2000-01-01T00:00:00Z"
        };
        let doc = json!({
            "token": {"access_token": access, "token_type": "Bearer", "refresh_token": refresh,
                      "expiry": expiry, "expires_in": 3599},
            "auth_method": "consumer", "id_token_email": "user@example.com"
        });
        std::fs::write(self.dir.path().join("session"), doc.to_string()).unwrap();
    }

    fn generate(&self, reply: Reply) {
        self.script.lock().unwrap().generate.push_back(reply);
    }

    fn token(&self, reply: Reply) {
        self.script.lock().unwrap().token.push_back(reply);
    }

    fn calls(&self, path: &str) -> Vec<Call> {
        self.script
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| call.path.contains(path))
            .cloned()
            .collect()
    }

    async fn post(
        &self,
        uri: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, http::HeaderMap, String) {
        let mut request = http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = app(Arc::new(Registry::with_default_alias()))
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        (status, headers, collect(response.into_body()).await)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.server.abort();
        for (key, value) in &self.old_env {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

async fn serve(
    script: &Mutex<Script>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let path = request.uri().to_string();
    let authorization = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = axum::body::to_bytes(request.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body).to_string();
    let next = {
        let mut script = script.lock().unwrap();
        script.calls.push(Call {
            path: path.clone(),
            authorization,
            body,
        });
        if path.starts_with("/token") {
            script.token.pop_front().unwrap_or_else(|| reply(500, "{}"))
        } else if path.contains("fetchAvailableModels") {
            reply(
                200,
                &json!({
                    "defaultAgentModelId": "toy-default",
                    "agentModelSorts": [{"groups": [{"modelIds": ["toy-default", "toy-other"]}]}]
                })
                .to_string(),
            )
        } else {
            script
                .generate
                .pop_front()
                .unwrap_or_else(|| reply(200, TEXT_TURN))
        }
    };
    let mut response = axum::response::Response::builder().status(next.status);
    let content_type = if next.body.starts_with("data:") {
        "text/event-stream"
    } else {
        "application/json"
    };
    response = response.header("content-type", content_type);
    for (name, value) in next.headers {
        response = response.header(name, value);
    }
    response.body(Body::from(next.body)).unwrap()
}

async fn collect(body: Body) -> String {
    let bytes = tokio::time::timeout(Duration::from_secs(10), axum::body::to_bytes(body, 1 << 22))
        .await
        .expect("body within 10 s")
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn messages(model: &str, stream: bool) -> Value {
    json!({
        "model": model, "max_tokens": 256, "stream": stream,
        "tools": [{"name": "Bash", "description": "Run a command",
                   "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}}],
        "messages": [{"role": "user", "content": "list the files"}]
    })
}

struct UnsetOnDrop(&'static str);

impl Drop for UnsetOnDrop {
    fn drop(&mut self) {
        unsafe { std::env::remove_var(self.0) };
    }
}

fn grant(access: &str) -> Reply {
    reply(
        200,
        &json!({"access_token": access, "expires_in": 3599, "token_type": "Bearer"}).to_string(),
    )
}

#[tokio::test]
async fn prefixed_and_bare_ids_route_here_and_stream_a_tool_use() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-route", true);
    world.generate(reply(200, TOOL_TURN));
    let (status, headers, body) = world
        .post(
            "/v1/messages",
            messages("agy-api:gemini-3.5-flash-lite", true),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers["content-type"], "text/event-stream");
    assert!(body.contains(r#""type":"tool_use""#), "{body}");
    assert!(body.contains(r#""name":"Bash""#), "{body}");
    assert!(body.contains(r#""stop_reason":"tool_use""#), "{body}");
    assert!(body.contains("event: message_stop"), "{body}");
    let call = &world.calls("streamGenerateContent")[0];
    assert_eq!(call.authorization, "Bearer toy-access-a");
    let envelope: Value = serde_json::from_str(&call.body).unwrap();
    assert_eq!(envelope["model"], "gemini-3.5-flash-lite");

    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api", true), &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let call = world.calls("streamGenerateContent").pop().unwrap();
    let envelope: Value = serde_json::from_str(&call.body).unwrap();
    assert_eq!(
        envelope["model"], "toy-default",
        "bare agy-api uses defaultAgentModelId"
    );
}

#[tokio::test]
async fn system_as_user_sends_the_system_prompt_as_the_first_user_part() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-system", true);
    world.generate(reply(200, TEXT_TURN));
    let _switch = UnsetOnDrop("CCP_AGY_API_SYSTEM_AS_USER");
    unsafe { std::env::set_var("CCP_AGY_API_SYSTEM_AS_USER", "1") };
    let mut body = messages("agy-api:gemini-3.5-flash-lite", true);
    body["system"] = json!([{"type": "text", "text": "You are a toy agent."}]);
    let (status, _, reply) = world.post("/v1/messages", body, &[]).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let call = &world.calls("streamGenerateContent")[0];
    let envelope: Value = serde_json::from_str(&call.body).unwrap();
    let request = &envelope["request"];
    assert!(request.get("systemInstruction").is_none(), "{request}");
    assert_eq!(
        request["contents"][0],
        json!({"role": "user", "parts": [{"text": "You are a toy agent."}, {"text": "list the files"}]})
    );
}

#[tokio::test]
async fn non_streaming_returns_one_message_json() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-json", true);
    world.generate(reply(200, TOOL_TURN));
    let (status, _, body) = world
        .post(
            "/v1/messages",
            messages("agy-api:gemini-3.5-flash-lite", false),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let message: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(message["type"], "message");
    assert_eq!(message["stop_reason"], "tool_use");
    let tool = message["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "tool_use")
        .expect("a tool_use block");
    assert_eq!(tool["input"]["command"], "ls -la");
}

#[tokio::test]
async fn an_empty_upstream_body_is_an_error_not_an_empty_reply() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-empty", true);
    world.generate(reply(200, ""));
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", false), &[])
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    world.generate(reply(200, ""));
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("event: error"), "{body}");
    assert!(!body.contains("message_stop"), "{body}");
}

/// Seen live: a turn once ended with nothing but a closing signature. A client
/// retries an error, where it would accept an empty message and stop.
#[tokio::test]
async fn a_turn_with_no_text_and_no_call_is_an_error_not_an_empty_message() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-empty-turn", true);
    let silent = concat!(
        "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"\"}]}],\"usageMetadata\":{\"promptTokenCount\":102}}}\n\n",
        "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thoughtSignature\":\"dG95\",\"text\":\"\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":102,\"candidatesTokenCount\":0}}}\n\n",
    );
    world.generate(reply(200, silent));
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", false), &[])
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(body.contains("empty reply"), "{body}");

    world.generate(reply(200, silent));
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("event: error"), "{body}");
    assert!(body.contains("empty reply"), "{body}");
    assert!(!body.contains("message_start"), "{body}");
    assert!(!body.contains("message_stop"), "{body}");
}

#[tokio::test]
async fn a_401_refreshes_once_and_retries() {
    let world = World::new().await;
    world.session("toy-access-old", "toy-refresh-401", true);
    world.generate(reply(401, UNAUTHENTICATED));
    world.token(grant("toy-access-new"));
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("message_stop"), "{body}");
    let auths: Vec<String> = world
        .calls("streamGenerateContent")
        .into_iter()
        .map(|call| call.authorization)
        .collect();
    assert_eq!(auths, ["Bearer toy-access-old", "Bearer toy-access-new"]);
    assert_eq!(world.calls("/token").len(), 1);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(world.dir.path().join("session")).unwrap()).unwrap();
    assert_eq!(saved["token"]["access_token"], "toy-access-new");
    assert_eq!(saved["id_token_email"], "user@example.com");
}

#[tokio::test]
async fn a_401_that_survives_the_refresh_is_a_503_with_no_output() {
    let world = World::new().await;
    world.session("toy-access-old", "toy-refresh-twice", true);
    world.generate(reply(401, UNAUTHENTICATED));
    world.generate(reply(401, UNAUTHENTICATED));
    world.token(grant("toy-access-new"));
    let (status, headers, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers["content-type"], "application/json");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["error"]["type"], "api_error");
    assert!(body.contains("sign in"), "{body}");
    assert!(!body.contains("toy-access"), "no token in errors: {body}");
    assert!(!body.contains("event:"), "{body}");
    assert_eq!(world.calls("streamGenerateContent").len(), 2);
}

#[tokio::test]
async fn a_missing_session_is_a_503_naming_the_file() {
    let world = World::new().await;
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("no Antigravity session"), "{body}");
    assert!(body.contains(&world.dir.path().join("session").display().to_string()));
    assert!(world.calls("").is_empty());
}

#[tokio::test]
async fn without_an_oauth_client_it_is_a_503_naming_both_settings_and_never_refreshes() {
    let world = World::new().await;
    world.session("toy-access", "toy-refresh-no-client", false);
    let _secret = UnsetOnDrop("CCP_AGY_API_CLIENT_SECRET");
    unsafe { std::env::remove_var("CCP_AGY_API_CLIENT_SECRET") };
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("CCP_AGY_API_CLIENT_ID"), "{body}");
    assert!(body.contains("CCP_AGY_API_CLIENT_SECRET"), "{body}");
    assert!(
        world.calls("").is_empty(),
        "no refresh and no generate call"
    );
}

#[tokio::test]
async fn a_revoked_refresh_token_is_a_503_after_exactly_one_refresh() {
    let world = World::new().await;
    world.session("toy-access-old", "toy-refresh-revoked", false);
    world.token(reply(
        400,
        r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
    ));
    for _ in 0..2 {
        let (status, _, body) = world
            .post("/v1/messages", messages("agy-api:toy", true), &[])
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.contains("signed out"), "{body}");
    }
    assert_eq!(world.calls("/token").len(), 1);
    assert!(world.calls("streamGenerateContent").is_empty());
}

#[tokio::test]
async fn quota_and_invalid_requests_keep_their_status() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-status", true);
    world.generate(Reply {
        status: 429,
        headers: vec![("retry-after", "17".into())],
        body:
            r#"{"error":{"code":429,"message":"Resource exhausted","status":"RESOURCE_EXHAUSTED"}}"#
                .into(),
    });
    let (status, headers, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(headers["retry-after"], "17");
    world.generate(reply(
        400,
        r#"{"error":{"code":400,"message":"bad schema"}}"#,
    ));
    let (status, _, body) = world
        .post("/v1/messages", messages("agy-api:toy", true), &[])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("bad schema"), "{body}");
}

#[tokio::test]
async fn count_tokens_validates_like_a_real_call() {
    let world = World::new().await;
    let (status, _, body) = world
        .post(
            "/v1/messages/count_tokens",
            messages("agy-api:toy", false),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()["input_tokens"]
            .as_u64()
            .unwrap()
            > 0
    );
    let mut audio = messages("agy-api", false);
    audio["messages"][0]["content"] = json!([{"type": "audio", "source": {"type": "base64", "media_type": "audio/wav", "data": "AA=="}}]);
    let (status, _, body) = world.post("/v1/messages/count_tokens", audio, &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        world.calls("").is_empty(),
        "count_tokens never calls upstream"
    );
}

/// Switched off, the login is never used: not for a chat, not to list models.
#[tokio::test]
async fn nothing_reaches_google_while_the_backend_is_switched_off() {
    let world = World::new().await;
    world.session("toy-access-off", "toy-refresh-off", true);
    let _list_switch = UnsetOnDrop("CCP_AGY_API_LIST");
    unsafe { std::env::set_var("CCP_AGY_API_LIST", "1") };
    unsafe { std::env::remove_var("CCP_AGY_API_ENABLED") };
    let app = app(Arc::new(Registry::with_default_alias()));
    let models = http::Request::get("/v1/models")
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(models).await.unwrap();
    let chat = json!({"model": "agy-api:toy-default", "max_tokens": 8,
        "messages": [{"role": "user", "content": "hi"}]});
    let chat = http::Request::post("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(chat.to_string()))
        .unwrap();
    let reply = app.oneshot(chat).await.unwrap();
    assert!(!reply.status().is_success());
    let text = collect(reply.into_body()).await;
    assert!(text.contains("switched off"), "{text}");
    for call in ["fetchAvailableModels", "GenerateContent", "token"] {
        assert!(world.calls(call).is_empty(), "{call} was called");
    }
}

/// Off by default: Cloud Code refuses Claude Code's own system prompt in
/// `systemInstruction`, so a listed id answers 429 there by default. An unlisted
/// backend fetches nothing.
#[tokio::test]
async fn models_are_listed_only_on_request_and_then_fetch_the_catalog() {
    let world = World::new().await;
    world.session("toy-access-a", "toy-refresh-list", true);
    let _list_switch = UnsetOnDrop("CCP_AGY_API_LIST");
    let _show_all = UnsetOnDrop("CCP_SHOW_ALL_MODELS");
    let listed_ids = || async {
        let response = app(Arc::new(Registry::with_default_alias()))
            .oneshot(
                http::Request::get("/v1/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listing: Value = serde_json::from_str(&collect(response.into_body()).await).unwrap();
        listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["provider"] == "agy-api")
            .filter_map(|entry| entry["id"].as_str())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    unsafe { std::env::remove_var("CCP_SHOW_ALL_MODELS") };
    unsafe { std::env::remove_var("CCP_AGY_API_LIST") };
    assert!(listed_ids().await.is_empty(), "not listed by default");
    assert!(
        world.calls("fetchAvailableModels").is_empty(),
        "an unlisted backend fetches nothing"
    );

    unsafe { std::env::set_var("CCP_AGY_API_LIST", "1") };
    let ids = listed_ids().await;
    for id in ["agy-api", "agy-api:toy-default", "agy-api:toy-other"] {
        assert!(ids.contains(&id.to_string()), "{id} missing from {ids:?}");
    }
}

#[tokio::test]
async fn a_dead_session_walks_a_configured_chain_before_any_output() {
    let world = World::new().await;
    let gemini = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gemini_address = gemini.local_addr().unwrap();
    let gemini_router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|| async {
            (
                [("content-type", "text/event-stream")],
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"fallback answer\"}}]}\n\n",
                    "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                ),
            )
        }),
    );
    let gemini_server =
        tokio::spawn(async move { axum::serve(gemini, gemini_router).await.unwrap() });
    let old = std::env::var_os("CCP_GEMINI_BASE_URL");
    unsafe { std::env::set_var("CCP_GEMINI_BASE_URL", format!("http://{gemini_address}/v1")) };
    let (status, _, body) = world
        .post(
            "/v1/messages",
            messages("agy-api:toy", true),
            &[
                ("x-claude-codex-account-pool", "[]"),
                (
                    "x-claude-codex-fallback",
                    r#"{"chains":{"agy-api":["agy-api","gemini-3-flash"]},"on":{"server_error":true}}"#,
                ),
            ],
        )
        .await;
    unsafe {
        match old {
            Some(value) => std::env::set_var("CCP_GEMINI_BASE_URL", value),
            None => std::env::remove_var("CCP_GEMINI_BASE_URL"),
        }
    }
    gemini_server.abort();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("fallback answer"), "{body}");
    assert!(!body.contains("event: error"), "{body}");
}
