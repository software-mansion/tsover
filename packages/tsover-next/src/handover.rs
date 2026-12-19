//! The front door for programs that do not need tsover: the stock compiler
//! answers them at the stock compiler's own cost.
//!
//! Whether a program needs tsover is known exactly only once its files are
//! known (see [`cli::needs_tsover`]), and learning them through the API costs
//! more than a warm stock run. So unless something cheap says the program
//! needs tsover, the stock compiler runs first, with its output held back
//! and with the list of the files it loaded added to it, and the decision is
//! taken from that list afterwards:
//!
//! - when the program does not need tsover, what the stock compiler printed
//!   is printed, without the lines tsover added, and its exit code is
//!   tsover's;
//! - when it does, nothing of it is printed, the build info it wrote is
//!   removed at once, and tsover compiles the program, which rewrites
//!   everything the stock compiler wrote. What the stock compiler wrote and
//!   tsover did not is removed afterwards ([`Leftovers`]).
//!
//! In build mode, a project that is up to date is not loaded, so it lists no
//! files. Its build info is decided instead ([`judge_build_info`]): build
//! info tsover wrote, with its mark, means tsover answers; stock build info is
//! read for the files it lists, once, and the result remembered.
//!
//! The cheap signals that send a program to tsover without a stock run only
//! save that run; they never decide that a program is plain.

use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use serde_json::{Map, Value};

use crate::build::Flags;
use crate::cli::{self, CommandLine};
use crate::report::{self, Files};
use crate::transform;
use crate::upstream;

/// The stock compiler, found without preparing tsover's overlay, which a
/// program that does not need tsover never uses.
pub struct Stock {
    pub compiler: PathBuf,
    /// Its lib directory, where the files it lists for a program's libs are.
    lib_dir: String,
    /// Where build info found plain is remembered ([`Verified`]).
    state: Option<PathBuf>,
}

impl Stock {
    pub fn find() -> Result<Self, String> {
        let compiler = upstream::find_stock_compiler()?;
        let lib_dir = compiler
            .parent()
            .map(|dir| dir.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        Ok(Self {
            compiler,
            lib_dir,
            state: upstream::state_dir("plain-build-info"),
        })
    }

    /// Files as the stock compiler names them.
    pub fn files(&self) -> Files {
        Files::new(self.lib_dir.clone())
    }
}

/// What the front door did.
pub enum Handover {
    /// The stock compiler answered, with this exit code.
    Answered(i32),
    /// tsover compiles.
    Takeover,
    /// tsover watches, after the stock compiler's watcher was stopped for a
    /// program that came to need tsover. `shown` says whether any of its
    /// compilations were shown.
    Resumed { shown: bool },
}

// --- Configs, read without the compiler --------------------------------------

/// What tsover needs of a config to find build info and references: its
/// compiler options, with paths absolute, and the configs it references.
/// Only configs the reader fully understands are read; anything else is
/// `None`, and tsover asks the compiler instead.
pub struct Config {
    pub path: PathBuf,
    pub options: Map<String, Value>,
    pub references: Vec<PathBuf>,
    /// Whether the config may have sources of its own: all but a solution,
    /// which names no files and includes none.
    pub has_sources: bool,
}

/// Options that name paths, resolved against the config that sets them.
const PATH_OPTIONS: &[&str] = &["outDir", "rootDir", "tsBuildInfoFile", "declarationDir"];

/// A config file named by a project argument: a directory means its
/// `tsconfig.json`.
pub fn config_file(project: &Path) -> PathBuf {
    if project.is_dir() {
        project.join("tsconfig.json")
    } else {
        project.to_path_buf()
    }
}

pub fn read_config(path: &Path) -> Option<Config> {
    let path = PathBuf::from(cli::normalize_path(
        &std::env::current_dir().ok()?.join(path),
    ));
    let directory = path.parent()?.to_path_buf();
    let value = read_jsonc(&path)?;
    let mut options = Map::new();
    let mut seen = HashSet::new();
    merge_extended(&value, &directory, &mut options, &mut seen, 0)?;
    own_options(&value, &directory, &mut options)?;
    let config_dir = directory.to_string_lossy().replace('\\', "/");
    for key in PATH_OPTIONS {
        if let Some(Value::String(text)) = options.get_mut(*key) {
            *text = text.replace("${configDir}", &config_dir);
        }
    }
    let references = match value.get("references") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let reference = item.get("path")?.as_str()?;
                Some(config_file(&directory.join(reference)))
            })
            .collect::<Option<_>>()?,
        Some(_) => return None,
    };
    let no_files = value
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let has_sources = !no_files || value.get("include").is_some() || value.get("extends").is_some();
    Some(Config {
        path,
        options,
        references,
        has_sources,
    })
}

