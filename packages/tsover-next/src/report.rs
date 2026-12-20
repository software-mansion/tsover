//! Diagnostics as the command line prints them: converting the compiler's
//! answers back into the user's coordinates, and formatting them, status lines
//! and summaries the way stock `tsc` does.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, IsTerminal, Write};

use serde_json::Value;

use crate::diagnostics::directives::{self, Checking, Directives};
use crate::diagnostics::{self, FileContext, Severity};
use crate::mapping::Position;
use crate::transform::{self, Mode, Transformed};

/// Reads a source file the way the compiler does: UTF-8, or UTF-16 in either
/// byte order when it starts with a byte order mark. The mark is dropped.
pub fn read_source(path: &str) -> io::Result<String> {
    decode_source(fs::read(path)?)
}

pub fn decode_source(bytes: Vec<u8>) -> io::Result<String> {
    let utf16 = |bytes: &[u8], decode: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| decode([pair[0], pair[1]]))
            .collect();
        String::from_utf16(&units)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    };
    match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => {
            let text = String::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Ok(match text.strip_prefix('\u{feff}') {
                Some(rest) => rest.to_string(),
                None => text,
            })
        }
    }
}

/// Lines as the compiler counts them, for its `(line, character)` positions:
/// `\n`, `\r\n`, `\r`, U+2028 and U+2029 end a line. Columns are UTF-16 code
/// units and offsets UTF-8 byte offsets.
pub struct TsLines {
    /// Where each line starts, and where its text ends (before its terminator).
    lines: Vec<(u32, u32)>,
    len: u32,
}

impl TsLines {
    pub fn new(text: &str) -> Self {
        let mut lines = Vec::new();
        let mut start = 0usize;
        let mut chars = text.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            let end = match ch {
                '\r' => {
                    if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                        chars.next();
                        index + 2
                    } else {
                        index + 1
                    }
                }
                '\n' | '\u{2028}' | '\u{2029}' => index + ch.len_utf8(),
                _ => continue,
            };
            lines.push((start as u32, index as u32));
            start = end;
        }
        lines.push((start as u32, text.len() as u32));
        Self {
            lines,
            len: text.len() as u32,
        }
    }

    /// The text of a line, without its line terminator.
    pub fn line_text<'a>(&self, text: &'a str, line: u32) -> &'a str {
        match self.lines.get(line as usize) {
            Some(&(start, end)) => &text[start as usize..end as usize],
            None => "",
        }
    }

    pub fn position(&self, text: &str, offset: u32) -> Position {
        let offset = offset.min(self.len);
        let line = self
            .lines
            .partition_point(|(start, _)| *start <= offset)
            .saturating_sub(1);
        let (start, end) = self.lines[line];
        let mut end = offset.min(end) as usize;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Position {
            line: line as u32,
            character: text[start as usize..end].encode_utf16().count() as u32,
        }
    }

    pub fn offset(&self, text: &str, position: Position) -> u32 {
        let Some(&(start, end)) = self.lines.get(position.line as usize) else {
            return self.len;
        };
        let mut units = 0;
        for (index, ch) in text[start as usize..end as usize].char_indices() {
            if units >= position.character {
                return start + index as u32;
            }
            units += ch.len_utf16() as u32;
        }
        end
    }
}

/// A source file as read from disk, plus what the compiler was given instead.
pub struct SourceFile {
    pub original: String,
    pub lines: TsLines,
    pub transformed: Option<Transformed>,
    pub virtual_lines: Option<TsLines>,
}

impl SourceFile {
    /// `text` of the file at `path`, with what the compiler is given in
    /// `mode`, which probes operators outside scopes when `outside` says so
    /// ([`transform::Options::outside`]).
    pub fn from_text(text: String, path: &str, mode: Option<Mode>, outside: bool) -> Self {
        let original = text
            .strip_prefix('\u{feff}')
            .map(str::to_string)
            .unwrap_or(text);
        let options = transform::Options {
            outside,
            ..transform::Options::default()
        };
        let transformed =
            mode.and_then(|mode| transform::transform_with(&original, path, mode, &options));
        let virtual_lines = transformed
            .as_ref()
            .map(|output| TsLines::new(&output.text));
        Self {
            lines: TsLines::new(&original),
            original,
            transformed,
            virtual_lines,
        }
    }

