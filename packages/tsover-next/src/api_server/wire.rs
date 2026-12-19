//! Framing for the two protocols of `tsc --api`, kept at the byte level so that
//! messages tsover does not need to look into are forwarded untouched.
//!
//! * The asynchronous API speaks JSON-RPC 2.0 with `Content-Length` headers.
//! * The synchronous API exchanges MessagePack arrays of three elements,
//!   `[type, method, payload]`, where `method` and `payload` are binary
//!   strings and the payload is JSON, or a raw encoded source file.

use std::io::{self, BufRead, Read, Write};

// --- Content-Length framing ---------------------------------------------------

/// Reads the body of one framed message. `Ok(None)` is a clean end of
/// stream, between messages. Like the stock server, an unreadable
/// `Content-Length` and a stream that ends inside a message are errors.
pub fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut in_headers = false;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            if in_headers {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the input ended inside a message header",
                ));
            }
            return Ok(None);
        }
        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        in_headers = true;
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let length = value
                    .trim()
                    .parse()
                    .map_err(|_| invalid(format!("invalid Content-Length: {:?}", value.trim())))?;
                content_length = Some(length);
            }
        }
    }
    let length = content_length
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

pub fn write_frame(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body)?;
    writer.flush()
}

// --- MessagePack tuples -------------------------------------------------------

pub const MSG_REQUEST: u8 = 1;
pub const MSG_CALL_RESPONSE: u8 = 2;
pub const MSG_CALL_ERROR: u8 = 3;
pub const MSG_RESPONSE: u8 = 4;
pub const MSG_ERROR: u8 = 5;
pub const MSG_CALL: u8 = 6;

/// One `[type, method, payload]` message of the synchronous protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tuple {
    pub kind: u8,
    pub method: String,
    pub payload: Vec<u8>,
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_byte(reader: &mut impl Read) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn read_bin(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let marker = read_byte(reader)?;
    let size = match marker {
        0xc4 => usize::from(read_byte(reader)?),
        0xc5 => {
            let mut bytes = [0u8; 2];
            reader.read_exact(&mut bytes)?;
            usize::from(u16::from_be_bytes(bytes))
        }
        0xc6 => {
            let mut bytes = [0u8; 4];
            reader.read_exact(&mut bytes)?;
            u32::from_be_bytes(bytes) as usize
        }
        other => {
            return Err(invalid(format!(
                "expected MessagePack binary data, got 0x{other:02x}"
            )))
        }
    };
    let mut data = vec![0u8; size];
    reader.read_exact(&mut data)?;
    Ok(data)
}

/// Reads one tuple. `Ok(None)` is a clean end of stream.
pub fn read_tuple(reader: &mut impl Read) -> io::Result<Option<Tuple>> {
    let mut first = [0u8; 1];
    match reader.read(&mut first)? {
        0 => return Ok(None),
        _ if first[0] != 0x93 => {
            return Err(invalid(format!(
                "expected a three-element MessagePack array, got 0x{:02x}",
                first[0]
            )))
        }
        _ => {}
    }
    let kind = match read_byte(reader)? {
        value @ 0..=0x7f => value,
        0xcc => read_byte(reader)?,
        other => {
            return Err(invalid(format!(
                "unexpected message type marker 0x{other:02x}"
            )))
        }
    };
    let method = String::from_utf8(read_bin(reader)?)
        .map_err(|_| invalid("method name is not UTF-8".to_string()))?;
    let payload = read_bin(reader)?;
    Ok(Some(Tuple {
        kind,
        method,
        payload,
    }))
}

fn push_bin(buffer: &mut Vec<u8>, data: &[u8]) {
    let length = data.len();
    if length < 256 {
        buffer.push(0xc4);
        buffer.push(length as u8);
    } else if length < 1 << 16 {
        buffer.push(0xc5);
        buffer.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        buffer.push(0xc6);
        buffer.extend_from_slice(&(length as u32).to_be_bytes());
    }
    buffer.extend_from_slice(data);
}

pub fn write_tuple(
    writer: &mut impl Write,
    kind: u8,
    method: &str,
    payload: &[u8],
) -> io::Result<()> {
    let mut buffer = Vec::with_capacity(payload.len() + method.len() + 12);
    buffer.push(0x93);
    buffer.push(kind);
    push_bin(&mut buffer, method.as_bytes());
    push_bin(&mut buffer, payload);
    writer.write_all(&buffer)?;
    writer.flush()
}

// --- A shallow look at JSON-RPC messages --------------------------------------

/// What a JSON-RPC message is, read from its top-level keys only, so large
/// responses that only pass through are never parsed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Envelope {
    /// The raw JSON text of `id`, if present.
    pub id: Option<String>,
    pub has_method: bool,
}

fn skip_whitespace(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && matches!(bytes[at], b' ' | b'\t' | b'\r' | b'\n') {
        at += 1;
    }
    at
}

fn skip_string(bytes: &[u8], mut at: usize) -> Option<usize> {
    // `at` points at the opening quote.
    at += 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return Some(at + 1),
            _ => at += 1,
        }
    }
    None
}