/// The options of the configs `value` extends, in order, into `options`.
fn merge_extended(
    value: &Value,
    directory: &Path,
    options: &mut Map<String, Value>,
    seen: &mut HashSet<PathBuf>,
    depth: usize,
) -> Option<()> {
    let extends = match value.get("extends") {
        None => return Some(()),
        Some(Value::String(single)) => vec![single.as_str()],
        Some(Value::Array(items)) => items.iter().map(Value::as_str).collect::<Option<_>>()?,
        Some(_) => return None,
    };
    if depth > 32 {
        return None;
    }
    for reference in extends {
        let path = resolve_extends(directory, reference)?;
        if !seen.insert(path.clone()) {
            return None;
        }
        let base = read_jsonc(&path)?;
        let base_directory = path.parent()?;
        merge_extended(&base, base_directory, options, seen, depth + 1)?;
        own_options(&base, base_directory, options)?;
    }
    Some(())
}

/// The `compilerOptions` of one config, over `options`.
fn own_options(value: &Value, directory: &Path, options: &mut Map<String, Value>) -> Option<()> {
    let own = match value.get("compilerOptions") {
        None => return Some(()),
        Some(Value::Object(own)) => own,
        Some(_) => return None,
    };
    for (key, option) in own {
        let resolved = match (PATH_OPTIONS.contains(&key.as_str()), option) {
            (true, Value::String(text)) if !text.starts_with("${configDir}") => {
                Value::String(cli::normalize_path(&directory.join(text)))
            }
            _ => option.clone(),
        };
        options.insert(key.clone(), resolved);
    }
    Some(())
}

