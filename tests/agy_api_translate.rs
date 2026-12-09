//! Antigravity translation checked against frames captured from the live backend
//! (`tests/fixtures/agy_api/`, toy prompts, no credentials).
use std::path::{Path, PathBuf};

use axum::http::{HeaderMap, StatusCode};
use claude_codex::{
    anthropic::{accumulate_response, schema::MessagesRequest},
    provider::ProviderErrorKind,
    providers::{
        agy_api::{
            client::error_from_response,
            translate::{request::translate_request, stream::StreamTranslator},
        },
        translate_shared::ProxyReasoning,
    },
};
use serde_json::{Value, json};

const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEUlEQVR4nGO4IyKCFTEMLQkAmD9BAZzFjLYAAAAASUVORK5CYII=";
const RED_GIF: &str = "R0lGODlhAQABAIAAAP8AAAAAACwAAAAAAQABAAACAkQBADs=";
const SYSTEM: &str = "You are a coding agent working in /tmp/demo. Use the provided tools; never guess file contents.";
const ASK: &str = "List the files in the current directory. Use the Bash tool.";

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/agy_api")
        .join(name)
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(fixture_path(name)).expect("fixture")
}

fn tools() -> Value {
    serde_json::from_str(&fixture("claude-code-tools.json")).expect("tools fixture")
}

fn request(value: Value) -> MessagesRequest {
    serde_json::from_value(value).expect("request")
}

/// The Anthropic message a client would store for this upstream reply.
fn reply(upstream: &[u8], model: &str) -> Value {
    let mut translator = StreamTranslator::new("msg_live", model);
    let mut sse = translator.push_bytes(upstream);
    translator.finish(&mut sse);
    accumulate_response(&sse, "msg_live", model).expect("accumulate")
}

/// The history after a tool turn, with every call answered and a follow-up line.
fn answered(ask: &str, reply: &Value, output: &str, follow_up: &str) -> Vec<Value> {
    let mut results: Vec<Value> = reply["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "tool_use")
        .map(
            |block| json!({ "type": "tool_result", "tool_use_id": block["id"], "content": output }),
        )
        .collect();
    results.push(json!({ "type": "text", "text": follow_up }));
    vec![
        json!({ "role": "user", "content": ask }),
        json!({ "role": "assistant", "content": reply["content"] }),
        json!({ "role": "user", "content": results }),
    ]
}

/// Every part and the last usage the live backend sent, read straight from a capture.
fn captured(name: &str) -> (Vec<Value>, Value) {
    let mut parts = Vec::new();
    let mut usage = Value::Null;
    for line in fixture(name).lines() {
        let Some(frame) = line
            .strip_prefix("data:")
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
        else {
            continue;
        };
        let response = &frame["response"];
        if let Some(metadata) = response.get("usageMetadata") {
            usage = metadata.clone();
        }
        let frame_parts = response
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array);
        parts.extend(frame_parts.into_iter().flatten().cloned());
    }
    (parts, usage)
}

fn function_call(parts: &[Value]) -> &Value {
    parts
        .iter()
        .find(|part| part.get("functionCall").is_some())
        .expect("captured functionCall")
}

#[test]
fn live_gemini_tool_turn_becomes_a_tool_use_behind_a_signed_thinking_block() {
    let upstream = fixture("gemini-tool-turn.sse");
    assert!(
        upstream.contains("\r\n"),
        "the capture keeps the CRLF line endings the backend sends"
    );
    let (parts, usage) = captured("gemini-tool-turn.sse");
    let call = &function_call(&parts)["functionCall"];
    let message = reply(upstream.as_bytes(), "gemini-3.5-flash-lite");
    let content = message["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{message}");
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "");
    assert!(ProxyReasoning::AgyApi.wrote(content[0]["signature"].as_str()));
    assert_eq!(
        content[1],
        json!({ "type": "tool_use", "id": call["id"], "name": call["name"], "input": call["args"] })
    );
    assert_eq!(message["stop_reason"], "tool_use");
    assert_eq!(
        message["usage"],
        json!({ "input_tokens": usage["promptTokenCount"], "output_tokens": usage["candidatesTokenCount"] })
    );
}

#[test]
fn live_signatures_round_trip_from_the_stream_back_onto_their_parts() {
    let flash = "gemini-3.5-flash-lite";
    let (tool_parts, _) = captured("gemini-tool-turn.sse");
    let (text_parts, _) = captured("gemini-text-turn.sse");
    let call = function_call(&tool_parts);
    let mut messages = answered(
        ASK,
        &reply(fixture("gemini-tool-turn.sse").as_bytes(), flash),
        "README.md",
        "Which is the manifest?",
    );
    messages.push(json!({ "role": "assistant",
        "content": reply(fixture("gemini-text-turn.sse").as_bytes(), flash)["content"] }));
    messages.push(json!({ "role": "user", "content": "Name only." }));

    let envelope = translate_request(
        &request(json!({ "model": flash, "messages": messages })),
        flash,
        "1",
        false,
    )
    .unwrap();
    let contents = &envelope["request"]["contents"];
    assert_eq!(contents[1], json!({ "role": "model", "parts": [call] }));
    assert_eq!(
        contents[2]["parts"][0],
        json!({ "functionResponse": {
            "name": call["functionCall"]["name"],
            "id": call["functionCall"]["id"],
            "response": { "output": "README.md" }
        }})
    );
    let answer: String = text_parts
        .iter()
        .filter(|part| part.get("thought").is_none())
        .filter_map(|part| part["text"].as_str())
        .collect();
    let closing = text_parts
        .iter()
        .find(|part| part.get("thoughtSignature").is_some())
        .expect("closing signature");
    assert_eq!(
        contents[3],
        json!({ "role": "model", "parts": [
            { "text": answer },
            { "text": "", "thoughtSignature": closing["thoughtSignature"] }
        ]})
    );
}

