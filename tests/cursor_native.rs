//! Integration tests for the `cursor` backend on `aiserver.v1.InferenceService/RunInference`:
//! Connect framing, auth, model resolution and routing, and the provider end to end against
//! a mock upstream that replays frames shaped like the live captures in `tests/fixtures/cursor/`.

use axum::response::IntoResponse;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use once_cell::sync::Lazy;
use std::sync::{Arc, Mutex};

use claude_codex::providers::cursor::connect::{ConnectFrameDecoder, encode_connect_frame};
use claude_codex::providers::cursor::proto::{bytes_field, message, string_field, varint_field};

static ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

#[test]
fn connect_frame_round_trips_the_reference_layout() {
    let frame = encode_connect_frame(b"abc", 0);
    assert_eq!(hex::encode(&frame), "0000000003616263");
    let frames = ConnectFrameDecoder::new().push(&frame).unwrap();
    assert_eq!((frames[0].flags, &frames[0].payload[..]), (0, &b"abc"[..]));
}

#[test]
fn auth_returns_token_from_env() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("CCP_CURSOR_AUTH_TOKEN", "test-token-123") };
    let token = claude_codex::providers::cursor::auth::load_cursor_token();
    unsafe { std::env::remove_var("CCP_CURSOR_AUTH_TOKEN") };
    assert_eq!(token.as_deref(), Some("test-token-123"));
}

#[test]
fn model_resolution_and_routing() {
    use claude_codex::Registry;
    use claude_codex::config::AliasProvider;
    use claude_codex::providers::cursor::model::resolve_cursor_model;

    assert_eq!(
        resolve_cursor_model("cursor-agent:gpt-5.5")
            .unwrap()
            .model_id,
        "gpt-5.5"
    );
    let registry = Registry::new(AliasProvider::Codex);
    for model in ["cursor:gpt-5.5", "cursor-agent"] {
        assert_eq!(
            registry.provider_for_model(model, None).unwrap().name(),
            "cursor"
        );
    }
}

#[test]
fn client_targets_run_inference() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("CCP_CURSOR_BASE_URL", "https://api2.example.test/") };
    let url = claude_codex::providers::cursor::client::CursorHttpClient::new().url();
    unsafe { std::env::remove_var("CCP_CURSOR_BASE_URL") };
    assert_eq!(
        url,
        "https://api2.example.test/aiserver.v1.InferenceService/RunInference"
    );
}

// ---------------------------------------------------------------------------
// Server frames (shapes from the 2026-12-11 live captures)
// ---------------------------------------------------------------------------

fn response_frame(part_field: u64, part: &[u8]) -> Vec<u8> {
    let mut invocation = string_field(1, "invocation-1");
    invocation.extend(bytes_field(2, &bytes_field(part_field, part)));
    encode_connect_frame(bytes_field(3, &invocation), 0).to_vec()
}

fn text_frame(text: &str) -> Vec<u8> {
    response_frame(1, &string_field(1, text))
}

fn thinking_frame(text: &str) -> Vec<u8> {
    response_frame(9, &string_field(1, text))
}

fn tool_call_frame(id: &str, name: &str, args: &str) -> Vec<u8> {
    let part = [
        string_field(1, id),
        string_field(2, name),
        string_field(3, args),
        varint_field(4, 1),
    ]
    .concat();
    response_frame(2, &part)
}

fn usage_frame(input: u64, output: u64) -> Vec<u8> {
    response_frame(
        3,
        &[varint_field(1, input), varint_field(2, output)].concat(),
    )
}

fn end_frame() -> Vec<u8> {
    encode_connect_frame(b"{}", 2).to_vec()
}

struct Exchange {
    status: u16,
    retry_after: Option<String>,
    body: String,
    /// The client frames the mock received: run_request, invoke_model, finish_run.
    request: Vec<Vec<u8>>,
    /// The bearer token of each `RunInference` call, in order.
    tokens: Vec<String>,
}

