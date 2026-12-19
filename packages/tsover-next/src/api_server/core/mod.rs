//! What the `--api` proxy does with requests, independent of the transport.
//!
//! Every snapshot the client sees that contains a file with an operator scope
//! is really two snapshots on the server:
//!
//! * the *plain* one, created exactly as the client asked, which holds the text
//!   the user wrote. Syntax trees and JavaScript come from it.
//! * the *checked* one, derived from the plain one by a file system layer with
//!   the rewritten text of every file that has an operator scope. Its handle is
//!   the one the client gets, so every query that needs the type checker runs
//!   against the rewrite.
//!
//! Positions, node handles and source-file identities of rewritten files are
//! translated between the two on the way in and out. A snapshot without
//! rewritten files is not paired, and requests about it pass through untouched.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use serde_json::{json, Map, Value};

use super::encoded::{self, Decoded, Offsets, Pairing};
use super::wire;

mod files;
mod nodes;
mod output;
mod snapshots;
use crate::diagnostics::{self, FileContext, Severity};
use crate::transform::{self, Mode, Transformed};

/// A result as the server produced it: JSON, or an encoded source file (the
/// synchronous protocol sends those as raw bytes).
#[derive(Debug)]
pub enum Payload {
    Json(Value),
    Binary(Vec<u8>),
}

