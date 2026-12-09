//! Antigravity SSE -> Anthropic Messages SSE, incrementally.
//!
//! Each frame is `data: {"response": {"candidates": [...], "usageMetadata": {...}}}`.
//! A `functionCall` part arrives whole, so it becomes a complete `tool_use` block at
//! once. A part's `thoughtSignature` closes the open `thinking` block, or a new empty
//! one, just before the part it rode on, so the request translator can return it.

use serde_json::{Value, json};

use super::{SignedPart, carry};
use crate::anthropic::sse::encode_sse_event;
use crate::providers::translate_shared::ProxyReasoning;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    None,
    Thinking(usize),
    Text(usize),
}

/// Frames repeat `usageMetadata` with growing counts, so each field keeps the latest value.
#[derive(Debug, Clone, Default)]
struct Usage {
    prompt: u64,
    cached: u64,
    candidates: u64,
    thoughts: u64,
}

impl Usage {
    fn update(&mut self, metadata: &Value) {
        for (field, name) in [
            (&mut self.prompt, "promptTokenCount"),
            (&mut self.cached, "cachedContentTokenCount"),
            (&mut self.candidates, "candidatesTokenCount"),
            (&mut self.thoughts, "thoughtsTokenCount"),
        ] {
            if let Some(value) = metadata.get(name).and_then(Value::as_u64) {
                *field = value;
            }
        }
    }
}

/// Rough characters-per-token, matching the estimator the other backends use.
const CHARS_PER_TOKEN: u64 = 4;

/// Incremental Antigravity-SSE -> Anthropic-SSE translator.
pub struct StreamTranslator {
    message_id: String,
    model: String,
    buffer: Vec<u8>,
    message_started: bool,
    open: OpenBlock,
    next_index: usize,
    called_tools: bool,
    usage: Usage,
    /// Reported when the upstream sends no usage at all.
    fallback_input_tokens: u64,
    output_chars: u64,
    stop_reason: Option<&'static str>,
    saw_frame: bool,
    finished: bool,
    /// The model said or called something a client can use.
    answered: bool,
    /// Events before the first answer, so a reply that never answers starts no message.
    held: Vec<u8>,
}

