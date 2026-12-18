//! `tsc --build`, on top of the compiler's own build orchestrator.
//!
//! The API exposes the orchestrator stock `tsc -b` uses, so build order,
//! up-to-date checks, `.tsbuildinfo` files and stop-on-error behaviour are
//! upstream's. What tsover adds goes through file system callbacks:
//!
//! * Reads of user sources with an operator scope are answered with the
//!   checked rewrite, so the orchestrator type-checks and declares overloads.
//! * JavaScript written from such a file is held back and replaced by what
//!   the compiler emits for the original text (or for the runtime rewrite
//!   with `--rewriteOperators`), so output matches non-build mode. Held
//!   JavaScript that cannot be replaced is never written.
//! * `.d.ts.map` files are translated back to the original text.
//! * Build info carries tsover's mode after the compiler version, so neither
//!   stock `tsc` nor tsover in the other mode takes it for its own.
//! * A config's legacy `"tsover"` lib entry is hidden from the compiler.
//!
//! The orchestrator's console output never reaches the API client, so
//! diagnostics, `--verbose` status lines and summaries are printed here.
//! `--clean` and `--dry` touch no file contents and go to the stock compiler.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use serde_json::{json, Map, Value};

use crate::api::{self, Callbacks};
use crate::cli::{
    self, expand_response_files, normalized_flag, outputs_of, passthrough, source_file_names,
    take_rewrite_flag, without_flag, Output, Rewritten, Session, SourceDirs,
};
use crate::report::{self, Diagnostic, Files, Printer};
use crate::transform::{self, Mode};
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

/// Of those, the ones whose value is a number.
const NUMBER_FLAGS: &[&str] = &["--checkers", "--builders"];

/// The build command line, as far as tsover needs to understand it.
#[derive(Clone, Debug, Default)]
pub struct Flags {
    pub projects: Vec<String>,
    /// Boolean flags that were given, lowercased and in long form.
    set: HashSet<String>,
    pretty: Option<bool>,
    /// Compiler options the command line sets for every project.
    compiler_options: Map<String, Value>,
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
                match args.get(index) {
                    Some(value)
                        if !NUMBER_FLAGS.contains(&name.as_str())
                            || value.parse::<u32>().is_ok() =>
                    {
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
                flags.set.insert(long);
            } else {
                flags.set.remove(&long);
            }
        }
        flags
    }

    pub fn has(&self, long: &str) -> bool {
        self.set.contains(long)
    }

    pub fn pretty(&self) -> bool {
        self.pretty.unwrap_or_else(report::default_pretty)
    }

    /// Whether output has to be told apart per project, which takes one
    /// build request per project.
    pub fn per_project(&self) -> bool {
        self.has("--verbose") || self.has("--listemittedfiles") || self.has("--listfiles")
    }
}

pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    // The compiler reads response files itself, but tsover has to know what
    // is in them too: which projects to build, and its own flag.
    let args = expand_response_files(args);
    let (args, rewrite_operators) = take_rewrite_flag(&args);
    let flags = Flags::parse(&args);
    let mut stock = vec!["--build".to_string()];
    stock.extend(args.iter().cloned());
    // Unknown flags and help are the stock compiler's to report. `--clean`
    // only deletes outputs.
    if flags.unknown || flags.has("--help") || flags.has("--clean") {
        return passthrough(upstream, &stock);
    }
    if flags.has("--dry") {
        return dry_run(upstream, &args, flags, rewrite_operators, &stock);
    }
    if flags.has("--watch") {
        return watch::build(upstream, &args, &flags, rewrite_operators);
    }
    let mut builder = match Builder::start(upstream, &args, flags, rewrite_operators) {
        Ok(builder) => builder,
        Err(error) => {
            eprintln!("tsover: {error}");
            return 1;
        }
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match builder.build(&mut out) {
        Ok(outcome) => {
            let _ = builder.print_summary(&outcome, &mut out);
            outcome.status
        }
        Err(error) => {
            let _ = out.flush();
            eprintln!("tsover: {error}");
            1
        }
    }
}