    fn load(path: &str, mode: Option<Mode>, outside: bool) -> Option<Self> {
        let text = read_source(path).ok()?;
        Some(Self::from_text(text, path, mode, outside))
    }

    /// Offset in the text the compiler saw.
    fn compiler_offset(&self, position: Position) -> u32 {
        match (&self.transformed, &self.virtual_lines) {
            (Some(output), Some(lines)) => lines.offset(&output.text, position),
            _ => self.lines.offset(&self.original, position),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub file: String,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub location: Option<Location>,
    pub severity: Severity,
    /// Printed code prefix: `TS` for the compiler's own diagnostics.
    pub code: i64,
    pub message: String,
    /// Elaboration lines with their nesting depth.
    pub chain: Vec<(usize, String)>,
    pub related: Vec<Diagnostic>,
}

impl Diagnostic {
    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    /// Whether it fails a compilation: an error, or one of the fork's
    /// warnings about operators outside scopes, which fail it like errors
    /// do (`noEmitOnError` and the exit status) though they are not counted
    /// with them.
    pub fn fails(&self) -> bool {
        self.is_error()
            || [
                diagnostics::WARNING_OUT_OF_SCOPE,
                diagnostics::WARNING_EXPLICITLY_DISABLED,
            ]
            .contains(&self.code)
    }
}

/// The files diagnostics point into, read once and rewritten the way the
/// checked program saw them.
pub struct Files {
    pub lib_dir: String,
    pub disabled: bool,
    /// Whether the checker is given probes of the operators outside scopes
    /// ([`Files::probe_outside`]).
    pub outside: bool,
    /// Each file read, by its name and whether it was read with probes.
    cache: HashMap<(String, bool), Option<SourceFile>>,
    /// Sources whose text was already found to mention no scope.
    pub without_scopes: HashSet<String>,
    /// Sources whose text was already found to mention a scope.
    pub with_scopes: HashSet<String>,
    /// Why the runtime helpers of a source cannot be bound, for sources
    /// whose checked text carries [`BINDING_MARKER`].
    pub binding_errors: HashMap<String, String>,
}

/// A name the checked text of a source whose helpers cannot be bound refers
/// to, so that the compiler reports an error in it (and with `noEmitOnError`
/// writes nothing of its project). The error is reported as the binding
/// error.
pub const BINDING_MARKER: &str = "__tsover_helpers_cannot_be_bound";

impl Files {
    pub fn new(lib_dir: String) -> Self {
        Self {
            lib_dir,
            disabled: false,
            outside: false,
            cache: HashMap::new(),
            without_scopes: HashSet::new(),
            with_scopes: HashSet::new(),
            binding_errors: HashMap::new(),
        }
    }

    /// Whether `path` is a TypeScript source the checker reads as tsover
    /// rewrites it: anything but declarations and the lib. A dependency's
    /// sources count too: an operator scope in one changes the types the
    /// program sees.
    pub fn is_user_source(&self, path: &str) -> bool {
        transform::is_supported_file(path) && !path.starts_with(&self.lib_dir)
    }

    /// Whether the compiler emits JavaScript for a user source. A
    /// dependency's sources are only checked.
    pub fn is_emitted_source(&self, path: &str) -> bool {
        self.is_user_source(path) && !path.contains("/node_modules/")
    }

    /// Loads a file the way the checked snapshot saw it.
    pub fn get(&mut self, path: &str) -> Option<&SourceFile> {
        let key = (path.to_string(), self.outside);
        if !self.cache.contains_key(&key) {
            let mode = self.is_user_source(path).then_some(Mode::Check);
            self.cache
                .insert(key.clone(), SourceFile::load(path, mode, self.outside));
        }
        self.cache.get(&key).and_then(Option::as_ref)
    }

    /// Forgets everything read so far, for the next compilation in watch mode.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.without_scopes.clear();
        self.with_scopes.clear();
        self.start_over();
    }

    /// Forgets what was read of `changed`, for a compilation in watch mode
    /// after only those files changed: what was read of the others still
    /// holds.
    pub fn forget(&mut self, changed: &[String]) {
        for path in changed {
            self.cache.remove(&(path.clone(), false));
            self.cache.remove(&(path.clone(), true));
            self.without_scopes.remove(path);
            self.with_scopes.remove(path);
        }
        self.start_over();
    }

    /// Forgets what one compilation found about its program as a whole.
    fn start_over(&mut self) {
        self.binding_errors.clear();
        self.disabled = false;
        self.outside = false;
    }

    /// Gives the checker probes of the operators outside scopes from now
    /// on, for a program that needs tsover: the patched checker warned
    /// about an overload of one (TS95198 and TS95199). Files are read
    /// with probes from then on, so that what is reported agrees with what
    /// the checker was given.
    pub fn probe_outside(&mut self) {
        self.outside = true;
    }
}

fn position_of(value: Option<&Value>) -> Option<Position> {
    let value = value?;
    Some(Position {
        line: value.get("line")?.as_u64()? as u32,
        character: value.get("character")?.as_u64()? as u32,
    })
}

fn flatten_chain(chain: Option<&Value>, depth: usize, out: &mut Vec<(usize, String)>) {
    let Some(items) = chain.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            out.push((depth, text.to_string()));
        }
        flatten_chain(item.get("messageChain"), depth + 1, out);
    }
}

