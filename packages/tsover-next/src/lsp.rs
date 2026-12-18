//! A proxy in front of the stock language server (`tsc --lsp --stdio`).
//!
//! The editor keeps talking about the files the user wrote. The server is
//! shown the rewritten text instead, and every position that crosses the proxy
//! is translated on the way: requests into the virtual text, results and
//! diagnostics back out of it.
//!
//! The language server has no virtual file system, so files it would read from
//! disk are a blind spot: a module with a `'use tsover'` scope that is not open
//! in the editor would be checked as written. The proxy closes that gap by
//! opening such files on the server itself ("shadow" documents).

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

use serde_json::{json, Map, Value};

use crate::diagnostics::{self, FileContext, Severity};
use crate::mapping::{LineIndex, Position};
use crate::rpc;
use crate::transform::{self, Mode, Transformed};
use crate::upstream::Upstream;

/// Directories that never hold a project's own sources.
const SKIPPED_DIRECTORIES: &[&str] =
    &["node_modules", "dist", "build", "out", "target", "coverage"];
/// Upper bound on how much of a workspace the shadow scan looks at.
const MAX_SCANNED_FILES: usize = 50_000;

struct Document {
    /// The spelling of the URI the server knows this document by.
    uri: String,
    language_id: String,
    version: i64,
    text: String,
    lines: LineIndex,
    transformed: Option<Transformed>,
    virtual_lines: Option<LineIndex>,
    /// Open in the editor, as opposed to opened by the proxy alone.
    client_open: bool,
    /// For documents only the proxy opened: the file's modification time when
    /// it was last read, to notice changes nobody told the proxy about.
    disk_modified: Option<SystemTime>,
}

impl Document {
    fn new(uri: &str, language_id: &str, version: i64, text: String, client_open: bool) -> Self {
        let mut document = Self {
            uri: uri.to_string(),
            language_id: language_id.to_string(),
            version,
            text: String::new(),
            lines: LineIndex::new(""),
            transformed: None,
            virtual_lines: None,
            client_open,
            disk_modified: None,
        };
        if !client_open {
            document.disk_modified = modified(&document.file_name());
        }
        document.set_text(text);
        document
    }

    fn file_name(&self) -> String {
        let path = uri_to_path(&self.uri).unwrap_or_else(|| self.uri.clone());
        if transform::is_supported_file(&path) {
            return path;
        }
        match self.language_id.as_str() {
            "typescript" => format!("{path}.ts"),
            "typescriptreact" => format!("{path}.tsx"),
            _ => path,
        }
    }

    fn set_text(&mut self, text: String) {
        self.transformed = transform::transform(&text, &self.file_name(), Mode::Check);
        self.virtual_lines = self
            .transformed
            .as_ref()
            .map(|output| LineIndex::new(&output.text));
        self.lines = LineIndex::new(&text);
        self.text = text;
    }

    /// The text the server is given for this document.
    fn server_text(&self) -> &str {
        match &self.transformed {
            Some(output) => &output.text,
            None => &self.text,
        }
    }

    fn offset(&self, position: Position) -> u32 {
        self.lines.offset(&self.text, position)
    }

    fn position(&self, offset: u32) -> Position {
        self.lines.position(&self.text, offset)
    }

    fn server_offset(&self, position: Position) -> u32 {
        match (&self.transformed, &self.virtual_lines) {
            (Some(output), Some(lines)) => lines.offset(&output.text, position),
            _ => self.offset(position),
        }
    }

    fn server_position(&self, virtual_offset: u32) -> Position {
        match (&self.transformed, &self.virtual_lines) {
            (Some(output), Some(lines)) => lines.position(&output.text, virtual_offset),
            _ => self.position(virtual_offset),
        }
    }

    fn to_server(&self, position: Position) -> Position {
        match &self.transformed {
            Some(output) => self.server_position(output.map.to_virtual(self.offset(position))),
            None => position,
        }
    }

    fn to_client(&self, position: Position) -> Position {
        match &self.transformed {
            Some(output) => self.position(output.map.to_original(self.server_offset(position))),
            None => position,
        }
    }

    /// Maps a range the server reported. The flag says the range lies wholly
    /// inside text the user never wrote.
    fn range_to_client(&self, start: Position, end: Position) -> (Position, Position, bool) {
        let Some(output) = &self.transformed else {
            return (start, end, false);
        };
        let (virtual_start, virtual_end) = (self.server_offset(start), self.server_offset(end));
        let synthesized = output.map.is_synthesized(virtual_start, virtual_end);
        let (original_start, original_end) =
            output.map.to_original_range(virtual_start, virtual_end);
        (
            self.position(original_start),
            self.position(original_end),
            synthesized,
        )
    }
}

struct Pending {
    method: String,
    /// The document the request was about.
    key: Option<String>,
    /// For a hover that was redirected to a rewritten operator: its token.
    operator: Option<(Position, Position)>,
}

#[derive(Default)]
struct State {
    documents: HashMap<String, Document>,
    pending: HashMap<String, Pending>,
    roots: Vec<PathBuf>,
}

// --- URIs -------------------------------------------------------------------

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    // Skip an authority, if there is one.
    let path = &rest[rest.find('/')?..];
    let decoded = percent_decode(path);
    let bytes = decoded.as_bytes();
    // `/c:/dir` is how a Windows drive path is spelled in a URI.
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':' && bytes[1].is_ascii_alphabetic() {
        return Some(decoded[1..].to_string());
    }
    Some(decoded)
}

