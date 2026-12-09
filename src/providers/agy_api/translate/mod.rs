//! Anthropic Messages <-> Antigravity `streamGenerateContent` (Gemini contents).
//!
//! The model hands back a `thoughtSignature` that has to return on the part it rode
//! on: a `functionCall` replayed without its own signature is a 400 (measured; the
//! same signature on a neighbouring text or thought part is refused too). It travels
//! in the signature of the `thinking` block the stream emits for it, tagged with the
//! part kind, and the request translator puts it back.

use crate::providers::translate_shared::ProxyReasoning;

pub mod request;
pub mod stream;

/// The kind of upstream part a `thoughtSignature` rode on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignedPart {
    /// The first `functionCall` after the thinking block that carries it.
    FunctionCall,
    /// An empty text part at the thinking block's position.
    Text,
}

impl SignedPart {
    const fn tag(self) -> &'static str {
        match self {
            Self::FunctionCall => "call",
            Self::Text => "text",
        }
    }
}

fn carry(part: SignedPart, thought_signature: &str) -> String {
    format!(
        "{}{}:{thought_signature}",
        ProxyReasoning::AgyApi.prefix(),
        part.tag()
    )
}

fn carried(signature: &str) -> Option<(SignedPart, &str)> {
    let payload = signature.strip_prefix(ProxyReasoning::AgyApi.prefix())?;
    let (tag, thought_signature) = payload.split_once(':')?;
    let part = [SignedPart::FunctionCall, SignedPart::Text]
        .into_iter()
        .find(|part| part.tag() == tag)?;
    (!thought_signature.is_empty()).then_some((part, thought_signature))
}