/// The config an `extends` entry names: a path, or a config in a package
/// found in `node_modules` from `directory` up. Packages that map their
/// configs through `exports` are not followed.
pub fn resolve_extends(directory: &Path, reference: &str) -> Option<PathBuf> {
    if reference.starts_with('.') || Path::new(reference).is_absolute() {
        let path = directory.join(reference);
        if path.is_file()
            || path
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            return Some(path);
        }
        let mut with_extension = path.into_os_string();
        with_extension.push(".json");
        return Some(PathBuf::from(with_extension));
    }
    directory.ancestors().find_map(|ancestor| {
        let base = ancestor.join("node_modules").join(reference);
        let mut with_extension = base.clone().into_os_string();
        with_extension.push(".json");
        let named = fs::read_to_string(base.join("package.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|package| Some(base.join(package.get("tsconfig")?.as_str()?)));
        [
            Some(base.clone()),
            Some(PathBuf::from(with_extension)),
            named,
            Some(base.join("tsconfig.json")),
        ]
        .into_iter()
        .flatten()
        .find(|candidate| candidate.is_file())
    })
}

/// `config` and the configs it extends, directly or not, as far as they can
/// be found.
pub fn config_chain(config: &Path) -> Vec<PathBuf> {
    let mut chain = vec![config.to_path_buf()];
    let mut index = 0;
    while let Some(path) = chain.get(index).cloned() {
        index += 1;
        let (Some(value), Some(directory)) = (read_jsonc(&path), path.parent()) else {
            continue;
        };
        let extends = match value.get("extends") {
            Some(Value::String(single)) => vec![single.as_str()],
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for reference in extends {
            match resolve_extends(directory, reference) {
                Some(base) if !chain.contains(&base) => chain.push(base),
                _ => {}
            }
        }
    }
    chain
}

/// A JSON file with comments and trailing commas, as configs are written.
fn read_jsonc(path: &Path) -> Option<Value> {
    let text = report::read_source(&path.to_string_lossy()).ok()?;
    serde_json::from_str(&without_comments(&text)).ok()
}

/// `text` without comments and trailing commas, which plain JSON does not
/// take. Strings are kept as they are.
fn without_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    // Where the last comma went, while only blanks followed it.
    let mut pending_comma: Option<usize> = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'"' => {
                pending_comma = None;
                let start = index;
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
                index = (index + 1).min(bytes.len());
                out.extend_from_slice(&bytes[start..index]);
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index += 2;
                continue;
            }
            b'}' | b']' => {
                if let Some(comma) = pending_comma.take() {
                    out[comma] = b' ';
                }
            }
            b',' => pending_comma = Some(out.len()),
            _ if byte.is_ascii_whitespace() => {}
            _ => pending_comma = None,
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Where the compiler keeps a project's build info, as
/// `getTsBuildInfoEmitOutputFilePath` computes it, for a project that keeps
/// one (`incremental` or `composite`, or any project of a build).
pub fn build_info_path(config: &Config, build_mode: bool) -> Option<PathBuf> {
    let options = &config.options;
    let keeps =
        build_mode || cli::is_true(options, "incremental") || cli::is_true(options, "composite");
    if !keeps {
        return None;
    }
    if let Some(path) = options.get("tsBuildInfoFile").and_then(Value::as_str) {
        return Some(PathBuf::from(path));
    }
    let stem = config.path.with_extension("");
    let extensionless = match options.get("outDir").and_then(Value::as_str) {
        Some(out_dir) => match options.get("rootDir").and_then(Value::as_str) {
            Some(root_dir) => Path::new(out_dir).join(stem.strip_prefix(root_dir).ok()?),
            None => Path::new(out_dir).join(stem.file_name()?),
        },
        None => stem,
    };
    let mut path = extensionless.into_os_string();
    path.push(".tsbuildinfo");
    Some(PathBuf::from(cli::normalize_path(Path::new(&path))))
}

/// Every project of a build, from its root configs through references.
/// `None` when a config cannot be read without the compiler.
pub fn build_projects(roots: &[PathBuf]) -> Option<Vec<Config>> {
    let mut pending: Vec<PathBuf> = roots.to_vec();
    let mut seen = HashSet::new();
    let mut projects = Vec::new();
    while let Some(path) = pending.pop() {
        let config = read_config(&path)?;
        if !seen.insert(config.path.clone()) {
            continue;
        }
        pending.extend(config.references.iter().cloned());
        projects.push(config);
    }
    Some(projects)
}

/// Whether a config keeps the legacy `"tsover"` entry in `lib`, which only
/// tsover takes.
fn has_legacy_lib(config: &Config) -> bool {
    config
        .options
        .get("lib")
        .and_then(Value::as_array)
        .is_some_and(|libs| {
            libs.iter().any(|lib| {
                lib.as_str()
                    .is_some_and(|lib| lib.eq_ignore_ascii_case("tsover"))
            })
        })
}

// --- Cheap signals ------------------------------------------------------------

/// The most source files read to look for a scope before a stock run; a
/// larger tree goes without the look.
const PRESCAN_LIMIT: usize = 4000;

/// Whether a source file under `directory` mentions a scope or the runtime,
/// which makes it likely that the program needs tsover. Outputs, hidden
/// directories and dependencies are not looked at. `None` past
/// [`PRESCAN_LIMIT`] files. Sources found to mention no scope are noted in
/// `files`, so that deciding the program later does not read them again.
fn mentions_tsover(directory: &Path, skip: &[PathBuf], files: &mut Files) -> Option<bool> {
    let sources = sources_under(directory, skip)?;
    let found = cli::in_parallel(&sources, |path| {
        let text = report::read_source(path).unwrap_or_default();
        (
            transform::may_contain_scope(&text),
            text.contains("tsover-runtime"),
        )
    });
    let mut mentions = false;
    for (path, (scope, runtime)) in sources.into_iter().zip(found) {
        mentions |= scope || runtime;
        if !scope {
            files.without_scopes.insert(path);
        }
    }
    Some(mentions)
}

/// The sources under `directory`, but for outputs, hidden directories and
/// dependencies. `None` past [`PRESCAN_LIMIT`] files.
fn sources_under(directory: &Path, skip: &[PathBuf]) -> Option<Vec<String>> {
    let mut pending = vec![directory.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    if !skip.iter().any(|skipped| path.starts_with(skipped)) {
                        pending.push(path);
                    }
                }
                Ok(_) if is_source_name(&name) => {
                    if sources.len() == PRESCAN_LIMIT {
                        return None;
                    }
                    sources.push(cli::normalize_path(&path));
                }
                _ => {}
            }
        }
    }
    Some(sources)
}

