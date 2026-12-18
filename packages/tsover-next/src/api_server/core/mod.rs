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

use std::collections::{HashMap, HashSet, VecDeque};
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

/// The stock server, and the client's callbacks, as seen by the proxy.
pub trait Upstream {
    fn call(&self, method: &str, params: &Value) -> Result<Payload, RpcError>;

    /// Calls one of the client's file system callbacks (`--callbacks`), the
    /// way the server would, and returns its answer.
    fn call_client(&self, method: &str, params: &Value) -> Result<Value, RpcError>;
}

/// Where the server writes emitted files: what `--callbacks` says about
/// `writeFile`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer {
    /// To disk (no `writeFile` callback).
    Disk,
    /// Through the client's `writeFile` callback.
    Callback,
    /// Nowhere (`serverFS.noop`).
    Noop,
    /// Writing is an error (`serverFS.error`).
    Refuse,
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

/// Methods whose answers list global names, which include tsover's helpers.
const LISTS_GLOBALS: &[&str] = &["getCompletionsAtPosition", "getSymbolsInScope"];

/// Keys under which requests carry node handles (`getNodeRequestHandle` in
/// the client). Other strings are the user's data, even when they look like
/// a handle.
const REQUEST_HANDLE_KEYS: &[&str] = &[
    "node",
    "location",
    "locations",
    "declaration",
    "moduleSpecifier",
    "signatureDecl",
    "usage",
];

/// Keys under which responses carry node handles (`createNodeHandle` in the
/// client).
const RESPONSE_HANDLE_KEYS: &[&str] = &[
    "declarations",
    "valueDeclaration",
    "declaration",
    "definition",
    "references",
    "labeledElementDeclarations",
    "conditionalRootNode",
];

/// Where the handles of a response are, beyond [`RESPONSE_HANDLE_KEYS`].
fn response_handle_keys(method: &str) -> (&'static [&'static str], bool) {
    match method {
        // A list of handles is the whole answer.
        "getReferencesToSymbolInFile" => (&[], true),
        "getSignatureUsages" => (&["name", "call"], false),
        _ => (&[], false),
    }
}

/// Continuation tokens of batches tsover pages itself start with this.
const PAGE_TOKEN_PREFIX: &str = "tsover:";

pub enum Route {
    /// Forward unchanged, and forward the answer unchanged.
    Pass,
    /// Needs [`Core::handle`].
    Handle,
}

// --- What the client's file system says ---------------------------------------

/// A symbolic link of a request file system.
#[derive(Clone, Debug)]
struct Link {
    /// The path key of what it points to.
    target: String,
    /// Whether it points into the host's file system rather than the request's.
    host: bool,
}

/// The part of a snapshot's request file system (layers the client sent) that
/// decides file contents. Directory listings are not modelled.
#[derive(Clone, Debug, Default)]
struct ClientFs {
    full: bool,
    files: HashMap<String, Option<Arc<str>>>,
    removed: Vec<String>,
    /// Symbolic links, by path key.
    links: HashMap<String, Link>,
}

/// Where the server gets the text of a file from.
enum Source {
    /// The client's file system: the text, or `None` for a missing file.
    Known(Option<Arc<str>>),
    /// The host (the client's `readFile` callback, or the disk), at this
    /// path key: the file's own, or where its symbolic links lead.
    Host(String),
}

/// Whether `key` is `prefix` or a path below it.
fn is_within(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || prefix.ends_with('/'))
}

impl ClientFs {
    /// Follows symbolic links: the key the text is read at, and whether it
    /// is on the host.
    fn resolve(&self, key: &str) -> (String, bool) {
        let mut current = key.to_string();
        // A bound against cycles, which the server rejects anyway.
        for _ in 0..32 {
            let Some((link, target)) = self
                .links
                .iter()
                .filter(|(link, _)| is_within(&current, link))
                .max_by_key(|(link, _)| link.len())
            else {
                break;
            };
            current = format!("{}{}", target.target, &current[link.len()..]);
            if target.host {
                return (current, true);
            }
        }
        (current, false)
    }

