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
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::diagnostics::directives::{self as shared_directives, Checking};
use crate::diagnostics::{self, FileContext, Severity};
use crate::directives::{Directives, Moved};
use crate::mapping::{
    self, EditKind, Encoding, Inverse, Inverter, LineIndex, Position, SpanMap, TextEdit,
};
use crate::rpc;
use crate::transform::{self, Mode, Outcome, Rewrite, Transformed, SCAFFOLDING_PREFIX};
use crate::unbound;
use crate::upstream::{self, Upstream};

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
/// The parameter of the method a probe passes an operator expression to.
const PROBE_PARAMETER: &str = "value";
/// Asked for on the editor's behalf when it did not ask itself, so resolved
/// code lenses carry the locations they count.
const LOCATIONS_COMMAND: &str = "tsover.showLocations";
/// JSON-RPC error code for a request that failed.
const REQUEST_FAILED: i64 = -32803;
/// JSON-RPC error code for a message that could not be read.
const PARSE_ERROR: i64 = -32700;
/// JSON-RPC error code for a message that is not a valid request.
const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC error code for a failure inside the proxy.
const INTERNAL_ERROR: i64 = -32603;
/// LSP error code for an answer that no longer fits the document.
const CONTENT_MODIFIED: i64 = -32801;
/// Separates the server's diagnostic result id from the mapping it was
/// reported under, in result ids the editor is given.
const RESULT_ID_SEPARATOR: &str = "~tsover~";
/// Threads that handle messages get a stack deep enough for the most deeply
/// nested message [`rpc::MAX_DEPTH`] lets through.
const HANDLER_STACK: usize = 256 << 20;
/// How often files on disk are looked at for changes nobody reported, at
/// the least. A workspace that takes long to walk is walked less often.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How long the server gets to exit on its own before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long the editor's first requests wait for the shadow scan. A scan that
/// takes longer finishes in the background, and the editor is asked to pull
/// what changed again.
const SCAN_WAIT: Duration = Duration::from_millis(1500);
/// Extensions the scratch project knows, one scratch file each.
const SCRATCH_EXTENSIONS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

/// Every document state gets a number of its own, so diagnostic result ids
/// can tell whether the mapping they were reported under still holds.
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// What the server is given after a document's text when one of its
/// directives is applied here and could be reported unused: a directive
/// that covers nothing, which the server reports unused just when it
/// checks the file and applies directives in it.
const CHECKED: &str = "\n// @ts-expect-error";

/// What [`Document::heard`] holds once the server has said it checks the
/// file, or that it does not.
const CHECKS: u8 = 1;
const SKIPS: u8 = 2;

/// Whether a directive starts at `offset` of `text`, a file named
/// `file_name`: not where what comes before leaves a template, a string or
/// JSX text open, which the sentinel then joins, or a block comment, whose
/// last line the compiler would still take for one.
fn is_a_directive_at(text: &str, file_name: &str, offset: usize) -> bool {
    shared_directives::Directives::of(text, file_name).is_some_and(|directives| {
        directives
            .placed()
            .iter()
            .any(|placed| placed.range.start as usize == offset)
    })
}

/// What the names only tsover declares start with in the server's text
/// where the user wrote them ([`respelled`]): as long as `__tsover`, and far
/// enough from it that the server suggests nothing of tsover's instead.
const RESPELLED: &str = "__zqjxkw";

/// How many document states have a server text of their own, whose
/// spellings are restored on the way to the editor while there are any.
static ALTERED: AtomicUsize = AtomicUsize::new(0);

/// One of [`ALTERED`], for as long as it lives.
struct Altered;

impl Altered {
    fn new() -> Self {
        ALTERED.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Clone for Altered {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl Drop for Altered {
    fn drop(&mut self) {
        ALTERED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Where the names only tsover declares that the server would take for its
/// own start in the text it is given for `text`, rewritten as
/// `transformed`: the user's, and the rewrite's copies of them. Spelled
/// otherwise there, the server reports on them what the stock compiler
/// does, which has no such names, under the project's options.
fn respelled(text: &str, file_name: &str, transformed: Option<&Transformed>) -> Vec<u32> {
    let written = unbound::spellings(text, file_name);
    let Some(output) = transformed else {
        return written.into_iter().map(|range| range.start).collect();
    };
    let mut found = Vec::new();
    for range in written {
        let name = &text[range.start as usize..range.end as usize];
        for (at, _) in output.text.match_indices(name) {
            let (start, end) = (at as u32, (at + name.len()) as u32);
            if !output.map.is_synthesized(start, end)
                && output.map.to_original_range(start, end) == (range.start, range.end)
            {
                found.push(start);
            }
        }
    }
    found
}

/// Gives back what the server's text spells otherwise than the user's
/// ([`Document::server_text`]) in what is on its way to the editor: a
/// directive's documentation, a name in a message.
fn restore_spellings(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text.contains(RESPELLED) {
                *text = text.replace(RESPELLED, SCAFFOLDING_PREFIX);
            }
            if let Some(rearmed) = shared_directives::rearmed(text) {
                *text = rearmed;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(restore_spellings),
        Value::Object(members) => {
            for (key, member) in members.iter_mut() {
                // What the server is handed back as it gave it.
                if key != "data" {
                    restore_spellings(member);
                }
            }
        }
        _ => {}
    }
}

#[derive(Clone)]
struct Document {
    /// The spelling of the URI the server knows this document by.
    uri: String,
    /// Identifies this text and mapping among all states of all documents.
    generation: u64,
    language_id: String,
    version: i64,
    text: String,
    lines: LineIndex,
    transformed: Option<Transformed>,
    virtual_lines: Option<LineIndex>,
    /// The directives next to rewrites, which are applied to what the
    /// server reports by the lines the user wrote rather than by the server.
    directives: Option<Arc<Moved>>,
    /// The text the server is given, where it is not the rewrite's or the
    /// user's: with the directives applied here disarmed, the names only
    /// tsover declares spelled otherwise ([`respelled`]), and the sentinel
    /// that says whether the server checks the file ([`CHECKED`]).
    server_text: Option<String>,
    /// The line of that sentinel in the server's text.
    sentinel: Option<u32>,
    /// Whether the end of the text may make the sentinel no comment: a
    /// template, a string or JSX text left open, which it then joins. A
    /// report on it still says the server checks the file; none says
    /// nothing.
    sentinel_joined: bool,
    /// Whether the server was last heard to check the file, by the
    /// sentinel, shared by the states of the document: for when it cannot
    /// say ([`Document::is_checked`]).
    heard: Arc<AtomicU8>,
    /// Counts the server text among those whose spellings are restored
    /// on the way to the editor ([`restore_spellings`]).
    altered: Option<Altered>,
    /// Open in the editor, as opposed to opened by the proxy alone.
    client_open: bool,
    /// For documents only the proxy opened: the file's modification time when
    /// it was last read, to notice changes nobody told the proxy about.
    disk_modified: Option<SystemTime>,
    encoding: Encoding,
    /// Whether turning the virtual text back gives exactly `text`.
    round_trips: OnceLock<bool>,
    /// The operators outside scopes are probed for overloads, which the
    /// editor is then warned about (see [`State::probes`]).
    probes: bool,
}

/// Documents by key. Requests keep the state they were sent against, so a
/// change is copied on write while an answer is outstanding.
type Documents = HashMap<String, Arc<Document>>;

impl Document {
    fn new(
        uri: &str,
        language_id: &str,
        version: i64,
        text: String,
        client_open: bool,
        encoding: Encoding,
    ) -> Self {
        Self::probed(
            uri,
            language_id,
            version,
            text,
            client_open,
            encoding,
            false,
        )
    }

    /// A document as [`Document::new`] makes it, with the operators outside
    /// scopes probed or not.
    fn probed(
        uri: &str,
        language_id: &str,
        version: i64,
        text: String,
        client_open: bool,
        encoding: Encoding,
        probes: bool,
    ) -> Self {
        let mut document = Self::plain(uri, language_id, text, encoding);
        document.version = version;
        document.client_open = client_open;
        if !client_open {
            document.disk_modified = modified(&document.file_name());
        }
        document.probes = probes;
        let text = std::mem::take(&mut document.text);
        document.set_text(text);
        document
    }

    /// A document exactly as the server sees it, without any rewrite.
    fn plain(uri: &str, language_id: &str, text: String, encoding: Encoding) -> Self {
        Self {
            uri: uri.to_string(),
            generation: 0,
            language_id: language_id.to_string(),
            version: 0,
            lines: LineIndex::with_encoding(&text, encoding),
            text,
            transformed: None,
            virtual_lines: None,
            directives: None,
            server_text: None,
            sentinel: None,
            sentinel_joined: false,
            heard: Arc::default(),
            altered: None,
            client_open: true,
            disk_modified: None,
            encoding,
            round_trips: OnceLock::new(),
            probes: false,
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
        let transformed = match self.rewrite(&text) {
            Outcome::Rewritten(output) => Some(output),
            Outcome::Unchanged | Outcome::Unparseable => None,
        };
        self.install(text, transformed);
    }

    /// What check mode makes of `text`: its scopes rewritten, and where the
    /// document probes, the operators outside them probed.
    fn rewrite(&self, text: &str) -> Outcome {
        let file_name = self.file_name();
        if !self.probes {
            return transform::try_transform(text, &file_name, Mode::Check);
        }
        let options = transform::Options {
            outside: true,
            ..transform::Options::default()
        };
        match transform::transform_with(text, &file_name, Mode::Check, &options) {
            Some(output) => Outcome::Rewritten(output),
            None if parses(text, &file_name) => Outcome::Unchanged,
            None => Outcome::Unparseable,
        }
    }

    fn install(&mut self, text: String, transformed: Option<Transformed>) {
        self.virtual_lines = transformed
            .as_ref()
            .map(|output| LineIndex::with_encoding(&output.text, self.encoding));
        let file_name = self.file_name();
        self.directives = transformed
            .as_ref()
            .zip(Directives::of(&text, &file_name))
            .and_then(|(output, all)| Moved::find(all, output, &file_name))
            .map(Arc::new);
        self.install_server_text(&text, &file_name, transformed.as_ref());
        self.transformed = transformed;
        self.lines = LineIndex::with_encoding(&text, self.encoding);
        self.text = text;
        self.round_trips = OnceLock::new();
        self.generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    }

    /// Applies `didChange` content changes. While the result does not parse,
    /// the previous rewrite is carried along through the edits, so a typo does
    /// not turn every overloaded operator in the file into an error.
    ///
    /// A change that cannot be understood stops the batch: the changes after
    /// it are relative to text that is not known. Returns how many changes
    /// were applied.
    fn apply_changes(&mut self, changes: &[Value]) -> usize {
        let mut text = self.text.clone();
        // The edits in order, to carry the rewrite through if need be.
        let mut edits: Vec<(std::ops::Range<u32>, String)> = Vec::new();
        let mut applied = 0;
        for change in changes {
            let Some(new_text) = change.get("text").and_then(Value::as_str) else {
                break;
            };
            let range = match change.get("range") {
                None | Some(Value::Null) => None,
                Some(range) => match as_range(range) {
                    Some(range) => Some(range),
                    None => break,
                },
            };
            applied += 1;
            let (from, to) = match range {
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
                        edits.push((start..end, inserted.to_string()));
                        text = new_text.to_string();
                        continue;
                    }
                    None => continue,
                },
            };
            edits.push((from..to, new_text.to_string()));
            text.replace_range(from as usize..to as usize, new_text);
        }
        // The same text again is the same state: what was reported on it,
        // and the ids that say so, still hold.
        if text == self.text {
            return applied;
        }
        let transformed = match self.rewrite(&text) {
            Outcome::Rewritten(output) => Some(output),
            Outcome::Unchanged => None,
            Outcome::Unparseable => self.carried(&edits),
        };
        self.install(text, transformed);
        applied
    }

    /// The current rewrite carried through `edits`, applied in order, if it
    /// can be without parsing the result. An edit of a scope directive may
    /// change what is in scope anywhere after it, so it cannot.
    fn carried(&self, edits: &[(std::ops::Range<u32>, String)]) -> Option<Transformed> {
        if touches_a_directive(&self.text, edits) {
            return None;
        }
        edits
            .iter()
            .try_fold(self.transformed.clone()?, |output, (range, text)| {
                match placement(&output.map, range.clone(), text) {
                    Placement::Joins if !edits_a_copy(&output, range.clone()) => {
                        output.edited(range.clone(), text)
                    }
                    // Text apart from the expressions around it is in no copy.
                    Placement::Apart => output.edited_apart(range.start, text),
                    // The text the file has is all that is known.
                    Placement::Joins | Placement::Unknown => None,
                }
            })
    }

    /// Works out what the server is given for `text`, rewritten as
    /// `transformed`, where it is not that: see [`Document::server_text`].
    fn install_server_text(
        &mut self,
        text: &str,
        file_name: &str,
        transformed: Option<&Transformed>,
    ) {
        let written = transformed.map_or(text, |output| output.text.as_str());
        let mut server_text = self.directives.as_ref().map(|moved| moved.disarm(written));
        let respelled = respelled(text, file_name, transformed);
        if !respelled.is_empty() {
            let server_text = server_text.get_or_insert_with(|| written.to_string());
            for at in respelled {
                let at = at as usize;
                server_text.replace_range(at..at + RESPELLED.len(), RESPELLED);
            }
        }
        self.sentinel = None;
        self.sentinel_joined = false;
        // A line break after a backslash would carry on what it ends, as
        // a string, and change what is wrong with it.
        if self
            .directives
            .as_ref()
            .is_some_and(|moved| moved.expects_errors())
            && !written.ends_with('\\')
        {
            let server_text = server_text.get_or_insert_with(|| written.to_string());
            let end = server_text.len();
            self.sentinel = Some(LineIndex::new(server_text).line_count());
            server_text.push_str(CHECKED);
            self.sentinel_joined = !is_a_directive_at(server_text, file_name, end + 1);
        }
        self.altered = server_text.as_ref().map(|_| Altered::new());
        self.server_text = server_text;
    }

    /// Notes whether the server checks the file, as its report on the
    /// sentinel says; gives it back.
    fn hear(&self, checked: bool) -> bool {
        self.heard
            .store(if checked { CHECKS } else { SKIPS }, Ordering::Relaxed);
        checked
    }

    /// Whether the server checks the file, where the sentinel cannot say:
    /// as it last said, or else as the file's pragmas say with the options
    /// a project has unless it sets them.
    fn is_checked(&self) -> bool {
        match self.heard.load(Ordering::Relaxed) {
            CHECKS => true,
            SKIPS => false,
            _ => shared_directives::is_checked(&self.text, &self.file_name(), Checking::default()),
        }
    }

    /// Whether the server is given other text than the user's.
    fn is_rewritten(&self) -> bool {
        self.transformed.is_some() || self.server_text.is_some()
    }

    /// The text the server is given for this document.
    fn server_text(&self) -> &str {
        if let Some(text) = &self.server_text {
            return text;
        }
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
        let Some(output) = &self.transformed else {
            return position;
        };
        let offset = self.offset(position);
        let virtual_offset = if self.starts_a_name(offset) {
            // The server looks at the name starting here, past what the
            // rewrite inserted in front of it: after a compact `a+=b`, the
            // read of the target.
            output.map.to_virtual_token(offset)
        } else {
            output.map.to_virtual(offset)
        };
        self.server_position(virtual_offset)
    }

    /// Whether a name starts at `offset`, with none ending there.
    fn starts_a_name(&self, offset: u32) -> bool {
        let is_name = |ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$';
        let (Some(before), Some(after)) = (
            self.text.get(..offset as usize),
            self.text.get(offset as usize..),
        ) else {
            return false;
        };
        after.chars().next().is_some_and(is_name)
            && !before.chars().next_back().is_some_and(is_name)
    }

    /// Maps a range the editor sent. A rewritten expression the range covers
    /// whole is covered whole as the call it became; one it covers only part
    /// of adds none of its call: a range on an operand is on the operand.
    fn range_to_server(&self, start: Position, end: Position) -> (Position, Position) {
        let Some(output) = &self.transformed else {
            return (start, end);
        };
        if start == end {
            let position = self.to_server(start);
            return (position, position);
        }
        let (start, end) = (self.offset(start), self.offset(end));
        let covered = || {
            output.rewrites.iter().filter(|rewrite| {
                start <= rewrite.site.expression.start && rewrite.site.expression.end <= end
            })
        };
        let virtual_start = covered()
            .filter(|rewrite| rewrite.site.expression.start == start)
            .map(|rewrite| call_start(output, rewrite))
            .min()
            .unwrap_or_else(|| output.map.to_virtual(start));
        let virtual_end = covered()
            .filter(|rewrite| rewrite.site.expression.end == end)
            .map(|rewrite| rewrite.end)
            .max()
            .unwrap_or_else(|| output.map.to_virtual(end));
        (
            self.server_position(virtual_start),
            self.server_position(virtual_end),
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

    /// Whether a server position is where a call the rewrite wrote starts:
    /// everything from there to the end of a helper's name was inserted.
    /// The server reports calls from there, the result read's too.
    fn starts_a_helper_call(&self, position: Position) -> bool {
        let Some(output) = &self.transformed else {
            return false;
        };
        let start = self.server_offset(position);
        output.rewrites.iter().any(|rewrite| {
            start <= rewrite.callee.start && output.map.is_synthesized(start, rewrite.callee.end)
        })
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

/// What the rewrite puts before a helper's name when a local name could
/// shadow it.
const GLOBAL_QUALIFIER: &str = "globalThis.";

/// Where the call a rewrite wrote starts in the virtual text: at its
/// callee, qualified or not. A compound assignment's target sits inside the
/// call, in its left operand.
fn call_start(output: &Transformed, rewrite: &Rewrite) -> u32 {
    let before = &output.text[..rewrite.callee.start as usize];
    let qualifier = if before.ends_with(GLOBAL_QUALIFIER) {
        GLOBAL_QUALIFIER.len()
    } else {
        0
    };
    rewrite.callee.start - qualifier as u32
}

/// Whether an edit of the original text changes something the rewrite
/// copied: a compound assignment's target, read again in the helper call
/// and written again in the function after it; an operand passed again as
/// its second view; or the variable a statement writes once more after a
/// plain assignment. Carrying the rewrite through it would leave the copy
/// as it was. Text added at either end of one may lengthen it, so that
/// counts too.
fn edits_a_copy(output: &Transformed, edit: std::ops::Range<u32>) -> bool {
    let inside =
        |copied: &std::ops::Range<u32>| copied.start <= edit.end && edit.start <= copied.end;
    output.rewrites.iter().any(|rewrite| {
        let site = &rewrite.site;
        (site.compound && inside(&site.left))
            || rewrite
                .target
                .as_ref()
                .is_some_and(|target| inside(&target.original))
            || [&site.left, &site.right]
                .into_iter()
                .zip(&rewrite.views)
                .any(|(operand, view)| view.is_some() && inside(operand))
    })
}

/// Where an edit carried through a rewrite goes, against the text the
/// rewrite inserted where it starts or ends.
#[derive(Debug, PartialEq, Eq)]
enum Placement {
    /// Into the expression that ends or starts there: `.x` after an operand.
    Joins,
    /// Outside of it: a statement after `a += b`, a declaration in front.
    Apart,
    /// Either, which only parsing could tell.
    Unknown,
}

/// Where `text`, replacing `edit` of the original, goes in a carried
/// rewrite. Without parsing, a guess is made only where the text says by
/// how it starts or ends, the way a line break before a declaration does.
fn placement(map: &SpanMap, edit: std::ops::Range<u32>, text: &str) -> Placement {
    let (closes, opens) = (
        map.inserted_at(edit.end)
            .any(|kind| kind == EditKind::Suffix),
        map.inserted_at(edit.start)
            .any(|kind| kind == EditKind::Prefix),
    );
    if edit.start != edit.end {
        let ends_something = text.contains(['\n', '\r', ';', '{', '}', ',', ')', ']']);
        return if (closes || opens) && ends_something {
            Placement::Unknown
        } else {
            Placement::Joins
        };
    }
    match (closes, opens) {
        (false, false) => Placement::Joins,
        (true, false) => after_an_expression(text),
        (false, true) => before_an_expression(text),
        (true, true) => Placement::Unknown,
    }
}

/// [`Placement`] of text inserted where an expression ends.
fn after_an_expression(text: &str) -> Placement {
    let is_name = |ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$';
    let Some(first) = text.chars().next() else {
        return Placement::Joins;
    };
    let optional_chain =
        text.starts_with("?.") && !text[2..].starts_with(|ch: char| ch.is_ascii_digit());
    if is_name(first) || first == '.' {
        return Placement::Joins;
    }
    // What the rewrite puts after the operand, an argument of its own,
    // would be taken into what is left open.
    if matches!(first, '[' | '(' | '`') || optional_chain {
        return match closes_what_it_opens(text) && text != "?." {
            true => Placement::Joins,
            false => Placement::Unknown,
        };
    }
    let rest = text.trim_start_matches([' ', '\t']);
    match rest.chars().next() {
        // After a comma, the operation is a value left unused, which the
        // call it is rewritten to is not.
        None | Some(';' | ')' | ']' | '}') => Placement::Apart,
        Some('\n' | '\r' | '\u{2028}' | '\u{2029}') => {
            // A line break ends a statement unless what follows continues it.
            let next = rest.trim_start();
            let word: String = next.chars().take_while(|ch| is_name(*ch)).collect();
            let starts_statement = next.is_empty()
                || next.starts_with("//")
                || next.starts_with("/*")
                || next.starts_with(|ch: char| {
                    matches!(ch, '{' | '}' | ';' | ')' | ']' | '\'' | '"' | '@' | '#')
                })
                || (!word.is_empty() && word != "in" && word != "instanceof");
            if starts_statement {
                Placement::Apart
            } else {
                Placement::Unknown
            }
        }
        Some(_) => Placement::Unknown,
    }
}

/// Whether `text` closes every bracket and template it opens, strings and
/// comments aside.
fn closes_what_it_opens(text: &str) -> bool {
    let mut open = Vec::new();
    let mut quote = None;
    let mut previous = '\0';
    for ch in text.chars() {
        match (quote, ch) {
            (Some(_), '\\') if previous == '\\' => {
                previous = '\0';
                continue;
            }
            (Some(q), _) if ch == q && previous != '\\' => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(ch),
            (None, '(' | '[' | '{') => open.push(ch),
            (None, ')' | ']' | '}') => {
                let expected = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if open.pop() != Some(expected) {
                    return false;
                }
            }
            (None, _) => {}
        }
        previous = ch;
    }
    open.is_empty() && quote.is_none()
}

/// [`Placement`] of text inserted where an expression starts.
fn before_an_expression(text: &str) -> Placement {
    let is_name = |ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$';
    let Some(last) = text.chars().next_back() else {
        return Placement::Joins;
    };
    // A name or a member access the operand continues, or a unary operator.
    if is_name(last) || matches!(last, '.' | '!' | '~') {
        return Placement::Joins;
    }
    let rest = text.trim_end_matches([' ', '\t']);
    // Operators that bind looser than any tsover rewrites, and what opens
    // or ends a statement.
    match rest.chars().next_back() {
        None => Placement::Apart,
        Some(
            '\n' | '\r' | '\u{2028}' | '\u{2029}' | ';' | '{' | '}' | '(' | '[' | ',' | '=' | ':'
            | '?' | '&' | '|' | '^' | ')',
        ) => Placement::Apart,
        Some('>') if rest.ends_with("=>") => Placement::Apart,
        Some(_) => Placement::Unknown,
    }
}

/// Whether any of `edits`, applied to `text` in order, changes or writes
/// what may be a scope directive, quotes included.
fn touches_a_directive(text: &str, edits: &[(std::ops::Range<u32>, String)]) -> bool {
    let near = |text: &str, range: std::ops::Range<u32>| {
        ["use tsover", "use gpu"].iter().any(|directive| {
            text.match_indices(directive).any(|(at, _)| {
                let (start, end) = (at as u32, (at + directive.len()) as u32);
                start <= range.end + 1 && range.start <= end + 1
            })
        })
    };
    let mut text = text.to_string();
    for (range, inserted) in edits {
        if near(&text, range.clone()) {
            return true;
        }
        text.replace_range(range.start as usize..range.end as usize, inserted);
        if near(&text, range.start..range.start + inserted.len() as u32) {
            return true;
        }
    }
    false
}

/// Turns a document's virtual text back into what the user wrote.
struct DocumentInverter<'a> {
    document: &'a Document,
    file_name: String,
    /// A name the user chose, which is theirs wherever it appears.
    new_name: Option<&'a str>,
}

impl Inverter for DocumentInverter<'_> {
    fn scaffolding(&self, text: &str) -> usize {
        scaffolding_in(text, self.new_name)
    }

    fn invert(
        &self,
        virtual_text: &str,
        fresh: &[std::ops::Range<u32>],
        scaffold: &[std::ops::Range<u32>],
    ) -> Option<Inverse> {
        // A helper call the user writes may have been copied too.
        let fresh_calls = !words(&self.document.text)
            .any(|word| transform::Operator::from_helper(word).is_some());
        transform::untransform(
            virtual_text,
            &self.file_name,
            fresh,
            Some(scaffold),
            fresh_calls,
        )
    }

    fn round_trips(
        &self,
        original: &str,
        virtual_text: &str,
        scaffold: &[std::ops::Range<u32>],
    ) -> bool {
        *self.document.round_trips.get_or_init(|| {
            self.invert(virtual_text, &[], scaffold)
                .is_some_and(|inverse| inverse.text == original)
        })
    }

    fn overloads(&self, text: &str, operators: &[u32]) -> bool {
        if operators.is_empty() {
            return true;
        }
        let outside = transform::operators_outside_scopes(text, &self.file_name);
        !outside
            .iter()
            .any(|site| operators.binary_search(&site.token.start).is_ok())
    }

    fn copies(&self) -> Vec<mapping::Copied> {
        self.document
            .transformed
            .as_ref()
            .map_or_else(Vec::new, Transformed::copies)
    }
}

#[derive(Default)]
struct Pending {
    method: String,
    /// The document the request was about.
    key: Option<String>,
    /// The documents as they were when the request was sent. The answer is
    /// about them, not about whatever the editor typed since.
    documents: Arc<Documents>,
    /// For a hover that was redirected to a rewritten operator: its token.
    operator: Option<(Position, Position)>,
    /// The id the editor used. The server knows every request by an id the
    /// proxy chose.
    client_id: Option<Value>,
    /// The parameters as sent to the server, to ask again.
    params: Option<Value>,
    /// Signature help: where else to ask, innermost first, in the server's
    /// coordinates.
    retry: Vec<Position>,
    /// Signature help was asked for inside a rewritten operator expression,
    /// where it may be about a helper.
    inside_rewrite: bool,
    /// Code actions: each diagnostic as sent to the server and as the editor
    /// sent it, so the actions can refer to the editor's own objects.
    diagnostics: Vec<(Value, Value)>,
    /// Answered from a scratch document, so already in the user's coordinates.
    scratch: bool,
    /// The parameters as the editor sent them.
    original: Option<Value>,
    /// Selection ranges: for each position at or inside a rewritten operator token,
    /// the token, which is the innermost range there.
    tokens: Vec<Option<(Position, Position)>>,
}

/// A request whose results may come in parts: its method, document, the
/// documents as they were when it was sent, and its parameters as the editor
/// sent them.
type PartialRequest = (String, Option<String>, Arc<Documents>, Option<Value>);

/// The private project formatting requests are answered in.
#[derive(Default)]
enum Scratch {
    #[default]
    Unused,
    Ready {
        directory: PathBuf,
        /// The directory's own name, which nothing else uses.
        name: String,
        /// The files the proxy created in it, and nothing else, are removed
        /// at the end.
        files: Vec<PathBuf>,
        /// `document_key` of the directory, with a trailing slash.
        key: String,
        version: i64,
    },
    Failed,
}

#[derive(Default)]
struct State {
    documents: Arc<Documents>,
    /// The numbers of the semantic tokens answer being routed, read apart
    /// from it ([`token_answer`]).
    token_data: Option<Vec<u32>>,
    /// Requests sent to the server, by the id the proxy gave them.
    pending: HashMap<String, Pending>,
    /// The id the server knows each outstanding editor request by, by the
    /// editor's id.
    in_flight: HashMap<String, Value>,
    /// Requests sent to the editor on the server's behalf: the server's id,
    /// by the id the editor was given.
    forwarded: HashMap<String, Value>,
    /// The other way round, for cancellations the server sends.
    forwarded_ids: HashMap<String, Value>,
    /// Requests the proxy sent the editor itself.
    own_requests: HashSet<String>,
    next_server_id: u64,
    next_client_id: u64,
    /// The URI spelling the server knows each file by, which is the first
    /// one it was told. Two spellings of one file in one batch of changes
    /// would let the server apply a close of one after an open of the other.
    spellings: HashMap<String, String>,
    /// Watcher registrations for the scratch project, which the editor never
    /// saw.
    hidden_registrations: HashSet<String>,
    roots: Vec<PathBuf>,
    encoding: Encoding,
    scratch: Scratch,
    /// The code lens command was asked for by the proxy, not the editor.
    lens_command_injected: bool,
    /// Partial result tokens, with the request each belongs to.
    partial: HashMap<String, PartialRequest>,
    /// Set once the workspace should be scanned for files to shadow.
    scan_requested: bool,
    /// Folders the editor added to the workspace, still to be scanned.
    added_roots: Vec<PathBuf>,
    /// `workspace/*/refresh` requests the editor supports.
    refreshable: Vec<&'static str>,
    /// The editor's messages are held back until the shadow scan is done.
    scan_waiting: bool,
    /// For each document, the state it was in when the editor was last told
    /// its diagnostics, and how many of each code there were.
    reported: HashMap<String, (u64, HashMap<String, usize>)>,
    /// Documents the editor opens have the operators outside scopes probed
    /// for overloads, where one can exist (see [`runtime_resolves`]). That
    /// makes checking them several times the work for the server, so it is
    /// asked for with `TSOVER_PROBE_OUTSIDE=1`. Shadows are never probed:
    /// nothing reports on them.
    probes: bool,
}

/// What a mapping function needs to know about the session.
struct View<'a> {
    documents: &'a Documents,
    scratch: Option<&'a str>,
    encoding: Encoding,
    /// The new name of a rename: the user's own text wherever the server
    /// writes it, even when it is spelled like one of the helpers.
    new_name: Option<&'a str>,
    /// The numbers of semantic tokens read apart from the answer they are
    /// in ([`token_answer`]), whose `data` is then empty.
    token_data: Option<Vec<u32>>,
}

impl State {
    fn view(&self) -> View<'_> {
        self.view_of(&self.documents)
    }

    /// A view of the documents as they were at some point.
    fn view_of<'a>(&'a self, documents: &'a Documents) -> View<'a> {
        View {
            documents,
            scratch: match &self.scratch {
                Scratch::Ready { key, .. } => Some(key.as_str()),
                _ => None,
            },
            encoding: self.encoding,
            new_name: None,
            token_data: None,
        }
    }

    fn document(&self, key: &str) -> Option<&Document> {
        self.documents.get(key).map(|document| &**document)
    }

    fn document_mut(&mut self, key: &str) -> Option<&mut Document> {
        Arc::make_mut(&mut self.documents)
            .get_mut(key)
            .map(Arc::make_mut)
    }

    fn insert_document(&mut self, key: String, document: Document) {
        Arc::make_mut(&mut self.documents).insert(key, Arc::new(document));
    }

    fn remove_document(&mut self, key: &str) -> Option<Arc<Document>> {
        if !self.documents.contains_key(key) {
            return None;
        }
        Arc::make_mut(&mut self.documents).remove(key)
    }

    /// An id for a request to the server. The server never sees the
    /// editor's own ids, so none can be mistaken for another.
    fn server_id(&mut self) -> Value {
        self.next_server_id += 1;
        json!(self.next_server_id)
    }

    /// An id for a request to the editor.
    fn client_id(&mut self) -> Value {
        self.next_client_id += 1;
        json!(format!("tsover:{}", self.next_client_id))
    }

    /// A request of the proxy's own to the editor.
    fn own_request(&mut self, method: &str) -> Value {
        let id = self.client_id();
        self.own_requests.insert(id.to_string());
        json!({ "jsonrpc": "2.0", "id": id, "method": method })
    }

    /// Asks the editor to pull again everything it can: answers it holds
    /// were given before a shadow changed.
    fn refresh_requests(&mut self) -> Vec<Value> {
        self.refreshable
            .clone()
            .into_iter()
            .map(|method| self.own_request(method))
            .collect()
    }

    /// The spelling of `uri` to give the server.
    fn server_uri(&mut self, key: &str, uri: &str) -> String {
        self.spellings
            .entry(key.to_string())
            .or_insert_with(|| uri.to_string())
            .clone()
    }

    /// The scratch directory's name, once there is one.
    fn scratch_name(&self) -> Option<&str> {
        match &self.scratch {
            Scratch::Ready { name, .. } => Some(name),
            _ => None,
        }
    }
}

impl View<'_> {
    fn is_scratch(&self, key: &str) -> bool {
        self.scratch.is_some_and(|prefix| key.starts_with(prefix))
    }

    fn document(&self, key: &str) -> Option<&Document> {
        self.documents.get(key).map(|document| &**document)
    }

    /// The document behind a key: the one the proxy keeps, or the file on
    /// disk, which is what the server reads for documents nobody opened.
    fn source(&self, key: &str, uri: &str) -> Option<Cow<'_, Document>> {
        if let Some(document) = self.document(key) {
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
    let hex = |byte: u8| (byte as char).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push((high * 16 + low) as u8);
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
    let rest = uri
        .get(..7)?
        .eq_ignore_ascii_case("file://")
        .then(|| &uri[7..])?;
    let slash = rest.find('/').unwrap_or(rest.len());
    let authority = percent_decode(&rest[..slash]);
    let decoded = percent_decode(&rest[slash..]);
    // `file://server/share/a.ts` is the UNC path `//server/share/a.ts`.
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Some(format!("//{authority}{decoded}"));
    }
    if decoded.is_empty() {
        return None;
    }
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
    if let Some(unc) = text.strip_prefix("//") {
        // The server becomes the authority.
        uri.truncate("file:".len());
        uri.push_str("//");
        let (server, rest) = unc.split_at(unc.find('/').unwrap_or(unc.len()));
        uri.push_str(server);
        for byte in rest.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    uri.push(byte as char)
                }
                other => uri.push_str(&format!("%{other:02X}")),
            }
        }
        return uri;
    }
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
        Some(path) => folded(path),
        None => uri.to_string(),
    }
}