fn is_source_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .any(|extension| lower.ends_with(extension))
        && !lower.ends_with(".d.ts")
}

// --- Build info -----------------------------------------------------------------

/// What tsover knows of a project's build info before a stock run.
enum BuildInfo {
    /// None yet.
    Missing,
    /// The stock compiler's, for a program that does not need tsover.
    Plain,
    /// tsover's, or the stock compiler's for a program that needs tsover.
    NeedsTsover,
}

/// Decides a project's build info. tsover marks what it writes; the stock
/// compiler's is read for the files it lists, which are judged by
/// [`cli::needs_tsover`], and a build info found plain is remembered by its
/// size and time, so that it is read only once.
fn judge_build_info(files: &mut Files, path: &Path, verified: &Verified) -> BuildInfo {
    let Ok(metadata) = fs::metadata(path) else {
        return BuildInfo::Missing;
    };
    if verified.holds(path, &metadata) {
        return BuildInfo::Plain;
    }
    // tsover's own: tsover answers, whatever the program needs now.
    if build_info_head(path).is_some_and(|head| is_tsover_build_info(&head)) {
        return BuildInfo::NeedsTsover;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return BuildInfo::NeedsTsover;
    };
    let Some(names) = listed_in_build_info(path, &text) else {
        return BuildInfo::NeedsTsover;
    };
    if cli::needs_tsover(files, &names) {
        return BuildInfo::NeedsTsover;
    }
    verified.record(path, &metadata);
    BuildInfo::Plain
}

/// Whether build info is tsover's: its version, near the start, carries
/// tsover's mark.
fn is_tsover_build_info(head: &str) -> bool {
    head.contains("+tsover")
}

/// Whether the build info at `path` is tsover's.
pub fn is_tsover_build_info_file(path: &Path) -> bool {
    build_info_head(path).is_some_and(|head| is_tsover_build_info(&head))
}

/// The start of a build info file, where its version is.
fn build_info_head(path: &Path) -> Option<String> {
    let mut head = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(256)
        .read_to_end(&mut head)
        .ok()?;
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// The files a stock build info lists, absolute; `None` for build info tsover
/// wrote or cannot read.
fn listed_in_build_info(path: &Path, text: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let version = value.get("version")?.as_str()?;
    if version.contains('+') {
        return None;
    }
    let directory = path.parent()?;
    let names = value
        .get("fileNames")
        .or_else(|| value.get("root"))
        .and_then(Value::as_array)?;
    Some(
        names
            .iter()
            .filter_map(Value::as_str)
            .map(|name| cli::normalize_path(&directory.join(name)))
            .collect(),
    )
}

/// Build info found plain, by path, with its size and modification time, kept
/// in tsover's cache. Without a cache, nothing is remembered.
struct Verified {
    directory: Option<PathBuf>,
}

impl Verified {
    fn new(stock: &Stock) -> Self {
        Self {
            directory: stock.state.clone(),
        }
    }

    fn entry(&self, path: &Path) -> Option<PathBuf> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        Some(
            self.directory
                .as_ref()?
                .join(format!("{:016x}", hasher.finish())),
        )
    }

    fn stamp(metadata: &fs::Metadata) -> Option<String> {
        let modified = metadata
            .modified()
            .ok()?
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?;
        Some(format!("{} {}", metadata.len(), modified.as_nanos()))
    }

    fn holds(&self, path: &Path, metadata: &fs::Metadata) -> bool {
        let recorded = self
            .entry(path)
            .and_then(|entry| fs::read_to_string(entry).ok());
        recorded.is_some() && recorded == Self::stamp(metadata)
    }

    /// Whether `path` is as it was when it was found plain.
    fn holds_for(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|metadata| self.holds(path, &metadata))
    }

    /// Remembers `path`, if it is there, as plain.
    fn record_for(&self, path: &Path) {
        if let Ok(metadata) = fs::metadata(path) {
            self.record(path, &metadata);
        }
    }

    fn record(&self, path: &Path, metadata: &fs::Metadata) {
        if let (Some(entry), Some(stamp)) = (self.entry(path), Self::stamp(metadata)) {
            let _ = entry.parent().map(fs::create_dir_all);
            let _ = fs::write(entry, stamp);
        }
    }
}

