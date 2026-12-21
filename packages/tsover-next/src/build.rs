//! `tsc --build`, on top of the compiler's own build orchestrator.
//!
//! The API exposes the orchestrator stock `tsc -b` uses, so build order,
//! up-to-date checks, `.tsbuildinfo` files and stop-on-error behaviour are
//! upstream's. What tsover adds goes through file system callbacks:
//!
//! * Reads of user sources with an operator scope are answered with the
//!   checked rewrite, so the orchestrator type-checks and declares overloads.
//! * JavaScript emitted after a checked rewrite was read is held back until
//!   the build request ends. What the compiler emitted from a checked
//!   rewrite, told by the source it comes from, is replaced by what it emits
//!   for the original text (or for the runtime rewrite with
//!   `--rewriteOperators`), so output matches non-build mode. tsover writes
//!   every file itself, so it knows which writes succeeded.
//! * `.d.ts.map` files are translated back to the original text.
//! * Build info carries tsover's mode after the compiler version, so neither
//!   stock `tsc` nor tsover in the other mode takes it for its own. It is
//!   only written once every output it describes is, and build info a
//!   rebuild is about to replace goes first if it is not tsover's own: an
//!   interrupted or failed build never leaves build info that calls its
//!   outputs up to date.
//! * A config's legacy `"tsover"` lib entry is hidden from the compiler.
//!
//! The orchestrator's console output never reaches the API client, so
//! diagnostics, `--verbose` status lines and summaries are printed here.
//! Plain builds and --clean pass through to the stock compiler. Scoped
//! --dry and --verbose list the project order already computed by the API.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::api::{self, Callbacks};
use crate::cli::handover::{self, Handover};
use crate::cli::{
    self, normalized_flag, outputs_of, passthrough, source_file_names, without_flag, CommandLine,
    Output, Parsed, Remember, Rewritten, Session, SourceDirs,
};
use crate::diagnostics::directives;
use crate::report::{self, Diagnostic, Files, Printer};
use crate::transform;
use crate::upstream::Upstream;
use crate::watch;

/// Boolean flags `tsc -b` accepts, lowercased, with their short forms.
const BOOLEAN_FLAGS: &[&str] = &[
    "--help",
    "-h",
    "-?",
    "--watch",
    "-w",
    "--preservewatchoutput",
    "--listfiles",
    "--explainfiles",
    "--listemittedfiles",
    "--pretty",
    "--traceresolution",
    "--diagnostics",
    "--extendeddiagnostics",
    "--incremental",
    "-i",
    "--declaration",
    "--declarationmap",
    "--emitdeclarationonly",
    "--sourcemap",
    "--inlinesourcemap",
    "--nocheck",
    "--deduplicatepackages",
    "--noemit",
    "--assumechangesonlyaffectdirectdependencies",
    "--quiet",
    "-q",
    "--singlethreaded",
    "--runexternalcode",
    "--verbose",
    "-v",
    "--dry",
    "-d",
    "--force",
    "-f",
    "--clean",
    "--stopbuildonerrors",
];

/// The flags among those that set a compiler option for every project, with
/// the option they set.
const COMPILER_FLAGS: &[(&str, &str)] = &[
    ("--declaration", "declaration"),
    ("--declarationmap", "declarationMap"),
    ("--emitdeclarationonly", "emitDeclarationOnly"),
    ("--sourcemap", "sourceMap"),
    ("--inlinesourcemap", "inlineSourceMap"),
    ("--nocheck", "noCheck"),
    ("--noemit", "noEmit"),
];

/// Flags of `tsc -b` that take a value.
const VALUE_FLAGS: &[&str] = &[
    "--generatecpuprofile",
    "--generatetrace",
    "--locale",
    "--pprofdir",
    "--checkers",
    "--builders",
];

/// Of those, the ones that ask for profiles and traces of the compiler
/// process. The orchestrator is not given them: it writes none of them, and
/// takes a relative path for a reason to panic. tsover writes what it can
/// itself, and fails for the rest.
pub const PROFILE_FLAGS: &[&str] = &["--generatecpuprofile", "--generatetrace", "--pprofdir"];

/// `args` without the flags `names` and their values.
pub fn without_value_flags(args: &[String], names: &[&str]) -> Vec<String> {
    let mut rest = Vec::new();
    let mut arguments = args.iter();
    while let Some(argument) = arguments.next() {
        if names.contains(&normalized_flag(argument).as_str()) {
            arguments.next();
        } else {
            rest.push(argument.clone());
        }
    }
    rest
}

/// Of those, the ones whose value is a number.
const NUMBER_FLAGS: &[&str] = &["--checkers", "--builders"];

/// Flags whose output comes from the stock compiler's own command line and
/// never reaches the API client, with the option's name. A build without
/// operator scopes goes to the stock compiler and gets it; one with scopes
/// fails instead of leaving it out. (`--generateCpuProfile` writes nothing in
/// stock 7.1 either, and `--pprofDir` tsover takes through the API.)
const UNAVAILABLE_FLAGS: &[(&str, &str)] = &[
    ("--diagnostics", "diagnostics"),
    ("--extendeddiagnostics", "extendedDiagnostics"),
    ("--traceresolution", "traceResolution"),
    ("--generatetrace", "generateTrace"),
];

/// Flags that list something per project, with the compiler option a
/// project's own config sets them with.
const LIST_FLAGS: &[(&str, &str)] = &[
    ("--listfiles", "listFiles"),
    ("--explainfiles", "explainFiles"),
    ("--listemittedfiles", "listEmittedFiles"),
];

/// Options a project's config can set whose output only the stock command
/// line produces. Stock `tsc -b` honours them per project (it ignores a
/// configured `generateTrace`), so for a build with scopes they fail like
/// the flags do. A configured `diagnostics` only asks for a report, so it
/// gets the part of it the API has ([`CONFIGURED_STATISTICS`]) instead.
const UNAVAILABLE_CONFIG_OPTIONS: &[(&str, &str)] = &[
    ("--extendeddiagnostics", "extendedDiagnostics"),
    ("--traceresolution", "traceResolution"),
];

/// A config's `diagnostics`, which stock `tsc -b` answers with the
/// statistics of each project it builds. The flag stays unavailable: it
/// also asks for the build's timings.
const CONFIGURED_STATISTICS: (&str, &str) = ("--diagnostics", "diagnostics");

/// How many times a build parses its configs at most while they change
/// under the parse ([`Builder::settled_build_order`]).
const PARSE_TRIES: usize = 3;

/// The build command line, as far as tsover needs to understand it.
#[derive(Clone, Debug, Default)]
pub struct Flags {
    pub projects: Vec<String>,
    /// Boolean flags that were given, lowercased and in long form.
    set: HashSet<String>,
    /// Boolean flags given last as `false`, which override a config.
    cleared: HashSet<String>,
    pretty: Option<bool>,
    /// Compiler options the command line sets for every project.
    compiler_options: Map<String, Value>,
    /// `--locale`, which only the compiler can validate.
    locale: Option<String>,
    /// An option asked for that only the stock command line produces.
    pub unavailable: Option<&'static str>,
    /// `--pprofDir`.
    pub profile_dir: Option<String>,
    /// A flag tsover does not know, or a flag without a valid value; the
    /// stock compiler reports it.
    pub unknown: bool,
}

impl Flags {
    pub fn parse(args: &[String]) -> Self {
        let mut flags = Self::default();
        let mut index = 0;
        while index < args.len() {
            let argument = &args[index];
            index += 1;
            if !argument.starts_with('-') {
                flags.projects.push(argument.clone());
                continue;
            }
            let name = normalized_flag(argument);
            if VALUE_FLAGS.contains(&name.as_str()) {
                if let Some((_, option)) = UNAVAILABLE_FLAGS.iter().find(|(flag, _)| *flag == name)
                {
                    flags.unavailable.get_or_insert(option);
                }
                match args.get(index) {
                    Some(value)
                        if !NUMBER_FLAGS.contains(&name.as_str())
                            || value.parse::<u32>().is_ok() =>
                    {
                        if name == "--locale" {
                            flags.locale = Some(value.clone());
                        } else if name == "--pprofdir" {
                            flags.profile_dir = Some(value.clone());
                        }
                        index += 1
                    }
                    _ => flags.unknown = true,
                }
                continue;
            }
            if !BOOLEAN_FLAGS.contains(&name.as_str()) {
                flags.unknown = true;
                continue;
            }
            let mut value = true;
            if let Some(next) = args.get(index) {
                match next.as_str() {
                    "true" => index += 1,
                    "false" => {
                        value = false;
                        index += 1;
                    }
                    _ => {}
                }
            }
            let long = match name.as_str() {
                "-w" => "--watch",
                "-i" => "--incremental",
                "-q" => "--quiet",
                "-v" => "--verbose",
                "-d" => "--dry",
                "-f" => "--force",
                "-h" | "-?" => "--help",
                other => other,
            }
            .to_string();
            if let Some((_, option)) = COMPILER_FLAGS.iter().find(|(flag, _)| *flag == long) {
                flags
                    .compiler_options
                    .insert(option.to_string(), Value::Bool(value));
            }
            if long == "--pretty" {
                flags.pretty = Some(value);
            } else if value {
                flags.cleared.remove(&long);
                flags.set.insert(long);
            } else {
                flags.set.remove(&long);
                flags.cleared.insert(long);
            }
        }
        // A boolean flag counts as its last value says: given as `false`, it
        // is not asked for.
        if flags.unavailable.is_none() {
            flags.unavailable = UNAVAILABLE_FLAGS
                .iter()
                .find(|(flag, _)| flags.set.contains(*flag))
                .map(|(_, option)| *option);
        }
        flags
    }

    pub fn has(&self, long: &str) -> bool {
        self.set.contains(long)
    }

    /// Whether `flag`, or else `option` in a project's `options`, asks for
    /// something: the command line wins over the config either way.
    fn asks(&self, flag: &str, option: &str, options: &Map<String, Value>) -> bool {
        self.has(flag) || (!self.cleared.contains(flag) && cli::is_true(options, option))
    }

    pub fn pretty(&self) -> bool {
        self.pretty.unwrap_or_else(report::default_pretty)
    }

    /// Whether output has to be told apart per project, which takes one
    /// build request per project. Stopping on errors does too: a project's
    /// JavaScript is only known to be written once its request ends, and a
    /// failure to write it has to stop the projects that depend on it.
    pub fn per_project(&self) -> bool {
        [
            "--listemittedfiles",
            "--listfiles",
            "--explainfiles",
            "--stopbuildonerrors",
        ]
        .iter()
        .any(|flag| self.has(flag))
    }
}

/// What a `tsc --build` command line asks for.
enum Route {
    /// The stock compiler's to answer, with this command line.
    Stock(Vec<String>),
    Watch(CommandLine, Flags),
    Build(CommandLine, Flags),
}

fn route(args: &[String]) -> Route {
    // The compiler reads response files itself, but tsover has to know what
    // is in them too: which projects to build, and its own flag.
    let line = match CommandLine::parse(&["--build"], args) {
        Ok(line) => line,
        Err(stock) => return Route::Stock(stock),
    };
    let flags = Flags::parse(&line.words);
    // Unknown flags and help are the stock compiler's to report. `--clean`
    // only deletes outputs.
    if flags.unknown || flags.has("--help") || flags.has("--clean") {
        return Route::Stock(line.stock);
    }
    if flags.has("--watch") {
        return Route::Watch(line, flags);
    }
    Route::Build(line, flags)
}

/// What the stock compiler answers of a build, and what it leaves to tsover
/// ([`handover::build`]).
pub fn front_door(stock: &handover::Stock, args: &[String]) -> Handover {
    match route(args) {
        Route::Stock(args) => Handover::Answered(cli::exec_stock(&stock.compiler, &args)),
        Route::Watch(..) => Handover::Takeover,
        Route::Build(line, _) => handover::answer(stock, &line, handover::Kind::Build),
    }
}

/// Runs a build command line the front door left to tsover.
pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    match route(args) {
        Route::Stock(args) => passthrough(upstream, &args),
        Route::Watch(line, flags) => {
            watch::build(upstream, &line.words, &flags, line.rewrite_operators)
        }
        Route::Build(line, flags) => build_through_tsover(
            upstream,
            &line.words,
            flags,
            line.rewrite_operators,
            &line.stock,
        ),
    }
}

