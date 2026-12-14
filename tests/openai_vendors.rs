//! The OpenAI vendor table against a toy chat-completions upstream: what goes upstream,
//! what comes back, and how upstream failures map onto the fallback chain's statuses.
use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use claude_codex::{
    anthropic::MessagesRequest, config::AliasProvider, provider::RequestContext,
    providers::translate_shared::ProxyReasoning, registry::Registry, server::app,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

type Seen = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

fn chunk(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn sse(body: String) -> Response {
    ([("content-type", "text/event-stream")], body).into_response()
}

fn error(status: u16, body: Value, retry_after: Option<&str>) -> Response {
    let mut response = (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
    if let Some(value) = retry_after {
        response
            .headers_mut()
            .insert("retry-after", value.parse().unwrap());
    }
    response
}

async fn upstream(seen: Seen, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    seen.lock().unwrap().push((headers, body.clone()));
    let tool = |args: &str| {
        chunk(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":args}}]}}]}),
        )
    };
    match body["model"].as_str().unwrap() {
        "tool" => sse([
            chunk(json!({"choices":[{"delta":{"reasoning_content":"pondering"}}]})),
            chunk(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"pa"}}]}}]})),
            tool("th\":\"a.txt\"}"),
            chunk(json!({"choices":[{"delta":{},"finish_reason":"stop"}]})),
            "data: [DONE]\n\n".into(),
        ].concat()),
        "text" => sse([
            chunk(json!({"choices":[{"delta":{"content":"hel"}}]})),
            chunk(json!({"choices":[{"delta":{"content":"lo"},"finish_reason":"length"}]})),
            chunk(json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3}})),
            "data: [DONE]\n\n".into(),
        ].concat()),
        "midstream" => sse([
            chunk(json!({"choices":[{"delta":{"content":"partial"}}]})),
            chunk(json!({"error":{"message":"upstream overloaded","code":502}})),
        ].concat()),
        "midstream-quota" => sse([
            chunk(json!({"choices":[{"delta":{"content":"partial"}}]})),
            chunk(json!({"error":{"message":"Rate limit exceeded","code":429}})),
        ].concat()),
        "cut" => sse(chunk(json!({"choices":[{"delta":{"content":"partial"}}]}))),
        "s401" => error(401, json!({"error":{"message":"bad key k-1"}}), None),
        "s402" => error(402, json!({"error":{"message":"insufficient credits"}}), None),
        "s403" => error(403, json!({"error":{"message":"forbidden"}}), None),
        "s429" => error(429, json!({"error":{"message":"slow down"}}), Some("7")),
        "s404" => error(404, json!({"error":{"message":"model not found"}}), None),
        "s400-model" => error(400, json!({"error":{"code":"model_not_found","message":"no"}}), None),
        "s400-other" => error(400, json!({"error":{"message":"bad json schema"}}), None),
        "s500" => error(500, json!({"error":{"message":"boom"}}), None),
        "overflow" => error(400, json!({"error":{"code":400,"message":"too long","type":"exceed_context_size_error","n_prompt_tokens":140052,"n_ctx":131072}}), None),
        other => panic!("unexpected model {other}"),
    }
}

fn ctx() -> RequestContext {
    RequestContext {
        req_id: "req".into(),
        session_id: None,
        session_seq: None,
        provider: "zro".into(),
        traffic: None,
        monitor: None,
        passthrough: None,
    }
}

fn request(model: &str, stream: bool) -> MessagesRequest {
    serde_json::from_value(json!({
        "model": format!("zro/{model}"), "stream": stream,
        "system": [{"type":"text","text":"be brief"}],
        "tool_choice": {"type":"auto","disable_parallel_tool_use":true},
        "tools": [
            {"name":"read","description":"Read a file","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}},
            {"type":"advisor_20260301","name":"advisor"}
        ],
        "messages": [
            {"role":"user","content":"look at the screenshot"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"secret","signature":"sig"},
                {"type":"text","text":"reading"},
                {"type":"tool_use","id":"call_0","name":"read","input":{"path":"shot.png"}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"call_0","is_error":false,"content":[
                    {"type":"text","text":"image attached"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}
                ]},
                {"type":"text","text":"what is in it?"},
                {"type":"text","text":"be precise"}
            ]}
        ]
    }))
    .unwrap()
}