#[test]
fn live_claude_turns_carry_no_signature_and_replay_with_the_bypass() {
    let claude = "claude-sonnet-5-5-low";
    let (parts, usage) = captured("claude-tool-turn.sse");
    let call = &function_call(&parts)["functionCall"];
    let tool_turn = reply(fixture("claude-tool-turn.sse").as_bytes(), claude);
    assert_eq!(
        tool_turn["content"],
        json!([{ "type": "tool_use", "id": call["id"], "name": call["name"], "input": call["args"] }])
    );
    assert_eq!(
        tool_turn["usage"]["output_tokens"],
        usage["candidatesTokenCount"]
    );

    let messages = answered(ASK, &tool_turn, "README.md", "Which is the manifest?");
    let envelope = translate_request(
        &request(json!({ "model": claude, "messages": messages })),
        claude,
        "1",
        false,
    )
    .unwrap();
    assert_eq!(
        envelope["request"]["contents"][1]["parts"][0]["thoughtSignature"],
        "skip_thought_signature_validator"
    );
}

#[test]
fn live_cached_prompt_tokens_are_reported_as_cache_reads() {
    let (_, usage) = captured("claude-cached-text-turn.sse");
    let prompt = usage["promptTokenCount"].as_u64().unwrap();
    let cached = usage["cachedContentTokenCount"].as_u64().unwrap();
    let message = reply(
        fixture("claude-cached-text-turn.sse").as_bytes(),
        "claude-sonnet-5-5-low",
    );
    assert_eq!(
        message["usage"],
        json!({ "input_tokens": prompt - cached, "output_tokens": usage["candidatesTokenCount"],
                "cache_read_input_tokens": cached })
    );
    assert_eq!(message["content"].as_array().unwrap().len(), 1, "{message}");
    assert_eq!(message["content"][0]["type"], "text");
}

#[test]
fn live_thinking_tokens_count_as_output_and_trailing_frames_are_ignored() {
    let (_, usage) = captured("gemini-thinking-turn.sse");
    let message = reply(
        fixture("gemini-thinking-turn.sse").as_bytes(),
        "gemini-4-neon-high",
    );
    let output = usage["candidatesTokenCount"].as_u64().unwrap()
        + usage["thoughtsTokenCount"].as_u64().unwrap();
    assert_eq!(message["usage"]["output_tokens"], output);
    assert_eq!(
        message["content"][0],
        json!({ "type": "text", "text": "205" })
    );
    assert_eq!(message["stop_reason"], "end_turn");
}

#[test]
fn claude_code_tool_schemas_are_declared_verbatim() {
    let tools = tools();
    let envelope = translate_request(
        &request(json!({ "model": "m", "tools": tools,
                         "messages": [{ "role": "user", "content": "hi" }] })),
        "gemini-3.5-flash-lite",
        "1",
        false,
    )
    .unwrap();
    let declarations = envelope["request"]["tools"][0]["functionDeclarations"]
        .as_array()
        .unwrap();
    let tools = tools.as_array().unwrap();
    assert_eq!(declarations.len(), tools.len());
    for (declaration, tool) in declarations.iter().zip(tools) {
        assert_eq!(declaration["name"], tool["name"]);
        assert_eq!(declaration["parametersJsonSchema"], tool["input_schema"]);
    }
}

#[test]
fn upstream_error_bodies_never_become_content() {
    for name in [
        "error-missing-signature.json",
        "error-unknown-model.json",
        "error-unknown-schema-field.json",
        "error-forced-tool-choice.json",
    ] {
        let message = reply(fixture(name).as_bytes(), "gemini-3.5-flash-lite");
        assert_eq!(message["content"], json!([]), "{name}");
        assert_eq!(message["stop_reason"], "end_turn", "{name}");
    }
}

/// Antigravity refuses some requests in Anthropic's error shape, not Google's.
#[test]
fn a_refused_forced_tool_choice_reads_as_an_invalid_request() {
    let error = error_from_response(
        StatusCode::BAD_REQUEST,
        &HeaderMap::new(),
        fixture("error-forced-tool-choice.json").as_bytes(),
    );
    assert_eq!(
        (error.status, error.kind),
        (StatusCode::BAD_REQUEST, ProviderErrorKind::InvalidRequest)
    );
    assert_eq!(
        error.message,
        "Antigravity 400 Bad Request: tool_choice: type \"tool\" and \"any\" are not supported for this model."
    );
}