impl Payload {
    /// The JSON form, as results appear inside `batchRequests` and on the
    /// asynchronous protocol.
    pub fn into_json(self) -> Value {
        match self {
            Payload::Json(value) => value,
            Payload::Binary(bytes) if bytes.is_empty() => Value::Null,
            Payload::Binary(bytes) => json!({ "data": wire::base64_encode(&bytes) }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }
}

/// The stock server, as seen by the proxy.
pub trait Upstream {
    fn call(&self, method: &str, params: &Value) -> Result<Payload, RpcError>;
}

/// Methods whose result is an encoded syntax tree (`isSourceFileResponseMethod`).
pub fn returns_source_file(method: &str) -> bool {
    matches!(
        method,
        "createSourceFile"
            | "createSourceFileFromFile"
            | "getSourceFile"
            | "getCachedSourceFile"
            | "getConfigSourceFile"
            | "typeToTypeNode"
            | "symbolToEntityName"
            | "symbolToExpression"
            | "symbolToParameterDeclaration"
            | "typeParameterToDeclaration"
            | "indexInfoToIndexSignatureDeclaration"
            | "signatureToSignatureDeclaration"
    )
}

/// Requests that address a source file by its exact identity and do not
/// involve a checker. The client only ever holds the identity of the file as
/// the user wrote it, so these are answered with that file.
const BY_IDENTITY: &[&str] = &[
    "getCachedSourceFile",
    "retainSourceFile",
    "releaseSourceFile",
    "printNode",
];

const DIAGNOSTIC_METHODS: &[&str] = &[
    "getSyntacticDiagnostics",
    "getBindDiagnostics",
    "getSemanticDiagnostics",
    "getSuggestionDiagnostics",
    "getDeclarationDiagnostics",
    "getProgramDiagnostics",
    "getGlobalDiagnostics",
    "getConfigFileParsingDiagnostics",
];

const EMIT_ALL: u64 = 0;
const EMIT_JS: u64 = 1;
const EMIT_DTS: u64 = 2;

pub enum Route {
    /// Forward unchanged, and forward the answer unchanged.
    Pass,
    /// Needs [`Core::handle`].
    Handle,
}

// --- What the client's file system says ---------------------------------------

/// The part of a snapshot's request file system (layers the client sent) that
/// decides file contents. Directory listings and symbolic links are not
/// modelled.
#[derive(Clone, Debug, Default)]
struct ClientFs {
    full: bool,
    files: HashMap<String, Option<Arc<str>>>,
    removed: Vec<String>,
}

impl ClientFs {
    /// `Some(None)` when the file is known to be missing.
    fn lookup(&self, key: &str) -> Option<Option<Arc<str>>> {
        if let Some(entry) = self.files.get(key) {
            return Some(entry.clone());
        }
        if self
            .removed
            .iter()
            .any(|removed| key == removed || key.starts_with(&format!("{removed}/")))
        {
            return Some(None);
        }
        if self.full {
            return Some(None);
        }
        None
    }
}

struct DiskEntry {
    len: u64,
    modified: Option<SystemTime>,
    text: Option<Arc<str>>,
}

// --- Snapshots ----------------------------------------------------------------

#[derive(Clone, Debug)]
struct ProjectInfo {
    id: Value,
    handle: Value,
    dirty: bool,
}

/// One file the checked snapshot sees rewritten.
///
/// The compiler drops a leading byte order mark when it reads a file, and
/// every position on the wire is a UTF-16 offset into the text after it. So
/// are the texts here; only the layer tsover writes keeps the mark, and the
/// compiler counts it in positions of the rewrite (see `bom_units`).
struct PairedFile {
    file_name: String,
    /// A project whose program contains the file.
    project: Value,
    /// The text as the user wrote it.
    original: String,
    /// Whether the file starts with a byte order mark.
    bom: bool,
    transformed: Transformed,
    original_offsets: Offsets,
    virtual_offsets: Offsets,
    /// The user's tree, once the client has asked for it.
    original_tree: Mutex<Option<Arc<Decoded>>>,
    pair: Mutex<Option<Arc<FilePair>>>,
}

struct FilePair {
    original: Arc<Decoded>,
    rewritten: Decoded,
    pairing: Pairing,
}

/// The text a compiler sees for a file, as the API reports it.
fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

impl PairedFile {
    /// The rewrite, as the compiler sees it.
    fn virtual_text(&self) -> &str {
        &self.transformed.text
    }

    /// What tsover puts into the checked snapshot's file system.
    fn layer_text(&self) -> Arc<str> {
        if self.bom {
            Arc::from(format!("\u{feff}{}", self.transformed.text))
        } else {
            Arc::from(self.transformed.text.as_str())
        }
    }

    /// The UTF-16 units the byte order mark of the layer adds in front of
    /// positions in the rewrite: the compiler keeps it in a file it is given.
    fn bom_units(&self) -> u32 {
        u32::from(self.bom)
    }

    /// A UTF-16 position in the user's text, as a position in the rewrite.
    fn virtual_position(&self, original: u32) -> u32 {
        let byte = self.original_offsets.to_utf8(original);
        self.virtual_offsets
            .to_utf16(self.transformed.map.to_virtual(byte))
            + self.bom_units()
    }

    /// A UTF-16 range of the rewrite, as UTF-8 offsets (the coordinates of
    /// the span map).
    fn virtual_bytes(&self, start: u32, end: u32) -> (u32, u32) {
        let start = self
            .virtual_offsets
            .to_utf8(start.saturating_sub(self.bom_units()));
        let end = self
            .virtual_offsets
            .to_utf8(end.saturating_sub(self.bom_units()));
        (start, end.max(start))
    }

    /// A UTF-8 offset in the user's text, as a UTF-16 one.
    fn original_utf16(&self, offset: u32) -> u32 {
        self.original_offsets.to_utf16(offset)
    }
}

struct Snap {
    /// The handle the client holds (the checked snapshot when paired).
    id: u64,
    /// The snapshot created exactly as the client asked.
    plain: u64,
    projects: Vec<ProjectInfo>,
    fs: ClientFs,
    /// Rewritten files by path key. Empty for an unpaired snapshot.
    files: HashMap<String, Arc<PairedFile>>,
    /// Projects whose program imports `tsover-runtime/disable`.
    disabled: HashSet<String>,
    /// Every file the checked snapshot's file system overrides, by path key:
    /// its name and the text it holds there (`None`: removed).
    pins: HashMap<String, (String, Option<Arc<str>>)>,
}

impl Snap {
    fn is_paired(&self) -> bool {
        !self.files.is_empty()
    }
}

struct State {
    cwd: String,
    case_sensitive: bool,
    snapshots: HashMap<u64, Arc<Snap>>,
    paired: usize,
    /// Node IDs of user trees handed to the client, with the paired
    /// snapshots they belong to. Identical text parses to the same tree, so
    /// one tree can belong to several snapshots.
    known_trees: HashMap<u64, Vec<u64>>,
    disk: HashMap<String, DiskEntry>,
    /// Contents the client supplied through its `readFile` callback.
    callback_files: HashMap<String, Option<Arc<str>>>,
}

pub struct Core {
    lib_dir: String,
    /// The client handles the server's writes (`--callbacks=writeFile`).
    write_callback: bool,
    state: Mutex<State>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn snapshot_id(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn handle_key(handle: &Value) -> String {
    handle.to_string()
}

/// Splits `index.#fileId` (requests) or `index.kind.#fileId.path` (responses).
struct Handle<'a> {
    index: u32,
    kind: Option<u32>,
    file: u64,
    path: Option<&'a str>,
}

fn parse_handle(text: &str) -> Option<Handle<'_>> {
    let (index, rest) = text.split_once('.')?;
    let index = index.parse().ok()?;
    if let Some(file) = rest.strip_prefix('#') {
        return Some(Handle {
            index,
            kind: None,
            file: file.parse().ok()?,
            path: None,
        });
    }
    let (kind, rest) = rest.split_once('.')?;
    let rest = rest.strip_prefix('#')?;
    let (file, path) = rest.split_once('.')?;
    Some(Handle {
        index,
        kind: Some(kind.parse().ok()?),
        file: file.parse().ok()?,
        path: Some(path),
    })
}

fn is_descriptor(object: &Map<String, Value>) -> bool {
    object.contains_key("contentHash") && object.contains_key("nodeId")
}

/// Whether a value mentions source files by identity at all: node handles,
/// descriptors, or compact symbol references.
fn mentions_files(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains(".#") && parse_handle(text).is_some(),
        Value::Array(items) => items.iter().any(mentions_files),
        Value::Object(object) => {
            is_descriptor(object)
                || object
                    .get("file")
                    .and_then(Value::as_str)
                    .is_some_and(|file| {
                        !file.is_empty() && file.bytes().all(|byte| byte.is_ascii_digit())
                    })
                || object.values().any(mentions_files)
        }
        _ => false,
    }
}

fn no_counterpart(handle: &str) -> RpcError {
    RpcError::new(format!(
        "tsover: node {handle} is part of an operator expression that tsover rewrites for the type checker, \
         and has no counterpart there. Ask about the whole expression or one of its operands instead."
    ))
}

/// Reads JSON from a payload; `None` for a null result.
fn source_bytes(payload: &Payload) -> Result<Option<Vec<u8>>, RpcError> {
    match payload {
        Payload::Binary(bytes) if bytes.is_empty() => Ok(None),
        Payload::Binary(bytes) => Ok(Some(bytes.clone())),
        Payload::Json(Value::Null) => Ok(None),
        Payload::Json(value) => value
            .get("data")
            .and_then(Value::as_str)
            .and_then(wire::base64_decode)
            .map(Some)
            .ok_or_else(|| RpcError::new("tsover: unexpected source file response")),
    }
}

fn json_result(payload: Payload) -> Value {
    payload.into_json()
}

enum Fix {
    None,
    /// Translate node handles and file identities of rewritten files.
    Walk(Arc<Snap>),
    /// Map and rewrite a list of diagnostics, then walk.
    Diagnostics(Arc<Snap>, Option<Value>),
    /// Map text edits made to a rewritten file.
    Edits(Arc<PairedFile>),
}

enum Plan {
    Forward {
        method: String,
        params: Value,
        fix: Fix,
    },
    /// Needs more than one request to the server.
    Custom {
        method: String,
        params: Value,
        snap: Arc<Snap>,
    },
}

impl Core {
    pub fn new(lib_dir: String, cwd: String, case_sensitive: bool, write_callback: bool) -> Self {
        Self {
            lib_dir,
            write_callback,
            state: Mutex::new(State {
                cwd,
                case_sensitive,
                snapshots: HashMap::new(),
                paired: 0,
                known_trees: HashMap::new(),
                disk: HashMap::new(),
                callback_files: HashMap::new(),
            }),
        }
    }