/// The key of a file name the server put in a result (completion data).
fn path_key(path: &str) -> String {
    folded(path.replace('\\', "/"))
}

/// A path as the file system tells paths apart: on Windows, any letter in
/// either case, `Ä` included, names the same file.
fn folded(path: String) -> String {
    if cfg!(windows) {
        case_folded(&path)
    } else {
        path
    }
}

fn case_folded(path: &str) -> String {
    path.to_lowercase()
}

// --- JSON helpers -----------------------------------------------------------

/// A position: an object with a numeric `line` and `character`. Other
/// properties are allowed, and kept when the position is rewritten.
fn as_position(value: &Value) -> Option<Position> {
    let object = value.as_object()?;
    let number = |name: &str| {
        object
            .get(name)?
            .as_u64()
            .map(|number| number.min(u64::from(u32::MAX)) as u32)
    };
    Some(Position {
        line: number("line")?,
        character: number("character")?,
    })
}

fn position_json(position: Position) -> Value {
    json!({ "line": position.line, "character": position.character })
}

/// A range: an object whose `start` and `end` are positions.
fn as_range(value: &Value) -> Option<(Position, Position)> {
    let object = value.as_object()?;
    Some((
        as_position(object.get("start")?)?,
        as_position(object.get("end")?)?,
    ))
}

fn range_json(start: Position, end: Position) -> Value {
    json!({ "start": position_json(start), "end": position_json(end) })
}

/// Moves a position [`as_position`] accepted, keeping anything else in it.
fn set_position(value: &mut Value, position: Position) {
    if let Some(object) = value.as_object_mut() {
        object.insert("line".to_string(), json!(position.line));
        object.insert("character".to_string(), json!(position.character));
    }
}