/// `--dry` only looks at timestamps and build info, never at sources, so the
/// stock compiler answers. It is shown the build info as tsover reads it.
fn dry_run(
    upstream: &Upstream,
    args: &[String],
    flags: Flags,
    rewrite_operators: bool,
    stock: &[String],
) -> i32 {
    let view = Builder::start(upstream, args, flags, rewrite_operators).and_then(|mut builder| {
        let order = builder.build_order()?.0;
        builder.prepare(&order)?;
        Ok(builder.stock_view())
    });
    match view {
        Ok(view) => {
            let code = passthrough(upstream, stock);
            drop(view);
            code
        }
        Err(error) => {
            eprintln!("tsover: {error}");
            1
        }
    }
}

const OUTPUT_KINDS: &[&str] = &[".js.map", ".js", ".d.ts.map", ".d.ts"];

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
        let kind = OUTPUT_KINDS
            .iter()
            .position(|kind| file.to_ascii_lowercase().ends_with(kind));
        let Some(kind) = kind else {
            return (usize::MAX, usize::MAX);
        };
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
    let rest = text.strip_prefix(VERSION_PREFIX)?;
    let end = rest.find('"')?;
    Some(format!(
        "{VERSION_PREFIX}{}{}",
        edit(&rest[..end]),
        &rest[end..]
    ))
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