/// Converts one diagnostic from the API into zero or more to print.
/// `virtual_text` says whether the compiler saw rewritten text.
pub fn convert(raw: &Value, files: &mut Files, virtual_text: bool, out: &mut Vec<Diagnostic>) {
    let code = raw.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = raw
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let severity = match raw.get("category").and_then(Value::as_i64) {
        Some(1) => Severity::Error,
        _ => Severity::Warning,
    };
    let mut chain = Vec::new();
    flatten_chain(raw.get("messageChain"), 1, &mut chain);

    let mut related = Vec::new();
    if let Some(items) = raw.get("relatedInformation").and_then(Value::as_array) {
        for item in items {
            convert(item, files, virtual_text, &mut related);
        }
    }

    let file_name = raw
        .get("fileName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let (Some(file_name), Some(start), Some(end)) = (
        file_name,
        position_of(raw.get("startPosition")),
        position_of(raw.get("endPosition")),
    ) else {
        out.push(Diagnostic {
            location: None,
            severity,
            code,
            message,
            chain,
            related,
        });
        return;
    };

    if message.contains(BINDING_MARKER) {
        if let Some(why) = files.binding_errors.get(file_name) {
            out.push(crate::cli::binding_error(file_name, why.clone()));
            return;
        }
    }
    let (disabled, probed) = (files.disabled, files.outside);
    let Some(file) = files.get(file_name) else {
        out.push(Diagnostic {
            location: None,
            severity,
            code,
            message: format!("{file_name}: {message}"),
            chain,
            related,
        });
        return;
    };

    if !virtual_text || file.transformed.is_none() {
        let (from, to) = (
            file.lines.offset(&file.original, start),
            file.lines.offset(&file.original, end),
        );
        let flagged = file.original.get(from as usize..to as usize).unwrap_or("");
        if diagnostics::is_legacy_lib_complaint(code, flagged) {
            return;
        }
    }

    let (range, transformed) = if virtual_text {
        (
            file.compiler_offset(start)..file.compiler_offset(end),
            file.transformed.as_ref(),
        )
    } else {
        // This program was given the file exactly as it is on disk.
        (
            file.lines.offset(&file.original, start)..file.lines.offset(&file.original, end),
            None,
        )
    };

    let mut full_message = message.clone();
    for (_, line) in &chain {
        full_message.push('\n');
        full_message.push_str(line);
    }
    let context = FileContext::new(file_name, &file.original, transformed, disabled).probed(probed);
    let outcome = diagnostics::rewrite(&context, range, code, &full_message);

    if let Some(range) = outcome.keep {
        out.push(Diagnostic {
            location: Some(Location {
                file: file_name.to_string(),
                start: range.start,
                end: range.end,
            }),
            severity,
            code,
            message,
            chain,
            related,
        });
    }
    for synthetic in outcome.added {
        out.push(Diagnostic {
            location: Some(Location {
                file: file_name.to_string(),
                start: synthetic.range.start,
                end: synthetic.range.end,
            }),
            severity: synthetic.severity,
            code: synthetic.code,
            message: synthetic.message,
            chain: synthetic.chain,
            related: Vec::new(),
        });
    }
}