    fn lookup(&self, key: &str) -> Source {
        if self.links.is_empty() {
            return self.lookup_resolved(key.to_string());
        }
        match self.resolve(key) {
            (resolved, true) => Source::Host(resolved),
            (resolved, false) => self.lookup_resolved(resolved),
        }
    }

    fn lookup_resolved(&self, key: String) -> Source {
        if let Some(entry) = self.files.get(&key) {
            return Source::Known(entry.clone());
        }
        if self.full || self.removed.iter().any(|removed| is_within(&key, removed)) {
            return Source::Known(None);
        }
        Source::Host(key)
    }
}

struct DiskEntry {
    len: u64,
    modified: Option<SystemTime>,
    text: Option<Arc<str>>,
}

/// What the server of one snapshot read from the host, by path key. The
/// server keeps reading these texts until a file notification says a file
/// changed, so a snapshot derived from this one inherits them, while a
/// sibling that was told about a change does not.
#[derive(Debug, Default)]
struct HostTexts(Mutex<HashMap<String, Option<Arc<str>>>>);

/// The files a request's `fileNotifications` says changed.
#[derive(Default)]
struct Changed {
    all: bool,
    keys: Vec<String>,
}

impl HostTexts {
    fn inherit(&self, changed: &Changed) -> Self {
        if changed.all {
            return Self::default();
        }
        let mut texts = lock(&self.0).clone();
        if !changed.keys.is_empty() {
            texts.retain(|key, _| !changed.keys.iter().any(|changed| is_within(key, changed)));
        }
        Self(Mutex::new(texts))
    }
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
/// Every position on the wire is a UTF-16 offset into the text the server
/// holds. The server drops a leading byte order mark from files it reads from
/// disk, but keeps one in text a client supplies, so `original` is the text as
/// the server holds it, with or without the mark, and so is the rewrite.
struct PairedFile {
    file_name: String,
    /// The text as the user wrote it.
    original: String,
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

/// The text without a leading byte order mark.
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
        Arc::from(self.transformed.text.as_str())
    }

    /// A UTF-16 position in the user's text, as a position in the rewrite.
    fn virtual_position(&self, original: u32) -> u32 {
        let byte = self.original_offsets.to_utf8(original);
        self.virtual_offsets
            .to_utf16(self.transformed.map.to_virtual(byte))
    }

    /// A UTF-16 range of the rewrite, as UTF-8 offsets (the coordinates of
    /// the span map).
    fn virtual_bytes(&self, start: u32, end: u32) -> (u32, u32) {
        let start = self.virtual_offsets.to_utf8(start);
        let end = self.virtual_offsets.to_utf8(end);
        (start, end.max(start))
    }

    /// A UTF-8 offset in the user's text, as a UTF-16 one.
    fn original_utf16(&self, offset: u32) -> u32 {
        self.original_offsets.to_utf16(offset)
    }
}

/// The rewritten files of one project, by path key.
type ProjectFiles = HashMap<String, Arc<PairedFile>>;

struct Snap {
    /// The handle the client holds (the checked snapshot when paired).
    id: u64,
    /// The snapshot created exactly as the client asked.
    plain: u64,
    /// The projects, with the handles of the plain snapshot, which are the
    /// ones the client knows.
    projects: Vec<ProjectInfo>,
    /// Handles of projects the checked snapshot gave a different handle (a
    /// project opened by an update), by the plain handle's key.
    checked_handles: HashMap<String, Value>,
    fs: ClientFs,
    host: HostTexts,
    /// Rewritten files, by project handle key. Files of a project the server
    /// did not rebuild ("dirty") are those of the snapshot this one updates,
    /// even when a rebuilt project sees a newer version of the same file.
    files: HashMap<String, ProjectFiles>,
    /// Projects whose program imports `tsover-runtime/disable`.
    disabled: HashSet<String>,
    /// Every file the checked snapshot's file system overrides, by path key:
    /// its name and the text it holds there (`None`: removed).
    pins: HashMap<String, (String, Option<Arc<str>>)>,
}

impl Snap {
    fn is_paired(&self) -> bool {
        self.files.values().any(|files| !files.is_empty())
    }