/// A config's text with `"tsover"` entries of its `lib` arrays blanked out,
/// along with a comma, so every other character keeps its position. The
/// entry used to name the fork's declarations, which every program has now;
/// left in, the compiler reports an unknown lib, and with `noEmitOnError`
/// that error alone stops all emit.
fn without_tsover_lib(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut bytes = text.as_bytes().to_vec();
    let mut changed = false;
    let mut search = 0;
    while let Some(found) = lower[search..].find("\"lib\"") {
        let mut index = search + found + "\"lib\"".len();
        search = index;
        let skip_space = |bytes: &[u8], mut index: usize| {
            while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
                index += 1;
            }
            index
        };
        index = skip_space(&bytes, index);
        if bytes.get(index) != Some(&b':') {
            continue;
        }
        index = skip_space(&bytes, index + 1);
        if bytes.get(index) != Some(&b'[') {
            continue;
        }
        let Some(length) = lower[index..].find(']') else {
            continue;
        };
        let end = index + length;
        let mut cursor = index;
        while let Some(found) = lower[cursor..end].find("\"tsover\"") {
            let start = cursor + found;
            let stop = start + "\"tsover\"".len();
            bytes[start..stop].fill(b' ');
            let after = skip_space(&bytes, stop);
            if bytes.get(after) == Some(&b',') {
                bytes[after] = b' ';
            } else if let Some(before) = bytes[index + 1..start]
                .iter()
                .rposition(|byte| !byte.is_ascii_whitespace())
            {
                if bytes[index + 1 + before] == b',' {
                    bytes[index + 1 + before] = b' ';
                }
            }
            changed = true;
            cursor = stop;
        }
        search = end;
    }
    changed.then(|| String::from_utf8(bytes).unwrap_or_else(|_| text.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The orchestrator is building: sources are checked rewrites.
    Build,
    /// JavaScript is re-emitted from the original text.
    Plain,
    /// JavaScript is re-emitted from the runtime rewrite.
    Runtime,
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
    sources: &'a SourceDirs,
    /// Files read with their checked rewrite, for `.d.ts.map` files.
    checked: &'a mut Rewritten,
    /// Runtime rewrites handed out while re-emitting JavaScript.
    runtime: &'a mut Rewritten,
    /// JavaScript that may have been emitted from rewritten text, held back
    /// until it is known whether to replace it.
    held: &'a mut Vec<Output>,
    /// Everything written, in order, for `--listEmittedFiles`.
    written: &'a mut Vec<String>,
    /// Everything read outside the compiler's libs, for watch mode.
    reads: &'a mut Vec<String>,
    /// Files tsover failed to write on the compiler's behalf.
    errors: &'a mut Vec<Diagnostic>,
    rewrite_operators: bool,
}

/// The parts of a [`Host`] that only matter while building.
#[derive(Default)]
struct Scratch {
    checked: Rewritten,
    runtime: Rewritten,
    held: Vec<Output>,
    written: Vec<String>,
    reads: Vec<String>,
    errors: Vec<Diagnostic>,
}

impl Host<'_> {
    fn is_build_info(&self, path: &str) -> bool {
        self.build_infos.contains(path) || path.to_ascii_lowercase().ends_with(".tsbuildinfo")
    }

    fn read_file(&mut self, path: &str) -> Value {
        if path.contains("tsover-runtime") && path.ends_with("/disable.d.ts") {
            self.files.disabled = true;
        }
        if self.phase == Phase::Build && !path.starts_with(&self.files.lib_dir) {
            self.reads.push(path.to_string());
        }
        if self.is_build_info(path) {
            return match fs::read_to_string(path)
                .ok()
                .and_then(|text| served_build_info(&text, self.rewrite_operators))
            {
                Some(text) => value(text),
                None => use_os(),
            };
        }
        if path.to_ascii_lowercase().ends_with(".json") {
            return match fs::read_to_string(path)
                .ok()
                .and_then(|text| without_tsover_lib(&text))
            {
                Some(text) => value(text),
                None => use_os(),
            };
        }
        if self.phase == Phase::Plain || !self.files.is_user_source(path) {
            return use_os();
        }
        if self.phase == Phase::Runtime {
            let Ok(text) = report::read_source(path) else {
                return use_os();
            };
            return match transform::transform(&text, path, Mode::Runtime) {
                Some(output) => {
                    let rewritten = output.text.clone();
                    self.runtime.insert(path, text, output);
                    value(rewritten)
                }
                None => use_os(),
            };
        }
        let Some(file) = self.files.get(path) else {
            return use_os();
        };
        match &file.transformed {
            Some(output) => {
                let text = output.text.clone();
                if !self.checked.contains(path) {
                    self.checked
                        .insert(path, file.original.clone(), output.clone());
                }
                value(text)
            }
            None => use_os(),
        }
    }

    fn write_file(&mut self, params: &Value) -> Value {
        let (Some(path), Some(data)) = (
            params.get("path").and_then(Value::as_str),
            params.get("data").and_then(Value::as_str),
        ) else {
            return use_os();
        };
        // JavaScript from a rewritten file always calls an operator helper.
        if self.phase == Phase::Build && cli::is_javascript(path) && data.contains("__tsover_") {
            self.written.push(path.to_string());
            self.held.push(Output {
                file: path.to_string(),
                text: data.to_string(),
                source: None,
            });
            return json!({ "kind": "noop" });
        }
        let is_map = path.to_ascii_lowercase().ends_with(".map");
        if !is_map && (self.is_build_info(path) || data.starts_with(VERSION_PREFIX)) {
            let marked = with_version(data, |version| {
                format!("{version}{}", mark(self.rewrite_operators))
            });
            if let Some(text) = marked {
                let output = Output {
                    file: path.to_string(),
                    text,
                    source: None,
                };
                match cli::write_output(&output) {
                    Ok(()) => self.written.push(output.file),
                    Err(error) => {
                        // Never leave build info stock `tsc` would trust.
                        let _ = fs::remove_file(path);
                        self.errors.push(error);
                    }
                }
                return json!({ "kind": "value", "value": null });
            }
        }
        if is_map && !self.checked.is_empty() {
            let mut output = Output {
                file: path.to_string(),
                text: data.to_string(),
                source: None,
            };
            self.checked.remap(&mut output, self.sources);
            if output.text != data && cli::write_output(&output).is_ok() {
                self.written.push(output.file);
                return json!({ "kind": "value", "value": null });
            }
            // Otherwise the compiler writes it, and reports a failure.
        }
        self.written.push(path.to_string());
        use_os()
    }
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
    /// The same references as status messages name them: their paths.
    reference_paths: Vec<String>,
    /// Whether the config has errors of its own.
    config_errors: bool,
    /// Where the project's build info goes.
    build_info: Option<String>,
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

pub struct Outcome {
    pub status: i32,
    pub diagnostics: Vec<Diagnostic>,
}

impl Outcome {
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }
}