/// Writes envelopes for live checks with the probe (`probe.py raw <file>`). The
/// round-trip samples are built from the captures the probe left under `raw/`.
#[test]
#[ignore = "writes live-check envelopes into $AGY_API_LIVE_DIR/samples"]
fn write_live_samples() {
    let dir = PathBuf::from(std::env::var("AGY_API_LIVE_DIR").expect("AGY_API_LIVE_DIR"));
    let flash = "gemini-3.5-flash-lite";
    let claude = "claude-sonnet-5-5-low";
    let write = |name: &str, model: &str, body: Value| {
        let envelope = translate_request(&request(body), model, "4242424242424242", false)
            .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        let path = dir.join("samples").join(format!("{name}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&envelope).unwrap()).unwrap();
        println!("wrote {}", path.display());
    };
    let capture = |name: &str| std::fs::read(dir.join("raw").join(format!("{name}.sse"))).ok();
    let image = |media: &str, data: &str| json!({ "type": "image", "source": { "type": "base64", "media_type": media, "data": data } });

    let ask = |model: &str| {
        json!({ "model": model, "max_tokens": 1024, "system": SYSTEM, "tools": tools(),
                "messages": [{ "role": "user", "content": ASK }] })
    };
    write("t-tool-ask", flash, ask(flash));
    write("t-claude-tool-ask", claude, ask(claude));
    for (name, model, prior) in [
        ("t-tool-result", flash, "t-tool-ask"),
        ("t-claude-tool-result", claude, "t-claude-tool-ask"),
    ] {
        if let Some(upstream) = capture(prior) {
            let messages = answered(
                ASK,
                &reply(&upstream, model),
                "README.md\nmain.rs\nCargo.toml",
                "Which of these is the build manifest?",
            );
            write(
                name,
                model,
                json!({ "model": model, "max_tokens": 1024, "system": SYSTEM,
                        "tools": tools(), "messages": messages }),
            );
        }
    }
    if let (Some(tool_turn), Some(text_turn)) = (capture("t-tool-ask"), capture("t-tool-result")) {
        let mut messages = answered(
            ASK,
            &reply(&tool_turn, flash),
            "README.md\nmain.rs\nCargo.toml",
            "Which of these is the build manifest?",
        );
        messages
            .push(json!({ "role": "assistant", "content": reply(&text_turn, flash)["content"] }));
        messages.push(json!({ "role": "user", "content": "Reply with that file name only." }));
        write(
            "t-text-follow-up",
            flash,
            json!({ "model": flash, "max_tokens": 1024, "system": SYSTEM,
                    "tools": tools(), "messages": messages }),
        );
    }
    for (name, media, data) in [
        ("t-image", "image/png", RED_PNG),
        ("t-gif", "image/gif", RED_GIF),
    ] {
        write(
            name,
            flash,
            json!({ "model": flash, "max_tokens": 256, "messages": [{ "role": "user", "content": [
                { "type": "text", "text": "What colour is this image? One word." },
                image(media, data)
            ]}]}),
        );
    }
    write(
        "t-foreign-tool-image",
        flash,
        json!({ "model": flash, "max_tokens": 256, "tools": tools(), "messages": [
            { "role": "user", "content": "Take a screenshot of the build." },
            { "role": "assistant", "content": [
                { "type": "text", "text": "Taking it." },
                { "type": "tool_use", "id": "toolu_01Foreign", "name": "Read", "input": { "file_path": "/tmp/demo/shot.png" } }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_01Foreign", "content": [
                    { "type": "text", "text": "shot.png" }, image("image/png", RED_PNG)
                ]},
                { "type": "text", "text": "What colour is the screenshot? One word." }
            ]}
        ]}),
    );
    write(
        "t-tool-choice",
        flash,
        json!({ "model": flash, "max_tokens": 2048, "temperature": 0.4, "top_p": 0.9, "top_k": 32,
                "stop_sequences": ["ZZSTOPZZ"], "thinking": { "type": "enabled", "budget_tokens": 1024 },
                "tool_choice": { "type": "tool", "name": "Read" }, "tools": tools(),
                "messages": [{ "role": "user", "content": "Show me the project readme." }] }),
    );
    for (name, choice) in [
        ("t-choice-none", json!({ "type": "none" })),
        ("t-choice-write", json!({ "type": "tool", "name": "Write" })),
    ] {
        write(
            name,
            flash,
            json!({ "model": flash, "max_tokens": 1024, "system": SYSTEM, "tools": tools(),
                    "tool_choice": choice, "messages": [{ "role": "user", "content": ASK }] }),
        );
    }
    write(
        "t-max-tokens",
        flash,
        json!({ "model": flash, "max_tokens": 100000,
                "messages": [{ "role": "user", "content": "Reply with the single word pong." }] }),
    );
}
