//! `tsover transform --stdio`: the runtime rewrite as a long-lived process,
//! for bundler plugins.
//!
//! One JSON object per line in each direction. A request:
//!
//! ```json
//! {"id": 1, "file": "/src/main.ts", "code": "...", "mode": "runtime"}
//! ```
//!
//! and its answer, which carries the same `id`:
//!
//! ```json
//! {"id": 1, "code": "...", "map": { "version": 3, ... }}
//! {"id": 1}                                // nothing to rewrite
//! {"id": 1, "warning": "..."}             // left alone, and why
//! {"id": 1, "error": "..."}               // a bad request
//! ```
//!
//! `mode` is optional and `runtime` is the only one so far: every overloadable
//! operator inside a `'use tsover'` scope becomes a `tsover-runtime` call, and
//! `'use gpu'` scopes are left to TypeGPU. A typed mode, which would leave
//! arithmetic on plain numbers alone, would be another value here; a client
//! learns that a server does not know it from the `error` answer.

use std::io::{self, BufRead, Write};

use serde_json::{json, Map, Value};

use crate::mapping::{LineIndex, SpanMap};
use crate::transform::{self, Mode, Outcome};

pub fn run() -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = io::BufWriter::new(stdout.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(error) => {
                eprintln!("tsover: cannot read a request: {error}");
                return 1;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(request) => handle(&request),
            Err(error) => json!({ "id": null, "error": format!("not JSON: {error}") }),
        };
        let written = serde_json::to_writer(&mut output, &answer)
            .map_err(io::Error::from)
            .and_then(|()| output.write_all(b"\n"))
            .and_then(|()| output.flush());
        if written.is_err() {
            // The client went away.
            return 0;
        }
    }
}

/// Answers one request.
pub fn handle(request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let mut answer = Map::new();
    answer.insert("id".to_string(), id);
    let fields = (
        request.get("file").and_then(Value::as_str),
        request.get("code").and_then(Value::as_str),
    );
    let (Some(file), Some(code)) = fields else {
        answer.insert("error".into(), "expected `file` and `code`".into());
        return Value::Object(answer);
    };
    match request.get("mode").and_then(Value::as_str) {
        None | Some("runtime") => {}
        Some(other) => {
            answer.insert("error".into(), format!("unsupported mode `{other}`").into());
            return Value::Object(answer);
        }
    }
    match transform::try_transform(code, file, Mode::Runtime) {
        Outcome::Unchanged => {}
        Outcome::Unparseable => {
            answer.insert(
                "warning".into(),
                "the file does not parse, so its operators were not rewritten".into(),
            );
        }
        Outcome::Rewritten(rewritten) => {
            let map = source_map(file, code, &rewritten.text, &rewritten.map);
            answer.insert("code".into(), rewritten.text.into());
            answer.insert("map".into(), map);
        }
    }
    Value::Object(answer)
}

/// Byte offsets at which lines start, splitting the way [`LineIndex`] does.
fn line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = vec![0];
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => starts.push(index + 1),
            b'\r' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                starts.push(index + 1);
            }
            _ => {}
        }
        index += 1;
    }
    starts
}

fn line_at<'a>(text: &'a str, starts: &[usize], line: usize) -> &'a str {
    let start = starts[line];
    let end = starts.get(line + 1).copied().unwrap_or(text.len());
    text[start..end].trim_end_matches(['\n', '\r'])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Space,
    Word,
    Punctuation,
}

fn class(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' || ch == '$' || !ch.is_ascii() {
        CharClass::Word
    } else {
        CharClass::Punctuation
    }
}

/// Byte offsets within `line` where a token starts, with their UTF-16
/// columns. Every punctuation character is a token of its own.
fn token_starts(line: &str) -> Vec<(usize, u32)> {
    let mut starts = Vec::new();
    let mut previous = CharClass::Space;
    let mut column = 0u32;
    for (index, ch) in line.char_indices() {
        let current = class(ch);
        if current != CharClass::Space && (current != previous || current == CharClass::Punctuation)
        {
            starts.push((index, column));
        }
        previous = current;
        column += ch.len_utf16() as u32;
    }
    starts
}