    /// The rewritten file at a path key, as `project` sees it, or as any
    /// project does when the request names none.
    fn file(&self, project: Option<&Value>, key: &str) -> Option<&Arc<PairedFile>> {
        match project {
            Some(project) => self.files.get(&handle_key(project))?.get(key),
            None => self.files.values().find_map(|files| files.get(key)),
        }
    }

    /// Every rewritten file once, with a project whose program has it.
    fn unique_files(&self) -> Vec<(Value, Arc<PairedFile>)> {
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for project in &self.projects {
            for file in self
                .files
                .get(&handle_key(&project.handle))
                .into_iter()
                .flat_map(HashMap::values)
            {
                if seen.insert(Arc::as_ptr(file)) {
                    unique.push((project.handle.clone(), file.clone()));
                }
            }
        }
        unique
    }

    /// The checked snapshot's handle for a project the client names.
    fn checked_handle<'a>(&'a self, project: &'a Value) -> &'a Value {
        if self.checked_handles.is_empty() {
            return project;
        }
        self.checked_handles
            .get(&handle_key(project))
            .unwrap_or(project)
    }
}

/// The rest of a batch whose answer tsover pages itself.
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
    pages: HashMap<String, VecDeque<Value>>,
    next_token: u64,
}

impl State {
    fn new(cwd: String, case_sensitive: bool) -> Self {
        Self {
            cwd,
            case_sensitive,
            snapshots: HashMap::new(),
            paired: 0,
            known_trees: HashMap::new(),
            disk: HashMap::new(),
            callback_files: HashMap::new(),
            pages: HashMap::new(),
            next_token: 0,
        }
    }
}

pub struct Core {
    /// The compiler's lib directory (tsover's overlay).
    lib_dir: String,
    /// The lib directory of the compiler the overlay was made from, which is
    /// the one clients know.
    stock_lib_dir: Option<String>,
    writer: Writer,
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

/// Where a message carries node handles.
#[derive(Clone, Copy)]
struct HandleKeys {
    keys: &'static [&'static str],
    extra: &'static [&'static str],
    /// The message itself is a handle or a list of them.
    whole: bool,
}

impl HandleKeys {
    const REQUEST: Self = Self {
        keys: REQUEST_HANDLE_KEYS,
        extra: &[],
        whole: false,
    };

    fn response(method: &str) -> Self {
        let (extra, whole) = response_handle_keys(method);
        Self {
            keys: RESPONSE_HANDLE_KEYS,
            extra,
            whole,
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.keys.contains(&key) || self.extra.contains(&key)
    }
}

/// A handle, or a list with one, as a value under a handle key holds them.
fn holds_handles(value: &Value) -> bool {
    match value {
        Value::String(text) => parse_handle(text).is_some(),
        Value::Array(items) => items.iter().any(|item| {
            item.as_str()
                .is_some_and(|text| parse_handle(text).is_some())
        }),
        _ => false,
    }
}

/// Whether a value mentions source files by identity at all: node handles,
/// descriptors, or compact symbol references.
fn mentions_files(value: &Value, keys: HandleKeys) -> bool {
    fn walk(value: &Value, keys: HandleKeys) -> bool {
        match value {
            Value::Array(items) => items.iter().any(|item| walk(item, keys)),
            Value::Object(object) => {
                is_descriptor(object)
                    || object
                        .get("file")
                        .and_then(Value::as_str)
                        .is_some_and(|file| {
                            !file.is_empty() && file.bytes().all(|byte| byte.is_ascii_digit())
                        })
                    || object.iter().any(|(key, value)| {
                        (keys.contains(key) && holds_handles(value)) || walk(value, keys)
                    })
            }
            _ => false,
        }
    }
    (keys.whole && holds_handles(value)) || walk(value, keys)
}

/// Calls `visit` with every handle stored under a handle key of `keys`.
fn visit_handles(value: &Value, keys: HandleKeys, visit: &mut impl FnMut(&str)) {
    fn strings(value: &Value, visit: &mut impl FnMut(&str)) {
        match value {
            Value::String(text) => visit(text),
            Value::Array(items) => items.iter().filter_map(Value::as_str).for_each(visit),
            _ => {}
        }
    }
    fn walk(value: &Value, keys: HandleKeys, visit: &mut impl FnMut(&str)) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| walk(item, keys, visit)),
            Value::Object(object) => {
                for (key, value) in object {
                    if keys.contains(key) {
                        strings(value, visit);
                    }
                    walk(value, keys, visit);
                }
            }
            _ => {}
        }
    }
    if keys.whole {
        strings(value, visit);
    }
    walk(value, keys, visit);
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