// --- The held stock run -------------------------------------------------------

/// What a stock run printed, with the lines tsover added taken apart.
struct HeldRun {
    code: i32,
    /// What the user would have seen.
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// The files the compiler loaded, as `--listFiles` names them.
    listed: Vec<String>,
    /// What it wrote, as `--listEmittedFiles` names them.
    emitted: Vec<PathBuf>,
}

/// Runs the stock compiler with `args`, adding what tsover needs to know and
/// holding back what it prints. Colour is decided as the compiler decides it
/// for tsover's own output.
fn run_held(stock: &Stock, args: &[String], list: bool) -> io::Result<HeldRun> {
    let mut command = Command::new(&stock.compiler);
    command.args(args);
    let added_list = list && !cli::has_flag(args, &["--listfiles"]);
    let added_emitted = list && !cli::has_flag(args, &["--listemittedfiles"]);
    if added_list {
        command.arg("--listFiles");
    }
    if added_emitted {
        command.arg("--listEmittedFiles");
    }
    if !cli::has_flag(args, &["--pretty"]) {
        command.args([
            "--pretty",
            if report::default_pretty() {
                "true"
            } else {
                "false"
            },
        ]);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr_pipe = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let mut raw = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        pipe.read_to_end(&mut raw)?;
    }
    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    let mut stdout = Vec::with_capacity(raw.len());
    let mut listed = Vec::new();
    let mut emitted = Vec::new();
    // The configs of a reference cycle, one per line, belong to its message.
    let mut in_cycle = false;
    for line in raw.split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end_matches(['\r', '\n']);
        let is_path = is_listed_file(text);
        in_cycle = text.contains("TS6202") || (in_cycle && is_path);
        if let Some(file) = text.strip_prefix("TSFILE: ") {
            emitted.push(PathBuf::from(file));
            if added_emitted {
                continue;
            }
        } else if is_path && !in_cycle {
            listed.push(text.to_string());
            if added_list {
                continue;
            }
        }
        stdout.extend_from_slice(line);
    }
    Ok(HeldRun {
        code: status.code().unwrap_or(1),
        stdout,
        stderr,
        listed,
        emitted,
    })
}

/// Whether a line of output is a file `--listFiles` named: an absolute path
/// of a file, alone on its line.
pub fn is_listed_file(line: &str) -> bool {
    let bytes = line.as_bytes();
    let absolute = bytes.first() == Some(&b'/')
        || (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":/");
    absolute && Path::new(line).is_file()
}

impl HeldRun {
    fn print(&self) -> i32 {
        let _ = io::stdout().write_all(&self.stdout);
        let _ = io::stdout().flush();
        let _ = io::stderr().write_all(&self.stderr);
        self.code
    }

    /// Gives up what the run did for a program that needs tsover: what it
    /// wrote goes, build info included, so that tsover compiles everything
    /// again and writes all of it.
    fn give_up(self) -> Handover {
        for file in &self.emitted {
            let _ = fs::remove_file(file);
        }
        Handover::Takeover
    }
}

