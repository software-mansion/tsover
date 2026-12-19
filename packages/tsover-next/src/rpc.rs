//! JSON-RPC 2.0 with `Content-Length` framing, as spoken by both the language
//! server (`tsc --lsp --stdio`) and the compiler API (`tsc --api --async`).
//!
//! [`read_frame`] tells a stream that can no longer be read apart from one
//! message that was bad, so a peer that sends garbage once does not end the
//! session. Nothing a peer sends makes it allocate more than [`MAX_BODY`]
//! bytes for a message, or recurse deeper than [`MAX_DEPTH`] levels.

use std::io::{self, BufRead, Read, Write};

use serde::Deserialize;
use serde_json::Value;

/// The largest message body that is read into memory. Larger ones are
/// skipped without being stored.
pub const MAX_BODY: usize = 256 << 20;
/// The deepest nesting of arrays and objects a message may have. Deeper ones
/// are skipped: handling them would exhaust the stack.
pub const MAX_DEPTH: usize = 10_000;
/// The longest header line that is kept.
const MAX_HEADER_LINE: usize = 8 << 10;

/// What went wrong with one message.
#[derive(Debug)]
pub enum ReadError {
    /// The stream cannot be read any further.
    Io(io::Error),
    /// One message was skipped. The stream is still in step and the next
    /// message can be read.
    Malformed {
        reason: String,
        /// The message's `id`, when it could still be found, so a request can
        /// be answered with an error rather than left hanging.
        id: Option<Value>,
    },
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Io(error) => write!(formatter, "{error}"),
            ReadError::Malformed { reason, .. } => formatter.write_str(reason),
        }
    }
}

fn malformed(reason: impl Into<String>, id: Option<Value>) -> ReadError {
    ReadError::Malformed {
        reason: reason.into(),
        id,
    }
}

/// Reads one framed message. Returns `Ok(None)` on a clean end of stream.
/// Any problem with the message ends the stream; see [`read_frame`] to carry
/// on past bad messages instead.
pub fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    read_frame(reader).map_err(|error| match error {
        ReadError::Io(error) => error,
        ReadError::Malformed { reason, .. } => io::Error::new(io::ErrorKind::InvalidData, reason),
    })
}

/// Reads one header line, without its line break. Overlong lines are cut
/// short. `None` at the end of the stream.
fn read_header_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut seen_any = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(seen_any.then(|| String::from_utf8_lossy(&line).into_owned()));
        }
        seen_any = true;
        let (chunk, done) = match buffer.iter().position(|&byte| byte == b'\n') {
            Some(at) => (&buffer[..at], Some(at + 1)),
            None => (buffer, None),
        };
        let room = MAX_HEADER_LINE.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..chunk.len().min(room)]);
        let consumed = done.unwrap_or(buffer.len());
        reader.consume(consumed);
        if done.is_some() {
            while line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }
    }
}

/// Reads one framed message. `Ok(None)` is a clean end of stream.
pub fn read_frame(reader: &mut impl BufRead) -> Result<Option<Value>, ReadError> {
    read_body(reader)?.map(|body| parse_body(&body)).transpose()
}

/// Reads the body of one message, as [`read_frame`] does, without parsing
/// it: for a reader that parses some messages its own way.
pub fn read_body(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, ReadError> {
    let mut content_length: Option<Result<u64, String>> = None;
    let mut headers = 0usize;
    loop {
        let Some(header) = read_header_line(reader).map_err(ReadError::Io)? else {
            return Ok(None);
        };
        if header.trim().is_empty() {
            if headers > 0 {
                break;
            }
            // Tolerate stray blank lines between messages.
            continue;
        }
        headers += 1;
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    value
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| format!("invalid Content-Length `{}`", value.trim())),
                );
            }
        }
    }
    let length = match content_length {
        Some(Ok(length)) => length,
        Some(Err(reason)) => return Err(malformed(reason, None)),
        None => return Err(malformed("missing Content-Length", None)),
    };
    if length > MAX_BODY as u64 {
        // Skip it without keeping it. A peer that lied about the length
        // takes the rest of the stream with it, which is all that can be done.
        let skipped = io::copy(&mut reader.take(length), &mut io::sink()).map_err(ReadError::Io)?;
        if skipped < length {
            return Ok(None);
        }
        return Err(malformed(
            format!("a message of {length} bytes is larger than the limit of {MAX_BODY}"),
            None,
        ));
    }
    // Grows as the body arrives, so a lying header costs nothing up front.
    let mut body = Vec::new();
    reader
        .take(length)
        .read_to_end(&mut body)
        .map_err(ReadError::Io)?;
    if (body.len() as u64) < length {
        return Ok(None);
    }
    Ok(Some(body))
}

