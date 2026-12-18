//! `tsover transform --stdio`: the runtime rewrite as a long-lived process,
//! for bundler plugins.
//!
//! One JSON object per line in each direction. A request:
//!
//! ```json
//! {"id": 1, "file": "/src/main.ts", "code": "...", "mode": "runtime", "runtime": "tsover-runtime"}
//! ```
//!
//! and its answer, which carries the same `id`:
//!
//! ```json
//! {"id": 1, "code": "...", "map": { "version": 3, ... }}
//! {"id": 1}                                // nothing to rewrite
//! {"id": 1, "warning": "..."}             // left alone, and why
//! {"id": 1, "error": "..."}               // a bad request, or a failure
//! ```
//!
//! `mode` is optional and `runtime` is the only one so far: every overloadable
//! operator inside a `'use tsover'` scope becomes a `tsover-runtime` call, and
//! `'use gpu'` scopes are left to TypeGPU. A typed mode, which would leave
//! arithmetic on plain numbers alone, would be another value here; a client
//! learns that a server does not know it from the `error` answer.
//!
//! `runtime`, also optional, names the module that installs the helpers the
//! rewritten code calls. A rewritten file imports it, after its hashbang and
//! directives and on the same line, so the code runs whatever else the
//! program happens to import.
//!
//! A request that fails, even by a bug in the rewrite, gets an `error` answer
//! and the server carries on with the next one.

use std::io::{self, BufRead, Write};
use std::panic::{self, AssertUnwindSafe};

use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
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
        let answer = answer(&line);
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

/// Answers one line of input.
fn answer(line: &str) -> Value {
    let request = match serde_json::from_str::<Value>(line) {
        Ok(request) => request,
        Err(error) => {
            return json!({ "id": request_id(line), "error": format!("not a valid request: {error}") })
        }
    };
    match panic::catch_unwind(AssertUnwindSafe(|| handle(&request))) {
        Ok(answer) => answer,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| text.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown cause".to_string());
            json!({
                "id": request.get("id").cloned().unwrap_or(Value::Null),
                "error": format!("tsover failed on this file ({message}). Please report it with the file's code."),
            })
        }
    }
}

/// The `id` of a request that is not valid JSON as a whole, if it can be
/// told: a string with an unpaired surrogate escape, which JavaScript allows
/// and Rust strings cannot hold, still has a readable `id`.
fn request_id(line: &str) -> Value {
    use serde_json::value::RawValue;
    serde_json::from_str::<std::collections::HashMap<String, Box<RawValue>>>(line)
        .ok()
        .and_then(|fields| serde_json::from_str(fields.get("id")?.get()).ok())
        .unwrap_or(Value::Null)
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
    let runtime = request.get("runtime").and_then(Value::as_str);
    match transform::try_transform(code, file, Mode::Runtime) {
        Outcome::Unchanged => {}
        Outcome::Unparseable => {
            answer.insert(
                "warning".into(),
                "the file does not parse, so its operators were not rewritten".into(),
            );
        }
        Outcome::Rewritten(rewritten) => {
            let (text, map) = match runtime {
                Some(module) => import_runtime(code, file, &rewritten.text, &rewritten.map, module),
                None => (rewritten.text, rewritten.map),
            };
            let map = source_map(file, code, &text, &map);
            answer.insert("code".into(), text.into());
            answer.insert("map".into(), map);
        }
    }
    Value::Object(answer)
}

/// Adds an import of `module` to a rewritten file: after its hashbang line
/// and its directives (`'use client'` must stay first), on the same line, so
/// no line moves. CommonJS files `require` it.
fn import_runtime(
    original: &str,
    file: &str,
    rewritten: &str,
    map: &SpanMap,
    module: &str,
) -> (String, SpanMap) {
    let specifier = serde_json::to_string(module).unwrap_or_default();
    let commonjs = [".cts", ".cjs"]
        .iter()
        .any(|extension| file.ends_with(extension));
    let statement = if commonjs {
        format!("require({specifier});")
    } else {
        format!("import {specifier};")
    };
    let at = prologue_end(original, file);
    // A directive need not end with a semicolon.
    let before = &original[..at];
    let inserted = if before.is_empty() || before.ends_with([';', '\n', '\r']) {
        statement
    } else {
        format!(";{statement}")
    };
    let virtual_at = map.to_virtual(at as u32);
    let mut text = String::with_capacity(rewritten.len() + inserted.len());
    text.push_str(&rewritten[..virtual_at as usize]);
    text.push_str(&inserted);
    text.push_str(&rewritten[virtual_at as usize..]);
    let map = map.with_insertion(at as u32, virtual_at, inserted.len() as u32);
    (text, map)
}