/// The directives pass over one rewritten file, `path`, with `original`
/// its text: `unsuppressed` is what the checker reports on it with its
/// directives neutralized, converted, and what is returned is what it
/// reports under the directives of the original text, as it applies them
/// ([`directives`]). This is how the checker's view of the rewritten text
/// is made the user's in every reader of it: the command line, builds, the
/// language server and the API.
pub fn under_directives(
    path: &str,
    original: &str,
    checking: Checking,
    unsuppressed: Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    let Some(mut directives) =
        Directives::of(original, path).filter(|directives| directives.apply_in(path, checking))
    else {
        return unsuppressed;
    };
    let mut kept: Vec<Diagnostic> = unsuppressed
        .into_iter()
        .filter(|diagnostic| match &diagnostic.location {
            Some(location) if location.file == path => !directives.hides(location.start),
            _ => true,
        })
        .collect();
    kept.extend(directives.unused().map(|range| Diagnostic {
        location: Some(Location {
            file: path.to_string(),
            start: range.start,
            end: range.end,
        }),
        severity: Severity::Error,
        code: directives::UNUSED,
        message: directives::UNUSED_MESSAGE.to_string(),
        chain: Vec::new(),
        related: Vec::new(),
    }));
    kept
}

/// Converts a list of diagnostics, keeping the compiler's order.
pub fn convert_all(raw: &[Value], files: &mut Files, virtual_text: bool) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for diagnostic in raw {
        convert(diagnostic, files, virtual_text, &mut out);
    }
    out
}

/// Stable, readable order: global diagnostics first, then by position.
pub fn sort_and_dedup(all: &mut Vec<Diagnostic>) {
    all.sort_by(|a, b| {
        let key = |diagnostic: &Diagnostic| {
            diagnostic
                .location
                .as_ref()
                .map(|location| (location.file.clone(), location.start))
        };
        key(a).cmp(&key(b))
    });
    all.dedup_by(|a, b| a.location == b.location && a.code == b.code && a.message == b.message);
}

/// Puts each file's diagnostics in order of position, keeping the order of
/// the files and of diagnostics at one position. A build reports them in
/// the order of the checked text, where a probe of an operator outside
/// scopes comes before the operator; mapped back, they are out of order.
pub fn sort_within_files(all: &mut [Diagnostic]) {
    let file = |diagnostic: &Diagnostic| {
        diagnostic
            .location
            .as_ref()
            .map(|location| location.file.clone())
    };
    for run in all.chunk_by_mut(|a, b| a.location.is_some() && file(a) == file(b)) {
        run.sort_by_key(|diagnostic| diagnostic.location.as_ref().map(|location| location.start));
    }
}

pub fn relative_path(path: &str, base: &str) -> String {
    let base = base.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix(base) {
        if let Some(rest) = rest.strip_prefix('/') {
            return rest.to_string();
        }
    }
    let path_parts: Vec<&str> = path.split('/').collect();
    let base_parts: Vec<&str> = base.split('/').collect();
    let common = path_parts
        .iter()
        .zip(&base_parts)
        .take_while(|(a, b)| a == b)
        .count();
    if common <= 1 {
        return path.to_string();
    }
    let mut parts: Vec<&str> = vec![".."; base_parts.len() - common];
    parts.extend(&path_parts[common..]);
    parts.join("/")
}

