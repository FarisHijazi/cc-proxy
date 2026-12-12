//! `RunInferenceServerMessage` frames for tests, shaped like the live captures in
//! `tests/fixtures/cursor/`.

use super::connect::{FLAG_END, FLAG_GZIP, encode_connect_frame};
use super::proto::{bytes_field, string_field, varint_field};

fn response_frame(part_field: u64, part: &[u8]) -> Vec<u8> {
    let mut invocation = string_field(1, "invocation-1");
    invocation.extend(bytes_field(2, &bytes_field(part_field, part)));
    encode_connect_frame(bytes_field(3, &invocation), 0).to_vec()
}

pub(crate) fn text_frame(text: &str) -> Vec<u8> {
    response_frame(1, &string_field(1, text))
}

pub(crate) fn usage_frame(input: u64, output: u64) -> Vec<u8> {
    let mut usage = varint_field(1, input);
    usage.extend(varint_field(2, output));
    response_frame(3, &usage)
}

pub(crate) fn invocation_error_frame(code: u64, message: &str) -> Vec<u8> {
    let mut error = varint_field(1, code);
    error.extend(string_field(2, message));
    let mut end = string_field(1, "invocation-1");
    end.extend(bytes_field(2, &error));
    encode_connect_frame(bytes_field(4, &end), 0).to_vec()
}

/// A `stream_error` part (8): message (1) and Connect code (2).
pub(crate) fn stream_error_frame(code: &str, message: &str) -> Vec<u8> {
    let mut error = string_field(1, message);
    error.extend(string_field(2, code));
    response_frame(8, &error)
}

pub(crate) fn end_frame() -> Vec<u8> {
    encode_connect_frame(b"{}", FLAG_END).to_vec()
}

pub(crate) fn gzip_end_frame(payload: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(payload).unwrap();
    encode_connect_frame(encoder.finish().unwrap(), FLAG_END | FLAG_GZIP).to_vec()
}

pub(crate) fn error_end_frame(code: &str, message: &str) -> Vec<u8> {
    let body = serde_json::json!({"error": {"code": code, "message": message}});
    encode_connect_frame(body.to_string(), FLAG_END).to_vec()
}