/// Where the directive prologue of `code` ends: after its last directive,
/// else at the start of the file, or of the line after a hashbang.
fn prologue_end(code: &str, file: &str) -> usize {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(file).unwrap_or_else(|_| SourceType::ts());
    let program = Parser::new(&allocator, code, source_type).parse().program;
    if let Some(directive) = program.directives.last() {
        return directive.span.end as usize;
    }
    let Some(hashbang) = &program.hashbang else {
        return 0;
    };
    let end = hashbang.span.end as usize;
    let rest = &code[end..];
    end + rest.find(['\n', '\r']).map_or(rest.len(), |at| {
        at + if rest[at..].starts_with("\r\n") { 2 } else { 1 }
    })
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
/// mapping at every token. Each token is mapped through the span map, so a
/// rewrite that copies text spanning lines (the target of a compound
/// assignment) does not shift the lines after it. Linear in the length of
/// the text: tokens are visited in order, and so are the edits.
pub fn source_map(file: &str, original: &str, rewritten: &str, map: &SpanMap) -> Value {
    let rewritten_starts = line_starts(rewritten);
    let original_index = LineIndex::new(original);
    let mut positions = original_index.positions(original);
    let mut cursor = map.original_cursor();
    let mut lines: Vec<Vec<[i64; 4]>> = Vec::with_capacity(rewritten_starts.len());
    for (line, &line_start) in rewritten_starts.iter().enumerate() {
        let text = line_at(rewritten, &rewritten_starts, line);
        let segments = token_starts(text)
            .into_iter()
            .map(|(offset, column)| {
                let original_offset = cursor.next_original((line_start + offset) as u32);
                let position = positions.position(original_offset);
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
    fn lines_after_a_multiline_compound_target_keep_their_place() {
        // The target is written twice, so the rewritten text has two more
        // lines than the original.
        let source = "'use tsover';\nx[\n  i\n] += 1;\nrun();\nrun();\nrun();\n";
        let answer = request(source);
        let code = answer["code"].as_str().unwrap();
        assert_eq!(code.lines().count(), source.lines().count() + 2, "{code}");
        let runs: Vec<usize> = code
            .lines()
            .enumerate()
            .filter(|(_, line)| line.starts_with("run()"))
            .map(|(line, _)| line)
            .collect();
        for (nth, line) in runs.into_iter().enumerate() {
            assert_eq!(lookup(&answer, line, "run", 0), (4 + nth as i64, 0));
        }
    }

    #[test]
    fn a_large_file_is_mapped_in_linear_time() {
        let mut source = String::from("'use tsover';\n");
        for _ in 0..10_000 {
            source.push_str("x = a + b; y = 'é' + c;\n");
        }
        let started = std::time::Instant::now();
        let answer = request(&source);
        let elapsed = started.elapsed();
        let last = source.lines().count() - 1;
        assert_eq!(lookup(&answer, last, "c", 0), (last as i64, 21));
        // Quadratic mapping took seconds here; linear takes milliseconds.
        assert!(elapsed.as_secs_f64() < 2.0, "{elapsed:?}");
    }

    fn runtime_request(file: &str, code: &str) -> Value {
        handle(&json!({ "id": 1, "file": file, "code": code, "runtime": "tsover-runtime" }))
    }

    #[test]
    fn a_rewritten_file_imports_the_runtime() {
        let answer = runtime_request("/src/a.ts", "'use tsover';\nconst c = a + b;\n");
        assert_eq!(
            answer["code"],
            "'use tsover';import \"tsover-runtime\";\nconst c = __tsover_add(a , b);\n"
        );
        // Positions on the line of the import are unaffected.
        assert_eq!(lookup(&answer, 0, "'", 0), (0, 0));
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));

        // After every directive, which need not end with a semicolon.
        let answer = runtime_request(
            "/src/a.tsx",
            "'use client'\n'use tsover'\nexport const c = a + b;\n",
        );
        assert_eq!(
            answer["code"],
            "'use client'\n'use tsover';import \"tsover-runtime\";\nexport const c = __tsover_add(a , b);\n"
        );

        // After a hashbang, and with only function scopes.
        let answer = runtime_request(
            "/bin/run.ts",
            "#!/usr/bin/env node\r\nfunction f() { 'use tsover'; return a + b; }\r\n",
        );
        assert_eq!(
            answer["code"],
            "#!/usr/bin/env node\r\nimport \"tsover-runtime\";function f() { 'use tsover'; return __tsover_add(a , b); }\r\n"
        );
        assert_eq!(lookup(&answer, 1, "function", 0), (1, 0));

        // CommonJS requires it.
        let answer = runtime_request("/src/a.cts", "'use tsover';\nx = a + b;\n");
        assert_eq!(
            answer["code"],
            "'use tsover';require(\"tsover-runtime\");\nx = __tsover_add(a , b);\n"
        );

        // Nothing to rewrite, nothing to import.
        assert_eq!(runtime_request("/src/a.ts", "a + b;"), json!({ "id": 1 }));
    }

    #[test]
    fn every_request_gets_an_answer() {
        // An unpaired surrogate is fine in JavaScript and in JSON, but cannot
        // be read into a Rust string.
        let surrogate = answer(r#"{"id":3,"file":"a.ts","code":"'use tsover'; a + '\ud800'"}"#);
        assert_eq!(surrogate["id"], 3);
        assert!(surrogate["error"].is_string(), "{surrogate}");
        assert_eq!(answer("not json")["id"], Value::Null);
        // A file the rewrite fails on, even by panicking, fails alone.
        let line = json!({ "id": 4, "file": "a.ts", "code": "'use tsover'; a\u{a0}+ b" });
        let failed = answer(&line.to_string());
        assert_eq!(failed["id"], 4);
        assert!(failed["code"].is_string() || failed["error"].is_string());
    }

    #[test]
    fn crlf_lines() {
        let source = "'use tsover';\r\nconst c = a + b;\r\nf();\r\n";
        let answer = request(source);
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));
        assert_eq!(lookup(&answer, 2, "f", 0), (2, 0));
    }
}