fn path_to_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(byte as char)
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
}

/// Identifies a document regardless of how its URI happens to be encoded.
fn document_key(uri: &str) -> String {
    match uri_to_path(uri) {
        Some(path) if cfg!(windows) => path.to_ascii_lowercase(),
        Some(path) => path,
        None => uri.to_string(),
    }
}

// --- JSON helpers -----------------------------------------------------------

fn as_position(value: &Value) -> Option<Position> {
    let object = value.as_object()?;
    if object.len() != 2 {
        return None;
    }
    Some(Position {
        line: object.get("line")?.as_u64()? as u32,
        character: object.get("character")?.as_u64()? as u32,
    })
}

fn position_json(position: Position) -> Value {
    json!({ "line": position.line, "character": position.character })
}

fn as_range(value: &Value) -> Option<(Position, Position)> {
    let object = value.as_object()?;
    if object.len() != 2 {
        return None;
    }
    Some((
        as_position(object.get("start")?)?,
        as_position(object.get("end")?)?,
    ))
}

fn range_json(start: Position, end: Position) -> Value {
    json!({ "start": position_json(start), "end": position_json(end) })
}

fn context_of(object: &Map<String, Value>) -> Option<String> {
    object
        .get("textDocument")
        .and_then(|document| document.get("uri"))
        .or_else(|| object.get("uri"))
        .and_then(Value::as_str)
        .map(document_key)
}

