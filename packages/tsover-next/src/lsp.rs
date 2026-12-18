//! A proxy in front of the stock language server (`tsc --lsp --stdio`).
//!
//! The editor keeps talking about the files the user wrote. The server is
//! shown the rewritten text instead, and every position that crosses the proxy
//! is translated on the way: requests into the virtual text, results and
//! diagnostics back out of it. Text the server writes (code fixes, renames,
//! completions) is turned back into operator syntax before it reaches the
//! user's file, and refused as a whole when that is not possible.
//!
//! The language server has no virtual file system, so files it would read from
//! disk are a blind spot: a module with a `'use tsover'` scope that is not open
//! in the editor would be checked as written. The proxy closes that gap by
//! opening such files on the server itself ("shadow" documents).
//!
//! Formatting is syntactic, so it is computed on the text the user wrote: the
//! proxy hands the server a short-lived copy of the document (a "scratch"
//! document) in a private project of its own.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Map, Value};

use crate::diagnostics::{self, FileContext, Severity};
use crate::mapping::{self, Encoding, Inverse, Inverter, LineIndex, Position, SpanMap, TextEdit};
use crate::rpc;
use crate::transform::{self, Mode, Outcome, Transformed};
use crate::upstream::Upstream;

/// Directories that never hold a project's own sources.
const SKIPPED_DIRECTORIES: &[&str] =
    &["node_modules", "dist", "build", "out", "target", "coverage"];
/// Upper bound on how much of a workspace the shadow scan looks at.
const MAX_SCANNED_FILES: usize = 50_000;
/// Files larger than this are generated, not written with operator scopes.
const MAX_SCANNED_FILE_SIZE: u64 = 4 << 20;
/// Parameter names of the helper declarations (`globals.d.ts`). Inlay hints
/// naming them are noise.
const HELPER_PARAMETERS: &[&str] = &["lhs", "rhs"];
/// Asked for on the editor's behalf when it did not ask itself, so resolved
/// code lenses carry the locations they count.
const LOCATIONS_COMMAND: &str = "tsover.showLocations";
/// Requests the proxy makes itself use ids with this prefix.
const PROXY_ID_PREFIX: &str = "tsover:";
/// JSON-RPC error code for a request that failed.
const REQUEST_FAILED: i64 = -32803;
/// How long the server gets to exit on its own before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long the editor's first requests wait for the shadow scan. A scan that
/// takes longer finishes in the background, and the editor is asked to pull
/// what changed again.
const SCAN_WAIT: Duration = Duration::from_millis(1500);
/// Extensions the scratch project knows, one scratch file each.
const SCRATCH_EXTENSIONS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

#[derive(Clone)]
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
    encoding: Encoding,
    /// Whether turning the virtual text back gives exactly `text`.
    round_trips: OnceCell<bool>,
}

impl Document {
    fn new(
        uri: &str,
        language_id: &str,
        version: i64,
        text: String,
        client_open: bool,
        encoding: Encoding,
    ) -> Self {
        let mut document = Self::plain(uri, language_id, text, encoding);
        document.version = version;
        document.client_open = client_open;
        if !client_open {
            document.disk_modified = modified(&document.file_name());
        }
        let text = std::mem::take(&mut document.text);
        document.set_text(text);
        document
    }

    /// A document exactly as the server sees it, without any rewrite.
    fn plain(uri: &str, language_id: &str, text: String, encoding: Encoding) -> Self {
        Self {
            uri: uri.to_string(),
            language_id: language_id.to_string(),
            version: 0,
            lines: LineIndex::with_encoding(&text, encoding),
            text,
            transformed: None,
            virtual_lines: None,
            client_open: true,
            disk_modified: None,
            encoding,
            round_trips: OnceCell::new(),
        }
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
        let transformed = match transform::try_transform(&text, &self.file_name(), Mode::Check) {
            Outcome::Rewritten(output) => Some(output),
            Outcome::Unchanged | Outcome::Unparseable => None,
        };
        self.install(text, transformed);
    }

    fn install(&mut self, text: String, transformed: Option<Transformed>) {
        self.virtual_lines = transformed
            .as_ref()
            .map(|output| LineIndex::with_encoding(&output.text, self.encoding));
        self.transformed = transformed;
        self.lines = LineIndex::with_encoding(&text, self.encoding);
        self.text = text;
        self.round_trips = OnceCell::new();
    }

    /// Applies `didChange` content changes. While the result does not parse,
    /// the previous rewrite is carried along through the edits, so a typo does
    /// not turn every overloaded operator in the file into an error.
    fn apply_changes(&mut self, changes: &[Value]) {
        let mut text = self.text.clone();
        let mut carried = self.transformed.clone();
        for change in changes {
            let new_text = change.get("text").and_then(Value::as_str).unwrap_or("");
            let (from, to) = match change.get("range").and_then(as_range) {
                Some((start, end)) => {
                    let index = LineIndex::with_encoding(&text, self.encoding);
                    let from = index.offset(&text, start);
                    (from, index.offset(&text, end).max(from))
                }
                None => match mapping::diff(&text, new_text) {
                    // A full replacement, expressed as the edit it amounts to.
                    Some(edit) => {
                        let (start, end) = (edit.range.start, edit.range.end);
                        let inserted =
                            &new_text[start as usize..new_text.len() - (text.len() - end as usize)];
                        carried = carried.and_then(|output| output.edited(start..end, inserted));
                        text = new_text.to_string();
                        continue;
                    }
                    None => continue,
                },
            };
            carried = carried.and_then(|output| output.edited(from..to, new_text));
            text.replace_range(from as usize..to as usize, new_text);
        }
        let transformed = match transform::try_transform(&text, &self.file_name(), Mode::Check) {
            Outcome::Rewritten(output) => Some(output),
            Outcome::Unchanged => None,
            Outcome::Unparseable => carried,
        };
        self.install(text, transformed);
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

    /// Maps a range the editor sent. A non-empty range keeps whole rewritten
    /// expressions inside it.
    fn range_to_server(&self, start: Position, end: Position) -> (Position, Position) {
        let Some(output) = &self.transformed else {
            return (start, end);
        };
        if start == end {
            let position = self.to_server(start);
            return (position, position);
        }
        let map = &output.map;
        (
            self.server_position(map.to_virtual_boundary(self.offset(start))),
            self.server_position(map.to_virtual_boundary(self.offset(end))),
        )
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

    /// Whether a server position lies strictly inside text the rewrite
    /// inserted, such as a copy of an assignment target.
    fn is_inside_insertion(&self, position: Position) -> bool {
        self.transformed
            .as_ref()
            .is_some_and(|output| output.map.is_inside_insertion(self.server_offset(position)))
    }

    /// Whether a server position lies strictly inside text the rewrite
    /// inserted or replaced, so that it has no exact place in the original.
    fn is_inside_rewrite(&self, position: Position) -> bool {
        self.transformed.as_ref().is_some_and(|output| {
            let offset = self.server_offset(position);
            !output.map.is_clean(offset, offset)
        })
    }
}

/// Turns a document's virtual text back into what the user wrote.
struct DocumentInverter<'a> {
    document: &'a Document,
    file_name: String,
}

impl Inverter for DocumentInverter<'_> {
    fn scaffolding(&self, text: &str) -> usize {
        transform::scaffolding(text)
    }

    fn invert(&self, virtual_text: &str, fresh: &[std::ops::Range<u32>]) -> Option<Inverse> {
        transform::untransform(virtual_text, &self.file_name, fresh)
    }

    fn round_trips(&self, original: &str, virtual_text: &str) -> bool {
        *self.document.round_trips.get_or_init(|| {
            transform::untransform(virtual_text, &self.file_name, &[])
                .is_some_and(|inverse| inverse.text == original)
        })
    }
}