/// Whether the program a stock run loaded needs tsover. A run that stopped
/// before loading anything, over something it says about tsover (the legacy
/// `"tsover"` lib entry of a config tsover could not read), leaves the
/// decision to tsover.
fn loaded_needs_tsover(files: &mut Files, run: &HeldRun) -> bool {
    let mentions_tsover = || {
        [&run.stdout, &run.stderr]
            .iter()
            .any(|text| String::from_utf8_lossy(text).contains("tsover"))
    };
    (run.listed.is_empty() && run.code != 0 && mentions_tsover())
        || cli::needs_tsover(files, &run.listed)
}

// --- Front doors --------------------------------------------------------------

/// `tsc` without `--build` or `--watch`.
pub fn compile(stock: &Stock, line: &CommandLine) -> Handover {
    let words = &line.words;
    if line.rewrite_operators || cli::has_flag(words, &["--explainfiles"]) {
        return Handover::Takeover;
    }
    let config = compile_config(words).and_then(|path| read_config(&path));
    let mut files = stock.files();
    if config
        .as_ref()
        .is_some_and(|config| likely_needs_tsover(config, &mut files))
    {
        return Handover::Takeover;
    }
    let kept = config
        .as_ref()
        .and_then(|config| kept_build_info(config, words));
    let verified = Verified::new(stock);
    let directory = config
        .as_ref()
        .and_then(|config| config.path.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());
    let _locks = match cli::lock_projects(&Vec::from_iter(directory)) {
        Ok(locks) => locks,
        Err(error) => return refused(&error),
    };
    let run = match run_held(stock, &line.stock, true) {
        Ok(run) => run,
        Err(_) => return Handover::Takeover,
    };
    // A run that wrote nothing, not even its build info, compiled the
    // program that build info describes, which was found plain.
    let unchanged =
        run.emitted.is_empty() && kept.as_ref().is_some_and(|path| verified.holds_for(path));
    if !unchanged && loaded_needs_tsover(&mut files, &run) {
        return run.give_up();
    }
    if let Some(path) = &kept {
        verified.record_for(path);
    }
    Handover::Answered(run.print())
}

/// `tsc --watch` without `--build`: the stock compiler's watcher, under
/// supervision, unless something cheap says that the program needs tsover.
pub fn watch(stock: &Stock, line: &CommandLine) -> Handover {
    if line.rewrite_operators {
        return Handover::Takeover;
    }
    let config = compile_config(&line.words).and_then(|path| read_config(&path));
    if config.is_some_and(|config| likely_needs_tsover(&config, &mut stock.files())) {
        return Handover::Takeover;
    }
    match crate::watch::supervise(stock, &line.words, &line.stock) {
        crate::watch::Supervised::Exited(code) => Handover::Answered(code),
        crate::watch::Supervised::TakenOver { shown } => Handover::Resumed { shown },
    }
}

/// Whether something cheap says that a program needs tsover.
fn likely_needs_tsover(config: &Config, files: &mut Files) -> bool {
    if has_legacy_lib(config) {
        return true;
    }
    // Where `tsc -b` keeps the project's build info, which an incremental
    // compilation shares. tsover's own means tsover answers, also for a
    // program that no longer needs it: the build info has to go before the
    // stock compiler may write over what it describes. Stock build info
    // means a program that did not need tsover when it was written.
    if let Some(head) = build_info_path(config, true).and_then(|path| build_info_head(&path)) {
        return is_tsover_build_info(&head);
    }
    let directory = config.path.parent().unwrap_or(Path::new("."));
    mentions_tsover(directory, &output_directories(config), files) == Some(true)
}

/// Options on a command line that change where build info goes, or whether
/// there is any.
const BUILD_INFO_OPTIONS: &[&str] = &[
    "--incremental",
    "-i",
    "--composite",
    "--tsbuildinfofile",
    "--outdir",
    "--rootdir",
];