    // --- Paths ------------------------------------------------------------------

    fn key_in(state: &State, name: &str) -> String {
        let mut path = name.replace('\\', "/");
        let absolute = path.starts_with('/')
            || (path.len() >= 2
                && path.as_bytes()[1] == b':'
                && path.as_bytes()[0].is_ascii_alphabetic());
        if !absolute {
            path = format!("{}/{}", state.cwd.trim_end_matches('/'), path);
        }
        let mut parts: Vec<&str> = Vec::new();
        for (index, part) in path.split('/').enumerate() {
            match part {
                "" if index > 0 => {}
                "." => {}
                ".." => {
                    if parts.len() > 1 {
                        parts.pop();
                    }
                }
                other => parts.push(other),
            }
        }
        let mut key = parts.join("/");
        if key.is_empty() {
            key.push('/');
        }
        if state.case_sensitive {
            key
        } else {
            key.to_lowercase()
        }
    }

    fn document_key(state: &State, document: &Value) -> Option<String> {
        match document {
            Value::String(name) => Some(Self::key_in(state, name)),
            Value::Object(object) => {
                let uri = object.get("uri")?.as_str()?;
                let path = uri.strip_prefix("file://")?;
                let mut decoded = Vec::with_capacity(path.len());
                let bytes = path.as_bytes();
                let mut index = 0;
                while index < bytes.len() {
                    if bytes[index] == b'%' && index + 2 < bytes.len() {
                        if let Ok(byte) = u8::from_str_radix(&path[index + 1..index + 3], 16) {
                            decoded.push(byte);
                            index += 3;
                            continue;
                        }
                    }
                    decoded.push(bytes[index]);
                    index += 1;
                }
                let mut path = String::from_utf8_lossy(&decoded).into_owned();
                // file:///C:/x is C:/x
                if path.len() > 3 && path.as_bytes()[2] == b':' && path.starts_with('/') {
                    path.remove(0);
                }
                Some(Self::key_in(state, &path))
            }
            _ => None,
        }
    }