/// Use the stock compiler for plain programs and the API for scoped builds.
fn build_through_tsover(
    upstream: &Upstream,
    args: &[String],
    flags: Flags,
    rewrite_operators: bool,
    stock: &[String],
) -> i32 {
    let known = handover::Known::new(handover::Kind::Build, args);
    let needed_before = known.needed_before();
    let mut remember = match needed_before {
        true => Remember::No,
        false => Remember::Yes,
    };
    let mut builder = loop {
        let started = Builder::start(upstream, args, flags.clone(), rewrite_operators, remember);
        let mut builder = match started {
            Ok(builder) => builder,
            Err(error) => {
                eprintln!("tsover: {error}");
                return 1;
            }
        };
        match builder.stock_answers() {
            Ok(true) => {
                let evidence = builder.plain_evidence();
                drop(builder);
                match cli::run_plain(upstream, stock, &known, &mut remember, evidence) {
                    Some(code) => return code,
                    None => continue,
                }
            }
            Ok(false) => {
                if !needed_before {
                    known.needed();
                }
                break builder;
            }
            Err(error) => {
                eprintln!("tsover: {error}");
                return 1;
            }
        }
    };
    if builder.flags.has("--dry") {
        if builder.decided.as_ref().is_some_and(|(_, cyclic)| *cyclic) {
            eprintln!("tsover: cannot plan a build with circular project references");
            return 1;
        }
        if let Some(project) = builder
            .order
            .iter()
            .find(|p| p.definition.is_none() || p.config_errors)
        {
            eprintln!("tsover: cannot plan the build, check {}", project.config);
            return 1;
        }
        if let Err(error) = builder.print_plan(&mut io::stdout().lock(), true) {
            eprintln!("tsover: {error}");
            return 1;
        }
        return 0;
    }
    if let Err(error) = builder.start_profile() {
        eprintln!("tsover: {error}");
        return 1;
    }
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match builder.build(&mut out) {
        Ok(outcome) => {
            let _ = builder.print_summary(&outcome, &mut out);
            if let Err(error) = builder.finish_profile(&mut out) {
                eprintln!("tsover: {error}");
                return 1;
            }
            outcome.status
        }
        Err(error) => {
            let _ = out.flush();
            eprintln!("tsover: {error}");
            1
        }
    }
}

/// A file's name without its directory and its extension: what a source
/// and the JavaScript emitted from it have in common.
fn base_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.split('.').next().unwrap_or(name)
}

/// Puts emitted files in the order stock `tsc` emits them: source by source in
/// program order, each source's JavaScript, then its declarations, and
/// anything else (build info) last. `sources` is the program order.
fn order_outputs(written: &mut [String], sources: &[String]) {
    // A source's outputs share its path without extension, give or take the
    // directories in front (`outDir` and `rootDir`).
    fn stem(path: &str) -> &str {
        let lower = path.to_ascii_lowercase();
        for extension in [
            ".d.ts.map",
            ".js.map",
            ".d.ts",
            ".d.mts",
            ".d.cts",
            ".tsx",
            ".ts",
            ".mts",
            ".cts",
            ".jsx",
            ".js",
            ".mjs",
            ".cjs",
        ] {
            if lower.ends_with(extension) {
                return &path[..path.len() - extension.len()];
            }
        }
        path
    }
    fn shared_tail(a: &str, b: &str) -> usize {
        a.rsplit('/')
            .zip(b.rsplit('/'))
            .take_while(|(a, b)| a == b)
            .count()
    }
    let key = |file: &String| {
        let kind = cli::output_kind(file);
        if kind == cli::output_kind("") {
            return (usize::MAX, usize::MAX);
        }
        let source = sources
            .iter()
            .enumerate()
            .map(|(index, source)| (shared_tail(stem(source), stem(file)), index))
            .filter(|(shared, _)| *shared > 0)
            .max_by_key(|(shared, index)| (*shared, usize::MAX - index))
            .map_or(usize::MAX - 1, |(_, index)| index);
        (source, kind)
    };
    written.sort_by_key(key);
}

/// Build info written by tsover carries one of these after the compiler
/// version. Stock `tsc` then sees a different version and rebuilds, and so
/// does tsover whenever the mode changes: an ordinary tsover build checks
/// other text and declares other types than stock `tsc`, and JavaScript from
/// one mode is never up to date for the other.
const PLAIN_MARK: &str = "+tsover";
const REWRITE_MARK: &str = "+tsover-rewriteOperators";
/// What tsover adds to the version of build info it did not write, which
/// makes the orchestrator rebuild.
const STOCK_MARK: &str = "+stock";
const VERSION_PREFIX: &str = "{\"version\":\"";

fn mark(rewrite_operators: bool) -> &'static str {
    if rewrite_operators {
        REWRITE_MARK
    } else {
        PLAIN_MARK
    }
}

/// The build info `text` with `edit` applied to its version.
fn with_version(text: &str, edit: impl FnOnce(&str) -> String) -> Option<String> {
    let version = version_of(text)?;
    let rest = &text[VERSION_PREFIX.len() + version.len()..];
    Some(format!("{VERSION_PREFIX}{}{rest}", edit(version)))
}

/// The compiler version build info records.
fn version_of(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(VERSION_PREFIX)?;
    Some(&rest[..rest.find('"')?])
}

/// Whether build info was written by tsover in this mode.
fn is_own(text: &str, rewrite_operators: bool) -> bool {
    version_of(text).is_some_and(|version| version.ends_with(mark(rewrite_operators)))
}

/// Build info as tsover's orchestrator reads it: its own, from the same
/// mode, as the compiler wrote it, and anything else with a version that
/// tells why it is out of date.
fn served_build_info(text: &str, rewrite_operators: bool) -> Option<String> {
    with_version(text, |version| {
        match version.strip_suffix(mark(rewrite_operators)) {
            Some(version) => version.to_string(),
            // The other mode's: the version differs already.
            None if version.contains(PLAIN_MARK) => version.to_string(),
            None => format!("{version}{STOCK_MARK}"),
        }
    })
}

/// A config's text with `"tsover"` entries of `compilerOptions.lib` blanked
/// out, along with a comma, so every other character keeps its position.
/// The entry used to name the fork's declarations, which every program has
/// now; left in, the compiler reports an unknown lib, and with
/// `noEmitOnError` that error alone stops all emit. The config is read as
/// the compiler reads it, comments and trailing commas included, and
/// nothing outside that one array is touched.
fn without_tsover_lib(text: &str) -> Option<String> {
    let tokens = jsonc::tokens(text)?;
    let mut blanks = Vec::new();
    for (open, close) in jsonc::arrays_at(text, &tokens, &["compilerOptions", "lib"]) {
        for index in open + 1..close {
            let token = &tokens[index];
            let value = text[token.start..token.end].trim_matches(['"', '\'']);
            if !token.is_string() || !value.eq_ignore_ascii_case("tsover") {
                continue;
            }
            blanks.push(index);
            // A comma on either side goes too; the compiler takes a
            // trailing one.
            if tokens[index + 1].is(b',') {
                blanks.push(index + 1);
            } else if tokens[index - 1].is(b',') {
                blanks.push(index - 1);
            }
        }
    }
    if blanks.is_empty() {
        return None;
    }
    let mut bytes = text.as_bytes().to_vec();
    for index in blanks {
        bytes[tokens[index].start..tokens[index].end].fill(b' ');
    }
    String::from_utf8(bytes).ok()
}

/// A config as the compiler is given it: decoded the way the compiler
/// decodes it (a byte order mark, UTF-16), and without its legacy lib
/// entry. `None` when nothing changes, and the compiler reads the file
/// itself.
fn served_config(path: &str) -> Option<String> {
    without_tsover_lib(&report::read_source(path).ok()?)
}

/// Just enough of a JSON-with-comments reader to find one array in a
/// tsconfig: tokens with their spans, and the structure around them.
pub mod writers;

mod jsonc {
    pub struct Token {
        pub start: usize,
        pub end: usize,
        /// The punctuation byte, a quote for a string, or 0 for any other
        /// literal.
        kind: u8,
    }

    impl Token {
        pub fn is(&self, punctuation: u8) -> bool {
            self.kind == punctuation
        }

        pub fn is_string(&self) -> bool {
            matches!(self.kind, b'"' | b'\'')
        }
    }

    /// The tokens of `text`, without whitespace and comments, or `None` for
    /// an unterminated string or comment.
    pub fn tokens(text: &str) -> Option<Vec<Token>> {
        let bytes = text.as_bytes();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let start = index;
            let byte = bytes[index];
            match byte {
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                    continue;
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    let end = text[index + 2..].find("*/")?;
                    index += end + 4;
                    continue;
                }
                b'"' | b'\'' => {
                    index += 1;
                    loop {
                        match bytes.get(index)? {
                            b'\\' => index += 2,
                            quote if *quote == byte => break,
                            _ => index += 1,
                        }
                    }
                    index += 1;
                    tokens.push(Token {
                        start,
                        end: index,
                        kind: byte,
                    });
                }
                b'{' | b'}' | b'[' | b']' | b':' | b',' => {
                    index += 1;
                    tokens.push(Token {
                        start,
                        end: index,
                        kind: byte,
                    });
                }
                _ if byte.is_ascii_whitespace() => index += 1,
                _ => {
                    while index < bytes.len()
                        && !bytes[index].is_ascii_whitespace()
                        && !b"{}[]:,\"'/".contains(&bytes[index])
                    {
                        index += 1;
                    }
                    tokens.push(Token {
                        start,
                        end: index,
                        kind: 0,
                    });
                }
            }
        }
        // An end marker, so a token always has a neighbour.
        tokens.push(Token {
            start: bytes.len(),
            end: bytes.len(),
            kind: 0,
        });
        Some(tokens)
    }

    /// The token indices of `[` and `]` of the arrays found at `path`, a
    /// chain of keys from the top-level object of `text`.
    pub fn arrays_at(text: &str, tokens: &[Token], path: &[&str]) -> Vec<(usize, usize)> {
        values_at(text, tokens, path)
            .into_iter()
            .filter(|(start, _)| tokens[*start].is(b'['))
            .collect()
    }

    /// The indices of the first and last token of the values found at
    /// `path`, a chain of keys from the top-level object of `text`.
    fn values_at(text: &str, tokens: &[Token], path: &[&str]) -> Vec<(usize, usize)> {
        let mut reader = Reader {
            text,
            tokens,
            path,
            keys: Vec::new(),
            found: Vec::new(),
        };
        reader.value(0);
        reader.found
    }

    struct Reader<'a> {
        text: &'a str,
        tokens: &'a [Token],
        path: &'a [&'a str],
        /// The keys leading to the value being read.
        keys: Vec<&'a str>,
        found: Vec<(usize, usize)>,
    }

    impl<'a> Reader<'a> {
        /// Reads the value starting at `index`; returns the index after it.
        fn value(&mut self, index: usize) -> usize {
            let tokens = self.tokens;
            let Some(token) = tokens.get(index) else {
                return index;
            };
            let close = match token.kind {
                b'{' => b'}',
                b'[' => b']',
                _ => return index + 1,
            };
            let mut index = index + 1;
            while index < tokens.len() && !tokens[index].is(close) {
                if tokens[index].is(b',') {
                    index += 1;
                    continue;
                }
                let is_member = close == b'}';
                if is_member {
                    // A key, a colon and a value.
                    let key = &tokens[index];
                    self.keys
                        .push(self.text[key.start..key.end].trim_matches(['"', '\'']));
                    index += 1;
                    if tokens.get(index).is_some_and(|token| token.is(b':')) {
                        index += 1;
                    }
                }
                let start = index;
                index = self.value(index);
                if is_member {
                    if self.keys == self.path {
                        self.found.push((start, index - 1));
                    }
                    self.keys.pop();
                }
            }
            index + 1
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The orchestrator is building: sources are checked rewrites.
    Build,
    /// JavaScript is re-emitted from the original text.
    Plain,
    /// JavaScript is re-emitted from the runtime rewrite.
    Runtime,
    /// A project is checked again with the directives of its checked
    /// rewrites neutralized ([`directives`]).
    Unsuppressed,
}

fn use_os() -> Value {
    json!({ "kind": "useOS" })
}

fn value(text: String) -> Value {
    json!({ "kind": "value", "value": text })
}

/// What the compiler reads and writes while the orchestrator builds.
struct Host<'a> {
    files: &'a mut Files,
    phase: Phase,
    /// Build info paths of the projects in the build, beside any file named
    /// `*.tsbuildinfo`.
    build_infos: &'a HashSet<String>,
    /// The configs of the build and the configs they extend, with the text
    /// the build's parse read.
    config_files: &'a ConfigTexts,
    sources: &'a SourceDirs,
    /// Files read with their checked rewrite, for `.d.ts.map` files.
    checked: &'a mut Rewritten,
    /// Runtime rewrites handed out while re-emitting JavaScript.
    runtime: &'a mut Rewritten,
    /// JavaScript emitted once a checked rewrite was read, held back until
    /// it is known which of it was emitted from one.
    held: &'a mut Vec<Output>,
    /// Other outputs, declarations above all, written once a checked
    /// rewrite was read, each with what its file held before (`None` when
    /// there was none): what tsover finds under the directives of the text
    /// as written decides whether they stay ([`Builder::withhold_on_errors`]).
    overwritten: &'a mut Vec<(String, Option<Vec<u8>>)>,
    /// Build info the compiler wrote, with tsover's mark, until everything it
    /// describes is written. `None` for build info that cannot be marked.
    staged: &'a mut Vec<(String, Option<String>)>,
    /// Everything written, in order, for `--listEmittedFiles`.
    written: &'a mut Vec<String>,
    /// Everything read outside the compiler's libs, for watch mode.
    reads: &'a mut Vec<String>,
    rewrite_operators: bool,
    /// The compiler options of the program being made, for the runtime
    /// rewrite's bindings.
    options: &'a Map<String, Value>,
    /// Files whose runtime helpers could not be bound.
    binding_errors: &'a mut Vec<Diagnostic>,
    /// The compiler options of the project each root file belongs to.
    file_options: &'a HashMap<String, Map<String, Value>>,
    /// Build info that reads as missing until this request writes it: the
    /// project is rebuilt from scratch, and its build info on disk stays
    /// until replaced.
    forced: &'a HashSet<String>,
    /// The operators the runtime rewrite leaves to the builtin operator.
    natives: &'a cli::Natives,
    /// What each file read was like just before the build first read it.
    first_reads: &'a mut HashMap<String, String>,
}