/// Whether a global name is one of tsover's helpers (`__tsover_add`, the
/// `__tsover` namespace, `__tsover__enabled`). Symbols carry escaped names,
/// where a leading `__` gains a third underscore.
fn is_helper_name(name: &str) -> bool {
    name.starts_with("__tsover") || name.starts_with("___tsover")
}

/// Drops tsover's helpers from completions and symbol lists: they are in
/// every program's globals, but no client should see them.
fn hide_helpers(value: &mut Value) {
    let named = |item: &Value| {
        item.get("name")
            .and_then(Value::as_str)
            .is_some_and(is_helper_name)
    };
    if let Some(entries) = value.get_mut("entries").and_then(Value::as_array_mut) {
        entries.retain(|entry| !named(entry));
    }
    if let Value::Array(items) = value {
        items.retain(|item| !named(item));
    }
}

enum Fix {
    None,
    /// Translate node handles and file identities of rewritten files.
    Walk(Arc<Snap>),
    /// Map and rewrite a list of diagnostics, then walk.
    Diagnostics(Arc<Snap>, Option<Value>),
    /// Map text edits made to a rewritten file.
    Edits(Arc<Snap>, Arc<PairedFile>),
}

impl Fix {
    fn is_none(&self) -> bool {
        matches!(self, Fix::None)
    }

    fn snap(&self) -> Option<&Arc<Snap>> {
        match self {
            Fix::None => None,
            Fix::Walk(snap) | Fix::Diagnostics(snap, _) | Fix::Edits(snap, _) => Some(snap),
        }
    }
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
    pub fn new(
        lib_dir: String,
        stock_lib_dir: Option<String>,
        cwd: String,
        case_sensitive: bool,
        writer: Writer,
    ) -> Self {
        Self {
            lib_dir,
            stock_lib_dir,
            writer,
            state: Mutex::new(State::new(cwd, case_sensitive)),
        }
    }

    // --- Paths ------------------------------------------------------------------

    /// The identity of a file name: absolute, with forward slashes, `.` and
    /// `..` resolved, and lower case where file names are case-insensitive.
    /// Drive letters are compared without case everywhere, and a UNC path
    /// keeps its leading `//`.
    fn key_in(state: &State, name: &str) -> String {
        let mut path = name.replace('\\', "/");
        let bytes = path.as_bytes();
        let drive = bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic();
        if !path.starts_with('/') && !drive {
            path = format!("{}/{}", state.cwd.trim_end_matches('/'), path);
        }
        let unc = path.starts_with("//") && !path.starts_with("///");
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
        if unc {
            key.insert(0, '/');
        }
        if key.is_empty() {
            key.push('/');
        }
        if !state.case_sensitive {
            return key.to_lowercase();
        }
        if key.as_bytes().get(1) == Some(&b':') {
            key[..1].make_ascii_lowercase();
        }
        key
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
        transform::is_supported_file(name) && !self.is_lib_or_package(name)
    }