/// Whether output is colored when `--pretty` is not given, as stock `tsc`
/// decides it.
pub fn default_pretty() -> bool {
    if let Some(force) = std::env::var_os("FORCE_COLOR") {
        return matches!(force.to_str(), Some("" | "1" | "2" | "3" | "true"));
    }
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    if std::env::var_os("TERM").is_some_and(|term| term == "dumb") {
        return false;
    }
    io::stdout().is_terminal()
}

pub const RESET: &str = "\x1b[0m";
pub const RED: &str = "\x1b[91m";
pub const YELLOW: &str = "\x1b[93m";
pub const CYAN: &str = "\x1b[96m";
pub const GREY: &str = "\x1b[90m";
const INVERSE: &str = "\x1b[7m";

/// What stock `tsc` prints before a watch status that starts a compilation.
pub const CLEAR_SCREEN: &str = "\x1b[2J\x1b[3J\x1b[H";

/// The local time as `tsc` prints it in status lines, e.g. `08:05:09 PM`.
pub fn timestamp() -> String {
    let (hour, minute, second) = clock::local_hms();
    let suffix = if hour < 12 { "AM" } else { "PM" };
    let hour = match hour % 12 {
        0 => 12,
        other => other,
    };
    format!("{hour:02}:{minute:02}:{second:02} {suffix}")
}

/// A status line such as `Building project 'a/tsconfig.json'...`, with the
/// blank line that follows it.
pub fn status(message: &str, pretty: bool) -> String {
    let time = timestamp();
    if pretty {
        format!("[{GREY}{time}{RESET}] {message}\n\n")
    } else {
        format!("{time} - {message}\n\n")
    }
}

mod clock {
    use std::time::{SystemTime, UNIX_EPOCH};

    fn utc_hms() -> (u32, u32, u32) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let of_day = (seconds % 86_400) as u32;
        (of_day / 3600, of_day / 60 % 60, of_day % 60)
    }

    #[cfg(all(unix, target_pointer_width = "64"))]
    pub fn local_hms() -> (u32, u32, u32) {
        use std::os::raw::{c_char, c_int, c_long};

        // The leading fields of `struct tm` are the same on every Unix; the
        // padding covers the platform specific tail.
        #[repr(C)]
        struct Tm {
            sec: c_int,
            min: c_int,
            hour: c_int,
            mday: c_int,
            mon: c_int,
            year: c_int,
            wday: c_int,
            yday: c_int,
            isdst: c_int,
            gmtoff: c_long,
            zone: *const c_char,
            padding: [u64; 8],
        }
        extern "C" {
            fn time(out: *mut i64) -> i64;
            fn localtime_r(time: *const i64, out: *mut Tm) -> *mut Tm;
        }
        let mut tm = Tm {
            sec: 0,
            min: 0,
            hour: 0,
            mday: 0,
            mon: 0,
            year: 0,
            wday: 0,
            yday: 0,
            isdst: 0,
            gmtoff: 0,
            zone: std::ptr::null(),
            padding: [0; 8],
        };
        // SAFETY: both functions are thread safe, `now` and `tm` are valid
        // for the duration of the calls and `tm` is larger than `struct tm`.
        let converted = unsafe {
            let now = time(std::ptr::null_mut());
            !localtime_r(&now, &mut tm).is_null()
        };
        if converted {
            (tm.hour as u32, tm.min as u32, tm.sec as u32)
        } else {
            utc_hms()
        }
    }

    #[cfg(not(all(unix, target_pointer_width = "64")))]
    pub fn local_hms() -> (u32, u32, u32) {
        utc_hms()
    }
}

pub struct Printer<'a> {
    pub files: &'a mut Files,
    pub cwd: &'a str,
    pub pretty: bool,
}

