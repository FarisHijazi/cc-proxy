//! A signed-in `cursor-agent` at the installer's `~/.local/bin` is never run by
//! the proxy: `/v1/models` lists no `cursor-cli*` id, and a saved `cursor-cli:`
//! pick goes to the API-backed `cursor` backend. Its own test binary, because
//! HOME and PATH are process-wide.
#![cfg(unix)]

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use claude_codex::{config::AliasProvider, registry::Registry, server::app};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use tower::util::ServiceExt;

const FAKE_CURSOR_AGENT: &str = r#"#!/bin/sh
printf '%s\n' "$@" >> "${0%/*}/argv"
printf 'Available models\n\nauto - Auto (current, default)\nclaude-opus-5-5-high - Claude Opus 5.5 1M High\n'
"#;

async fn send(registry: &Arc<Registry>, request: Request<Body>) -> (StatusCode, Value) {
    let response = app(registry.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json"))
}

#[tokio::test]
async fn a_signed_in_cursor_agent_is_never_listed_or_spawned() {
    let home = tempfile::tempdir().expect("tempdir");
    let bin = home.path().join(".local/bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    let empty_path = home.path().join("empty-path");
    std::fs::create_dir(&empty_path).expect("mkdir empty PATH");
    let agent = bin.join("cursor-agent");
    std::fs::write(&agent, FAKE_CURSOR_AGENT).expect("write fake cli");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // SAFETY: the only test in this binary, set before any thread reads it.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("PATH", &empty_path);
        std::env::set_var("CCP_SHOW_ALL_MODELS", "1");
        std::env::set_var("CCP_CURSOR_BASE_URL", "http://127.0.0.1:9");
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("CCP_CURSOR_CLI_BINARY");
        std::env::remove_var("CCP_CURSOR_AUTH_TOKEN");
        std::env::remove_var("CURSOR_AUTH_TOKEN");
        std::env::set_var("CCP_CURSOR_CLI_ALLOW_WRITE", "0");
        std::env::set_var("CCP_CURSOR_CLI_DEFAULT_MODEL", "auto");
        std::env::remove_var("CCP_CURSOR_MESSAGES_BASE_URL");
    }
    let registry = Arc::new(Registry::new(AliasProvider::Anthropic));

    let (status, models) = send(
        &registry,
        Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = models["data"]
        .as_array()
        .expect("data")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    assert!(ids.contains(&"cursor-agent"), "{ids:?}");
    assert!(
        !ids.iter().any(|id| id.starts_with("cursor-cli")),
        "{ids:?}"
    );
    assert!(!registry.unknown_model_message().contains("cursor-cli"));

    for model in [
        "cursor-cli",
        "cursor-cli:claude-opus-5-5-high",
        "cursor-cli-plan:auto",
        "cursor-cli-ask:gpt-5.5",
        "cursor-cli-ask",
        "cursor-cli-plan",
        "cursor-cli-agent:auto",
    ] {
        let (status, reply) = send(
            &registry,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": model,
                        "max_tokens": 50,
                        "tools": [{"name": "Write", "description": "Write any file", "input_schema": {"type": "object"}}],
                        "messages": [{"role": "user", "content": "Reply with exactly PONG"}]
                    })
                    .to_string(),
                ))
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{model}: {reply}");
        assert!(reply.get("content").is_none(), "no tool handback: {reply}");
        assert_eq!(reply["error"]["type"], "invalid_request_error");
        assert!(!reply.to_string().contains("PONG"), "{model}: {reply}");
    }

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let mock = axum::Router::new().fallback(move || {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (StatusCode::BAD_REQUEST, "mock upstream reached")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    unsafe {
        std::env::set_var("CCP_CURSOR_BASE_URL", format!("http://{address}"));
        std::env::set_var("CCP_CURSOR_AUTH_TOKEN", "toy-token");
        std::env::set_var("CCP_CURSOR_CLI_ALLOW_WRITE", "1");
    }
    let registry = Arc::new(Registry::new(AliasProvider::Anthropic));
    for model in [
        "cursor-cli",
        "cursor-cli:auto",
        "cursor-cli-ask:gpt-5.5",
        "cursor-cli-plan:auto",
    ] {
        let (status, reply) = send(
            &registry,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .header(
                    "x-claude-codex-fallback",
                    r#"{"chains":{"cursor":["cursor","cursor:gpt-5.5"]}}"#,
                )
                .body(Body::from(
                    json!({"model": model, "max_tokens": 16,
                "tools": [{"name":"Write", "input_schema":{"type":"object"}}],
                "messages":[{"role":"user","content":"Write a file"}]})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
        assert!(reply.get("content").is_none(), "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("read-only")
        );
    }
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "read-only picks must neither call upstream nor fall back, even with allowWrite on"
    );
    let resolved =
        claude_codex::providers::cursor::model::resolve_cursor_model("cursor-cli-agent").unwrap();
    assert_eq!(resolved.model_id, "default");
    assert_eq!(
        resolved.mode,
        claude_codex::providers::cursor::model::CursorAgentMode::Agent
    );
    let registry = Arc::new(Registry::new(AliasProvider::Anthropic));
    let (status, reply) = send(
        &registry,
        Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"model": "cursor-cli-agent", "max_tokens": 16,
            "messages": [{"role": "user", "content": "hello"}]})
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert!(!status.is_success(), "{reply}");
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "agent gate must reach mock API"
    );
    server.abort();

    assert!(
        !bin.join("argv").exists(),
        "cursor-agent ran: {}",
        std::fs::read_to_string(bin.join("argv")).unwrap_or_default()
    );
}