/// Translates every position in a message going to the server.
fn map_to_server(value: &mut Value, context: Option<&str>, documents: &HashMap<String, Document>) {
    if let Some(position) = as_position(value) {
        if let Some(document) = context.and_then(|key| documents.get(key)) {
            *value = position_json(document.to_server(position));
        }
        return;
    }
    match value {
        Value::Object(object) => {
            let own = context_of(object);
            let context = own.as_deref().or(context);
            for (key, child) in object.iter_mut() {
                // `data` is the server's own, to be returned untouched.
                if key != "data" {
                    map_to_server(child, context, documents);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                map_to_server(item, context, documents);
            }
        }
        _ => {}
    }
}

/// Translates every position in a message coming from the server. Returns
/// `true` when `value` points into text the user never wrote and should be
/// left out of the result.
fn map_to_client(
    value: &mut Value,
    context: Option<&str>,
    documents: &HashMap<String, Document>,
) -> bool {
    if let Some((start, end)) = as_range(value) {
        if let Some(document) = context.and_then(|key| documents.get(key)) {
            let (start, end, synthesized) = document.range_to_client(start, end);
            *value = range_json(start, end);
            return synthesized;
        }
        return false;
    }
    if let Some(position) = as_position(value) {
        if let Some(document) = context.and_then(|key| documents.get(key)) {
            *value = position_json(document.to_client(position));
        }
        return false;
    }
    match value {
        Value::Object(object) => {
            let own = context_of(object);
            let context = own.as_deref().or(context);
            let target = object
                .get("targetUri")
                .and_then(Value::as_str)
                .map(document_key);
            let mut drop = false;
            for (key, child) in object.iter_mut() {
                if key == "data" {
                    continue;
                }
                if key == "changes" && child.is_object() {
                    // WorkspaceEdit.changes: edits keyed by document.
                    for (uri, edits) in child.as_object_mut().into_iter().flatten() {
                        let key = document_key(uri);
                        map_to_client(edits, Some(&key), documents);
                    }
                    continue;
                }
                let child_context = match (&target, key.starts_with("target")) {
                    (Some(target), true) => Some(target.as_str()),
                    _ => context,
                };
                let synthesized = map_to_client(child, child_context, documents);
                if synthesized
                    && matches!(key.as_str(), "range" | "location" | "targetSelectionRange")
                {
                    drop = true;
                }
            }
            drop
        }
        Value::Array(items) => {
            items.retain_mut(|item| !map_to_client(item, context, documents));
            false
        }
        _ => false,
    }
}

// --- Diagnostics ------------------------------------------------------------

fn diagnostic_code(diagnostic: &Value) -> i64 {
    match diagnostic.get("code") {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => text.parse().unwrap_or(0),
        _ => 0,
    }
}

/// Config files are usually not open in the editor, so this reads them.
fn drop_legacy_lib_complaints(
    items: &mut Vec<Value>,
    key: &str,
    documents: &HashMap<String, Document>,
) {
    if !items
        .iter()
        .any(|item| diagnostics::is_legacy_lib_complaint(diagnostic_code(item), "tsover"))
    {
        return;
    }
    let text = match documents.get(key) {
        Some(document) => document.text.clone(),
        None => match fs::read_to_string(key) {
            Ok(text) => text,
            Err(_) => return,
        },
    };
    let lines = LineIndex::new(&text);
    items.retain(|item| {
        let Some((start, end)) = item.get("range").and_then(as_range) else {
            return true;
        };
        let flagged = text
            .get(lines.offset(&text, start) as usize..lines.offset(&text, end) as usize)
            .unwrap_or("");
        !diagnostics::is_legacy_lib_complaint(diagnostic_code(item), flagged)
    });
}

fn rewrite_diagnostics(items: &mut Vec<Value>, key: &str, documents: &HashMap<String, Document>) {
    drop_legacy_lib_complaints(items, key, documents);
    let Some(document) = documents.get(key) else {
        return;
    };
    let file_name = document.file_name();
    let context = FileContext::new(
        &file_name,
        &document.text,
        document.transformed.as_ref(),
        false,
    );
    let mut result = Vec::with_capacity(items.len());
    for mut diagnostic in std::mem::take(items) {
        let Some((start, end)) = diagnostic.get("range").and_then(as_range) else {
            result.push(diagnostic);
            continue;
        };
        let range = document.server_offset(start)..document.server_offset(end);
        let message = diagnostic
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let outcome = diagnostics::rewrite(&context, range, diagnostic_code(&diagnostic), &message);
        let source = diagnostic.get("source").cloned();

        if let Some(kept) = outcome.keep {
            diagnostic["range"] =
                range_json(document.position(kept.start), document.position(kept.end));
            if let Some(related) = diagnostic.get_mut("relatedInformation") {
                map_to_client(related, Some(key), documents);
            }
            result.push(diagnostic);
        }
        for synthetic in outcome.added {
            let mut added = json!({
                "range": range_json(document.position(synthetic.range.start), document.position(synthetic.range.end)),
                "severity": match synthetic.severity { Severity::Error => 1, Severity::Warning => 2 },
                "code": synthetic.code,
                "message": synthetic.message,
            });
            added["source"] = match (synthetic.severity, &source) {
                (Severity::Error, Some(source)) => source.clone(),
                _ => json!("tsover"),
            };
            result.push(added);
        }
    }
    *items = result;
}

fn rewrite_diagnostic_report(report: &mut Value, key: &str, documents: &HashMap<String, Document>) {
    if let Some(Value::Array(items)) = report.get_mut("items") {
        rewrite_diagnostics(items, key, documents);
    }
    if let Some(Value::Object(related)) = report.get_mut("relatedDocuments") {
        for (uri, report) in related.iter_mut() {
            let key = document_key(uri);
            if let Some(Value::Array(items)) = report.get_mut("items") {
                rewrite_diagnostics(items, &key, documents);
            }
        }
    }
}

// --- Results that need more than position mapping ---------------------------

/// Semantic tokens are a delta-encoded stream of positions.
fn remap_semantic_tokens(result: &mut Value, document: &Document) {
    let Some(output) = &document.transformed else {
        return;
    };
    let Some(Value::Array(data)) = result.get_mut("data") else {
        return;
    };
    let numbers: Vec<u32> = data
        .iter()
        .filter_map(|item| item.as_u64().map(|n| n as u32))
        .collect();
    let mut remapped = Vec::with_capacity(numbers.len());
    let (mut line, mut character) = (0u32, 0u32);
    let mut previous = Position {
        line: 0,
        character: 0,
    };
    for token in numbers.chunks_exact(5) {
        if token[0] != 0 {
            line += token[0];
            character = token[1];
        } else {
            character += token[1];
        }
        let start = document.server_offset(Position { line, character });
        let end = document.server_offset(Position {
            line,
            character: character + token[2],
        });
        if output.map.is_synthesized(start, end) {
            continue;
        }
        let (original_start, original_end) = output.map.to_original_range(start, end);
        let (from, to) = (
            document.position(original_start),
            document.position(original_end),
        );
        if from.line != to.line || to.character <= from.character || from < previous {
            continue;
        }
        let delta_line = from.line - previous.line;
        let delta_start = if delta_line == 0 {
            from.character - previous.character
        } else {
            from.character
        };
        remapped.extend([
            delta_line,
            delta_start,
            to.character - from.character,
            token[3],
            token[4],
        ]);
        previous = from;
    }
    *data = remapped.into_iter().map(Value::from).collect();
}

/// A formatter would "tidy" the helper call, and those edits make no sense in
/// the original text. Formatting leaves overloaded expressions alone.
fn drop_edits_in_rewritten_code(result: &mut Value, document: &Document) {
    let Some(output) = &document.transformed else {
        return;
    };
    let Value::Array(edits) = result else { return };
    edits.retain(|edit| {
        let Some((start, end)) = edit.get("range").and_then(as_range) else {
            return true;
        };
        let (start, end) = output
            .map
            .to_original_range(document.server_offset(start), document.server_offset(end));
        !output.rewrites.iter().any(|rewrite| {
            start <= rewrite.site.expression.end && rewrite.site.expression.start <= end
        })
    });
}

fn completion_items(result: &mut Value) -> Option<&mut Vec<Value>> {
    match result {
        Value::Array(items) => Some(items),
        Value::Object(list) => list.get_mut("items").and_then(Value::as_array_mut),
        _ => None,
    }
}

fn label_text(label: &Value) -> String {
    match label {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("value").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// Hovering an operator is answered from the method the rewritten code reads
/// the result from, `__tsover_add<Lhs, Rhs, Resolution>(this: ...): Result`.
/// Present it as the operator it stands for, `(operator) +<Lhs, Rhs>: Result`,
/// and say how it was resolved: through an overload, as the builtin operator,
/// or not at all, when the `this` type is a `Report` of an error.
fn present_operator_hover(result: &mut Value, token: (Position, Position)) {
    if !result.is_object() {
        return;
    }
    result["range"] = range_json(token.0, token.1);
    let text = match result.get("contents") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(markup)) => markup
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => return,
    };
    let Some(signature) = text.lines().find_map(parse_operator_signature) else {
        return;
    };
    let OperatorSignature {
        operator,
        lhs,
        rhs,
        resolution,
        this,
        result: result_type,
    } = signature;
    // Operand types are captured as precisely as the checker sees them, `2`
    // rather than `number`. The operator's signature reads better without.
    let (lhs, rhs) = (
        diagnostics::widen_literal(lhs),
        diagnostics::widen_literal(rhs),
    );
    let resolved = if diagnostics::reports_inapplicable_operator(this) {
        format!("Operator '{operator}' cannot be applied to types '{lhs}' and '{rhs}'.")
    } else if resolution == Some("\"builtin\"") {
        format!("The builtin '{operator}' operator.")
    } else {
        "Resolved by tsover.".to_string()
    };
    let presented = format!(
        "```typescript\n(operator) {operator}<{lhs}, {rhs}>: {result_type}\n```\n{resolved}"
    );
    result["contents"] = json!({ "kind": "markdown", "value": presented });
}

struct OperatorSignature<'h> {
    operator: &'static str,
    lhs: &'h str,
    rhs: &'h str,
    /// `"overload"` or `"builtin"`, as printed.
    resolution: Option<&'h str>,
    /// The parameter list, which holds the `this` type.
    this: &'h str,
    result: &'h str,
}