/// Moves a range [`as_range`] accepted, keeping anything else in it.
fn set_range(value: &mut Value, start: Position, end: Position) {
    if let Some(object) = value.as_object_mut() {
        if let Some(value) = object.get_mut("start") {
            set_position(value, start);
        }
        if let Some(value) = object.get_mut("end") {
            set_position(value, end);
        }
    }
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
        if let Some(document) = context.and_then(|key| view.document(key)) {
            let (start, end) = document.range_to_server(start, end);
            set_range(value, start, end);
        }
        return;
    }
    if let Some(position) = as_position(value) {
        if let Some(document) = context.and_then(|key| view.document(key)) {
            set_position(value, document.to_server(position));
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
        if let Some(document) = context.and_then(|key| view.document(key)) {
            let (start, end, synthesized) = document.range_to_client(start, end);
            set_range(value, start, end);
            return synthesized;
        }
        return false;
    }
    if let Some(position) = as_position(value) {
        if let Some(document) = context.and_then(|key| view.document(key)) {
            set_position(value, document.to_client(position));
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

/// What wrote a set of edits, which says how they may be mapped.
#[derive(Clone, Copy)]
enum Writer<'a> {
    /// A completion or an inlay hint: names, members and annotations, which
    /// bind the same next to any operator.
    Names,
    /// A workspace edit, which may put any expression in place of an
    /// operand: a code action, or a rename to the given name.
    Workspace(Option<&'a str>),
}

/// Carries LSP text edits the server made to a document over to the text the
/// user sees. `None` if they cannot be expressed there.
fn map_text_edits(document: &Document, edits: &[Value], writer: Writer) -> Option<Vec<Value>> {
    let new_name = match writer {
        Writer::Workspace(new_name) => new_name,
        Writer::Names => None,
    };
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
            .all(|edit| scaffolding_in(&edit.text, new_name) == 0)
    {
        return Some(edits.to_vec());
    }
    let identity = SpanMap::default();
    let map = document
        .transformed
        .as_ref()
        .map_or(&identity, |output| &output.map);
    // Where the server edits the workspace: the targets the rewrite copies,
    // of compound assignments and of plain ones it writes once more, where
    // an edit of one copy alone cannot be mapped one to one; and the edges
    // of operands, where an edit may put any expression: the helper call
    // keeps it apart, the operator might not. A completion is the user's
    // own edit of the text, wherever the rewrite copied it to.
    let mut guarded: Vec<std::ops::Range<u32>> = Vec::new();
    for rewrite in document
        .transformed
        .iter()
        .flat_map(|output| &output.rewrites)
        .filter(|_| matches!(writer, Writer::Workspace(_)))
    {
        let site = &rewrite.site;
        let targets = [
            site.compound.then(|| site.left.clone()),
            rewrite
                .target
                .as_ref()
                .map(|target| target.original.clone()),
        ];
        for target in targets.into_iter().flatten() {
            guarded.push(map.to_virtual(target.start)..map.to_virtual(target.end));
        }
        for edge in [
            site.left.start,
            site.left.end,
            site.right.start,
            site.right.end,
        ] {
            let edge = map.to_virtual(edge);
            guarded.push(edge..edge);
        }
    }
    let inverter = DocumentInverter {
        document,
        file_name: document.file_name(),
        new_name,
    };
    let mapped = mapping::map_edits(
        &document.text,
        document.server_text(),
        map,
        &plain,
        &guarded,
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
    let mapped = map_text_edits(document, edits, Writer::Names)?;
    (mapped.len() == edits.len()).then_some(mapped)
}

/// How much of the rewrite's scaffolding a text contains, leaving out a
/// name the user chose.
fn scaffolding_in(text: &str, new_name: Option<&str>) -> usize {
    let own = new_name
        .filter(|name| transform::is_scaffolding_name(name))
        .map_or(0, |name| words(text).filter(|word| *word == name).count());
    transform::scaffolding(text).saturating_sub(own)
}

fn has_scaffolding(edits: &[Value], new_name: Option<&str>) -> bool {
    edits.iter().any(|edit| {
        edit.get("newText")
            .and_then(Value::as_str)
            .is_some_and(|text| scaffolding_in(text, new_name) > 0)
    })
}

/// Edits of one document inside a workspace edit.
fn map_document_edits(uri: &str, edits: &mut Value, view: &View) -> bool {
    let Some(list) = edits.as_array() else {
        return true;
    };
    let key = document_key(uri);
    match view.source(&key, uri) {
        Some(document) => match map_text_edits(&document, list, Writer::Workspace(view.new_name)) {
            Some(mapped) => {
                *edits = Value::Array(mapped);
                true
            }
            None => false,
        },
        // Nothing to compare with; only edits without scaffolding are safe.
        None => !has_scaffolding(list, view.new_name),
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
                    .document(&key)
                    .is_some_and(|document| !document.client_open)
                {
                    if let Some(Value::Object(document)) = change.get_mut("textDocument") {
                        document.insert("version".to_string(), Value::Null);
                    }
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
    let Some(document) = key.and_then(|key| view.document(key)) else {
        let mut all = additional.clone();
        all.extend(
            main.and_then(|edit| edit.get("newText").cloned())
                .map(|text| json!({ "newText": text })),
        );
        return !has_scaffolding(&all, None);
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
                let document = key.and_then(|key| view.document(key));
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
                match key.and_then(|key| view.document(key)) {
                    Some(document) => match map_text_edits(document, &edits, Writer::Names) {
                        Some(mapped) => {
                            object.insert("textEdits".to_string(), Value::Array(mapped));
                        }
                        None => {
                            object.remove("textEdits");
                        }
                    },
                    None if has_scaffolding(&edits, None) => {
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
    let text = match view.document(key) {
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
    let Some(document) = view.document(key) else {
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
    // Where each starts in the user's text, if a directive could hide it.
    let mut starts = Vec::with_capacity(items.len());
    // Whether the server reported the sentinel: it checks the file.
    let mut checked = false;
    let sentinel = document
        .sentinel
        .map(|line| Position { line, character: 0 });
    let reported = std::mem::take(items);
    let checker_from = match (&document.directives, &document.transformed) {
        (Some(_), Some(output)) => checker_reports_from(
            &reported,
            document.server_position(output.text.len() as u32),
            sentinel,
        ),
        _ => None,
    };
    // Where in `result` what the checker reports starts.
    let mut checker_at = 0;
    let count = reported.len();
    for (index, mut diagnostic) in reported.into_iter().enumerate() {
        if Some(index) == checker_from {
            checker_at = result.len();
        }
        let Some((start, end)) = diagnostic.get("range").and_then(as_range) else {
            result.push(diagnostic);
            starts.push(None);
            continue;
        };
        // The sentinel's own report alone: what else is reported past the
        // end of the user's text, as an unclosed call, is about its end.
        if Some(start) == sentinel && diagnostic_code(&diagnostic) == shared_directives::UNUSED {
            checked = true;
            continue;
        }
        let range = document.server_offset(start)..document.server_offset(end);
        let message = diagnostic
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let outcome = diagnostics::rewrite(&context, range, diagnostic_code(&diagnostic), &message);
        let source = diagnostic.get("source").cloned();

        if let Some(kept) = outcome.keep {
            unbind_suggestion(&mut diagnostic);
            diagnostic["range"] =
                range_json(document.position(kept.start), document.position(kept.end));
            if let Some(related) = diagnostic.get_mut("relatedInformation") {
                map_to_client(related, Some(key), view);
            }
            starts.push(directives_hide(&diagnostic).then_some(kept.start));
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
            starts.push(directives_hide(&added).then_some(synthetic.range.start));
            result.push(added);
        }
    }
    if checker_from == Some(count) {
        checker_at = result.len();
    }
    if let Some(moved) = &document.directives {
        let checked = match (sentinel, checked, document.sentinel_joined) {
            (None, ..) | (Some(_), false, true) => document.is_checked(),
            (Some(_), checked, _) => document.hear(checked),
        };
        apply_directives(&mut result, &starts, checker_at, moved, checked, document);
    }
    *items = result;
}

/// A name the server cannot find, where it suggests one only tsover
/// declares, is reported as the stock compiler does when it has no other
/// name to suggest.
fn unbind_suggestion(diagnostic: &mut Value) {
    const CANNOT_FIND_NAME_DID_YOU_MEAN: i64 = 2552;
    if diagnostic_code(diagnostic) != CANNOT_FIND_NAME_DID_YOU_MEAN {
        return;
    }
    let Some(message) = diagnostic.get("message").and_then(Value::as_str) else {
        return;
    };
    let Some((name, suggested)) = message.split_once(" Did you mean '") else {
        return;
    };
    if suggested
        .strip_suffix("'?")
        .is_some_and(unbound::is_declared_by_tsover)
    {
        diagnostic["message"] = json!(name);
        diagnostic["code"] = json!(2304);
    }
}

/// Inserts a diagnostic the compiler checks where it sorts them: by where
/// they start, among those from `checker_at` on, after what the parser
/// reports, and ahead of suggestions and what declaration emit reports.
/// `starts` says where each of `items` starts, for those a directive could
/// hide, and has the new one inserted as well.
fn insert_checked(
    items: &mut Vec<Value>,
    starts: &mut Vec<Option<u32>>,
    checker_at: usize,
    item: Value,
    start: u32,
) {
    let at = starts
        .iter()
        .skip(checker_at)
        .position(|other| other.is_some_and(|other| other > start))
        .map(|at| checker_at + at)
        .or_else(|| {
            starts
                .iter()
                .rposition(Option::is_some)
                .map(|last| (last + 1).max(checker_at))
        })
        .or_else(|| {
            items.iter().position(|item| {
                !matches!(item.get("severity").and_then(Value::as_i64), Some(1 | 2))
            })
        })
        .unwrap_or(items.len());
    items.insert(at, item);
    starts.insert(at, Some(start));
}

/// Where what the checker reports starts among `reported`, the server's
/// report on a document whose text ends at `end`, which it reports after
/// what the parser does. With a report on the `sentinel`, the last thing
/// the checker reports, it is the run sorted by where each starts that
/// ends there: what the parser reports last can be taken for the
/// checker's where it starts no later than what the checker reports
/// first. Without one, it is past what is reported at the end of the text
/// or beyond, which only the parser reports.
fn checker_reports_from(
    reported: &[Value],
    end: Position,
    sentinel: Option<Position>,
) -> Option<usize> {
    let starts: Vec<Option<Position>> = reported
        .iter()
        .map(|item| item.get("range").and_then(as_range).map(|(start, _)| start))
        .collect();
    let found =
        sentinel.and_then(|sentinel| starts.iter().position(|start| *start == Some(sentinel)));
    let Some(mut from) = found else {
        return starts
            .iter()
            .rposition(|start| start.is_some_and(|start| start >= end))
            .map(|last| last + 1);
    };
    while from > 0
        && matches!((starts[from - 1], starts[from]), (Some(before), Some(after)) if before <= after)
    {
        from -= 1;
    }
    Some(from)
}

/// Whether the compiler would let a directive hide a diagnostic: what it
/// checks and binds, but no suggestion, nothing declaration emit reports, and
/// nothing tsover adds.
fn directives_hide(diagnostic: &Value) -> bool {
    let code = diagnostic_code(diagnostic);
    let declaration_emit =
        (4000..4100).contains(&code) || (9005..9040).contains(&code) || matches!(code, 2742 | 2883);
    matches!(
        diagnostic.get("severity").and_then(Value::as_i64),
        Some(1 | 2)
    ) && diagnostic.get("source").and_then(Value::as_str) != Some("tsover")
        && !declaration_emit
}

/// Hides what the directives next to rewrites cover in the user's text, and
/// reports those `@ts-expect-error` that hide nothing, among what the
/// compiler checks, from `checker_at` of `items` on, where it sorts them.
fn apply_directives(
    items: &mut Vec<Value>,
    starts: &[Option<u32>],
    checker_at: usize,
    moved: &Moved,
    checked: bool,
    document: &Document,
) {
    let (keep, unused) = moved.apply(starts);
    let checker_at = keep[..checker_at].iter().filter(|keep| **keep).count();
    let (kept, mut starts): (Vec<Value>, Vec<Option<u32>>) = std::mem::take(items)
        .into_iter()
        .zip(starts.iter().copied())
        .zip(keep)
        .filter_map(|(item, keep)| keep.then_some(item))
        .unzip();
    *items = kept;
    // Where the server applies no directives, it reports none unused.
    for range in unused.into_iter().filter(|_| checked) {
        let unused = json!({
            "range": range_json(document.position(range.start), document.position(range.end)),
            "severity": 1,
            "code": 2578,
            "source": "ts",
            "message": "Unused '@ts-expect-error' directive.",
        });
        insert_checked(items, &mut starts, checker_at, unused, range.start);
    }
}

/// Rewrites one document's diagnostic report. Its result id is tied to the
/// document state it was mapped with, see [`decode_result_id`]. `previous`
/// is the result id the editor sent for the document, if any.
fn rewrite_diagnostic_report(report: &mut Value, key: &str, view: &View, previous: Option<&Value>) {
    if let Some(Value::Array(items)) = report.get_mut("items") {
        rewrite_diagnostics(items, key, view);
    }
    stamp_result_id(report, key, view, previous);
    if let Some(Value::Object(related)) = report.get_mut("relatedDocuments") {
        for (uri, report) in related.iter_mut() {
            let key = document_key(uri);
            if let Some(Value::Array(items)) = report.get_mut("items") {
                rewrite_diagnostics(items, &key, view);
            }
            stamp_result_id(report, &key, view, None);
        }
    }
}

/// Ties a report's result id to the states of the documents its ranges
/// were mapped with: its own, and those its related information points into.
/// An unchanged report has no items: the editor keeps the ones it has, so
/// they were mapped with what the result id it sent says, which still holds
/// or the server would not have been asked whether anything changed.
fn stamp_result_id(report: &mut Value, key: &str, view: &View, previous: Option<&Value>) {
    let own = generation_of(view.documents, key);
    if report.get("kind").and_then(Value::as_str) == Some("unchanged") {
        let related = previous
            .and_then(Value::as_str)
            .map_or_else(Vec::new, stamped_related);
        if let Some(Value::String(result_id)) = report.get_mut("resultId") {
            *result_id = encode_result_id(result_id, own, &related);
        }
        return;
    }
    let mut related: Vec<u64> = report
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("relatedInformation").and_then(Value::as_array))
        .flatten()
        .filter_map(|related| related.pointer("/location/uri").and_then(Value::as_str))
        .filter_map(|uri| view.documents.get(&document_key(uri)))
        .map(|document| document.generation)
        .filter(|generation| *generation != own)
        .collect();
    related.sort_unstable();
    related.dedup();
    if let Some(Value::String(result_id)) = report.get_mut("resultId") {
        *result_id = encode_result_id(result_id, own, &related);
    }
}

// --- Results that need more than position mapping ---------------------------

/// Semantic tokens are a delta-encoded stream of positions. They come in
/// order, so they are mapped in one pass over the text and the edits.
fn remap_semantic_tokens(result: &mut Value, document: &Document, read_apart: Option<&[u32]>) {
    let (Some(output), Some(virtual_lines)) = (&document.transformed, &document.virtual_lines)
    else {
        return;
    };
    let Some(Value::Array(data)) = result.get_mut("data") else {
        return;
    };
    let parsed: Vec<u32>;
    let numbers = match read_apart {
        Some(numbers) => numbers,
        None => {
            parsed = data
                .iter()
                .filter_map(|item| item.as_u64().map(|n| n as u32))
                .collect();
            &parsed
        }
    };
    let mut offsets = virtual_lines.offsets(&output.text);
    let mut ranges = output.map.original_cursor();
    let mut positions = document.lines.positions(&document.text);
    let mut remapped = Vec::with_capacity(numbers.len());
    let (mut line, mut character) = (0u32, 0u32);
    let mut previous = Position {
        line: 0,
        character: 0,
    };
    let mut last_end = 0;
    for token in numbers.chunks_exact(5) {
        if token[0] != 0 {
            line += token[0];
            character = token[1];
        } else {
            character += token[1];
        }
        let start = offsets.offset(Position { line, character });
        let end = offsets.offset(Position {
            line,
            character: character + token[2],
        });
        // Out of order tokens are not the server's; they would need the
        // cursor to go back.
        if start < last_end {
            continue;
        }
        last_end = end;
        let (original_start, original_end, synthesized) = ranges.next_range(start, end);
        if synthesized {
            continue;
        }
        let (from, to) = (
            positions.position(original_start),
            positions.position(original_end),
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
/// they map onto their neighbours and are folded away. Inside an operator
/// token the token itself comes first, as `tokens` says.
fn remap_selection_ranges(
    result: &mut Value,
    document: &Document,
    tokens: &[Option<(Position, Position)>],
) {
    let Value::Array(items) = result else { return };
    for (index, item) in items.iter_mut().enumerate() {
        let mut chain = Vec::new();
        let mut link = Some(&*item);
        while let Some(current) = link {
            if let Some((start, end)) = current.get("range").and_then(as_range) {
                chain.push((start, end));
            }
            link = current.get("parent");
        }
        let mut mapped: Vec<(Position, Position)> = Vec::with_capacity(chain.len());
        if let Some(Some(token)) = tokens.get(index) {
            mapped.push(*token);
        }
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
        if !item.is_object() {
            return false;
        }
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

/// Globals `globals.d.ts` declares besides the helpers and the `__tsover`
/// namespace. No program has them without tsover.
const MARKERS: &[&str] = &["__tsover__enabled"];

/// Whether a name is one of the declarations tsover adds to every program.
/// `__tsover_test` is the user's own.
fn is_tsover_name(name: &str) -> bool {
    transform::is_scaffolding_name(name) || MARKERS.contains(&name)
}

/// Whether a completion item may be one of tsover's own declarations: the
/// helpers and markers are variables, `__tsover` a namespace, and the
/// runtime exports functions of the helpers' names to be imported.
fn may_be_tsovers_own(item: &Value) -> bool {
    const VARIABLE: u64 = 6;
    const MODULE: u64 = 9;
    let kind = item.get("kind").and_then(Value::as_u64);
    matches!(kind, Some(VARIABLE | MODULE)) || item.pointer("/data/autoImport").is_some()
}

/// The identifiers in a text.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
        .filter(|word| !word.is_empty())
}

/// Whether a label, a signature say, names one of tsover's declarations.
fn is_helper_label(label: &str) -> bool {
    words(label).any(is_tsover_name)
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
        if parameter == PROBE_PARAMETER {
            // The probe's argument starts after the parenthesis that
            // follows the method's name.
            let offset = document.server_offset(position);
            return !output
                .rewrites
                .iter()
                .any(|rewrite| rewrite.outside && rewrite.helper.end + 1 == offset);
        }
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
/// The calls the rewrite wrote are left out, whatever they call.
fn remap_calls(result: &mut Value, incoming: bool, key: Option<&str>, view: &View) {
    let Value::Array(calls) = result else { return };
    calls.retain_mut(|call| {
        let item_field = if incoming { "from" } else { "to" };
        let Some(item) = call.get_mut(item_field) else {
            return false;
        };
        if map_to_client(item, None, view) {
            return false;
        }
        let ranges_key = if incoming {
            item.get("uri").and_then(Value::as_str).map(document_key)
        } else {
            key.map(str::to_string)
        };
        if let Some(ranges) = call.get_mut("fromRanges") {
            let document = ranges_key.as_deref().and_then(|key| view.document(key));
            if let (Some(document), Value::Array(items)) = (document, &mut *ranges) {
                items.retain(|range| {
                    !as_range(range).is_some_and(|(start, _)| document.starts_a_helper_call(start))
                });
            }
            map_to_client(ranges, ranges_key.as_deref(), view);
            if ranges.as_array().is_some_and(Vec::is_empty) {
                return false;
            }
        }
        true
    });
    // The stock server answers no calls with nothing at all.
    if calls.is_empty() {
        *result = Value::Null;
    }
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
/// or not at all, when the `this` type is a `Report` of an error. It keeps
/// the format the server chose for the editor. An answer that cannot be read
/// that way is no answer at all, as on an operator the stock server sees.
fn present_operator_hover(result: &mut Value, token: (Position, Position)) {
    if !result.is_object() {
        return;
    }
    let (kind, text) = match result.get("contents") {
        Some(Value::String(text)) => ("markdown", text.clone()),
        Some(Value::Object(markup)) => (
            match markup.get("kind").and_then(Value::as_str) {
                Some("plaintext") => "plaintext",
                _ => "markdown",
            },
            markup
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        _ => ("markdown", String::new()),
    };
    let code = hover_code(&text);
    let Some(signature) = parse_operator_signature(&code) else {
        *result = Value::Null;
        return;
    };
    result["range"] = range_json(token.0, token.1);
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
    let signature = format!("(operator) {operator}<{lhs}, {rhs}>: {result_type}");
    let presented = if kind == "plaintext" {
        format!("{signature}\n{resolved}")
    } else {
        format!("```typescript\n{signature}\n```\n{resolved}")
    };
    result["contents"] = json!({ "kind": kind, "value": presented });
}

/// The signature in a hover: the first code block of Markdown, or the
/// first paragraph of plain text, on one line. Types the server prints over
/// several lines, like object types, are joined back up.
fn hover_code(text: &str) -> String {
    let code = match text.split_once("```") {
        Some((_, fenced)) => {
            let fenced = fenced.split_once('\n').map_or("", |(_, code)| code);
            fenced.split("```").next().unwrap_or("")
        }
        None => text.split("\n\n").next().unwrap_or(""),
    };
    code.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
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

/// The package that declares overloads, and the probes look for.
const RUNTIME_PACKAGE: &str = "tsover-runtime";

/// Whether an overload can exist in the program `file_name` is part of:
/// `tsover-runtime` resolves from the file's directory as an import of it
/// would, through a `node_modules` directory, or the file is part of that
/// package. The server does not say which files a program has, so this
/// stands in for [`crate::cli::needs_tsover`]. `paths` mappings to a copy
/// of the package elsewhere are not followed.
fn runtime_resolves(file_name: &str) -> bool {
    Path::new(file_name).ancestors().skip(1).any(|directory| {
        directory
            .join("node_modules")
            .join(RUNTIME_PACKAGE)
            .join("package.json")
            .is_file()
            || fs::read_to_string(directory.join("package.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|package| package["name"] == RUNTIME_PACKAGE)
    })
}

/// Whether `text` parses, as far as the rewrite is concerned.
fn parses(text: &str, file_name: &str) -> bool {
    let Ok(source_type) = oxc_span::SourceType::from_path(file_name) else {
        return true;
    };
    let allocator = oxc_allocator::Allocator::default();
    !oxc_parser::Parser::new(&allocator, text, source_type)
        .parse()
        .fatal_error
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

/// A file's modification time and size, to notice that it changed.
type Stamp = (Option<SystemTime>, u64);

/// The source files under the workspace roots, with their stamps.
fn walk_workspace(roots: &[PathBuf]) -> HashMap<PathBuf, Stamp> {
    let mut found = Vec::new();
    let mut budget = MAX_SCANNED_FILES;
    for root in roots {
        collect_sources(root, &mut Vec::new(), &mut budget, &mut found);
    }
    found
        .into_iter()
        .filter_map(|path| {
            let metadata = fs::metadata(&path).ok()?;
            Some((path, (metadata.modified().ok(), metadata.len())))
        })
        .collect()
}

/// The shadow a file found by a scan needs, if it needs one.
fn shadow_for(path: &Path, stamp: Stamp, encoding: Encoding) -> Option<Document> {
    if stamp.1 > MAX_SCANNED_FILE_SIZE {
        return None;
    }
    let path_text = path.to_string_lossy().replace('\\', "/");
    let text = strip_bom(fs::read_to_string(path).ok()?);
    if !transform::may_contain_scope(&text) {
        return None;
    }
    let mut document = Document::new(
        &path_to_uri(path),
        language_id_for(&path_text),
        0,
        text,
        false,
        encoding,
    );
    document.disk_modified = stamp.0;
    document.transformed.is_some().then_some(document)
}

/// Files under the workspace roots that need a shadow, ready to be opened,
/// and every source file seen, to notice changes later. Runs without the
/// state lock: it reads files.
fn scan_workspace(
    roots: &[PathBuf],
    encoding: Encoding,
) -> (Vec<Document>, HashMap<PathBuf, Stamp>) {
    let files = walk_workspace(roots);
    let shadows = files
        .iter()
        .filter_map(|(path, stamp)| shadow_for(path, *stamp, encoding))
        .collect();
    (shadows, files)
}

/// Opens shadows found by a scan, unless the editor got there first, and
/// for the files outside the workspace they import.
fn install_shadows(state: &mut State, shadows: Vec<Document>) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut files = Vec::new();
    for mut document in shadows {
        let key = document_key(&document.uri);
        if state.documents.contains_key(&key) {
            continue;
        }
        files.extend(uri_to_path(&document.uri).map(PathBuf::from));
        document.uri = state.server_uri(&key, &document.uri);
        messages.push(did_open(&document));
        state.insert_document(key, document);
    }
    shadow_imports(state, files, &mut messages);
    messages
}

/// The files a text imports by a relative path that exist: `from './x'`,
/// `import './x'`, `import('./x')` and `require('./x')`.
fn relative_imports(text: &str, file: &Path) -> Vec<PathBuf> {
    let Some(directory) = file.parent() else {
        return Vec::new();
    };
    import_specifiers(text)
        .into_iter()
        .filter_map(|specifier| resolve_relative(directory, specifier))
        .collect()
}

/// The relative module specifiers a text imports, as written.
fn import_specifiers(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut index = 0;
    while let Some(offset) = text[index..].find(['\'', '"']) {
        let start = index + offset;
        let quote = &text[start..start + 1];
        let Some(length) = text[start + 1..].find([quote.chars().next().unwrap_or('"'), '\n'])
        else {
            break;
        };
        let end = start + 1 + length;
        index = end + 1;
        let specifier = &text[start + 1..end];
        if !(specifier.starts_with("./") || specifier.starts_with("../")) {
            continue;
        }
        let before = without_trailing_comments(&text[..start]);
        let before = before
            .strip_suffix('(')
            .map_or(before, without_trailing_comments);
        if ["from", "import", "require"]
            .iter()
            .any(|word| before.ends_with(word))
        {
            found.push(specifier);
        }
    }
    found
}

/// `text` without the white space and comments it ends with.
fn without_trailing_comments(mut text: &str) -> &str {
    loop {
        text = text.trim_end();
        if let Some(open) = text.strip_suffix("*/").and_then(|rest| rest.rfind("/*")) {
            text = &text[..open];
            continue;
        }
        let line = text.rfind('\n').map_or(0, |at| at + 1);
        match text[line..].find("//") {
            Some(comment) => text = &text[..line + comment],
            None => return text,
        }
    }
}

/// The file a relative module specifier names, as the compiler resolves it:
/// as written, with `.js` standing for `.ts`, with an extension added, or a
/// directory's index.
fn resolve_relative(directory: &Path, specifier: &str) -> Option<PathBuf> {
    // `a/../b` is `b`, so it can be compared with the roots.
    let mut base = PathBuf::new();
    for component in directory.join(specifier).components() {
        match component {
            std::path::Component::ParentDir => {
                base.pop();
            }
            std::path::Component::CurDir => {}
            component => base.push(component),
        }
    }
    let named = base.to_string_lossy().into_owned();
    let mut candidates = vec![base.clone()];
    for (javascript, typescript) in [
        (".js", ".ts"),
        (".jsx", ".tsx"),
        (".mjs", ".mts"),
        (".cjs", ".cts"),
    ] {
        if let Some(stem) = named.strip_suffix(javascript) {
            candidates.push(PathBuf::from(format!("{stem}{typescript}")));
        }
    }
    for extension in SCRATCH_EXTENSIONS {
        candidates.push(PathBuf::from(format!("{named}.{extension}")));
    }
    for extension in SCRATCH_EXTENSIONS {
        candidates.push(base.join(format!("index.{extension}")));
    }
    candidates.into_iter().find(|candidate| {
        candidate.is_file() && transform::is_supported_file(&candidate.to_string_lossy())
    })
}

/// Opens shadows for the files outside the workspace roots that `files`
/// import, directly or through other files. Inside the roots the scan finds
/// them; outside, a file that imports one is the only way to know of it.
fn shadow_imports(state: &mut State, files: Vec<PathBuf>, messages: &mut Vec<Value>) {
    let mut queue = files;
    let mut seen: HashSet<PathBuf> = queue.iter().cloned().collect();
    // Without roots, everything is outside them: as many as a scan reads.
    while let Some(file) = queue.pop().filter(|_| seen.len() <= MAX_SCANNED_FILES) {
        let key = document_key(&path_to_uri(&file));
        let text = match state.document(&key) {
            Some(document) => document.text.clone(),
            None => match fs::read_to_string(&file) {
                Ok(text) => text,
                Err(_) => continue,
            },
        };
        for imported in relative_imports(&text, &file) {
            if !seen.insert(imported.clone()) {
                continue;
            }
            // A file in the workspace may import one outside it in turn.
            if !state.roots.iter().any(|root| imported.starts_with(root)) {
                refresh_shadow(state, &path_to_uri(&imported), messages);
            }
            queue.push(imported);
        }
    }
}

/// Closes the shadows under folders taken out of the workspace that no
/// file still in it imports, directly or through another.
fn close_unreachable_shadows(state: &mut State, removed: &[PathBuf], messages: &mut Vec<Value>) {
    let path_of = |document: &Document| uri_to_path(&document.uri).map(PathBuf::from);
    let under_removed = |path: &Path| removed.iter().any(|root| path.starts_with(root));
    let (mut kept, mut candidates): (Vec<PathBuf>, HashSet<PathBuf>) = (Vec::new(), HashSet::new());
    for document in state.documents.values() {
        let Some(path) = path_of(document) else {
            continue;
        };
        if !document.client_open && under_removed(&path) {
            candidates.insert(path);
        } else {
            kept.push(path);
        }
    }
    // What the files that stay import, and what that imports in turn.
    let mut queue = kept;
    while let Some(file) = queue.pop() {
        let key = document_key(&path_to_uri(&file));
        let Some(text) = state.document(&key).map(|document| document.text.clone()) else {
            continue;
        };
        for imported in relative_imports(&text, &file) {
            if candidates.remove(&imported) {
                queue.push(imported);
            }
        }
    }
    for path in candidates {
        let key = document_key(&path_to_uri(&path));
        if let Some(shadow) = state.remove_document(&key) {
            messages.push(did_close(&shadow.uri));
        }
    }
}

/// Brings the shadow of a file that is not open in the editor up to date.
fn refresh_shadow(state: &mut State, uri: &str, messages: &mut Vec<Value>) {
    let key = document_key(uri);
    let existing = state.document(&key);
    if existing.is_some_and(|document| document.client_open) {
        return;
    }
    let exists = existing.is_some();
    let Some(path) = uri_to_path(uri) else { return };
    match (read_rewritable(&path), exists) {
        (Some(text), true) => {
            let stamp = modified(&path);
            let Some(document) = state.document_mut(&key) else {
                return;
            };
            document.disk_modified = stamp;
            if document.text != text {
                document.version += 1;
                document.set_text(text);
                messages.push(did_change(document));
            }
        }
        (Some(text), false) => {
            let uri = state.server_uri(&key, uri);
            let document =
                Document::new(&uri, language_id_for(&path), 0, text, false, state.encoding);
            messages.push(did_open(&document));
            state.insert_document(key, document);
        }
        (None, true) => {
            if let Some(document) = state.remove_document(&key) {
                messages.push(did_close(&document.uri));
            }
        }
        (None, false) => {}
    }
}

/// Brings shadows up to date through `update`, and has the editor pull
/// again when one changed, however the change was noticed.
fn update_shadows(
    state: &mut State,
    routed: &mut Routed,
    update: impl FnOnce(&mut State, &mut Vec<Value>),
) {
    let mut messages = Vec::new();
    update(state, &mut messages);
    if !messages.is_empty() {
        routed.client.extend(state.refresh_requests());
    }
    routed.server.extend(messages);
}

/// Brings everything at `uri` up to date: a file, or a directory and the
/// files in it, which may have been created, deleted or renamed.
fn refresh_path(state: &mut State, uri: &str, messages: &mut Vec<Value>) {
    let key = document_key(uri);
    let prefix = format!("{}/", key.trim_end_matches('/'));
    let inside: Vec<String> = state
        .documents
        .iter()
        .filter(|(key, document)| !document.client_open && key.starts_with(&prefix))
        .map(|(_, document)| document.uri.clone())
        .collect();
    for uri in inside {
        refresh_shadow(state, &uri, messages);
    }
    let Some(path) = uri_to_path(uri) else { return };
    let path = PathBuf::from(path);
    let files = if path.is_dir() {
        let (mut found, mut budget) = (Vec::new(), MAX_SCANNED_FILES);
        collect_sources(&path, &mut Vec::new(), &mut budget, &mut found);
        found
    } else {
        vec![path]
    };
    for file in &files {
        refresh_shadow(state, &path_to_uri(file), messages);
    }
    // What they import now may be outside the workspace, through a file
    // without a scope of its own as well.
    shadow_imports(state, files, messages);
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

/// Creates a file that did not exist before.
fn create_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(contents)
}

/// Creates a directory that did not exist before, readable by this user
/// only.
fn create_private_directory(directory: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}

/// Creates the scratch project on first use: a new directory nobody else
/// can have made, with a tsconfig that keeps it from loading anything but the
/// scratch file. Returns the directory, its name and the files in it.
fn create_scratch(base: &Path) -> Option<(PathBuf, String, Vec<PathBuf>)> {
    static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos() as u64);
        let unique = nanos
            ^ ATTEMPTS
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_mul(0x9E37_79B9);
        let name = format!("tsover-lsp-{}-{unique:x}", std::process::id());
        let directory = base.join(&name);
        match create_private_directory(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
        let mut created = Vec::new();
        let names: Vec<String> = SCRATCH_EXTENSIONS
            .iter()
            .map(|extension| format!("format.{extension}"))
            .collect();
        let config = json!({
            "compilerOptions": {
                "noLib": true, "noResolve": true, "types": [], "allowJs": true,
                "checkJs": false, "noEmit": true, "jsx": "preserve", "skipLibCheck": true,
            },
            "files": names,
        });
        let config = serde_json::to_vec_pretty(&config).unwrap_or_default();
        let contents = names
            .iter()
            .map(|name| (name.as_str(), &b""[..]))
            .chain([("tsconfig.json", config.as_slice())]);
        let mut ok = true;
        for (file, text) in contents {
            let path = directory.join(file);
            if create_file(&path, text).is_err() {
                ok = false;
                break;
            }
            created.push(path);
        }
        if !ok {
            remove_scratch_files(&directory, &created);
            return None;
        }
        return Some((directory, name, created));
    }
    None
}

/// Removes what the proxy put in the scratch directory, and the directory if
/// nothing else is left in it.
fn remove_scratch_files(directory: &Path, files: &[PathBuf]) {
    for file in files {
        let _ = fs::remove_file(file);
    }
    let _ = fs::remove_dir(directory);
}

/// A fresh scratch document for a document's kind: its URI and version.
fn scratch_for(state: &mut State, document_file: &str) -> Option<(String, i64)> {
    if matches!(state.scratch, Scratch::Unused) {
        state.scratch = match create_scratch(&std::env::temp_dir()) {
            Some((directory, name, files)) => Scratch::Ready {
                key: format!("{}/", document_key(&path_to_uri(&directory))),
                directory,
                name,
                files,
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
    if let Scratch::Ready {
        directory, files, ..
    } = &state.scratch
    {
        remove_scratch_files(directory, files);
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

/// Sets a member of a JSON object. Anything else is left alone, so a
/// message of an unexpected shape can never make the proxy panic.
fn set_member(value: &mut Value, name: &str, member: Value) {
    if let Some(object) = value.as_object_mut() {
        object.insert(name.to_string(), member);
    }
}

/// Tells this proxy's result ids from those of an earlier one, whose
/// document states were numbered from the same start.
fn session_number() -> u64 {
    static SESSION: OnceLock<u64> = OnceLock::new();
    *SESSION.get_or_init(|| {
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        time ^ u64::from(std::process::id()).rotate_left(32)
    })
}

/// The diagnostic result id the editor is given: the server's, this
/// session's number, the state of the document it was reported for (0 for
/// none) and those of the other documents it points into.
fn encode_result_id(result_id: &str, own: u64, related: &[u64]) -> String {
    let mut stamp = format!("{}.{own}", session_number());
    for generation in related {
        stamp.push_str(&format!(".{generation}"));
    }
    format!("{result_id}{RESULT_ID_SEPARATOR}{stamp}")
}

/// The server's result id inside one the editor sent back, if this session
/// gave it and every document state it was mapped with still holds: `own`
/// is the reported document's now, `current` all documents' now. An
/// `unchanged` answer to anything else would leave the editor with ranges
/// that no longer fit.
fn decode_result_id(result_id: &str, own: u64, current: &HashSet<u64>) -> Option<String> {
    let (server, stamp) = result_id.rsplit_once(RESULT_ID_SEPARATOR)?;
    let mut numbers = stamp.split('.').map(str::parse::<u64>);
    let session = numbers.next()?.ok()?;
    let stamped_own = numbers.next()?.ok()?;
    let mut related = numbers;
    let holds = session == session_number()
        && stamped_own == own
        && related
            .all(|generation| generation.is_ok_and(|generation| current.contains(&generation)));
    holds.then(|| server.to_string())
}

/// The states of other documents a result id this session gave was tied to.
fn stamped_related(result_id: &str) -> Vec<u64> {
    result_id
        .rsplit_once(RESULT_ID_SEPARATOR)
        .map_or_else(Vec::new, |(_, stamp)| {
            stamp
                .split('.')
                .skip(2)
                .filter_map(|number| number.parse().ok())
                .collect()
        })
}

fn generation_of(documents: &Documents, key: &str) -> u64 {
    documents.get(key).map_or(0, |document| document.generation)
}

/// The states all documents are in now. Each state has a number no other
/// state of any document has, so a number in here means its document is
/// still as it was.
fn generations(documents: &Documents) -> HashSet<u64> {
    documents
        .values()
        .map(|document| document.generation)
        .collect()
}

/// The rewritten operator whose token strictly contains `position`.
fn operator_inside(document: &Document, position: Position) -> Option<&transform::Rewrite> {
    let output = document.transformed.as_ref()?;
    let offset = document.offset(position);
    // A probed operator is where it was, and so is what the server finds.
    output.rewrites.iter().find(|rewrite| {
        !rewrite.outside && rewrite.site.token.start < offset && offset < rewrite.site.token.end
    })
}

/// The rewritten operator whose token starts at or contains `position`:
/// the token the stock server selects there.
fn operator_token_at(document: &Document, position: Position) -> Option<&transform::Rewrite> {
    document
        .transformed
        .as_ref()?
        .rewrite_at_token(document.offset(position))
}

/// The string literal, quotes included, that an operand of a rewritten
/// operator is, within any parentheses: `"foo"`, `'foo'` or a template
/// without substitutions.
fn string_operand(text: &str, operand: &std::ops::Range<u32>) -> Option<std::ops::Range<u32>> {
    let mut literal = text.get(operand.start as usize..operand.end as usize)?;
    let mut start = operand.start as usize;
    loop {
        let trimmed = literal.trim_start();
        start += literal.len() - trimmed.len();
        literal = trimmed.trim_end();
        match literal
            .strip_prefix('(')
            .and_then(|inner| inner.strip_suffix(')'))
        {
            Some(inner) => {
                start += 1;
                literal = inner;
            }
            None => break,
        }
    }
    let quote = literal.chars().next()?;
    let closed = literal.len() >= 2 && literal.ends_with(quote);
    let plain = match quote {
        '"' | '\'' => true,
        '`' => !literal.contains("${"),
        _ => false,
    };
    (closed && plain).then(|| start as u32..(start + literal.len()) as u32)
}

/// The string literal an operand of a rewritten operator is, quotes
/// included, that `offset` is in or next to.
fn string_operand_at(document: &Document, offset: u32) -> Option<std::ops::Range<u32>> {
    let output = document.transformed.as_ref()?;
    output.rewrites.iter().find_map(|rewrite| {
        [&rewrite.site.left, &rewrite.site.right]
            .into_iter()
            .filter_map(|operand| string_operand(&document.text, operand))
            .find(|literal| literal.start <= offset && offset <= literal.end)
    })
}

/// Where to ask the server for what refers to the string operand at
/// `position`: at a string of the same text that nothing gives a type
/// either, an unannotated variable's value, outside the rewrites. The
/// stock server finds every string of that text for one, the server too;
/// for the operand, which is an argument of a helper call, the server only
/// finds the strings its parameter gives the same type.
fn untyped_twin(document: &Document, position: Position) -> Option<Position> {
    use oxc_ast::ast::{BindingPattern, Expression, VariableDeclarator};
    use oxc_ast_visit::{walk, Visit};

    struct Twins<'t> {
        value: &'t str,
        found: Vec<u32>,
    }
    impl<'a> Visit<'a> for Twins<'_> {
        fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
            let annotated = match &declarator.id {
                BindingPattern::BindingIdentifier(_) => declarator.type_annotation.is_some(),
                _ => true,
            };
            if let Some(Expression::StringLiteral(literal)) = declarator
                .init
                .as_ref()
                .map(Expression::without_parentheses)
            {
                if !annotated && literal.value.as_str() == Some(self.value) {
                    self.found.push(literal.span.start);
                }
            }
            walk::walk_variable_declarator(self, declarator);
        }
    }

    let output = document.transformed.as_ref()?;
    let operand = string_operand_at(document, document.offset(position))?;
    let quoted = &document.text[operand.start as usize..operand.end as usize];
    let value = &quoted[1..quoted.len() - 1];
    let source_type = oxc_span::SourceType::from_path(document.file_name()).ok()?;
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, &document.text, source_type).parse();
    let mut twins = Twins {
        value,
        found: Vec::new(),
    };
    twins.visit_program(&parsed.program);
    let rewritten = |offset: u32| {
        output.rewrites.iter().any(|rewrite| {
            let expression = &rewrite.site.expression;
            expression.start <= offset && offset < expression.end
        })
    };
    let twin = twins.found.into_iter().find(|start| !rewritten(*start))?;
    Some(document.position(twin + 1))
}

/// What the stock server answers about a string literal the user wrote as
/// an operand, which nothing gives a type: it cannot be renamed, and inside
/// it nothing is completed. Rewritten, it is an argument of a helper call,
/// whose parameter suggests and renames it as a string literal type.
fn about_a_string_operand(
    document: &Document,
    method: &str,
    position: Position,
    id: &Value,
) -> Option<Value> {
    let offset = document.offset(position);
    let literal = string_operand_at(document, offset)?;
    let nothing = json!({ "jsonrpc": "2.0", "id": id, "result": null });
    match method {
        "textDocument/prepareRename" => Some(error_with(
            id.clone(),
            REQUEST_FAILED,
            "You cannot rename this element.",
        )),
        "textDocument/rename" => Some(nothing),
        "textDocument/completion" if literal.start < offset && offset < literal.end => {
            Some(nothing)
        }
        _ => None,
    }
}

/// Handles one message from the editor. Returns what to send on.
fn from_client(state: &mut State, mut message: Value) -> Routed {
    let mut routed = Routed::default();
    let method = match message.get("method") {
        Some(Value::String(method)) => method.clone(),
        Some(_) => {
            if let Some(id) = message.get("id").cloned() {
                routed.client.push(error_with(
                    id,
                    INVALID_REQUEST,
                    "tsover: the method is not a string",
                ));
            }
            return routed;
        }
        None => {
            // A response to a request the server made, or to one of the proxy's.
            let Some(id) = message.get("id").map(Value::to_string) else {
                return routed;
            };
            if state.own_requests.remove(&id) {
                return routed;
            }
            if let Some(server_id) = state.forwarded.remove(&id) {
                state.forwarded_ids.remove(&server_id.to_string());
                set_member(&mut message, "id", server_id);
                routed.server.push(message);
            }
            return routed;
        }
    };
    let uri = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .map(str::to_string);
    let key = message
        .get("params")
        .and_then(|params| request_key(&method, params));
    // The spelling the server knows the document by, for notifications that
    // open, change, save or close it.
    let spell = |state: &mut State, message: &mut Value| {
        if let (Some(uri), Some(key)) = (&uri, &key) {
            let spelled = state.server_uri(key, uri);
            if let Some(document) = message.pointer_mut("/params/textDocument") {
                set_member(document, "uri", json!(spelled));
            }
        }
    };

    match method.as_str() {
        "initialize" if message.get("params").is_some_and(Value::is_object) => {
            let params = &mut message["params"];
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
                    set_member(params, "initializationOptions", json!({}));
                }
                if let Some(options) = params.get_mut("initializationOptions") {
                    set_member(
                        options,
                        "codeLensShowLocationsCommandName",
                        json!(LOCATIONS_COMMAND),
                    );
                }
                state.lens_command_injected = true;
            }
        }
        "initialized" => {
            state.scan_requested = true;
            routed.server.push(message);
            return routed;
        }
        "workspace/didChangeWorkspaceFolders" => {
            let folders = |field: &str| {
                message
                    .pointer(&format!("/params/event/{field}"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
                    .filter_map(uri_to_path)
                    .map(PathBuf::from)
                    .collect::<Vec<_>>()
            };
            let (added, removed) = (folders("added"), folders("removed"));
            state.roots.retain(|root| !removed.contains(root));
            update_shadows(state, &mut routed, |state, messages| {
                close_unreachable_shadows(state, &removed, messages);
            });
            for root in added {
                if !state.roots.contains(&root) {
                    state.roots.push(root.clone());
                    state.added_roots.push(root);
                }
            }
            routed.server.push(message);
            return routed;
        }
        "textDocument/didOpen" => {
            let (Some(uri), Some(key)) = (uri.clone(), key.clone()) else {
                routed.server.push(message);
                return routed;
            };
            let server_uri = state.server_uri(&key, &uri);
            if let Some(shadow) = state.remove_document(&key) {
                routed.server.push(did_close(&shadow.uri));
            }
            let params = &message["params"]["textDocument"];
            let probes = state.probes
                && uri_to_path(&uri).is_some_and(|path| {
                    transform::is_supported_file(&path) && runtime_resolves(&path)
                });
            let document = Document::probed(
                &server_uri,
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
                probes,
            );
            spell(state, &mut message);
            if document.is_rewritten() {
                if let Some(text_document) = message.pointer_mut("/params/textDocument") {
                    set_member(text_document, "text", json!(document.server_text()));
                }
            }
            let file = uri_to_path(&uri).map(PathBuf::from);
            state.insert_document(key, document);
            if let Some(file) = file {
                shadow_imports(state, vec![file], &mut routed.server);
            }
            routed.server.push(message);
            return routed;
        }
        "textDocument/didChange" => {
            spell(state, &mut message);
            let Some(document) = key.as_ref().and_then(|key| state.document_mut(key)) else {
                routed.server.push(message);
                return routed;
            };
            let was_rewritten = document.is_rewritten();
            let imported: Vec<String> = import_specifiers(&document.text)
                .into_iter()
                .map(str::to_string)
                .collect();
            let changes = message
                .pointer("/params/contentChanges")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let applied = document.apply_changes(&changes);
            if applied < changes.len() {
                eprintln!(
                    "tsover: ignored {} change(s) to {} that could not be understood",
                    changes.len() - applied,
                    uri.as_deref().unwrap_or("a document"),
                );
            }
            if let Some(version) = message
                .pointer("/params/textDocument/version")
                .and_then(Value::as_i64)
            {
                document.version = version;
            }
            if was_rewritten || document.is_rewritten() || applied < changes.len() {
                // Incremental edits are relative to text the server never saw.
                let text = json!([{ "text": document.server_text() }]);
                if let Some(params) = message.get_mut("params") {
                    set_member(params, "contentChanges", text);
                }
            }
            // An import written since may bring a file outside the workspace.
            let imports_changed = import_specifiers(&document.text) != imported;
            if let Some(file) = uri
                .as_deref()
                .and_then(uri_to_path)
                .filter(|_| imports_changed)
            {
                shadow_imports(state, vec![PathBuf::from(file)], &mut routed.server);
            }
            routed.server.push(message);
            return routed;
        }
        "textDocument/didClose" => {
            spell(state, &mut message);
            routed.server.push(message);
            if let (Some(uri), Some(key)) = (uri, key) {
                // The text on disk takes over. Where it is not the text the
                // editor had, what other files report on it changes.
                let closed = state.remove_document(&key);
                refresh_shadow(state, &uri, &mut routed.server);
                let reverted = state
                    .document(&key)
                    .zip(closed)
                    .is_some_and(|(shadow, closed)| shadow.server_text() != closed.server_text());
                // What the text on disk imports, as when it is opened.
                let mut imported = Vec::new();
                if let Some(path) = uri_to_path(&uri) {
                    shadow_imports(state, vec![PathBuf::from(path)], &mut imported);
                }
                if reverted || !imported.is_empty() {
                    routed.client.extend(state.refresh_requests());
                }
                routed.server.extend(imported);
            }
            return routed;
        }
        "textDocument/didSave" => {
            spell(state, &mut message);
            if let Some(document) = key.as_ref().and_then(|key| state.document(key)) {
                if document.is_rewritten() && message.pointer("/params/text").is_some() {
                    let text = json!(document.server_text());
                    if let Some(params) = message.get_mut("params") {
                        set_member(params, "text", text);
                    }
                }
            }
            update_shadows(state, &mut routed, refresh_stale_shadows);
            routed.server.push(message);
            return routed;
        }
        "workspace/didChangeWatchedFiles"
        | "workspace/didCreateFiles"
        | "workspace/didDeleteFiles"
        | "workspace/didRenameFiles" => {
            let field = if method == "workspace/didChangeWatchedFiles" {
                "/params/changes"
            } else {
                "/params/files"
            };
            let uris: Vec<String> = message
                .pointer(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .flat_map(|change| ["uri", "oldUri", "newUri"].map(|name| change.get(name)))
                .flatten()
                .filter_map(|uri| uri.as_str().map(str::to_string))
                .collect();
            routed.server.push(message);
            update_shadows(state, &mut routed, |state, messages| {
                for uri in uris {
                    refresh_path(state, &uri, messages);
                }
            });
            return routed;
        }
        "$/cancelRequest" => {
            let id = message.pointer("/params/id").map(Value::to_string);
            // Nothing to cancel once the request has been answered.
            if let Some(server_id) = id.and_then(|id| state.in_flight.get(&id).cloned()) {
                if let Some(params) = message.get_mut("params") {
                    set_member(params, "id", server_id);
                }
                routed.server.push(message);
            }
            return routed;
        }
        _ => {}
    }

    let id = message.get("id").cloned();
    if id.is_some() {
        // Files that changed on disk since the last request.
        update_shadows(state, &mut routed, refresh_stale_shadows);
    }
    let mut pending = Pending {
        method: method.clone(),
        key: key.clone(),
        documents: Arc::clone(&state.documents),
        client_id: id.clone(),
        ..Pending::default()
    };
    let document = key.as_ref().and_then(|key| state.document(key));
    let rewritten = document.filter(|document| document.transformed.is_some());
    let position = message.pointer("/params/position").and_then(as_position);
    if let (Some(document), Some(position), Some(id)) = (rewritten, position, &id) {
        if let Some(reply) = about_a_string_operand(document, &method, position, id) {
            routed.client.push(reply);
            return routed;
        }
    }
    let references = matches!(
        method.as_str(),
        "textDocument/references" | "textDocument/documentHighlight"
    );
    if let (Some(document), Some(position), true) = (rewritten, position, references) {
        if let Some(twin) = untyped_twin(document, position) {
            if let Some(params) = message.get_mut("params") {
                set_member(params, "position", position_json(twin));
            }
        }
    }

    if let (
        "textDocument/formatting"
        | "textDocument/rangeFormatting"
        | "textDocument/onTypeFormatting"
        | "textDocument/selectionRange"
        | "textDocument/foldingRange",
        Some(document),
        Some(id),
    ) = (method.as_str(), rewritten, &id)
    {
        // Formatting, and the structure of the code, are answered for the
        // text the user wrote, from a copy of it that exists on the server
        // only for the length of this request.
        let (text, language_id, file_name) = (
            document.text.clone(),
            document.language_id.clone(),
            document.file_name(),
        );
        if let Some((scratch, version)) = scratch_for(state, &file_name) {
            if let Some(text_document) = message.pointer_mut("/params/textDocument") {
                set_member(text_document, "uri", json!(scratch));
            }
            pending.scratch = true;
            let server_id = state.server_id();
            state.in_flight.insert(id.to_string(), server_id.clone());
            state.pending.insert(server_id.to_string(), pending);
            set_member(&mut message, "id", server_id);
            routed
                .server
                .push(did_open_text(&scratch, &language_id, version, &text));
            routed.server.push(message);
            routed.server.push(did_close(&scratch));
            return routed;
        }
    }

    let document = key.as_ref().and_then(|key| state.document(key));
    let position = message.pointer("/params/position").and_then(as_position);
    if method == "textDocument/hover" {
        // Hovering an operator the proxy rewrote asks about the helper call.
        if let (Some(document), Some(position)) = (document, position) {
            if let Some(output) = &document.transformed {
                if let Some(rewrite) = output.rewrite_at_token(document.offset(position)) {
                    pending.operator = Some((
                        document.position(rewrite.site.token.start),
                        document.position(rewrite.site.token.end),
                    ));
                    let target = document.server_position(rewrite.helper.start);
                    if let Some(params) = message.get_mut("params") {
                        set_member(params, "position", position_json(target));
                    }
                }
            }
        }
    }
    // Inside an operator token, the stock server finds no symbol. The
    // rewritten text has none there either, but the comma standing in for a
    // compact `a+=b` touches the names on both sides of it. The argument
    // list of the result read, empty or a number, touches no symbol.
    let mut inside_token = None;
    if !matches!(
        method.as_str(),
        "textDocument/hover" | "textDocument/completion" | "textDocument/signatureHelp"
    ) {
        if let (Some(document), Some(position)) = (document, position) {
            if let Some(rewrite) = operator_inside(document, position) {
                if rewrite.helper != rewrite.callee {
                    inside_token = Some(document.server_position(rewrite.helper.end + 1));
                }
            }
        }
    }
    let mut selection: Vec<Option<Position>> = Vec::new();
    if method == "textDocument/selectionRange" {
        if let Some(document) = document {
            // The stock server selects from the token that starts at a
            // position, which may come after a rewritten expression.
            if let (Some(output), Some(Value::Array(positions))) =
                (&document.transformed, message.pointer("/params/positions"))
            {
                selection = positions
                    .iter()
                    .map(|position| {
                        let offset = document.offset(as_position(position)?);
                        Some(document.server_position(output.map.to_virtual_token(offset)))
                    })
                    .collect();
            }
            pending.tokens = message
                .pointer("/params/positions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|position| {
                    let rewrite = operator_token_at(document, as_position(position)?)?;
                    Some((
                        document.position(rewrite.site.token.start),
                        document.position(rewrite.site.token.end),
                    ))
                })
                .collect();
        }
    }
    if method == "textDocument/signatureHelp" {
        if let (Some(document), Some(position)) = (document, position) {
            pending.retry = signature_help_fallbacks(document, position);
            pending.inside_rewrite = !pending.retry.is_empty();
        }
    }
    let client_diagnostics = message
        .pointer("/params/context/diagnostics")
        .cloned()
        .unwrap_or(Value::Null);

    if matches!(
        method.as_str(),
        "completionItem/resolve"
            | "textDocument/diagnostic"
            | "workspace/diagnostic"
            | "textDocument/documentHighlight"
    ) {
        pending.original = message.get("params").cloned();
    }
    if pending.operator.is_none() {
        let view = state.view();
        if let Some(params) = message.get_mut("params") {
            map_to_server(params, key.as_deref(), &view);
        }
    }
    if let Some(Value::Array(positions)) = message.pointer_mut("/params/positions") {
        for (position, mapped) in positions.iter_mut().zip(selection) {
            if let Some(mapped) = mapped {
                set_position(position, mapped);
            }
        }
    }
    if let (Some(position), Some(params)) = (inside_token, message.get_mut("params")) {
        set_member(params, "position", position_json(position));
    }
    if let (Value::Array(client), Some(Value::Array(server))) = (
        client_diagnostics,
        message.pointer("/params/context/diagnostics"),
    ) {
        pending.diagnostics = server.iter().cloned().zip(client).collect();
    }
    match method.as_str() {
        "textDocument/diagnostic" => {
            let generation = key
                .as_deref()
                .map_or(0, |key| generation_of(&state.documents, key));
            let current = generations(&state.documents);
            if let Some(Value::Object(params)) = message.get_mut("params") {
                let previous = params
                    .get("previousResultId")
                    .and_then(Value::as_str)
                    .and_then(|previous| decode_result_id(previous, generation, &current));
                match previous {
                    Some(previous) => {
                        params.insert("previousResultId".to_string(), json!(previous));
                    }
                    None => {
                        params.remove("previousResultId");
                    }
                }
            }
        }
        "workspace/diagnostic" => {
            let documents = Arc::clone(&state.documents);
            let current = generations(&documents);
            if let Some(Value::Array(previous)) = message.pointer_mut("/params/previousResultIds") {
                previous.retain_mut(|entry| {
                    let Some(key) = entry.get("uri").and_then(Value::as_str).map(document_key)
                    else {
                        return false;
                    };
                    let decoded = entry
                        .get("value")
                        .and_then(Value::as_str)
                        .and_then(|value| {
                            decode_result_id(value, generation_of(&documents, &key), &current)
                        });
                    match decoded {
                        Some(value) => {
                            set_member(entry, "value", json!(value));
                            true
                        }
                        None => false,
                    }
                });
            }
        }
        _ => {}
    }
    if let Some(token) = message.pointer("/params/partialResultToken") {
        state.partial.insert(
            token.to_string(),
            (
                method.clone(),
                key.clone(),
                Arc::clone(&state.documents),
                pending.original.clone(),
            ),
        );
    }
    if let Some(id) = id {
        let server_id = state.server_id();
        pending.params = message.get("params").cloned();
        state.in_flight.insert(id.to_string(), server_id.clone());
        state.pending.insert(server_id.to_string(), pending);
        set_member(&mut message, "id", server_id);
    }
    routed.server.push(message);
    routed
}

// --- Server to client -------------------------------------------------------

fn error_response(id: Value, text: &str) -> Value {
    error_with(id, REQUEST_FAILED, text)
}

fn error_with(id: Value, code: i64, text: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } })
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
    if pending.scratch {
        return None;
    }
    let key = pending.key.as_deref();
    let document = key.and_then(|key| view.document(key));
    match pending.method.as_str() {
        "textDocument/formatting"
        | "textDocument/rangeFormatting"
        | "textDocument/onTypeFormatting" => {
            if let Some(document) = document {
                drop_edits_in_rewritten_code(result, document);
            }
        }
        "textDocument/diagnostic" => {
            if let Some(key) = key {
                let previous = pending
                    .original
                    .as_ref()
                    .and_then(|params| params.get("previousResultId"));
                rewrite_diagnostic_report(result, key, view, previous);
            }
            return None;
        }
        "workspace/diagnostic" => {
            let previous: HashMap<String, &Value> = pending
                .original
                .as_ref()
                .and_then(|params| params.get("previousResultIds"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    let uri = entry.get("uri").and_then(Value::as_str)?;
                    Some((document_key(uri), entry.get("value")?))
                })
                .collect();
            if let Some(Value::Array(reports)) = result.get_mut("items") {
                for report in reports {
                    let Some(key) = report.get("uri").and_then(Value::as_str).map(document_key)
                    else {
                        continue;
                    };
                    let previous = previous.get(&key).copied();
                    rewrite_diagnostic_report(report, &key, view, previous);
                }
            }
            return None;
        }
        "textDocument/semanticTokens/full" | "textDocument/semanticTokens/range" => {
            match document {
                Some(document) if document.transformed.is_some() => {
                    remap_semantic_tokens(result, document, view.token_data.as_deref());
                }
                // Read apart, they go back as they were.
                _ => {
                    if let (Some(data), Some(result)) = (&view.token_data, result.as_object_mut()) {
                        result.insert(
                            "data".to_string(),
                            data.iter().copied().map(Value::from).collect(),
                        );
                    }
                }
            }
            return None;
        }
        "textDocument/completion" => {
            // The helpers and markers are an implementation detail. A name of
            // the user's own that merely starts with `__tsover` stays, and so
            // does one spelled like them that the user wrote.
            if let Some(items) = completion_items(result) {
                let mut written: Option<HashSet<&str>> = None;
                items.retain(|item| {
                    let Some(label) = item.get("label").and_then(Value::as_str) else {
                        return true;
                    };
                    if !is_tsover_name(label) {
                        return true;
                    }
                    if may_be_tsovers_own(item) {
                        return false;
                    }
                    let written = written.get_or_insert_with(|| {
                        document
                            .map_or_else(HashSet::new, |document| words(&document.text).collect())
                    });
                    written.contains(label)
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
                remap_selection_ranges(result, document, &pending.tokens);
            }
            return None;
        }
        "textDocument/foldingRange" => {
            if let Some(document) = document {
                remap_folding_ranges(result, document);
            }
            return None;
        }
        "textDocument/references" => {
            if let Value::Array(locations) = result {
                locations.retain(|location| {
                    let uri = location.get("uri").and_then(Value::as_str);
                    let line = location
                        .pointer("/range/start/line")
                        .and_then(Value::as_u64);
                    !uri.zip(line)
                        .is_some_and(|(uri, line)| is_tsovers_own_lib_line(uri, line))
                });
            }
        }
        "textDocument/documentHighlight" => {
            let uri = pending
                .original
                .as_ref()
                .and_then(|params| params.pointer("/textDocument/uri").and_then(Value::as_str));
            if let (Some(uri), Value::Array(highlights)) = (uri, &mut *result) {
                highlights.retain(|highlight| {
                    let line = highlight
                        .pointer("/range/start/line")
                        .and_then(Value::as_u64);
                    !line.is_some_and(|line| is_tsovers_own_lib_line(uri, line))
                });
            }
        }
        // Workspace symbols come from declarations, which the rewrite adds
        // none of; the helpers' own are in a library file.
        "textDocument/prepareCallHierarchy" => {
            if let Value::Array(items) = result {
                items.retain(|item| {
                    let helper = item
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(is_helper_label);
                    let in_library = item
                        .get("uri")
                        .and_then(Value::as_str)
                        .is_some_and(|uri| uri.to_ascii_lowercase().ends_with(".d.ts"));
                    !(helper && in_library)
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

/// Whether a line of a file is part of what tsover appends to the
/// compiler's `lib.es5.d.ts`: its declarations are no program's without
/// tsover, so nothing found in them is shown.
fn is_tsovers_own_lib_line(uri: &str, line: u64) -> bool {
    static APPENDED: OnceLock<Mutex<HashMap<String, Option<u64>>>> = OnceLock::new();
    if !uri.ends_with("/lib.es5.d.ts") {
        return false;
    }
    let mut appended = lock(APPENDED.get_or_init(Default::default));
    let first = *appended.entry(uri.to_string()).or_insert_with(|| {
        let text = fs::read_to_string(uri_to_path(uri)?).ok()?;
        let start = text.rfind(upstream::GLOBALS)?;
        Some(LineIndex::new(&text).position(&text, start as u32).line as u64)
    });
    first.is_some_and(|first| line >= first)
}

/// How many diagnostics of each code a report holds.
fn codes_of(items: &[Value]) -> HashMap<String, usize> {
    let mut codes = HashMap::new();
    for item in items {
        let code = item.get("code").map_or_else(String::new, Value::to_string);
        *codes.entry(code).or_insert(0) += 1;
    }
    codes
}

/// Notes what the editor was told about the diagnostics of each document a
/// report covers.
fn note_reported(state: &mut State, report: &Value, key: &str, documents: &Documents) {
    if let Some(Value::Array(items)) = report.get("items") {
        if report.get("kind").and_then(Value::as_str) == Some("full") {
            let generation = generation_of(documents, key);
            state
                .reported
                .insert(key.to_string(), (generation, codes_of(items)));
        }
    }
    if let Some(Value::Object(related)) = report.get("relatedDocuments") {
        for (uri, report) in related {
            note_reported(state, report, &document_key(uri), documents);
        }
    }
}

/// The server offers to fix all of a kind of error in a file where it sees
/// more than one, and in a rewritten file it sees the errors in copies of
/// operands too: "Add all missing imports" next to the one import a single
/// missing name needs. A fix for all, which names no diagnostic, that edits
/// exactly what a fix before it does is left out, unless the editor was told
/// of more than one diagnostic that fix is for.
fn drop_repeated_fixes(result: &mut Value, reported: Option<&HashMap<String, usize>>) {
    let Value::Array(actions) = result else {
        return;
    };
    // The edits so far, with the code of the diagnostic each fixes.
    let mut edits: Vec<(Value, Option<String>)> = Vec::new();
    actions.retain(|action| {
        let Some(edit) = action.get("edit") else {
            return true;
        };
        let diagnostics = action.get("diagnostics").and_then(Value::as_array);
        let Some(diagnostics) = diagnostics else {
            let repeats = edits.iter().find(|(earlier, _)| earlier == edit);
            let alone = repeats.is_some_and(|(_, code)| {
                let count = code
                    .as_ref()
                    .and_then(|code| reported.and_then(|reported| reported.get(code)));
                count.is_some_and(|&count| count < 2)
            });
            return !alone;
        };
        let code = diagnostics
            .first()
            .and_then(|diagnostic| diagnostic.get("code"))
            .map(Value::to_string);
        edits.push((edit.clone(), code));
        true
    });
}

/// Leaves out the scratch project's file watchers, which the server
/// registers with the editor like any other project's. Returns whether
/// anything is left to register.
fn hide_scratch_registrations(state: &mut State, message: &mut Value) -> bool {
    let Some(name) = state.scratch_name().map(str::to_string) else {
        return true;
    };
    let hidden = &mut state.hidden_registrations;
    let Some(Value::Array(registrations)) = message.pointer_mut("/params/registrations") else {
        return true;
    };
    registrations.retain_mut(|registration| {
        let id = registration.get("id").map(Value::to_string);
        // The server names a project's watchers after its config file, and
        // may watch far more than the scratch directory for it, such as all
        // of `/var`.
        let ours = id.as_ref().is_some_and(|id| id.contains(&name));
        let keep = match registration.pointer_mut("/registerOptions/watchers") {
            _ if ours => false,
            Some(Value::Array(watchers)) => {
                watchers.retain(|watcher| !watcher.to_string().contains(&name));
                !watchers.is_empty()
            }
            _ => !registration.to_string().contains(&name),
        };
        if !keep {
            hidden.extend(id);
        }
        keep
    });
    !registrations.is_empty()
}

/// Leaves out unregistrations of what [`hide_scratch_registrations`] hid.
/// Returns whether anything is left to unregister.
fn hide_scratch_unregistrations(state: &mut State, message: &mut Value) -> bool {
    let mut left = true;
    // The protocol spells it `unregisterations`.
    for field in ["/params/unregisterations", "/params/unregistrations"] {
        if let Some(Value::Array(items)) = message.pointer_mut(field) {
            items.retain(|item| {
                let id = item.get("id").map(Value::to_string);
                !id.is_some_and(|id| state.hidden_registrations.remove(&id))
            });
            left = !items.is_empty();
        }
    }
    left
}

fn null_result(id: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })
}

/// Handles one message from the server.
fn from_server(state: &mut State, message: Value) -> Routed {
    let mut routed = route_server_message(state, message);
    if ALTERED.load(Ordering::Relaxed) > 0 {
        routed.client.iter_mut().for_each(restore_spellings);
    }
    routed
}

/// Where a message of the server's goes, and as what: see [`from_server`].
fn route_server_message(state: &mut State, mut message: Value) -> Routed {
    let mut routed = Routed::default();
    if let Some(method) = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        match method.as_str() {
            "client/registerCapability" => {
                if !hide_scratch_registrations(state, &mut message) {
                    if let Some(id) = message.get("id") {
                        routed.server.push(null_result(id));
                    }
                    return routed;
                }
            }
            "client/unregisterCapability" => {
                if !hide_scratch_unregistrations(state, &mut message) {
                    if let Some(id) = message.get("id") {
                        routed.server.push(null_result(id));
                    }
                    return routed;
                }
            }
            "$/cancelRequest" => {
                // The editor knows the server's requests by other ids.
                let id = message.pointer("/params/id").map(Value::to_string);
                match id.and_then(|id| state.forwarded_ids.get(&id).cloned()) {
                    Some(client_id) => {
                        if let Some(params) = message.get_mut("params") {
                            set_member(params, "id", client_id);
                        }
                    }
                    None => return routed,
                }
            }
            _ => {}
        }
        let scratch_name = state.scratch_name().map(str::to_string);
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
                // Nobody is looking at a document only the proxy opened. A
                // report on a version the editor has moved on from was made
                // for text, and a mapping, that are gone.
                let version = message.pointer("/params/version").and_then(Value::as_i64);
                if view.is_scratch(&key)
                    || view.document(&key).is_some_and(|document| {
                        !document.client_open
                            || version.is_some_and(|version| version < document.version)
                    })
                {
                    return routed;
                }
                if let Some(Value::Array(items)) = message.pointer_mut("/params/diagnostics") {
                    rewrite_diagnostics(items, &key, &view);
                    let generation = generation_of(view.documents, &key);
                    state.reported.insert(key, (generation, codes_of(items)));
                }
            }
            // The server logs every project it loads, the scratch one too.
            "window/logMessage"
                if scratch_name.as_ref().is_some_and(|name| {
                    message
                        .pointer("/params/message")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(name.as_str()))
                }) =>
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
                let request = token.and_then(|token| state.partial.get(&token));
                if let (Some((method, key, documents, original)), Some(value)) =
                    (request, message.pointer_mut("/params/value"))
                {
                    let pending = Pending {
                        method: method.clone(),
                        key: key.clone(),
                        original: original.clone(),
                        ..Pending::default()
                    };
                    let view = state.view_of(documents);
                    map_result(value, &pending, &view, true);
                }
            }
            _ => {
                if let Some(params) = message.get_mut("params") {
                    map_to_client(params, None, &view);
                }
            }
        }
        if let Some(server_id) = message.get("id").cloned() {
            // A request: the editor gets an id that cannot be mistaken for
            // the proxy's own.
            let client_id = state.client_id();
            state
                .forwarded
                .insert(client_id.to_string(), server_id.clone());
            state
                .forwarded_ids
                .insert(server_id.to_string(), client_id.clone());
            set_member(&mut message, "id", client_id);
        }
        routed.client.push(message);
        return routed;
    }

    // An answer. Every request the server gets has an id the proxy chose.
    let Some(id) = message.get("id").cloned() else {
        return routed;
    };
    let Some(mut pending) = state.pending.remove(&id.to_string()) else {
        return routed;
    };
    let Some(client_id) = pending.client_id.take() else {
        return routed;
    };
    if state.in_flight.get(&client_id.to_string()) == Some(&id) {
        state.in_flight.remove(&client_id.to_string());
    }
    set_member(&mut message, "id", client_id.clone());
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
        "textDocument/signatureHelp"
            if pending.inside_rewrite && !result.is_null() && !present_signature_help(result) =>
        {
            // The active call is a helper: ask again in front of it, unless
            // the document changed in the meantime.
            let unchanged = pending.key.as_ref().is_some_and(|key| {
                match (state.documents.get(key), pending.documents.get(key)) {
                    (Some(now), Some(then)) => Arc::ptr_eq(now, then),
                    _ => false,
                }
            });
            if !pending.retry.is_empty() && unchanged {
                let next = pending.retry.remove(0);
                let server_id = state.server_id();
                let mut params = pending.params.clone().unwrap_or(Value::Null);
                set_member(&mut params, "position", position_json(next));
                routed.server.push(json!({
                    "jsonrpc": "2.0", "id": server_id, "method": "textDocument/signatureHelp", "params": params,
                }));
                state
                    .in_flight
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
            if !pending.retry.is_empty() {
                message = error_with(
                    client_id,
                    CONTENT_MODIFIED,
                    "tsover: the document changed while signature help was looked up",
                );
            } else {
                *result = Value::Null;
            }
            routed.client.push(message);
            return routed;
        }
        _ => {}
    }

    // Mapped with the documents the request was about, which is what the
    // server answered about.
    let token_data = state.token_data.take();
    let mut view = state.view_of(&pending.documents);
    view.token_data = token_data;
    if pending.method == "textDocument/rename" {
        view.new_name = pending
            .params
            .as_ref()
            .and_then(|params| params.get("newName"))
            .and_then(Value::as_str);
    }
    let problem = map_result(result, &pending, &view, !state.lens_command_injected);
    if pending.method == "textDocument/codeAction" {
        let rewritten = view
            .document(key_of(&pending))
            .is_some_and(|document| document.transformed.is_some());
        if rewritten {
            let generation = generation_of(&pending.documents, key_of(&pending));
            let reported = state
                .reported
                .get(key_of(&pending))
                .filter(|(reported, _)| *reported == generation)
                .map(|(_, codes)| codes);
            drop_repeated_fixes(result, reported);
        }
    }
    match pending.method.as_str() {
        "textDocument/diagnostic" => {
            note_reported(state, result, key_of(&pending), &pending.documents);
        }
        "workspace/diagnostic" => {
            for report in result
                .get("items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(uri) = report.get("uri").and_then(Value::as_str) {
                    note_reported(state, report, &document_key(uri), &pending.documents);
                }
            }
        }
        _ => {}
    }
    if let Some(problem) = problem {
        match pending.method.as_str() {
            "textDocument/rename" => message = error_response(client_id, &problem),
            // Resolving adds nothing then: the item stays as the editor has it.
            "completionItem/resolve" => {
                if let Some(item) = pending.original.take() {
                    set_member(&mut message, "result", item);
                }
            }
            _ => set_member(&mut message, "result", Value::Null),
        }
    }
    routed.client.push(message);
    routed
}

fn key_of(pending: &Pending) -> &str {
    pending.key.as_deref().unwrap_or_default()
}

/// What to tell the editor about a server message that could not be read:
/// if it answered one of the editor's requests, that request failed.
fn unreadable_answer(state: &mut State, id: &Value, reason: &str) -> Option<Value> {
    let pending = state.pending.remove(&id.to_string())?;
    let client_id = pending.client_id?;
    state.in_flight.remove(&client_id.to_string());
    Some(error_with(
        client_id,
        INTERNAL_ERROR,
        &format!("tsover: the server's answer could not be read ({reason})"),
    ))
}

// --- Running ----------------------------------------------------------------

/// The server process, as far as ending a session goes.
trait ServerProcess: Send + Sync {
    /// The exit code, once the process has exited.
    fn try_wait(&self) -> Option<i32>;
    /// Ends the process, waits for it and returns its exit code.
    fn kill(&self) -> i32;
}

struct ChildProcess(Mutex<Child>);

impl ServerProcess for ChildProcess {
    fn try_wait(&self) -> Option<i32> {
        match lock(&self.0).try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(1)),
            Ok(None) => None,
            Err(_) => Some(1),
        }
    }

    fn kill(&self) -> i32 {
        let mut child = lock(&self.0);
        let _ = child.kill();
        child
            .wait()
            .ok()
            .and_then(|status| status.code())
            .unwrap_or(1)
    }
}

/// Waits for the server to exit until `deadline`, then makes sure it does.
fn reap(process: &dyn ServerProcess, deadline: Instant) -> i32 {
    loop {
        if let Some(code) = process.try_wait() {
            return code;
        }
        if Instant::now() >= deadline {
            return process.kill();
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A lock that a panic elsewhere does not take down with it.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the threads of one session share.
struct Session {
    state: Mutex<State>,
    /// Everything for the server goes through one queue, in the order it was
    /// decided on while holding the state lock. `None` closes the server's
    /// input.
    to_server: mpsc::Sender<Option<Value>>,
    client: Mutex<Box<dyn Write + Send>>,
    /// Set when the session is over, for threads that would carry on.
    stopping: AtomicBool,
}

impl Session {
    fn to_server(&self, messages: Vec<Value>) {
        for message in messages {
            let _ = self.to_server.send(Some(message));
        }
    }

    fn to_client(&self, messages: &[Value]) {
        let mut client = lock(&self.client);
        for message in messages {
            if rpc::write_message(&mut *client, message).is_err() {
                break;
            }
        }
    }
}

/// Runs `handle`, turning a panic into `None`: one message the proxy cannot
/// handle must not end the session.
fn contained<T>(handle: impl FnOnce() -> T) -> Option<T> {
    panic::catch_unwind(AssertUnwindSafe(handle)).ok()
}

fn spawn_handler(name: &str, body: impl FnOnce() + Send + 'static) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name(name.to_string())
        .stack_size(HANDLER_STACK)
        .spawn(body)
        .expect("a thread can be started")
}

/// Reads the server's messages until it closes its output.
fn forward_server(session: &Session, output: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(output);
    loop {
        // Read and parsed before the state is locked, which the editor's
        // messages wait for.
        let read = rpc::read_body(&mut reader).map(|body| {
            body.map(|body| match token_answer(&body) {
                Some(tokens) => Parsed::Tokens(tokens, body),
                None => Parsed::Message(rpc::parse_body(&body)),
            })
        });
        let mut state = lock(&session.state);
        let read = read.and_then(|parsed| match parsed {
            Some(Parsed::Tokens(tokens, body)) => {
                server_message(&mut state, tokens, &body).map(Some)
            }
            Some(Parsed::Message(message)) => message.map(Some),
            None => Ok(None),
        });
        let routed = match read {
            Ok(Some(message)) => {
                let answer_id = message
                    .get("method")
                    .is_none()
                    .then(|| message.get("id").cloned())
                    .flatten();
                let routed = contained(|| from_server(&mut state, message));
                // Numbers read apart are for the message they came with only.
                state.token_data = None;
                match routed {
                    Some(routed) => {
                        session.to_server(routed.server);
                        routed.client
                    }
                    None => answer_id
                        .and_then(|id| unreadable_answer(&mut state, &id, "an internal error"))
                        .into_iter()
                        .collect(),
                }
            }
            Ok(None) | Err(rpc::ReadError::Io(_)) => return,
            Err(rpc::ReadError::Malformed { reason, id }) => {
                eprintln!("tsover: skipped a message from the server: {reason}");
                id.and_then(|id| unreadable_answer(&mut state, &id, &reason))
                    .into_iter()
                    .collect()
            }
        };
        session.to_client(&routed);
    }
}

/// The message of the server's whose body is `body`, which has the shape
/// of semantic tokens, `tokens` ([`token_answer`]): with its numbers read
/// apart if it answers a request for them.
fn server_message(state: &mut State, tokens: Tokens, body: &[u8]) -> Result<Value, rpc::ReadError> {
    let (id, result_id, data) = tokens;
    let awaited = state
        .pending
        .get(&id.to_string())
        .is_some_and(|pending| pending.method.starts_with("textDocument/semanticTokens/"));
    if !awaited {
        return rpc::parse_body(body);
    }
    state.token_data = Some(data);
    let mut result = json!({ "data": [] });
    if let Some(result_id) = result_id {
        result["resultId"] = result_id;
    }
    Ok(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// An answer's id, result id and the numbers of its semantic tokens.
type Tokens = (Value, Option<Value>, Vec<u32>);

/// A message of the server's as read before routing it.
enum Parsed {
    Message(Result<Value, rpc::ReadError>),
    /// What looks like a semantic tokens answer, and its body.
    Tokens(Tokens, Vec<u8>),
}

/// The id, result id and numbers of a large answer that has the shape of
/// semantic tokens, read without a value for each number: as a JSON value,
/// each takes the room of many, and a large file's tokens many megabytes,
/// which the allocator keeps once freed.
fn token_answer(body: &[u8]) -> Option<Tokens> {
    use serde_json::value::RawValue;
    use std::collections::BTreeMap;

    const LARGE: usize = 64 * 1024;
    if body.len() < LARGE {
        return None;
    }
    let only = |members: &BTreeMap<&str, &RawValue>, names: &[&str]| {
        members.keys().all(|name| names.contains(name))
    };
    let envelope: BTreeMap<&str, &RawValue> = serde_json::from_slice(body).ok()?;
    if !only(&envelope, &["jsonrpc", "id", "result"]) {
        return None;
    }
    let result: BTreeMap<&str, &RawValue> =
        serde_json::from_str(envelope.get("result")?.get()).ok()?;
    if !only(&result, &["data", "resultId"]) {
        return None;
    }
    let data: Vec<u32> = serde_json::from_str(result.get("data")?.get()).ok()?;
    let id = serde_json::from_str(envelope.get("id")?.get()).ok()?;
    let result_id = match result.get("resultId") {
        Some(raw) => Some(serde_json::from_str(raw.get()).ok()?),
        None => None,
    };
    Some((id, result_id, data))
}

/// Reads the editor's messages until it closes its output.
fn read_client(session: &Arc<Session>, input: Box<dyn Read + Send>) {
    let mut reader = BufReader::new(input);
    loop {
        match rpc::read_frame(&mut reader) {
            Ok(Some(message)) => handle_client_message(session, message),
            Ok(None) | Err(rpc::ReadError::Io(_)) => return,
            Err(rpc::ReadError::Malformed { reason, id }) => {
                eprintln!("tsover: skipped a message from the editor: {reason}");
                session.to_client(&[error_with(
                    id.unwrap_or(Value::Null),
                    PARSE_ERROR,
                    &format!("tsover: {reason}"),
                )]);
            }
        }
    }
}

fn handle_client_message(session: &Arc<Session>, message: Value) {
    let request_id = message
        .get("method")
        .is_some()
        .then(|| message.get("id").cloned())
        .flatten();
    let mut state = lock(&session.state);
    let client = match contained(|| from_client(&mut state, message)) {
        Some(routed) => {
            session.to_server(routed.server);
            routed.client
        }
        None => request_id
            .map(|id| {
                error_with(
                    id,
                    INTERNAL_ERROR,
                    "tsover: the request could not be handled",
                )
            })
            .into_iter()
            .collect(),
    };
    let scan_all = std::mem::take(&mut state.scan_requested);
    let added = std::mem::take(&mut state.added_roots);
    drop(state);
    session.to_client(&client);
    if scan_all {
        scan_and_watch(session);
    }
    if !added.is_empty() {
        scan(session, added, true, false);
    }
}

/// Opens shadows for the workspace, then keeps an eye on the files on disk.
fn scan_and_watch(session: &Arc<Session>) {
    let roots = lock(&session.state).roots.clone();
    scan(session, roots, false, true);
}

/// Opens shadows for the files under `roots`. The editor's next messages
/// wait for the scan for a while, so its next answers already know about the
/// shadows; answers it may hold from before, `stale`, or that it was given
/// while it stopped waiting, are pulled again. With `watch`, the files on
/// disk are watched from then on.
fn scan(session: &Arc<Session>, roots: Vec<PathBuf>, stale: bool, watch: bool) {
    let encoding = {
        let mut state = lock(&session.state);
        state.scan_waiting = true;
        state.encoding
    };
    let (done, finished) = mpsc::channel();
    let scanner = Arc::clone(session);
    thread::spawn(move || {
        let (shadows, files) = scan_workspace(&roots, encoding);
        let mut state = lock(&scanner.state);
        let opened = install_shadows(&mut state, shadows);
        let any = !opened.is_empty();
        scanner.to_server(opened);
        let mut refresh = Vec::new();
        if any && (stale || !state.scan_waiting) {
            refresh = state.refresh_requests();
        }
        drop(state);
        scanner.to_client(&refresh);
        let _ = done.send(());
        if watch {
            watch_workspace(&scanner, files);
        }
    });
    let _ = finished.recv_timeout(SCAN_WAIT);
    lock(&session.state).scan_waiting = false;
}

/// Tells the server of files changed on disk that it reads from there, as
/// an editor that watches files would. The server's own watching may not
/// keep up, and a file it reads stale can import one the proxy has just
/// shadowed. The files the proxy holds the server learns of from it.
fn changed_on_disk(
    state: &State,
    before: &HashMap<PathBuf, Stamp>,
    now: &HashMap<PathBuf, Stamp>,
    changed: &[&PathBuf],
) -> Option<Value> {
    let changes: Vec<Value> = changed
        .iter()
        .map(|path| (path, path_to_uri(path)))
        .filter(|(_, uri)| state.document(&document_key(uri)).is_none())
        .map(|(path, uri)| {
            // Created, changed or deleted, by LSP's numbers.
            let kind = match (before.contains_key(*path), now.contains_key(*path)) {
                (false, _) => 1,
                (true, true) => 2,
                (true, false) => 3,
            };
            json!({ "uri": uri, "type": kind })
        })
        .collect();
    (!changes.is_empty()).then(|| {
        notification(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": changes }),
        )
    })
}

/// Looks for changes on disk nobody reported: a file that gains or loses an
/// operator scope, or a shadow that changed. Editors that watch files report
/// them, but not all do, and not for every file.
fn watch_workspace(session: &Session, mut known: HashMap<PathBuf, Stamp>) {
    let mut interval = POLL_INTERVAL;
    loop {
        let wake = Instant::now() + interval;
        while Instant::now() < wake {
            if session.stopping.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        // The editor may have added or removed folders since.
        let roots = lock(&session.state).roots.clone();
        // The walk alone sets the pace: time spent waiting for the state,
        // which a busy editor holds, says nothing of the workspace's size.
        let started = Instant::now();
        let now = walk_workspace(&roots);
        interval = POLL_INTERVAL.max(started.elapsed() * 20);
        let mut changed: Vec<&PathBuf> = now
            .iter()
            .filter(|(path, stamp)| known.get(*path) != Some(stamp))
            .map(|(path, _)| path)
            .collect();
        changed.extend(known.keys().filter(|path| !now.contains_key(*path)));
        if changed.is_empty() {
            known = now;
            continue;
        }
        let mut state = lock(&session.state);
        let mut messages = Vec::new();
        messages.extend(changed_on_disk(&state, &known, &now, &changed));
        for path in &changed {
            refresh_shadow(&mut state, &path_to_uri(path), &mut messages);
        }
        shadow_imports(
            &mut state,
            changed.into_iter().cloned().collect(),
            &mut messages,
        );
        refresh_stale_shadows(&mut state, &mut messages);
        let mut refresh = Vec::new();
        if !messages.is_empty() {
            refresh = state.refresh_requests();
        }
        session.to_server(messages);
        drop(state);
        session.to_client(&refresh);
        known = now;
    }
}

/// Which side ended the session.
enum Side {
    Server,
    Client,
}

/// Runs a session between an editor and a server until one of them goes
/// away. Returns the exit code.
fn serve(
    server_input: Box<dyn Write + Send>,
    server_output: Box<dyn Read + Send>,
    process: Arc<dyn ServerProcess>,
    client_input: Box<dyn Read + Send>,
    client_output: Box<dyn Write + Send>,
) -> i32 {
    let (to_server, server_queue) = mpsc::channel::<Option<Value>>();
    let session = Arc::new(Session {
        state: Mutex::new(State {
            probes: std::env::var_os("TSOVER_PROBE_OUTSIDE").is_some_and(|value| value == "1"),
            ..State::default()
        }),
        to_server,
        client: Mutex::new(client_output),
        stopping: AtomicBool::new(false),
    });
    // Messages as deep as the reader allows are written and dropped here.
    let writer = spawn_handler("tsover-writer", move || {
        let mut input = server_input;
        while let Ok(Some(message)) = server_queue.recv() {
            if rpc::write_message(&mut input, &message).is_err() {
                break;
            }
        }
        // Dropping the input closes it, which tells the server to finish.
    });

    let (events, ended) = mpsc::channel();
    {
        let (session, events) = (Arc::clone(&session), events.clone());
        spawn_handler("tsover-server", move || {
            forward_server(&session, server_output);
            let _ = events.send(Side::Server);
        });
    }
    {
        let session = Arc::clone(&session);
        spawn_handler("tsover-editor", move || {
            read_client(&session, client_input);
            let _ = events.send(Side::Client);
        });
    }

    let code = match ended.recv().unwrap_or(Side::Server) {
        // The server is gone, after `exit` or not: so is the proxy. The
        // editor learns about it from the proxy's own exit.
        Side::Server => reap(&*process, Instant::now() + EXIT_GRACE),
        // The editor is gone, or closed its end after `exit`: let the server
        // finish up, but not forever. The deadline starts now, even when the
        // server stopped reading and the queue for it never drains.
        Side::Client => {
            let deadline = Instant::now() + EXIT_GRACE;
            let _ = session.to_server.send(None);
            reap(&*process, deadline)
        }
    };
    session.stopping.store(true, Ordering::Relaxed);
    let _ = session.to_server.send(None);
    // With the server gone, the writer is done or fails at its next write.
    let deadline = Instant::now() + Duration::from_secs(1);
    while !writer.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    remove_scratch(&lock(&session.state));
    let _ = lock(&session.client).flush();
    code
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
    let server_input = child.stdin.take().expect("piped stdin");
    let server_output = child.stdout.take().expect("piped stdout");
    serve(
        Box::new(server_input),
        Box::new(server_output),
        Arc::new(ChildProcess(Mutex::new(child))),
        Box::new(io::stdin()),
        Box::new(io::stdout()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "'use tsover';\nconst c = a + b;\nc.x;";

    /// A state with `text` open at `uri`. Formatting and the structure of
    /// code fall back to mapping the rewritten file's answers: a test that
    /// wants a scratch project sets one up.
    fn state_with(uri: &str, text: &str) -> State {
        let mut state = State {
            scratch: Scratch::Failed,
            ..State::default()
        };
        from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": {
                "uri": uri, "languageId": "typescript", "version": 1, "text": text,
            } } }),
        );
        state
    }

    #[test]
    fn windows_paths_that_differ_in_the_case_of_any_letter_are_one() {
        assert_eq!(
            case_folded("C:/Äpfel/Ünits.ts"),
            case_folded("c:/äpfel/üNITS.ts")
        );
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
        )
        .server;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["params"]["textDocument"]["text"],
            "'use tsover';\nconst c = __tsover_add(a , b , a satisfies unknown , b satisfies unknown).__tsover_add();\nc.x;"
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
        )
        .server;
        assert_eq!(
            sent[0]["params"]["contentChanges"],
            json!([{ "text": "'use tsover';\nconst c = __tsover_mul(a , b , a satisfies unknown , b satisfies unknown).__tsover_mul();\nc.x;" }])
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
        assert_eq!(from_client(&mut state, change.clone()).server, vec![change]);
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
        )
        .server;
        let position = as_position(&sent[0]["params"]["position"]).unwrap();
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let offset = document.server_offset(position) as usize;
        assert_eq!(&document.server_text()[offset..offset + 1], "b");

        // And the answer comes back in the user's coordinates.
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": sent[0]["id"], "result": [{
                "uri": "file:///p/a.ts",
                "range": { "start": position_json(position), "end": { "line": position.line, "character": position.character + 1 } },
            }] }),
        )
        .client
        .remove(0);
        assert_eq!(reply["id"], 7);
        assert_eq!(
            reply["result"][0]["range"],
            json!({ "start": { "line": 1, "character": 14 }, "end": { "line": 1, "character": 15 } })
        );
    }

    #[test]
    fn drops_results_that_point_into_inserted_text() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "textDocument/references", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 1, "character": 6 },
            } }),
        )
        .server;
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
            json!({ "jsonrpc": "2.0", "id": sent[0]["id"], "result": [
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
                    "message": "Property '__tsover_report' is missing in type 'Add<A, B, any, [\"operands\", A, B, \"base\"], \"builtin\">' but required in type 'Report<[\"operands\", A, B, \"base\"]>'.",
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
        )
        .server;
        let position = as_position(&sent[0]["params"]["position"]).unwrap();
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let offset = document.server_offset(position) as usize;
        assert!(document.server_text()[offset..].starts_with("__tsover_add"));

        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": sent[0]["id"], "result": { "contents": { "kind": "markdown",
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
            present("(method) __tsover.Sub<Vec2f, string, number, [\"arithmetic\", \"left\"] | [\"arithmetic\", \"right\"], \"builtin\">.__tsover_sub<Vec2f, string, \"builtin\", 0>(this: Report<[\"arithmetic\", \"left\"] | [\"arithmetic\", \"right\"]>, mode?: 0 | undefined): number"),
            "```typescript\n(operator) -<Vec2f, string>: number\n```\nOperator '-' cannot be applied to types 'Vec2f' and 'string'."
        );
        // A union of methods prints them with their defaults.
        assert_eq!(
            present("(property) __tsover_add: <Lhs = Vec2f | Vec3f, Rhs = Vec2f, Resolution = \"overload\">(this: unknown) => Vec2f"),
            "```typescript\n(operator) +<Vec2f | Vec3f, Vec2f>: Vec2f\n```\nResolved by tsover."
        );
        // Possibly null operands are reported, but the operator applies.
        assert!(present("(method) __tsover_add<number | null, 1, \"builtin\", 0>(this: Report<[\"nullish\", \"left\", \"null\"]>, mode?: 0 | undefined): number")
            .ends_with("The builtin '+' operator."));
    }

    #[test]
    fn remaps_semantic_tokens() {
        let state = state_with("file:///p/a.ts", SOURCE);
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let text = document.server_text();
        let at = |needle: &str| document.server_position(text.find(needle).unwrap() as u32);
        let (helper, a, b) = (at("__tsover_add"), at("a , b ,"), at("b , a"));
        let (a_view, b_view) = (at("a satisfies"), at("b satisfies"));
        let mut result = json!({ "data": [
            1, 6, 1, 0, 0,                                      // c
            0, helper.character - 6, 12, 1, 0,                  // __tsover_add
            0, a.character - helper.character, 1, 2, 0,         // a
            0, b.character - a.character, 1, 2, 0,              // b
            0, a_view.character - b.character, 1, 2, 0,         // a, read again
            0, b_view.character - a_view.character, 1, 2, 0,    // b, read again
            1, 0, 1, 0, 0,                                      // c on the next line
        ] });
        remap_semantic_tokens(&mut result, document, None);
        assert_eq!(
            result["data"],
            json!([1, 6, 1, 0, 0, 0, 4, 1, 2, 0, 0, 4, 1, 2, 0, 1, 0, 1, 0, 0])
        );
    }

    #[test]
    fn changes_to_a_large_file_are_carried_in_linear_time() {
        // Looking for copied operands by mapping every rewrite through the
        // whole map took about a second a change at 16,000 operators.
        let (uri, count) = ("file:///p/a.ts", 32_000);
        let source = format!(
            "'use tsover';\nlet a = 1, b = 2;\n{}",
            "a + b;\n".repeat(count)
        );
        let mut state = state_with(uri, &source);
        let end = at(count as u32 + 2, 0);
        let started = Instant::now();
        from_client(
            &mut state,
            change(
                uri,
                2,
                json!([
                    { "range": range_json(end, end), "text": "// one\n" },
                    { "range": range_json(end, end), "text": "// two\n" },
                    { "range": range_json(end, end), "text": "const broken = ;" },
                ]),
            ),
        );
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        // The file does not parse; its operators are still rewritten.
        let document = &state.documents[&document_key(uri)];
        assert_eq!(document.transformed.as_ref().unwrap().rewrites.len(), count);
    }

    #[test]
    fn renames_and_references_in_a_large_file_are_mapped_quickly() {
        // Each location was mapped through every edit before it, and every
        // piece of scaffolding cut by every edit: 16,000 uses took seconds.
        let (uri, count) = ("file:///p/a.ts", 32_000);
        let source = format!(
            "'use tsover';\nlet a = 1, b = 2;\n{}",
            "a + b;\n".repeat(count)
        );
        let mut state = state_with(uri, &source);
        let document = state.document(&document_key(uri)).unwrap();
        let text = document.server_text().to_string();
        let ranges: Vec<Value> = text
            .match_indices('a')
            .map(|(at, _)| at as u32)
            .filter(|&at| {
                let word = |c: char| c.is_alphanumeric() || c == '_';
                !text[..at as usize].ends_with(word) && !text[at as usize + 1..].starts_with(word)
            })
            .map(|at| {
                range_json(
                    document.server_position(at),
                    document.server_position(at + 1),
                )
            })
            .collect();
        let started = Instant::now();
        let id = ask(
            &mut state,
            request(
                json!(1),
                "textDocument/references",
                json!({ "textDocument": { "uri": uri }, "position": position_json(at(1, 4)), "context": { "includeDeclaration": true } }),
            ),
        );
        let locations: Vec<Value> = ranges
            .iter()
            .map(|range| json!({ "uri": uri, "range": range }))
            .collect();
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": locations }),
        )
        .client
        .remove(0);
        let references = started.elapsed();
        assert_eq!(reply["result"].as_array().unwrap().len(), count + 1);

        let started = Instant::now();
        let id = ask(
            &mut state,
            request(
                json!(2),
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": position_json(at(1, 4)), "newName": "c" }),
            ),
        );
        let edits: Vec<Value> = ranges
            .iter()
            .map(|range| json!({ "range": range, "newText": "c" }))
            .collect();
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "changes": { uri: edits } } }),
        )
        .client
        .remove(0);
        let rename = started.elapsed();
        assert_eq!(apply_rename(&source, &reply), source.replace('a', "c"));
        eprintln!("references {references:?}, rename {rename:?}");
        assert!(references < Duration::from_secs(1), "{references:?}");
        assert!(rename < Duration::from_secs(2), "{rename:?}");
    }

    #[test]
    fn semantic_tokens_of_a_large_file_are_mapped_in_linear_time() {
        // Mapped one token at a time from the start of the file, 32,000
        // operators took over ten seconds.
        let count = 32_000;
        let source = format!(
            "'use tsover';\nlet a = 1, b = 2;\n{}",
            "a + b;\n".repeat(count)
        );
        let state = state_with("file:///p/a.ts", &source);
        let document = &state.documents[&document_key("file:///p/a.ts")];
        let text = document.server_text();
        let line = text.lines().nth(2).unwrap();
        // Every identifier on every line, views included.
        let mut data = Vec::new();
        for index in 0..count {
            let mut previous = 0;
            for (column, _) in line.match_indices(['a', 'b']) {
                let first = column == line.find(['a', 'b']).unwrap();
                let delta_line = if first {
                    if index == 0 {
                        2
                    } else {
                        1
                    }
                } else {
                    0
                };
                data.extend([delta_line, column - previous, 1, 8, 0]);
                previous = column;
            }
        }
        let mut result = json!({ "data": data });
        let started = Instant::now();
        remap_semantic_tokens(&mut result, document, None);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        let mapped = result["data"].as_array().unwrap();
        assert_eq!(mapped.len(), count * 2 * 5);
        assert_eq!(
            mapped[..10],
            [
                json!(2),
                json!(0),
                json!(1),
                json!(8),
                json!(0),
                json!(0),
                json!(4),
                json!(1),
                json!(8),
                json!(0)
            ]
        );
    }

    #[test]
    fn semantic_tokens_are_read_without_a_value_for_each_number() {
        let uri = "file:///p/a.ts";
        let source = format!(
            "'use tsover';\nlet a = 1, b = 2;\n{}",
            "a + b;\n".repeat(8_000)
        );
        let mut state = state_with(uri, &source);
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "textDocument/semanticTokens/full", "params": { "textDocument": { "uri": uri } } });
        let server_id = from_client(&mut state, request).server[0]["id"].clone();
        // A token at the start of every line, and one four columns on.
        let mut data = vec![2, 0, 1, 8, 0, 0, 4, 1, 8, 0];
        for _ in 1..8_000 {
            data.extend([1, 0, 1, 8, 0, 0, 4, 1, 8, 0]);
        }
        let result = json!({ "resultId": "7", "data": data });
        let body = json!({ "jsonrpc": "2.0", "id": server_id, "result": result }).to_string();
        let mut expected = result.clone();
        let document = state.documents[&document_key(uri)].clone();
        remap_semantic_tokens(&mut expected, &document, None);

        let tokens = token_answer(body.as_bytes()).unwrap();
        let message = server_message(&mut state, tokens, body.as_bytes()).unwrap();
        assert_eq!(message["result"]["data"], json!([]));
        let answer = &from_server(&mut state, message).client[0];
        assert_eq!(answer["id"], json!(1));
        assert_eq!(answer["result"], expected);
        assert!(state.token_data.is_none());

        // Not awaited as tokens, the same body is read whole.
        let tokens = token_answer(body.as_bytes()).unwrap();
        let whole = server_message(&mut state, tokens, body.as_bytes()).unwrap();
        assert_eq!(whole["result"], result);
    }

    #[test]
    fn hides_helpers_from_completions() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 9, "method": "textDocument/completion", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 2, "character": 2 },
            } }),
        )
        .server;
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": sent[0]["id"], "result": { "isIncomplete": false, "items": [
                { "label": "__tsover_add" }, { "label": "__tsover" }, { "label": "x" }, { "label": "__tsover_x" },
            ] } }),
        )
        .client
        .remove(0);
        assert_eq!(
            reply["result"]["items"],
            json!([{ "label": "x" }, { "label": "__tsover_x" }])
        );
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
            fs::write(&path, "'use tsover';\nexport const x = a + b;\n").unwrap();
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
                "src/nested/generated/kept.ts",
                "src/plain.js"
            ]
        );

        let (shadows, files) = scan_workspace(std::slice::from_ref(&root), Encoding::Utf16);
        assert_eq!(shadows.len(), 5);
        assert_eq!(files.len(), 5);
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
            "__tsover_mul(a , b , a satisfies unknown , b satisfies unknown).__tsover_mul()",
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
    fn an_operand_replaced_by_the_server_keeps_its_grouping() {
        let source = "'use tsover';\nconst x = a + b * c;\n";
        for (operand, replacement, expected) in [
            ("b , c", "p ? q : r", "a + (p ? q : r) * c"),
            ("c , b", "p ?? q", "a + b * (p ?? q)"),
            ("a , __tsover_mul", "p = q", "(p = q) + b * c"),
            ("a , __tsover_mul", "p", "p + b * c"),
        ] {
            let mut state = state_with("file:///p/a.ts", source);
            let document = &state.documents[&document_key("file:///p/a.ts")];
            let text = document.server_text();
            // The operand, and its copy in its second view.
            let name = &operand[..1];
            let view = format!("{name} satisfies unknown");
            let edits: Vec<Value> = [
                text.find(operand).unwrap(),
                text.find(&view).unwrap(),
            ]
            .into_iter()
            .map(|start| {
                let start = start as u32;
                json!({
                    "range": range_json(document.server_position(start), document.server_position(start + 1)),
                    "newText": replacement,
                })
            })
            .collect();
            let routed = from_server(
                &mut state,
                json!({ "jsonrpc": "2.0", "id": "s1", "method": "workspace/applyEdit", "params": {
                    "edit": { "changes": { "file:///p/a.ts": edits } },
                } }),
            );
            assert!(!routed.client.is_empty(), "{replacement}: {routed:?}");
            let edits = &routed.client[0]["params"]["edit"]["changes"]["file:///p/a.ts"];
            assert_eq!(
                apply_lsp(source, edits),
                source.replace("a + b * c", expected),
                "{replacement}"
            );
        }
    }

    #[test]
    fn an_operand_replaced_by_the_server_keeps_apart_from_a_compact_operator() {
        // `a+++c` reads as `a++ + c`, and `a//foo/` starts a comment.
        for (source, replacement, expected) in [
            ("const x = a+b;", "++c", "const x = a+ ++c;"),
            (
                "const x = a/b;",
                "/foo/.source.length",
                "const x = a/ /foo/.source.length;",
            ),
            ("const x = a-b;", "-c", "const x = a- -c;"),
            ("const x = a*b;", "c", "const x = a*c;"),
        ] {
            let source = format!("'use tsover';\n{source}");
            let uri = "file:///p/a.ts";
            let replace = |state: &mut State, copies: usize| {
                let document = &state.documents[&document_key(uri)];
                let text = document.server_text();
                // The operand, and then its copy in its second view.
                let edits: Vec<Value> = [text.find("b , ").unwrap(), text.find("b satisfies").unwrap()]
                    [..copies]
                    .iter()
                    .map(|&start| {
                        let start = start as u32;
                        json!({
                            "range": range_json(document.server_position(start), document.server_position(start + 1)),
                            "newText": replacement,
                        })
                    })
                    .collect();
                from_server(
                    state,
                    json!({ "jsonrpc": "2.0", "id": "s1", "method": "workspace/applyEdit", "params": {
                        "edit": { "changes": { uri: edits } },
                    } }),
                )
            };
            let mut state = state_with(uri, &source);
            let routed = replace(&mut state, 2);
            let edits = &routed.client[0]["params"]["edit"]["changes"][uri];
            assert_eq!(
                apply_lsp(&source, edits),
                format!("'use tsover';\n{expected}"),
                "{replacement}"
            );
            // The operand alone, its copy left as it was: no edit of the
            // user's text says what the server meant.
            let mut state = state_with(uri, &source);
            let routed = replace(&mut state, 1);
            assert!(routed.client.is_empty(), "{replacement}: {routed:?}");
            assert_eq!(routed.server[0]["result"]["applied"], false);
        }
    }

    #[test]
    fn a_helper_call_the_user_may_have_written_is_not_turned_into_an_operator() {
        // Code the server moves is written afresh, and a helper call in it
        // is taken for one the rewrite made, unless the user writes such
        // calls themselves: then it may be a copy of theirs, which is not
        // an operator, and the edit is declined.
        let own = "function __tsover_add(x: number, y: number) { return { __tsover_add: () => x - y }; }\n";
        for (helper, expected) in [(own, None), ("", Some("export default a + b;"))] {
            let source = format!("'use tsover';\n{helper}let a = 1, b = 2;\n");
            let uri = "file:///p/a.ts";
            let mut state = state_with(uri, &source);
            let document = state.document(&document_key(uri)).unwrap();
            let end = document.server_position(document.server_text().len() as u32);
            let edit = json!({
                "range": range_json(end, end),
                "newText": "export default __tsover_add(a , b).__tsover_add();",
            });
            let routed = from_server(
                &mut state,
                json!({ "jsonrpc": "2.0", "id": "s1", "method": "workspace/applyEdit", "params": {
                    "edit": { "changes": { uri: [edit] } },
                } }),
            );
            let applied = routed
                .client
                .first()
                .map(|message| apply_lsp(&source, &message["params"]["edit"]["changes"][uri]));
            assert_eq!(
                applied,
                expected.map(|expected| format!("{source}{expected}"))
            );
        }
    }

    #[test]
    fn a_rename_that_cannot_be_mapped_is_an_error() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "textDocument/rename", "params": {
                "textDocument": { "uri": "file:///p/a.ts" }, "position": { "line": 2, "character": 0 }, "newName": "d",
            } }),
        )
        .server;
        let broken = into_helper(&state);
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": sent[0]["id"], "result": { "changes": { "file:///p/a.ts": [broken] } } }),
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
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "textDocument/codeAction", "params": {
                "textDocument": { "uri": "file:///p/a.ts" },
                "range": { "start": { "line": 1, "character": 10 }, "end": { "line": 1, "character": 15 } },
                "context": { "diagnostics": [] },
            } }),
        )
        .server;
        let (good, broken) = (
            over_helper(&state, "__tsover_sub(a, b).__tsover_sub()"),
            into_helper(&state),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": sent[0]["id"], "result": [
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

    // --- Regression tests ---------------------------------------------------

    fn open(uri: &str, text: &str) -> Value {
        json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": {
            "uri": uri, "languageId": "typescript", "version": 1, "text": text,
        } } })
    }

    fn change(uri: &str, version: i64, changes: Value) -> Value {
        json!({ "jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
            "textDocument": { "uri": uri, "version": version }, "contentChanges": changes,
        } })
    }

    fn request(id: Value, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn at(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    /// Sends the editor's request on and returns the id the server got it by.
    fn ask(state: &mut State, message: Value) -> Value {
        let sent = from_client(state, message).server;
        sent.last().expect("the request is sent on")["id"].clone()
    }

    /// The editor's text after the edits of a rename answer.
    fn apply_rename(text: &str, reply: &Value) -> String {
        let changes = reply["result"]["changes"].as_object().expect("changes");
        assert_eq!(changes.len(), 1, "{reply}");
        apply_lsp(text, changes.values().next().unwrap())
    }

    /// What renaming `from` to `to` at its first use does to `source`, with
    /// the server renaming every whole-word occurrence in the text it has.
    fn renamed(source: &str, from: &str, to: &str) -> Result<String, Value> {
        renamed_with(source, "", from, to)
    }

    /// [`renamed`], after `typed` was added at the end of `source`.
    fn renamed_with(source: &str, typed: &str, from: &str, to: &str) -> Result<String, Value> {
        let uri = "file:///p/r.ts";
        let mut state = state_with(uri, source);
        if !typed.is_empty() {
            let end = state
                .document(&document_key(uri))
                .unwrap()
                .position(source.len() as u32);
            from_client(
                &mut state,
                change(
                    uri,
                    2,
                    json!([{ "range": range_json(end, end), "text": typed }]),
                ),
            );
        }
        let source = &format!("{source}{typed}");
        let document = state.document(&document_key(uri)).unwrap();
        let first = source.find(from).unwrap() as u32;
        let position = document.position(first);
        let server_text = document.server_text().to_string();
        let edits: Vec<Value> = server_text
            .match_indices(from)
            .filter(|(at, _)| {
                let before = server_text[..*at].chars().next_back();
                let after = server_text[at + from.len()..].chars().next();
                ![before, after].into_iter().flatten().any(|c| c.is_alphanumeric() || c == '_')
            })
            .map(|(at, _)| {
                let (start, end) = (at as u32, (at + from.len()) as u32);
                json!({
                    "range": range_json(document.server_position(start), document.server_position(end)),
                    "newText": to,
                })
            })
            .collect();
        let id = ask(
            &mut state,
            request(
                json!(1),
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": uri }, "position": position_json(position), "newName": to,
                }),
            ),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "changes": { uri: edits } } }),
        )
        .client
        .remove(0);
        if reply.get("error").is_some() {
            return Err(reply);
        }
        Ok(apply_rename(source, &reply))
    }

    #[test]
    fn a_rename_goes_through_while_another_line_is_unfinished() {
        // Turning the edited text back needs it to parse; a rename needs no
        // more than every copy agreeing with what it copies.
        for (source, from, to) in [
            (
                "'use tsover';\nlet alpha=1,b=2;\nalpha + b;\n",
                "alpha",
                "other",
            ),
            ("'use tsover';\nlet t=1,b=2;\nt += b;\n", "t", "u"),
            ("'use tsover';\nlet t=1,b=2;\n(t) += b;\n", "t", "u"),
            (
                "'use tsover';\nlet t=1,b=2;\nconst r = (t -=\n  b);\n",
                "t",
                "u",
            ),
            ("'use tsover';\nlet x=1,a=2,b=3;\nx = a * b;\n", "x", "y"),
            ("'use tsover';\nconst o={v:1};\no.v **= 2;\n", "o", "p"),
            ("'use tsover';\nconst o={v:1};\no.v **= o.v;\n", "v", "w"),
        ] {
            let typed = "const bad =";
            let expected = renamed(source, from, to).unwrap() + typed;
            assert_eq!(
                renamed_with(source, typed, from, to),
                Ok(expected),
                "{source}"
            );
        }
    }

    #[test]
    fn a_directive_changed_while_the_text_does_not_parse_takes_its_scope_along() {
        let source =
            "'use tsover';\nlet a = 1;\nexport const c = a + a;\nfunction g() { 'use tsover'; }\n";
        let uri = "file:///p/directive.ts";
        let rewritten = |state: &State| {
            let document = state.document(&document_key(uri)).unwrap();
            document.transformed.as_ref().is_some_and(|output| {
                output.rewrites.iter().any(|rewrite| {
                    &document.text[rewrite.site.expression.start as usize
                        ..rewrite.site.expression.end as usize]
                        == "a + a"
                })
            })
        };
        let edit = |state: &mut State, version: i64, start: Position, end: Position, text: &str| {
            from_client(
                state,
                change(
                    uri,
                    version,
                    json!([{ "range": range_json(start, end), "text": text }]),
                ),
            );
        };
        // The scope goes with its directive, replaced or cut into.
        for (start, end, text) in [
            (at(0, 0), at(0, 12), "'use strict'"),
            (at(0, 10), at(0, 11), ""),
        ] {
            let mut state = state_with(uri, source);
            assert!(rewritten(&state));
            // Unfinished elsewhere, the rewrite is carried along.
            edit(&mut state, 2, at(4, 0), at(4, 0), "const broken =");
            assert!(rewritten(&state));
            edit(&mut state, 3, start, end, text);
            assert!(!rewritten(&state), "{text}");
        }
    }

    #[test]
    fn text_typed_where_a_rewrite_starts_or_ends_goes_where_it_says() {
        let source = "'use tsover';\nlet o = { x: 1 };\nlet c = o.x * 2";
        let uri = "file:///p/boundary.ts";
        let (start, end) = (at(2, 8), at(2, 15));
        // `None` where it cannot be told, and the file is given as written.
        for (at, typed, expected) in [
            (end, "\nconst y =", Some("\nconst y =")),
            (end, ";\nlet z: string = 1 +", Some(";\nlet z")),
            (end, "[0]", Some("2[0]")),
            (end, ".", Some("2.")),
            // Left open, it would take in what the rewrite puts after it.
            (end, "[", None),
            (end, "?.", None),
            (end, "(", None),
            (end, ", f(", None),
            (end, " *", None),
            (end, "\n.x +", None),
            (start, "(", Some("(__tsover_mul(")),
            (start, "} -", None),
        ] {
            let mut state = state_with(uri, source);
            from_client(
                &mut state,
                change(
                    uri,
                    2,
                    json!([{ "range": range_json(at, at), "text": typed }]),
                ),
            );
            let document = state.document(&document_key(uri)).unwrap();
            match (expected, &document.transformed) {
                (Some(found), Some(output)) => {
                    assert!(output.text.contains(found), "{typed:?}: {}", output.text);
                    assert!(
                        output.map.describes(&document.text, &output.text),
                        "{typed:?}"
                    );
                    // The call is whole, with no user text inside but the operand's.
                    let call = output.text.find("__tsover_mul(").unwrap();
                    let rest = &output.text[call..];
                    assert!(
                        !rest.contains("const y")
                            || rest.find(")").unwrap() < rest.find("const y").unwrap(),
                        "{typed:?}: {}",
                        output.text
                    );
                }
                (None, None) => assert_eq!(document.server_text(), document.text),
                (expected, output) => panic!(
                    "{typed:?}: {expected:?} {:?}",
                    output.as_ref().map(|output| &output.text)
                ),
            }
        }
    }

    #[test]
    fn imports_are_found_past_comments() {
        let text = "import { a } from /* here */ './a';\nexport * from // there\n  '../b';\nconst c = require( /* c */ './c');\nconst d = './d';\n";
        assert_eq!(import_specifiers(text), ["./a", "../b", "./c"]);
    }

    #[test]
    fn a_rename_of_one_copy_of_an_assigned_variable_is_refused() {
        // `foo = bar + baz` writes `foo` once more after the statement,
        // when `foo` is read later.
        let source = "'use tsover';\nlet foo=1,bar=2,baz=3;\nfoo = bar + baz;\nfoo;\n";
        let uri = "file:///p/r.ts";
        let mut state = state_with(uri, source);
        let document = state.document(&document_key(uri)).unwrap();
        let text = document.server_text().to_string();
        let ranges: Vec<Value> = text
            .match_indices("foo =")
            .chain(text.match_indices("foo +="))
            .map(|(at, _)| {
                let start = at as u32;
                range_json(
                    document.server_position(start),
                    document.server_position(start + 3),
                )
            })
            .collect();
        assert_eq!(ranges.len(), 2, "{text}");
        for range in ranges {
            let edit = json!({ "range": range, "newText": "foo_one" });
            let id = ask(
                &mut state,
                request(
                    json!(1),
                    "textDocument/rename",
                    json!({ "textDocument": { "uri": uri }, "position": position_json(at(2, 0)), "newName": "foo_one" }),
                ),
            );
            let reply = from_server(
                &mut state,
                json!({ "jsonrpc": "2.0", "id": id, "result": { "changes": { uri: [edit] } } }),
            )
            .client
            .remove(0);
            assert!(reply.get("error").is_some(), "{reply}");
        }
    }

    #[test]
    fn a_rename_that_leaves_a_copy_behind_is_refused_while_unfinished() {
        let source = "'use tsover';\nlet t=1,b=2;\nt += b;\nconst bad =";
        let uri = "file:///p/r.ts";
        let mut state = state_with(uri, "'use tsover';\nlet t=1,b=2;\nt += b;\n");
        let end = at(3, 0);
        from_client(
            &mut state,
            change(
                uri,
                2,
                json!([{ "range": range_json(end, end), "text": "const bad =" }]),
            ),
        );
        let document = state.document(&document_key(uri)).unwrap();
        assert_eq!(document.text, source);
        let text = document.server_text().to_string();
        // Every `t` but the copy in the function that writes it again.
        let skipped = text.find("=> t =").unwrap() + 3;
        let edits: Vec<Value> = text
            .match_indices('t')
            .map(|(at, _)| at)
            .filter(|&at| {
                at != skipped
                    && !text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    && !text[at + 1..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
            })
            .map(|at| {
                let at = at as u32;
                json!({
                    "range": range_json(document.server_position(at), document.server_position(at + 1)),
                    "newText": "u",
                })
            })
            .collect();
        let id = ask(
            &mut state,
            request(
                json!(1),
                "textDocument/rename",
                json!({ "textDocument": { "uri": uri }, "position": position_json(at(2, 0)), "newName": "u" }),
            ),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "changes": { uri: edits } } }),
        )
        .client
        .remove(0);
        assert!(reply.get("error").is_some(), "{reply}");
    }

    #[test]
    fn an_edit_of_a_copied_name_is_not_carried_into_a_stale_copy() {
        // While the file does not parse, the rewrite is carried through
        // edits; one that renames something the rewrite wrote a copy of
        // would leave the copy with the old name.
        let uri = "file:///p/a.ts";
        let head = "'use tsover';\nlet a = 1, b = 2, c = 3;\n";
        for (code, renamed) in [
            ("c = a * b;", "c"),
            ("a += b;", "a"),
            ("c = a * b;", "a"),
            ("c = a * b;", "b"),
        ] {
            let source = format!("{head}{code}\n");
            let mut state = state_with(uri, &source);
            let line = 2;
            let column = code.find(renamed).unwrap() as u32;
            let end = at(3, 0);
            from_client(
                &mut state,
                change(
                    uri,
                    2,
                    json!([
                        {
                            "range": range_json(at(line, column), at(line, column + 1)),
                            "text": "zz",
                        },
                        { "range": range_json(end, end), "text": "const broken = ;" },
                    ]),
                ),
            );
            let document = &state.documents[&document_key(uri)];
            let stale = format!("{renamed} ");
            let text = document.server_text();
            let line = text.lines().nth(2).unwrap();
            assert!(
                !line.contains(&stale) && !line.ends_with(renamed),
                "{code}: {line}"
            );
        }
    }

    #[test]
    fn a_range_takes_in_the_calls_of_the_expressions_it_covers_whole() {
        let head = "'use tsover';\nlet a = 1, b = 2, c = 3;\n";
        for (code, selected, expected) in [
            ("a * b + c;", "a", "a"),
            ("a * b + c;", "c", "c"),
            ("a * b + c;", "a * b", "__tsover_mul(a … .__tsover_mul()"),
            (
                "a * b + c;",
                "a * b + c",
                "__tsover_add(__tsover_mul(a … .__tsover_add()",
            ),
            (
                "a * b + c;",
                "b + c",
                "b , a satisfies … .__tsover_mul() , c",
            ),
            ("(a + b) * c;", "a + b", "__tsover_add(a … .__tsover_add()"),
            (
                "// __tsover\na + b;",
                "a + b",
                "globalThis.__tsover_add(a … .__tsover_add()",
            ),
            (
                "a += b;",
                "a += b",
                "__tsover_add((a … (__tsover_w) => a = __tsover_w)",
            ),
            ("a += b;", "b", "b"),
            // Reported apart: the right operand is on a line of its own.
            (
                "// @ts-ignore\na +=\n  b;",
                "a +=\n  b",
                "__tsover_add((a … __tsover_r.__tsover_right()))",
            ),
            (
                "// @ts-ignore\nc = (a *\n  b);",
                "a *\n  b",
                "__tsover_mul(a … __tsover_r.__tsover_right())",
            ),
            (
                "async function f(p: Promise<number>) { a += await p; }",
                "a += await p",
                "__tsover_add((a … .__tsover_add(1, (__tsover_w) => a = __tsover_w)",
            ),
            (
                "function* g() { a += yield 1; }",
                "a += yield 1",
                "__tsover_add((a … (__tsover_w) => a = __tsover_w)",
            ),
            // Written once more after the statement, which stays outside.
            ("c = a * b;", "a * b", "__tsover_mul(a … .__tsover_mul()"),
            (
                "c = a * b;",
                "c = a * b",
                "c = __tsover_mul(a … .__tsover_mul()",
            ),
        ] {
            let source = format!("{head}{code}");
            let document = Document::new(
                "file:///p/a.ts",
                "typescript",
                1,
                source.clone(),
                true,
                Encoding::Utf16,
            );
            let start = source.rfind(code).unwrap() + code.find(selected).unwrap();
            let end = start + selected.len();
            let position = |offset: usize| document.position(offset as u32);
            let (from, to) = document.range_to_server(position(start), position(end));
            let (from, to) = (document.server_offset(from), document.server_offset(to));
            let text = &document.server_text()[from as usize..to as usize];
            let shown = match expected.split_once(" … ") {
                Some((head, tail)) if text.starts_with(head) && text.ends_with(tail) => expected,
                _ => text,
            };
            assert_eq!(shown, expected, "{code} {selected}");
        }
    }

    #[test]
    fn the_server_knows_each_file_by_one_spelling() {
        // A shadow opened under one spelling, then the editor opens the
        // file under another. Both in one batch on the server's side, the
        // close of one could land after the open of the other.
        let mut state = State::default();
        let shadow = Document::new(
            "file:///p/a.ts",
            "typescript",
            0,
            SOURCE.to_string(),
            false,
            Encoding::Utf16,
        );
        let mut sent = install_shadows(&mut state, vec![shadow]);
        let editor = "file:///p/a%2Ets";
        sent.extend(from_client(&mut state, open(editor, SOURCE)).server);
        sent.extend(
            from_client(
                &mut state,
                change(
                    editor,
                    2,
                    json!([{ "range": range_json(at(1, 12), at(1, 13)), "text": "*" }]),
                ),
            )
            .server,
        );
        sent.extend(
            from_client(
                &mut state,
                json!({ "jsonrpc": "2.0", "method": "textDocument/didSave", "params": {
                    "textDocument": { "uri": editor },
                } }),
            )
            .server,
        );
        sent.extend(
            from_client(
                &mut state,
                json!({ "jsonrpc": "2.0", "method": "textDocument/didClose", "params": {
                    "textDocument": { "uri": editor },
                } }),
            )
            .server,
        );
        let methods: Vec<&str> = sent.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(
            methods,
            [
                "textDocument/didOpen",
                "textDocument/didClose",
                "textDocument/didOpen",
                "textDocument/didChange",
                "textDocument/didSave",
                "textDocument/didClose",
            ]
        );
        for message in &sent {
            assert_eq!(
                message["params"]["textDocument"]["uri"], "file:///p/a.ts",
                "{message}"
            );
        }
    }

    #[test]
    fn ids_of_the_editor_the_server_and_the_proxy_never_mix() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        // The server asks the editor something, by an id that looks like the
        // proxy's own.
        let asked = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": "tsover:1", "method": "workspace/configuration", "params": { "items": [] } }),
        )
        .client
        .remove(0);
        let own = state.own_request("workspace/inlayHint/refresh");
        assert_ne!(asked["id"], own["id"]);
        let answer = json!({ "jsonrpc": "2.0", "id": asked["id"], "result": [] });
        assert_eq!(
            from_client(&mut state, answer).server,
            [json!({ "jsonrpc": "2.0", "id": "tsover:1", "result": [] })]
        );
        let answer = json!({ "jsonrpc": "2.0", "id": own["id"], "result": null });
        assert_eq!(from_client(&mut state, answer), Routed::default());

        // Editor ids that look like the proxy's, or like each other, reach the
        // server as distinct ids and come back as they were.
        let hover = |id: Value| {
            request(
                id,
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": "file:///p/a.ts" }, "position": position_json(at(2, 0)),
                }),
            )
        };
        let ids = [json!(own["id"]), json!("1"), json!(1)];
        let server_ids: Vec<Value> = ids
            .iter()
            .map(|id| ask(&mut state, hover(id.clone())))
            .collect();
        let distinct: HashSet<String> = server_ids.iter().map(Value::to_string).collect();
        assert_eq!(distinct.len(), 3, "{server_ids:?}");
        for (id, server_id) in ids.iter().zip(&server_ids).rev() {
            let reply = from_server(
                &mut state,
                json!({ "jsonrpc": "2.0", "id": server_id, "result": null }),
            );
            assert_eq!(
                reply.client,
                [json!({ "jsonrpc": "2.0", "id": id, "result": null })]
            );
        }
        // An answer nobody asked for goes nowhere.
        let stray = json!({ "jsonrpc": "2.0", "id": 99, "result": null });
        assert_eq!(from_server(&mut state, stray.clone()), Routed::default());
        assert_eq!(from_client(&mut state, stray), Routed::default());
    }

    #[test]
    fn cancellations_follow_the_request_to_its_current_id() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        // Signature help inside `a + b` finds the helper first and asks again
        // in front of it, under a new id.
        let first = ask(
            &mut state,
            request(
                json!(5),
                "textDocument/signatureHelp",
                json!({
                    "textDocument": { "uri": "file:///p/a.ts" }, "position": position_json(at(1, 14)),
                }),
            ),
        );
        let again = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": first, "result": {
                "signatures": [{ "label": "__tsover_add<L, R>(lhs: L, rhs: R): R" }], "activeSignature": 0,
            } }),
        );
        assert!(again.client.is_empty());
        let second = again.server[0]["id"].clone();
        assert_ne!(first, second);
        let cancel =
            json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 5 } });
        let sent = from_client(&mut state, cancel.clone()).server;
        assert_eq!(sent[0]["params"]["id"], second);
        // Once answered, there is nothing left to cancel.
        from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": second, "result": null }),
        );
        assert!(from_client(&mut state, cancel).server.is_empty());

        // The server cancels its own request by its own id; the editor knows
        // it by another.
        let asked = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "workspace/configuration", "params": { "items": [] } }),
        )
        .client
        .remove(0);
        let cancel = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 3 } }),
        )
        .client
        .remove(0);
        assert_eq!(cancel["params"]["id"], asked["id"]);
    }

    #[test]
    fn signature_help_is_not_asked_again_about_a_changed_document() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let first = ask(
            &mut state,
            request(
                json!(5),
                "textDocument/signatureHelp",
                json!({
                    "textDocument": { "uri": "file:///p/a.ts" }, "position": position_json(at(1, 14)),
                }),
            ),
        );
        from_client(
            &mut state,
            change(
                "file:///p/a.ts",
                2,
                json!([{ "range": range_json(at(0, 0), at(0, 0)), "text": "\n" }]),
            ),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": first, "result": {
                "signatures": [{ "label": "__tsover_add<L, R>(lhs: L, rhs: R): R" }], "activeSignature": 0,
            } }),
        );
        assert!(reply.server.is_empty());
        assert_eq!(reply.client[0]["id"], 5);
        assert_eq!(reply.client[0]["error"]["code"], CONTENT_MODIFIED);
    }

    #[test]
    fn answers_are_mapped_against_the_text_they_were_asked_about() {
        let source = "'use tsover';\nlet a = 1, b = 2;\nconst n = a + b; let tail = b;";
        let mut state = state_with("file:///p/a.ts", source);
        let document = state
            .document(&document_key("file:///p/a.ts"))
            .unwrap()
            .clone();
        let id = ask(
            &mut state,
            request(
                json!(1),
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": "file:///p/a.ts" }, "position": position_json(at(1, 11)), "newName": "p",
                }),
            ),
        );
        // The editor turns the rewrite off before the answer arrives.
        from_client(
            &mut state,
            change(
                "file:///p/a.ts",
                2,
                json!([{ "range": range_json(at(0, 0), at(0, 13)), "text": "'use strict';" }]),
            ),
        );
        let text = document.server_text();
        let edits: Vec<Value> = text
            .match_indices("b")
            .filter(|(at, _)| !text.as_bytes()[at + 1].is_ascii_alphanumeric())
            .map(|(at, _)| {
                json!({
                    "range": range_json(document.server_position(at as u32), document.server_position(at as u32 + 1)),
                    "newText": "p",
                })
            })
            .collect();
        // The second view of `b` is one more, which is no edit of the user's text.
        assert_eq!(edits.len(), 4);
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "changes": { "file:///p/a.ts": edits } } }),
        )
        .client
        .remove(0);
        assert_eq!(
            apply_rename(source, &reply),
            "'use tsover';\nlet a = 1, p = 2;\nconst n = a + p; let tail = p;"
        );

        // References too: every answer is about the text it was asked of.
        let mut state = state_with("file:///p/a.ts", source);
        let b = text.find("b , a satisfies").unwrap() as u32;
        let id = ask(
            &mut state,
            request(
                json!(2),
                "textDocument/references",
                json!({
                    "textDocument": { "uri": "file:///p/a.ts" }, "position": position_json(at(2, 14)),
                    "context": { "includeDeclaration": false },
                }),
            ),
        );
        from_client(
            &mut state,
            change(
                "file:///p/a.ts",
                2,
                json!([{ "range": range_json(at(0, 0), at(0, 13)), "text": "'use strict';" }]),
            ),
        );
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": [{
                "uri": "file:///p/a.ts",
                "range": range_json(document.server_position(b), document.server_position(b + 1)),
            }] }),
        )
        .client
        .remove(0);
        assert_eq!(
            reply["result"][0]["range"],
            range_json(at(2, 14), at(2, 15))
        );
    }

    #[test]
    fn an_insertion_after_a_rewritten_expression_keeps_its_meaning() {
        let source = "'use tsover';\nconst x = a + b;";
        let mut state = state_with("file:///p/a.ts", source);
        let document = state.document(&document_key("file:///p/a.ts")).unwrap();
        let end = document.server_text().rfind(';').unwrap() as u32;
        let edit = json!({
            "range": range_json(document.server_position(end), document.server_position(end)),
            "newText": ".x",
        });
        let routed = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": "s1", "method": "workspace/applyEdit", "params": {
                "edit": { "changes": { "file:///p/a.ts": [edit] } },
            } }),
        );
        let edits = &routed.client[0]["params"]["edit"]["changes"]["file:///p/a.ts"];
        assert_eq!(
            apply_lsp(source, edits),
            "'use tsover';\nconst x = (a + b).x;"
        );
    }

    #[test]
    fn a_change_whose_position_says_more_is_still_incremental() {
        let mut state = state_with("file:///p/a.ts", SOURCE);
        let mut range = range_json(at(1, 12), at(1, 13));
        range["start"]["extra"] = json!(true);
        from_client(
            &mut state,
            change(
                "file:///p/a.ts",
                2,
                json!([{ "range": range, "text": "*" }]),
            ),
        );
        assert_eq!(
            state
                .document(&document_key("file:///p/a.ts"))
                .unwrap()
                .text,
            SOURCE.replace('+', "*")
        );

        // A change that cannot be understood stops the batch; the rest of it
        // would be relative to text nobody knows.
        let sent = from_client(
            &mut state,
            change(
                "file:///p/a.ts",
                3,
                json!([
                    { "range": range_json(at(2, 0), at(2, 0)), "text": "// one\n" },
                    { "range": "nonsense", "text": "x" },
                    { "range": range_json(at(0, 0), at(0, 0)), "text": "// three\n" },
                ]),
            ),
        )
        .server;
        let document = state.document(&document_key("file:///p/a.ts")).unwrap();
        assert_eq!(
            document.text,
            SOURCE.replace('+', "*").replace("c.x", "// one\nc.x")
        );
        assert_eq!(document.version, 3);
        assert_eq!(
            sent[0]["params"]["contentChanges"][0]["text"],
            document.server_text()
        );
    }

    #[test]
    fn diagnostic_result_ids_hold_only_while_the_mapping_does() {
        let source = "'use tsover';\n1 ** 2; missing;";
        let mut state = state_with("file:///p/a.ts", source);
        let pull = |id: i64, previous: Option<&Value>| {
            let mut params = json!({ "textDocument": { "uri": "file:///p/a.ts" } });
            if let Some(previous) = previous {
                params["previousResultId"] = previous.clone();
            }
            request(json!(id), "textDocument/diagnostic", params)
        };
        let id = ask(&mut state, pull(1, None));
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "kind": "full", "resultId": "36", "items": [] } }),
        )
        .client
        .remove(0);
        let result_id = reply["result"]["resultId"].clone();
        assert_ne!(result_id, "36");

        // Nothing changed: the server hears its own id back.
        let sent = from_client(&mut state, pull(2, Some(&result_id))).server;
        assert_eq!(sent[0]["params"]["previousResultId"], "36");

        // `**` becomes `+`: the server's text has the same length, but the
        // mapping is not the same, so the server must report in full.
        from_client(
            &mut state,
            change(
                "file:///p/a.ts",
                2,
                json!([{ "range": range_json(at(1, 2), at(1, 4)), "text": "+" }]),
            ),
        );
        let sent = from_client(&mut state, pull(3, Some(&result_id))).server;
        assert!(
            sent[0]["params"].get("previousResultId").is_none(),
            "{}",
            sent[0]
        );
        let sent = from_client(
            &mut state,
            request(
                json!(4),
                "workspace/diagnostic",
                json!({ "previousResultIds": [
                { "uri": "file:///p/a.ts", "value": result_id },
            ] }),
            ),
        )
        .server;
        assert_eq!(sent[0]["params"]["previousResultIds"], json!([]));
    }

    #[test]
    fn diagnostic_result_ids_hold_only_while_every_mapping_they_used_does() {
        let mut state = state_with("file:///p/a.ts", "export {};\n");
        from_client(
            &mut state,
            open("file:///p/b.ts", "'use tsover';\n1 ** 2; missing;"),
        );
        let pull = |id: i64, previous: Option<&Value>| {
            let mut params = json!({ "textDocument": { "uri": "file:///p/a.ts" } });
            if let Some(previous) = previous {
                params["previousResultId"] = previous.clone();
            }
            request(json!(id), "textDocument/diagnostic", params)
        };
        let previous_of = |sent: &[Value]| sent[0]["params"].get("previousResultId").cloned();
        let id = ask(&mut state, pull(1, None));
        let related = json!([{
            "location": { "uri": "file:///p/b.ts", "range": range_json(at(1, 36), at(1, 43)) },
            "message": "here",
        }]);
        let reply = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": id, "result": { "kind": "full", "resultId": "36", "items": [{
                "range": range_json(at(0, 0), at(0, 1)), "message": "m", "relatedInformation": related,
            }] } }),
        )
        .client
        .remove(0);
        let result_id = reply["result"]["resultId"].clone();
        let sent = from_client(&mut state, pull(2, Some(&result_id))).server;
        assert_eq!(previous_of(&sent), Some(json!("36")));

        // An id given by another session, which numbered its states alike.
        let text = result_id.as_str().unwrap();
        let (server, stamp) = text.rsplit_once(RESULT_ID_SEPARATOR).unwrap();
        let (_, rest) = stamp.split_once('.').unwrap();
        let other = format!(
            "{server}{RESULT_ID_SEPARATOR}{}.{rest}",
            session_number() ^ 1
        );
        let sent = from_client(&mut state, pull(3, Some(&json!(other)))).server;
        assert_eq!(previous_of(&sent), None);

        // The document the related information points into changes.
        from_client(
            &mut state,
            change(
                "file:///p/b.ts",
                2,
                json!([{ "range": range_json(at(1, 2), at(1, 4)), "text": "+" }]),
            ),
        );
        let sent = from_client(&mut state, pull(4, Some(&result_id))).server;
        assert_eq!(previous_of(&sent), None);
    }

    #[test]
    fn a_folder_taken_out_keeps_the_shadows_the_workspace_still_imports() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/lsp-unit/folders");
        let (kept, removed) = (root.join("kept"), root.join("removed"));
        for directory in [&kept, &removed] {
            fs::create_dir_all(directory).unwrap();
        }
        let scoped = "'use tsover';\nlet a = 1;\nexport const x = a + a;\n";
        let importing = scoped.replace("let a", "import './deeper';\nlet a");
        fs::write(removed.join("imported.ts"), importing).unwrap();
        fs::write(removed.join("deeper.ts"), scoped).unwrap();
        fs::write(removed.join("alone.ts"), scoped).unwrap();
        let user = kept.join("use.ts");
        let text = "import { x } from '../removed/imported';\nx;\n";
        fs::write(&user, text).unwrap();

        let mut state = State {
            roots: vec![kept.clone(), removed.clone()],
            ..State::default()
        };
        from_client(&mut state, open(&path_to_uri(&user), text));
        let mut messages = Vec::new();
        for name in ["imported.ts", "deeper.ts", "alone.ts"] {
            refresh_shadow(&mut state, &path_to_uri(&removed.join(name)), &mut messages);
            let key = document_key(&path_to_uri(&removed.join(name)));
            assert!(state.document(&key).is_some(), "{name}");
        }
        let routed = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "method": "workspace/didChangeWorkspaceFolders", "params": {
                "event": { "added": [], "removed": [{ "uri": path_to_uri(&removed), "name": "removed" }] },
            } }),
        );
        let closed: Vec<&str> = routed
            .server
            .iter()
            .filter(|message| message["method"] == "textDocument/didClose")
            .filter_map(|message| message.pointer("/params/textDocument/uri")?.as_str())
            .collect();
        assert_eq!(closed, [path_to_uri(&removed.join("alone.ts"))]);
        for name in ["imported.ts", "deeper.ts"] {
            let key = document_key(&path_to_uri(&removed.join(name)));
            assert!(state.document(&key).is_some(), "{name}");
        }
    }

    #[test]
    fn the_same_text_again_keeps_the_state_of_the_document() {
        let uri = "file:///p/a.ts";
        let mut state = state_with(uri, SOURCE);
        let before = state.document(&document_key(uri)).unwrap().generation;
        from_client(&mut state, change(uri, 2, json!([{ "text": SOURCE }])));
        let document = state.document(&document_key(uri)).unwrap();
        assert_eq!(document.generation, before);
        assert_eq!(document.version, 2);
        from_client(
            &mut state,
            change(uri, 3, json!([{ "text": format!("{SOURCE} ") }])),
        );
        assert_ne!(
            state.document(&document_key(uri)).unwrap().generation,
            before
        );
    }

    #[test]
    fn a_report_pushed_for_an_older_version_is_not_mapped_with_the_newer_one() {
        let uri = "file:///p/a.ts";
        let mut state = state_with(uri, "'use tsover';\na + b; missing;");
        from_client(
            &mut state,
            change(uri, 2, json!([{ "text": "'use strict';\na + b; fixed;" }])),
        );
        let push = |version: i64| {
            json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
                "uri": uri, "version": version,
                "diagnostics": [{ "range": range_json(at(1, 7), at(1, 12)), "message": "m" }],
            } })
        };
        let routed = from_server(&mut state, push(1));
        assert!(routed.client.is_empty(), "{:?}", routed.client);
        let routed = from_server(&mut state, push(2));
        assert_eq!(
            routed.client[0]["params"]["diagnostics"][0]["range"],
            range_json(at(1, 7), at(1, 12))
        );
    }

    #[test]
    fn an_unchanged_report_keeps_what_the_editor_has_tied_to_the_same_mappings() {
        let mut state = state_with("file:///p/a.ts", "export {};\n");
        from_client(
            &mut state,
            open("file:///p/b.ts", "'use tsover';\naa ** bb; missing;"),
        );
        let pull = |id: i64, previous: Option<&Value>| {
            let mut params = json!({ "textDocument": { "uri": "file:///p/a.ts" } });
            if let Some(previous) = previous {
                params["previousResultId"] = previous.clone();
            }
            request(json!(id), "textDocument/diagnostic", params)
        };
        let answer = |state: &mut State, request: Value, result: Value| {
            let id = ask(state, request);
            let reply = from_server(
                state,
                json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            )
            .client
            .remove(0);
            reply["result"]["resultId"].clone()
        };
        let b = state.document(&document_key("file:///p/b.ts")).unwrap();
        let missing = b.server_text().find("missing").unwrap() as u32;
        let range = range_json(b.server_position(missing), b.server_position(missing + 7));
        let related = json!([{
            "location": { "uri": "file:///p/b.ts", "range": range },
            "message": "here",
        }]);
        let first = answer(
            &mut state,
            pull(1, None),
            json!({ "kind": "full", "resultId": "36", "items": [{
                "range": range_json(at(0, 0), at(0, 1)), "message": "m", "relatedInformation": related,
            }] }),
        );
        let second = answer(
            &mut state,
            pull(2, Some(&first)),
            json!({ "kind": "unchanged", "resultId": "36" }),
        );
        // The document the related information points into changes: the
        // ranges the editor kept no longer fit, whichever id it sends.
        from_client(
            &mut state,
            change(
                "file:///p/b.ts",
                2,
                json!([{ "range": range_json(at(1, 3), at(1, 5)), "text": "+" }]),
            ),
        );
        let sent = from_client(&mut state, pull(3, Some(&second))).server;
        assert_eq!(sent[0]["params"].get("previousResultId"), None);
    }

    #[test]
    fn the_scratch_project_registers_nothing_with_the_editor() {
        let mut state = State {
            scratch: Scratch::Ready {
                directory: PathBuf::from("/tmp/tsover-lsp-1-abc"),
                name: "tsover-lsp-1-abc".to_string(),
                files: Vec::new(),
                key: "/tmp/tsover-lsp-1-abc/".to_string(),
                version: 0,
            },
            ..State::default()
        };
        let register = |id: &str, watchers: Value| {
            json!({ "jsonrpc": "2.0", "id": id, "method": "client/registerCapability", "params": {
                "registrations": [{ "id": "w1", "method": "workspace/didChangeWatchedFiles",
                    "registerOptions": { "watchers": watchers } }],
            } })
        };
        // Only the scratch project's watcher: the editor never hears of it.
        let routed = from_server(
            &mut state,
            register(
                "s1",
                json!([{ "globPattern": "/tmp/tsover-lsp-1-abc/**/*.ts" }]),
            ),
        );
        assert!(routed.client.is_empty());
        assert_eq!(routed.server, [null_result(&json!("s1"))]);
        let routed = from_server(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": "s2", "method": "client/unregisterCapability", "params": {
                "unregisterations": [{ "id": "w1", "method": "workspace/didChangeWatchedFiles" }],
            } }),
        );
        assert!(routed.client.is_empty());
        assert_eq!(routed.server, [null_result(&json!("s2"))]);

        // Named after the scratch project, watching far more than it.
        let mut named = register("s4", json!([{ "globPattern": "/tmp/**/*" }]));
        named["params"]["registrations"][0]["id"] =
            json!("program files for /tmp/tsover-lsp-1-abc/tsconfig.json watcher 32.1");
        let routed = from_server(&mut state, named);
        assert!(routed.client.is_empty(), "{:?}", routed.client);
        assert_eq!(routed.server, [null_result(&json!("s4"))]);

        // Mixed in with the workspace's: the editor gets the workspace's.
        let routed = from_server(
            &mut state,
            register(
                "s3",
                json!([{ "globPattern": "/tmp/tsover-lsp-1-abc/**/*.ts" }, { "globPattern": "/p/**/*.ts" }]),
            ),
        );
        assert!(routed.server.is_empty());
        assert_eq!(
            routed.client[0]["params"]["registrations"][0]["registerOptions"]["watchers"],
            json!([{ "globPattern": "/p/**/*.ts" }])
        );
    }

    #[test]
    fn inside_an_operator_token_the_server_is_asked_about_nothing() {
        for (source, line) in [
            ("'use tsover';\nlet a = 1, b=2;\na+=b;", "a+=b;"),
            ("'use tsover';\nlet a = 1, b=2;\nconst c = a**b;", "a**b"),
        ] {
            let mut state = state_with("file:///p/a.ts", source);
            let document = state
                .document(&document_key("file:///p/a.ts"))
                .unwrap()
                .clone();
            let token = source.rfind(line).unwrap() as u32 + 1;
            let inside = document.position(token + 1);
            let sent = from_client(
                &mut state,
                request(json!(1), "textDocument/references", json!({
                    "textDocument": { "uri": "file:///p/a.ts" }, "position": position_json(inside),
                    "context": { "includeDeclaration": true },
                })),
            )
            .server;
            let position = as_position(&sent[0]["params"]["position"]).unwrap();
            let offset = document.server_offset(position) as usize;
            // The argument list of the result read: empty, or a number.
            let around = &document.server_text()[offset - 1..=offset];
            assert!(around == "()" || around == "(1", "{source}: {around}");

            // Selection ranges there start with the token.
            let id = ask(
                &mut state,
                request(
                    json!(2),
                    "textDocument/selectionRange",
                    json!({
                        "textDocument": { "uri": "file:///p/a.ts" }, "positions": [position_json(inside)],
                    }),
                ),
            );
            // The server knows of nothing smaller than the statement there.
            let text = document.server_text();
            let statement = text.rfind('\n').unwrap() as u32 + 1;
            let statement_end = text.rfind(';').unwrap() as u32 + 1;
            let reply = from_server(
                &mut state,
                json!({ "jsonrpc": "2.0", "id": id, "result": [{
                    "range": range_json(document.server_position(statement), document.server_position(statement_end)),
                }] }),
            )
            .client
            .remove(0);
            assert_eq!(
                reply["result"][0]["range"],
                range_json(document.position(token), document.position(token + 2)),
                "{source}"
            );
            let line_end = source.len() as u32;
            assert_eq!(
                reply["result"][0]["parent"]["range"],
                range_json(
                    document.position(source.rfind('\n').unwrap() as u32 + 1),
                    document.position(line_end)
                ),
                "{reply}"
            );
        }
    }

    #[test]
    fn renames_reach_every_kind_of_assignment() {
        assert_eq!(
            renamed(
                "'use tsover';\nlet x = 1, y = 2;\nx = x + y; x += y;",
                "x",
                "z"
            )
            .unwrap(),
            "'use tsover';\nlet z = 1, y = 2;\nz = z + y; z += y;"
        );
        assert_eq!(
            renamed(
                "'use tsover';\nlet x = 1;\nconst y = x satisfies unknown;\nx *= x satisfies unknown;",
                "x",
                "z"
            )
            .unwrap(),
            "'use tsover';\nlet z = 1;\nconst y = z satisfies unknown;\nz *= z satisfies unknown;"
        );
        // A name that merely starts like the scaffolding is the user's own.
        assert_eq!(
            renamed(SOURCE, "c", "__tsover_test").unwrap(),
            SOURCE
                .replace("c ", "__tsover_test ")
                .replace("c.x", "__tsover_test.x")
        );
        assert_eq!(
            renamed("let c = 1;\nc++;", "c", "__tsover_test").unwrap(),
            "let __tsover_test = 1;\n__tsover_test++;"
        );
        // So is a helper's own name, when the user chooses it: the rewrite
        // then calls the helpers through `globalThis`.
        assert_eq!(
            renamed(SOURCE, "c", "__tsover_add").unwrap(),
            SOURCE
                .replace("c ", "__tsover_add ")
                .replace("c.x", "__tsover_add.x")
        );
        assert_eq!(
            renamed("let c = 1;\nc++;", "c", "__tsover_add").unwrap(),
            "let __tsover_add = 1;\n__tsover_add++;"
        );
    }

    #[test]
    fn malformed_editor_messages_are_survived() {
        let mut state = State::default();
        let sent = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": [] }),
        );
        assert_eq!(sent.server[0]["params"], json!([]));
        from_client(
            &mut state,
            request(
                json!(2),
                "initialize",
                json!({ "rootUri": "file:///foo%😀", "workspaceFolders": [
                { "uri": "file:///foo%F0%9F", "name": "x" }, { "uri": 7 }, "nonsense",
            ] }),
            ),
        );
        let reply = from_client(
            &mut state,
            json!({ "jsonrpc": "2.0", "id": 3, "method": 4 }),
        );
        assert_eq!(reply.client[0]["error"]["code"], INVALID_REQUEST);
        assert!(reply.server.is_empty());
    }

    #[test]
    fn unc_uris_keep_their_server() {
        assert_eq!(
            uri_to_path("file://server/share/a.ts").as_deref(),
            Some("//server/share/a.ts")
        );
        assert_eq!(
            uri_to_path("file://localhost/a/b.ts").as_deref(),
            Some("/a/b.ts")
        );
        assert_eq!(
            path_to_uri(Path::new("//server/share/a b.ts")),
            "file://server/share/a%20b.ts"
        );
        assert_eq!(uri_to_path("file:///%F0%9F").as_deref(), Some("/\u{fffd}"));
    }

    /// A random JSON value, biased towards the shapes LSP messages have.
    fn random_value(rng: &mut crate::rpc::fuzz::Rng, depth: u32) -> Value {
        const KEYS: &[&str] = &[
            "uri",
            "range",
            "start",
            "end",
            "line",
            "character",
            "position",
            "positions",
            "text",
            "textDocument",
            "contentChanges",
            "id",
            "items",
            "result",
            "changes",
            "documentChanges",
            "edits",
            "newText",
            "registrations",
            "watchers",
            "registerOptions",
            "parent",
            "kind",
            "resultId",
            "previousResultId",
            "previousResultIds",
            "value",
            "token",
            "edit",
            "context",
            "diagnostics",
            "rootUri",
            "workspaceFolders",
            "capabilities",
            "signatures",
            "activeSignature",
            "label",
            "contents",
            "location",
            "targetUri",
            "data",
            "files",
            "oldUri",
            "newUri",
            "partialResultToken",
            "version",
            "languageId",
        ];
        const STRINGS: &[&str] = &[
            "file:///p/a.ts",
            "file:///p/a%2Ets",
            "file:///%F0",
            "file://server/x.ts",
            "tsover:1",
            "a + b",
            "'use tsover';\nx += é;",
            "😀",
            "",
            "full",
            "unchanged",
            "36~tsover~1",
            "__tsover_add(lhs: L, rhs: R)",
            "/tmp/tsover-lsp-1-abc/**",
        ];
        let leaf = |rng: &mut crate::rpc::fuzz::Rng| match rng.below(7) {
            0 => Value::Null,
            1 => json!(rng.below(2) == 0),
            2 => json!(rng.below(6)),
            3 => json!(rng.next() as i64),
            4 => json!(-1.5),
            _ => json!(STRINGS[rng.below(STRINGS.len())]),
        };
        if depth == 0 {
            return leaf(rng);
        }
        match rng.below(6) {
            0 | 1 => leaf(rng),
            2 => Value::Array(
                (0..rng.below(4))
                    .map(|_| random_value(rng, depth - 1))
                    .collect(),
            ),
            3 => json!({
                "start": { "line": rng.below(4), "character": rng.below(40) },
                "end": { "line": rng.below(4), "character": rng.below(40) },
            }),
            _ => Value::Object(
                (0..rng.below(5))
                    .map(|_| {
                        (
                            KEYS[rng.below(KEYS.len())].to_string(),
                            random_value(rng, depth - 1),
                        )
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn routing_survives_arbitrary_messages() {
        const METHODS: &[&str] = &[
            "initialize",
            "textDocument/didOpen",
            "textDocument/didChange",
            "textDocument/didClose",
            "textDocument/didSave",
            "textDocument/hover",
            "textDocument/rename",
            "textDocument/references",
            "textDocument/definition",
            "textDocument/selectionRange",
            "textDocument/signatureHelp",
            "textDocument/completion",
            "textDocument/codeAction",
            "textDocument/diagnostic",
            "workspace/diagnostic",
            "textDocument/foldingRange",
            "textDocument/semanticTokens/full",
            "textDocument/inlayHint",
            "codeLens/resolve",
            "textDocument/documentSymbol",
            "workspace/symbol",
            "$/cancelRequest",
            "$/progress",
            "workspace/applyEdit",
            "client/registerCapability",
            "client/unregisterCapability",
            "textDocument/publishDiagnostics",
            "window/logMessage",
            "workspace/didRenameFiles",
            "workspace/didChangeWatchedFiles",
            "completionItem/resolve",
            "callHierarchy/incomingCalls",
        ];
        let rewritten = "'use tsover';\nlet x = 1, é = 2;\nx += é; const y = x ** 2 + -x;\n";
        for seed in 0..3000 {
            let mut rng = crate::rpc::fuzz::Rng::new(seed);
            let mut state = state_with("file:///p/a.ts", rewritten);
            let mut ids = Vec::new();
            for _ in 0..12 {
                let mut message = json!({ "jsonrpc": "2.0" });
                if rng.below(4) != 0 {
                    message["method"] = json!(METHODS[rng.below(METHODS.len())]);
                }
                if rng.below(3) != 0 {
                    message["id"] = match ids.get(rng.below(ids.len() + 1)) {
                        Some(id) if rng.below(2) == 0 => Value::clone(id),
                        _ => random_value(&mut rng, 0),
                    };
                }
                let mut params = random_value(&mut rng, 4);
                if params.is_object() && rng.below(2) == 0 {
                    params["textDocument"] = json!({ "uri": "file:///p/a.ts" });
                }
                message["params"] = params;
                if rng.below(3) == 0 {
                    message["result"] = random_value(&mut rng, 5);
                }
                let routed = if rng.below(2) == 0 {
                    from_client(&mut state, message)
                } else {
                    from_server(&mut state, message)
                };
                ids.extend(
                    routed
                        .server
                        .iter()
                        .chain(&routed.client)
                        .filter_map(|m| m.get("id").cloned()),
                );
            }
        }
    }

    // --- Sessions ------------------------------------------------------------

    /// A server process that exits when told to, or when killed.
    #[derive(Default)]
    struct FakeProcess {
        exited: AtomicBool,
        killed: AtomicBool,
        /// The server's end of its input, which a kill closes.
        input: Mutex<Option<io::PipeReader>>,
    }

    impl ServerProcess for FakeProcess {
        fn try_wait(&self) -> Option<i32> {
            self.exited.load(Ordering::SeqCst).then_some(0)
        }
        fn kill(&self) -> i32 {
            self.killed.store(true, Ordering::SeqCst);
            lock(&self.input).take();
            9
        }
    }

    struct Pipes {
        server_input: io::PipeReader,
        server_output: io::PipeWriter,
        client_input: io::PipeWriter,
        client_output: io::PipeReader,
    }

    /// Runs `serve` on a thread. Its exit code arrives on the receiver.
    fn start_session(process: Arc<FakeProcess>) -> (Pipes, mpsc::Receiver<i32>) {
        let (server_input, to_server) = io::pipe().unwrap();
        let (from_server, server_output) = io::pipe().unwrap();
        let (from_client, client_input) = io::pipe().unwrap();
        let (client_output, to_client) = io::pipe().unwrap();
        let (done, code) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(serve(
                Box::new(to_server),
                Box::new(from_server),
                process,
                Box::new(from_client),
                Box::new(to_client),
            ));
        });
        let pipes = Pipes {
            server_input,
            server_output,
            client_input,
            client_output,
        };
        (pipes, code)
    }

    fn deep_selection(depth: usize) -> Value {
        let mut link = Value::Null;
        for level in 0..depth {
            let mut next = json!({ "range": range_json(at(0, 0), at(0, (depth - level) as u32)) });
            if !link.is_null() {
                next["parent"] = link;
            }
            link = next;
        }
        link
    }

    fn selection_depth(mut link: &Value) -> usize {
        let mut depth = 0;
        while link.is_object() {
            depth += 1;
            link = &link["parent"];
        }
        depth
    }

    #[test]
    fn a_server_that_stops_reading_cannot_hold_up_the_end() {
        let process = Arc::new(FakeProcess::default());
        let (pipes, code) = start_session(Arc::clone(&process));
        let Pipes {
            server_input,
            server_output,
            mut client_input,
            client_output,
        } = pipes;
        // The server never reads; only a kill closes its input.
        *lock(&process.input) = Some(server_input);
        let drain = thread::spawn(move || io::copy(&mut { client_output }, &mut io::sink()));
        let text = "x".repeat(1 << 20);
        let open = open("file:///p/big.ts", &text);
        crate::rpc::write_message(&mut client_input, &open).unwrap();
        drop(client_input);
        let closed = Instant::now();
        let code = code
            .recv_timeout(EXIT_GRACE + Duration::from_secs(5))
            .expect("the session ends although the server never reads");
        let took = closed.elapsed();
        assert!(took >= EXIT_GRACE - Duration::from_millis(100), "{took:?}");
        assert!(process.killed.load(Ordering::SeqCst));
        assert_eq!(code, 9);
        drop(server_output);
        let _ = drain.join();
    }

    #[test]
    fn bad_and_deep_messages_leave_the_session_running() {
        let process = Arc::new(FakeProcess::default());
        let (pipes, code) = start_session(Arc::clone(&process));
        let Pipes {
            server_input,
            server_output,
            mut client_input,
            client_output,
        } = pipes;
        // A server that answers selection ranges with a deep chain, anything
        // else with null, and exits when told to.
        let server = {
            let process = Arc::clone(&process);
            spawn_handler("fake-server", move || {
                let mut input = BufReader::new(server_input);
                let mut output = server_output;
                while let Ok(Some(message)) = crate::rpc::read_message(&mut input) {
                    let method = message["method"].as_str().unwrap_or_default().to_string();
                    if method == "exit" {
                        break;
                    }
                    let Some(id) = message.get("id").filter(|_| !method.is_empty()) else {
                        continue;
                    };
                    let result = if method == "textDocument/selectionRange" {
                        json!([deep_selection(3000)])
                    } else {
                        Value::Null
                    };
                    let answer = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    crate::rpc::write_message(&mut output, &answer).unwrap();
                }
                process.exited.store(true, Ordering::SeqCst);
            })
        };
        let (sender, answers) = mpsc::channel();
        let reader = spawn_handler("fake-editor", move || {
            let mut output = BufReader::new(client_output);
            while let Ok(Some(message)) = crate::rpc::read_message(&mut output) {
                let _ = sender.send(message);
            }
        });
        let next = || {
            answers
                .recv_timeout(Duration::from_secs(10))
                .expect("an answer")
        };
        let mut send = |bytes: &[u8]| {
            client_input.write_all(bytes).unwrap();
            client_input.flush().unwrap();
        };
        let frame =
            |body: &str| format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes();

        send(&frame("{"));
        let answer = next();
        assert_eq!(answer["id"], Value::Null);
        assert_eq!(answer["error"]["code"], PARSE_ERROR);

        // Deeper than any message may be: refused, by id.
        let too_deep = format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"x","params":{}0{}}}"#,
            "[".repeat(crate::rpc::MAX_DEPTH + 10),
            "]".repeat(crate::rpc::MAX_DEPTH + 10)
        );
        send(&frame(&too_deep));
        let answer = next();
        assert_eq!(answer["id"], 7);
        assert_eq!(answer["error"]["code"], PARSE_ERROR);

        // Deep, but not too deep: passed on and answered.
        let deep = format!(
            r#"{{"jsonrpc":"2.0","id":8,"method":"custom/deep","params":{{"x":{}0{}}}}}"#,
            "[".repeat(4000),
            "]".repeat(4000)
        );
        send(&frame(&deep));
        let answer = next();
        assert_eq!(answer, json!({ "jsonrpc": "2.0", "id": 8, "result": null }));

        // A deep answer from the server comes through whole.
        let request = json!({ "jsonrpc": "2.0", "id": 9, "method": "textDocument/selectionRange", "params": {
            "textDocument": { "uri": "file:///p/none.ts" }, "positions": [position_json(at(0, 0))],
        } });
        send(&frame(&request.to_string()));
        let answer = next();
        assert_eq!(answer["id"], 9);
        assert_eq!(selection_depth(&answer["result"][0]), 3000);

        send(&frame(r#"{"jsonrpc":"2.0","method":"exit"}"#));
        let code = code
            .recv_timeout(Duration::from_secs(10))
            .expect("the session ends");
        assert_eq!(code, 0);
        assert!(!process.killed.load(Ordering::SeqCst));
        drop(client_input);
        server.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn documents_the_editor_opens_are_probed_when_asked_and_shadows_never() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/lsp-unit/probes");
        fs::create_dir_all(&root).unwrap();
        // The package's own `node_modules` has `tsover-runtime`.
        assert!(runtime_resolves(&root.join("x.ts").to_string_lossy()));
        assert!(!runtime_resolves("/tsover-nowhere/x.ts"));

        let text = "declare const v: unknown;\nexport const c = v + 1;\n";
        let uri = path_to_uri(&root.join("open.ts"));
        let key = document_key(&uri);
        let probed = |state: &State| {
            state.document(&key).is_some_and(|document| {
                document
                    .transformed
                    .as_ref()
                    .is_some_and(|output| output.rewrites.iter().any(|rewrite| rewrite.outside))
            })
        };
        let mut state = State {
            scratch: Scratch::Failed,
            probes: true,
            ..State::default()
        };
        from_client(&mut state, open(&uri, text));
        assert!(probed(&state));
        assert!(!probed(&state_with(&uri, text)));
        // While the text does not parse, the probes are carried along.
        let unfinished = json!([{ "range": range_json(Position { line: 2, character: 0 }, Position { line: 2, character: 0 }), "text": "const d = (" }]);
        from_client(&mut state, change(&uri, 2, unfinished));
        assert!(probed(&state));

        // A file only the proxy opens is checked as it is everywhere else.
        let shadow = root.join("shadow.ts");
        fs::write(&shadow, "export function f(a: number) { 'use tsover'; return a * 2; }\nexport const c = f(1) + 1;\n").unwrap();
        let mut messages = Vec::new();
        refresh_shadow(&mut state, &path_to_uri(&shadow), &mut messages);
        let document = state
            .document(&document_key(&path_to_uri(&shadow)))
            .unwrap();
        let rewrites = &document.transformed.as_ref().unwrap().rewrites;
        assert_eq!(rewrites.len(), 1);
        assert!(!rewrites[0].outside);
    }
}