#[derive(Default)]
struct Pending {
    method: String,
    /// The document the request was about.
    key: Option<String>,
    /// For a hover that was redirected to a rewritten operator: its token.
    operator: Option<(Position, Position)>,
    /// The id the editor used, when the server was asked under another one.
    client_id: Option<Value>,
    /// The parameters as sent to the server, to ask again.
    params: Option<Value>,
    /// Signature help: where else to ask, innermost first, in the server's
    /// coordinates.
    retry: Vec<Position>,
    /// Code actions: each diagnostic as sent to the server and as the editor
    /// sent it, so the actions can refer to the editor's own objects.
    diagnostics: Vec<(Value, Value)>,
    /// Answered from a scratch document, so already in the user's coordinates.
    scratch: bool,
    /// The parameters as the editor sent them.
    original: Option<Value>,
}

/// The private project formatting requests are answered in.
#[derive(Default)]
enum Scratch {
    #[default]
    Unused,
    Ready {
        directory: PathBuf,
        /// `document_key` of the directory, with a trailing slash.
        key: String,
        version: i64,
    },
    Failed,
}

#[derive(Default)]
struct State {
    documents: HashMap<String, Document>,
    pending: HashMap<String, Pending>,
    roots: Vec<PathBuf>,
    encoding: Encoding,
    scratch: Scratch,
    /// The code lens command was asked for by the proxy, not the editor.
    lens_command_injected: bool,
    next_id: u64,
    /// Editor request ids the server currently knows under another id.
    redirected: HashMap<String, Value>,
    /// Partial result tokens, with the request each belongs to.
    partial: HashMap<String, (String, Option<String>)>,
    /// Set once the workspace should be scanned for files to shadow.
    scan_requested: bool,
    /// `workspace/*/refresh` requests the editor supports.
    refreshable: Vec<&'static str>,
    /// The editor's messages are held back until the shadow scan is done.
    scan_waiting: bool,
}

/// What a mapping function needs to know about the session.
struct View<'a> {
    documents: &'a HashMap<String, Document>,
    scratch: Option<&'a str>,
    encoding: Encoding,
}

impl State {
    fn view(&self) -> View<'_> {
        View {
            documents: &self.documents,
            scratch: match &self.scratch {
                Scratch::Ready { key, .. } => Some(key.as_str()),
                _ => None,
            },
            encoding: self.encoding,
        }
    }

    fn proxy_id(&mut self) -> Value {
        self.next_id += 1;
        json!(format!("{PROXY_ID_PREFIX}{}", self.next_id))
    }
}

impl View<'_> {
    fn is_scratch(&self, key: &str) -> bool {
        self.scratch.is_some_and(|prefix| key.starts_with(prefix))
    }

    /// The document behind a key: the one the proxy keeps, or the file on
    /// disk, which is what the server reads for documents nobody opened.
    fn source(&self, key: &str, uri: &str) -> Option<Cow<'_, Document>> {
        if let Some(document) = self.documents.get(key) {
            return Some(Cow::Borrowed(document));
        }
        let text = fs::read_to_string(key).ok()?;
        let text = text
            .strip_prefix('\u{feff}')
            .map(str::to_string)
            .unwrap_or(text);
        Some(Cow::Owned(Document::plain(
            uri,
            language_id_for(key),
            text,
            self.encoding,
        )))
    }
}