/// Parses a message body, refusing nesting deeper than [`MAX_DEPTH`].
pub fn parse_body(body: &[u8]) -> Result<Value, ReadError> {
    if nesting_depth(body) > MAX_DEPTH {
        return Err(malformed(
            format!("a message nested deeper than {MAX_DEPTH} levels"),
            top_level_id(body),
        ));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    // `nesting_depth` bounds the recursion instead of the default 128 levels,
    // which valid answers such as long selection range chains exceed.
    deserializer.disable_recursion_limit();
    let value = Value::deserialize(&mut deserializer)
        .and_then(|value| deserializer.end().map(|()| value))
        .map_err(|error| malformed(format!("invalid JSON: {error}"), top_level_id(body)))?;
    if !value.is_object() {
        return Err(malformed("a message that is not an object", None));
    }
    Ok(value)
}

/// The deepest nesting of brackets outside string literals.
fn nesting_depth(body: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0usize, 0usize);
    let mut index = 0;
    while index < body.len() {
        match body[index] {
            b'"' => {
                index += 1;
                while index < body.len() && body[index] != b'"' {
                    if body[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    deepest
}

/// The `id` member of the top-level object, found without parsing the rest,
/// for a message that cannot be parsed as a whole.
fn top_level_id(body: &[u8]) -> Option<Value> {
    let mut depth = 0usize;
    let mut index = 0;
    // Whether the next string at depth 1 is a member name.
    let mut expect_key = false;
    let mut is_id = false;
    while index < body.len() {
        match body[index] {
            b'"' => {
                let start = index;
                index += 1;
                while index < body.len() && body[index] != b'"' {
                    if body[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
                if depth == 1 && expect_key {
                    is_id = body.get(start..=index) == Some(b"\"id\"".as_slice());
                    expect_key = false;
                }
            }
            b':' if depth == 1 && is_id => {
                let rest = &body[index + 1..];
                let end = value_end(rest)?;
                return serde_json::from_slice::<Value>(&rest[..end])
                    .ok()
                    .filter(|id| id.is_string() || id.is_number());
            }
            b'{' | b'[' => {
                depth += 1;
                expect_key = depth == 1 && body[index] == b'{';
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 1 => {
                expect_key = true;
                is_id = false;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Where a scalar JSON value at the start of `text` ends.
fn value_end(text: &[u8]) -> Option<usize> {
    let start = text.iter().position(|byte| !byte.is_ascii_whitespace())?;
    if text[start] == b'"' {
        let mut index = start + 1;
        while index < text.len() && text[index] != b'"' {
            if text[index] == b'\\' {
                index += 1;
            }
            index += 1;
        }
        return (index < text.len()).then_some(index + 1);
    }
    let length = text[start..]
        .iter()
        .position(|byte| matches!(byte, b',' | b'}' | b']') || byte.is_ascii_whitespace())
        .unwrap_or(text.len() - start);
    Some(start + length)
}

pub fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Helpers for property-style tests.
#[cfg(test)]
pub(crate) mod fuzz {
    /// A small deterministic generator, so the property tests need no crate.
    pub struct Rng(u64);

    impl Rng {
        pub fn new(seed: u64) -> Self {
            Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
        }
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        pub fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound.max(1) as u64) as usize
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fuzz::Rng;
    use super::*;
    use serde_json::json;

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        framed.extend_from_slice(body);
        framed
    }

    #[test]
    fn round_trips_messages() {
        let mut buffer = Vec::new();
        let first = json!({ "jsonrpc": "2.0", "id": 1, "method": "héllo" });
        let second = json!({ "jsonrpc": "2.0", "id": 2, "result": null });
        write_message(&mut buffer, &first).unwrap();
        write_message(&mut buffer, &second).unwrap();

        let mut reader = io::BufReader::new(buffer.as_slice());
        assert_eq!(read_message(&mut reader).unwrap(), Some(first));
        assert_eq!(read_message(&mut reader).unwrap(), Some(second));
        assert_eq!(read_message(&mut reader).unwrap(), None);
    }

    #[test]
    fn ignores_other_headers() {
        let raw = b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: 2\r\n\r\n{}";
        let mut reader = io::BufReader::new(raw.as_slice());
        assert_eq!(read_message(&mut reader).unwrap(), Some(json!({})));
    }

    #[test]
    fn a_bad_message_leaves_the_stream_in_step() {
        let good = json!({ "jsonrpc": "2.0", "id": 9, "method": "x" });
        let mut raw = Vec::new();
        raw.extend(frame(b"{"));
        raw.extend(frame(
            br#"{"jsonrpc":"2.0","id":"a\"b","method":"x","params":[}"#,
        ));
        raw.extend(b"Content-Length: nope\r\n\r\n");
        raw.extend(b"X-Other: 1\r\n\r\n");
        raw.extend(frame(b"42"));
        raw.extend(frame(&serde_json::to_vec(&good).unwrap()));
        let mut reader = io::BufReader::new(raw.as_slice());
        let mut ids = Vec::new();
        for _ in 0..5 {
            match read_frame(&mut reader) {
                Err(ReadError::Malformed { id, .. }) => ids.push(id),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(ids, [None, Some(json!("a\"b")), None, None, None]);
        assert_eq!(read_frame(&mut reader).unwrap(), Some(good));
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn an_absurd_length_allocates_nothing() {
        let raw = b"Content-Length: 18446744073709551615\r\n\r\n{}";
        let mut reader = io::BufReader::new(raw.as_slice());
        assert_eq!(read_frame(&mut reader).unwrap(), None);
        let raw = format!("Content-Length: {}\r\n\r\n{{}}", MAX_BODY + 1);
        let mut reader = io::BufReader::new(raw.as_bytes());
        assert_eq!(read_frame(&mut reader).unwrap(), None);
        // A body that ends early is the end of the stream.
        let mut reader = io::BufReader::new(b"Content-Length: 99\r\n\r\n{}".as_slice());
        assert_eq!(read_frame(&mut reader).unwrap(), None);
    }

    #[test]
    fn deep_messages_parse_up_to_the_limit() {
        let deep = |levels: usize| {
            let mut text = String::from(r#"{"jsonrpc":"2.0","id":3,"result":"#);
            text.push_str(&"[".repeat(levels));
            text.push_str(&"]".repeat(levels));
            text.push('}');
            text
        };
        // Deeper than serde_json's own default of 128.
        let ok = deep(1000);
        assert!(
            read_frame(&mut io::BufReader::new(frame(ok.as_bytes()).as_slice()))
                .unwrap()
                .is_some()
        );
        let too_deep = deep(MAX_DEPTH + 1);
        match read_frame(&mut io::BufReader::new(
            frame(too_deep.as_bytes()).as_slice(),
        )) {
            Err(ReadError::Malformed { id, .. }) => assert_eq!(id, Some(json!(3))),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn framing_survives_arbitrary_bytes() {
        let pieces: [&[u8]; 14] = [
            b"Content-Length: ",
            b"Content-Length: 2\r\n\r\n{}",
            b"Content-Length: 18446744073709551615",
            b"Content-Length: -1",
            b"\r\n",
            b"\n",
            b"{",
            b"}",
            b"\"",
            b"\\",
            b"[[[[",
            "é😀".as_bytes(),
            b"\xff\xfe",
            b"{\"id\":",
        ];
        for seed in 0..2000 {
            let mut rng = Rng::new(seed);
            let mut raw = Vec::new();
            for _ in 0..rng.below(12) {
                if rng.below(4) == 0 {
                    raw.extend((0..rng.below(8)).map(|_| rng.next() as u8));
                } else {
                    raw.extend_from_slice(pieces[rng.below(pieces.len())]);
                }
            }
            // Always ends with a good message, which must still be read
            // unless an earlier header swallowed it.
            raw.extend(frame(br#"{"jsonrpc":"2.0","method":"end"}"#));
            let mut reader = io::BufReader::new(raw.as_slice());
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 1000, "seed {seed} does not terminate");
                match read_frame(&mut reader) {
                    Ok(None) | Err(ReadError::Io(_)) => break,
                    Ok(Some(_)) | Err(ReadError::Malformed { .. }) => {}
                }
            }
        }
    }
}