/// Finds `__tsover_mul<A, B, "overload">(this: ...): R` in a hover line, in
/// any of the shapes the server prints it: a method (`(method)
/// ...__tsover_mul<A, B, ...>(...): R`), a property of a union (`(property)
/// ...__tsover_mul: <A, B, ...>(...) => R`) or the helper function itself.
fn parse_operator_signature(line: &str) -> Option<OperatorSignature<'_>> {
    const OPERATORS: [(&str, &str); 6] = [
        ("add", "+"),
        ("sub", "-"),
        ("mul", "*"),
        ("div", "/"),
        ("pow", "**"),
        ("mod", "%"),
    ];
    let mut from = 0;
    while let Some(at) = line[from..].find("__tsover_").map(|at| at + from) {
        from = at + "__tsover_".len();
        let Some((operator, rest)) = OPERATORS
            .iter()
            .find_map(|(name, token)| line[from..].strip_prefix(name).map(|rest| (*token, rest)))
        else {
            continue;
        };
        let rest = rest.strip_prefix(": ").unwrap_or(rest);
        if !rest.starts_with('<') {
            continue;
        }
        let close = closing_bracket(rest, 0)?;
        let arguments = diagnostics::split_top_level(&rest[1..close], b',');
        // Uninstantiated, as in a union of methods, they print with their
        // defaults: `<Lhs = T, Rhs = number, Resolution = "builtin">`.
        let argument = |index: usize| {
            arguments.get(index).map(|argument| {
                argument
                    .split_once(" = ")
                    .filter(|(name, _)| name.chars().all(|c| c.is_alphanumeric() || c == '_'))
                    .map_or(*argument, |(_, value)| value)
            })
        };
        let (Some(lhs), Some(rhs)) = (argument(0), argument(1)) else {
            continue;
        };
        let after = &rest[close + 1..];
        if !after.starts_with('(') {
            continue;
        }
        let parameters_end = closing_bracket(after, 0)?;
        let this = &after[1..parameters_end];
        let after = &after[parameters_end + 1..];
        let result = after
            .strip_prefix(": ")
            .or_else(|| after.strip_prefix(" => "))?
            .trim();
        return Some(OperatorSignature {
            operator,
            lhs,
            rhs,
            resolution: argument(2),
            this,
            result,
        });
    }
    None
}

/// The index of the bracket closing the one at `open`, skipping nested
/// brackets, string literals and the `>` of `=>`.
fn closing_bracket(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'"' | b'\'' | b'`') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            b'>' if index > 0 && bytes[index - 1] == b'=' => {}
            b'>' | b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

// --- Shadow documents -------------------------------------------------------

fn language_id_for(path: &str) -> &'static str {
    if path.to_ascii_lowercase().ends_with(".tsx") {
        "typescriptreact"
    } else {
        "typescript"
    }
}

/// Reads a file from disk if rewriting it would change anything.
fn read_rewritable(path: &str) -> Option<String> {
    if !transform::is_supported_file(path) {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let text = text
        .strip_prefix('\u{feff}')
        .map(str::to_string)
        .unwrap_or(text);
    transform::transform(&text, path, Mode::Check).map(|_| text)
}

fn modified(path: &str) -> Option<SystemTime> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn did_open(document: &Document) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": { "textDocument": {
            "uri": document.uri,
            "languageId": document.language_id,
            "version": document.version,
            "text": document.server_text(),
        } },
    })
}

fn did_close(uri: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": uri } },
    })
}

fn did_change(document: &Document) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": document.uri, "version": document.version },
            "contentChanges": [{ "text": document.server_text() }],
        },
    })
}

fn collect_sources(directory: &Path, budget: &mut usize, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if !name.starts_with('.') && !SKIPPED_DIRECTORIES.contains(&name.as_ref()) {
                collect_sources(&entry.path(), budget, found);
            }
        } else if kind.is_file() && transform::is_supported_file(&name) {
            *budget -= 1;
            found.push(entry.path());
        }
    }
}