impl StreamTranslator {
    pub fn new(message_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            message_id: message_id.into(),
            model: model.into(),
            buffer: Vec::new(),
            message_started: false,
            open: OpenBlock::None,
            next_index: 0,
            called_tools: false,
            usage: Usage::default(),
            fallback_input_tokens: 0,
            output_chars: 0,
            stop_reason: None,
            saw_frame: false,
            finished: false,
            answered: false,
            held: Vec::new(),
        }
    }

    /// Supply the prompt-size estimate to report if the upstream sends none.
    pub fn with_fallback_input_tokens(mut self, tokens: u64) -> Self {
        self.fallback_input_tokens = tokens;
        self
    }

    /// Feed raw upstream bytes; returns whatever Anthropic SSE is now complete.
    /// Nothing comes out before the model answers: a reply that never does is an
    /// error, not an empty message.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buffer.extend_from_slice(chunk);
        let mut out = std::mem::take(&mut self.held);
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=position).collect();
            self.push_line(&String::from_utf8_lossy(&line), &mut out);
        }
        if !self.answered {
            self.held = out;
            return Vec::new();
        }
        out
    }

    fn push_line(&mut self, line: &str, out: &mut Vec<u8>) {
        let Some(payload) = line.trim().strip_prefix("data:") else {
            return;
        };
        let Ok(frame) = serde_json::from_str::<Value>(payload.trim()) else {
            return;
        };
        self.saw_frame = true;
        self.push_frame(frame.get("response").unwrap_or(&frame), out);
    }

    fn push_frame(&mut self, response: &Value, out: &mut Vec<u8>) {
        if let Some(metadata) = response.get("usageMetadata") {
            self.usage.update(metadata);
        }
        if response.pointer("/promptFeedback/blockReason").is_some() {
            self.stop_reason = Some("refusal");
        }
        let Some(candidate) = response.pointer("/candidates/0") else {
            return;
        };
        let parts = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array);
        for part in parts.into_iter().flatten() {
            self.push_part(part, out);
        }
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            self.stop_reason = Some(map_finish_reason(reason));
        }
    }

    fn push_part(&mut self, part: &Value, out: &mut Vec<u8>) {
        let signature = part
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .filter(|signature| !signature.is_empty());
        if let Some(call) = part.get("functionCall") {
            if let Some(signature) = signature {
                self.sign(SignedPart::FunctionCall, signature, out);
            }
            self.emit_tool_use(call, out);
            return;
        }
        let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
        if !text.is_empty() {
            let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
            self.emit_delta(thought, text, out);
        }
        if let Some(signature) = signature {
            self.sign(SignedPart::Text, signature, out);
        }
    }

    fn emit(&self, out: &mut Vec<u8>, event: &str, data: &Value) {
        out.extend_from_slice(&encode_sse_event(Some(event), &data.to_string()));
    }

    fn ensure_message_started(&mut self, out: &mut Vec<u8>) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        let data = json!({
            "type": "message_start",
            "message": {
                "id": self.message_id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            }
        });
        self.emit(out, "message_start", &data);
    }

    fn start_block(&mut self, content_block: Value, out: &mut Vec<u8>) -> usize {
        self.ensure_message_started(out);
        self.close_open_block(out);
        let index = self.next_index;
        self.next_index += 1;
        let data = json!({ "type": "content_block_start", "index": index, "content_block": content_block });
        self.emit(out, "content_block_start", &data);
        index
    }

    fn stop_block(&mut self, index: usize, signature: Option<String>, out: &mut Vec<u8>) {
        if let Some(signature) = signature {
            let data = json!({
                "type": "content_block_delta",
                "index": index,
                "delta": { "type": "signature_delta", "signature": signature }
            });
            self.emit(out, "content_block_delta", &data);
        }
        self.emit(
            out,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": index }),
        );
        self.open = OpenBlock::None;
    }

    /// A thinking block closed without an upstream signature still gets this
    /// backend's marker, so its text replays as a thought part.
    fn close_open_block(&mut self, out: &mut Vec<u8>) {
        match self.open {
            OpenBlock::None => {}
            OpenBlock::Thinking(index) => {
                let signature = ProxyReasoning::AgyApi.sign(&self.message_id, index);
                self.stop_block(index, Some(signature), out);
            }
            OpenBlock::Text(index) => self.stop_block(index, None, out),
        }
    }

    fn emit_delta(&mut self, thought: bool, text: &str, out: &mut Vec<u8>) {
        self.answered = true;
        let index = match (self.open, thought) {
            (OpenBlock::Thinking(index), true) | (OpenBlock::Text(index), false) => index,
            (_, true) => {
                let index = self.start_block(json!({ "type": "thinking", "thinking": "" }), out);
                self.open = OpenBlock::Thinking(index);
                index
            }
            (_, false) => {
                let index = self.start_block(json!({ "type": "text", "text": "" }), out);
                self.open = OpenBlock::Text(index);
                index
            }
        };
        self.output_chars = self
            .output_chars
            .saturating_add(text.chars().count() as u64);
        let delta = if thought {
            json!({ "type": "thinking_delta", "thinking": text })
        } else {
            json!({ "type": "text_delta", "text": text })
        };
        let data = json!({ "type": "content_block_delta", "index": index, "delta": delta });
        self.emit(out, "content_block_delta", &data);
    }

    /// The signature joins the open thinking block, else an empty one, which closes
    /// right away so it stays just ahead of the part it rode on.
    fn sign(&mut self, part: SignedPart, thought_signature: &str, out: &mut Vec<u8>) {
        let index = match self.open {
            OpenBlock::Thinking(index) => index,
            _ => self.start_block(json!({ "type": "thinking", "thinking": "" }), out),
        };
        self.stop_block(index, Some(carry(part, thought_signature)), out);
    }

    fn emit_tool_use(&mut self, call: &Value, out: &mut Vec<u8>) {
        self.answered = true;
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map_or_else(
                || format!("toolu_{}", uuid::Uuid::new_v4().simple()),
                str::to_string,
            );
        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        let input = call
            .get("args")
            .map_or_else(|| "{}".to_string(), Value::to_string);
        let index = self.start_block(
            json!({ "type": "tool_use", "id": id, "name": name, "input": {} }),
            out,
        );
        self.output_chars = self
            .output_chars
            .saturating_add(input.chars().count() as u64);
        let data = json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "input_json_delta", "partial_json": input }
        });
        self.emit(out, "content_block_delta", &data);
        self.stop_block(index, None, out);
        self.called_tools = true;
    }

    /// Emit the terminal events. Idempotent; a final line without its newline still counts.
    /// A caller that reaches this releases whatever was held too, so the message is whole.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        if self.finished {
            return;
        }
        let rest = std::mem::take(&mut self.buffer);
        out.append(&mut self.held);
        self.push_line(&String::from_utf8_lossy(&rest), out);
        self.finished = true;
        self.ensure_message_started(out);
        self.close_open_block(out);

        // The upstream says STOP even after a call; Claude Code runs tools only on `tool_use`.
        let stop_reason = if self.called_tools {
            "tool_use"
        } else {
            self.stop_reason.unwrap_or("end_turn")
        };
        // promptTokenCount includes the cached prefix, which Anthropic reports apart.
        let input_tokens = if self.usage.prompt == 0 {
            self.fallback_input_tokens
        } else {
            self.usage.prompt.saturating_sub(self.usage.cached)
        };
        let reported_output = self.usage.candidates.saturating_add(self.usage.thoughts);
        let output_tokens = if reported_output == 0 && self.output_chars > 0 {
            (self.output_chars / CHARS_PER_TOKEN).max(1)
        } else {
            reported_output
        };
        let mut usage = json!({ "input_tokens": input_tokens, "output_tokens": output_tokens });
        if self.usage.cached > 0 {
            usage["cache_read_input_tokens"] = json!(self.usage.cached);
        }
        let data = json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": null },
            "usage": usage
        });
        self.emit(out, "message_delta", &data);
        self.emit(out, "message_stop", &json!({ "type": "message_stop" }));
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// A reply that ended normally without a word of text, thought or call. A
    /// refusal or a cut-off reply says something, so it is not empty.
    pub fn is_empty_reply(&self) -> bool {
        self.saw_frame
            && !self.answered
            && !matches!(self.stop_reason, Some("max_tokens" | "refusal"))
    }

    /// Whether any upstream frame parsed: an empty or unusable body is no reply.
    pub fn saw_frame(&self) -> bool {
        self.saw_frame
    }
}

