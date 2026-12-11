//! Model events -> Anthropic SSE. Thinking is proxy-signed (the cursor marker), so the
//! Anthropic passthrough drops it and it never becomes visible text.

use serde_json::{Value, json};

use super::response::CursorStreamEvent;
use crate::providers::translate_shared::ProxyReasoning;

#[derive(Clone, Copy, PartialEq)]
enum Open {
    None,
    Thinking(usize),
    Text(usize),
}

struct Framer<'a> {
    out: Vec<u8>,
    message_id: &'a str,
    next_index: usize,
    open: Open,
}

impl Framer<'_> {
    fn emit(&mut self, event: &str, data: Value) {
        self.out
            .extend_from_slice(format!("event: {event}\ndata: {data}\n\n").as_bytes());
    }

    fn close(&mut self) {
        let index = match self.open {
            Open::None => return,
            Open::Thinking(index) => {
                let signature = ProxyReasoning::CursorCli.sign(self.message_id, index);
                self.emit(
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": index,
                           "delta": {"type": "signature_delta", "signature": signature}}),
                );
                index
            }
            Open::Text(index) => index,
        };
        self.emit(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        );
        self.open = Open::None;
    }

    fn start(&mut self, block: Value) -> usize {
        self.close();
        let index = self.next_index;
        self.next_index += 1;
        self.emit(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": block}),
        );
        index
    }

    fn delta(&mut self, thinking: bool, text: &str) {
        let index = match self.open {
            Open::Thinking(index) if thinking => index,
            Open::Text(index) if !thinking => index,
            _ if thinking => {
                let index = self.start(json!({"type": "thinking", "thinking": ""}));
                self.open = Open::Thinking(index);
                index
            }
            _ => {
                let index = self.start(json!({"type": "text", "text": ""}));
                self.open = Open::Text(index);
                index
            }
        };
        let delta = if thinking {
            json!({"type": "thinking_delta", "thinking": text})
        } else {
            json!({"type": "text_delta", "text": text})
        };
        self.emit(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
        );
    }
}

/// The whole reply as one Anthropic SSE message.
pub fn frame_cursor_stream(events: &[CursorStreamEvent], message_id: &str, model: &str) -> Vec<u8> {
    let (input_tokens, output_tokens) = events
        .iter()
        .filter_map(|event| match event {
            CursorStreamEvent::Usage {
                input_tokens,
                output_tokens,
            } => Some((*input_tokens, *output_tokens)),
            _ => None,
        })
        .next_back()
        .unwrap_or_default();
    let mut framer = Framer {
        out: Vec::new(),
        message_id,
        next_index: 0,
        open: Open::None,
    };
    framer.emit(
        "message_start",
        json!({"type": "message_start", "message": {
            "id": message_id, "type": "message", "role": "assistant", "content": [],
            "model": model, "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": input_tokens, "output_tokens": 0}
        }}),
    );
    let mut tool_use = false;
    for event in events {
        match event {
            CursorStreamEvent::ThinkingDelta { text } => framer.delta(true, text),
            CursorStreamEvent::TextDelta { text } => framer.delta(false, text),
            CursorStreamEvent::ToolUse { id, name, input } => {
                tool_use = true;
                let index =
                    framer.start(json!({"type": "tool_use", "id": id, "name": name, "input": {}}));
                framer.emit(
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": index,
                           "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
                );
                framer.emit(
                    "content_block_stop",
                    json!({"type": "content_block_stop", "index": index}),
                );
            }
            CursorStreamEvent::Usage { .. } => {}
        }
    }
    framer.close();
    framer.emit(
        "message_delta",
        json!({"type": "message_delta",
               "delta": {"stop_reason": if tool_use { "tool_use" } else { "end_turn" }, "stop_sequence": null},
               "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens}}),
    );
    framer.emit("message_stop", json!({"type": "message_stop"}));
    framer.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events_of(sse: &[u8]) -> Vec<Value> {
        String::from_utf8_lossy(sse)
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    #[test]
    fn thinking_is_signed_text_and_tool_use_follow_and_the_turn_stops_for_tools() {
        let sse = frame_cursor_stream(
            &[
                CursorStreamEvent::ThinkingDelta { text: "hm".into() },
                CursorStreamEvent::TextDelta {
                    text: "Let me".into(),
                },
                CursorStreamEvent::TextDelta {
                    text: " read.".into(),
                },
                CursorStreamEvent::ToolUse {
                    id: "c1".into(),
                    name: "Read".into(),
                    input: json!({"file_path": "/x"}),
                },
                CursorStreamEvent::Usage {
                    input_tokens: 30,
                    output_tokens: 7,
                },
            ],
            "msg_1",
            "cursor:composer-2.5",
        );
        let message = crate::anthropic::accumulate_response(&sse, "msg_1", "m").unwrap();
        assert_eq!(message["content"][0]["type"], "thinking");
        assert!(ProxyReasoning::CursorCli.wrote(message["content"][0]["signature"].as_str()));
        assert_eq!(message["content"][1]["text"], "Let me read.");
        assert_eq!(message["content"][2]["input"], json!({"file_path": "/x"}));
        assert_eq!(message["stop_reason"], "tool_use");
        assert_eq!(message["usage"]["output_tokens"], 7);
        let events = events_of(&sse);
        assert_eq!(events[0]["message"]["usage"]["input_tokens"], 30);
        assert_eq!(events.last().unwrap()["type"], "message_stop");
    }

    #[test]
    fn a_text_reply_ends_the_turn() {
        let sse = frame_cursor_stream(
            &[CursorStreamEvent::TextDelta { text: "hi".into() }],
            "msg_1",
            "m",
        );
        let message = crate::anthropic::accumulate_response(&sse, "msg_1", "m").unwrap();
        assert_eq!(message["stop_reason"], "end_turn");
        assert_eq!(message["content"], json!([{"type": "text", "text": "hi"}]));
    }
}