/// Opens every file in the workspace that the server must not read from disk.
fn open_shadows(state: &mut State) -> Vec<Value> {
    let mut found = Vec::new();
    let mut budget = MAX_SCANNED_FILES;
    for root in state.roots.clone() {
        collect_sources(&root, &mut budget, &mut found);
    }
    let mut messages = Vec::new();
    for path in found {
        let path_text = path.to_string_lossy().replace('\\', "/");
        let uri = path_to_uri(&path);
        let key = document_key(&uri);
        if state.documents.contains_key(&key) {
            continue;
        }
        if let Some(text) = read_rewritable(&path_text) {
            let document = Document::new(&uri, language_id_for(&path_text), 0, text, false);
            messages.push(did_open(&document));
            state.documents.insert(key, document);
        }
    }
    messages
}

/// Brings the shadow of a file that is not open in the editor up to date.
fn refresh_shadow(state: &mut State, uri: &str, messages: &mut Vec<Value>) {
    let key = document_key(uri);
    if state
        .documents
        .get(&key)
        .is_some_and(|document| document.client_open)
    {
        return;
    }
    let Some(path) = uri_to_path(uri) else { return };
    match (read_rewritable(&path), state.documents.get_mut(&key)) {
        (Some(text), Some(document)) => {
            document.disk_modified = modified(&path);
            if document.text != text {
                document.version += 1;
                document.set_text(text);
                messages.push(did_change(document));
            }
        }
        (Some(text), None) => {
            let document = Document::new(uri, language_id_for(&path), 0, text, false);
            messages.push(did_open(&document));
            state.documents.insert(key, document);
        }
        (None, Some(document)) => {
            messages.push(did_close(&document.uri));
            state.documents.remove(&key);
        }
        (None, None) => {}
    }
}

/// Re-reads shadows whose file changed on disk. Editors that watch files say
/// so through `workspace/didChangeWatchedFiles`; this covers the ones that
/// leave watching to the server.
fn refresh_stale_shadows(state: &mut State, messages: &mut Vec<Value>) {
    let stale: Vec<String> = state
        .documents
        .values()
        .filter(|document| !document.client_open)
        .filter(|document| modified(&document.file_name()) != document.disk_modified)
        .map(|document| document.uri.clone())
        .collect();
    for uri in stale {
        refresh_shadow(state, &uri, messages);
    }
}

// --- Client to server -------------------------------------------------------

fn apply_changes(document: &Document, changes: &[Value]) -> String {
    let mut text = document.text.clone();
    let mut lines = None;
    for change in changes {
        let new_text = change.get("text").and_then(Value::as_str).unwrap_or("");
        match change.get("range").and_then(as_range) {
            Some((start, end)) => {
                let index = lines.take().unwrap_or_else(|| LineIndex::new(&text));
                let from = index.offset(&text, start) as usize;
                let to = (index.offset(&text, end) as usize).max(from);
                text.replace_range(from..to, new_text);
            }
            None => text = new_text.to_string(),
        }
    }
    text
}

fn workspace_roots(params: &Value) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = params
        .get("workspaceFolders")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
        .filter_map(uri_to_path)
        .map(PathBuf::from)
        .collect();
    if roots.is_empty() {
        if let Some(root) = params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
        {
            roots.push(PathBuf::from(root));
        } else if let Some(root) = params.get("rootPath").and_then(Value::as_str) {
            roots.push(PathBuf::from(root));
        }
    }
    roots
}