/// Messages to send on, by direction.
#[derive(Default, Debug, PartialEq)]
struct Routed {
    client: Vec<Value>,
    server: Vec<Value>,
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

/// The key of a file name the server put in a result (completion data).
fn path_key(path: &str) -> String {
    let path = path.replace('\\', "/");
    if cfg!(windows) {
        path.to_ascii_lowercase()
    } else {
        path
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
        .or_else(|| object.get("_vs_textDocument"))
        .and_then(|document| document.get("uri"))
        .or_else(|| object.get("uri"))
        .and_then(Value::as_str)
        .map(document_key)
}

/// The document a request is about.
fn request_key(method: &str, params: &Value) -> Option<String> {
    let uri = params
        .pointer("/textDocument/uri")
        .or_else(|| params.pointer("/_vs_textDocument/uri"))
        .and_then(Value::as_str);
    if let Some(uri) = uri {
        return Some(document_key(uri));
    }
    match method {
        "codeLens/resolve" => params
            .pointer("/data/uri")
            .and_then(Value::as_str)
            .map(document_key),
        "completionItem/resolve" => params
            .pointer("/data/fileName")
            .and_then(Value::as_str)
            .map(path_key),
        "callHierarchy/incomingCalls" | "callHierarchy/outgoingCalls" => params
            .pointer("/item/uri")
            .and_then(Value::as_str)
            .map(document_key),
        _ => None,
    }
}

/// Fields whose edits are carried over by [`map_result_edits`] rather than
/// by plain position mapping.
const EDIT_FIELDS: &[&str] = &[
    "changes",
    "documentChanges",
    "edit",
    "textEdit",
    "additionalTextEdits",
    "textEdits",
    "_vs_textEdit",
];

/// Translates every position in a message going to the server.
fn map_to_server(value: &mut Value, context: Option<&str>, view: &View) {
    if let Some((start, end)) = as_range(value) {
        if let Some(document) = context.and_then(|key| view.documents.get(key)) {
            let (start, end) = document.range_to_server(start, end);
            *value = range_json(start, end);
        }
        return;
    }
    if let Some(position) = as_position(value) {
        if let Some(document) = context.and_then(|key| view.documents.get(key)) {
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
                    map_to_server(child, context, view);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                map_to_server(item, context, view);
            }
        }
        _ => {}
    }
}

/// Translates every position in a message coming from the server, except
/// those in edits (see [`map_result_edits`]). Returns `true` when `value`
/// points into text the user never wrote, or into a scratch document, and
/// should be left out of the result.
fn map_to_client(value: &mut Value, context: Option<&str>, view: &View) -> bool {
    if let Some((start, end)) = as_range(value) {
        if let Some(document) = context.and_then(|key| view.documents.get(key)) {
            let (start, end, synthesized) = document.range_to_client(start, end);
            *value = range_json(start, end);
            return synthesized;
        }
        return false;
    }
    if let Some(position) = as_position(value) {
        if let Some(document) = context.and_then(|key| view.documents.get(key)) {
            *value = position_json(document.to_client(position));
        }
        return false;
    }
    match value {
        Value::Object(object) => {
            let own = context_of(object);
            if own.as_deref().is_some_and(|key| view.is_scratch(key)) {
                return true;
            }
            let context = own.as_deref().or(context);
            let target = object
                .get("targetUri")
                .and_then(Value::as_str)
                .map(document_key);
            if target.as_deref().is_some_and(|key| view.is_scratch(key)) {
                return true;
            }
            let mut drop = false;
            for (key, child) in object.iter_mut() {
                // Diagnostics only appear in results as code actions' own,
                // which are restored from the request instead.
                if key == "data" || key == "diagnostics" || EDIT_FIELDS.contains(&key.as_str()) {
                    continue;
                }
                let child_context = match (&target, key.starts_with("target")) {
                    (Some(target), true) => Some(target.as_str()),
                    _ => context,
                };
                let synthesized = map_to_client(child, child_context, view);
                if synthesized
                    && matches!(
                        key.as_str(),
                        "range" | "location" | "targetSelectionRange" | "_vs_location"
                    )
                {
                    drop = true;
                }
            }
            drop
        }
        Value::Array(items) => {
            items.retain_mut(|item| !map_to_client(item, context, view));
            false
        }
        _ => false,
    }
}

// --- Edits ------------------------------------------------------------------

/// Carries LSP text edits the server made to a document over to the text the
/// user sees. `None` if they cannot be expressed there.
fn map_text_edits(document: &Document, edits: &[Value]) -> Option<Vec<Value>> {
    let mut plain = Vec::with_capacity(edits.len());
    for edit in edits {
        let (start, end) = as_range(edit.get("range")?)?;
        let text = edit.get("newText")?.as_str()?;
        let start = document.server_offset(start);
        let end = document.server_offset(end).max(start);
        plain.push(TextEdit {
            range: start..end,
            text: text.to_string(),
        });
    }
    if document.transformed.is_none()
        && plain
            .iter()
            .all(|edit| transform::scaffolding(&edit.text) == 0)
    {
        return Some(edits.to_vec());
    }
    let identity = SpanMap::default();
    let map = document
        .transformed
        .as_ref()
        .map_or(&identity, |output| &output.map);
    let inverter = DocumentInverter {
        document,
        file_name: document.file_name(),
    };
    let mapped = mapping::map_edits(
        &document.text,
        document.server_text(),
        map,
        &plain,
        &inverter,
    )?;
    Some(
        mapped
            .into_iter()
            .map(|mapped| {
                let mut value = match mapped.source {
                    Some(index) => edits[index].clone(),
                    None => json!({}),
                };
                value["range"] = range_json(
                    document.position(mapped.edit.range.start),
                    document.position(mapped.edit.range.end),
                );
                value["newText"] = json!(mapped.edit.text);
                value
            })
            .collect(),
    )
}

/// Like [`map_text_edits`], but every given edit must survive as itself.
fn map_text_edits_one_to_one(document: &Document, edits: &[Value]) -> Option<Vec<Value>> {
    let mapped = map_text_edits(document, edits)?;
    (mapped.len() == edits.len()).then_some(mapped)
}

fn has_scaffolding(edits: &[Value]) -> bool {
    edits.iter().any(|edit| {
        edit.get("newText")
            .and_then(Value::as_str)
            .is_some_and(|text| transform::scaffolding(text) > 0)
    })
}

/// Edits of one document inside a workspace edit.
fn map_document_edits(uri: &str, edits: &mut Value, view: &View) -> bool {
    let Some(list) = edits.as_array() else {
        return true;
    };
    let key = document_key(uri);
    match view.source(&key, uri) {
        Some(document) => match map_text_edits(&document, list) {
            Some(mapped) => {
                *edits = Value::Array(mapped);
                true
            }
            None => false,
        },
        // Nothing to compare with; only edits without scaffolding are safe.
        None => !has_scaffolding(list),
    }
}

/// Carries a `WorkspaceEdit` over. Returns `false` if any part of it cannot
/// be: the edit must then be dropped as a whole.
fn map_workspace_edit(edit: &mut Map<String, Value>, view: &View) -> bool {
    if let Some(Value::Object(changes)) = edit.get_mut("changes") {
        let mut mapped = Map::new();
        for (uri, mut edits) in std::mem::take(changes) {
            if view.is_scratch(&document_key(&uri)) {
                continue;
            }
            if !map_document_edits(&uri, &mut edits, view) {
                return false;
            }
            mapped.insert(uri, edits);
        }
        *changes = mapped;
    }
    if let Some(Value::Array(changes)) = edit.get_mut("documentChanges") {
        let mut kept = Vec::with_capacity(changes.len());
        for mut change in std::mem::take(changes) {
            let uri = change
                .pointer("/textDocument/uri")
                .or_else(|| change.get("uri"))
                .or_else(|| change.get("oldUri"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let key = document_key(&uri);
            if view.is_scratch(&key) {
                continue;
            }
            if let Some(edits) = change.get_mut("edits") {
                if !map_document_edits(&uri, edits, view) {
                    return false;
                }
                // The editor never saw the proxy's own versions.
                if view
                    .documents
                    .get(&key)
                    .is_some_and(|document| !document.client_open)
                {
                    change["textDocument"]["version"] = Value::Null;
                }
            }
            kept.push(change);
        }
        *changes = kept;
    }
    true
}

/// A completion item's main edit and additional edits are one set.
fn map_item_edits(item: &mut Map<String, Value>, key: Option<&str>, view: &View) -> bool {
    let additional: Vec<Value> = item
        .get("additionalTextEdits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let main = item.get("textEdit").cloned();
    let Some(document) = key.and_then(|key| view.documents.get(key)) else {
        let mut all = additional.clone();
        all.extend(
            main.and_then(|edit| edit.get("newText").cloned())
                .map(|text| json!({ "newText": text })),
        );
        return !has_scaffolding(&all);
    };
    let count = additional.len();
    let split = |mut mapped: Vec<Value>| {
        let main = mapped.pop();
        (main, mapped)
    };
    match main {
        // An `InsertReplaceEdit`: both alternatives must map.
        Some(edit) if edit.get("insert").is_some() => {
            let text = edit.get("newText").cloned().unwrap_or(json!(""));
            let mut alternatives = Vec::new();
            for field in ["insert", "replace"] {
                let mut set = additional.clone();
                set.push(json!({ "range": edit.get(field).cloned().unwrap_or(Value::Null), "newText": text }));
                let Some(mapped) = map_text_edits_one_to_one(document, &set) else {
                    return false;
                };
                alternatives.push(split(mapped));
            }
            let (Some((Some(insert), additional)), Some((Some(replace), _))) =
                (alternatives.first().cloned(), alternatives.get(1).cloned())
            else {
                return false;
            };
            if insert["newText"] != replace["newText"] {
                return false;
            }
            item.insert(
                "textEdit".to_string(),
                json!({ "newText": insert["newText"], "insert": insert["range"], "replace": replace["range"] }),
            );
            if count > 0 {
                item.insert("additionalTextEdits".to_string(), Value::Array(additional));
            }
            true
        }
        Some(edit) => {
            let mut set = additional;
            set.push(edit);
            let Some(mapped) = map_text_edits_one_to_one(document, &set) else {
                return false;
            };
            let (main, additional) = split(mapped);
            if let Some(main) = main {
                item.insert("textEdit".to_string(), main);
            }
            if count > 0 {
                item.insert("additionalTextEdits".to_string(), Value::Array(additional));
            }
            true
        }
        None => match map_text_edits_one_to_one(document, &additional) {
            Some(mapped) => {
                item.insert("additionalTextEdits".to_string(), Value::Array(mapped));
                true
            }
            None => false,
        },
    }
}

/// Carries every edit in a result over to the user's text. Returns `true`
/// when `value` holds edits that cannot be carried over and must be dropped
/// as a whole: a code action, a completion item, a workspace edit.
fn map_result_edits(value: &mut Value, key: Option<&str>, view: &View) -> bool {
    match value {
        Value::Object(object) => {
            if object.contains_key("changes") || object.contains_key("documentChanges") {
                return !map_workspace_edit(object, view);
            }
            let own = context_of(object);
            let key = own.as_deref().or(key);
            if (object.contains_key("textEdit") || object.contains_key("additionalTextEdits"))
                && !map_item_edits(object, key, view)
            {
                return true;
            }
            if let Some(edit) = object.get("_vs_textEdit").cloned() {
                let document = key.and_then(|key| view.documents.get(key));
                match document.map(|document| map_text_edits_one_to_one(document, &[edit])) {
                    Some(Some(mut mapped)) => {
                        object.insert("_vs_textEdit".to_string(), mapped.remove(0));
                    }
                    Some(None) => return true,
                    None => {}
                }
            }
            if let Some(Value::Array(edits)) = object.get("textEdits").cloned() {
                // Inlay hints: a hint without its edit is still a hint.
                match key.and_then(|key| view.documents.get(key)) {
                    Some(document) => match map_text_edits(document, &edits) {
                        Some(mapped) => {
                            object.insert("textEdits".to_string(), Value::Array(mapped));
                        }
                        None => {
                            object.remove("textEdits");
                        }
                    },
                    None if has_scaffolding(&edits) => {
                        object.remove("textEdits");
                    }
                    None => {}
                }
            }
            for (name, child) in object.iter_mut() {
                if matches!(
                    name.as_str(),
                    "data" | "textEdit" | "additionalTextEdits" | "textEdits" | "_vs_textEdit"
                ) {
                    continue;
                }
                if map_result_edits(child, key, view) && name == "edit" {
                    return true;
                }
            }
            false
        }
        Value::Array(items) => {
            items.retain_mut(|item| !map_result_edits(item, key, view));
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
fn drop_legacy_lib_complaints(items: &mut Vec<Value>, key: &str, view: &View) {
    if !items
        .iter()
        .any(|item| diagnostics::is_legacy_lib_complaint(diagnostic_code(item), "tsover"))
    {
        return;
    }
    let text = match view.documents.get(key) {
        Some(document) => document.text.clone(),
        None => match fs::read_to_string(key) {
            Ok(text) => text,
            Err(_) => return,
        },
    };
    let lines = LineIndex::with_encoding(&text, view.encoding);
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

fn rewrite_diagnostics(items: &mut Vec<Value>, key: &str, view: &View) {
    drop_legacy_lib_complaints(items, key, view);
    let Some(document) = view.documents.get(key) else {
        // Related information can still point into rewritten files.
        for diagnostic in items.iter_mut() {
            if let Some(related) = diagnostic.get_mut("relatedInformation") {
                map_to_client(related, Some(key), view);
            }
        }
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
                map_to_client(related, Some(key), view);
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

fn rewrite_diagnostic_report(report: &mut Value, key: &str, view: &View) {
    if let Some(Value::Array(items)) = report.get_mut("items") {
        rewrite_diagnostics(items, key, view);
    }
    if let Some(Value::Object(related)) = report.get_mut("relatedDocuments") {
        for (uri, report) in related.iter_mut() {
            let key = document_key(uri);
            if let Some(Value::Array(items)) = report.get_mut("items") {
                rewrite_diagnostics(items, &key, view);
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

/// Without a scratch document, a formatter would "tidy" the helper call, and
/// those edits make no sense in the original text. Formatting then leaves
/// overloaded expressions alone.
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

// --- Results with structure of their own ------------------------------------

/// A selection range is a chain of ever larger ranges. Rewritten expressions
/// add links the user cannot see (`a satisfies unknown`, the argument list);
/// they map onto their neighbours and are folded away.
fn remap_selection_ranges(result: &mut Value, document: &Document) {
    let Value::Array(items) = result else { return };
    for item in items.iter_mut() {
        let mut chain = Vec::new();
        let mut link = Some(&*item);
        while let Some(current) = link {
            if let Some((start, end)) = current.get("range").and_then(as_range) {
                chain.push((start, end));
            }
            link = current.get("parent");
        }
        let mut mapped: Vec<(Position, Position)> = Vec::with_capacity(chain.len());
        for (start, end) in chain {
            // A node that starts or ends inside rewritten text, such as the
            // helper call in `c = __tsover_add(c, b)`, is no node of the
            // user's code.
            if document.is_inside_rewrite(start) || document.is_inside_rewrite(end) {
                continue;
            }
            let (start, end, synthesized) = document.range_to_client(start, end);
            if synthesized {
                continue;
            }
            match mapped.last() {
                Some(&(inner_start, inner_end))
                    if start > inner_start
                        || end < inner_end
                        || (start, end) == (inner_start, inner_end) => {}
                _ => mapped.push((start, end)),
            }
        }
        let mut rebuilt = Value::Null;
        for (start, end) in mapped.into_iter().rev() {
            let mut link = json!({ "range": range_json(start, end) });
            if !rebuilt.is_null() {
                link["parent"] = rebuilt;
            }
            rebuilt = link;
        }
        *item = rebuilt;
    }
    items.retain(|item| !item.is_null());
}

/// Folding ranges are lines and optional columns rather than positions.
fn remap_folding_ranges(result: &mut Value, document: &Document) {
    let Value::Array(items) = result else { return };
    items.retain_mut(|item| {
        let start = Position {
            line: item["startLine"].as_u64().unwrap_or(0) as u32,
            character: item["startCharacter"].as_u64().unwrap_or(0) as u32,
        };
        let end = Position {
            line: item["endLine"].as_u64().unwrap_or(0) as u32,
            character: item["endCharacter"].as_u64().unwrap_or(0) as u32,
        };
        if document.is_inside_insertion(start) {
            return false;
        }
        let (start, end) = (document.to_client(start), document.to_client(end));
        if (end.line, end.character) < (start.line, start.character) {
            return false;
        }
        item["startLine"] = json!(start.line);
        item["endLine"] = json!(end.line);
        if item.get("startCharacter").is_some() {
            item["startCharacter"] = json!(start.character);
        }
        if item.get("endCharacter").is_some() {
            item["endCharacter"] = json!(end.character);
        }
        true
    });
}

fn is_helper_label(label: &str) -> bool {
    label.contains(transform::SCAFFOLDING_PREFIX)
}

/// Signature help inside an operator expression would show the helper.
/// Returns `false` when the active signature is a helper, and the server
/// should be asked again further out.
fn present_signature_help(result: &mut Value) -> bool {
    let Some(signatures) = result.get("signatures").and_then(Value::as_array).cloned() else {
        return true;
    };
    let is_helper = |signature: &&Value| {
        signature
            .get("label")
            .and_then(Value::as_str)
            .is_some_and(is_helper_label)
    };
    let active = result
        .get("activeSignature")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if signatures.get(active).as_ref().is_some_and(is_helper) {
        return false;
    }
    if signatures.iter().any(|signature| is_helper(&signature)) {
        let before = signatures[..active.min(signatures.len())]
            .iter()
            .filter(is_helper)
            .count();
        let kept: Vec<Value> = signatures
            .iter()
            .filter(|signature| !is_helper(signature))
            .cloned()
            .collect();
        result["signatures"] = Value::Array(kept);
        if result.get("activeSignature").is_some() {
            result["activeSignature"] = json!(active - before);
        }
    }
    true
}

/// Inlay hints for the helpers' parameters, and hints inside copies the
/// rewrite made, are not about anything the user wrote.
fn filter_inlay_hints(result: &mut Value, document: &Document) {
    let (Some(output), Value::Array(hints)) = (&document.transformed, result) else {
        return;
    };
    hints.retain(|hint| {
        let Some(position) = hint.get("position").and_then(as_position) else {
            return true;
        };
        if document.is_inside_insertion(position) {
            return false;
        }
        let label = hint.get("label").map(label_text).unwrap_or_default();
        let parameter = label.trim().trim_end_matches(':').trim();
        if HELPER_PARAMETERS.contains(&parameter) {
            let offset = output.map.to_original(document.server_offset(position));
            return !output.rewrites.iter().any(|rewrite| {
                rewrite.site.left.start == offset || rewrite.site.right.start == offset
            });
        }
        true
    });
}

/// Call hierarchy results pair an item with ranges in some other document.
fn remap_calls(result: &mut Value, incoming: bool, key: Option<&str>, view: &View) {
    let Value::Array(calls) = result else { return };
    calls.retain_mut(|call| {
        let item_field = if incoming { "from" } else { "to" };
        let Some(item) = call.get_mut(item_field) else {
            return false;
        };
        if item
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(is_helper_label)
        {
            return false;
        }
        if map_to_client(item, None, view) {
            return false;
        }
        let ranges_key = if incoming {
            item.get("uri").and_then(Value::as_str).map(document_key)
        } else {
            key.map(str::to_string)
        };
        if let Some(ranges) = call.get_mut("fromRanges") {
            map_to_client(ranges, ranges_key.as_deref(), view);
            if ranges.as_array().is_some_and(Vec::is_empty) {
                return false;
            }
        }
        true
    });
}

/// A references code lens counts locations, some of which may be in copies
/// the rewrite made. The count in the title follows the locations.
fn remap_code_lens(result: &mut Value, key: Option<&str>, view: &View, keep_command: bool) {
    let before = result
        .pointer("/command/arguments/2")
        .and_then(Value::as_array)
        .map(Vec::len);
    map_to_client(result, key, view);
    let after = result
        .pointer("/command/arguments/2")
        .and_then(Value::as_array)
        .map(Vec::len);
    if let (Some(before), Some(after)) = (before, after) {
        if before != after {
            if let Some(title) = result.pointer_mut("/command/title") {
                let text = title.as_str().unwrap_or("").to_string();
                *title = json!(match text.as_str() {
                    _ if after == 1 && text == format!("{before} references") =>
                        "1 reference".to_string(),
                    _ if before == 1 && text == "1 reference" => format!("{after} references"),
                    _ => text.replacen(&before.to_string(), &after.to_string(), 1),
                });
            }
        }
    }
    if !keep_command {
        if let Some(Value::Object(command)) = result.get_mut("command") {
            command.remove("arguments");
            command.insert("command".to_string(), json!(""));
        }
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
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".tsx") {
        "typescriptreact"
    } else if lower.ends_with(".jsx") {
        "javascriptreact"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") || lower.ends_with(".cjs") {
        "javascript"
    } else {
        "typescript"
    }
}

fn strip_bom(text: String) -> String {
    text.strip_prefix('\u{feff}')
        .map(str::to_string)
        .unwrap_or(text)
}

/// Reads a file from disk if rewriting it would change anything.
fn read_rewritable(path: &str) -> Option<String> {
    if !transform::is_supported_file(path) {
        return None;
    }
    let text = strip_bom(fs::read_to_string(path).ok()?);
    transform::transform(&text, path, Mode::Check).map(|_| text)
}

fn modified(path: &str) -> Option<SystemTime> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn did_open_text(uri: &str, language_id: &str, version: i64, text: &str) -> Value {
    notification(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": uri, "languageId": language_id, "version": version, "text": text,
        } }),
    )
}

fn did_open(document: &Document) -> Value {
    did_open_text(
        &document.uri,
        &document.language_id,
        document.version,
        document.server_text(),
    )
}

fn did_close(uri: &str) -> Value {
    notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": uri } }),
    )
}

fn did_change(document: &Document) -> Value {
    notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": document.uri, "version": document.version },
            "contentChanges": [{ "text": document.server_text() }],
        }),
    )
}

/// A subset of `.gitignore`: one pattern per line, `*`, `?` and `**`, a
/// trailing `/` for directories and a leading or inner `/` to anchor.
/// Negations are not supported and are skipped.
struct Ignore {
    base: PathBuf,
    patterns: Vec<IgnorePattern>,
}

struct IgnorePattern {
    glob: String,
    directory_only: bool,
    anchored: bool,
}

impl Ignore {
    fn load(directory: &Path) -> Option<Self> {
        let text = fs::read_to_string(directory.join(".gitignore")).ok()?;
        let patterns: Vec<IgnorePattern> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('!'))
            .map(|line| {
                let directory_only = line.ends_with('/');
                let line = line.trim_end_matches('/');
                let anchored = line.contains('/');
                IgnorePattern {
                    glob: line.trim_start_matches('/').to_string(),
                    directory_only,
                    anchored,
                }
            })
            .filter(|pattern| !pattern.glob.is_empty())
            .collect();
        (!patterns.is_empty()).then(|| Self {
            base: directory.to_path_buf(),
            patterns,
        })
    }

    fn matches(&self, path: &Path, is_directory: bool) -> bool {
        let Ok(relative) = path.strip_prefix(&self.base) else {
            return false;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        let name = relative.rsplit('/').next().unwrap_or(&relative);
        self.patterns.iter().any(|pattern| {
            (is_directory || !pattern.directory_only)
                && if pattern.anchored {
                    glob_matches(&pattern.glob, &relative)
                } else {
                    glob_matches(&pattern.glob, name)
                }
        })
    }
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    fn matches(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) if rest.first() == Some(&b'*') => {
                let rest = rest[1..].strip_prefix(b"/").unwrap_or(&rest[1..]);
                (0..=text.len()).any(|skip| matches(rest, &text[skip..]))
            }
            Some((b'*', rest)) => (0..=text.len())
                .take_while(|&skip| skip == 0 || text[skip - 1] != b'/')
                .any(|skip| matches(rest, &text[skip..])),
            Some((b'?', rest)) => {
                text.first().is_some_and(|&c| c != b'/') && matches(rest, &text[1..])
            }
            Some((&c, rest)) => text.first() == Some(&c) && matches(rest, &text[1..]),
        }
    }
    matches(pattern.as_bytes(), text.as_bytes())
}

fn collect_sources(
    directory: &Path,
    ignores: &mut Vec<Ignore>,
    budget: &mut usize,
    found: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let pushed = match Ignore::load(directory) {
        Some(ignore) => {
            ignores.push(ignore);
            true
        }
        None => false,
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            break;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if !name.starts_with('.')
                && !SKIPPED_DIRECTORIES.contains(&name.as_ref())
                && !ignores.iter().any(|ignore| ignore.matches(&path, true))
            {
                collect_sources(&path, ignores, budget, found);
            }
        } else if kind.is_file()
            && transform::is_supported_file(&name)
            && !ignores.iter().any(|ignore| ignore.matches(&path, false))
        {
            *budget -= 1;
            found.push(path);
        }
    }
    if pushed {
        ignores.pop();
    }
}

/// Files under the workspace roots that need a shadow, ready to be opened.
/// Runs without the state lock: it reads files.
fn scan_workspace(roots: &[PathBuf], encoding: Encoding) -> Vec<Document> {
    let mut found = Vec::new();
    let mut budget = MAX_SCANNED_FILES;
    for root in roots {
        collect_sources(root, &mut Vec::new(), &mut budget, &mut found);
    }
    found
        .into_iter()
        .filter_map(|path| {
            let metadata = fs::metadata(&path).ok()?;
            if metadata.len() > MAX_SCANNED_FILE_SIZE {
                return None;
            }
            let path_text = path.to_string_lossy().replace('\\', "/");
            let stamp = metadata.modified().ok();
            let text = strip_bom(fs::read_to_string(&path).ok()?);
            if !transform::may_contain_scope(&text) {
                return None;
            }
            let mut document = Document::new(
                &path_to_uri(&path),
                language_id_for(&path_text),
                0,
                text,
                false,
                encoding,
            );
            document.disk_modified = stamp;
            document.transformed.is_some().then_some(document)
        })
        .collect()
}

/// Opens shadows found by a scan, unless the editor got there first.
fn install_shadows(state: &mut State, shadows: Vec<Document>) -> Vec<Value> {
    let mut messages = Vec::new();
    for document in shadows {
        let key = document_key(&document.uri);
        if state.documents.contains_key(&key) {
            continue;
        }
        messages.push(did_open(&document));
        state.documents.insert(key, document);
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
            let document =
                Document::new(uri, language_id_for(&path), 0, text, false, state.encoding);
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

// --- Scratch documents ------------------------------------------------------

/// Creates the scratch project on first use: a directory of its own, with a
/// tsconfig that keeps it from loading anything but the scratch file.
fn create_scratch() -> Option<PathBuf> {
    let directory = std::env::temp_dir().join(scratch_name());
    fs::create_dir_all(&directory).ok()?;
    let files: Vec<String> = SCRATCH_EXTENSIONS
        .iter()
        .map(|extension| format!("format.{extension}"))
        .collect();
    for file in &files {
        fs::write(directory.join(file), "").ok()?;
    }
    let config = json!({
        "compilerOptions": {
            "noLib": true, "noResolve": true, "types": [], "allowJs": true,
            "checkJs": false, "noEmit": true, "jsx": "preserve", "skipLibCheck": true,
        },
        "files": files,
    });
    fs::write(
        directory.join("tsconfig.json"),
        serde_json::to_vec_pretty(&config).ok()?,
    )
    .ok()?;
    Some(directory)
}

/// The scratch directory's name, unique to this proxy. The server's logs
/// spell the directory in more than one way, so this is what to look for.
fn scratch_name() -> String {
    format!("tsover-lsp-{}", std::process::id())
}

/// A fresh scratch document for a document's kind: its URI and version.
fn scratch_for(state: &mut State, document_file: &str) -> Option<(String, i64)> {
    if matches!(state.scratch, Scratch::Unused) {
        state.scratch = match create_scratch() {
            Some(directory) => Scratch::Ready {
                key: format!("{}/", document_key(&path_to_uri(&directory))),
                directory,
                version: 0,
            },
            None => Scratch::Failed,
        };
    }
    let Scratch::Ready {
        directory, version, ..
    } = &mut state.scratch
    else {
        return None;
    };
    let lower = document_file.to_ascii_lowercase();
    let extension = SCRATCH_EXTENSIONS
        .iter()
        .find(|extension| lower.ends_with(&format!(".{extension}")))
        .unwrap_or(&"ts");
    *version += 1;
    Some((
        path_to_uri(&directory.join(format!("format.{extension}"))),
        *version,
    ))
}

fn remove_scratch(state: &State) {
    if let Scratch::Ready { directory, .. } = &state.scratch {
        let _ = fs::remove_dir_all(directory);
    }
}

// --- Client to server -------------------------------------------------------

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

/// Where signature help should be asked for instead, when the cursor is in an
/// operator expression: in front of each enclosing helper call, innermost
/// first.
fn signature_help_fallbacks(document: &Document, position: Position) -> Vec<Position> {
    let Some(output) = &document.transformed else {
        return Vec::new();
    };
    let offset = document.offset(position);
    let mut enclosing: Vec<&transform::Rewrite> = output
        .rewrites
        .iter()
        .filter(|rewrite| {
            rewrite.site.expression.start <= offset && offset <= rewrite.site.expression.end
        })
        .collect();
    enclosing.sort_by_key(|rewrite| rewrite.site.expression.end - rewrite.site.expression.start);
    enclosing
        .into_iter()
        .map(|rewrite| document.server_position(rewrite.helper.start))
        .collect()
}

/// Handles one message from the editor. Returns what to send to the server.
fn from_client(state: &mut State, mut message: Value) -> Vec<Value> {
    let Some(method) = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        // A response to a request the server made, or to one of the proxy's.
        let own = message
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with(PROXY_ID_PREFIX));
        return if own { Vec::new() } else { vec![message] };
    };
    let uri = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .map(str::to_string);
    let key = message
        .get("params")
        .and_then(|params| request_key(&method, params));

    match method.as_str() {
        "initialize" => {
            if let Some(params) = message.get_mut("params") {
                state.roots = workspace_roots(params);
                state.refreshable = [
                    ("diagnostics", "workspace/diagnostic/refresh"),
                    ("inlayHint", "workspace/inlayHint/refresh"),
                    ("semanticTokens", "workspace/semanticTokens/refresh"),
                    ("codeLens", "workspace/codeLens/refresh"),
                ]
                .into_iter()
                .filter(|(feature, _)| {
                    params
                        .pointer(&format!("/capabilities/workspace/{feature}/refreshSupport"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .map(|(_, method)| method)
                .collect();
                // Resolved code lenses only list their locations when the
                // editor names a command to show them with.
                if params
                    .pointer("/initializationOptions/codeLensShowLocationsCommandName")
                    .is_none_or(Value::is_null)
                {
                    if !params
                        .get("initializationOptions")
                        .is_some_and(Value::is_object)
                    {
                        params["initializationOptions"] = json!({});
                    }
                    params["initializationOptions"]["codeLensShowLocationsCommandName"] =
                        json!(LOCATIONS_COMMAND);
                    state.lens_command_injected = true;
                }
            }
        }
        "initialized" => {
            state.scan_requested = true;
            return vec![message];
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
                state.encoding,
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
            document.apply_changes(&changes);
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
        "$/cancelRequest" => {
            if let Some(id) = message.pointer("/params/id").map(Value::to_string) {
                if let Some(server_id) = state.redirected.get(&id) {
                    message["params"]["id"] = server_id.clone();
                }
            }
            return vec![message];
        }
        _ => {}
    }

    let mut messages = Vec::new();
    if method == "textDocument/diagnostic" {
        refresh_stale_shadows(state, &mut messages);
    }
    let mut pending = Pending {
        method: method.clone(),
        key: key.clone(),
        ..Pending::default()
    };
    let document = key.as_ref().and_then(|key| state.documents.get(key));
    let rewritten = document.filter(|document| document.transformed.is_some());

    if let (
        "textDocument/formatting"
        | "textDocument/rangeFormatting"
        | "textDocument/onTypeFormatting",
        Some(document),
        Some(id),
    ) = (method.as_str(), rewritten, message.get("id"))
    {
        // Formatting is answered for the text the user wrote, from a copy of
        // it that exists on the server only for the length of this request.
        let (text, language_id, file_name) = (
            document.text.clone(),
            document.language_id.clone(),
            document.file_name(),
        );
        let id = id.to_string();
        if let Some((scratch, version)) = scratch_for(state, &file_name) {
            message["params"]["textDocument"]["uri"] = json!(scratch);
            pending.scratch = true;
            state.pending.insert(id, pending);
            messages.push(did_open_text(&scratch, &language_id, version, &text));
            messages.push(message);
            messages.push(did_close(&scratch));
            return messages;
        }
    }

    let document = key.as_ref().and_then(|key| state.documents.get(key));
    if method == "textDocument/hover" {
        // Hovering an operator the proxy rewrote asks about the helper call.
        if let (Some(document), Some(position)) = (
            document,
            message.pointer("/params/position").and_then(as_position),
        ) {
            if let Some(output) = &document.transformed {
                if let Some(rewrite) = output.rewrite_at_token(document.offset(position)) {
                    pending.operator = Some((
                        document.position(rewrite.site.token.start),
                        document.position(rewrite.site.token.end),
                    ));
                    let target = document.server_position(rewrite.helper.start);
                    message["params"]["position"] = position_json(target);
                }
            }
        }
    }
    if method == "textDocument/signatureHelp" {
        if let (Some(document), Some(position)) = (
            document,
            message.pointer("/params/position").and_then(as_position),
        ) {
            pending.retry = signature_help_fallbacks(document, position);
        }
    }
    let client_diagnostics = message
        .pointer("/params/context/diagnostics")
        .cloned()
        .unwrap_or(Value::Null);

    if method == "completionItem/resolve" {
        pending.original = message.get("params").cloned();
    }
    if pending.operator.is_none() {
        let view = state.view();
        if let Some(params) = message.get_mut("params") {
            map_to_server(params, key.as_deref(), &view);
        }
    }
    if let (Value::Array(client), Some(Value::Array(server))) = (
        client_diagnostics,
        message.pointer("/params/context/diagnostics"),
    ) {
        pending.diagnostics = server.iter().cloned().zip(client).collect();
    }
    if let Some(token) = message.pointer("/params/partialResultToken") {
        state
            .partial
            .insert(token.to_string(), (method.clone(), key.clone()));
    }
    if let Some(id) = message.get("id") {
        pending.params = message.get("params").cloned();
        state.pending.insert(id.to_string(), pending);
    }
    messages.push(message);
    messages
}

// --- Server to client -------------------------------------------------------

fn error_response(id: Value, text: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": REQUEST_FAILED, "message": text } })
}

/// Code actions refer to the diagnostics they fix. Give back the editor's own
/// objects rather than a round trip through the server's coordinates.
fn restore_action_diagnostics(result: &mut Value, pending: &Pending, view: &View) {
    let Value::Array(actions) = result else {
        return;
    };
    for action in actions {
        let Some(Value::Array(items)) = action.get_mut("diagnostics") else {
            continue;
        };
        for item in items.iter_mut() {
            match pending
                .diagnostics
                .iter()
                .find(|(server, _)| server == item)
            {
                Some((_, client)) => *item = client.clone(),
                None => {
                    map_to_client(item, pending.key.as_deref(), view);
                }
            }
        }
    }
}

/// Maps the result of a request in place. Returns what to tell the editor
/// instead, if the result cannot be mapped.
fn map_result(
    result: &mut Value,
    pending: &Pending,
    view: &View,
    keep_lens_command: bool,
) -> Option<String> {
    let key = pending.key.as_deref();
    let document = key.and_then(|key| view.documents.get(key));
    match pending.method.as_str() {
        "textDocument/formatting"
        | "textDocument/rangeFormatting"
        | "textDocument/onTypeFormatting" => {
            if pending.scratch {
                return None;
            }
            if let Some(document) = document {
                drop_edits_in_rewritten_code(result, document);
            }
        }
        "textDocument/diagnostic" => {
            if let Some(key) = key {
                rewrite_diagnostic_report(result, key, view);
            }
            return None;
        }
        "workspace/diagnostic" => {
            if let Some(Value::Array(reports)) = result.get_mut("items") {
                for report in reports {
                    let Some(key) = report.get("uri").and_then(Value::as_str).map(document_key)
                    else {
                        continue;
                    };
                    rewrite_diagnostic_report(report, &key, view);
                }
            }
            return None;
        }
        "textDocument/semanticTokens/full" | "textDocument/semanticTokens/range" => {
            if let Some(document) = document {
                remap_semantic_tokens(result, document);
            }
            return None;
        }
        "textDocument/completion" => {
            // The helpers are an implementation detail.
            if let Some(items) = completion_items(result) {
                items.retain(|item| {
                    !item
                        .get("label")
                        .and_then(Value::as_str)
                        .is_some_and(|label| label.starts_with(transform::SCAFFOLDING_PREFIX))
                });
            }
        }
        "textDocument/inlayHint" => {
            if let Some(document) = document {
                filter_inlay_hints(result, document);
            }
        }
        "codeLens/resolve" => {
            remap_code_lens(result, key, view, keep_lens_command);
            return None;
        }
        "callHierarchy/incomingCalls" | "callHierarchy/outgoingCalls" => {
            remap_calls(result, pending.method.ends_with("incomingCalls"), key, view);
            return None;
        }
        "textDocument/selectionRange" => {
            if let Some(document) = document {
                remap_selection_ranges(result, document);
            }
            return None;
        }
        "textDocument/foldingRange" => {
            if let Some(document) = document {
                remap_folding_ranges(result, document);
            }
            return None;
        }
        "workspace/symbol" | "textDocument/prepareCallHierarchy" => {
            if let Value::Array(items) = result {
                items.retain(|item| {
                    !item
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(is_helper_label)
                });
            }
        }
        _ => {}
    }

    if let Some(token) = pending.operator {
        present_operator_hover(result, token);
        return None;
    }
    if pending.method == "textDocument/codeAction" {
        restore_action_diagnostics(result, pending, view);
    }
    if map_result_edits(result, key, view) {
        return Some(match pending.method.as_str() {
            "textDocument/rename" => {
                "tsover: this rename would change code that only exists in the rewritten text"
                    .to_string()
            }
            _ => String::new(),
        });
    }
    if map_to_client(result, key, view) {
        *result = Value::Null;
    }
    None
}

/// Handles one message from the server.
fn from_server(state: &mut State, mut message: Value) -> Routed {
    let mut routed = Routed::default();
    if let Some(method) = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let view = state.view();
        match method.as_str() {
            "textDocument/publishDiagnostics" => {
                let Some(key) = message
                    .pointer("/params/uri")
                    .and_then(Value::as_str)
                    .map(document_key)
                else {
                    return routed;
                };
                // Nobody is looking at a document only the proxy opened.
                if view.is_scratch(&key)
                    || view
                        .documents
                        .get(&key)
                        .is_some_and(|document| !document.client_open)
                {
                    return routed;
                }
                if let Some(Value::Array(items)) = message.pointer_mut("/params/diagnostics") {
                    rewrite_diagnostics(items, &key, &view);
                }
            }
            // The server logs every project it loads, the scratch one too.
            "window/logMessage"
                if view.scratch.is_some()
                    && message
                        .pointer("/params/message")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(&scratch_name())) =>
            {
                return routed;
            }
            "workspace/applyEdit" => {
                let mapped = match message.pointer_mut("/params/edit") {
                    Some(Value::Object(edit)) => map_workspace_edit(edit, &view),
                    _ => true,
                };
                if !mapped {
                    if let Some(id) = message.get("id") {
                        routed.server.push(json!({ "jsonrpc": "2.0", "id": id, "result": {
                            "applied": false,
                            "failureReason": "tsover: the edit changes code that only exists in the rewritten text",
                        } }));
                    }
                    return routed;
                }
            }
            "$/progress" => {
                let token = message.pointer("/params/token").map(Value::to_string);
                let request = token.and_then(|token| state.partial.get(&token).cloned());
                if let (Some((method, key)), Some(value)) =
                    (request, message.pointer_mut("/params/value"))
                {
                    let pending = Pending {
                        method,
                        key,
                        ..Pending::default()
                    };
                    map_result(value, &pending, &view, true);
                }
            }
            _ => {
                if let Some(params) = message.get_mut("params") {
                    map_to_client(params, None, &view);
                }
            }
        }
        routed.client.push(message);
        return routed;
    }

    let Some(id) = message.get("id").cloned() else {
        routed.client.push(message);
        return routed;
    };
    let Some(mut pending) = state.pending.remove(&id.to_string()) else {
        // Not an answer to anything the editor asked through the proxy.
        routed.client.push(message);
        return routed;
    };
    let client_id = pending.client_id.take().unwrap_or(id);
    state.redirected.remove(&client_id.to_string());
    message["id"] = client_id.clone();
    if let Some(token) = pending
        .params
        .as_ref()
        .and_then(|params| params.get("partialResultToken"))
    {
        state.partial.remove(&token.to_string());
    }
    let Some(result) = message.get_mut("result") else {
        routed.client.push(message);
        return routed;
    };

    match pending.method.as_str() {
        "initialize" => {
            if result.pointer("/capabilities/positionEncoding") == Some(&json!("utf-8")) {
                state.encoding = Encoding::Utf8;
            }
            // Delta-encoded semantic tokens cannot be remapped statelessly.
            if let Some(full) = result.pointer_mut("/capabilities/semanticTokensProvider/full") {
                if full.is_object() {
                    *full = json!(true);
                }
            }
            routed.client.push(message);
            return routed;
        }
        "textDocument/signatureHelp" if !result.is_null() && !present_signature_help(result) => {
            // The active call is a helper: ask again in front of it.
            if !pending.retry.is_empty() {
                let next = pending.retry.remove(0);
                let server_id = state.proxy_id();
                let mut params = pending.params.clone().unwrap_or(Value::Null);
                params["position"] = position_json(next);
                routed.server.push(json!({
                    "jsonrpc": "2.0", "id": server_id, "method": "textDocument/signatureHelp", "params": params,
                }));
                state
                    .redirected
                    .insert(client_id.to_string(), server_id.clone());
                state.pending.insert(
                    server_id.to_string(),
                    Pending {
                        client_id: Some(client_id),
                        params: Some(params),
                        ..pending
                    },
                );
                return routed;
            }
            *result = Value::Null;
            routed.client.push(message);
            return routed;
        }
        _ => {}
    }

    let view = state.view();
    if let Some(problem) = map_result(result, &pending, &view, !state.lens_command_injected) {
        match pending.method.as_str() {
            "textDocument/rename" => message = error_response(client_id, &problem),
            // Resolving adds nothing then: the item stays as the editor has it.
            "completionItem/resolve" => {
                if let Some(item) = pending.original.take() {
                    message["result"] = item;
                }
            }
            _ => message["result"] = Value::Null,
        }
    }
    routed.client.push(message);
    routed
}

// --- Running ----------------------------------------------------------------

/// Waits for the server to exit, and makes sure it does.
fn reap(child: &Mutex<Child>, grace: Duration) -> i32 {
    let deadline = Instant::now() + grace;
    loop {
        if let Ok(Some(status)) = child.lock().unwrap().try_wait() {
            return status.code().unwrap_or(1);
        }
        if Instant::now() >= deadline {
            let mut child = child.lock().unwrap();
            let _ = child.kill();
            return child
                .wait()
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(1);
        }
        thread::sleep(Duration::from_millis(20));
    }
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
    let child = Arc::new(Mutex::new(child));
    let state = Arc::new(Mutex::new(State::default()));

    // Everything for the server goes through one queue, in the order it was
    // decided on while holding the state lock. `None` closes the server's input.
    let (to_server, server_queue) = mpsc::channel::<Option<Value>>();
    let writer = thread::spawn(move || {
        while let Ok(Some(message)) = server_queue.recv() {
            if rpc::write_message(&mut server_in, &message).is_err() {
                break;
            }
        }
    });

    let forwarder = {
        let state = Arc::clone(&state);
        let child = Arc::clone(&child);
        let to_server = to_server.clone();
        thread::spawn(move || {
            let stdout = io::stdout();
            while let Ok(Some(message)) = rpc::read_message(&mut server_out) {
                let routed = {
                    let mut state = state.lock().unwrap();
                    let routed = from_server(&mut state, message);
                    for message in routed.server.iter().cloned() {
                        let _ = to_server.send(Some(message));
                    }
                    routed
                };
                for message in &routed.client {
                    if rpc::write_message(&mut stdout.lock(), message).is_err() {
                        break;
                    }
                }
            }
            // The server is gone, after `exit` or not: so is the proxy. The
            // editor learns about it from the proxy's own exit.
            let code = reap(&child, EXIT_GRACE);
            remove_scratch(&state.lock().unwrap());
            let _ = io::stdout().flush();
            std::process::exit(code);
        })
    };

    let mut client_in = BufReader::new(io::stdin().lock());
    while let Ok(Some(message)) = rpc::read_message(&mut client_in) {
        let mut state_guard = state.lock().unwrap();
        for message in from_client(&mut state_guard, message) {
            let _ = to_server.send(Some(message));
        }
        if std::mem::take(&mut state_guard.scan_requested) {
            let (roots, encoding) = (state_guard.roots.clone(), state_guard.encoding);
            state_guard.scan_waiting = true;
            drop(state_guard);
            let (done, finished) = mpsc::channel();
            let scan = {
                let (state, to_server) = (Arc::clone(&state), to_server.clone());
                thread::spawn(move || {
                    let shadows = scan_workspace(&roots, encoding);
                    let mut state = state.lock().unwrap();
                    let opened = install_shadows(&mut state, shadows);
                    let any = !opened.is_empty();
                    for message in opened {
                        let _ = to_server.send(Some(message));
                    }
                    if !state.scan_waiting && any {
                        // Answers given before the shadows existed are stale.
                        let methods = state.refreshable.clone();
                        let ids: Vec<Value> = methods.iter().map(|_| state.proxy_id()).collect();
                        drop(state);
                        let stdout = io::stdout();
                        for (method, id) in methods.into_iter().zip(ids) {
                            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method });
                            let _ = rpc::write_message(&mut stdout.lock(), &request);
                        }
                    }
                    let _ = done.send(());
                })
            };
            let _ = finished.recv_timeout(SCAN_WAIT);
            state.lock().unwrap().scan_waiting = false;
            drop(scan);
        }
    }
    // The editor is gone, or closed its end after `exit`: let the server
    // finish up, but not forever.
    let _ = to_server.send(None);
    let _ = writer.join();
    let code = reap(&child, EXIT_GRACE);
    remove_scratch(&state.lock().unwrap());
    drop(forwarder);
    code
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
        .client
        .remove(0);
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
        .client
        .remove(0);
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
        .client
        .remove(0);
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
        .client
        .remove(0);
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
        .client
        .remove(0);
        assert_eq!(reply["result"]["items"], json!([{ "label": "x" }]));
    }

    #[test]
    fn the_scan_skips_dependencies_build_output_and_ignored_files() {
        let root = std::env::temp_dir().join(format!("tsover-scan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let files = [
            "src/a.ts",
            "src/b.tsx",
            "src/types.d.ts",
            "src/plain.js",
            "node_modules/pkg/index.ts",
            "dist/a.ts",
            ".cache/a.ts",
            "generated/a.ts",
            "src/schema.gen.ts",
            "src/nested/generated/kept.ts",
            "packages/app/src/c.ts",
            "packages/app/local/d.ts",
        ];
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "'use tsover';\nexport const x = 1 + 2;\n").unwrap();
        }
        fs::write(
            root.join(".gitignore"),
            "# build\n/generated/\n*.gen.ts\n!keep.gen.ts\n",
        )
        .unwrap();
        fs::write(root.join("packages/app/.gitignore"), "local\n").unwrap();

        let (mut found, mut budget) = (Vec::new(), usize::MAX);
        collect_sources(&root, &mut Vec::new(), &mut budget, &mut found);
        let mut found: Vec<String> = found
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                "packages/app/src/c.ts",
                "src/a.ts",
                "src/b.tsx",
                "src/nested/generated/kept.ts"
            ]
        );

        let shadows = scan_workspace(std::slice::from_ref(&root), Encoding::Utf16);
        assert_eq!(shadows.len(), 4);
        let _ = fs::remove_dir_all(&root);
    }

    /// Applies LSP edits with ASCII-only text to a text.
    fn apply_lsp(text: &str, edits: &Value) -> String {
        let index = LineIndex::new(text);
        let edits: Vec<TextEdit> = edits
            .as_array()
            .unwrap()
            .iter()
            .map(|edit| {
                let (start, end) = as_range(&edit["range"]).unwrap();
                TextEdit {
                    range: index.offset(text, start)..index.offset(text, end),
                    text: edit["newText"].as_str().unwrap().to_string(),
                }
            })
            .collect();
        crate::mapping::apply_edits(text, &edits).unwrap()
    }

    /// The edit a server would write over the whole helper call.
    fn over_helper(state: &State, new_text: &str) -> Value {
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let text = document.server_text();
        let start = text.find("__tsover_add(").unwrap() as u32;
        let end = text.find(";\nc.x").unwrap() as u32;
        json!({
            "range": range_json(document.server_position(start), document.server_position(end)),
            "newText": new_text,
        })
    }

    /// The edit a server would write over only the start of the helper call.
    fn into_helper(state: &State) -> Value {
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let helper = document.transformed.as_ref().unwrap().rewrites[0]
            .helper
            .clone();
        json!({
            "range": range_json(document.server_position(helper.start), document.server_position(helper.start + 13)),
            "newText": "",
        })
    }

    #[test]
    fn server_edits_come_back_as_operators_or_not_at_all() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let rewritten = over_helper(
            &state,
            "__tsover_mul(a satisfies unknown , b satisfies unknown)",
        );
        let routed = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": "s1", "method": "workspace/applyEdit", "params": {
                "edit": { "changes": { "file:///p/a.ts": [rewritten] } },
            } }),
        );
        assert!(routed.server.is_empty());
        let edits = &routed.client[0]["params"]["edit"]["changes"]["file:///p/a.ts"];
        assert_eq!(apply_lsp(SOURCE, edits), SOURCE.replace("a + b", "a * b"));

        // Half a helper call has no counterpart in the user's text: the
        // server hears that nothing was applied, the editor hears nothing.
        let broken = into_helper(&state);
        let routed = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": "s2", "method": "workspace/applyEdit", "params": {
                "edit": { "documentChanges": [{
                    "textDocument": { "uri": "file:///p/a.ts", "version": 1 },
                    "edits": [{ "range": range_json(Position { line: 0, character: 0 }, Position { line: 0, character: 0 }), "newText": "// ok\n" }, broken],
                }] },
            } }),
        );
        assert!(routed.client.is_empty(), "{:?}", routed.client);
        assert_eq!(routed.server[0]["id"], "s2");
        assert_eq!(routed.server[0]["result"]["applied"], false);
    }

    #[test]
    fn a_rename_that_cannot_be_mapped_is_an_error() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "textDocument/rename", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 2, "character": 0 }, "newName": "d",
            } }),
        );
        let broken = into_helper(&state);
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "result": { "changes": { "file:///p/a.ts": [broken] } } }),
        )
        .client
        .remove(0);
        assert_eq!(reply["id"], 3);
        assert!(reply.get("result").is_none(), "{reply}");
        assert_eq!(reply["error"]["code"], REQUEST_FAILED);
    }

    #[test]
    fn code_actions_whose_edits_cannot_be_mapped_are_dropped() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "textDocument/codeAction", "params": {
                "textDocument": { "uri": "file:///p/a.ts" },
                "range": { "start": { "line": 1, "character": 10 }, "end": { "line": 1, "character": 15 } },
                "context": { "diagnostics": [] },
            } }),
        );
        let (good, broken) = (
            over_helper(
                &state,
                "__tsover_sub(a satisfies unknown , b satisfies unknown)",
            ),
            into_helper(&state),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 4, "result": [
                { "title": "broken", "kind": "quickfix", "edit": { "changes": { "file:///p/a.ts": [broken] } } },
                { "title": "good", "kind": "quickfix", "edit": { "changes": { "file:///p/a.ts": [good] } } },
            ] }),
        )
        .client
        .remove(0);
        let actions = reply["result"].as_array().unwrap();
        assert_eq!(actions.len(), 1, "{reply}");
        assert_eq!(actions[0]["title"], "good");
        let edits = &actions[0]["edit"]["changes"]["file:///p/a.ts"];
        assert_eq!(apply_lsp(SOURCE, edits), SOURCE.replace("a + b", "a - b"));
    }
}
