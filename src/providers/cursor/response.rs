//! `RunInferenceServerMessage` frames -> model events.
//!
//! Each `invocation_response` (3) carries an `InferenceStreamResponse`: text (1), tool call
//! parts (2), usage (3), an error (8) and thinking (9). `invocation_end` (4) closes the
//! invocation, possibly with an error, and an END frame closes the stream.

use super::connect::{
    ConnectEndError, ConnectFrameDecoder, FLAG_END, FLAG_GZIP, decode_gzip_frame,
    parse_connect_error,
};
use super::proto::{fields, message, number, text};
use super::request::client_call_id;

#[derive(Debug, Clone, PartialEq)]
pub enum CursorStreamEvent {
    ThinkingDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
}

#[derive(Debug, Clone)]
pub enum CursorDecodeError {
    ConnectEnd(ConnectEndError),
    Decode(String),
}

impl CursorDecodeError {
    pub fn status(&self) -> u16 {
        match self {
            CursorDecodeError::ConnectEnd(err) => err.status,
            CursorDecodeError::Decode(_) => 502,
        }
    }

    fn upstream(code: impl Into<String>, message: impl Into<String>) -> Self {
        let message = message.into();
        Self::ConnectEnd(ConnectEndError {
            code: code.into(),
            detail: message.clone(),
            message,
            status: 502,
        })
    }
}