async fn body_of(response: Response) -> String {
    String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap()
}

fn events(sse: &str) -> Vec<(String, Value)> {
    sse.split("\n\n")
        .filter_map(|frame| {
            let event = frame.lines().find_map(|l| l.strip_prefix("event: "))?;
            let data = frame.lines().find_map(|l| l.strip_prefix("data: "))?;
            Some((event.to_string(), serde_json::from_str(data).unwrap()))
        })
        .collect()
}

#[tokio::test]
async fn vendor_rows_translate_stream_and_map_errors_like_the_old_backend() {
    let seen: Seen = Arc::default();
    let captured = seen.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers, body| upstream(captured.clone(), headers, body)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = tempfile::tempdir().unwrap();
    // This integration-test executable contains one test; no concurrent env users.
    unsafe {
        std::env::set_var("CCP_CONFIG_DIR", config.path());
        std::env::set_var("CCP_ZRO_BASE_URL", format!("http://{addr}/v1/"));
    }
    let registry = Registry::new(AliasProvider::Anthropic);
    let zro = registry.provider("zro").unwrap();
    assert!(!zro.availability().is_ready(), "hidden without a key");
    assert!(
        registry.provider("kilo").unwrap().availability().is_ready(),
        "keyless row listed"
    );
    let response = zro.handle_messages(request("text", false), ctx()).await;
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "no key, no request"
    );
    assert!(seen.lock().unwrap().is_empty());

    std::fs::create_dir_all(config.path().join("zro")).unwrap();
    std::fs::write(config.path().join("zro/api_key"), "\nk-1\nk-2\n").unwrap();
    assert!(zro.availability().is_ready());
    assert!(
        zro.supported_models()
            .contains(&"zro/deepseek-v4.1-flash".to_string())
    );

    let streamed = body_of(zro.handle_messages(request("tool", true), ctx()).await).await;
    let (headers, sent) = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(headers["authorization"], "Bearer k-1");
    assert!(
        headers["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("cc-proxy/")
    );
    assert_eq!(sent["model"], "tool");
    assert_eq!(sent["max_tokens"], 8192);
    assert_eq!(sent["parallel_tool_calls"], false);
    assert_eq!(sent["tool_choice"], "auto");
    assert_eq!(
        sent["tools"].as_array().unwrap().len(),
        1,
        "advisor tool left out"
    );
    let messages = sent["messages"].as_array().unwrap();
    let roles: Vec<_> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "user"]);
    assert_eq!(messages[0]["content"], "be brief");
    assert!(
        messages[2].get("reasoning_content").is_none(),
        "foreign thinking dropped"
    );
    assert_eq!(
        messages[2]["tool_calls"][0]["function"]["arguments"],
        r#"{"path":"shot.png"}"#
    );
    assert_eq!(messages[3]["tool_call_id"], "call_0");
    assert_eq!(messages[3]["content"], "image attached");
    assert_eq!(
        messages[4]["content"][0],
        json!({"type":"text","text":"what is in it?\n\nbe precise"})
    );
    assert_eq!(
        messages[4]["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    let streamed = events(&streamed);
    let kinds: Vec<_> = streamed.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds.first(), Some(&"message_start"));
    assert_eq!(kinds.last(), Some(&"message_stop"));
    let args: String = streamed
        .iter()
        .filter_map(|(_, d)| d.pointer("/delta/partial_json").and_then(Value::as_str))
        .collect();
    assert_eq!(args, r#"{"path":"a.txt"}"#);
    let delta = &streamed
        .iter()
        .find(|(k, _)| k == "message_delta")
        .unwrap()
        .1;
    assert_eq!(
        delta["delta"]["stop_reason"], "tool_use",
        "tool calls force tool_use"
    );
    assert!(
        delta["usage"]["input_tokens"].as_u64().unwrap() > 0,
        "input estimated"
    );
    assert!(
        delta["usage"]["output_tokens"].as_u64().unwrap() > 0,
        "output estimated"
    );

    let buffered: Value = serde_json::from_str(
        &body_of(zro.handle_messages(request("tool", false), ctx()).await).await,
    )
    .unwrap();
    assert_eq!(buffered["model"], "tool");
    assert_eq!(buffered["content"][0]["type"], "thinking");
    assert!(ProxyReasoning::Gemini.wrote(buffered["content"][0]["signature"].as_str()));
    assert_eq!(buffered["content"][1]["input"], json!({"path":"a.txt"}));
    assert_eq!(buffered["stop_reason"], "tool_use");

    let text: Value = serde_json::from_str(
        &body_of(zro.handle_messages(request("text", false), ctx()).await).await,
    )
    .unwrap();
    assert_eq!(text["content"][0]["text"], "hello");
    assert_eq!(text["stop_reason"], "max_tokens");
    assert_eq!(text["usage"]["input_tokens"], 11, "reported usage kept");
    assert_eq!(text["usage"]["output_tokens"], 3);

    let generated = zro
        .generate_anthropic_stream(request("text", true), ctx())
        .await;
    assert_eq!(generated.ok().unwrap().resolved_model, "text");

    for (model, status, retry_after, kind) in [
        ("s401", 429, Some("60"), "rate_limit_error"),
        ("s402", 429, Some("60"), "rate_limit_error"),
        ("s403", 429, Some("60"), "rate_limit_error"),
        ("s429", 429, Some("7"), "rate_limit_error"),
        ("s404", 400, None, "invalid_request_error"),
        ("s400-model", 400, None, "invalid_request_error"),
        ("s500", 502, None, "api_error"),
        ("s400-other", 502, None, "api_error"),
        ("overflow", 400, None, "invalid_request_error"),
        ("midstream-quota", 429, Some("60"), "rate_limit_error"),
        ("midstream", 502, None, "api_error"),
        ("cut", 502, None, "api_error"),
    ] {
        for stream in [false, true] {
            if stream && (model.starts_with("mid") || model == "cut") {
                continue;
            }
            let response = zro.handle_messages(request(model, stream), ctx()).await;
            assert_eq!(
                response.status().as_u16(),
                status,
                "{model} stream={stream}"
            );
            assert_eq!(
                response
                    .headers()
                    .get("retry-after")
                    .map(|v| v.to_str().unwrap().to_string()),
                retry_after.map(str::to_string),
                "{model}"
            );
            let body: Value = serde_json::from_str(&body_of(response).await).unwrap();
            assert_eq!(body["error"]["type"], kind, "{model}");
            assert!(!body.to_string().contains("k-1"), "{model} leaks the key");
            if model == "overflow" {
                assert_eq!(
                    body["error"]["message"],
                    "prompt is too long: 140052 tokens > 131072 maximum"
                );
            }
        }
    }

    for model in ["midstream", "cut"] {
        let response = zro.handle_messages(request(model, true), ctx()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let streamed = events(&body_of(response).await);
        let (last, data) = streamed.last().unwrap();
        assert_eq!(
            last, "error",
            "{model} ends in an error event, not a completed message"
        );
        assert_eq!(data["error"]["type"], "api_error");
        assert!(
            !streamed.iter().any(|(k, _)| k == "message_stop"),
            "{model}"
        );
        assert!(
            streamed
                .iter()
                .any(|(_, d)| d.pointer("/delta/text") == Some(&json!("partial")))
        );
    }

    let routed = app(Arc::new(registry))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"zro/text","max_tokens":16,
                    "messages":[{"role":"user","content":"hi"}]})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(routed.status(), StatusCode::OK);
    assert_eq!(seen.lock().unwrap().last().unwrap().1["max_tokens"], 16);
}