/// What a check with directives neutralized reports
/// ([`Builder::unsuppressed`]): the rewritten files with directives it
/// checked, and their semantic diagnostics as the compiler gives them.
struct Unsuppressed {
    files: Vec<String>,
    raw: Vec<Value>,
}

/// The parts of a [`Host`] that only matter while building.
#[derive(Default)]
struct Scratch {
    checked: Rewritten,
    runtime: Rewritten,
    held: Vec<Output>,
    overwritten: Vec<(String, Option<Vec<u8>>)>,
    staged: Vec<(String, Option<String>)>,
    written: Vec<String>,
    reads: Vec<String>,
    options: Map<String, Value>,
    binding_errors: Vec<Diagnostic>,
    forced: HashSet<String>,
    natives: cli::Natives,
}

impl Host<'_> {
    fn is_build_info(&self, path: &str) -> bool {
        self.build_infos.contains(path) || path.to_ascii_lowercase().ends_with(".tsbuildinfo")
    }

    fn read_file(&mut self, path: &str) -> Value {
        let library = path.starts_with(&self.files.lib_dir);
        if self.phase == Phase::Build && !library {
            self.reads.push(path.to_string());
        }
        if !library && !self.is_build_info(path) {
            // Before it is read, to tell whether it changed after.
            self.first_reads
                .entry(path.to_string())
                .or_insert_with(|| handover::seen("readFile", Path::new(path)));
        }
        if self.is_build_info(path) {
            // What this build wrote so far, though not on disk yet.
            let staged = self.staged.iter().rev().find(|(file, _)| file == path);
            let text = match staged {
                Some((_, Some(text))) => Some(text.clone()),
                Some((_, None)) => return json!({ "kind": "missing" }),
                None if self.forced.contains(path) => return json!({ "kind": "missing" }),
                None => fs::read_to_string(path).ok(),
            };
            return match text.and_then(|text| served_build_info(&text, self.rewrite_operators)) {
                Some(text) => value(text),
                None => use_os(),
            };
        }
        // A config as the build's parse read it, and not as it may be now.
        if let Some(text) = self.config_files.get(path) {
            return match text.clone().or_else(|| served_config(path)) {
                Some(text) => value(text),
                None => use_os(),
            };
        }
        if !self.files.is_user_source(path) {
            return use_os();
        }
        // Every program of a build reads a source as the build first read
        // it, so that what it writes, JavaScript and declarations alike,
        // comes from one text of it.
        let emitted = self.files.is_emitted_source(path);
        let Some(file) = self.files.get(path) else {
            return use_os();
        };
        match self.phase {
            Phase::Plain => return value(file.original.clone()),
            Phase::Runtime => {
                let text = file.original.clone();
                return self.runtime_text(path, text, emitted);
            }
            Phase::Build | Phase::Unsuppressed => {}
        }
        let Some(output) = &file.transformed else {
            return value(file.original.clone());
        };
        let mut text = output.text.clone();
        if !self.checked.contains(path) {
            self.checked
                .insert(path, file.original.clone(), output.clone());
        }
        if self.rewrite_operators && emitted {
            let original = file.original.clone();
            let options = self.file_options.get(path).cloned().unwrap_or_default();
            if let Some(Err(why)) = cli::runtime_rewrite(&original, path, &options, None) {
                // The compiler reports it, so it counts like any error.
                self.files.binding_errors.insert(path.to_string(), why);
                text.push_str(&format!("\n;{};", report::BINDING_MARKER));
            }
        }
        if self.phase == Phase::Unsuppressed {
            if let Some(neutral) = directives::neutralized(&text, path) {
                text = neutral;
            }
        }
        value(text)
    }

    /// What JavaScript is re-emitted from for a source whose `text` the build
    /// read: its runtime rewrite where it needs one and its helpers can be
    /// bound, and otherwise the text as it is.
    fn runtime_text(&mut self, path: &str, text: String, emitted: bool) -> Value {
        if !emitted {
            return value(text);
        }
        match cli::runtime_rewrite(&text, path, self.options, self.natives.get(path)) {
            Some(Ok(output)) => {
                let rewritten = output.text.clone();
                self.runtime.insert(path, text, output);
                value(rewritten)
            }
            Some(Err(message)) => {
                self.binding_errors.push(cli::binding_error(path, message));
                value(text)
            }
            None => value(text),
        }
    }

    fn write_file(&mut self, params: &Value) -> Value {
        let (Some(path), Some(data)) = (
            params.get("path").and_then(Value::as_str),
            params.get("data").and_then(Value::as_str),
        ) else {
            return use_os();
        };
        if self.is_build_info(path) {
            let marked = with_version(data, |version| {
                format!("{version}{}", mark(self.rewrite_operators))
            });
            self.staged.push((path.to_string(), marked));
            return written();
        }
        let mut output = Output {
            file: path.to_string(),
            text: data.to_string(),
            source: None,
        };
        // A source is read before anything is emitted from it, so until a
        // checked rewrite was read, JavaScript is the original's.
        let javascript_or_map =
            cli::is_javascript(path) || path.strip_suffix(".map").is_some_and(cli::is_javascript);
        if javascript_or_map && !self.checked.is_empty() {
            self.held.push(output);
            return json!({ "kind": "noop" });
        }
        self.checked.remap(&mut output, self.sources);
        if !self.checked.is_empty() {
            let before = fs::read(&output.file).ok();
            self.overwritten.push((output.file.clone(), before));
        }
        match cli::write_output(&output) {
            Ok(()) => {
                self.written.push(output.file);
                written()
            }
            // The compiler tries again, and reports why it cannot.
            Err(_) => use_os(),
        }
    }
}

/// The answer to a write tsover did on the compiler's behalf.
fn written() -> Value {
    json!({ "kind": "value", "value": null })
}

impl Callbacks for Host<'_> {
    fn call(&mut self, method: &str, params: &Value) -> Value {
        match method {
            "readFile" => match params.as_str() {
                Some(path) => self.read_file(path),
                None => use_os(),
            },
            "writeFile" => self.write_file(params),
            _ => use_os(),
        }
    }
}

/// A project and what its `tsconfig.json` says.
#[derive(Clone)]
struct Project {
    config: String,
    definition: Option<Value>,
    /// Referenced config files.
    references: Vec<String>,
    /// Whether the config has errors of its own.
    config_errors: bool,
    /// Where the project's build info goes.
    build_info: Option<String>,
    /// The directories its `include` patterns start from.
    include_directories: Vec<String>,
    /// The configs its parse read: its own and those it extends.
    configs: Vec<String>,
}

impl Project {
    /// A config with references and no files of its own.
    fn is_solution(&self) -> bool {
        !self.references.is_empty() && self.root_files().is_empty()
    }

    fn root_files(&self) -> Vec<String> {
        self.definition
            .as_ref()
            .map(|definition| cli::as_strings(definition.get("rootFiles")))
            .unwrap_or_default()
    }

    fn options(&self) -> Map<String, Value> {
        self.definition
            .as_ref()
            .and_then(|definition| definition.get("compilerOptions")?.as_object().cloned())
            .unwrap_or_default()
    }

    /// The directories the project writes its outputs to: its output
    /// directories, or without them those of its root files.
    fn output_roots(&self) -> Vec<PathBuf> {
        output_roots(&self.options(), &self.root_files())
    }

    /// The directories its writer locks ([`cli::lock_directories`]).
    fn lock_directories(&self) -> Vec<PathBuf> {
        let directory = Path::new(&self.config).parent().unwrap_or(Path::new("."));
        cli::lock_directories(directory, &self.options(), directory)
    }
}

/// The directories a program with `options` and `root_files` writes its
/// outputs to: its output directories, or without them those of its root
/// files, next to which its outputs go.
pub fn output_roots(options: &Map<String, Value>, root_files: &[String]) -> Vec<PathBuf> {
    let configured: Vec<PathBuf> = ["outDir", "declarationDir"]
        .iter()
        .filter_map(|key| options.get(*key)?.as_str())
        .map(PathBuf::from)
        .collect();
    if !configured.is_empty() {
        return configured;
    }
    let mut roots: Vec<PathBuf> = root_files
        .iter()
        .filter_map(|file| Some(Path::new(file).parent()?.to_path_buf()))
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// Where a project reference points: a config file, or a directory with one.
fn resolve_config(path: &str, base: &str) -> String {
    let joined = Path::new(base).join(path);
    let normalized = cli::normalize_path(&joined);
    if normalized.to_ascii_lowercase().ends_with(".json") {
        normalized
    } else {
        format!("{}/tsconfig.json", normalized.trim_end_matches('/'))
    }
}

/// Whether the compiler reading `path` while parsing a config reads a
/// config: the config itself or one it extends.
fn is_config_read(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".json") && !lower.ends_with("package.json")
}

/// The configs read so far, each with its text as the build's parse read
/// it, which the rest of the build is given in its place, so that the
/// whole build follows one text of it. `None` for a config this build has
/// not read, or could not.
type ConfigTexts = HashMap<String, Option<String>>;

/// Answers the reads of config parsing: reads each config once per build,
/// noting what it was like just before, and hides its legacy lib entry.
struct ConfigReads<'a> {
    configs: &'a mut ConfigTexts,
    /// The configs this parse read, in order.
    read: &'a mut Vec<String>,
    /// What each file read was like just before the build first read it.
    first_reads: &'a mut HashMap<String, String>,
    /// Set once a config with the legacy entry was read.
    legacy_lib: &'a mut bool,
}

impl Callbacks for ConfigReads<'_> {
    fn call(&mut self, method: &str, params: &Value) -> Value {
        match (method, params.as_str()) {
            ("readFile", Some(path)) if is_config_read(path) => {
                self.read.push(path.to_string());
                if let Some(Some(text)) = self.configs.get(path) {
                    return value(text.clone());
                }
                self.first_reads
                    .entry(path.to_string())
                    .or_insert_with(|| handover::seen("readFile", Path::new(path)));
                let Ok(text) = report::read_source(path) else {
                    self.configs.insert(path.to_string(), None);
                    return use_os();
                };
                let text = match without_tsover_lib(&text) {
                    Some(text) => {
                        *self.legacy_lib = true;
                        text
                    }
                    None => text,
                };
                self.configs.insert(path.to_string(), Some(text.clone()));
                value(text)
            }
            _ => use_os(),
        }
    }
}

pub struct Outcome {
    pub status: i32,
    pub diagnostics: Vec<Diagnostic>,
}

impl Outcome {
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }
}

/// The orchestrator's counts, for `--diagnostics`.
#[derive(Default)]
struct Statistics {
    projects: u64,
    built: u64,
    timestamp_updates: u64,
}