    fn is_user_source(&self, name: &str) -> bool {
        transform::is_supported_file(name)
            && !name.starts_with(&self.lib_dir)
            && !name.contains("/node_modules/")
    }

    // --- Routing ----------------------------------------------------------------

    pub fn route(&self, method: &str, params: &Value) -> Route {
        match method {
            "initialize"
            | "createSnapshot"
            | "updateSnapshot"
            | "getCurrentLanguageServerSnapshot"
            | "release"
            | "createBuildOrchestrator" => return Route::Handle,
            "batchRequests" => {
                let continued = params
                    .get("continuationToken")
                    .and_then(Value::as_str)
                    .is_some_and(|token| !token.is_empty());
                if continued {
                    return Route::Pass;
                }
                let any = params
                    .get("requests")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|request| {
                        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = request.get("params").unwrap_or(&Value::Null);
                        matches!(self.route(method, params), Route::Handle)
                    });
                return if any { Route::Handle } else { Route::Pass };
            }
            _ => {}
        }
        let state = lock(&self.state);
        if DIAGNOSTIC_METHODS.contains(&method) {
            // Even without rewritten files, operators used outside a scope get
            // the same hint as from `tsover tsc`.
            let known = snapshot_id(params.get("snapshot"))
                .is_some_and(|id| state.snapshots.contains_key(&id));
            if known {
                return Route::Handle;
            }
        }
        if state.paired == 0 {
            return Route::Pass;
        }
        if BY_IDENTITY.contains(&method) {
            return Route::Pass;
        }
        if Self::references_paired(&state, params) {
            Route::Handle
        } else {
            Route::Pass
        }
    }

