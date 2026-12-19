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
//!
//! What the rewritten files call is declared in a file only the checked
//! snapshot has (see [`helper_file`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::SystemTime;

use serde_json::{json, Map, Value};

use super::encoded::{self, Decoded, Offsets, Pairing};
use super::wire;

mod files;
mod helper_file;
mod helpers;
mod nodes;
mod operators;
mod orchestrator;
mod output;
mod paths;
mod snapshots;
mod written;
use crate::diagnostics::{self, FileContext, Severity};
use crate::transform::{self, Mode, Rewrite, Transformed};
use helper_file::HelperFile;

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

/// Requests about a project's config or the project itself, which the
/// plain snapshot answers: the checked one may have another config text (see
/// [`HelperFile::config_listing`]).
const ABOUT_PROJECTS: &[&str] = &[
    "getConfigSourceFile",
    "getConfigFileNames",
    "getConfigFileParsingDiagnostics",
    "getDefaultProjectForFile",
];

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

/// Queries about positions, and the queries about nodes that answer them for
/// positions in rewritten operator expressions (see
/// [`PairedFile::in_rewrite`]).
const POSITION_QUERIES: &[(&str, &str)] = &[
    ("getTypeAtPosition", "getTypeAtLocation"),
    ("getSymbolAtPosition", "getSymbolAtLocation"),
    ("getTypesAtPositions", "getTypeAtLocations"),
    ("getSymbolsAtPositions", "getSymbolsAtLocations"),
];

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
    /// The compiler options of its config (`parsedCommandLine.options`).
    options: Value,
    /// Its config file, if it has one.
    config: Option<String>,
    /// Its root files (`parsedCommandLine.fileNames`), when it does not
    /// follow references (`noResolve`): the checked program lists the helper
    /// file with them.
    unresolved_roots: Option<Vec<String>>,
}

impl ProjectInfo {
    /// Whether a boolean compiler option is set.
    fn option(&self, name: &str) -> bool {
        self.options.get(name).and_then(Value::as_bool) == Some(true)
    }
}

/// One file the checked snapshot sees rewritten: its text and the rewrite,
/// shared by every project and snapshot that sees this text. The trees each
/// project parses from it are paired separately ([`FilePair`]), because
/// projects with different parse options parse the same text differently.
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
}

/// The tree of a rewritten file as the user wrote it, as one project
/// parsed it.
struct UserTree {
    tree: Decoded,
    file: Arc<PairedFile>,
    /// The handle of the project it was parsed for, as the client knows it.
    project: Value,
}

/// Both trees of a rewritten file as one project parsed them, with their
/// nodes paired.
struct FilePair {
    user: Arc<UserTree>,
    rewritten: Decoded,
    pairing: Pairing,
}

/// A user tree the client holds, and the snapshots it holds it from.
/// Identical text parses to the same tree, so one tree can belong to
/// several snapshots.
struct TreeEntry {
    user: Arc<UserTree>,
    owners: Vec<u64>,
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

    /// The UTF-8 offset of a UTF-16 position in the user's text, if it is
    /// in a rewritten operator expression or at one of its ends, or in the
    /// plain assignment of one. The rewrite has no position there that
    /// answers like the user's text: what the stock checker answers about is
    /// found in the user's tree (see [`FilePair::touching`]).
    fn in_rewrite(&self, position: u32) -> Option<u32> {
        let at = self.original_offsets.to_utf8(position);
        self.transformed
            .rewrites
            .iter()
            .any(|rewrite| {
                let start = match &rewrite.target {
                    Some(target) if rewrite.assigned => target.original.start,
                    _ => rewrite.site.expression.start,
                };
                start <= at && at <= rewrite.site.expression.end
            })
            .then_some(at)
    }

    /// Whether completions at the UTF-8 offset `at` list members: the word
    /// being typed there follows a `.`.
    fn completes_members(&self, at: u32) -> bool {
        let before = &self.original.as_bytes()[..at as usize];
        let word = before
            .iter()
            .rev()
            .take_while(|byte| operators::is_word(**byte))
            .count();
        let rest = &before[..before.len() - word];
        rest.iter()
            .rev()
            .find(|byte| !byte.is_ascii_whitespace())
            .is_some_and(|byte| *byte == b'.')
    }