/// Build info put on disk the way tsover reads it, for as long as a stock
/// compiler process looks at it, then put back byte for byte with its
/// modification time. Stock `tsc` takes no build info of tsover's for its
/// own, so this is the only way it can say what is up to date for tsover.
pub struct StockView {
    files: Vec<(PathBuf, Vec<u8>, SystemTime)>,
}

impl StockView {
    fn present<'a>(paths: impl IntoIterator<Item = &'a String>, rewrite_operators: bool) -> Self {
        let mut files = Vec::new();
        for path in paths {
            let path = PathBuf::from(path);
            let (Ok(bytes), Ok(modified)) = (
                fs::read(&path),
                fs::metadata(&path).and_then(|metadata| metadata.modified()),
            ) else {
                continue;
            };
            let Some(served) = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| served_build_info(text, rewrite_operators))
            else {
                continue;
            };
            if served.as_bytes() == bytes.as_slice() {
                continue;
            }
            if replace(&path, served.as_bytes(), modified).is_ok() {
                files.push((path, bytes, modified));
            } else {
                restore(&path, &bytes, modified);
            }
        }
        Self { files }
    }
}

fn replace(path: &Path, bytes: &[u8], modified: SystemTime) -> io::Result<()> {
    fs::write(path, bytes)?;
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(modified)
}

fn restore(path: &Path, bytes: &[u8], modified: SystemTime) {
    if replace(path, bytes, modified).is_err() {
        // Without its mark, the build info would pass for stock's.
        let _ = fs::remove_file(path);
    }
}

impl Drop for StockView {
    fn drop(&mut self) {
        for (path, bytes, modified) in &self.files {
            restore(path, bytes, *modified);
        }
    }
}

pub struct Builder {
    upstream_exe: PathBuf,
    session: Session,
    orchestrator: Value,
    pub flags: Flags,
    rewrite_operators: bool,
    /// Rebuild each project from scratch: `--force` with per-project requests.
    force_each: bool,
    /// The projects of the current build, upstream first.
    order: Vec<Project>,
    build_infos: HashSet<String>,
    sources: SourceDirs,
    reads: Vec<String>,
    writes: Vec<String>,
}

impl Builder {
    pub fn start(
        upstream: &Upstream,
        args: &[String],
        flags: Flags,
        rewrite_operators: bool,
    ) -> Result<Self, String> {
        Self::start_with(upstream, args, flags, rewrite_operators, |_| {})
    }

    /// [`Builder::start`], calling `started` as soon as the compiler runs.
    pub fn start_with(
        upstream: &Upstream,
        args: &[String],
        flags: Flags,
        rewrite_operators: bool,
        started: impl FnOnce(api::Stopper),
    ) -> Result<Self, String> {
        let mut session = Session::start_with(upstream, &["readFile", "writeFile"], started)?;
        // The orchestrator parses the command line itself. Watching is done
        // here: the orchestrator's own watch loop would never return. When
        // projects are built one request at a time, each request would force
        // a rebuild of everything upstream again, so forcing is done here too.
        let force_each = flags.per_project() && flags.has("--force");
        let mut args = without_flag(args, &["--watch", "-w"]);
        if force_each {
            args = without_flag(&args, &["--force", "-f"]);
        }
        // `--build` itself goes along: stock `tsc` hands the parser its whole
        // command line, and the flag decides whether projects that are not
        // incremental get build info.
        let mut root_names = vec!["--build".to_string()];
        root_names.extend(args);
        let created = session.api.request(
            "createBuildOrchestrator",
            json!({ "rootNames": root_names }),
        )?;
        let orchestrator = created
            .get("buildOrchestratorID")
            .filter(|id| id.is_u64())
            .cloned()
            .ok_or_else(|| api::malformed("createBuildOrchestrator"))?;
        Ok(Self {
            upstream_exe: upstream.exe.clone(),
            session,
            orchestrator,
            flags,
            rewrite_operators,
            force_each,
            order: Vec::new(),
            build_infos: HashSet::new(),
            sources: SourceDirs::default(),
            reads: Vec::new(),
            writes: Vec::new(),
        })
    }