/// A version 3 source map from the rewritten text back to `original`, with a
/// mapping at every token. The rewrite never adds or removes a line break, so
/// lines correspond one to one, and a line it did not touch maps column for
/// column.
pub fn source_map(file: &str, original: &str, rewritten: &str, map: &SpanMap) -> Value {
    let original_starts = line_starts(original);
    let rewritten_starts = line_starts(rewritten);
    let original_index = LineIndex::new(original);
    let mut lines: Vec<Vec<[i64; 4]>> = Vec::with_capacity(rewritten_starts.len());
    for line in 0..rewritten_starts.len() {
        let text = line_at(rewritten, &rewritten_starts, line);
        let unchanged =
            line < original_starts.len() && line_at(original, &original_starts, line) == text;
        let segments = token_starts(text)
            .into_iter()
            .map(|(offset, column)| {
                if unchanged {
                    return [i64::from(column), 0, line as i64, i64::from(column)];
                }
                let virtual_offset = (rewritten_starts[line] + offset) as u32;
                let position = original_index.position(original, map.to_original(virtual_offset));
                [
                    i64::from(column),
                    0,
                    i64::from(position.line),
                    i64::from(position.character),
                ]
            })
            .collect();
        lines.push(segments);
    }
    json!({
        "version": 3,
        "file": file,
        "sources": [file],
        "sourcesContent": [original],
        "names": [],
        "mappings": encode_mappings(&lines),
    })
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_vlq(value: i64, out: &mut String) {
    let mut rest = if value < 0 {
        ((-value) << 1) | 1
    } else {
        value << 1
    };
    loop {
        let mut digit = rest & 31;
        rest >>= 5;
        if rest > 0 {
            digit |= 32;
        }
        out.push(BASE64[digit as usize] as char);
        if rest == 0 {
            break;
        }
    }
}

fn encode_mappings(lines: &[Vec<[i64; 4]>]) -> String {
    let mut out = String::new();
    let mut state = [0i64; 3];
    for (line_index, segments) in lines.iter().enumerate() {
        if line_index > 0 {
            out.push(';');
        }
        let mut column = 0i64;
        for (index, segment) in segments.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            encode_vlq(segment[0] - column, &mut out);
            column = segment[0];
            for field in 0..3 {
                encode_vlq(segment[field + 1] - state[field], &mut out);
                state[field] = segment[field + 1];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_vlq(text: &str) -> Vec<i64> {
        let mut values = Vec::new();
        let (mut value, mut shift) = (0i64, 0);
        for byte in text.bytes() {
            let digit = BASE64.iter().position(|&b| b == byte).unwrap() as i64;
            value += (digit & 31) << shift;
            if digit & 32 != 0 {
                shift += 5;
            } else {
                values.push(if value & 1 == 1 {
                    -(value >> 1)
                } else {
                    value >> 1
                });
                value = 0;
                shift = 0;
            }
        }
        values
    }

    /// Decodes into absolute `(generated column, source line, source column)`
    /// per generated line.
    fn decode(mappings: &str) -> Vec<Vec<(i64, i64, i64)>> {
        let mut state = [0i64; 3];
        mappings
            .split(';')
            .map(|line| {
                let mut column = 0;
                line.split(',')
                    .filter(|field| !field.is_empty())
                    .map(|field| {
                        let values = decode_vlq(field);
                        column += values[0];
                        for index in 0..3 {
                            state[index] += values[index + 1];
                        }
                        (column, state[1], state[2])
                    })
                    .collect()
            })
            .collect()
    }

    /// Where the generated `needle` (its `nth` occurrence on `line`) maps to.
    fn lookup(answer: &Value, line: usize, needle: &str, nth: usize) -> (i64, i64) {
        let code = answer["code"].as_str().unwrap();
        let text = code.lines().nth(line).unwrap();
        let byte = text.match_indices(needle).nth(nth).unwrap().0;
        let column = text[..byte].encode_utf16().count() as i64;
        let lines = decode(answer["map"]["mappings"].as_str().unwrap());
        let segment = lines[line]
            .iter()
            .rev()
            .find(|segment| segment.0 <= column)
            .unwrap();
        (segment.1, segment.2)
    }

    fn request(code: &str) -> Value {
        handle(&json!({ "id": 7, "file": "/src/a.ts", "code": code }))
    }

    #[test]
    fn rewrites_with_a_source_map() {
        let source = "'use tsover';\nconst c = a + b;\nconst d = 1;\n";
        let answer = request(source);
        assert_eq!(answer["id"], 7);
        assert_eq!(
            answer["code"],
            "'use tsover';\nconst c = __tsover_add(a , b);\nconst d = 1;\n"
        );
        let map = &answer["map"];
        assert_eq!(map["version"], 3);
        assert_eq!(map["sources"][0], "/src/a.ts");
        assert_eq!(map["sourcesContent"][0], source);
        // The call maps to the expression, the operands to themselves.
        assert_eq!(lookup(&answer, 1, "__tsover_add", 0), (1, 10));
        assert_eq!(lookup(&answer, 1, "a", 1), (1, 10));
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));
        assert_eq!(lookup(&answer, 1, ";", 0), (1, 15));
        // Untouched lines map column for column.
        assert_eq!(lookup(&answer, 2, "1", 0), (2, 10));
    }

    #[test]
    fn columns_count_utf16_after_rewrites() {
        let source = "'use tsover';\nconst s = '😀' + a + b; f(x);\n";
        let answer = request(source);
        let code = answer["code"].as_str().unwrap();
        assert!(code.contains("__tsover_add(__tsover_add('😀' , a) , b); f(x);"));
        // `f` after the rewrite: '😀' is two UTF-16 units.
        let original_column = "const s = '😀' + a + b; ".encode_utf16().count() as i64;
        assert_eq!(lookup(&answer, 1, "f", 0), (1, original_column));
        assert_eq!(lookup(&answer, 1, "b", 0), (1, original_column - 3));
    }

    #[test]
    fn compound_assignment_and_multiline_expressions() {
        let source = "'use tsover';\nv += w;\nconst x = a *\n  b;\n";
        let answer = request(source);
        assert_eq!(
            answer["code"],
            "'use tsover';\nv = __tsover_add(v , w);\nconst x = __tsover_mul(a ,\n  b);\n"
        );
        assert_eq!(lookup(&answer, 1, "w", 0), (1, 5));
        assert_eq!(lookup(&answer, 3, "b", 0), (3, 2));
    }

    #[test]
    fn nothing_to_do() {
        assert_eq!(request("const c = a + b;"), json!({ "id": 7 }));
        assert_eq!(
            request("function f() { 'use gpu'; return a + b; }"),
            json!({ "id": 7 })
        );
        let broken = request("'use tsover';\nconst = a + ;");
        assert!(broken["warning"].is_string());
        assert!(broken.get("code").is_none());
    }

    #[test]
    fn bad_requests() {
        let unknown = handle(&json!({ "id": 1, "file": "a.ts", "code": "", "mode": "typed" }));
        assert_eq!(unknown["error"], "unsupported mode `typed`");
        let missing = handle(&json!({ "id": 2 }));
        assert!(missing["error"].is_string());
    }

    #[test]
    fn crlf_lines() {
        let source = "'use tsover';\r\nconst c = a + b;\r\nf();\r\n";
        let answer = request(source);
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));
        assert_eq!(lookup(&answer, 2, "f", 0), (2, 0));
    }
}