impl Printer<'_> {
    fn label(severity: Severity) -> (&'static str, &'static str) {
        match severity {
            Severity::Error => ("error", RED),
            Severity::Warning => ("warning", YELLOW),
        }
    }

    fn line_and_column(&mut self, location: &Location) -> (u32, u32) {
        match self.files.get(&location.file) {
            Some(file) => {
                let position = file.lines.position(&file.original, location.start);
                (position.line + 1, position.character + 1)
            }
            None => (1, 1),
        }
    }

    pub fn print_all(&mut self, all: &[Diagnostic], out: &mut impl Write) -> io::Result<()> {
        for diagnostic in all {
            self.print(diagnostic, out)?;
        }
        Ok(())
    }

    pub fn print(&mut self, diagnostic: &Diagnostic, out: &mut impl Write) -> io::Result<()> {
        let (label, color) = Self::label(diagnostic.severity);
        match &diagnostic.location {
            Some(location) => {
                let path = relative_path(&location.file, self.cwd);
                let (line, column) = self.line_and_column(location);
                if self.pretty {
                    write!(
                        out,
                        "{CYAN}{path}{RESET}:{YELLOW}{line}{RESET}:{YELLOW}{column}{RESET} - {color}{label}{RESET}{GREY} TS{}: {RESET}{}",
                        diagnostic.code, diagnostic.message
                    )?;
                } else {
                    write!(
                        out,
                        "{path}({line},{column}): {label} TS{}: {}",
                        diagnostic.code, diagnostic.message
                    )?;
                }
            }
            None => {
                if self.pretty {
                    write!(
                        out,
                        "{color}{label}{RESET}{GREY} TS{}: {RESET}{}",
                        diagnostic.code, diagnostic.message
                    )?;
                } else {
                    write!(out, "{label} TS{}: {}", diagnostic.code, diagnostic.message)?;
                }
            }
        }
        writeln!(out)?;
        for (depth, line) in &diagnostic.chain {
            writeln!(out, "{}{line}", "  ".repeat(*depth))?;
        }
        if self.pretty {
            if let Some(location) = &diagnostic.location {
                self.print_frame(location, color, "", out)?;
            }
            for related in &diagnostic.related {
                if let Some(location) = &related.location {
                    let path = relative_path(&location.file, self.cwd);
                    let (line, column) = self.line_and_column(location);
                    writeln!(
                        out,
                        "  {CYAN}{path}{RESET}:{YELLOW}{line}{RESET}:{YELLOW}{column}{RESET}"
                    )?;
                    self.print_frame(location, CYAN, "    ", out)?;
                }
                writeln!(out, "    {}", related.message)?;
            }
            writeln!(out)?;
        }
        Ok(())
    }

    fn print_frame(
        &mut self,
        location: &Location,
        color: &str,
        indent: &str,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let Some(file) = self.files.get(&location.file) else {
            return Ok(());
        };
        let start = file.lines.position(&file.original, location.start);
        let end = file.lines.position(&file.original, location.end);
        let text = file
            .lines
            .line_text(&file.original, start.line)
            .replace('\t', " ");
        let line_length = text.encode_utf16().count() as u32;
        let last = if end.line == start.line {
            end.character
        } else {
            line_length
        };
        let width = last.saturating_sub(start.character).max(1);
        let number = (start.line + 1).to_string();
        writeln!(out)?;
        writeln!(out, "{indent}{INVERSE}{number}{RESET} {text}")?;
        writeln!(
            out,
            "{indent}{INVERSE}{}{RESET} {color}{}{}{RESET}",
            " ".repeat(number.len()),
            " ".repeat(start.character as usize),
            "~".repeat(width as usize),
        )
    }

    /// The `Found N errors` block printed after pretty output.
    pub fn summary(&mut self, errors: &[&Diagnostic], out: &mut impl Write) -> io::Result<()> {
        if errors.is_empty() {
            return Ok(());
        }
        let mut per_file: BTreeMap<String, (usize, u32)> = BTreeMap::new();
        let mut order = Vec::new();
        for error in errors {
            if let Some(location) = &error.location {
                let (line, _) = self.line_and_column(location);
                let path = relative_path(&location.file, self.cwd);
                if !per_file.contains_key(&path) {
                    order.push(path.clone());
                }
                per_file.entry(path).or_insert((0, line)).0 += 1;
            }
        }
        // Stock `tsc` separates the summary from the diagnostics by an extra
        // line and lists files by name.
        writeln!(out)?;
        order.sort();
        let count = errors.len();
        match (count, order.len()) {
            (1, 1) => {
                let (_, line) = per_file[&order[0]];
                writeln!(out, "Found 1 error in {}{GREY}:{line}{RESET}\n", order[0])
            }
            (_, 1) => {
                let (_, line) = per_file[&order[0]];
                writeln!(
                    out,
                    "Found {count} errors in the same file, starting at: {}{GREY}:{line}{RESET}\n",
                    order[0]
                )
            }
            (1, _) => writeln!(out, "Found 1 error.\n"),
            (_, 0) => writeln!(out, "Found {count} errors.\n"),
            (_, files) => {
                writeln!(out, "Found {count} errors in {files} files.\n")?;
                writeln!(out, "Errors  Files")?;
                for path in &order {
                    let (errors, line) = per_file[path];
                    writeln!(out, "{errors:>6}  {path}{GREY}:{line}{RESET}")?;
                }
                writeln!(out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_source, relative_path, timestamp, TsLines};
    use crate::mapping::Position;

    #[test]
    fn decodes_sources_like_the_compiler() {
        assert_eq!(
            decode_source(b"\xEF\xBB\xBFlet a;".to_vec()).unwrap(),
            "let a;"
        );
        let utf16le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("a\u{e9}".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_source(utf16le).unwrap(), "a\u{e9}");
        let utf16be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain("a\u{e9}".encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(decode_source(utf16be).unwrap(), "a\u{e9}");
        assert!(decode_source(vec![0xC3]).is_err());
    }

    #[test]
    fn counts_lines_and_columns_like_the_compiler() {
        let text = "a\u{2028}\u{1F600}b\r\nc\rd\u{2029}e";
        let lines = TsLines::new(text);
        let at = |line, character| Position { line, character };
        let b = text.find('b').unwrap() as u32;
        // The emoji is two UTF-16 code units.
        assert_eq!(lines.position(text, b), at(1, 2));
        assert_eq!(lines.offset(text, at(1, 2)), b);
        assert_eq!(lines.line_text(text, 1), "\u{1F600}b");
        assert_eq!(
            lines.position(text, text.find('c').unwrap() as u32),
            at(2, 0)
        );
        assert_eq!(
            lines.position(text, text.find('d').unwrap() as u32),
            at(3, 0)
        );
        assert_eq!(
            lines.position(text, text.find('e').unwrap() as u32),
            at(4, 0)
        );
        // Past the end of a line is its end.
        assert_eq!(lines.offset(text, at(0, 9)), 1);
    }

    #[test]
    fn prints_paths_relative_to_the_working_directory() {
        assert_eq!(relative_path("/a/b/src/x.ts", "/a/b"), "src/x.ts");
        assert_eq!(relative_path("/a/b/src/x.ts", "/a/b/"), "src/x.ts");
        assert_eq!(relative_path("/a/c/x.ts", "/a/b/d"), "../../c/x.ts");
        assert_eq!(relative_path("/other/x.ts", "/a/b"), "/other/x.ts");
    }

    #[test]
    fn timestamps_use_a_twelve_hour_clock() {
        let time = timestamp();
        assert_eq!(time.len(), "08:05:09 PM".len(), "{time}");
        let hour: u32 = time[..2].parse().unwrap();
        assert!((1..=12).contains(&hour), "{time}");
        assert!(time.ends_with(" AM") || time.ends_with(" PM"), "{time}");
    }
}