    /// Whether completions at a UTF-16 position come from the plain
    /// snapshot: in a rewritten operator expression, where the rewrite would
    /// give an operand the contextual type of a helper's parameter, which
    /// the stock checker does not, unless they list members, whose types
    /// may be those of overloaded operators.
    fn completes_from_user_text(&self, position: u32) -> bool {
        self.in_rewrite(position)
            .is_some_and(|at| !self.completes_members(at))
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
    /// The paired trees requests about this snapshot used, kept alive as
    /// long as it is (see [`State::pairs`]).
    used: Mutex<Vec<Arc<FilePair>>>,
    /// Where the checked program of each project answers the unknown
    /// signature, once asked (see [`Core::unknown_signature_stand_in`]), by
    /// the project's handle key.
    stand_ins: Mutex<HashMap<String, String>>,
    /// The user's files that have names of the helper file, once asked (see
    /// [`written::Written`]).
    written: Mutex<written::Written>,
    /// The client's entry (of `createPrograms` or `reconfigurePrograms`) for
    /// each synthetic program, by its ID.
    programs: Arc<HashMap<String, Value>>,
    /// The synthetic programs whose checked program lists the helper file
    /// among its roots (see [`Core::list_helper_in_programs`]).
    listed: HashSet<String>,
}

impl Snap {
    fn is_paired(&self) -> bool {
        self.files.values().any(|files| !files.is_empty())
    }

    /// The project the client names by `handle`.
    fn project(&self, handle: &Value) -> Option<&ProjectInfo> {
        self.projects
            .iter()
            .find(|project| project.handle == *handle)
    }

    /// The rewritten file at a path key, as `project` sees it, or as any
    /// project does when the request names none.
    fn file(&self, project: Option<&Value>, key: &str) -> Option<&Arc<PairedFile>> {
        match project {
            Some(project) => self.files.get(&handle_key(project))?.get(key),
            None => self.files.values().find_map(|files| files.get(key)),
        }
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
    /// User trees handed to the client, by node ID.
    trees: HashMap<u64, TreeEntry>,
    /// Paired trees, by the node IDs of both trees. The server keeps a tree
    /// while its file's text and parse options stay the same, so a pair
    /// stays valid in the snapshots that follow, and is only fetched again
    /// for files that changed. Live snapshots keep the pairs alive.
    pairs: HashMap<u64, Weak<FilePair>>,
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
            trees: HashMap::new(),
            pairs: HashMap::new(),
            disk: HashMap::new(),
            callback_files: HashMap::new(),
            pages: HashMap::new(),
            next_token: 0,
        }
    }
}

pub struct Core {
    /// The compiler's lib directory.
    lib_dir: String,
    /// Where the checked snapshots have tsover's declarations.
    helpers: HelperFile,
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

enum Fix {
    None,
    /// Translate node handles and file identities of rewritten files, as
    /// the project the request names (if any) sees them.
    Walk(Arc<Snap>, Option<Value>),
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
            Fix::Walk(snap, _) | Fix::Diagnostics(snap, _) | Fix::Edits(snap, _) => Some(snap),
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
    /// Already answered.
    Answer { method: String, value: Value },
}

impl Core {
    /// A core for a compiler with its libraries in `lib_dir`. The checked
    /// snapshots have tsover's declarations in a file in `private_dir`, a
    /// directory of tsover's.
    pub fn new(
        lib_dir: String,
        private_dir: &str,
        cwd: String,
        case_sensitive: bool,
        writer: Writer,
    ) -> Self {
        Self {
            lib_dir,
            helpers: HelperFile::new(private_dir),
            writer,
            state: Mutex::new(State::new(cwd, case_sensitive)),
        }
    }

    // --- Paths ------------------------------------------------------------------