fn skip_value(bytes: &[u8], at: usize) -> Option<usize> {
    let at = skip_whitespace(bytes, at);
    match *bytes.get(at)? {
        b'"' => skip_string(bytes, at),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut index = at;
            while index < bytes.len() {
                match bytes[index] {
                    b'"' => {
                        index = skip_string(bytes, index)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(index + 1);
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            None
        }
        _ => {
            let mut index = at;
            while index < bytes.len() && !matches!(bytes[index], b',' | b'}' | b']') {
                index += 1;
            }
            Some(index)
        }
    }
}

/// Reads the `id` and the presence of `method` from a JSON-RPC message
/// without decoding anything else. Returns `None` for malformed input.
pub fn envelope(bytes: &[u8]) -> Option<Envelope> {
    let mut at = skip_whitespace(bytes, 0);
    if bytes.get(at) != Some(&b'{') {
        return None;
    }
    at += 1;
    let mut result = Envelope::default();
    loop {
        at = skip_whitespace(bytes, at);
        match bytes.get(at)? {
            b'}' => return Some(result),
            b',' => {
                at += 1;
                continue;
            }
            b'"' => {}
            _ => return None,
        }
        let key_end = skip_string(bytes, at)?;
        let raw_key = &bytes[at + 1..key_end - 1];
        // An escaped key (`"m\u0065thod"`) is the same key to the server.
        let decoded;
        let key = if raw_key.contains(&b'\\') {
            decoded = serde_json::from_slice::<String>(&bytes[at..key_end]).ok()?;
            decoded.as_bytes()
        } else {
            raw_key
        };
        at = skip_whitespace(bytes, key_end);
        if bytes.get(at) != Some(&b':') {
            return None;
        }
        let value_start = skip_whitespace(bytes, at + 1);
        let value_end = skip_value(bytes, value_start)?;
        match key {
            b"id" => {
                result.id = Some(
                    String::from_utf8_lossy(&bytes[value_start..value_end])
                        .trim()
                        .to_string(),
                )
            }
            b"method" => result.has_method = true,
            _ => {}
        }
        at = value_end;
    }
}

// --- Base64 -----------------------------------------------------------------

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let value = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(ALPHABET[((value >> (18 - 6 * index)) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut lookup = [255u8; 256];
    for (index, &character) in ALPHABET.iter().enumerate() {
        lookup[character as usize] = index as u8;
    }
    let bytes: Vec<u8> = text
        .bytes()
        .filter(|byte| !matches!(byte, b'\r' | b'\n'))
        .collect();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut value = 0u32;
        let mut count = 0;
        for &byte in chunk {
            if byte == b'=' {
                break;
            }
            let digit = lookup[byte as usize];
            if digit == 255 {
                return None;
            }
            value = (value << 6) | u32::from(digit);
            count += 1;
        }
        value <<= 6 * (4 - count);
        let produced = match count {
            4 => 3,
            3 => 2,
            2 => 1,
            0 => 0,
            _ => return None,
        };
        for index in 0..produced {
            out.push((value >> (16 - 8 * index)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuples_round_trip_at_every_length_class() {
        for size in [0usize, 5, 300, 70_000] {
            let payload = vec![b'x'; size];
            let mut buffer = Vec::new();
            write_tuple(&mut buffer, MSG_REQUEST, "getSourceFile", &payload).unwrap();
            let mut reader = buffer.as_slice();
            let tuple = read_tuple(&mut reader).unwrap().unwrap();
            assert_eq!(tuple.kind, MSG_REQUEST);
            assert_eq!(tuple.method, "getSourceFile");
            assert_eq!(tuple.payload, payload);
            assert!(read_tuple(&mut reader).unwrap().is_none());
        }
    }

    #[test]
    fn envelopes_read_only_the_top_level() {
        let message =
            br#"{"jsonrpc":"2.0","id":"tsover-3","result":{"method":"x","id":5,"s":"}\"{"}}"#;
        assert_eq!(
            envelope(message),
            Some(Envelope {
                id: Some("\"tsover-3\"".to_string()),
                has_method: false
            })
        );
        let request = br#"{ "jsonrpc": "2.0", "id": 7, "method": "readFile", "params": "/a.ts" }"#;
        assert_eq!(
            envelope(request),
            Some(Envelope {
                id: Some("7".to_string()),
                has_method: true
            })
        );
        let escaped = br#"{"\u0069d":8,"m\u0065thod":"getSourceFile"}"#;
        assert_eq!(
            envelope(escaped),
            Some(Envelope {
                id: Some("8".to_string()),
                has_method: true
            })
        );
    }

    #[test]
    fn frames_end_cleanly_only_between_messages() {
        let read = |input: &[u8]| read_frame(&mut io::BufReader::new(input));
        assert_eq!(
            read(b"Content-Length: 2\r\n\r\n{}").unwrap(),
            Some(b"{}".to_vec())
        );
        assert_eq!(read(b"").unwrap(), None);
        for input in [
            &b"Content-Length: abc\r\n\r\n{}"[..],
            b"Content-Length: 9\r\n\r\n{}",
            b"Content-Length: 2\r\n",
        ] {
            assert!(read(input).is_err(), "{}", String::from_utf8_lossy(input));
        }
    }

    #[test]
    fn base64_round_trips() {
        for text in [
            "",
            "f",
            "fo",
            "foo",
            "foob",
            "fooba",
            "foobar",
            "\u{1f600}é",
        ] {
            let encoded = base64_encode(text.as_bytes());
            assert_eq!(base64_decode(&encoded).unwrap(), text.as_bytes());
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }
}
