//! Hand-rolled protobuf wire helpers for the few `aiserver.v1` messages RunInference uses.
//! Field numbers come from the descriptors in the Grok Build CLI's agent host bundle.

use serde_json::Value;

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub fn bytes_field(field: u64, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 6);
    varint((field << 3) | 2, &mut out);
    varint(value.len() as u64, &mut out);
    out.extend_from_slice(value);
    out
}

pub fn string_field(field: u64, value: &str) -> Vec<u8> {
    bytes_field(field, value.as_bytes())
}

pub fn varint_field(field: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(field << 3, &mut out);
    varint(value, &mut out);
    out
}

/// `google.protobuf.Value`.
pub fn value(json: &Value) -> Vec<u8> {
    match json {
        Value::Null => varint_field(1, 0),
        Value::Number(number) => {
            let mut out = Vec::new();
            varint((2 << 3) | 1, &mut out);
            out.extend_from_slice(&number.as_f64().unwrap_or_default().to_le_bytes());
            out
        }
        Value::String(text) => string_field(3, text),
        Value::Bool(flag) => varint_field(4, u64::from(*flag)),
        Value::Object(_) => bytes_field(5, &structure(json)),
        Value::Array(items) => bytes_field(
            6,
            &items
                .iter()
                .flat_map(|item| bytes_field(1, &value(item)))
                .collect::<Vec<_>>(),
        ),
    }
}

/// `google.protobuf.Struct`; anything but an object is an empty struct.
pub fn structure(json: &Value) -> Vec<u8> {
    json.as_object()
        .into_iter()
        .flatten()
        .flat_map(|(key, item)| {
            let mut entry = string_field(1, key);
            entry.extend(bytes_field(2, &value(item)));
            bytes_field(1, &entry)
        })
        .collect()
}

pub struct Field<'a> {
    pub number: u64,
    /// The payload of a length-delimited field; empty otherwise.
    pub data: &'a [u8],
    /// The value of a varint field; 0 otherwise.
    pub value: u64,
    pub delimited: bool,
}

fn read_varint(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    for (index, byte) in bytes.iter().copied().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((value, &bytes[index + 1..]));
        }
    }
    None
}

/// The fields of one message; stops at the first malformed one.
pub fn fields(mut bytes: &[u8]) -> impl Iterator<Item = Field<'_>> {
    std::iter::from_fn(move || {
        let (tag, rest) = read_varint(bytes)?;
        let number = tag >> 3;
        let (field, rest) = match tag & 7 {
            0 => {
                let (value, rest) = read_varint(rest)?;
                (
                    Field {
                        number,
                        data: &[],
                        value,
                        delimited: false,
                    },
                    rest,
                )
            }
            1 => (empty(number), rest.get(8..)?),
            2 => {
                let (length, rest) = read_varint(rest)?;
                let length = usize::try_from(length).ok()?;
                (
                    Field {
                        number,
                        data: rest.get(..length)?,
                        value: 0,
                        delimited: true,
                    },
                    &rest[length..],
                )
            }
            5 => (empty(number), rest.get(4..)?),
            _ => return None,
        };
        bytes = rest;
        Some(field)
    })
}

fn empty(number: u64) -> Field<'static> {
    Field {
        number,
        data: &[],
        value: 0,
        delimited: false,
    }
}

pub fn message(bytes: &[u8], number: u64) -> Option<&[u8]> {
    fields(bytes)
        .find(|field| field.number == number && field.delimited)
        .map(|field| field.data)
}

pub fn text(bytes: &[u8], number: u64) -> Option<&str> {
    std::str::from_utf8(message(bytes, number)?).ok()
}

pub fn number(bytes: &[u8], number: u64) -> Option<u64> {
    fields(bytes)
        .find(|field| field.number == number && !field.delimited)
        .map(|field| field.value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn struct_encoding_matches_the_reference_client_byte_for_byte() {
        // replay.py's struct_({"city": "Paris"}) and value("ok").
        assert_eq!(
            structure(&json!({"city": "Paris"})),
            b"\n\x0f\n\x04city\x12\x07\x1a\x05Paris"
        );
        assert_eq!(value(&json!("ok")), b"\x1a\x02ok");
        assert_eq!(value(&json!(true)), b"\x20\x01");
    }

    #[test]
    fn fields_read_back_what_was_written() {
        let mut bytes = string_field(1, "id");
        bytes.extend(varint_field(4, 300));
        bytes.extend(bytes_field(2, &string_field(1, "inner")));
        assert_eq!(text(&bytes, 1), Some("id"));
        assert_eq!(number(&bytes, 4), Some(300));
        assert_eq!(text(message(&bytes, 2).unwrap(), 1), Some("inner"));
        assert_eq!(message(&bytes, 9), None);
    }
}