/// The build info an incremental compilation of `config` reads and writes,
/// when the command line leaves it where the config puts it.
fn kept_build_info(config: &Config, words: &[String]) -> Option<PathBuf> {
    if cli::has_flag(words, BUILD_INFO_OPTIONS) {
        return None;
    }
    build_info_path(config, false)
}

/// The config a compilation reads: the project it names, or the
/// `tsconfig.json` the compiler finds from the working directory. `None`
/// when files are named on the command line, told by a word that does not
/// follow a flag (one that does is taken for its value).
pub fn compile_config(args: &[String]) -> Option<PathBuf> {
    let mut project = None;
    let mut after_flag = false;
    for (index, argument) in args.iter().enumerate() {
        let flag = cli::normalized_flag(argument);
        match flag.as_str() {
            "-p" | "--project" => project = Some(PathBuf::from(args.get(index + 1)?)),
            "--ignoreconfig" => return None,
            _ if flag.starts_with('-') => {}
            _ if after_flag => {}
            _ => return None,
        }
        after_flag = flag.starts_with('-');
    }
    match project {
        Some(project) => Some(config_file(&project)),
        None => cli::find_config(&std::env::current_dir().ok()?),
    }
}

fn output_directories(config: &Config) -> Vec<PathBuf> {
    ["outDir", "declarationDir"]
        .iter()
        .filter_map(|key| config.options.get(*key)?.as_str().map(PathBuf::from))
        .collect()
}

/// `tsc --build` without `--watch`.
pub fn build(stock: &Stock, line: &CommandLine, flags: &Flags) -> Handover {
    if line.rewrite_operators {
        return Handover::Takeover;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let roots: Vec<PathBuf> = match flags.projects.is_empty() {
        true => vec![config_file(&cwd)],
        false => flags
            .projects
            .iter()
            .map(|project| config_file(&cwd.join(project)))
            .collect(),
    };
    let Some(configs) = build_projects(&roots) else {
        return Handover::Takeover;
    };
    let verified = Verified::new(stock);
    let mut files = stock.files();
    let mut build_infos = Vec::new();
    for config in &configs {
        if has_legacy_lib(config) {
            return Handover::Takeover;
        }
        let Some(path) = build_info_path(config, true) else {
            return Handover::Takeover;
        };
        match judge_build_info(&mut files, &path, &verified) {
            BuildInfo::NeedsTsover => return Handover::Takeover,
            // A solution has no sources to look at: those of its
            // references are theirs.
            BuildInfo::Missing if !config.has_sources => {}
            BuildInfo::Missing => {
                let directory = config.path.parent().unwrap_or(Path::new("."));
                if mentions_tsover(directory, &output_directories(config), &mut files) == Some(true)
                {
                    return Handover::Takeover;
                }
            }
            BuildInfo::Plain => {}
        }
        build_infos.push(path);
    }
    let dry = flags.has("--dry");
    let directories: Vec<PathBuf> = configs
        .iter()
        .filter(|_| !dry)
        .filter_map(|config| config.path.parent().map(Path::to_path_buf))
        .collect();
    let _locks = match cli::lock_projects(&directories) {
        Ok(locks) => locks,
        Err(error) => return refused(&error),
    };
    let run = match run_held(stock, &line.stock, !dry) {
        Ok(run) => run,
        Err(_) => return Handover::Takeover,
    };
    // Build info the reader missed that tsover wrote shows as a version
    // the stock compiler does not take.
    let foreign = String::from_utf8_lossy(&run.stdout).contains("+tsover");
    if foreign || loaded_needs_tsover(&mut files, &run) {
        return run.give_up();
    }
    for path in build_infos.iter().filter(|path| touched(&run, path)) {
        verified.record_for(path);
    }
    Handover::Answered(run.print())
}

/// The answer when what a build writes cannot be locked: nothing is written.
fn refused(error: &str) -> Handover {
    eprintln!("tsover: {error}");
    Handover::Answered(1)
}

/// Whether a run wrote `path`.
fn touched(run: &HeldRun, path: &Path) -> bool {
    let target = cli::normalize_path(path);
    run.emitted
        .iter()
        .any(|file| cli::normalize_path(file) == target)
}