/// Handles one message from the editor. Returns what to send to the server.
fn from_client(state: &mut State, mut message: Value) -> Vec<Value> {
    let Some(method) = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        // A response to a request the server made.
        return vec![message];
    };
    let uri = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .map(str::to_string);
    let key = uri.as_deref().map(document_key);

    match method.as_str() {
        "initialize" => {
            if let Some(params) = message.get("params") {
                state.roots = workspace_roots(params);
            }
        }
        "initialized" => {
            let mut messages = vec![message];
            messages.extend(open_shadows(state));
            return messages;
        }
        "textDocument/didOpen" => {
            let (Some(uri), Some(key)) = (uri, key) else {
                return vec![message];
            };
            let mut messages = Vec::new();
            if let Some(shadow) = state.documents.remove(&key) {
                messages.push(did_close(&shadow.uri));
            }
            let params = &message["params"]["textDocument"];
            let document = Document::new(
                &uri,
                params
                    .get("languageId")
                    .and_then(Value::as_str)
                    .unwrap_or("typescript"),
                params.get("version").and_then(Value::as_i64).unwrap_or(0),
                params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                true,
            );
            if document.transformed.is_some() {
                message["params"]["textDocument"]["text"] = json!(document.server_text());
            }
            state.documents.insert(key, document);
            messages.push(message);
            return messages;
        }
        "textDocument/didChange" => {
            let Some(document) = key.as_ref().and_then(|key| state.documents.get_mut(key)) else {
                return vec![message];
            };
            let was_rewritten = document.transformed.is_some();
            let changes = message["params"]["contentChanges"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let text = apply_changes(document, &changes);
            document.set_text(text);
            if let Some(version) = message
                .pointer("/params/textDocument/version")
                .and_then(Value::as_i64)
            {
                document.version = version;
            }
            if was_rewritten || document.transformed.is_some() {
                // Incremental edits are relative to text the server never saw.
                message["params"]["contentChanges"] = json!([{ "text": document.server_text() }]);
            }
            return vec![message];
        }
        "textDocument/didClose" => {
            let mut messages = vec![message];
            if let (Some(uri), Some(key)) = (uri, key) {
                state.documents.remove(&key);
                refresh_shadow(state, &uri, &mut messages);
            }
            return messages;
        }
        "textDocument/didSave" => {
            if let Some(document) = key.as_ref().and_then(|key| state.documents.get(key)) {
                if document.transformed.is_some() && message.pointer("/params/text").is_some() {
                    message["params"]["text"] = json!(document.server_text());
                }
            }
            let mut messages = Vec::new();
            refresh_stale_shadows(state, &mut messages);
            messages.push(message);
            return messages;
        }
        "workspace/didChangeWatchedFiles" => {
            let uris: Vec<String> = message
                .pointer("/params/changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|change| {
                    change
                        .get("uri")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            let mut messages = vec![message];
            for uri in uris {
                refresh_shadow(state, &uri, &mut messages);
            }
            return messages;
        }
        _ => {}
    }

    let mut messages = Vec::new();
    if method == "textDocument/diagnostic" {
        refresh_stale_shadows(state, &mut messages);
    }

    let mut operator = None;
    if method == "textDocument/hover" {
        // Hovering an operator the proxy rewrote asks about the helper call.
        if let (Some(document), Some(position)) = (
            key.as_ref().and_then(|key| state.documents.get(key)),
            message.pointer("/params/position").and_then(as_position),
        ) {
            if let Some(output) = &document.transformed {
                if let Some(rewrite) = output.rewrite_at_token(document.offset(position)) {
                    operator = Some((
                        document.position(rewrite.site.token.start),
                        document.position(rewrite.site.token.end),
                    ));
                    let target = document.server_position(rewrite.helper.start);
                    message["params"]["position"] = position_json(target);
                }
            }
        }
    }
    if operator.is_none() {
        if let Some(params) = message.get_mut("params") {
            map_to_server(params, None, &state.documents);
        }
    }
    if let Some(id) = message.get("id") {
        state.pending.insert(
            id.to_string(),
            Pending {
                method,
                key,
                operator,
            },
        );
    }
    messages.push(message);
    messages
}

// --- Server to client -------------------------------------------------------

/// Handles one message from the server. Returns what to send to the editor.
fn from_server(state: &mut State, mut message: Value) -> Option<Value> {
    if let Some(method) = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        if method == "textDocument/publishDiagnostics" {
            let key = message
                .pointer("/params/uri")
                .and_then(Value::as_str)
                .map(document_key)?;
            match state.documents.get(&key) {
                // Nobody is looking at a document only the proxy opened.
                Some(document) if !document.client_open => return None,
                _ => {}
            }
            if let Some(Value::Array(items)) = message.pointer_mut("/params/diagnostics") {
                rewrite_diagnostics(items, &key, &state.documents);
            }
            return Some(message);
        }
        if let Some(params) = message.get_mut("params") {
            map_to_client(params, None, &state.documents);
        }
        return Some(message);
    }

    let Some(pending) = message
        .get("id")
        .and_then(|id| state.pending.remove(&id.to_string()))
    else {
        // Not an answer to anything the editor asked through the proxy.
        return Some(message);
    };
    let key = pending.key.as_deref();
    let Some(result) = message.get_mut("result") else {
        return Some(message);
    };
    let document = key.and_then(|key| state.documents.get(key));

    match pending.method.as_str() {
        "initialize" => {
            // Delta-encoded semantic tokens cannot be remapped statelessly.
            if let Some(full) = result.pointer_mut("/capabilities/semanticTokensProvider/full") {
                if full.is_object() {
                    *full = json!(true);
                }
            }
            return Some(message);
        }
        "textDocument/diagnostic" => {
            if let Some(key) = key {
                rewrite_diagnostic_report(result, key, &state.documents);
            }
            return Some(message);
        }
        "workspace/diagnostic" => {
            if let Some(Value::Array(reports)) = result.get_mut("items") {
                for report in reports {
                    let Some(key) = report.get("uri").and_then(Value::as_str).map(document_key)
                    else {
                        continue;
                    };
                    rewrite_diagnostic_report(report, &key, &state.documents);
                }
            }
            return Some(message);
        }
        "textDocument/semanticTokens/full" | "textDocument/semanticTokens/range" => {
            if let Some(document) = document {
                remap_semantic_tokens(result, document);
            }
            return Some(message);
        }
        "textDocument/formatting"
        | "textDocument/rangeFormatting"
        | "textDocument/onTypeFormatting" => {
            if let Some(document) = document {
                drop_edits_in_rewritten_code(result, document);
            }
        }
        "textDocument/completion" => {
            // The helpers are an implementation detail.
            if let Some(items) = completion_items(result) {
                items.retain(|item| {
                    !item
                        .get("label")
                        .and_then(Value::as_str)
                        .is_some_and(|label| label.starts_with("__tsover"))
                });
            }
        }
        "textDocument/inlayHint" => {
            let rewritten = document.is_some_and(|document| document.transformed.is_some());
            if let (true, Value::Array(hints)) = (rewritten, &mut *result) {
                hints.retain(|hint| {
                    let label = hint.get("label").map(label_text).unwrap_or_default();
                    !matches!(label.trim_end_matches(':'), "lhs" | "rhs")
                });
            }
        }
        _ => {}
    }

    if let Some(token) = pending.operator {
        present_operator_hover(result, token);
        return Some(message);
    }
    if map_to_client(result, key, &state.documents) {
        *result = Value::Null;
    }
    Some(message)
}

pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    let mut child = match Command::new(&upstream.exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("tsover: cannot start {}: {error}", upstream.exe.display());
            return 1;
        }
    };
    let mut server_in = child.stdin.take().expect("piped stdin");
    let mut server_out = BufReader::new(child.stdout.take().expect("piped stdout"));
    let state = Arc::new(Mutex::new(State::default()));

    let server_state = Arc::clone(&state);
    let forwarder = thread::spawn(move || {
        let stdout = io::stdout();
        while let Ok(Some(message)) = rpc::read_message(&mut server_out) {
            let outgoing = from_server(&mut server_state.lock().unwrap(), message);
            if let Some(outgoing) = outgoing {
                if rpc::write_message(&mut stdout.lock(), &outgoing).is_err() {
                    break;
                }
            }
        }
    });

    let mut client_in = BufReader::new(io::stdin().lock());
    while let Ok(Some(message)) = rpc::read_message(&mut client_in) {
        let outgoing = from_client(&mut state.lock().unwrap(), message);
        if outgoing
            .iter()
            .any(|message| rpc::write_message(&mut server_in, message).is_err())
        {
            break;
        }
    }
    // The editor is gone, or said `exit`: let the server finish up.
    drop(server_in);
    let status = child.wait();
    let _ = forwarder.join();
    status.ok().and_then(|status| status.code()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "'use tsover';\nconst c = a + b;\nc.x;";

    fn state_with(uri: &str, text: &str) -> State {
        let mut state = State::default();
        from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": {
                "uri": uri, "languageId": "typescript", "version": 1, "text": text,
            } } }),
        );
        state
    }

    #[test]
    fn decodes_and_encodes_uris() {
        assert_eq!(
            uri_to_path("file:///a/my%20dir/x.ts").as_deref(),
            Some("/a/my dir/x.ts")
        );
        assert_eq!(
            uri_to_path("file:///c%3A/dir/x.ts").as_deref(),
            Some("c:/dir/x.ts")
        );
        assert_eq!(uri_to_path("untitled:Untitled-1"), None);
        assert_eq!(
            path_to_uri(Path::new("/a/my dir/x.ts")),
            "file:///a/my%20dir/x.ts"
        );
        assert_eq!(
            document_key("file:///a/my%20dir/x.ts"),
            document_key("file:///a/my dir/x.ts")
        );
    }

    #[test]
    fn opens_documents_with_rewritten_text() {
        let mut state = State::default();
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": {
                "uri": "file:///p/a.ts", "languageId": "typescript", "version": 1, "text": SOURCE,
            } } }),
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["params"]["textDocument"]["text"],
            "'use tsover';\nconst c = __tsover_add(a satisfies unknown , b satisfies unknown).__tsover_add();\nc.x;"
        );
    }

    #[test]
    fn applies_incremental_edits_and_resends_the_whole_text() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
                "textDocument": { "uri": "file:///p/a.ts", "version": 2 },
                "contentChanges": [{
                    "range": { "start": { "line": 1, "character": 12 }, "end": { "line": 1, "character": 13 } },
                    "text": "*",
                }],
            } }),
        );
        assert_eq!(
            sent[0]["params"]["contentChanges"],
            json!([{ "text": "'use tsover';\nconst c = __tsover_mul(a satisfies unknown , b satisfies unknown).__tsover_mul();\nc.x;" }])
        );
    }

    #[test]
    fn leaves_ordinary_documents_alone() {
        let mut state = state_with("file:///p/plain.ts", "const c = a + b;");
        let change = json!({ "jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
            "textDocument": { "uri": "file:///p/plain.ts", "version": 2 },
            "contentChanges": [{
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 5 } },
                "text": "let",
            }],
        } });
        assert_eq!(from_client(&mut state, change.clone()), vec![change]);
        assert_eq!(
            state.documents[&document_key("file:///p/plain.ts")].text,
            "let c = a + b;"
        );
    }

    #[test]
    fn maps_request_positions_into_the_rewritten_text() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        // On `b`, which sits after the inserted helper call and annotation.
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "textDocument/definition", "params": {
                "textDocument": { "uri": "file:///p/a.ts" },
                "position": { "line": 1, "character": 14 },
            } }),
        );
        let position = as_position(&sent[0]["params"]["position"]).unwrap();
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let offset = document.server_offset(position) as usize;
        assert_eq!(&document.server_text()[offset..offset + 1], "b");

        // And the answer comes back in the user's coordinates.
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 7, "result": [{
                "uri": "file:///p/a.ts",
                "range": { "start": position_json(position), "end": { "line": position.line, "character": position.character + 1 } },
            }] }),
        )
        .unwrap();
        assert_eq!(
            reply["result"][0]["range"],
            json!({ "start": { "line": 1, "character": 14 }, "end": { "line": 1, "character": 15 } })
        );
    }

    #[test]
    fn drops_results_that_point_into_inserted_text() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "textDocument/references", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 1, "character": 6 },
            } }),
        );
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let helper = document.transformed.as_ref().unwrap().rewrites[0]
            .helper
            .clone();
        let (start, end) = (
            document.server_position(helper.start),
            document.server_position(helper.end),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 1, "result": [
                { "uri": "file:///p/a.ts", "range": range_json(start, end) },
                { "uri": "file:///p/other.ts", "range": range_json(start, end) },
            ] }),
        )
        .unwrap();
        // The location in another, unrewritten document is untouched.
        assert_eq!(reply["result"].as_array().unwrap().len(), 1);
        assert_eq!(reply["result"][0]["uri"], "file:///p/other.ts");
    }

    #[test]
    fn rewrites_published_diagnostics() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let call = document.server_text().find("__tsover_add(").unwrap() as u32;
        let range = range_json(
            document.server_position(call),
            document.server_position(call + 12),
        );
        let published = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
                "uri": "file:///p/a.ts",
                "diagnostics": [{
                    "range": range, "severity": 1, "code": 2741, "source": "ts",
                    "message": "Property '__tsover_report' is missing in type 'Add<A, B, any, Report<[[\"operands\", A, B, \"base\"]]>, \"builtin\">' but required in type 'Report<[[\"operands\", A, B, \"base\"]]>'.",
                }],
            } }),
        )
        .unwrap();
        assert_eq!(
            published["params"]["diagnostics"],
            json!([{
                "range": { "start": { "line": 1, "character": 10 }, "end": { "line": 1, "character": 15 } },
                "severity": 1, "code": 2365, "source": "ts",
                "message": "Operator '+' cannot be applied to types 'A' and 'B'.",
            }])
        );
    }

    #[test]
    fn redirects_operator_hovers_to_the_helper() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "textDocument/hover", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 1, "character": 12 },
            } }),
        );
        let position = as_position(&sent[0]["params"]["position"]).unwrap();
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let offset = document.server_offset(position) as usize;
        assert!(document.server_text()[offset..].starts_with("__tsover_add"));

        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "result": { "contents": { "kind": "markdown",
                "value": "```typescript\nfunction __tsover_add<Vec2f, number>(lhs: Vec2f, rhs: number): Vec2f\n```" } } }),
        )
        .unwrap();
        assert_eq!(
            reply["result"]["contents"]["value"],
            "```typescript\n(operator) +<Vec2f, number>: Vec2f\n```\nResolved by tsover."
        );
        assert_eq!(
            reply["result"]["range"],
            json!({ "start": { "line": 1, "character": 12 }, "end": { "line": 1, "character": 13 } })
        );
    }

    #[test]
    fn presents_how_an_operator_was_resolved() {
        let present = |line: &str| {
            let mut result = json!({ "contents": { "kind": "markdown",
                "value": format!("```typescript\n{line}\n```") } });
            let position = Position {
                line: 0,
                character: 0,
            };
            present_operator_hover(&mut result, (position, position));
            result["contents"]["value"].as_str().unwrap().to_string()
        };
        assert_eq!(
            present("(method) __tsover.Add<Vec2f, 2, Vec2f, unknown, \"overload\">.__tsover_add<Vec2f, 2, \"overload\">(this: unknown): Vec2f"),
            "```typescript\n(operator) +<Vec2f, number>: Vec2f\n```\nResolved by tsover."
        );
        assert_eq!(
            present("(method) __tsover.Mul<number, 2, number, unknown, \"builtin\">.__tsover_mul<number, 2, \"builtin\">(this: unknown): number"),
            "```typescript\n(operator) *<number, number>: number\n```\nThe builtin '*' operator."
        );
        assert_eq!(
            present("(method) __tsover.Sub<Vec2f, string, number, Report<[[\"arithmetic\", \"left\"], [\"arithmetic\", \"right\"]]>, \"builtin\">.__tsover_sub<Vec2f, string, \"builtin\">(this: Report<[[\"arithmetic\", \"left\"], [\"arithmetic\", \"right\"]]>): number"),
            "```typescript\n(operator) -<Vec2f, string>: number\n```\nOperator '-' cannot be applied to types 'Vec2f' and 'string'."
        );
        // A union of methods prints them with their defaults.
        assert_eq!(
            present("(property) __tsover_add: <Lhs = Vec2f | Vec3f, Rhs = Vec2f, Resolution = \"overload\">(this: unknown) => Vec2f"),
            "```typescript\n(operator) +<Vec2f | Vec3f, Vec2f>: Vec2f\n```\nResolved by tsover."
        );
        // Possibly null operands are reported, but the operator applies.
        assert!(present("(method) __tsover_add<number | null, 1, \"builtin\">(this: Report<[[\"nullish\", \"left\", \"null\"]]>): number")
            .ends_with("The builtin '+' operator."));
    }

    #[test]
    fn remaps_semantic_tokens() {
        let state = state_with("file:///p/a.ts", SOURCE);
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let text = document.server_text();
        let at = |needle: &str| document.server_position(text.find(needle).unwrap() as u32);
        let (helper, a, b) = (at("__tsover_add"), at("a satisfies"), at("b satisfies"));
        let mut result = json!({ "data": [
            1, 6, 1, 0, 0,                                      // c
            0, helper.character - 6, 12, 1, 0,                  // __tsover_add
            0, a.character - helper.character, 1, 2, 0,         // a
            0, b.character - a.character, 1, 2, 0,              // b
            1, 0, 1, 0, 0,                                      // c on the next line
        ] });
        remap_semantic_tokens(&mut result, document);
        assert_eq!(
            result["data"],
            json!([1, 6, 1, 0, 0, 0, 4, 1, 2, 0, 0, 4, 1, 2, 0, 1, 0, 1, 0, 0])
        );
    }

    #[test]
    fn hides_helpers_from_completions() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 9, "method": "textDocument/completion", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 2, "character": 2 },
            } }),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 9, "result": { "isIncomplete": false, "items": [
                { "label": "__tsover_add" }, { "label": "__tsover" }, { "label": "x" },
            ] } }),
        )
        .unwrap();
        assert_eq!(reply["result"]["items"], json!([{ "label": "x" }]));
    }
}
