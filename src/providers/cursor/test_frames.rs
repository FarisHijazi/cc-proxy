use super::connect::encode_connect_frame;

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
    out
}

fn bytes_field(field: u64, value: &[u8]) -> Vec<u8> {
    let mut out = varint((field << 3) | 2);
    out.extend(varint(value.len() as u64));
    out.extend(value);
    out
}

fn varint_field(field: u64, value: u64) -> Vec<u8> {
    let mut out = varint(field << 3);
    out.extend(varint(value));
    out
}

fn interaction_frame(update_field: u64, payload: &[u8]) -> Vec<u8> {
    let update = bytes_field(update_field, payload);
    encode_connect_frame(bytes_field(1, &update), 0).to_vec()
}

pub(crate) fn text_frame(text: &str) -> Vec<u8> {
    interaction_frame(1, &bytes_field(1, text.as_bytes()))
}

pub(crate) fn thinking_frame(text: &str) -> Vec<u8> {
    interaction_frame(4, &bytes_field(1, text.as_bytes()))
}

pub(crate) fn usage_frame(input: u64, output: u64) -> Vec<u8> {
    usage_frame_full(input, output, 0, 0)
}

pub(crate) fn usage_frame_full(
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> Vec<u8> {
    let mut usage = varint_field(1, input);
    usage.extend(varint_field(2, output));
    usage.extend(varint_field(3, cache_read));
    usage.extend(varint_field(4, cache_write));
    interaction_frame(14, &usage)
}

pub(crate) fn end_frame() -> Vec<u8> {
    encode_connect_frame(b"", 2).to_vec()
}

/// Shape captured from Cursor on 2026-12-08: composer's native call as an
/// `interaction_update.tool_call_started` (field 2): call id in field 1, then a
/// `ToolCall` whose one variant (shell=1, read=8, edit=12) wraps its args in field 1.
pub(crate) fn tool_call_started_frame(call_id: &str, variant: u64, args: &[u8]) -> Vec<u8> {
    let mut tool_call = bytes_field(variant, &bytes_field(1, args));
    tool_call.extend(bytes_field(57, call_id.as_bytes()));
    let mut started = bytes_field(1, call_id.as_bytes());
    started.extend(bytes_field(2, &tool_call));
    started.extend(bytes_field(3, b"model-call-0"));
    interaction_frame(2, &started)
}

pub(crate) fn shell_tool_call_started_frame(call_id: &str, command: &str) -> Vec<u8> {
    let mut args = bytes_field(1, command.as_bytes());
    args.extend(varint_field(3, 30_000));
    args.extend(bytes_field(4, call_id.as_bytes()));
    tool_call_started_frame(call_id, 1, &args)
}

pub(crate) fn read_tool_call_started_frame(call_id: &str, path: &str) -> Vec<u8> {
    tool_call_started_frame(call_id, 8, &bytes_field(1, path.as_bytes()))
}

pub(crate) fn edit_tool_call_started_frame(call_id: &str, path: &str, content: &str) -> Vec<u8> {
    let mut args = bytes_field(1, path.as_bytes());
    args.extend(bytes_field(6, content.as_bytes()));
    tool_call_started_frame(call_id, 12, &args)
}