fn map_finish_reason(reason: &str) -> &'static str {
    match reason {
        "MAX_TOKENS" => "max_tokens",
        "SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => "refusal",
        _ => "end_turn",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream(frames: &[Value]) -> Vec<u8> {
        frames
            .iter()
            .map(|frame| format!("data: {}\n\n", json!({ "response": frame, "traceId": "t" })))
            .collect::<String>()
            .into_bytes()
    }

    fn parts(parts: Value) -> Value {
        json!({ "candidates": [{ "content": { "role": "model", "parts": parts } }] })
    }

    fn finish_with(reason: &str) -> Value {
        json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "" }] }, "finishReason": reason }] })
    }

    fn translate(input: &[u8]) -> Vec<u8> {
        let mut translator = StreamTranslator::new("msg_1", "gemini-3.5-flash-lite");
        let mut out = translator.push_bytes(input);
        translator.finish(&mut out);
        out
    }

    fn events(sse: &[u8]) -> Vec<(String, Value)> {
        crate::anthropic::sse::parse_sse_events(sse)
            .into_iter()
            .map(|event| {
                (
                    event.event.unwrap_or_default(),
                    serde_json::from_str(&event.data).unwrap_or(Value::Null),
                )
            })
            .collect()
    }

    fn message_delta(sse: &[u8]) -> Value {
        events(sse)
            .into_iter()
            .find(|(name, _)| name == "message_delta")
            .expect("message_delta")
            .1
    }

    /// `(block type, text, signature)` per content block, in index order.
    fn blocks(sse: &[u8]) -> Vec<(String, String, Option<String>)> {
        let mut blocks: Vec<(String, String, Option<String>)> = Vec::new();
        for (name, data) in events(sse) {
            let index = data["index"].as_u64().unwrap_or_default() as usize;
            match name.as_str() {
                "content_block_start" => {
                    assert_eq!(index, blocks.len(), "blocks open in index order");
                    let kind = data["content_block"]["type"].as_str().unwrap().to_string();
                    blocks.push((kind, String::new(), None));
                }
                "content_block_delta" => {
                    let delta = &data["delta"];
                    let block = &mut blocks[index];
                    match delta["type"].as_str().unwrap() {
                        "signature_delta" => {
                            block.2 = delta["signature"].as_str().map(str::to_string)
                        }
                        "input_json_delta" => {
                            block.1.push_str(delta["partial_json"].as_str().unwrap())
                        }
                        "thinking_delta" => block.1.push_str(delta["thinking"].as_str().unwrap()),
                        _ => block.1.push_str(delta["text"].as_str().unwrap()),
                    }
                }
                _ => {}
            }
        }
        blocks
    }

    #[test]
    fn thought_and_text_parts_become_ordered_anthropic_blocks() {
        let sse = translate(&upstream(&[
            parts(json!([{ "thought": true, "text": "" }])),
            parts(json!([{ "thought": true, "text": "plan" }])),
            parts(json!([{ "text": "Hel" }])),
            parts(json!([{ "text": "lo" }])),
            finish_with("STOP"),
        ]));
        let names: Vec<String> = events(&sse).into_iter().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        let blocks = blocks(&sse);
        assert_eq!(
            (blocks[0].0.as_str(), blocks[0].1.as_str()),
            ("thinking", "plan")
        );
        assert!(ProxyReasoning::AgyApi.wrote(blocks[0].2.as_deref()));
        assert_eq!(blocks[1], ("text".to_string(), "Hello".to_string(), None));
        assert_eq!(message_delta(&sse)["delta"]["stop_reason"], "end_turn");
    }

    #[test]
    fn function_calls_become_complete_tool_use_blocks() {
        let sse = translate(&upstream(&[
            parts(json!([
                { "functionCall": { "name": "Bash", "args": { "command": "ls -la" }, "id": "call_1" } },
                { "functionCall": { "name": "Glob" } }
            ])),
            finish_with("STOP"),
        ]));
        let starts: Vec<Value> = events(&sse)
            .into_iter()
            .filter(|(name, _)| name == "content_block_start")
            .map(|(_, data)| data["content_block"].clone())
            .collect();
        assert_eq!(
            starts[0],
            json!({ "type": "tool_use", "id": "call_1", "name": "Bash", "input": {} })
        );
        assert_eq!(starts[1]["name"], "Glob");
        assert!(starts[1]["id"].as_str().unwrap().starts_with("toolu_"));
        let blocks = blocks(&sse);
        assert_eq!(
            serde_json::from_str::<Value>(&blocks[0].1).unwrap(),
            json!({ "command": "ls -la" })
        );
        assert_eq!(blocks[1].1, "{}");
        assert_eq!(message_delta(&sse)["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn a_signature_closes_the_open_thinking_block_or_an_empty_one() {
        let thought_then_call = translate(&upstream(&[parts(json!([
            { "thought": true, "text": "plan" },
            { "thoughtSignature": "S1", "functionCall": { "name": "Bash", "args": {}, "id": "c" } }
        ]))]));
        assert_eq!(
            blocks(&thought_then_call),
            [
                (
                    "thinking".into(),
                    "plan".into(),
                    Some(carry(SignedPart::FunctionCall, "S1"))
                ),
                ("tool_use".into(), "{}".into(), None),
            ]
        );
        let bare_call = translate(&upstream(&[parts(json!([
            { "thoughtSignature": "S2", "functionCall": { "name": "Bash", "args": {}, "id": "c" } }
        ]))]));
        assert_eq!(
            blocks(&bare_call)[0],
            (
                "thinking".into(),
                String::new(),
                Some(carry(SignedPart::FunctionCall, "S2"))
            )
        );
        let text_then_closing = translate(&upstream(&[
            parts(json!([{ "text": "done" }])),
            parts(json!([{ "thoughtSignature": "S3", "text": "" }])),
        ]));
        assert_eq!(
            blocks(&text_then_closing),
            [
                ("text".into(), "done".into(), None),
                (
                    "thinking".into(),
                    String::new(),
                    Some(carry(SignedPart::Text, "S3"))
                ),
            ]
        );
    }

    #[test]
    fn usage_keeps_the_latest_counts_and_reports_the_cache_apart() {
        let usage = |metadata: Value| json!({ "usageMetadata": metadata });
        let sse = translate(&upstream(&[
            usage(json!({ "promptTokenCount": 100 })),
            usage(json!({ "promptTokenCount": 100, "candidatesTokenCount": 5 })),
            parts(json!([{ "text": "hi" }])),
            usage(json!({ "promptTokenCount": 100, "candidatesTokenCount": 9,
                          "thoughtsTokenCount": 20, "cachedContentTokenCount": 60 })),
            json!({}),
        ]));
        assert_eq!(
            message_delta(&sse)["usage"],
            json!({ "input_tokens": 40, "output_tokens": 29, "cache_read_input_tokens": 60 })
        );
        let uncached = translate(&upstream(&[usage(
            json!({ "promptTokenCount": 7, "candidatesTokenCount": 3 }),
        )]));
        assert_eq!(
            message_delta(&uncached)["usage"],
            json!({ "input_tokens": 7, "output_tokens": 3 })
        );
    }

    #[test]
    fn missing_usage_falls_back_to_an_estimate() {
        let mut translator =
            StreamTranslator::new("msg_u", "gemini-3.5-flash-lite").with_fallback_input_tokens(123);
        let mut out = translator.push_bytes(&upstream(&[parts(json!([{ "text": "12345678" }]))]));
        translator.finish(&mut out);
        assert_eq!(
            message_delta(&out)["usage"],
            json!({ "input_tokens": 123, "output_tokens": 2 })
        );
    }

    #[test]
    fn finish_reasons_map_to_anthropic_stop_reasons() {
        for (reason, expected) in [
            ("STOP", "end_turn"),
            ("MAX_TOKENS", "max_tokens"),
            ("SAFETY", "refusal"),
            ("PROHIBITED_CONTENT", "refusal"),
            ("BLOCKLIST", "refusal"),
            ("SPII", "refusal"),
            ("RECITATION", "end_turn"),
            ("OTHER", "end_turn"),
        ] {
            let sse = translate(&upstream(&[finish_with(reason)]));
            assert_eq!(
                message_delta(&sse)["delta"]["stop_reason"],
                expected,
                "{reason}"
            );
        }
        let blocked = translate(&upstream(&[
            json!({ "promptFeedback": { "blockReason": "OTHER" } }),
        ]));
        assert_eq!(message_delta(&blocked)["delta"]["stop_reason"], "refusal");
    }

    #[test]
    fn bytes_split_anywhere_reassemble_including_inside_utf8() {
        let input = upstream(&[
            parts(json!([{ "text": "héllo ✓ wörld" }])),
            parts(json!([{ "thoughtSignature": "S", "text": "" }])),
            finish_with("STOP"),
        ]);
        let whole = translate(&input);
        let mut translator = StreamTranslator::new("msg_1", "gemini-3.5-flash-lite");
        let mut split = Vec::new();
        for byte in &input {
            split.extend(translator.push_bytes(std::slice::from_ref(byte)));
        }
        translator.finish(&mut split);
        assert_eq!(
            String::from_utf8(split).unwrap(),
            String::from_utf8(whole.clone()).unwrap()
        );
        assert_eq!(blocks(&whole)[0].1, "héllo ✓ wörld");
    }

    #[test]
    fn garbage_and_truncated_input_still_yield_a_valid_message() {
        let mut input = b"data: not json\n\n: comment\n\nevent: ping\n\n\n".to_vec();
        input.extend(upstream(&[json!({}), parts(json!([{ "text": "kept" }]))]));
        input
            .extend(br#"data: {"response": {"candidates": [{"content": {"parts": [{"text": "lost"#);
        let sse = translate(&input);
        let names: Vec<String> = events(&sse).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names.first().map(String::as_str), Some("message_start"));
        assert_eq!(names.last().map(String::as_str), Some("message_stop"));
        assert_eq!(blocks(&sse), [("text".into(), "kept".into(), None)]);

        let unterminated =
            br#"data: {"response": {"candidates": [{"content": {"parts": [{"text": "tail"}]}}]}}"#;
        assert_eq!(
            blocks(&translate(unterminated)),
            [("text".into(), "tail".into(), None)]
        );
    }

    #[test]
    fn finish_is_idempotent_and_an_empty_stream_is_still_a_message() {
        let mut translator = StreamTranslator::new("msg_7", "gemini-3.5-flash-lite");
        let mut out = translator.push_bytes(b"");
        translator.finish(&mut out);
        let before = out.len();
        translator.finish(&mut out);
        assert_eq!(out.len(), before, "second finish must emit nothing");
        assert!(translator.is_finished());
        let names: Vec<String> = events(&out).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["message_start", "message_delta", "message_stop"]);
    }

    /// Seen live: a turn now and then ends with only a closing signature.
    #[test]
    fn a_reply_that_never_answers_is_held_and_reported_empty() {
        let mut translator = StreamTranslator::new("msg_e", "gemini-3.5-flash-lite");
        let mut out = translator.push_bytes(&upstream(&[
            parts(json!([{ "thought": true, "text": "" }])),
            parts(json!([{ "thoughtSignature": "S", "text": "" }])),
            finish_with("STOP"),
        ]));
        translator.finish(&mut out);
        assert!(translator.is_empty_reply());
        assert_eq!(
            blocks(&out).len(),
            1,
            "a caller that still finishes gets a whole message"
        );

        for whole in [
            vec![finish_with("MAX_TOKENS")],
            vec![json!({ "promptFeedback": { "blockReason": "OTHER" } })],
            vec![
                parts(json!([{ "thoughtSignature": "S",
                               "functionCall": { "name": "Bash", "args": {}, "id": "c" } }])),
                finish_with("STOP"),
            ],
            vec![
                parts(json!([{ "thought": true, "text": "plan" }])),
                finish_with("STOP"),
            ],
        ] {
            let mut translator = StreamTranslator::new("msg_w", "gemini-3.5-flash-lite");
            let mut out = translator.push_bytes(&upstream(&whole));
            translator.finish(&mut out);
            assert!(!translator.is_empty_reply(), "{whole:?}");
            assert!(!out.is_empty(), "{whole:?}");
        }
    }

    #[test]
    fn held_events_are_released_in_front_of_the_first_answer() {
        let mut translator = StreamTranslator::new("msg_h", "gemini-3.5-flash-lite");
        assert!(
            translator
                .push_bytes(&upstream(&[parts(
                    json!([{ "thoughtSignature": "S", "text": "" }])
                )]))
                .is_empty()
        );
        let mut out = translator.push_bytes(&upstream(&[
            parts(json!([{ "text": "hi" }])),
            finish_with("STOP"),
        ]));
        translator.finish(&mut out);
        assert_eq!(
            events(&out).first().map(|(name, _)| name.as_str()),
            Some("message_start")
        );
        assert_eq!(
            blocks(&out),
            [
                (
                    "thinking".into(),
                    String::new(),
                    Some(carry(SignedPart::Text, "S"))
                ),
                ("text".into(), "hi".into(), None),
            ]
        );
    }
}