    /// Whether a file is one of the compiler's libs or in `node_modules`.
    fn is_lib_or_package(&self, name: &str) -> bool {
        let name = name.replace('\\', "/");
        let lib = name
            .get(..self.lib_dir.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(&self.lib_dir));
        lib || name.contains("/node_modules/")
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
                if let Some(token) = continuation_token(params) {
                    return if token.starts_with(PAGE_TOKEN_PREFIX) {
                        Route::Handle
                    } else {
                        Route::Pass
                    };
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
            _ if LISTS_GLOBALS.contains(&method) => return Route::Handle,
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

    /// Whether a request names a paired snapshot or a user tree of one.
    fn references_paired(state: &State, params: &Value) -> bool {
        let mut found = false;
        visit_handles(params, HandleKeys::REQUEST, &mut |text| {
            found |= parse_handle(text)
                .is_some_and(|handle| state.known_trees.contains_key(&handle.file));
        });
        found || Self::names_paired(state, params)
    }

    fn names_paired(state: &State, value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                let paired = snapshot_id(object.get("snapshot"))
                    .and_then(|id| state.snapshots.get(&id))
                    .is_some_and(|snap| snap.is_paired());
                let known_tree = is_descriptor(object)
                    && object
                        .get("nodeId")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse().ok())
                        .is_some_and(|id| state.known_trees.contains_key(&id));
                paired
                    || known_tree
                    || object
                        .values()
                        .any(|value| Self::names_paired(state, value))
            }
            Value::Array(items) => items.iter().any(|item| Self::names_paired(state, item)),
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
            "batchRequests" => match continuation_token(&params) {
                Some(token) => self.next_page(token, &params),
                None => self.batch(up, params),
            },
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
            } => match up.call(&method, &params)? {
                Payload::Json(value)
                    if !fix.is_none() || LISTS_GLOBALS.contains(&method.as_str()) =>
                {
                    Ok(Payload::Json(self.finish(up, &method, &fix, value)?))
                }
                result => Ok(result),
            },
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
            let mut page = json_result(up.call("batchRequests", &json!({ "requests": requests }))?);
            let mut results: Vec<Value> = page
                .get_mut("responses")
                .and_then(Value::as_array_mut)
                .map(std::mem::take)
                .unwrap_or_default();
            while let Some(token) = continuation_token(&page).map(str::to_string) {
                page = json_result(up.call(
                    "batchRequests",
                    &json!({ "requests": [], "continuationToken": token }),
                )?);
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
                let fixed = !fix.is_none() || LISTS_GLOBALS.contains(&method.as_str());
                if !failed && fixed {
                    let value = result
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or(Value::Null);
                    match self.finish(up, &method, &fix, value) {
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
        let page_size = params
            .get("maxResponseBytesPerPage")
            .and_then(Value::as_u64);
        Ok(Payload::Json(self.page(responses.into(), page_size)))
    }

    /// The first page of a batch's responses, as the server pages them: as
    /// many as fit into `page_size` bytes, at least one. The rest waits for
    /// the continuation token the page carries.
    fn page(&self, mut responses: VecDeque<Value>, page_size: Option<u64>) -> Value {
        let Some(page_size) = page_size.filter(|size| *size > 0) else {
            return json!({ "responses": Vec::from(responses) });
        };
        let mut page = Vec::new();
        let mut used = 0u64;
        while let Some(response) = responses.front() {
            let size = serde_json::to_vec(response).map_or(0, |bytes| bytes.len() as u64);
            if !page.is_empty() && used + size > page_size {
                break;
            }
            used += size;
            page.extend(responses.pop_front());
        }
        if responses.is_empty() {
            return json!({ "responses": page });
        }
        let mut state = lock(&self.state);
        state.next_token += 1;
        let token = format!("{PAGE_TOKEN_PREFIX}{}", state.next_token);
        state.pages.insert(token.clone(), responses);
        json!({ "responses": page, "continuationToken": token })
    }

    fn next_page(&self, token: &str, params: &Value) -> Result<Payload, RpcError> {
        let responses = lock(&self.state)
            .pages
            .remove(token)
            .ok_or_else(|| RpcError::new(format!("tsover: unknown continuation token {token}")))?;
        // Like the stock server, the limit is the continuation request's own:
        // without one, the rest comes in one page.
        let page_size = params
            .get("maxResponseBytesPerPage")
            .and_then(Value::as_u64);
        Ok(Payload::Json(self.page(responses, page_size)))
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
        visit_handles(value, HandleKeys::REQUEST, &mut |text| {
            if let Some(handle) = parse_handle(text) {
                visit(handle.file);
            }
        });
        fn descriptors(value: &Value, visit: &mut impl FnMut(u64)) {
            match value {
                Value::Array(items) => items.iter().for_each(|item| descriptors(item, visit)),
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
                    object.values().for_each(|item| descriptors(item, visit));
                }
                _ => {}
            }
        }
        descriptors(value, visit);
    }

    fn paired_file(
        &self,
        snap: &Snap,
        project: Option<&Value>,
        document: Option<&Value>,
    ) -> Option<Arc<PairedFile>> {
        let key = Self::document_key(&lock(&self.state), document?)?;
        snap.file(project, &key).cloned()
    }

    /// Points the project handles of a request at the checked snapshot, for
    /// projects it gave a handle of its own.
    fn to_checked(snap: &Snap, params: &mut Value) {
        if snap.checked_handles.is_empty() {
            return;
        }
        Self::map_projects(params, &|handle| snap.checked_handle(handle).clone());
    }

    /// The reverse of [`Self::to_checked`], for answers.
    fn from_checked(snap: &Snap, value: &mut Value) {
        if snap.checked_handles.is_empty() {
            return;
        }
        let plain: HashMap<String, Value> = snap
            .checked_handles
            .iter()
            .filter_map(|(plain, checked)| {
                Some((handle_key(checked), serde_json::from_str(plain).ok()?))
            })
            .collect();
        Self::map_projects(value, &|handle| {
            plain
                .get(&handle_key(handle))
                .cloned()
                .unwrap_or_else(|| handle.clone())
        });
    }

    /// Replaces project handles: `project` fields, and the `handle` of a
    /// project description.
    fn map_projects(value: &mut Value, map: &impl Fn(&Value) -> Value) {
        match value {
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| Self::map_projects(item, map)),
            Value::Object(object) => {
                let describes_project =
                    object.contains_key("id") && object.contains_key("currentDirectory");
                for (key, item) in object.iter_mut() {
                    let is_handle = key == "project" || (describes_project && key == "handle");
                    if is_handle && item.is_number() {
                        *item = map(item);
                    } else {
                        Self::map_projects(item, map);
                    }
                }
            }
            _ => {}
        }
    }