    /// The identity of a file name, formed like the compiler's path keys:
    /// absolute (a relative name, `c:foo` among them, is in the current
    /// directory), with forward slashes, `.` and `..` resolved below the root
    /// (`/`, `c:/`, or a UNC path's `//server/`), and folded to lower case
    /// where file names are case-insensitive. Drive letters are compared
    /// without case everywhere.
    fn key_in(state: &State, name: &str) -> String {
        let path = name.replace('\\', "/");
        let mut key = if paths::root_length(&path) == 0 {
            paths::normalize(&format!("{}/{path}", state.cwd.trim_end_matches('/')))
        } else {
            paths::normalize(&path)
        };
        if !state.case_sensitive {
            return paths::fold_case(&key);
        }
        if key.as_bytes().get(1) == Some(&b':') {
            key[..1].make_ascii_lowercase();
        }
        key
    }

    /// The key of a document identifier: a file name, or `{ uri }`.
    fn document_key(state: &State, document: &Value) -> Option<String> {
        match document {
            Value::String(name) => Some(Self::key_in(state, name)),
            Value::Object(object) => {
                let path = paths::file_uri_path(object.get("uri")?.as_str()?)?;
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
        self.is_lib(name) || name.replace('\\', "/").contains("/node_modules/")
    }

    /// Whether a file is in the compiler's lib directory, or bundled into it.
    fn is_lib(&self, name: &str) -> bool {
        let name = name.replace('\\', "/");
        if name.starts_with("bundled:///") {
            return true;
        }
        name.get(..self.lib_dir.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(&self.lib_dir))
            && name[self.lib_dir.len()..].starts_with('/')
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
            found |=
                parse_handle(text).is_some_and(|handle| state.trees.contains_key(&handle.file));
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
                        .is_some_and(|id| state.trees.contains_key(&id));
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
            "createBuildOrchestrator" => self.build_orchestrator(up, params),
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
                Payload::Json(value) if !fix.is_none() => Ok(Payload::Json(
                    self.finish(up, &method, &params, &fix, value)?,
                )),
                result => Ok(result),
            },
            Plan::Custom {
                method,
                params,
                snap,
            } => self.custom(up, &method, params, &snap),
            Plan::Answer { value, .. } => Ok(Payload::Json(value)),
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
            let results = batch_call(up, requests)?;
            for ((method, params, fix), mut result) in run.drain(..).zip(results) {
                let failed = result
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(|error| !error.is_empty());
                if !failed && !fix.is_none() {
                    let value = result
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or(Value::Null);
                    match self.finish(up, &method, &params, &fix, value) {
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
                Ok(Plan::Answer { method, value }) => {
                    flush(&mut run, &mut responses)?;
                    responses.push(json!({ "method": method, "result": value }));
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
                    .trees
                    .get(&id)
                    .and_then(|entry| entry.owners.iter().find_map(|owner| paired(Some(*owner))));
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

    fn plan(&self, up: &dyn Upstream, method: &str, params: Value) -> Result<Plan, RpcError> {
        let Some(snap) = self.context(method, &params) else {
            return Ok(Plan::Forward {
                method: method.to_string(),
                params,
                fix: Fix::None,
            });
        };
        let answered = match self.hidden_property(up, &snap, method, &params)? {
            Some(value) => Some(value),
            None => self.written_helper_types(up, &snap, method, &params)?,
        };
        if let Some(value) = answered {
            return Ok(Plan::Answer {
                method: method.to_string(),
                value,
            });
        }
        self.plan_paired(up, &snap, method, params)
    }

    /// The plan for a request about the paired snapshot `snap`, as far as
    /// the checked program answers it.
    fn plan_paired(
        &self,
        up: &dyn Upstream,
        snap: &Arc<Snap>,
        method: &str,
        mut params: Value,
    ) -> Result<Plan, RpcError> {
        let snap = snap.clone();
        if ABOUT_PROJECTS.contains(&method) || self.names_helper_file(&params) {
            params["snapshot"] = json!(snap.plain);
            return Ok(Plan::Forward {
                method: method.to_string(),
                params,
                fix: Fix::None,
            });
        }
        let project = params.get("project").cloned();
        if let Some(value) = self.operator_answer(up, &snap, project.as_ref(), method, &params)? {
            return Ok(Plan::Answer {
                method: method.to_string(),
                value,
            });
        }
        let forward = |mut params: Value, fix: Fix| {
            Self::to_checked(&snap, &mut params);
            Plan::Forward {
                method: method.to_string(),
                params,
                fix,
            }
        };
        let file = self.paired_file(&snap, project.as_ref(), params.get("file"));
        let custom = match method {
            "getSourceFile" => file.is_some(),
            "emit" | "emitToString" | "getJavaScriptEmit" | "getDeclarationEmit" => true,
            // Positions in a rewritten operator expression, which are
            // answered through nodes.
            _ if POSITION_QUERIES.iter().any(|(name, _)| *name == method) => {
                file.as_ref().is_some_and(|file| {
                    Self::positions_of(&params)
                        .iter()
                        .any(|position| file.in_rewrite(*position).is_some())
                })
            }
            _ => false,
        };
        if custom {
            return Ok(Plan::Custom {
                method: method.to_string(),
                params,
                snap,
            });
        }
        if method == "getSourceFile" {
            return Ok(forward(params, Fix::None));
        }
        if method == "getCompletionsAtPosition" {
            let position = params.get("position").and_then(Value::as_u64);
            if let (Some(file), Some(position)) = (&file, position) {
                if file.completes_from_user_text(position as u32) {
                    if params.get("includeSymbol") == Some(&json!(true)) {
                        return Ok(Plan::Custom {
                            method: method.to_string(),
                            params,
                            snap,
                        });
                    }
                    params["snapshot"] = json!(snap.plain);
                    return Ok(Plan::Forward {
                        method: method.to_string(),
                        params,
                        fix: Fix::None,
                    });
                }
            }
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
            if method == "getReferencedSymbolsForNode" {
                // The position is in the node's file.
                let node_file = params
                    .get("node")
                    .and_then(Value::as_str)
                    .and_then(parse_handle)
                    .map(|handle| handle.file);
                let pair = match node_file {
                    Some(id) => self.pair_of_user_tree(up, &snap, id, project.as_ref())?,
                    None => None,
                };
                if let Some(pair) = pair {
                    if let Some(position) = params.get("position").and_then(Value::as_u64) {
                        params["position"] =
                            json!(pair.user.file.virtual_position(position as u32));
                    }
                }
            }
            self.translate_request(up, &snap, project.as_ref(), method, &mut params)?;
        }

        let fix = if DIAGNOSTIC_METHODS.contains(&method) {
            Fix::Diagnostics(snap.clone(), project)
        } else if method == "getImportAdderEdits" {
            match file {
                Some(file) => Fix::Edits(snap.clone(), file),
                None => Fix::Walk(snap.clone(), project),
            }
        } else {
            Fix::Walk(snap.clone(), project)
        };
        Ok(forward(params, fix))
    }

    /// The positions a position query asks about.
    fn positions_of(params: &Value) -> Vec<u32> {
        match params.get("positions").and_then(Value::as_array) {
            Some(positions) => positions
                .iter()
                .filter_map(|position| Some(position.as_u64()? as u32))
                .collect(),
            None => params
                .get("position")
                .and_then(Value::as_u64)
                .map(|position| vec![position as u32])
                .unwrap_or_default(),
        }
    }

    /// The answer to `request`, a request to `method` as it was forwarded,
    /// as the client sees it.
    fn finish(
        &self,
        up: &dyn Upstream,
        method: &str,
        request: &Value,
        fix: &Fix,
        value: Value,
    ) -> Result<Value, RpcError> {
        let mut value = match fix {
            Fix::None => value,
            Fix::Walk(snap, project) => {
                let mut value = value;
                if mentions_files(&value, HandleKeys::response(method)) {
                    self.translate_response(up, snap, project.as_ref(), method, &mut value)?;
                }
                value
            }
            Fix::Diagnostics(snap, project) => match value {
                Value::Array(items) => {
                    let mut items = self.rewrite_diagnostics(snap, project.as_ref(), items);
                    if method == "getSemanticDiagnostics" && snap.is_paired() {
                        self.add_written_helper_diagnostics(
                            up,
                            snap,
                            project.as_ref(),
                            request,
                            &mut items,
                        )?;
                    }
                    let mut value = Value::Array(items);
                    if mentions_files(&value, HandleKeys::response(method)) {
                        self.translate_response(up, snap, project.as_ref(), method, &mut value)?;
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
        if let Some(snap) = fix.snap().filter(|snap| snap.is_paired()) {
            Self::from_checked(snap, &mut value);
            self.hide_helpers(up, method, request, &mut value)?;
            self.hide_helper_file(method, &mut value);
        }
        Ok(value)
    }
}

/// The answers to `requests`, sent as one batch, with every page of it.
fn batch_call(up: &dyn Upstream, requests: Vec<Value>) -> Result<Vec<Value>, RpcError> {
    let mut page = json_result(up.call("batchRequests", &json!({ "requests": requests }))?);
    let mut results: Vec<Value> = Vec::new();
    loop {
        results.extend(
            page.get_mut("responses")
                .and_then(Value::as_array_mut)
                .map(std::mem::take)
                .unwrap_or_default(),
        );
        let Some(token) = continuation_token(&page).map(str::to_string) else {
            return Ok(results);
        };
        page = json_result(up.call(
            "batchRequests",
            &json!({ "requests": [], "continuationToken": token }),
        )?);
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
        // `..` stops at a UNC server, and a drive-relative name is relative.
        assert_eq!(
            Core::key_in(&state, "//server/share/../../a.ts"),
            "//server/a.ts"
        );
        assert_eq!(Core::key_in(&state, "C:a.ts"), "/work/project/c:a.ts");
        assert_eq!(
            Core::document_key(&state, &json!({ "uri": "file://Server/Share/a.ts?v=1" })).unwrap(),
            "//server/share/a.ts"
        );
        // Case folds per code point, like the compiler's.
        assert_ne!(
            Core::key_in(&state, "/İ.ts"),
            Core::key_in(&state, "/i\u{307}.ts")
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
    fn names_alone_hide_nothing() {
        // Helpers are told by where they are declared: a symbol of the
        // user's named like one stays.
        let core = Core::new("/lib".into(), "/tsover", "/w".into(), true, Writer::Disk);
        let (_, upstream) = scripted();
        let user = "3.262.#9./w/a.ts";
        let mut symbols = json!([
            { "name": "___tsover_add", "declarations": [user] },
            { "name": "y", "declarations": [] },
        ]);
        let before = symbols.clone();
        core.hide_helpers(&upstream, "getExportsOfSymbol", &Value::Null, &mut symbols)
            .unwrap();
        assert_eq!(symbols, before);
        let mut single = json!({ "name": "___tsover_mod", "declarations": [user] });
        core.hide_helpers(&upstream, "resolveName", &Value::Null, &mut single)
            .unwrap();
        assert_eq!(single["name"], "___tsover_mod");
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
        let core = Core::new("/lib".into(), "/tsover", "/".into(), true, Writer::Disk);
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

    /// A build of a project with operator scopes is refused before the
    /// server starts it, and the projects looked at are released.
    #[test]
    fn builds_of_projects_that_need_tsover_are_refused() {
        let (core, upstream) = scripted();
        let params = json!({ "rootNames": ["/p/tsconfig.json"], "cwd": "/p" });
        let error = core
            .handle(&upstream, "createBuildOrchestrator", params)
            .unwrap_err();
        assert!(error.message.contains("tsc --build"), "{}", error.message);
        let methods = methods(&upstream);
        assert!(
            !methods
                .iter()
                .any(|call| call.starts_with("createBuildOrchestrator")),
            "{methods:?}"
        );
        assert!(
            methods
                .last()
                .is_some_and(|call| call.starts_with("release")),
            "{methods:?}"
        );
    }

    #[test]
    fn line_starts_follow_ecmascript() {
        assert_eq!(line_starts("a\nb\r\nc\rd\u{2028}e"), vec![0, 2, 5, 7, 11]);
    }
}