/// How the mock answers `RunInference`.
struct Upstream {
    status: u16,
    /// Sent as separate body chunks.
    chunks: Vec<Vec<u8>>,
    /// Keep the stream open after the last chunk, as a live HTTP/2 stream may.
    hang: bool,
    /// Answer any other bearer token with 401, or with its entry in `refused`.
    accept: Option<&'static str>,
    refused: Vec<(&'static str, Vec<u8>)>,
}

/// One request through `CursorProvider` against a mock that serves `AvailableModels`
/// (a trimmed copy of Cursor's 2026-12-10 catalog) and answers `RunInference` with `reply`.
async fn exchange(body: serde_json::Value, reply: Vec<u8>) -> Exchange {
    exchange_with(
        body,
        Upstream {
            status: 200,
            chunks: vec![reply],
            hang: false,
            accept: None,
            refused: Vec::new(),
        },
    )
    .await
}

async fn exchange_with(body: serde_json::Value, upstream: Upstream) -> Exchange {
    use axum::{Router, routing::post};
    use claude_codex::provider::{Provider, RequestContext};
    use claude_codex::providers::cursor::CursorProvider;

    let catalog = serde_json::json!({"models": [
        {"name": "composer-2.5", "variants": [{"legacySlug": "composer-2.5", "isDefaultNonMaxConfig": true,
            "parameterValues": [{"id": "speed", "value": "fast"}]}]},
        {"name": "gemini-4-carbon", "variants": [
            {"legacySlug": "gemini-4-carbon-high", "isMaxMode": true,
             "parameterValues": [{"id": "context", "value": "1m"}, {"id": "reasoning_effort", "value": "high"}]},
            {"legacySlug": "gemini-4-carbon-high", "isMaxMode": false,
             "parameterValues": [{"id": "context", "value": "300k"}, {"id": "reasoning_effort", "value": "high"}]}
        ]}
    ]});
    let captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let sink = Arc::clone(&captured);
    let tokens: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&tokens);
    let upstream = Arc::new(upstream);
    let app = Router::new()
        .route(
            "/aiserver.v1.AiService/AvailableModels",
            post(move || async move { axum::Json(catalog) }),
        )
        .route(
            "/aiserver.v1.InferenceService/RunInference",
            post(
                move |headers: axum::http::HeaderMap, body: axum::body::Body| async move {
                    let token = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    seen.lock().unwrap().push(token.clone());
                    let bytes = body.collect().await.unwrap().to_bytes();
                    *sink.lock().unwrap() = ConnectFrameDecoder::new()
                        .push(&bytes)
                        .unwrap()
                        .into_iter()
                        .map(|frame| frame.payload.to_vec())
                        .collect();
                    let refusal = upstream
                        .refused
                        .iter()
                        .find(|(refused, _)| *refused == token)
                        .map(|(_, reply)| vec![reply.clone()]);
                    if refusal.is_none() && upstream.accept.is_some_and(|accept| accept != token) {
                        return (axum::http::StatusCode::UNAUTHORIZED, "unauthenticated")
                            .into_response();
                    }
                    let chunks = refusal
                        .unwrap_or_else(|| upstream.chunks.clone())
                        .into_iter()
                        .map(|chunk| Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk)));
                    let open = futures_util::stream::iter(chunks);
                    let body = if upstream.hang {
                        axum::body::Body::from_stream(open.chain(futures_util::stream::pending()))
                    } else {
                        axum::body::Body::from_stream(open)
                    };
                    (
                        axum::http::StatusCode::from_u16(upstream.status).unwrap(),
                        [(
                            axum::http::header::CONTENT_TYPE,
                            "application/connect+proto",
                        )],
                        body,
                    )
                        .into_response()
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    unsafe {
        std::env::set_var("CCP_CURSOR_BASE_URL", &mock_url);
        std::env::set_var("CCP_CURSOR_AUTH_TOKEN", "mock-token");
        std::env::set_var("CCP_CURSOR_CLIENT_VERSION", "0.0.0");
    }
    // Never this machine's real cursor-agent or grok sign-ins: a refusal walks on to them.
    let isolated = std::env::var_os("GROK_HOME").is_none();
    if isolated {
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", "/nonexistent/cursor-test");
            std::env::set_var("GROK_HOME", "/nonexistent/cursor-test");
        }
    }
    let _handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ctx = RequestContext {
        req_id: "mock".into(),
        session_id: None,
        session_seq: None,
        provider: "cursor".into(),
        traffic: None,
        monitor: None,
        passthrough: None,
    };
    let response = CursorProvider::new()
        .handle_messages(serde_json::from_value(body).unwrap(), ctx)
        .await;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(axum::http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    unsafe {
        std::env::remove_var("CCP_CURSOR_BASE_URL");
        std::env::remove_var("CCP_CURSOR_AUTH_TOKEN");
        std::env::remove_var("CCP_CURSOR_CLIENT_VERSION");
        if isolated {
            std::env::remove_var("XDG_CONFIG_HOME");
            std::env::remove_var("GROK_HOME");
        }
    }
    let request = captured.lock().unwrap().clone();
    let tokens = tokens.lock().unwrap().clone();
    Exchange {
        status,
        retry_after,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        request,
        tokens,
    }
}

fn hello(model: &str, stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": model, "stream": stream, "max_tokens": 256,
        "messages": [{"role": "user", "content": "reply with the word hi"}]
    })
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn text_reply_streams_and_accumulates_with_usage() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let reply = [
        thinking_frame("PRIVATE"),
        text_frame("hi"),
        usage_frame(190, 3),
        end_frame(),
    ]
    .concat();
    let streamed = exchange(hello("cursor:composer-2.5", true), reply.clone()).await;
    assert_eq!(streamed.status, 200, "{}", streamed.body);
    assert!(
        streamed.body.contains("\"text_delta\""),
        "{}",
        streamed.body
    );
    assert!(streamed.body.contains("\"signature_delta\""));
    assert!(streamed.body.contains("\"end_turn\""));

    let json = exchange(hello("cursor:composer-2.5", false), reply).await;
    let message: serde_json::Value = serde_json::from_str(&json.body).unwrap();
    assert_eq!(message["content"][0]["type"], "thinking");
    assert_eq!(message["content"][1]["text"], "hi");
    assert_eq!(message["usage"]["input_tokens"], 190);
    assert_eq!(message["usage"]["output_tokens"], 3);
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn tools_go_upstream_and_calls_come_back_as_tool_use_that_replays() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let reply = [
        tool_call_frame("call-1\nfc_1", "Read", r#"{"file_path":"/tmp/x.txt"}"#),
        usage_frame(500, 20),
        end_frame(),
    ]
    .concat();
    let body = serde_json::json!({
        "model": "cursor:composer-2.5", "stream": false, "max_tokens": 1024,
        "system": "You are a coding agent.",
        "tools": [{"name": "Read", "description": "Read a file.", "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}}}}],
        "messages": [{"role": "user", "content": "read /tmp/x.txt"}]
    });
    let first = exchange(body.clone(), reply).await;
    assert_eq!(first.status, 200, "{}", first.body);
    let reply: serde_json::Value = serde_json::from_str(&first.body).unwrap();
    assert_eq!(reply["stop_reason"], "tool_use");
    let call = &reply["content"][0];
    assert_eq!(call["name"], "Read");
    assert_eq!(call["input"]["file_path"], "/tmp/x.txt");
    let id = call["id"].as_str().unwrap();
    assert!(!id.contains('\n'), "{id}");

    // Frames: run_request with the catalog model and "agent", invoke_model, finish_run.
    let run = message_of(&first.request[0], 1);
    assert_eq!(
        message(message(run, 3).unwrap(), 1),
        Some(&b"composer-2.5"[..])
    );
    assert_eq!(message(run, 5), Some(&b"agent"[..]));
    let request = message(message_of(&first.request[1], 2), 2).unwrap();
    let tool = message(request, 2).unwrap();
    assert_eq!(message(tool, 1), Some(&b"Read"[..]));
    assert_eq!(first.request[2], bytes_field(4, &varint_field(2, 1)));

    // The next turn replays the call and its result with Cursor's own id.
    let mut next = body;
    next["messages"] = serde_json::json!([
        {"role": "user", "content": "read /tmp/x.txt"},
        {"role": "assistant", "content": [call]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": "hello"}]}
    ]);
    let second = exchange(next, [text_frame("It says hello."), end_frame()].concat()).await;
    assert_eq!(second.status, 200, "{}", second.body);
    let request = message(message_of(&second.request[1], 2), 2).unwrap();
    let raw = String::from_utf8_lossy(request);
    assert_eq!(raw.matches("call-1\nfc_1").count(), 2, "{raw}");
    assert!(raw.contains("hello"));
}

fn message_of(frame: &[u8], field: u64) -> &[u8] {
    message(frame, field).unwrap()
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn catalog_variant_is_sent_and_follow_ups_are_cut() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let reply = [
        text_frame("hi"),
        text_frame("\n\n**Follow-ups:** say something else"),
        end_frame(),
    ]
    .concat();
    let result = exchange(hello("cursor:gemini-4-carbon-high", false), reply).await;
    assert_eq!(result.status, 200, "{}", result.body);
    assert!(!result.body.contains("Follow"), "{}", result.body);
    let mut requested = string_field(1, "gemini-4-carbon");
    for (id, value) in [("context", "300k"), ("reasoning_effort", "high")] {
        requested.extend(bytes_field(
            3,
            &[string_field(1, id), string_field(2, value)].concat(),
        ));
    }
    assert_eq!(
        message(message_of(&result.request[0], 1), 3),
        Some(&requested[..])
    );
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn read_only_modes_are_refused_not_silently_run_with_tools() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for model in ["cursor-plan", "cursor-ask", "cursor-plan:composer-2.5"] {
        let result = exchange(
            hello(model, false),
            [text_frame("hi"), end_frame()].concat(),
        )
        .await;
        assert_eq!(result.status, 400, "{model}: {}", result.body);
        assert!(result.request.is_empty(), "{model} reached upstream");
    }
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn failures_are_errors_never_empty_turns() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let limited = encode_connect_frame(
        br#"{"error":{"code":"resource_exhausted","message":"ERROR_RATE_LIMITED_CHANGEABLE"}}"#,
        2,
    )
    .to_vec();
    let unknown =
        encode_connect_frame(br#"{"error":{"code":"not_found","message":"Error"}}"#, 2).to_vec();
    for (reply, status) in [
        (limited, 429),
        (unknown, 400),
        // How Cursor answers a model it will not serve (2026-12-10): usage and nothing else.
        ([usage_frame(10, 0), end_frame()].concat(), 429),
        (text_frame("cut off"), 502),
    ] {
        for stream in [false, true] {
            let result = exchange(hello("cursor:composer-2.5", stream), reply.clone()).await;
            assert_eq!(result.status, status, "{}", result.body);
            assert!(!result.body.contains("message_start"), "{}", result.body);
            if status == 429 {
                assert_eq!(result.retry_after.as_deref(), Some("60"));
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn an_http_404_is_an_unknown_model_not_a_gateway_error() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let result = exchange_with(
        hello("cursor:composer-2.5", false),
        Upstream {
            status: 404,
            chunks: vec![b"404 page not found".to_vec()],
            hang: false,
            accept: None,
            refused: Vec::new(),
        },
    )
    .await;
    assert_eq!(result.status, 400, "{}", result.body);
    assert!(result.body.contains("is not supported"), "{}", result.body);
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn a_rejected_token_gives_way_to_the_next_sign_in() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let result = with_borrowed_sign_ins(Vec::new()).await;
    assert_eq!(result.status, 200, "{}", result.body);
    assert_eq!(result.tokens, ["mock-token", "agent-token", "grok-token"]);
}

/// A spent account (usage limit at the END frame, or a usage-only turn) is another account's
/// turn: the sign-ins can belong to different Cursor accounts.
#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn a_spent_account_gives_way_to_the_next_sign_in() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let limited = encode_connect_frame(
        br#"{"error":{"code":"resource_exhausted","message":"ERROR_RATE_LIMITED_CHANGEABLE"}}"#,
        2,
    )
    .to_vec();
    let result = with_borrowed_sign_ins(vec![
        ("mock-token", limited),
        ("agent-token", [usage_frame(10, 0), end_frame()].concat()),
    ])
    .await;
    assert_eq!(result.status, 200, "{}", result.body);
    assert_eq!(result.tokens, ["mock-token", "agent-token", "grok-token"]);
}

/// The environment token, then cursor-agent's and the Grok Build CLI's; only grok's serves.
async fn with_borrowed_sign_ins(refused: Vec<(&'static str, Vec<u8>)>) -> Exchange {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    std::fs::create_dir_all(config.join("cursor")).unwrap();
    std::fs::write(
        config.join("cursor/auth.json"),
        r#"{"accessToken": "agent-token"}"#,
    )
    .unwrap();
    let grok = home.path().join("grok");
    std::fs::create_dir_all(&grok).unwrap();
    std::fs::write(
        grok.join("auth.json"),
        r#"{"cursor::session": {"key": "grok-token"}}"#,
    )
    .unwrap();
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", &config);
        std::env::set_var("GROK_HOME", &grok);
    }
    let result = exchange_with(
        hello("cursor:composer-2.5", false),
        Upstream {
            status: 200,
            chunks: vec![[text_frame("hi"), end_frame()].concat()],
            hang: false,
            accept: Some("grok-token"),
            refused,
        },
    )
    .await;
    unsafe {
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("GROK_HOME");
    }
    result
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn the_reply_ends_at_its_end_frame_even_split_across_chunks_on_an_open_stream() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let reply = [text_frame("hi"), end_frame()].concat();
    let (head, tail) = reply.split_at(reply.len() - 3);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        exchange_with(
            hello("cursor:composer-2.5", false),
            Upstream {
                status: 200,
                chunks: vec![head.to_vec(), tail.to_vec()],
                hang: true,
                accept: None,
                refused: Vec::new(),
            },
        ),
    )
    .await
    .expect("the END frame was not noticed");
    assert_eq!(result.status, 200, "{}", result.body);
}