    fn references_paired(state: &State, value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                if let Some(id) = snapshot_id(object.get("snapshot")) {
                    if state
                        .snapshots
                        .get(&id)
                        .is_some_and(|snap| snap.is_paired())
                    {
                        return true;
                    }
                }
                if is_descriptor(object) {
                    if let Some(id) = object
                        .get("nodeId")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse().ok())
                    {
                        if state.known_trees.contains_key(&id) {
                            return true;
                        }
                    }
                }
                object
                    .values()
                    .any(|value| Self::references_paired(state, value))
            }
            Value::Array(items) => items
                .iter()
                .any(|item| Self::references_paired(state, item)),
            Value::String(text) => parse_handle(text)
                .is_some_and(|handle| state.known_trees.contains_key(&handle.file)),
            _ => false,
        }
    }

    // --- Entry point ------------------------------------------------------------

    pub fn handle(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: Value,
    ) -> Result<Payload, RpcError> {
        match method {
            "initialize" => {
                let result = up.call(method, &params)?;
                if let Payload::Json(value) = &result {
                    if let Some(cwd) = value.get("currentDirectory").and_then(Value::as_str) {
                        lock(&self.state).cwd = cwd.to_string();
                    }
                }
                Ok(result)
            }
            "createSnapshot" => self.create_snapshot(up, params),
            "updateSnapshot" => self.update_snapshot(up, params),
            "getCurrentLanguageServerSnapshot" => self.language_server_snapshot(up, params),
            "release" => self.release(up, params),
            "batchRequests" => self.batch(up, params),
            "createBuildOrchestrator" => Err(RpcError::new(
                "tsover: build orchestration (tsc --build through the API) is not supported by tsover yet. \
                 It would build with the stock checker and report every overloaded operator as an error.",
            )),
            _ => {
                let plan = self.plan(up, method, params)?;
                self.execute(up, plan)
            }
        }
    }

    fn execute(&self, up: &dyn Upstream, plan: Plan) -> Result<Payload, RpcError> {
        match plan {
            Plan::Forward {
                method,
                params,
                fix,
            } => {
                let result = up.call(&method, &params)?;
                match (fix, result) {
                    (Fix::None, result) => Ok(result),
                    (_, Payload::Binary(bytes)) => Ok(Payload::Binary(bytes)),
                    (fix, Payload::Json(value)) => Ok(Payload::Json(self.finish(up, &fix, value)?)),
                }
            }
            Plan::Custom {
                method,
                params,
                snap,
            } => self.custom(up, &method, params, &snap),
        }
    }

    // --- Batches ----------------------------------------------------------------

    fn batch(&self, up: &dyn Upstream, params: Value) -> Result<Payload, RpcError> {
        let requests = params
            .get("requests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let page_size = params.get("maxResponseBytesPerPage").cloned();
        let mut responses: Vec<Value> = Vec::with_capacity(requests.len());
        // Consecutive requests that need one round trip each are sent as one batch.
        let mut run: Vec<(String, Value, Fix)> = Vec::new();
        let error_response = |method: &str, error: RpcError| json!({ "method": method, "result": null, "error": error.message });

        let flush = |run: &mut Vec<(String, Value, Fix)>,
                     responses: &mut Vec<Value>|
         -> Result<(), RpcError> {
            if run.is_empty() {
                return Ok(());
            }
            let requests: Vec<Value> = run
                .iter()
                .map(|(method, params, _)| json!({ "method": method, "params": params }))
                .collect();
            let mut batch = json!({ "requests": requests });
            if let Some(size) = &page_size {
                batch["maxResponseBytesPerPage"] = size.clone();
            }
            let mut page = json_result(up.call("batchRequests", &batch)?);
            let mut results: Vec<Value> = page
                .get_mut("responses")
                .and_then(Value::as_array_mut)
                .map(std::mem::take)
                .unwrap_or_default();
            while let Some(token) = page
                .get("continuationToken")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_string)
            {
                let mut next = json!({ "requests": [], "continuationToken": token });
                if let Some(size) = &page_size {
                    next["maxResponseBytesPerPage"] = size.clone();
                }
                page = json_result(up.call("batchRequests", &next)?);
                results.extend(
                    page.get_mut("responses")
                        .and_then(Value::as_array_mut)
                        .map(std::mem::take)
                        .unwrap_or_default(),
                );
            }
            for ((method, _, fix), mut result) in run.drain(..).zip(results) {
                let failed = result
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(|error| !error.is_empty());
                if !failed {
                    let value = result
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or(Value::Null);
                    match self.finish(up, &fix, value) {
                        Ok(value) => result["result"] = value,
                        Err(error) => result = error_response(&method, error),
                    }
                }
                responses.push(result);
            }
            Ok(())
        };

        for request in requests {
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            let lifecycle = matches!(
                method.as_str(),
                "initialize"
                    | "createSnapshot"
                    | "updateSnapshot"
                    | "getCurrentLanguageServerSnapshot"
                    | "release"
                    | "createBuildOrchestrator"
            );
            if lifecycle {
                flush(&mut run, &mut responses)?;
                responses.push(match self.handle(up, &method, params) {
                    Ok(result) => json!({ "method": method, "result": result.into_json() }),
                    Err(error) => error_response(&method, error),
                });
                continue;
            }
            match self.plan(up, &method, params) {
                Ok(Plan::Forward {
                    method,
                    params,
                    fix,
                }) => run.push((method, params, fix)),
                Ok(Plan::Custom {
                    method,
                    params,
                    snap,
                }) => {
                    flush(&mut run, &mut responses)?;
                    responses.push(match self.custom(up, &method, params, &snap) {
                        Ok(result) => json!({ "method": method, "result": result.into_json() }),
                        Err(error) => error_response(&method, error),
                    });
                }
                Err(error) => {
                    flush(&mut run, &mut responses)?;
                    responses.push(error_response(&method, error));
                }
            }
        }
        flush(&mut run, &mut responses)?;
        Ok(Payload::Json(json!({ "responses": responses })))
    }

    // --- Planning ---------------------------------------------------------------

    /// The paired snapshot a request is about, if any.
    fn context(&self, method: &str, params: &Value) -> Option<Arc<Snap>> {
        let state = lock(&self.state);
        let paired = |id: Option<u64>| {
            id.and_then(|id| state.snapshots.get(&id))
                .filter(|snap| snap.is_paired())
                .cloned()
        };
        if DIAGNOSTIC_METHODS.contains(&method) {
            if let Some(snap) =
                snapshot_id(params.get("snapshot")).and_then(|id| state.snapshots.get(&id))
            {
                return Some(snap.clone());
            }
        }
        if let Some(snap) = paired(snapshot_id(params.get("snapshot"))) {
            return Some(snap);
        }
        if let Some(snap) = paired(snapshot_id(params.pointer("/symbol/snapshot"))) {
            return Some(snap);
        }
        if BY_IDENTITY.contains(&method) {
            return None;
        }
        // Requests without a snapshot that name a user tree, such as
        // getSymbolOfDeclaration: the snapshot the tree was last seen in.
        let mut found = None;
        Self::visit_tree_ids(params, &mut |id| {
            if found.is_none() {
                found = state
                    .known_trees
                    .get(&id)
                    .and_then(|owners| owners.iter().find_map(|owner| paired(Some(*owner))));
            }
        });
        found
    }

    fn visit_tree_ids(value: &Value, visit: &mut impl FnMut(u64)) {
        match value {
            Value::String(text) => {
                if let Some(handle) = parse_handle(text) {
                    visit(handle.file);
                }
            }
            Value::Array(items) => items
                .iter()
                .for_each(|item| Self::visit_tree_ids(item, visit)),
            Value::Object(object) => {
                if is_descriptor(object) {
                    if let Some(id) = object
                        .get("nodeId")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse().ok())
                    {
                        visit(id);
                    }
                }
                object
                    .values()
                    .for_each(|item| Self::visit_tree_ids(item, visit));
            }
            _ => {}
        }
    }

    fn paired_file(&self, snap: &Snap, document: Option<&Value>) -> Option<Arc<PairedFile>> {
        let state = lock(&self.state);
        let key = Self::document_key(&state, document?)?;
        snap.files.get(&key).cloned()
    }

    fn plan(&self, up: &dyn Upstream, method: &str, mut params: Value) -> Result<Plan, RpcError> {
        let Some(snap) = self.context(method, &params) else {
            return Ok(Plan::Forward {
                method: method.to_string(),
                params,
                fix: Fix::None,
            });
        };
        let forward = |params: Value, fix: Fix| Plan::Forward {
            method: method.to_string(),
            params,
            fix,
        };
        match method {
            "getSourceFile" => {
                return Ok(match self.paired_file(&snap, params.get("file")) {
                    Some(_) => Plan::Custom {
                        method: method.to_string(),
                        params,
                        snap,
                    },
                    None => forward(params, Fix::None),
                })
            }
            "emit" | "emitToString" | "getJavaScriptEmit" | "getDeclarationEmit" => {
                return Ok(Plan::Custom {
                    method: method.to_string(),
                    params,
                    snap,
                })
            }
            _ => {}
        }

        // Positions in a rewritten file.
        if let Some(file) = self.paired_file(&snap, params.get("file")) {
            if let Some(position) = params.get("position").and_then(Value::as_u64) {
                params["position"] = json!(file.virtual_position(position as u32));
            }
            if let Some(positions) = params.get_mut("positions").and_then(Value::as_array_mut) {
                for position in positions.iter_mut() {
                    if let Some(value) = position.as_u64() {
                        *position = json!(file.virtual_position(value as u32));
                    }
                }
            }
        }
        if mentions_files(&params) {
            self.ensure_all(up, &snap)?;
            if method == "getReferencedSymbolsForNode" {
                // The position is in the node's file.
                let node_file = params
                    .get("node")
                    .and_then(Value::as_str)
                    .and_then(parse_handle)
                    .map(|handle| handle.file);
                if let Some(file) = node_file.and_then(|id| self.file_with_tree(&snap, id)) {
                    if let Some(position) = params.get("position").and_then(Value::as_u64) {
                        params["position"] = json!(file.virtual_position(position as u32));
                    }
                }
            }
            self.translate_request(&snap, &mut params)?;
        }

        let fix = if DIAGNOSTIC_METHODS.contains(&method) {
            Fix::Diagnostics(snap.clone(), params.get("project").cloned())
        } else if method == "getImportAdderEdits" {
            match self.paired_file(&snap, params.get("file")) {
                Some(file) => Fix::Edits(file),
                None => Fix::Walk(snap.clone()),
            }
        } else {
            Fix::Walk(snap.clone())
        };
        Ok(forward(params, fix))
    }

    fn finish(&self, up: &dyn Upstream, fix: &Fix, mut value: Value) -> Result<Value, RpcError> {
        match fix {
            Fix::None => Ok(value),
            Fix::Walk(snap) => {
                if mentions_files(&value) {
                    self.ensure_all(up, snap)?;
                    self.translate_response(snap, &mut value);
                }
                Ok(value)
            }
            Fix::Diagnostics(snap, project) => {
                if let Value::Array(items) = value {
                    let mut value =
                        Value::Array(self.rewrite_diagnostics(snap, project.as_ref(), items));
                    if mentions_files(&value) {
                        self.ensure_all(up, snap)?;
                        self.translate_response(snap, &mut value);
                    }
                    return Ok(value);
                }
                Ok(value)
            }
            Fix::Edits(file) => {
                if let Value::Array(edits) = &mut value {
                    for edit in edits.iter_mut() {
                        let (Some(pos), Some(end)) = (
                            edit.get("pos").and_then(Value::as_u64),
                            edit.get("end").and_then(Value::as_u64),
                        ) else {
                            continue;
                        };
                        let (start, stop) = file.virtual_bytes(pos as u32, end as u32);
                        if !file.transformed.map.is_clean(start, stop) {
                            return Err(RpcError::new(format!(
                                "tsover: the server proposed an edit inside a rewritten operator expression in {}",
                                file.file_name
                            )));
                        }
                        let (start, stop) = file.transformed.map.to_original_range(start, stop);
                        edit["pos"] = json!(file.original_utf16(start));
                        edit["end"] = json!(file.original_utf16(stop));
                    }
                }
                Ok(value)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::output::line_starts;
    use super::*;

    #[test]
    fn handles_parse_in_both_formats() {
        let request = parse_handle("30.#106").unwrap();
        assert_eq!(
            (request.index, request.kind, request.file, request.path),
            (30, None, 106, None)
        );
        let response = parse_handle("12.79.#106./users/x/a.ts").unwrap();
        assert_eq!(
            (response.index, response.kind, response.file, response.path),
            (12, Some(79), 106, Some("/users/x/a.ts"))
        );
        assert!(parse_handle("/users/x/a.ts").is_none());
        assert!(parse_handle("1.5").is_none());
    }

    #[test]
    fn keys_are_absolute_and_normalized() {
        let state = State {
            cwd: "/Work/Project".into(),
            case_sensitive: false,
            snapshots: HashMap::new(),
            paired: 0,
            known_trees: HashMap::new(),
            disk: HashMap::new(),
            callback_files: HashMap::new(),
        };
        assert_eq!(Core::key_in(&state, "src/./A.ts"), "/work/project/src/a.ts");
        assert_eq!(Core::key_in(&state, "/x/y/../z.ts"), "/x/z.ts");
        assert_eq!(
            Core::document_key(&state, &json!({ "uri": "file:///Work/My%20Dir/a.ts" })).unwrap(),
            "/work/my dir/a.ts"
        );
    }

    /// A server that answers from a script and records what it was asked.
    struct Scripted {
        file: String,
        next_snapshot: std::cell::Cell<u64>,
        calls: std::cell::RefCell<Vec<(String, Value)>>,
    }

    impl Upstream for Scripted {
        fn call(&self, method: &str, params: &Value) -> Result<Payload, RpcError> {
            self.calls
                .borrow_mut()
                .push((method.to_string(), params.clone()));
            let project = json!([{ "id": "/p/tsconfig.json", "handle": 1, "dirty": false }]);
            let snapshot = || {
                let id = self.next_snapshot.get() + 1;
                self.next_snapshot.set(id);
                id
            };
            Ok(Payload::Json(match method {
                "createSnapshot" | "updateSnapshot" => {
                    json!({ "snapshot": snapshot(), "projects": project })
                }
                "getSourceFileNames" => json!([self.file]),
                "release" => json!(true),
                _ => json!(null),
            }))
        }
    }

    fn scripted() -> (Core, Scripted) {
        let file = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/errors/errors.ts"
        )
        .to_string();
        let core = Core::new("/lib".into(), "/".into(), true, false);
        let upstream = Scripted {
            file,
            next_snapshot: std::cell::Cell::new(0),
            calls: std::cell::RefCell::new(Vec::new()),
        };
        (core, upstream)
    }

    fn methods(upstream: &Scripted) -> Vec<String> {
        upstream
            .calls
            .borrow_mut()
            .drain(..)
            .map(|(method, params)| format!("{method} {params}"))
            .collect()
    }

    #[test]
    fn paired_snapshots_are_created_and_released_together() {
        let (core, upstream) = scripted();
        let response = core
            .handle(
                &upstream,
                "createSnapshot",
                json!({ "openProjects": ["/p/tsconfig.json"] }),
            )
            .unwrap()
            .into_json();
        // The client holds the checked snapshot.
        assert_eq!(response["snapshot"], 2);
        let calls = methods(&upstream);
        assert_eq!(
            calls[0],
            r#"createSnapshot {"openProjects":["/p/tsconfig.json"]}"#
        );
        assert_eq!(calls[1], r#"getSourceFileNames {"snapshot":1,"project":1}"#);
        assert!(
            calls[2].starts_with(
                r#"updateSnapshot {"snapshot":1,"changes":{"fileSystem":{"kind":"layer","files":{"#
            ),
            "{calls:?}"
        );
        assert!(
            calls[2].ends_with(r#""ensurePrograms":["/p/tsconfig.json"]}}"#),
            "{calls:?}"
        );
        assert!(calls[2].contains("__tsover_add("), "{calls:?}");
        assert_eq!(calls.len(), 3);

        // Queries about it are translated; others pass through untouched.
        assert!(matches!(
            core.route(
                "getTypeAtPosition",
                &json!({ "snapshot": 2, "project": 1, "file": upstream.file, "position": 0 })
            ),
            Route::Handle
        ));
        assert!(matches!(
            core.route("getDefaultFormatCodeSettings", &json!(null)),
            Route::Pass
        ));
        assert!(matches!(
            core.route(
                "getCachedSourceFile",
                &json!({ "file": { "nodeId": "1", "contentHash": "0" } })
            ),
            Route::Pass
        ));

        core.handle(&upstream, "release", json!({ "snapshot": 2 }))
            .unwrap();
        assert_eq!(
            methods(&upstream),
            [r#"release {"snapshot":2}"#, r#"release {"snapshot":1}"#]
        );
        // With nothing paired, everything but the lifecycle passes through.
        assert!(matches!(
            core.route(
                "getTypeAtPosition",
                &json!({ "snapshot": 2, "project": 1, "file": upstream.file, "position": 0 })
            ),
            Route::Pass
        ));
    }

    #[test]
    fn build_orchestration_is_refused() {
        let (core, upstream) = scripted();
        let error = core
            .handle(&upstream, "createBuildOrchestrator", json!({}))
            .unwrap_err();
        assert!(error.message.contains("not supported"), "{}", error.message);
        assert!(upstream.calls.borrow().is_empty());
    }

    #[test]
    fn line_starts_follow_ecmascript() {
        assert_eq!(line_starts("a\nb\r\nc\rd\u{2028}e"), vec![0, 2, 5, 7, 11]);
    }
}