impl Statistics {
    fn add(&mut self, statistics: Option<&Value>) {
        let count = |key: &str| {
            statistics
                .and_then(|statistics| statistics.get(key))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        // Every request counts the projects it looks at.
        self.projects = self.projects.max(count("Projects"));
        self.built += count("ProjectsBuilt");
        self.timestamp_updates += count("TimestampUpdates");
    }

    fn lines(&self) -> Vec<(String, String)> {
        [
            ("Projects in scope", self.projects),
            ("Projects built", self.built),
            ("Timestamps only updates", self.timestamp_updates),
        ]
        .iter()
        .map(|(name, count)| (name.to_string(), count.to_string()))
        .collect()
    }
}

/// The files of the program the build info at `path` describes, as it
/// lists them, by their full names. `None` when it lists none, as build
/// info without `incremental` does.
fn program_files(path: &str) -> Option<HashSet<String>> {
    let directory = Path::new(path).parent().unwrap_or(Path::new(""));
    let text = fs::read_to_string(path).ok()?;
    let info = serde_json::from_str::<Value>(&text).ok()?;
    let names = cli::as_strings(info.get("fileNames"));
    if names.is_empty() {
        return None;
    }
    Some(
        names
            .iter()
            .map(|name| cli::normalize_path(&directory.join(name)))
            .collect(),
    )
}

/// Writes build info where the compiler would: through a link to the file
/// the link names, and never over a file that cannot be written. Where the
/// directory allows, the new text replaces the old in one step, keeping the
/// file's permissions, so the file is never seen half written; elsewhere it
/// is written in place, as the compiler writes it.
fn commit_build_info(path: &str, text: &str) -> Result<(), Diagnostic> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let result =
        target
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| match fs::metadata(&target) {
                Ok(metadata) if metadata.permissions().readonly() => fs::write(&target, text),
                existing => replace_file(&target, text, existing.ok().map(|m| m.permissions()))
                    .or_else(|_| fs::write(&target, text)),
            });
    result.map_err(|error| cli::write_error(cli::describe_write_error(path, &error)))
}

/// Replaces `path` with `text` in one step, with `permissions` if given.
fn replace_file(path: &Path, text: &str, permissions: Option<fs::Permissions>) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tsover-{}", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let result = fs::write(&temporary, text)
        .and_then(|()| permissions.map_or(Ok(()), |p| fs::set_permissions(&temporary, p)))
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// The last text staged for each path, in the order paths were first staged.
fn latest(staged: Vec<(String, Option<String>)>) -> Vec<(String, Option<String>)> {
    let mut latest: Vec<(String, Option<String>)> = Vec::new();
    for (path, text) in staged {
        match latest.iter_mut().find(|(known, _)| *known == path) {
            Some(entry) => entry.1 = text,
            None => latest.push((path, text)),
        }
    }
    latest
}

/// A build orchestrator for the command line `root_names`.
fn create_orchestrator(session: &mut Session, root_names: &[String]) -> Result<Value, String> {
    let created = session.api.request(
        "createBuildOrchestrator",
        json!({ "rootNames": root_names }),
    )?;
    created
        .get("buildOrchestratorID")
        .filter(|id| id.is_u64())
        .cloned()
        .ok_or_else(|| api::malformed("createBuildOrchestrator"))
}

pub struct Builder {
    session: Session,
    orchestrator: Value,
    /// The orchestrator's command line.
    root_names: Vec<String>,
    pub flags: Flags,
    rewrite_operators: bool,
    /// Rebuild each project from scratch: `--force` with per-project requests.
    force_each: bool,
    /// Rebuild each project from scratch in the next build only.
    force_next: bool,
    /// The projects of the current build, upstream first.
    order: Vec<Project>,
    build_infos: HashSet<String>,
    /// The configs read so far, and the configs they extend, with the text
    /// the current build's parse read ([`ConfigTexts`]).
    config_files: ConfigTexts,
    sources: SourceDirs,
    /// The files the builds so far read, outside the compiler's libs. A
    /// build that finds a project up to date reads nothing of it, yet what
    /// an earlier build read of it still decides whether it is.
    reads: BTreeSet<String>,
    writes: Vec<String>,
    statistics: Statistics,
    /// Whether a config of the build has the legacy `"tsover"` lib entry,
    /// which only tsover hides from the compiler.
    legacy_lib: bool,
    /// The build order and whether it has a cycle, as read to decide
    /// whether the build needs tsover, for the build that follows at once.
    decided: Option<(Vec<Project>, bool)>,
    /// Build info this build rebuilds that tsover wrote in the other mode.
    other_mode: HashSet<String>,
    /// The files of the build's programs, once they were found not to need
    /// tsover.
    plain_names: Option<Vec<String>>,
    /// The compiler options of the project each root file belongs to.
    file_options: HashMap<String, Map<String, Value>>,
    /// Each file the current build read, with what it was like
    /// ([`handover::seen`]) just before the build first read it.
    first_reads: HashMap<String, String>,
    /// Build info of projects the next build rebuilds from scratch
    /// ([`Builder::invalidate`]).
    force_once: HashSet<String>,
}

impl Builder {
    pub fn start(
        upstream: &Upstream,
        args: &[String],
        flags: Flags,
        rewrite_operators: bool,
        remember: Remember,
    ) -> Result<Self, String> {
        Self::start_with(
            upstream,
            args,
            flags,
            rewrite_operators,
            remember,
            |_| {},
            api::never,
        )
    }

    /// [`Builder::start`], calling `started` as soon as the compiler runs and
    /// giving up once `cancelled` says so.
    pub fn start_with(
        upstream: &Upstream,
        args: &[String],
        flags: Flags,
        rewrite_operators: bool,
        remember: Remember,
        started: impl FnOnce(api::Stopper),
        cancelled: api::Cancelled,
    ) -> Result<Self, String> {
        let callbacks = ["readFile", "writeFile"];
        let mut session = Session::start_with(upstream, &callbacks, remember, started, cancelled)?;
        // The orchestrator parses the command line itself. Watching is done
        // here: the orchestrator's own watch loop would never return. When
        // projects are built one request at a time, each request would force
        // a rebuild of everything upstream again, so forcing is done here too;
        // whether they are is only known once their configs are read.
        let force_each = flags.has("--force");
        let mut args = without_value_flags(&without_flag(args, &["--watch", "-w"]), PROFILE_FLAGS);
        if force_each {
            args = without_flag(&args, &["--force", "-f"]);
        }
        // `--build` itself goes along: stock `tsc` hands the parser its whole
        // command line, and the flag decides whether projects that are not
        // incremental get build info.
        let mut root_names = vec!["--build".to_string()];
        root_names.extend(args);
        let orchestrator = create_orchestrator(&mut session, &root_names)?;
        Ok(Self {
            session,
            orchestrator,
            root_names,
            flags,
            rewrite_operators,
            force_each,
            force_next: false,
            order: Vec::new(),
            build_infos: HashSet::new(),
            config_files: ConfigTexts::new(),
            sources: SourceDirs::default(),
            reads: BTreeSet::new(),
            writes: Vec::new(),
            statistics: Statistics::default(),
            legacy_lib: false,
            decided: None,
            other_mode: HashSet::new(),
            file_options: HashMap::new(),
            plain_names: None,
            first_reads: HashMap::new(),
            force_once: HashSet::new(),
        })
    }

    /// Whether the stock compiler answers for this build on its own: when
    /// `--locale` names no locale, which only its command line rejects, and
    /// when no program of the build needs tsover. Fails for output tsover
    /// cannot produce for a build that does.
    pub fn stock_answers(&mut self) -> Result<bool, String> {
        if self.rejects_locale()? || !self.needs_tsover()? {
            return Ok(true);
        }
        // Watching has no end to write profiles at.
        let watched_profile =
            (self.flags.has("--watch") && self.flags.profile_dir.is_some()).then_some("pprofDir");
        let configured = self.order.iter().find_map(|project| {
            let options = project.options();
            UNAVAILABLE_CONFIG_OPTIONS
                .iter()
                .find(|(flag, option)| self.flags.asks(flag, option, &options))
                .map(|(_, option)| *option)
        });
        let locale = self
            .flags
            .locale
            .as_deref()
            .filter(|locale| !cli::is_english(locale))
            .map(|_| "locale");
        match self
            .flags
            .unavailable
            .or(watched_profile)
            .or(configured)
            .or(locale)
        {
            Some(option) => Err(cli::unavailable(option)),
            None => Ok(false),
        }
    }

    /// The directory `--pprofDir` names, absolute.
    fn profile_dir(&self) -> Option<String> {
        let dir = self.flags.profile_dir.as_ref()?;
        Some(cli::normalize_path(&Path::new(self.cwd()).join(dir)))
    }

    /// Starts the compiler's CPU profile for `--pprofDir`, which the API
    /// takes the way the command line does.
    pub fn start_profile(&mut self) -> Result<(), String> {
        if let Some(dir) = self.profile_dir() {
            self.session
                .api
                .request("startCPUProfile", json!({ "dir": dir }))?;
        }
        Ok(())
    }