    pub fn cwd(&self) -> &str {
        &self.session.cwd_text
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
        if !Path::new(config).is_file() {
            return Ok(Project {
                config: config.to_string(),
                definition: None,
                references: Vec::new(),
                reference_paths: Vec::new(),
                config_errors: false,
                build_info: None,
            });
        }
        let parsed = cli::parse_config_file(&mut self.session.api, config)?;
        let directory = Path::new(config)
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        let reference_paths: Vec<String> = parsed
            .project_references
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("path").and_then(Value::as_str))
                    .map(|path| cli::normalize_path(&Path::new(&directory).join(path)))
                    .collect()
            })
            .unwrap_or_default();
        let references = reference_paths
            .iter()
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
        if !reference_paths.is_empty() {
            definition["options"] = json!({ "projectReferences": parsed.project_references });
            // Like the orchestrator, read what referenced projects built.
            definition["compilerOptions"]["disableSourceOfProjectReferenceRedirect"] = json!(true);
        }
        Ok(Project {
            config: config.to_string(),
            definition: Some(definition),
            references,
            reference_paths,
            config_errors: !parsed.errors.is_empty(),
            build_info,
        })
    }

    /// The build order, upstream first, like the orchestrator computes it,
    /// and whether references form a cycle.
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
        let mut seen = HashSet::new();
        let mut visiting = HashSet::new();
        let mut order = Vec::new();
        let mut cyclic = false;
        for config in self.root_projects() {
            cyclic |= visit(self, config, &mut seen, &mut visiting, &mut order)?;
        }
        Ok((order, cyclic))
    }

    /// Takes in the projects of a build: where their build info and their
    /// source maps' sources are.
    fn prepare(&mut self, order: &[Project]) -> Result<(), String> {
        self.build_infos = order
            .iter()
            .filter_map(|project| project.build_info.clone())
            .collect();
        self.sources = SourceDirs::default();
        for project in order {
            self.sources.add(
                &project.options(),
                Some(&project.config),
                &project.root_files(),
            );
        }
        self.order = order.to_vec();
        Ok(())
    }

    /// The build's build info on disk as tsover reads it, until dropped.
    fn stock_view(&self) -> StockView {
        StockView::present(&self.build_infos, self.rewrite_operators)
    }

    fn status_line(&self, message: &str, out: &mut impl Write) -> io::Result<()> {
        if self.flags.has("--quiet") {
            return Ok(());
        }
        out.write_all(report::status(message, self.flags.pretty()).as_bytes())
    }

    /// Builds everything once. Diagnostics are printed as they come.
    pub fn build(&mut self, out: &mut impl Write) -> Result<Outcome, String> {
        self.session.files.clear();
        self.reads.clear();
        self.writes.clear();
        let (order, cyclic) = self.build_order()?;
        self.prepare(&order)?;
        let verbose = self.flags.has("--verbose");
        if verbose {
            let list: String = order
                .iter()
                .map(|project| {
                    format!(
                        "\r\n    * {}",
                        report::relative_path(&project.config, self.cwd())
                    )
                })
                .collect();
            self.status_line(&format!("Projects in this build: {list}"), out)
                .map_err(|error| error.to_string())?;
        }
        // A cycle is reported for the whole build, which then builds nothing.
        if !self.flags.per_project() || cyclic {
            let step = self.build_request(None, &[])?;
            self.print_step(&step, out)?;
            return Ok(Outcome {
                status: step.status,
                diagnostics: step.diagnostics,
            });
        }

        let mut status = 0;
        let mut reported: Vec<Diagnostic> = Vec::new();
        let mut listed: HashSet<String> = HashSet::new();
        // Projects that failed, and whether because of their own errors.
        let mut failed: HashMap<String, bool> = HashMap::new();
        for project in &order {
            let solution = project.is_solution();
            if solution && !project.config_errors {
                // Nothing to build or report, and building would only check
                // what its references reported already.
                continue;
            }
            if verbose && !solution && self.flags.has("--stopbuildonerrors") {
                // A dry run cannot know that an upstream project just failed.
                let blocker = project
                    .references
                    .iter()
                    .zip(&project.reference_paths)
                    .find_map(|(config, path)| failed.get(config).map(|own| (path, *own)));
                if let Some((path, own_errors)) = blocker {
                    let relative = report::relative_path(&project.config, self.cwd());
                    let dependency = report::relative_path(path, self.cwd());
                    let reason = if own_errors {
                        "has errors"
                    } else {
                        "was not built"
                    };
                    self.status_line(
                        &format!("Project '{relative}' can't be built because its dependency '{dependency}' {reason}"),
                        out,
                    )
                    .map_err(|error| error.to_string())?;
                    self.status_line(
                        &format!("Skipping build of project '{relative}' because its dependency '{dependency}' {reason}"),
                        out,
                    )
                    .map_err(|error| error.to_string())?;
                    failed.insert(project.config.clone(), false);
                    status = status.max(1);
                    continue;
                }
            }
            if verbose && !solution {
                for line in self.verbose_status(&project.config) {
                    self.status_line(&line, out)
                        .map_err(|error| error.to_string())?;
                }
            }
            if self.force_each {
                if let Some(path) = &project.build_info {
                    let _ = fs::remove_file(path);
                }
            }
            let mut step = self.build_request(Some(&project.config), &reported)?;
            // An upstream project with errors is checked and emitted again by
            // every request that includes it; it was listed the first time.
            step.written.retain(|file| listed.insert(file.clone()));
            let names = match &project.definition {
                Some(definition) if step.written.len() > 1 || self.flags.has("--listfiles") => {
                    self.source_order(definition)
                }
                _ => Vec::new(),
            };
            if step.written.len() > 1 {
                order_outputs(&mut step.written, &names);
            }
            self.print_step(&step, out)?;
            // The files of a program that was built, as stock `tsc` lists them.
            let root_files = project.root_files();
            if self.flags.has("--listfiles")
                && step.reads.iter().any(|read| root_files.contains(read))
            {
                for name in &names {
                    writeln!(out, "{name}").map_err(|error| error.to_string())?;
                }
            }
            if step.diagnostics.iter().any(Diagnostic::is_error) {
                failed.insert(project.config.clone(), true);
            }
            status = status.max(step.status);
            reported.extend(step.diagnostics);
        }
        Ok(Outcome {
            status,
            diagnostics: reported,
        })
    }

    fn host<'a>(
        session: &'a mut Session,
        phase: Phase,
        build_infos: &'a HashSet<String>,
        sources: &'a SourceDirs,
        scratch: &'a mut Scratch,
        rewrite_operators: bool,
    ) -> (&'a mut crate::api::Api, Host<'a>) {
        let Session { api, files, .. } = session;
        (
            api,
            Host {
                files,
                phase,
                build_infos,
                sources,
                checked: &mut scratch.checked,
                runtime: &mut scratch.runtime,
                held: &mut scratch.held,
                written: &mut scratch.written,
                reads: &mut scratch.reads,
                errors: &mut scratch.errors,
                rewrite_operators,
            },
        )
    }

    /// The project's files in program order, which is the order stock `tsc`
    /// lists what it emitted. The orchestrator writes files in parallel.
    fn source_order(&mut self, definition: &Value) -> Vec<String> {
        let mut scratch = Scratch::default();
        let (api, mut host) = Self::host(
            &mut self.session,
            Phase::Plain,
            &self.build_infos,
            &self.sources,
            &mut scratch,
            self.rewrite_operators,
        );
        let Ok(response) = api.request_with(
            "createSnapshot",
            json!({ "createPrograms": [definition] }),
            &mut host,
        ) else {
            return Vec::new();
        };
        let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
        let handle = response
            .get("projects")
            .and_then(Value::as_array)
            .and_then(|projects| projects.first())
            .and_then(|project| project.get("handle"))
            .cloned();
        let names = match handle {
            Some(handle) => {
                source_file_names(&mut self.session.api, &snapshot, &handle).unwrap_or_default()
            }
            None => Vec::new(),
        };
        if !snapshot.is_null() {
            let _ = self
                .session
                .api
                .request("release", json!({ "snapshot": snapshot }));
        }
        names
    }

    /// One `build` request, for one project (and what it references) or
    /// everything. Diagnostics in `already_reported` were printed for an
    /// upstream project that the orchestrator checked again.
    fn build_request(
        &mut self,
        project: Option<&str>,
        already_reported: &[Diagnostic],
    ) -> Result<Step, String> {
        let mut scratch = Scratch::default();
        let mut params = json!({ "buildOrchestratorID": self.orchestrator });
        if let Some(project) = project {
            params["project"] = json!(project);
        }
        let response = {
            let (api, mut host) = Self::host(
                &mut self.session,
                Phase::Build,
                &self.build_infos,
                &self.sources,
                &mut scratch,
                self.rewrite_operators,
            );
            api.request_with("build", params, &mut host)?
        };
        let mut status = response
            .get("status")
            .and_then(Value::as_i64)
            .ok_or_else(|| api::malformed("build"))? as i32;
        let raw = api::list(
            "build",
            response.get("diagnostics").cloned().unwrap_or(Value::Null),
        )?;

        let mut diagnostics = report::convert_all(&raw, &mut self.session.files, true);
        diagnostics.dedup();
        for old in already_reported {
            if let Some(index) = diagnostics.iter().position(|new| new == old) {
                diagnostics.remove(index);
            }
        }
        let Scratch {
            checked,
            mut held,
            mut written,
            reads,
            errors,
            ..
        } = scratch;
        diagnostics.extend(errors);

        if !held.is_empty() {
            let replaced = self.replace_javascript(&checked, &mut held, &mut diagnostics)?;
            let mut unwritten = HashSet::new();
            for (output, replaced) in held.iter().zip(replaced) {
                let result = if replaced {
                    cli::write_output(output)
                } else {
                    // The held text is only for the type checker. Writing it
                    // would ship code that does not run.
                    Err(cli::write_error(format!(
                        "Could not write file '{}': tsover cannot emit it from the original source.",
                        output.file
                    )))
                };
                if let Err(error) = result {
                    diagnostics.push(error);
                    unwritten.insert(output.file.clone());
                }
            }
            if !unwritten.is_empty() {
                // The build info written meanwhile says these were emitted.
                for path in written
                    .iter()
                    .filter(|path| self.build_infos.contains(*path))
                {
                    let _ = fs::remove_file(path);
                    unwritten.insert(path.clone());
                }
            }
            written.retain(|file| !unwritten.contains(file));
        }
        self.reads.extend(reads.iter().cloned());
        self.writes.extend(written.iter().cloned());

        let has_errors = diagnostics.iter().any(Diagnostic::is_error);
        // Errors the middleware explained away do not fail the build, and
        // errors it found itself do.
        if matches!(status, 1 | 2) && !has_errors {
            status = 0;
        } else if status == 0 && has_errors {
            status = 2;
        }
        Ok(Step {
            status,
            diagnostics,
            written,
            reads,
        })
    }

    /// Replaces JavaScript the orchestrator emitted from checked rewrites
    /// with what the compiler emits for the original text, or for the
    /// runtime rewrite with `--rewriteOperators`. Returns which of `held`
    /// were replaced.
    fn replace_javascript(
        &mut self,
        checked: &Rewritten,
        held: &mut [Output],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<Vec<bool>, String> {
        let mut pending: HashMap<String, usize> = held
            .iter()
            .enumerate()
            .map(|(index, output)| (output.file.clone(), index))
            .collect();
        let mut replaced = vec![false; held.len()];
        let phase = if self.rewrite_operators {
            Phase::Runtime
        } else {
            Phase::Plain
        };
        for project in self.order.clone() {
            if pending.is_empty() {
                break;
            }
            let Some(mut definition) = project.definition else {
                continue;
            };
            // The checked program decided whether there are errors; the
            // original operators are no reason to hold JavaScript back.
            definition["compilerOptions"]["noEmitOnError"] = json!(false);
            let mut scratch = Scratch::default();
            let (snapshot, handle) = {
                let (api, mut host) = Self::host(
                    &mut self.session,
                    phase,
                    &self.build_infos,
                    &self.sources,
                    &mut scratch,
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
                (snapshot, handle)
            };
            let runtime = scratch.runtime;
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
                    runtime.remap(&mut output, &self.sources);
                    if let Some(index) = pending.remove(&output.file) {
                        held[index].text = output.text;
                        replaced[index] = true;
                    } else if let Some(javascript) = output.file.strip_suffix(".map") {
                        // The map of a replaced file was written already.
                        if replacing.contains(javascript) {
                            if let Err(error) = cli::write_output(&output) {
                                diagnostics.push(error);
                            }
                        }
                    }
                }
                Ok(())
            })();
            if !snapshot.is_null() {
                let _ = self
                    .session
                    .api
                    .request("release", json!({ "snapshot": snapshot }));
            }
            result?;
        }
        Ok(replaced)
    }

    /// The `--verbose` status lines for one project.
    ///
    /// The orchestrator's own status lines never reach the API client. They
    /// come from the stock compiler instead: a dry build of the project tells
    /// why it is or is not up to date, given everything built before it.
    fn verbose_status(&self, config: &str) -> Vec<String> {
        let mut command = Command::new(&self.upstream_exe);
        command
            .args(["--build", config, "--verbose", "--dry", "--pretty", "false"])
            .current_dir(&self.session.cwd_text);
        for flag in ["--force", "--stopbuildonerrors"] {
            if self.flags.has(flag) {
                command.arg(flag);
            }
        }
        for (option, value) in &self.flags.compiler_options {
            command.arg(format!("--{option}"));
            command.arg(if value == &Value::Bool(true) {
                "true"
            } else {
                "false"
            });
        }
        let output = {
            let _view = self.stock_view();
            command.output()
        };
        let Ok(output) = output else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\u{1}");
        let relative = report::relative_path(config, &self.session.cwd_text);
        let mine = format!("Project '{relative}'");
        let mut lines = Vec::new();
        for block in text.split("\n\n") {
            let Some((_, message)) = block.split_once(" - ") else {
                continue;
            };
            let message = message.trim_end().replace('\u{1}', "\r\n");
            if message == format!("A non-dry build would build project '{config}'") {
                lines.push(format!("Building project '{relative}'..."));
            } else if message
                == format!(
                    "A non-dry build would update timestamps for output of project '{config}'"
                )
            {
                lines.push(format!(
                    "Updating output timestamps of project '{relative}'..."
                ));
            } else if message.starts_with(&mine)
                || message.starts_with(&format!("Skipping build of project '{relative}'"))
            {
                lines.push(message);
            }
        }
        lines
    }

    fn print_step(&mut self, step: &Step, out: &mut impl Write) -> Result<(), String> {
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
            if self.flags.has("--listemittedfiles") {
                for file in &step.written {
                    writeln!(out, "TSFILE: {file}")?;
                }
            }
            out.flush()
        })();
        result.map_err(|error| error.to_string())
    }

    /// The error summary after a build that is not watched.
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
        out.flush()
    }

    /// What a rebuild could depend on.
    pub fn inputs(&mut self) -> Result<Inputs, String> {
        let (order, _) = self.build_order()?;
        let mut inputs = Inputs::default();
        for project in order {
            inputs.files.push(project.config.clone());
            if let Some(directory) = Path::new(&project.config).parent() {
                inputs
                    .directories
                    .push(directory.to_string_lossy().into_owned());
            }
            inputs.files.extend(project.root_files());
            let options = project.options();
            inputs.outputs.extend(
                ["outDir", "declarationDir"]
                    .iter()
                    .filter_map(|key| options.get(*key)?.as_str().map(str::to_string)),
            );
        }
        Ok(inputs)
    }

    /// Files the last build read, outside the compiler's libs.
    pub fn read_files(&self) -> Vec<String> {
        self.reads.clone()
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

        let first = "{\"lib\": [\n  \"TSOVER\",\n  \"dom\"\n]}";
        let value: Value = serde_json::from_str(&without_tsover_lib(first).unwrap()).unwrap();
        assert_eq!(value["lib"], json!(["dom"]));
        assert_eq!(without_tsover_lib("{\"lib\": [\"dom\"]}"), None);
        assert_eq!(without_tsover_lib("{\"name\": \"tsover\"}"), None);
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