    fn plan(&self, up: &dyn Upstream, method: &str, mut params: Value) -> Result<Plan, RpcError> {
        let Some(snap) = self.context(method, &params) else {
            return Ok(Plan::Forward {
                method: method.to_string(),
                params,
                fix: Fix::None,
            });
        };
        let project = params.get("project").cloned();
        let forward = |mut params: Value, fix: Fix| {
            Self::to_checked(&snap, &mut params);
            Plan::Forward {
                method: method.to_string(),
                params,
                fix,
            }
        };
        let file = self.paired_file(&snap, project.as_ref(), params.get("file"));
        match method {
            "getSourceFile" => {
                return Ok(match file {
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
        if let Some(file) = &file {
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
        if mentions_files(&params, HandleKeys::REQUEST) {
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
            Fix::Diagnostics(snap.clone(), project)
        } else if method == "getImportAdderEdits" {
            match file {
                Some(file) => Fix::Edits(snap.clone(), file),
                None => Fix::Walk(snap.clone()),
            }
        } else {
            Fix::Walk(snap.clone())
        };
        Ok(forward(params, fix))
    }

    fn finish(
        &self,
        up: &dyn Upstream,
        method: &str,
        fix: &Fix,
        value: Value,
    ) -> Result<Value, RpcError> {
        let mut value = match fix {
            Fix::None => value,
            Fix::Walk(snap) => {
                let mut value = value;
                if mentions_files(&value, HandleKeys::response(method)) {
                    self.ensure_all(up, snap)?;
                    self.translate_response(snap, method, &mut value);
                }
                value
            }
            Fix::Diagnostics(snap, project) => match value {
                Value::Array(items) => {
                    let mut value =
                        Value::Array(self.rewrite_diagnostics(snap, project.as_ref(), items));
                    if mentions_files(&value, HandleKeys::response(method)) {
                        self.ensure_all(up, snap)?;
                        self.translate_response(snap, method, &mut value);
                    }
                    value
                }
                value => value,
            },
            Fix::Edits(_, file) => {
                let mut value = value;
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
                value
            }
        };
        if let Some(snap) = fix.snap() {
            Self::from_checked(snap, &mut value);
        }
        if LISTS_GLOBALS.contains(&method) {
            hide_helpers(&mut value);
        }
        Ok(value)
    }
}

/// The continuation token of a `batchRequests` request or answer, if any.
fn continuation_token(value: &Value) -> Option<&str> {
    value
        .get("continuationToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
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
        let state = State::new("/Work/Project".into(), false);
        assert_eq!(Core::key_in(&state, "src/./A.ts"), "/work/project/src/a.ts");
        assert_eq!(Core::key_in(&state, "/x/y/../z.ts"), "/x/z.ts");
        assert_eq!(
            Core::document_key(&state, &json!({ "uri": "file:///Work/My%20Dir/a.ts" })).unwrap(),
            "/work/my dir/a.ts"
        );
        // Windows spellings of one file are one key.
        for name in [
            r"D:\a\Src\errors.ts",
            "d:/a/Src/./errors.ts",
            "D:/a/x/../Src/errors.ts",
        ] {
            assert_eq!(Core::key_in(&state, name), "d:/a/src/errors.ts");
        }
        assert_eq!(
            Core::key_in(&state, r"\\server\share\a.ts"),
            "//server/share/a.ts"
        );
        // Drive letters have no case even where file names do.
        let sensitive = State::new("C:/Work".into(), true);
        assert_eq!(Core::key_in(&sensitive, "Src/A.ts"), "c:/Work/Src/A.ts");
        assert_eq!(
            Core::key_in(&sensitive, r"C:\Work\Src\A.ts"),
            "c:/Work/Src/A.ts"
        );
    }

    #[test]
    fn symbolic_links_lead_to_their_targets() {
        let state = State::new("/w".into(), true);
        let mut request = json!({
            "kind": "layer",
            "files": { "/w/b.ts": "b" },
            "symlinks": {
                "/w/a.ts": { "target": "b.ts" },
                "/w/lib": { "target": "/opt/lib", "host": true },
            },
        });
        let fs = Core::derive_fs_in(&state, &ClientFs::default(), &mut request);
        assert!(matches!(fs.lookup("/w/a.ts"), Source::Known(Some(text)) if &*text == "b"));
        assert!(
            matches!(fs.lookup("/w/lib/x.d.ts"), Source::Host(path) if path == "/opt/lib/x.d.ts")
        );
        assert!(matches!(fs.lookup("/w/c.ts"), Source::Host(path) if path == "/w/c.ts"));
    }

    #[test]
    fn helpers_are_hidden_from_lists_of_names() {
        let mut completions = json!({ "entries": [{ "name": "__tsover_add" }, { "name": "x" }] });
        hide_helpers(&mut completions);
        assert_eq!(completions, json!({ "entries": [{ "name": "x" }] }));
        let mut symbols = json!([
            { "name": "___tsover_add" },
            { "name": "___tsover__enabled" },
            { "name": "__tsover" },
            { "name": "y" },
        ]);
        hide_helpers(&mut symbols);
        assert_eq!(symbols, json!([{ "name": "y" }]));
    }

    #[test]
    fn only_protocol_fields_carry_handles() {
        let request = json!({ "snapshot": 2, "value": "1.#163", "location": "4.#9" });
        let mut seen = Vec::new();
        visit_handles(&request, HandleKeys::REQUEST, &mut |text| {
            seen.push(text.to_string())
        });
        assert_eq!(seen, ["4.#9"]);
        assert!(!mentions_files(
            &json!({ "value": "1.#163" }),
            HandleKeys::REQUEST
        ));
        assert!(mentions_files(
            &json!(["1.2.#3./a.ts"]),
            HandleKeys::response("getReferencesToSymbolInFile")
        ));
        assert!(!mentions_files(
            &json!(["1.2.#3./a.ts"]),
            HandleKeys::response("typeToString")
        ));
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

        fn call_client(&self, method: &str, _: &Value) -> Result<Value, RpcError> {
            Err(RpcError::new(format!("no client to call {method}")))
        }
    }

    fn scripted() -> (Core, Scripted) {
        let file = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/errors/errors.ts"
        )
        .to_string();
        let core = Core::new("/lib".into(), None, "/".into(), true, Writer::Disk);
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