    /// Writes the profiles `--pprofDir` asked for and says where, like the
    /// compiler does.
    pub fn finish_profile(&mut self, out: &mut impl Write) -> Result<(), String> {
        let Some(dir) = self.profile_dir() else {
            return Ok(());
        };
        let file = |method: &str, answer: Value| {
            answer
                .get("file")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| api::malformed(method))
        };
        let memory = self
            .session
            .api
            .request("saveHeapProfile", json!({ "dir": dir }))?;
        let memory = file("saveHeapProfile", memory)?;
        let cpu = self.session.api.request("stopCPUProfile", Value::Null)?;
        let cpu = file("stopCPUProfile", cpu)?;
        writeln!(out, "Memory profile: {memory}\nCPU profile: {cpu}")
            .map_err(|error| error.to_string())
    }

    pub fn cwd(&self) -> &str {
        &self.session.cwd_text
    }

    /// Whether `--locale` names no locale. The orchestrator ignores it; the
    /// stock command line rejects it.
    pub fn rejects_locale(&mut self) -> Result<bool, String> {
        let Some(locale) = self.flags.locale.clone() else {
            return Ok(false);
        };
        let response = self.session.api.request(
            "parseCommandLine",
            json!({ "commandLine": ["--locale", locale] }),
        )?;
        Ok(!api::diagnostics("parseCommandLine", response.get("errors"))?.is_empty())
    }

    /// Whether any program of the build needs tsover (see
    /// [`cli::needs_tsover`]), or a config needs its legacy lib entry
    /// hidden. The programs are made in one request, without being checked.
    pub fn needs_tsover(&mut self) -> Result<bool, String> {
        let (order, cyclic) = self.build_order()?;
        self.prepare(&order)?;
        self.decided = Some((order.clone(), cyclic));
        // Root files decide most builds without making any program.
        let roots: Vec<String> = order.iter().flat_map(Project::root_files).collect();
        if self.legacy_lib || cli::needs_tsover(&mut self.session.files, &roots) {
            self.session.api.take_lookups();
            return Ok(true);
        }
        let definitions: Vec<Value> = order
            .iter()
            .filter_map(|project| project.definition.clone())
            .collect();
        if definitions.is_empty() {
            return Ok(false);
        }
        let mut scratch = Scratch::default();
        let (api, mut host) = Self::host(
            &mut self.session,
            Phase::Plain,
            &self.build_infos,
            &self.config_files,
            &self.sources,
            &self.file_options,
            &mut scratch,
            &mut self.first_reads,
            self.rewrite_operators,
        );
        let response = api.request_with(
            "createSnapshot",
            json!({ "createPrograms": definitions }),
            &mut host,
        )?;
        let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
        let handles: Vec<Value> = response
            .get("projects")
            .and_then(Value::as_array)
            .map(|projects| {
                projects
                    .iter()
                    .filter_map(|project| project.get("handle").cloned())
                    .collect()
            })
            .unwrap_or_default();
        let mut names = Vec::new();
        for handle in &handles {
            names.extend(source_file_names(&mut self.session.api, &snapshot, handle)?);
        }
        self.release(snapshot);
        let needs_tsover = cli::needs_tsover(&mut self.session.files, &names);
        match needs_tsover {
            true => {
                self.session.api.take_lookups();
            }
            false => self.plain_names = Some(names),
        }
        Ok(needs_tsover)
    }

    /// What the finding that no program of the build needs tsover rests on
    /// ([`handover::Known`]), once it was found: every look the compiler
    /// took at the disk to make the programs.
    pub fn plain_evidence(&mut self) -> Option<handover::Evidence> {
        self.plain_names.as_ref()?;
        let order = self
            .decided
            .as_ref()
            .map_or(&self.order, |(order, _)| order);
        let written = order.iter().flat_map(Project::output_roots).collect();
        let locks = match self.flags.has("--dry") {
            true => Vec::new(),
            false => order.iter().flat_map(Project::lock_directories).collect(),
        };
        Some(handover::Evidence {
            lookups: self.session.api.take_lookups(),
            written,
            locks,
        })
    }

    /// The projects named on the command line, as config files.
    fn root_projects(&self) -> Vec<String> {
        let projects = if self.flags.projects.is_empty() {
            vec![".".to_string()]
        } else {
            self.flags.projects.clone()
        };
        projects
            .iter()
            .map(|project| resolve_config(project, &self.session.cwd_text))
            .collect()
    }

    fn load_project(&mut self, config: &str) -> Result<Project, String> {
        // A config that appears changes the build as much as one that changed.
        self.session
            .api
            .note_lookup("fileExists", Path::new(config));
        self.first_reads
            .entry(config.to_string())
            .or_insert_with(|| handover::seen("readFile", Path::new(config)));
        if !Path::new(config).is_file() {
            return Ok(Project {
                config: config.to_string(),
                definition: None,
                references: Vec::new(),
                config_errors: false,
                build_info: None,
                include_directories: Vec::new(),
                configs: vec![config.to_string()],
            });
        }
        let mut configs = Vec::new();
        let response = self.session.api.request_with(
            "parseConfigFile",
            json!({ "file": config }),
            &mut ConfigReads {
                configs: &mut self.config_files,
                read: &mut configs,
                first_reads: &mut self.first_reads,
                legacy_lib: &mut self.legacy_lib,
            },
        )?;
        if !configs.iter().any(|read| read == config) {
            configs.push(config.to_string());
        }
        let parsed = Parsed::from_response("parseConfigFile", &response)?;
        let directory = Path::new(config)
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        let references: Vec<_> = parsed
            .project_references
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("path").and_then(Value::as_str))
            .map(|path| resolve_config(path, &directory))
            .collect();
        // The command line's compiler options apply to every project.
        let mut options = parsed.options;
        for (key, value) in &self.flags.compiler_options {
            options.insert(key.clone(), value.clone());
        }
        // Build mode keeps build info for every project, incremental or not.
        let mut incremental = options.clone();
        incremental.insert("incremental".to_string(), json!(true));
        let build_info = self
            .session
            .api
            .request(
                "getTsBuildInfoEmitOutputFilePath",
                json!({ "compilerOptions": incremental }),
            )?
            .as_str()
            .map(|path| cli::normalize_path(Path::new(path)));
        let mut definition = json!({
            "rootFiles": parsed.file_names,
            "compilerOptions": options,
        });
        if !references.is_empty() {
            definition["options"] = json!({ "projectReferences": parsed.project_references });
            // Like the orchestrator, read what referenced projects built.
            definition["compilerOptions"]["disableSourceOfProjectReferenceRedirect"] = json!(true);
        }
        Ok(Project {
            config: config.to_string(),
            definition: Some(definition),
            references,
            config_errors: !parsed.errors.is_empty(),
            build_info,
            include_directories: cli::include_directories(Path::new(config), &parsed.raw)
                .iter()
                .map(|directory| directory.to_string_lossy().into_owned())
                .collect(),
            configs,
        })
    }

    /// The build order, upstream first, like the orchestrator computes it,
    /// and whether references form a cycle. The parse begins the build's
    /// one read of its files: each config is read anew ([`ConfigReads`]),
    /// as each file is stamped again just before it is read.
    fn build_order(&mut self) -> Result<(Vec<Project>, bool), String> {
        fn visit(
            builder: &mut Builder,
            config: String,
            seen: &mut HashSet<String>,
            visiting: &mut HashSet<String>,
            order: &mut Vec<Project>,
        ) -> Result<bool, String> {
            if !seen.insert(config.clone()) {
                return Ok(visiting.contains(&config));
            }
            visiting.insert(config.clone());
            let project = builder.load_project(&config)?;
            let mut cyclic = false;
            for reference in project.references.clone() {
                cyclic |= visit(builder, reference, seen, visiting, order)?;
            }
            visiting.remove(&config);
            order.push(project);
            Ok(cyclic)
        }
        self.first_reads.clear();
        for text in self.config_files.values_mut() {
            *text = None;
        }
        let mut seen = HashSet::new();
        let mut visiting = HashSet::new();
        let mut order = Vec::new();
        let mut cyclic = false;
        for config in self.root_projects() {
            cyclic |= visit(self, config, &mut seen, &mut visiting, &mut order)?;
        }
        Ok((order, cyclic))
    }

    /// The build order ([`Builder::build_order`]) from configs that held
    /// still before they were read ([`watch::settle`]) and did not change
    /// while they were: a config saved in place is empty for a moment, and
    /// a build that read it then would build with no options, into the
    /// sources' directories. A config that keeps changing is taken as the
    /// last try read it; the build is judged by it afterwards
    /// ([`Builder::stale_reads`]).
    fn settled_build_order(&mut self) -> Result<(Vec<Project>, bool), String> {
        let mut tries = 0;
        loop {
            let configs: Vec<PathBuf> = self
                .root_projects()
                .into_iter()
                .chain(self.config_files.keys().cloned())
                .map(PathBuf::from)
                .collect();
            watch::settle(&configs);
            let decided = self.build_order()?;
            tries += 1;
            if tries == PARSE_TRIES || self.stale_reads().is_empty() {
                return Ok(decided);
            }
        }
    }

    /// Takes in the projects of a build: where their build info and their
    /// source maps' sources are.
    fn prepare(&mut self, order: &[Project]) -> Result<(), String> {
        self.build_infos = order
            .iter()
            .filter_map(|project| project.build_info.clone())
            .collect();
        self.sources = SourceDirs::default();
        self.file_options.clear();
        for project in order {
            let options = project.options();
            let root_files = project.root_files();
            self.sources
                .add(&options, Some(&project.config), &root_files);
            for file in root_files {
                self.file_options.insert(file, options.clone());
            }
        }
        self.order = order.to_vec();
        Ok(())
    }

    /// The projects one build request looks at: `config` and everything it
    /// references, or the whole build.
    fn scope(&self, config: Option<&str>) -> Vec<Project> {
        let Some(config) = config else {
            return self.order.clone();
        };
        let mut wanted: HashSet<&str> = HashSet::from([config]);
        // Upstream comes first, so walking back finds every reference.
        for project in self.order.iter().rev() {
            if wanted.contains(project.config.as_str()) {
                wanted.extend(project.references.iter().map(String::as_str));
            }
        }
        self.order
            .iter()
            .filter(|project| wanted.contains(project.config.as_str()))
            .cloned()
            .collect()
    }

    /// The command line's compiler options, as flags.
    fn option_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for (option, value) in &self.flags.compiler_options {
            args.push(format!("--{option}"));
            args.push((value == &Value::Bool(true)).to_string());
        }
        args
    }

    /// Build info of `projects` that their build reads as missing, so that
    /// they are rebuilt from scratch: build info tsover did not write in
    /// this mode, and its own where outputs were replaced since it was
    /// written ([`writers`]). It stays on disk until the build replaces it.
    fn rebuilt_build_info(&mut self, projects: &[Project]) -> HashSet<String> {
        let mut rebuilt = HashSet::new();
        for project in projects {
            let Some(path) = &project.build_info else {
                continue;
            };
            let Ok(text) = fs::read_to_string(path) else {
                continue;
            };
            let current = is_own(&text, self.rewrite_operators)
                && writers::trusts(&project.output_roots(), path);
            if current {
                continue;
            }
            if is_own(&text, !self.rewrite_operators) {
                self.other_mode.insert(path.clone());
            }
            rebuilt.insert(path.clone());
        }
        rebuilt
    }

    /// Notes that the build info at `paths` no longer describes the outputs
    /// of its project, which this build began to replace and then failed
    /// with `error`; the error, with why that could not be noted if so.
    fn unfinished(&self, paths: impl IntoIterator<Item = String>, error: String) -> String {
        for path in paths {
            let Some(project) = self.project_of(&path) else {
                continue;
            };
            if let Err(note) = writers::unfinished(&project.output_roots(), &path) {
                return format!("{error}\n{note}");
            }
        }
        error
    }

    /// The project whose build info is at `path`.
    fn project_of(&self, path: &str) -> Option<&Project> {
        self.order
            .iter()
            .find(|project| project.build_info.as_deref() == Some(path))
    }

    /// The API exposes project order but no per-project freshness decisions.
    fn print_plan(&self, out: &mut impl Write, dry: bool) -> Result<(), String> {
        if self.flags.has("--quiet") {
            return Ok(());
        }
        let heading = if dry {
            "tsover dry run (no files written)"
        } else {
            "tsover build"
        };
        writeln!(out, "{heading} - project order").map_err(|error| error.to_string())?;
        for project in &self.order {
            let config = report::relative_path(&project.config, self.cwd());
            writeln!(out, "  {config}").map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Rebuilds each project from scratch in the next build, as `--force`
    /// does: a watcher's, once the compiler's looks at the disk see
    /// something else, which can change how imports resolve. A build
    /// finds a project up to date by the times of its files alone.
    pub fn force_next(&mut self) {
        self.force_next = true;
    }

    /// Starts over with a new orchestrator. One keeps what it parsed from
    /// build to build, and misses a file replaced by one with an older
    /// time.
    pub fn renew_orchestrator(&mut self) -> Result<(), String> {
        let renewed = create_orchestrator(&mut self.session, &self.root_names)?;
        let old = std::mem::replace(&mut self.orchestrator, renewed);
        self.session.api.request(
            "disposeBuildOrchestrator",
            json!({ "buildOrchestratorID": old }),
        )?;
        Ok(())
    }

    /// Records the compiler's looks at the disk from now on, with what
    /// `observe` sees of each, for a builder started with
    /// [`Remember::Yes`].
    pub fn record_lookups(&mut self, observe: api::Observe) {
        self.session.api.record_lookups(observe);
    }

    /// The compiler's looks at the disk since [`Builder::record_lookups`],
    /// with what each saw.
    pub fn take_lookups(&mut self) -> BTreeMap<api::Lookup, String> {
        self.session.api.take_lookups().unwrap_or_default()
    }

    /// The files the last build read that are no longer as they were just
    /// before it first read them, but for those it wrote itself: what it
    /// wrote and reported may come from more than one state of them.
    pub fn stale_reads(&self) -> Vec<String> {
        let written: HashSet<&String> = self.writes.iter().collect();
        let reads: Vec<(&String, &String)> = self
            .first_reads
            .iter()
            .filter(|(path, _)| !written.contains(path))
            .collect();
        let changed = cli::in_parallel(&reads, |(path, then)| {
            handover::seen("readFile", Path::new(path.as_str())) != **then
        });
        reads
            .into_iter()
            .zip(changed)
            .filter(|(_, changed)| *changed)
            .map(|((path, _), _)| path.clone())
            .collect()
    }

    /// Rebuilds from scratch in the next build each project whose program
    /// has one of `changed` other than its root files: as its build info
    /// lists it, or, where it lists only the root files (without
    /// `incremental`), as far as the builds so far read files. The orchestrator
    /// finds a project up to date by its root files alone, and would miss
    /// the change. So is each project whose config, or a config it
    /// extends, is among them: build info written after the config changed
    /// looks newer than it, and up to date.
    pub fn invalidate(&mut self, changed: &[String]) {
        if changed.is_empty() {
            return;
        }
        for project in &self.order {
            let Some(build_info) = &project.build_info else {
                continue;
            };
            let roots = project.root_files();
            let files = program_files(build_info);
            let holds = |file: &String| match &files {
                Some(files) => files.contains(file),
                None => self.reads.contains(file),
            };
            let reconfigured = project
                .configs
                .iter()
                .any(|config| changed.contains(config));
            if reconfigured
                || changed
                    .iter()
                    .any(|file| holds(file) && !roots.contains(file))
            {
                self.force_once.insert(build_info.clone());
            }
        }
    }

    /// Builds everything once. Diagnostics are printed as they come.
    pub fn build(&mut self, out: &mut impl Write) -> Result<Outcome, String> {
        let force = self.force_each || std::mem::take(&mut self.force_next);
        let force_once = std::mem::take(&mut self.force_once);
        self.session.files.clear();
        self.writes.clear();
        self.statistics = Statistics::default();
        // The order decided before is this build's while its configs are
        // still as that parse read them.
        let (order, cyclic) = match self.decided.take() {
            Some(decided) if self.stale_reads().is_empty() => decided,
            _ => self.settled_build_order()?,
        };
        self.prepare(&order)?;
        let directories: Vec<PathBuf> = order.iter().flat_map(Project::lock_directories).collect();
        let _locks = cli::lock_projects(&directories, self.session.cancelled)?;
        let verbose = self.flags.has("--verbose");
        if verbose {
            self.print_plan(out, false)?;
        }
        // A cycle is reported for the whole build, which then builds nothing.
        if !self.per_project(&order) || cyclic {
            let mut forced: HashSet<String> = order
                .iter()
                .filter_map(|project| project.build_info.clone())
                .filter(|build_info| force || force_once.contains(build_info))
                .collect();
            if !cyclic {
                forced.extend(self.rebuilt_build_info(&order));
            }
            let step = self.build_request(None, &[], forced)?;
            self.print_step(&step, false, out)?;
            return Ok(Outcome {
                status: step.status,
                diagnostics: step.diagnostics,
            });
        }

        let mut rebuilt = self.rebuilt_build_info(&order);
        let mut status = 0;
        let mut reported: Vec<Diagnostic> = Vec::new();
        let mut listed: HashSet<String> = HashSet::new();
        let mut failed: HashSet<&str> = HashSet::new();
        for project in &order {
            let solution = project.is_solution();
            if solution && !project.config_errors {
                // Nothing to build or report, and building would only check
                // what its references reported already.
                continue;
            }
            if !solution && self.flags.has("--stopbuildonerrors") {
                // A failed JavaScript write is only known to the middleware.
                if let Some(path) = project
                    .references
                    .iter()
                    .find(|config| failed.contains(config.as_str()))
                {
                    if verbose && !self.flags.has("--quiet") {
                        let relative = report::relative_path(&project.config, self.cwd());
                        let dependency = report::relative_path(path, self.cwd());
                        writeln!(
                            out,
                            "Skipping {relative} because {dependency} did not build successfully"
                        )
                        .map_err(|error| error.to_string())?;
                    }
                    failed.insert(&project.config);
                    status = status.max(1);
                    continue;
                }
            }
            let mut forced: HashSet<String> = project
                .build_info
                .iter()
                .filter(|build_info| force || force_once.contains(*build_info))
                .cloned()
                .collect();
            forced.extend(rebuilt.iter().cloned());
            let started = Instant::now();
            let mut step = self.build_request(Some(&project.config), &reported, forced)?;
            for path in &step.written {
                rebuilt.remove(path);
            }
            // An upstream project with errors is checked and emitted again by
            // every request that includes it; it was listed the first time.
            step.written.retain(|file| listed.insert(file.clone()));
            let root_files = project.root_files();
            let built = step.reads.iter().any(|read| root_files.contains(read));
            let options = project.options();
            let asks = |index: usize| {
                let (flag, option) = LIST_FLAGS[index];
                self.flags.asks(flag, option, &options)
            };
            let (list_files, explain_files, list_emitted) = (asks(0), asks(1), asks(2));
            let names = match &project.definition {
                Some(definition) if step.written.len() > 1 || (built && list_files) => {
                    self.source_order(definition)
                }
                _ => Vec::new(),
            };
            if step.written.len() > 1 {
                order_outputs(&mut step.written, &names);
            }
            self.print_step(&step, list_emitted, out)?;
            // The files of a program that was built, as stock `tsc` lists and
            // explains them.
            if built && list_files {
                for name in &names {
                    let name = self.session.stock_name(name);
                    writeln!(out, "{name}").map_err(|error| error.to_string())?;
                }
            }
            if built && explain_files {
                out.write_all(self.explain_files(project).as_bytes())
                    .map_err(|error| error.to_string())?;
            }
            let (flag, option) = CONFIGURED_STATISTICS;
            if built && self.flags.asks(flag, option, &options) {
                let statistics = self.statistics_of(project, started)?;
                cli::print_statistics(&statistics, out).map_err(|error| error.to_string())?;
            }
            if step.diagnostics.iter().any(Diagnostic::is_error) {
                failed.insert(&project.config);
            }
            status = status.max(step.status);
            reported.extend(step.diagnostics);
        }
        Ok(Outcome {
            status,
            diagnostics: reported,
        })
    }

    /// Build info `text` for `path`, marked with the mode of the JavaScript
    /// it calls current. A project that writes no JavaScript (`--noEmit`,
    /// `--emitDeclarationOnly`) leaves what an earlier build in the other
    /// mode wrote, so its build info keeps that build's mark, and only a
    /// build in that mode takes it. Declarations do not depend on the mode.
    fn mark_of_outputs(&self, path: &str, text: String) -> String {
        let writes_javascript = self
            .order
            .iter()
            .find(|project| project.build_info.as_deref() == Some(path))
            .and_then(|project| project.definition.as_ref()?.get("compilerOptions"))
            .and_then(Value::as_object)
            .is_none_or(|options| {
                !cli::is_true(options, "noEmit") && !cli::is_true(options, "emitDeclarationOnly")
            });
        let other = mark(!self.rewrite_operators);
        if writes_javascript || !self.other_mode.contains(path) {
            return text;
        }
        with_version(&text, |version| {
            let unmarked = version
                .strip_suffix(mark(self.rewrite_operators))
                .unwrap_or(version);
            format!("{unmarked}{other}")
        })
        .unwrap_or(text)
    }

    /// What `--explainFiles` prints for one project, from the stock
    /// compiler, which explains the program without building it.
    fn explain_files(&self, project: &Project) -> String {
        let mut command = Command::new(&self.session.compiler);
        command
            .args(["-p", &project.config, "--explainFiles", "--listFilesOnly"])
            .args(self.option_args());
        command
            .current_dir(self.cwd())
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    fn host<'a>(
        session: &'a mut Session,
        phase: Phase,
        build_infos: &'a HashSet<String>,
        config_files: &'a ConfigTexts,
        sources: &'a SourceDirs,
        file_options: &'a HashMap<String, Map<String, Value>>,
        scratch: &'a mut Scratch,
        first_reads: &'a mut HashMap<String, String>,
        rewrite_operators: bool,
    ) -> (&'a mut crate::api::Api, Host<'a>) {
        let Session { api, files, .. } = session;
        (
            api,
            Host {
                files,
                phase,
                build_infos,
                config_files,
                sources,
                checked: &mut scratch.checked,
                runtime: &mut scratch.runtime,
                held: &mut scratch.held,
                overwritten: &mut scratch.overwritten,
                staged: &mut scratch.staged,
                written: &mut scratch.written,
                reads: &mut scratch.reads,
                rewrite_operators,
                options: &scratch.options,
                binding_errors: &mut scratch.binding_errors,
                file_options,
                forced: &scratch.forced,
                natives: &scratch.natives,
                first_reads,
            },
        )
    }

    /// Creates a program for `definition` with the file system as `phase`
    /// sees it. Returns the snapshot and the program's handle.
    fn snapshot(
        &mut self,
        definition: &Value,
        phase: Phase,
        scratch: &mut Scratch,
    ) -> Result<(Value, Option<Value>), String> {
        scratch.options = definition
            .get("compilerOptions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let (api, mut host) = Self::host(
            &mut self.session,
            phase,
            &self.build_infos,
            &self.config_files,
            &self.sources,
            &self.file_options,
            scratch,
            &mut self.first_reads,
            self.rewrite_operators,
        );
        let response = api.request_with(
            "createSnapshot",
            json!({ "createPrograms": [definition] }),
            &mut host,
        )?;
        let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
        let handle = response
            .get("projects")
            .and_then(Value::as_array)
            .and_then(|projects| projects.first())
            .and_then(|project| project.get("handle"))
            .cloned();
        Ok((snapshot, handle))
    }

    /// Finds which operators of the rewritten files of the program of
    /// `definition` the builtin operator applies to
    /// ([`cli::Rewritten::find_natives`]), from a program of their
    /// check-mode rewrite.
    fn find_natives(
        &mut self,
        definition: &Value,
        natives: &mut cli::Natives,
    ) -> Result<(), String> {
        let mut scratch = Scratch::default();
        let (snapshot, handle) = self.snapshot(definition, Phase::Build, &mut scratch)?;
        let result = handle.map_or(Ok(()), |handle| {
            let api = &mut self.session.api;
            let names = source_file_names(api, &snapshot, &handle)?;
            scratch
                .checked
                .find_natives(api, &snapshot, &handle, &names, natives)
        });
        self.release(snapshot);
        result
    }

    /// Puts what a request's `diagnostics` say about each rewritten file
    /// with directives under the directives of its original text
    /// ([`cli::directed_diagnostics`]), from a check with the directives
    /// neutralized of each project the request built or reported on. The build itself
    /// checks the rewrites as they are: to the orchestrator, what a
    /// directive hides is no error, as it is to the compiler on the
    /// original text wherever the rewrite keeps the lines. Returns whether
    /// a failure the build did not count came to light.
    fn under_directives(
        &mut self,
        request: Option<&str>,
        scratch: &Scratch,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<bool, String> {
        let directed = scratch.checked.with_directives();
        if directed.is_empty() {
            return Ok(false);
        }
        // Projects built, and projects whose build info told of diagnostics
        // in those files again.
        let reported: HashSet<&String> = diagnostics
            .iter()
            .filter_map(|diagnostic| diagnostic.location.as_ref())
            .map(|location| &location.file)
            .filter(|file| directed.contains(file))
            .collect();
        let definitions: Vec<Value> = self
            .scope(request)
            .into_iter()
            .filter(|project| {
                let built = project
                    .build_info
                    .as_ref()
                    .is_some_and(|info| scratch.staged.iter().any(|(path, _)| path == info));
                built
                    || project
                        .root_files()
                        .iter()
                        .any(|file| reported.contains(file))
            })
            .filter_map(|project| project.definition)
            .collect();
        // What the second check can say again: the semantic diagnostics of
        // the text with directives neutralized, which include every
        // semantic diagnostic the build reported about these files.
        let mut replaceable = Vec::new();
        let mut covered: HashSet<String> = HashSet::new();
        let mut replacing = Vec::new();
        for definition in definitions {
            let checked = self.unsuppressed(&definition, &directed)?;
            let Some(Unsuppressed { files, raw }) = checked else {
                continue;
            };
            let options = definition["compilerOptions"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            replaceable.extend(report::convert_all(&raw, &mut self.session.files, true));
            covered.extend(files.iter().cloned());
            replacing.extend(cli::directed_diagnostics(
                &mut self.session.files,
                &scratch.checked,
                &files,
                cli::checking_of(&options),
                &raw,
            ));
        }
        // So do the compiler's unused directives in the checked rewrite,
        // which the second check finds in the text as written instead.
        // Declaration and other diagnostics it does not give stay as the
        // build reported them.
        let (removed, kept): (Vec<Diagnostic>, Vec<Diagnostic>) =
            diagnostics.drain(..).partition(|diagnostic| {
                replaceable.contains(diagnostic)
                    || (diagnostic.code == directives::UNUSED && cli::is_in(diagnostic, &covered))
            });
        *diagnostics = kept;
        let revealed = replacing
            .iter()
            .any(|diagnostic| diagnostic.fails() && !removed.contains(diagnostic));
        diagnostics.extend(replacing);
        Ok(revealed)
    }

    /// Drops the held JavaScript of every project of the request with
    /// `noEmitOnError` that `diagnostics` find errors in, and puts back
    /// what its other outputs replaced, as the compiler would have had it
    /// seen the errors. Whether any project was withheld.
    fn withhold_on_errors(
        &self,
        request: Option<&str>,
        diagnostics: &[Diagnostic],
        held: &mut Vec<Output>,
        overwritten: &[(String, Option<Vec<u8>>)],
        written: &mut Vec<String>,
    ) -> bool {
        let failing: HashSet<&String> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.fails())
            .filter_map(|diagnostic| Some(&diagnostic.location.as_ref()?.file))
            .collect();
        let roots: Vec<PathBuf> = self
            .scope(request)
            .into_iter()
            .filter(|project| cli::is_true(&project.options(), "noEmitOnError"))
            .filter(|project| {
                project
                    .root_files()
                    .iter()
                    .any(|file| failing.contains(file))
            })
            .flat_map(|project| project.output_roots())
            .collect();
        let inside = |file: &str| roots.iter().any(|root| Path::new(file).starts_with(root));
        held.retain(|output| !inside(&output.file));
        // The first write of a file found what was there before tsover.
        let mut restored: HashSet<&str> = HashSet::new();
        for (file, before) in overwritten.iter().filter(|(file, _)| inside(file)) {
            if restored.insert(file) {
                let _ = match before {
                    Some(bytes) => fs::write(file, bytes),
                    None => fs::remove_file(file),
                };
            }
        }
        written.retain(|file| !restored.contains(file.as_str()));
        !roots.is_empty()
    }

    /// What a check of the program of `definition` with the directives of
    /// its checked rewrites neutralized reports about those of `directed`
    /// it has: the files, and their semantic diagnostics as the compiler
    /// gives them. `None` when the program has syntactic, option or global
    /// diagnostics, which keep a build from checking it.
    fn unsuppressed(
        &mut self,
        definition: &Value,
        directed: &[String],
    ) -> Result<Option<Unsuppressed>, String> {
        let mut scratch = Scratch::default();
        let (snapshot, handle) = self.snapshot(definition, Phase::Unsuppressed, &mut scratch)?;
        let result = match handle {
            Some(handle) => self.unsuppressed_of(&snapshot, &handle, directed),
            None => Ok(None),
        };
        self.release(snapshot);
        result
    }

    fn unsuppressed_of(
        &mut self,
        snapshot: &Value,
        project: &Value,
        directed: &[String],
    ) -> Result<Option<Unsuppressed>, String> {
        let api = &mut self.session.api;
        let program = json!({ "snapshot": snapshot, "project": project });
        for method in [
            "getSyntacticDiagnostics",
            "getProgramDiagnostics",
            "getGlobalDiagnostics",
        ] {
            if !api::diagnostics(method, Some(&api.request(method, program.clone())?))?.is_empty() {
                return Ok(None);
            }
        }
        let files: Vec<String> = source_file_names(api, snapshot, project)?
            .into_iter()
            .filter(|name| directed.contains(name))
            .collect();
        if files.is_empty() {
            return Ok(None);
        }
        let mut params = program;
        params["files"] = json!(files);
        let response = api.request("getSemanticDiagnostics", params)?;
        let raw = api::diagnostics("getSemanticDiagnostics", Some(&response))?;
        Ok(Some(Unsuppressed { files, raw }))
    }

    fn release(&mut self, snapshot: Value) {
        if !snapshot.is_null() {
            let _ = self
                .session
                .api
                .request("release", json!({ "snapshot": snapshot }));
        }
    }

    /// The project's files in program order, which is the order stock `tsc`
    /// lists what it emitted. The orchestrator writes files in parallel.
    fn source_order(&mut self, definition: &Value) -> Vec<String> {
        let Ok((snapshot, handle)) =
            self.snapshot(definition, Phase::Plain, &mut Scratch::default())
        else {
            return Vec::new();
        };
        let names = match handle {
            Some(handle) => {
                source_file_names(&mut self.session.api, &snapshot, &handle).unwrap_or_default()
            }
            None => Vec::new(),
        };
        self.release(snapshot);
        names
    }

    /// One `build` request, for one project (and what it references) or
    /// everything. Diagnostics in `already_reported` were printed for an
    /// upstream project that the orchestrator checked again.
    ///
    /// Build info the compiler wrote is only put on disk once every file it
    /// describes is written; otherwise the build info at its path goes.
    fn build_request(
        &mut self,
        project: Option<&str>,
        already_reported: &[Diagnostic],
        forced: HashSet<String>,
    ) -> Result<Step, String> {
        let mut scratch = Scratch {
            forced,
            ..Scratch::default()
        };
        let mut params = json!({ "buildOrchestratorID": self.orchestrator });
        if let Some(project) = project {
            params["project"] = json!(project);
        }
        let answer = {
            let (api, mut host) = Self::host(
                &mut self.session,
                Phase::Build,
                &self.build_infos,
                &self.config_files,
                &self.sources,
                &self.file_options,
                &mut scratch,
                &mut self.first_reads,
                self.rewrite_operators,
            );
            api.request_with("build", params, &mut host)
        }
        .and_then(|response| {
            let status = response
                .get("status")
                .and_then(Value::as_i64)
                .ok_or_else(|| api::malformed("build"))?;
            let raw = api::diagnostics("build", response.get("diagnostics"))?;
            Ok((status as i32, raw, response.get("statistics").cloned()))
        });
        let (status, raw, statistics) = match answer {
            Ok(answer) => answer,
            Err(error) => {
                let staged = scratch.staged.into_iter().map(|(path, _)| path);
                return Err(self.unfinished(staged, error));
            }
        };
        self.statistics.add(statistics.as_ref());

        let raw_errors = raw
            .iter()
            .any(|diagnostic| diagnostic.get("category").and_then(Value::as_i64) == Some(1));
        let mut diagnostics = report::convert_all(&raw, &mut self.session.files, true);
        let revealed = match self.under_directives(project, &scratch, &mut diagnostics) {
            Ok(revealed) => revealed,
            Err(error) => {
                let staged = scratch.staged.into_iter().map(|(path, _)| path);
                return Err(self.unfinished(staged, error));
            }
        };
        report::sort_within_files(&mut diagnostics);
        diagnostics.dedup();
        // Errors about the checked rewrite that tsover explains away.
        let explained_away = raw_errors && !diagnostics.iter().any(Diagnostic::fails);
        for old in already_reported {
            if let Some(index) = diagnostics.iter().position(|new| new == old) {
                diagnostics.remove(index);
            }
        }
        let Scratch {
            checked,
            mut held,
            overwritten,
            staged,
            mut written,
            reads,
            ..
        } = scratch;
        // What tsover found under the directives decides, where it reveals
        // errors, that a project that emits nothing on errors emits nothing.
        let withheld = match revealed {
            true => self.withhold_on_errors(
                project,
                &diagnostics,
                &mut held,
                &overwritten,
                &mut written,
            ),
            false => false,
        };

        let replaced = if checked.is_empty() || held.is_empty() {
            Ok(Replaced::default())
        } else {
            self.replace_javascript(project, &checked, &mut held)
        };
        let Replaced {
            maps,
            unwritten,
            dropped,
            errors,
        } = match replaced {
            Ok(replaced) => replaced,
            Err(error) => {
                let staged = staged.into_iter().map(|(path, _)| path);
                return Err(self.unfinished(staged, error));
            }
        };
        // JavaScript that is not what the user's program means is never
        // written, and neither is build info that would call it current.
        // Nor is build info that calls a project free of the errors a
        // directive in the checked rewrite hid from the compiler.
        let mut complete = unwritten.is_empty() && errors.is_empty() && !revealed;
        diagnostics.extend(errors);
        let mut removed: Vec<(usize, bool)> = unwritten
            .iter()
            .map(|index| (*index, true))
            .chain(dropped.iter().map(|index| (*index, false)))
            .collect();
        removed.sort_unstable();
        for (index, unexplained) in removed.into_iter().rev() {
            let output = held.remove(index);
            if unexplained {
                diagnostics.push(cli::write_error(format!(
                    "Could not write file '{}': tsover could not tell which program it was emitted for.",
                    output.file
                )));
            }
        }
        for output in held.iter().chain(&maps) {
            match cli::write_output(output) {
                Ok(()) if !written.contains(&output.file) => written.push(output.file.clone()),
                Ok(()) => {}
                Err(error) => {
                    diagnostics.push(error);
                    complete = false;
                }
            }
        }
        // Build info that cannot be written stays as it was, like the
        // compiler leaves it, but no longer describes the outputs.
        for (path, text) in latest(staged) {
            let text = text.map(|text| self.mark_of_outputs(&path, text));
            let roots = self
                .project_of(&path)
                .map(Project::output_roots)
                .unwrap_or_default();
            let outputs = text
                .as_deref()
                .map(|text| writers::outputs_of(&path, text, &roots, &written))
                .unwrap_or_default();
            let committed = match text.filter(|_| complete) {
                Some(text) => {
                    commit_build_info(&path, &text).map_err(|error| diagnostics.push(error))
                }
                None => Err(()),
            };
            match (committed, self.project_of(&path)) {
                // A note that cannot be written leaves the build info
                // untrusted, and the project is built again next time.
                (Ok(()), Some(project)) => {
                    let _ = writers::committed(
                        &roots,
                        &path,
                        &project.root_files(),
                        &project.configs,
                        &self.first_reads,
                        &outputs,
                    );
                }
                (Err(()), Some(project)) => {
                    if let Err(error) = writers::unfinished(&project.output_roots(), &path) {
                        diagnostics.push(cli::write_error(error));
                    }
                }
                _ => {}
            }
            if committed.is_ok() {
                written.push(path);
            }
        }
        self.reads.extend(reads.iter().cloned());
        self.writes.extend(written.iter().cloned());

        let has_errors = diagnostics.iter().any(Diagnostic::fails);
        // A build that failed only for errors tsover explains away
        // succeeded, and one with errors tsover found itself failed. A build
        // whose outputs were skipped stays failed.
        let status = match status {
            _ if withheld && has_errors => 1,
            2 if explained_away && !has_errors => 0,
            0 if has_errors => 2,
            status => status,
        };
        Ok(Step {
            status,
            diagnostics,
            written,
            reads,
        })
    }

    /// Replaces JavaScript the orchestrator emitted from checked rewrites
    /// with what the compiler emits for the original text, or for the
    /// runtime rewrite with `--rewriteOperators`. Outputs are told apart by
    /// their file: every project of the request that has a rewritten source
    /// emits it again, so that a source two projects compile into different
    /// places is replaced in each. Held JavaScript that no project replaced
    /// and that carries the checker's scaffolding is reported back, never
    /// written.
    fn replace_javascript(
        &mut self,
        request: Option<&str>,
        checked: &Rewritten,
        held: &mut [Output],
    ) -> Result<Replaced, String> {
        let mut pending: HashMap<String, usize> = held
            .iter()
            .enumerate()
            .map(|(index, output)| (output.file.clone(), index))
            .collect();
        let mut replaced = Replaced::default();
        // Sources whose runtime helpers could not be bound get no JavaScript.
        let mut unbound: HashSet<String> = HashSet::new();
        let phase = if self.rewrite_operators {
            Phase::Runtime
        } else {
            Phase::Plain
        };
        let mut natives = cli::Natives::new();
        // The project a request is for comes last, and is the likeliest to
        // have been built.
        for project in self.scope(request).into_iter().rev() {
            if pending.is_empty() {
                break;
            }
            let Some(mut definition) = project.definition.clone() else {
                continue;
            };
            // The checked program decided whether there are errors; the
            // original operators are no reason to hold JavaScript back.
            definition["compilerOptions"]["noEmitOnError"] = json!(false);
            let unknown = project
                .root_files()
                .iter()
                .any(|root| checked.contains(root) && !natives.contains_key(root));
            if self.rewrite_operators && unknown {
                self.find_natives(&definition, &mut natives)?;
            }
            let mut scratch = Scratch {
                natives: std::mem::take(&mut natives),
                ..Scratch::default()
            };
            let snapshot = self.snapshot(&definition, phase, &mut scratch);
            natives = std::mem::take(&mut scratch.natives);
            let (snapshot, handle) = snapshot?;
            let runtime = scratch.runtime;
            for error in scratch.binding_errors {
                let Some(location) = &error.location else {
                    continue;
                };
                unbound.insert(location.file.clone());
                // The compiler reported it already, through the marker in the
                // text it checked.
                let reported = self
                    .session
                    .files
                    .binding_errors
                    .contains_key(&location.file);
                if !reported && !replaced.errors.contains(&error) {
                    replaced.errors.push(error);
                }
            }
            let result = (|| -> Result<(), String> {
                let Some(handle) = handle else {
                    return Ok(());
                };
                let names = source_file_names(&mut self.session.api, &snapshot, &handle)?;
                let rewritten: Vec<&String> =
                    names.iter().filter(|name| checked.contains(name)).collect();
                if rewritten.is_empty() {
                    return Ok(());
                }
                let response = self.session.api.request(
                    "getJavaScriptEmit",
                    json!({ "snapshot": snapshot, "project": handle, "files": rewritten }),
                )?;
                let outputs = outputs_of("getJavaScriptEmit", &response)?;
                let replacing: HashSet<String> = outputs
                    .iter()
                    .filter(|output| pending.contains_key(&output.file))
                    .map(|output| output.file.clone())
                    .collect();
                for mut output in outputs {
                    let unbound = output
                        .source
                        .as_ref()
                        .is_some_and(|source| unbound.contains(source));
                    runtime.remap(&mut output, &self.sources);
                    if let Some(index) = pending.remove(&output.file) {
                        if unbound {
                            // Its binding error says why.
                            replaced.dropped.push(index);
                        } else {
                            held[index].text = output.text;
                        }
                    } else if !unbound
                        && output
                            .file
                            .strip_suffix(".map")
                            .is_some_and(|javascript| replacing.contains(javascript))
                    {
                        replaced.maps.push(output);
                    }
                }
                Ok(())
            })();
            self.release(snapshot);
            result?;
        }
        // What is left came from sources that were not rewritten, unless it
        // is named like one that was and carries the checker's scaffolding.
        let rewritten: HashSet<&str> = checked.names().map(|name| base_stem(name)).collect();
        replaced
            .unwritten
            .extend(pending.into_values().filter(|index| {
                let output = &held[*index];
                rewritten.contains(base_stem(&output.file))
                    && transform::scaffolding(&output.text) > 0
            }));
        replaced.unwritten.sort_unstable();
        Ok(replaced)
    }

    /// Whether output has to be told apart per project: for the command
    /// line's flags, or for a list a project's own config asks for.
    fn per_project(&self, order: &[Project]) -> bool {
        self.flags.per_project()
            || order.iter().any(|project| {
                let options = project.options();
                LIST_FLAGS
                    .iter()
                    .chain([&CONFIGURED_STATISTICS])
                    .any(|(flag, option)| self.flags.asks(flag, option, &options))
            })
    }

    /// The statistics of the program of `project`, which was just built
    /// from `started` on, as far as the API has them, as `tsc -p` gives
    /// them for a config that asks for `diagnostics`
    /// ([`cli::program_statistics`]).
    fn statistics_of(
        &mut self,
        project: &Project,
        started: Instant,
    ) -> Result<Vec<(String, String)>, String> {
        let Some(definition) = &project.definition else {
            return Ok(Vec::new());
        };
        let (snapshot, handle) =
            self.snapshot(definition, Phase::Plain, &mut Scratch::default())?;
        let statistics = match handle {
            Some(project) => {
                let program = cli::Program {
                    snapshot: snapshot.clone(),
                    project,
                };
                let names = source_file_names(&mut self.session.api, &snapshot, &program.project)?;
                cli::program_statistics(&mut self.session, &program, &names, started)
            }
            None => Ok(Vec::new()),
        };
        self.release(snapshot);
        statistics
    }

    /// Prints a request's diagnostics, and the files it wrote when the
    /// command line asks for them or `list_emitted` says the project's
    /// config does.
    fn print_step(
        &mut self,
        step: &Step,
        list_emitted: bool,
        out: &mut impl Write,
    ) -> Result<(), String> {
        let quiet = self.flags.has("--quiet");
        let pretty = self.flags.pretty();
        let mut printer = Printer {
            files: &mut self.session.files,
            cwd: &self.session.cwd_text,
            pretty,
        };
        let result = (|| -> io::Result<()> {
            if !quiet {
                printer.print_all(&step.diagnostics, out)?;
            }
            if list_emitted || self.flags.has("--listemittedfiles") {
                for file in &step.written {
                    writeln!(out, "TSFILE: {file}")?;
                }
            }
            out.flush()
        })();
        result.map_err(|error| error.to_string())
    }

    /// The error summary after a build that is not watched, and the build's
    /// counts with `--diagnostics`.
    pub fn print_summary(&mut self, outcome: &Outcome, out: &mut impl Write) -> io::Result<()> {
        // Even `--quiet` ends with the error summary.
        if self.flags.pretty() {
            let errors: Vec<&Diagnostic> = outcome
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.is_error())
                .collect();
            let mut printer = Printer {
                files: &mut self.session.files,
                cwd: &self.session.cwd_text,
                pretty: true,
            };
            printer.summary(&errors, out)?;
        }
        if self.flags.has("--diagnostics") || self.flags.has("--extendeddiagnostics") {
            cli::print_statistics(&self.statistics.lines(), out)?;
        }
        out.flush()
    }

    /// What a rebuild could depend on.
    pub fn inputs(&self) -> Inputs {
        let mut inputs = Inputs::default();
        // The projects as the build read their configs: a config that
        // changed since is a change to watch for, not a new set of inputs.
        for project in &self.order {
            inputs.files.extend(project.configs.iter().cloned());
            if let Some(directory) = Path::new(&project.config).parent() {
                inputs
                    .directories
                    .push(directory.to_string_lossy().into_owned());
            }
            inputs
                .directories
                .extend(project.include_directories.iter().cloned());
            inputs.files.extend(project.root_files());
            let options = project.options();
            inputs.outputs.extend(
                ["outDir", "declarationDir"]
                    .iter()
                    .filter_map(|key| options.get(*key)?.as_str().map(str::to_string)),
            );
        }
        inputs.files.extend(self.config_files.keys().cloned());
        inputs
    }

    /// Files the builds so far read, outside the compiler's libs.
    pub fn read_files(&self) -> Vec<String> {
        self.reads.iter().cloned().collect()
    }

    /// Files the last build wrote.
    pub fn written_files(&self) -> Vec<String> {
        self.writes.clone()
    }
}

/// What a build depends on, for watch mode.
#[derive(Default)]
pub struct Inputs {
    /// Configs and project inputs.
    pub files: Vec<String>,
    /// The directories new inputs could appear in.
    pub directories: Vec<String>,
    /// Output directories among those, where they cannot.
    pub outputs: Vec<String>,
}

/// What [`Builder::replace_javascript`] did with held JavaScript.
#[derive(Default)]
struct Replaced {
    /// Source maps of replaced files, which replace the ones written while
    /// building.
    maps: Vec<Output>,
    /// Indices of held files that must not be written, in order.
    unwritten: Vec<usize>,
    /// Indices of held files of sources whose helpers cannot be bound, which
    /// their binding errors explain.
    dropped: Vec<usize>,
    /// Why some could not be replaced.
    errors: Vec<Diagnostic>,
}

struct Step {
    status: i32,
    diagnostics: Vec<Diagnostic>,
    written: Vec<String>,
    reads: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn orders_outputs_like_the_stock_compiler() {
        let mut written: Vec<String> = [
            "/p/out/index.d.ts",
            "/p/out/tsconfig.tsbuildinfo",
            "/p/out/index.js",
            "/p/out/util.js",
            "/p/out/util.js.map",
            "/p/out/index.js.map",
            "/p/out/util.d.ts",
        ]
        .map(str::to_string)
        .to_vec();
        let sources = ["/p/src/util.ts", "/p/src/index.ts"].map(str::to_string);
        order_outputs(&mut written, &sources);
        assert_eq!(
            written,
            [
                "/p/out/util.js.map",
                "/p/out/util.js",
                "/p/out/util.d.ts",
                "/p/out/index.js.map",
                "/p/out/index.js",
                "/p/out/index.d.ts",
                "/p/out/tsconfig.tsbuildinfo",
            ]
        );
    }

    #[test]
    fn marks_build_info_with_the_mode_that_wrote_it() {
        let text = r#"{"version":"7.1.2","root":[1]}"#;
        assert_eq!(
            with_version(text, |version| format!("{version}{REWRITE_MARK}")).unwrap(),
            r#"{"version":"7.1.2+tsover-rewriteOperators","root":[1]}"#
        );
        assert_eq!(with_version("[]", str::to_string), None);

        let read = |version: &str, rewrite| {
            served_build_info(&format!(r#"{{"version":"{version}"}}"#), rewrite).unwrap()
        };
        assert_eq!(read("7.1.2+tsover", false), r#"{"version":"7.1.2"}"#);
        assert_eq!(
            read("7.1.2+tsover-rewriteOperators", true),
            r#"{"version":"7.1.2"}"#
        );
        // Stock `tsc`'s, or the other mode's, is out of date.
        assert_eq!(read("7.1.2", false), r#"{"version":"7.1.2+stock"}"#);
        assert_eq!(read("7.1.2", true), r#"{"version":"7.1.2+stock"}"#);
        assert_eq!(
            read("7.1.2+tsover-rewriteOperators", false),
            r#"{"version":"7.1.2+tsover-rewriteOperators"}"#
        );
        assert_eq!(read("7.1.2+tsover", true), r#"{"version":"7.1.2+tsover"}"#);
    }

    #[test]
    fn hides_the_legacy_lib_entry_in_place() {
        let config = "{ \"compilerOptions\": { \"lib\": [\"ES2022\", \"tsover\"], \"x\": 1 } }";
        let clean = without_tsover_lib(config).unwrap();
        assert_eq!(clean.len(), config.len());
        let value: Value = serde_json::from_str(&clean).unwrap();
        assert_eq!(value["compilerOptions"]["lib"], json!(["ES2022"]));

        let first = "{\"compilerOptions\": {\"lib\": [\n  \"TSOVER\",\n  \"dom\"\n]}}";
        let value: Value = serde_json::from_str(&without_tsover_lib(first).unwrap()).unwrap();
        assert_eq!(value["compilerOptions"]["lib"], json!(["dom"]));
        assert_eq!(
            without_tsover_lib("{\"compilerOptions\": {\"lib\": [\"dom\"]}}"),
            None
        );
        assert_eq!(without_tsover_lib("{\"name\": \"tsover\"}"), None);
    }

    #[test]
    fn reads_configs_with_comments_like_the_compiler() {
        // Comments anywhere, single quotes and trailing commas.
        let config = "{\n  // options\n  \"compilerOptions\" /* here */ : {\n    'lib': [\"tsover\", /* x */ \"ES2022\",],\n  },\n}";
        let clean = without_tsover_lib(config).unwrap();
        assert_eq!(clean.len(), config.len());
        assert!(!clean.contains("tsover"), "{clean}");
        assert!(clean.contains("\"ES2022\""), "{clean}");
        // A comment that mentions the entry is not the entry.
        let commented = "{\"compilerOptions\": {\"lib\": [/* \"tsover\" */ \"dom\"]}}";
        assert_eq!(without_tsover_lib(commented), None);
    }

    #[test]
    fn leaves_lib_entries_outside_compiler_options_alone() {
        for text in [
            "{\"lib\": [\"tsover\"]}",
            "{\"compilerOptions\": {\"paths\": {\"lib\": [\"tsover\"]}}}",
            "{\"other\": {\"compilerOptions\": {\"lib\": [\"tsover\"]}}}",
            "[\"tsover\"]",
            "{\"compilerOptions\": {\"lib\": \"tsover\"}}",
        ] {
            assert_eq!(without_tsover_lib(text), None, "{text}");
        }
    }

    #[test]
    fn understands_build_flags() {
        let flags = Flags::parse(&strings(&[
            "a",
            "-v",
            "--pretty",
            "false",
            "--builders",
            "4",
            "b",
            "--force",
            "--sourceMap",
            "false",
        ]));
        assert_eq!(flags.projects, ["a", "b"]);
        assert!(flags.has("--verbose"));
        assert!(flags.has("--force"));
        assert!(!flags.pretty());
        assert!(!flags.unknown);
        assert_eq!(flags.compiler_options["sourceMap"], json!(false));
        assert!(Flags::parse(&strings(&["--bogus"])).unknown);
        assert!(Flags::parse(&strings(&["-d"])).has("--dry"));
        // A missing or malformed value is the stock compiler's to report.
        assert!(Flags::parse(&strings(&["--builders", "oops"])).unknown);
        assert!(Flags::parse(&strings(&["--checkers"])).unknown);
        let flags = Flags::parse(&strings(&["--locale", "pl", "--explainFiles"]));
        assert_eq!(flags.locale.as_deref(), Some("pl"));
        assert!(flags.per_project());
        let flags = Flags::parse(&strings(&["--generateTrace", "t", "--diagnostics"]));
        assert_eq!(flags.unavailable, Some("generateTrace"));
    }

    #[test]
    fn staged_build_info_keeps_the_last_text_per_file() {
        let staged = vec![
            ("a".to_string(), Some("1".to_string())),
            ("b".to_string(), None),
            ("a".to_string(), Some("2".to_string())),
        ];
        assert_eq!(
            latest(staged),
            [
                ("a".to_string(), Some("2".to_string())),
                ("b".to_string(), None)
            ]
        );
    }

    #[test]
    fn resolves_project_references() {
        assert_eq!(resolve_config("../a", "/p/b"), "/p/a/tsconfig.json");
        assert_eq!(
            resolve_config("../a/tsconfig.build.json", "/p/b"),
            "/p/a/tsconfig.build.json"
        );
    }
}
