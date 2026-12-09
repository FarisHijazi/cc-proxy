//! End-to-end checks for what this fork adds: routing to the two new backends,
//! and the optional inbound credential.

use assert_cmd::Command;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use claude_codex::{
    config::AliasProvider,
    inbound_auth::{InboundAuth, PROXY_KEY_HEADER},
    registry::Registry,
    server::app,
};
use serde_json::Value;
use std::sync::Arc;
use tower::util::ServiceExt;

fn registry() -> Arc<Registry> {
    Arc::new(Registry::new(AliasProvider::Anthropic))
}

async fn models_payload() -> Value {
    let response = app(registry())
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/models")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

fn model_ids(payload: &Value) -> Vec<String> {
    payload["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn gemini_models_are_advertised_when_available() {
    let ids = model_ids(&models_payload().await);
    let visible = claude_codex::config::show_all_models()
        || registry()
            .provider("gemini")
            .unwrap()
            .availability()
            .is_ready();
    for expected in ["gemini-3-pro", "gemini-3-flash", "gemini-3-flash-advanced"] {
        assert_eq!(
            ids.contains(&expected.to_string()),
            visible,
            "{expected}: {ids:?}"
        );
    }
    // The `-thinking` tier is not offered: gemini-webapi 2.1 removed it upstream,
    // so the server serves those ids as plain flash. They still route, because
    // any `gemini-*` id goes to gemini (`Registry::provider_for_model`).
    assert!(
        !ids.iter()
            .any(|id| id.starts_with("gemini-") && id.contains("thinking")),
        "offered a model the backend substitutes: {ids:?}"
    );
}

#[tokio::test]
async fn cursor_cli_models_are_advertised_when_available() {
    let ids = model_ids(&models_payload().await);
    let visible = claude_codex::config::show_all_models()
        || registry()
            .provider("cursor-cli")
            .unwrap()
            .availability()
            .is_ready();
    assert_eq!(ids.contains(&"cursor-cli".to_string()), visible, "{ids:?}");
}

/// Write-capable ids must not appear in `/model` unless write access is on,
/// so an agent cannot be given file access by picking it from a menu.
#[tokio::test]
async fn write_capable_cursor_cli_ids_are_hidden_by_default() {
    if claude_codex::config::cursor_cli_allow_write() {
        return;
    }
    let ids = model_ids(&models_payload().await);
    assert!(
        !ids.iter().any(|id| id.starts_with("cursor-cli-agent:")),
        "write ids leaked into the model list: {ids:?}"
    );
}

#[test]
fn gemini_and_cursor_cli_resolve_to_their_own_providers() {
    let registry = registry();
    for model in [
        "gemini-3-pro",
        "gemini-3-flash",
        "gemini-3-flash-thinking-advanced",
    ] {
        let provider = registry
            .provider_for_model(model, None)
            .unwrap_or_else(|| panic!("{model} should route"));
        assert_eq!(provider.name(), "gemini", "{model}");
    }

    for model in [
        "cursor-cli",
        "cursor-cli:composer-2.5",
        "cursor-cli-plan:gpt-5.3-codex",
        "cursor-cli-agent:auto",
    ] {
        let provider = registry
            .provider_for_model(model, None)
            .unwrap_or_else(|| panic!("{model} should route"));
        assert_eq!(provider.name(), "cursor-cli", "{model}");
    }
}

/// `cursor-cli*` must not be captured by the API-backed `cursor` backend.
#[test]
fn cursor_cli_does_not_collide_with_the_cursor_backend() {
    let registry = registry();
    assert_eq!(
        registry
            .provider_for_model("cursor:gpt-5.5", None)
            .expect("cursor routes")
            .name(),
        "cursor"
    );
    assert_eq!(
        registry
            .provider_for_model("cursor-cli:gpt-5.5", None)
            .expect("cursor-cli routes")
            .name(),
        "cursor-cli"
    );
}

/// Adding backends must not move the Claude slots off the Anthropic
/// passthrough, which is the whole point of the fork.
#[test]
fn claude_aliases_still_route_to_anthropic() {
    let registry = registry();
    for model in ["opus", "sonnet", "haiku", "claude-opus-5", "claude-fable-5"] {
        assert_eq!(
            registry
                .provider_for_model(model, None)
                .expect("routes")
                .name(),
            "anthropic",
            "{model}"
        );
    }
}

#[tokio::test]
async fn routes_are_open_when_no_token_is_configured() {
    // The default build configures no token, matching existing deployments.
    let response = app(registry())
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/models")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
}

#[test]
fn configured_token_gates_v1_but_not_healthz() {
    let auth = InboundAuth::new(Some("s3cret".into()));
    let mut headers = axum::http::HeaderMap::new();
    assert!(auth.authorize("/healthz", &headers));
    assert!(!auth.authorize("/v1/models", &headers));

    headers.insert(
        axum::http::HeaderName::from_static(PROXY_KEY_HEADER),
        axum::http::HeaderValue::from_static("s3cret"),
    );
    assert!(auth.authorize("/v1/models", &headers));
}

/// The banner is built from the registry, but upstream pins the order of the
/// backends it already had. Both properties matter: an earlier version listed
/// providers from a hardcoded array and silently omitted both new backends,
/// and the fix for that reordered the list and broke upstream's own test.
///
/// Asserted with every backend shown, so this stays a test about *order* — on a
/// machine signed into only some of them the listing is legitimately shorter.
#[test]
fn models_banner_lists_new_backends_after_the_upstream_order() {
    let output = Command::cargo_bin("claude-codex")
        .expect("binary")
        .args(["models"])
        .env("CCP_SHOW_ALL_MODELS", "1")
        .output()
        .expect("run");
    let stdout = String::from_utf8(output.stdout).expect("utf8");

    let position = |needle: &str| {
        stdout
            .find(needle)
            .unwrap_or_else(|| panic!("`{needle}` missing from:\n{stdout}"))
    };

    // Upstream's order, unchanged.
    assert!(position("codex:") < position("kimi:"));
    assert!(position("kimi:") < position("grok:"));
    assert!(position("grok:") < position("cursor:"));
    // This fork's backends, appended rather than interleaved.
    assert!(position("cursor:") < position("cursor-cli:"));
    assert!(position("cursor-cli:") < position("gemini:"));
    // The anthropic passthrough is deliberately not a banner line.
    assert!(!stdout.contains("anthropic:"), "{stdout}");
}

/// agy serves `claude-*` ids of its own; only the prefix may send them to agy,
/// and the bare Claude ids must stay on the Anthropic passthrough.
#[test]
fn agy_ids_route_to_agy_and_never_steal_claude_ids() {
    let registry = registry();
    for model in [
        "agy",
        "agy:claude-sonnet-4-6",
        "agy:gemini-3.8-flash-high",
        "agy-agent:gpt-oss-120b-medium",
    ] {
        assert_eq!(
            registry
                .provider_for_model(model, None)
                .unwrap_or_else(|| panic!("{model} should route"))
                .name(),
            "agy",
            "{model}"
        );
    }
    for (model, provider) in [
        ("claude-sonnet-4-6", "anthropic"),
        ("gemini-3-flash", "gemini"),
    ] {
        assert_eq!(
            registry.provider_for_model(model, None).unwrap().name(),
            provider,
            "{model}"
        );
    }
}

/// `agy-api` claims its own ids before any looser prefix, never a Claude id, and is
/// a chain target only when a chain names it: no default chain or tier does.
#[test]
fn agy_api_ids_route_to_agy_api_and_are_no_default_fallback_target() {
    let registry = registry();
    for model in [
        "agy-api",
        "agy-api:gemini-3.5-flash-lite",
        "agy-api:claude-sonnet-5-5-low",
        "agy-api:an-unlisted-model",
    ] {
        assert_eq!(
            registry
                .provider_for_model(model, None)
                .unwrap_or_else(|| panic!("{model} should route"))
                .name(),
            "agy-api",
            "{model}"
        );
    }
    for (model, provider) in [
        ("agy", "agy"),
        ("agy:gemini-3.8-flash-high", "agy"),
        ("claude-sonnet-5-5", "anthropic"),
    ] {
        assert_eq!(
            registry.provider_for_model(model, None).unwrap().name(),
            provider,
            "{model}"
        );
    }
    assert!(
        !claude_codex::fallback::provider_targets(&registry).contains(&"agy-api".to_string()),
        "agy-api routes as a model id, so a chain uses it literally"
    );
    assert!(
        !claude_codex::fallback::defaults()
            .to_string()
            .contains("agy-api"),
        "no default chain or tier reaches agy-api"
    );
}