impl std::fmt::Display for CursorDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CursorDecodeError::ConnectEnd(err) => write!(f, "{err}"),
            CursorDecodeError::Decode(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for CursorDecodeError {}

/// Whether `body` already holds the END frame that closes the stream.
pub fn has_end_frame(body: &[u8]) -> bool {
    ConnectFrameDecoder::new()
        .push(body)
        .is_ok_and(|frames| frames.iter().any(|frame| frame.flags & FLAG_END != 0))
}

/// The model's reply. A stream without an END frame, an upstream error, or a reply with no
/// text, thinking or tool call is an error, never an empty turn.
pub fn decode_upstream_response(body: &[u8]) -> Result<Vec<CursorStreamEvent>, CursorDecodeError> {
    let frames = ConnectFrameDecoder::new()
        .push(body)
        .map_err(|error| CursorDecodeError::Decode(format!("Cursor frame decode: {error}")))?;
    let mut events = Vec::new();
    let mut ended = false;
    for frame in frames {
        if frame.flags & FLAG_END != 0 {
            if let Some(error) = parse_connect_error(&frame.payload) {
                return Err(CursorDecodeError::ConnectEnd(error));
            }
            ended = true;
            break;
        }
        let payload = if frame.flags & FLAG_GZIP != 0 {
            decode_gzip_frame(&frame.payload)
                .map_err(|error| CursorDecodeError::Decode(format!("gzip decompress: {error}")))?
        } else {
            frame.payload.to_vec()
        };
        if let Some(end) = message(&payload, 4)
            && let Some(error) = message(end, 2)
        {
            return Err(CursorDecodeError::upstream(
                number(error, 1).unwrap_or_default().to_string(),
                text(error, 2).unwrap_or("Cursor ended the invocation with an error"),
            ));
        }
        if let Some(response) = message(&payload, 3).and_then(|invocation| message(invocation, 2)) {
            push_response(response, &mut events)?;
        }
    }
    if !ended {
        return Err(CursorDecodeError::Decode(
            "Cursor's stream ended without its END frame".into(),
        ));
    }
    drop_follow_ups(&mut events);
    if !events
        .iter()
        .any(|event| !matches!(event, CursorStreamEvent::Usage { .. }))
    {
        return Err(CursorDecodeError::Decode(
            "Cursor ended the turn with no text, thinking or tool call".into(),
        ));
    }
    Ok(events)
}

fn push_response(
    response: &[u8],
    events: &mut Vec<CursorStreamEvent>,
) -> Result<(), CursorDecodeError> {
    for field in fields(response).filter(|field| field.delimited) {
        let part = field.data;
        match field.number {
            1 => {
                if let Some(delta) = text(part, 1).filter(|delta| !delta.is_empty()) {
                    events.push(CursorStreamEvent::TextDelta {
                        text: delta.to_string(),
                    });
                }
            }
            9 => {
                if let Some(delta) = text(part, 1).filter(|delta| !delta.is_empty()) {
                    events.push(CursorStreamEvent::ThinkingDelta {
                        text: delta.to_string(),
                    });
                }
            }
            // Partial parts repeat the call; only the complete one (4 is_complete) counts.
            2 if number(part, 4) == Some(1) => {
                let id = text(part, 1).unwrap_or_default();
                let args = text(part, 3).unwrap_or("{}");
                let input = serde_json::from_str(if args.trim().is_empty() { "{}" } else { args })
                    .map_err(|error| {
                        CursorDecodeError::Decode(format!(
                            "Cursor tool call {id} has arguments that are not JSON: {error}"
                        ))
                    })?;
                events.push(CursorStreamEvent::ToolUse {
                    id: client_call_id(id),
                    name: text(part, 2).unwrap_or_default().to_string(),
                    input,
                });
            }
            3 => events.push(CursorStreamEvent::Usage {
                input_tokens: number(part, 1).unwrap_or_default(),
                output_tokens: number(part, 2).unwrap_or_default(),
            }),
            8 => {
                return Err(CursorDecodeError::upstream(
                    text(part, 2).unwrap_or("stream_error"),
                    text(part, 1).unwrap_or("Cursor reported a stream error"),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

static FOLLOW_UPS: once_cell::sync::Lazy<regex_lite::Regex> = once_cell::sync::Lazy::new(|| {
    regex_lite::Regex::new(
        r"\s*\n\s*\n(?:\*\*)?Follow-ups?:[^\n]*(?:\n\s*(?:\d+[.)]|[-*•])[^\n]*)*\s*$",
    )
    .expect("follow-ups regex")
});

/// Cursor's models were trained to close with a "Follow-ups:" line of next steps for its
/// own UI; it arrives as ordinary text deltas, so the trailing block is cut from the text.
fn drop_follow_ups(events: &mut Vec<CursorStreamEvent>) {
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            CursorStreamEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let Some(found) = FOLLOW_UPS.find(&text) else {
        return;
    };
    let mut keep = found.start();
    events.retain_mut(|event| {
        let CursorStreamEvent::TextDelta { text } = event else {
            return true;
        };
        let len = text.len();
        text.truncate(keep.min(len));
        keep = keep.saturating_sub(len);
        !text.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::cursor::test_frames::*;
    use serde_json::json;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/cursor/{name}.bin",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn live_parallel_tool_calls_come_back_structured_once_each() {
        for name in ["composer_tool", "grok_tool"] {
            let events = decode_upstream_response(&fixture(name)).unwrap();
            let calls: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    CursorStreamEvent::ToolUse { id, name, input } => Some((id, name, input)),
                    _ => None,
                })
                .collect();
            assert_eq!(calls.len(), 2, "{name}");
            assert_eq!(calls[0].1, "get_weather");
            assert_eq!(calls[0].2, &json!({"city": "Paris"}));
            assert_eq!(calls[1].2, &json!({"city": "Rome"}));
            assert!(calls[0].0.starts_with("toolu_ccur_"), "{name}");
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, CursorStreamEvent::ThinkingDelta { .. })),
                "{name}"
            );
        }
    }

    #[test]
    fn live_text_reply_has_text_thinking_and_usage() {
        let events = decode_upstream_response(&fixture("composer_text")).unwrap();
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                CursorStreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello to you.");
        assert!(events.contains(&CursorStreamEvent::Usage {
            input_tokens: 185,
            output_tokens: 135
        }));
    }

    #[test]
    fn a_stream_without_end_is_an_error() {
        let mut body = fixture("composer_text");
        body.truncate(body.len() - 7);
        let error = decode_upstream_response(&body).unwrap_err();
        assert!(error.to_string().contains("END"), "{error}");
    }

    #[test]
    fn usage_only_is_an_error_not_an_empty_turn() {
        let body = [usage_frame(10, 0), end_frame()].concat();
        assert!(decode_upstream_response(&body).is_err());
    }

    #[test]
    fn usage_limit_is_a_rate_limit() {
        let body = [error_end_frame(
            "resource_exhausted",
            "ERROR_RATE_LIMITED_CHANGEABLE",
        )]
        .concat();
        assert_eq!(decode_upstream_response(&body).unwrap_err().status(), 429);
    }

    #[test]
    fn invocation_and_stream_errors_are_errors() {
        assert!(
            decode_upstream_response(&[invocation_error_frame(3, "boom"), end_frame()].concat())
                .unwrap_err()
                .to_string()
                .contains("boom")
        );
    }

    #[test]
    fn follow_ups_tail_is_cut() {
        let body = [
            text_frame("Done."),
            text_frame("\n\nFollow-ups:\n1. more"),
            end_frame(),
        ]
        .concat();
        assert_eq!(
            decode_upstream_response(&body).unwrap(),
            vec![CursorStreamEvent::TextDelta {
                text: "Done.".into()
            }]
        );
    }
}
