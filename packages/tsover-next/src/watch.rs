//! `tsc --watch` and `tsc --build --watch`.
//!
//! Change detection polls modification times, which needs no dependency and
//! behaves the same on every platform. One compiler process serves every
//! rebuild. The watcher stops on SIGINT, SIGTERM, or when stdin is a pipe
//! that gets closed, and the compiler process goes with it, even in the
//! middle of a request.
//!
//! New files are found by listing the directories they could appear in,
//! whenever one of those directories changes.
//!
//! A program without operator scopes is watched by the stock compiler,
//! under supervision: each of its compilations is held back until the files
//! it loaded show that the program still does without tsover. Once a scope
//! or a `tsover-runtime` import appears, the stock watcher goes, unshown,
//! and tsover watches from there.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::api::Stopper;
use crate::build::{Builder, Flags, Inputs};
use crate::cli::handover;
use crate::cli::{self, Compilation, Compiled, Session};
use crate::report::{self, Diagnostic, CLEAR_SCREEN};
use crate::upstream::Upstream;

/// How often files are checked for changes.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

static STOP: AtomicBool = AtomicBool::new(false);

const STARTING: &str = "Starting compilation in watch mode...";
const CHANGE_DETECTED: &str = "File change detected. Starting incremental compilation...";

fn found(errors: usize) -> String {
    if errors == 1 {
        "Found 1 error. Watching for file changes.".to_string()
    } else {
        format!("Found {errors} errors. Watching for file changes.")
    }
}

#[cfg(unix)]
fn install_signal_handlers() {
    use std::os::raw::c_int;
    extern "C" fn on_signal(_: c_int) {
        STOP.store(true, Ordering::SeqCst);
    }
    extern "C" {
        fn signal(signal: c_int, handler: usize) -> usize;
    }
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        signal(SIGINT, on_signal as extern "C" fn(c_int) as usize);
        signal(SIGTERM, on_signal as extern "C" fn(c_int) as usize);
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

#[cfg(unix)]
fn stdin_is_pipe() -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata("/dev/fd/0").is_ok_and(|metadata| metadata.file_type().is_fifo())
}

#[cfg(windows)]
fn stdin_is_pipe() -> bool {
    use std::ffi::c_void;
    extern "system" {
        fn GetStdHandle(handle: u32) -> *mut c_void;
        fn GetFileType(file: *mut c_void) -> u32;
    }
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const FILE_TYPE_PIPE: u32 = 3;
    // SAFETY: both calls only inspect the process's own standard handle.
    unsafe { GetFileType(GetStdHandle(STD_INPUT_HANDLE)) == FILE_TYPE_PIPE }
}

#[cfg(not(any(unix, windows)))]
fn stdin_is_pipe() -> bool {
    false
}

/// Stops the watcher when stdin is a pipe and the other end closes it.
/// A terminal or the null device on stdin never stops it.
fn watch_stdin() {
    if !stdin_is_pipe() {
        return;
    }
    thread::spawn(|| {
        let mut buffer = [0u8; 4096];
        let mut stdin = io::stdin();
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        STOP.store(true, Ordering::SeqCst);
    });
}

fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Ends the compiler process once the watcher is asked to stop. A request
/// waiting for the compiler then fails at once, instead of keeping the
/// watcher alive for as long as the compiler takes, or forever.
fn stop_compiler_on_stop(stopper: Stopper) {
    thread::spawn(move || {
        while !stopped() {
            thread::sleep(Duration::from_millis(20));
        }
        stopper.stop();
    });
}

/// The exit code for a failure: none when it only came from stopping.
fn failed(error: &str) -> i32 {
    if stopped() {
        return 0;
    }
    eprintln!("tsover: {error}");
    1
}

/// Sleeps until the next poll, or returns `false` when asked to stop.
fn wait() -> bool {
    let deadline = Instant::now() + POLL_INTERVAL;
    while Instant::now() < deadline {
        if stopped() {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    !stopped()
}

type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    let metadata = fs::metadata(path).ok()?;
    Some((changed(&metadata)?, metadata.len()))
}

/// When a file last changed: its modification time, or on Unix its status
/// change time when later, which a rename sets. A file saved by writing a
/// copy and renaming it over the original keeps the copy's modification
/// time, which can be older than the compilation that missed it.
#[cfg(unix)]
fn changed(metadata: &fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let modified = metadata.modified().ok()?;
    let status = SystemTime::UNIX_EPOCH.checked_add(Duration::new(
        u64::try_from(metadata.ctime()).ok()?,
        u32::try_from(metadata.ctime_nsec()).ok()?,
    ));
    Some(status.map_or(modified, |status| status.max(modified)))
}

#[cfg(not(unix))]
fn changed(metadata: &fs::Metadata) -> Option<SystemTime> {
    metadata.modified().ok()
}

fn dir_stamp(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

/// A path as the compiler writes it, to compare with paths it reports.
fn key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Files whose appearance or disappearance can change a program: sources,
/// declarations, JavaScript and JSON. Their names are case-insensitive here.
fn is_input_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json",
    ]
    .iter()
    .any(|extension| lower.ends_with(extension))
}

/// The directories under some roots where new inputs could appear, and the
/// input-like files in them.
#[derive(Default, PartialEq, Eq)]
struct Listing {
    directories: BTreeSet<PathBuf>,
    files: BTreeSet<String>,
}

impl Listing {
    /// Lists `roots`, skipping dependencies, hidden directories and `skip`
    /// (output directories).
    fn scan(roots: &[PathBuf], skip: &[PathBuf]) -> Self {
        let mut listing = Self::default();
        for root in roots {
            listing.add(root, skip);
        }
        listing
    }

    fn add(&mut self, directory: &Path, skip: &[PathBuf]) {
        if skip.iter().any(|skipped| directory.starts_with(skipped))
            || self.directories.len() > 10_000
            || !self.directories.insert(directory.to_path_buf())
        {
            return;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                self.add(&entry.path(), skip);
            } else if is_input_like(&name) {
                self.files.insert(key(&entry.path()));
            }
        }
    }
}

/// What the watched files and directories were like just before a
/// compilation, to tell what changed while it ran.
struct Before {
    listing: Listing,
    stamps: BTreeMap<PathBuf, Stamp>,
}

/// What a compilation depended on, with the state it saw.
#[derive(Default)]
struct Watched {
    files: BTreeMap<PathBuf, Stamp>,
    roots: Vec<PathBuf>,
    skip: Vec<PathBuf>,
    listing: Listing,
    directories: BTreeMap<PathBuf, Option<SystemTime>>,
}

impl Watched {
    fn new(
        files: impl IntoIterator<Item = PathBuf>,
        roots: Vec<PathBuf>,
        skip: Vec<PathBuf>,
    ) -> Self {
        let files = files
            .into_iter()
            .map(|path| {
                let stamp = stamp(&path);
                (path, stamp)
            })
            .collect();
        let mut watched = Self {
            files,
            roots,
            skip,
            ..Self::default()
        };
        watched.adopt(watched.rescan());
        watched
    }

    fn rescan(&self) -> Listing {
        Listing::scan(&self.roots, &self.skip)
    }

    /// The state now, taken before the next compilation reads anything.
    fn before(&self) -> Before {
        Before {
            listing: self.rescan(),
            stamps: self
                .files
                .keys()
                .map(|path| (path.clone(), stamp(path)))
                .collect(),
        }
    }

    fn adopt(&mut self, listing: Listing) {
        self.directories = listing
            .directories
            .iter()
            .map(|path| (path.clone(), dir_stamp(path)))
            .collect();
        self.listing = listing;
    }

    /// Whether something changed while compiling, which started at
    /// `since`: a watched file, or an input-like file that appeared or
    /// disappeared since `before` was taken. Files the compilation wrote
    /// itself do not count. A file stamped in `before` changed if its stamp
    /// did; any other, and every file without `before`, if it changed after
    /// `since`.
    fn changed_since(
        &self,
        since: SystemTime,
        written: &HashSet<String>,
        before: Option<&Before>,
    ) -> bool {
        let recent = |path: &Path| {
            !written.contains(&key(path))
                && match before.and_then(|before| before.stamps.get(path)) {
                    Some(old) => stamp(path) != *old,
                    None => stamp(path).is_some_and(|(changed, _)| changed >= since),
                }
        };
        if self.files.keys().any(|path| recent(path)) {
            return true;
        }
        match before.map(|before| &before.listing) {
            Some(before) => {
                self.listing
                    .files
                    .difference(&before.files)
                    .any(|path| !written.contains(path))
                    || before
                        .files
                        .difference(&self.listing.files)
                        .any(|path| !written.contains(path))
            }
            None => self
                .listing
                .files
                .iter()
                .any(|path| recent(Path::new(path))),
        }
    }

    fn files_changed(&self) -> bool {
        self.files.iter().any(|(path, old)| stamp(path) != *old)
    }

    /// Whether an input-like file appeared or disappeared. A directory that
    /// only gained directories is watched from now on.
    fn listing_changed(&mut self) -> bool {
        if !self
            .directories
            .iter()
            .any(|(path, old)| dir_stamp(path) != *old)
        {
            return false;
        }
        let listing = self.rescan();
        if listing.files != self.listing.files {
            return true;
        }
        self.adopt(listing);
        false
    }
}

fn output_directories(options: &serde_json::Map<String, Value>) -> Vec<PathBuf> {
    ["outDir", "declarationDir"]
        .iter()
        .filter_map(|key| options.get(*key).and_then(Value::as_str))
        .map(PathBuf::from)
        .collect()
}

fn status(out: &mut impl Write, message: &str, pretty: bool, clear: bool) {
    let text = report::status(message, pretty);
    let _ = if clear {
        write!(out, "{CLEAR_SCREEN}{text}")
    } else {
        write!(out, "{text}")
    };
    let _ = out.flush();
}

/// How a tsover watcher starts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Afresh: a program without operator scopes still goes to the stock
    /// compiler.
    Fresh,
    /// After a stock watcher was stopped for a program that came to need
    /// tsover. `shown` says whether any of its compilations were shown, so
    /// that this one follows on as a change.
    Resumed { shown: bool },
}

impl Start {
    fn after(supervised: Supervised) -> Result<Self, i32> {
        match supervised {
            Supervised::Exited(code) => Err(code),
            Supervised::TakenOver { shown } => Ok(Start::Resumed { shown }),
        }
    }

    fn message(self) -> &'static str {
        match self {
            Start::Resumed { shown: true } => CHANGE_DETECTED,
            _ => STARTING,
        }
    }
}

/// `tsc --watch`.
pub fn compile(upstream: &Upstream, line: &cli::CommandLine, start: Start) -> i32 {
    let (args, rewrite_operators) = (&line.words, line.rewrite_operators);
    install_signal_handlers();
    watch_stdin();
    let mut session = match Session::start_with(upstream, &[], stop_compiler_on_stop, stopped) {
        Ok(session) => session,
        Err(error) => return failed(&error),
    };
    // The compiler's own command line parser does not know `--watch` is
    // handled here; it only changes how the result is reported.
    let compile_args = cli::without_flag(args, &["--watch", "-w"]);
    let stdout = io::stdout();
    let mut first = true;
    let mut message = start.message();
    let mut before: Option<Before> = None;
    loop {
        let started = SystemTime::now();
        let timer = Instant::now();
        let run = match (first, start) {
            (true, Start::Fresh) => cli::Run::WatchStart,
            (true, Start::Resumed { .. }) => cli::Run::WatchResumed,
            (false, _) => cli::Run::Watching,
        };
        let compiled = match cli::compile(&mut session, &compile_args, rewrite_operators, run) {
            Ok(Compilation::Compiled(compiled)) => compiled,
            // A program without operator scopes is the stock compiler's to
            // watch, and an incremental project build mode's, which keeps
            // its build info.
            Ok(Compilation::Stock(evidence)) => {
                drop(session);
                let known = handover::Known::new(handover::Kind::Watch, &line.words);
                let plain = cli::remember_plain(&known, evidence);
                let supervised = match handover::Stock::find() {
                    Ok(stock) => supervise(&stock, &line.words, &line.stock, &plain),
                    Err(error) => return failed(&error),
                };
                return match Start::after(supervised) {
                    Ok(start) => compile(upstream, line, start),
                    Err(code) => code,
                };
            }
            Ok(Compilation::Incremental(config, options)) => {
                drop(session);
                let mut build_args =
                    cli::incremental_build_args(&config, &options, rewrite_operators);
                build_args.push("--watch".to_string());
                return crate::build::run(upstream, &build_args, start);
            }
            Err(error) => return failed(&error),
        };
        first = false;
        let mut out = stdout.lock();
        status(
            &mut out,
            message,
            compiled.pretty,
            !compiled.preserve_watch_output,
        );
        if let Err(error) = cli::print(&mut session, &compiled, &mut out) {
            return failed(&error);
        }
        let errors = compiled
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_error())
            .count();
        status(&mut out, &found(errors), compiled.pretty, false);
        drop(out);
        if std::env::var_os("TSOVER_WATCH_TIMING").is_some() {
            eprintln!(
                "tsover: compiled in {:.1}ms",
                timer.elapsed().as_secs_f64() * 1000.0
            );
        }

        let mut watched = watched_for_compile(&session, &compiled);
        let written: HashSet<String> = compiled.emitted.iter().cloned().collect();
        let dirty = watched.changed_since(started, &written, before.as_ref());
        message = CHANGE_DETECTED;
        // A file that appears can be a new root file, or resolve an import
        // that failed: either way the program may change.
        if !dirty && !wait_for_change(&mut watched) {
            return 0;
        }
        // What the next compilation will see, to tell what changes while it runs.
        before = Some(watched.before());
    }
}

/// Waits until a watched file changes or an input-like file appears or
/// disappears. Returns `false` when asked to stop.
fn wait_for_change(watched: &mut Watched) -> bool {
    loop {
        if !wait() {
            return false;
        }
        if watched.files_changed() || watched.listing_changed() {
            return true;
        }
    }
}

fn watched_for_compile(session: &Session, compiled: &Compiled) -> Watched {
    let lib_dir = session.files.lib_dir.clone();
    let mut files: Vec<PathBuf> = compiled
        .program_files
        .iter()
        .chain(&compiled.root_files)
        .filter(|name| !name.starts_with(&lib_dir))
        .map(PathBuf::from)
        .collect();
    // Where new inputs could appear: the config's directory and those its
    // patterns start from, or without a config, those of the root files,
    // where a missing import could appear.
    let mut roots = compiled.watch_directories.clone();
    roots.extend(missing_import_directories(&compiled.diagnostics));
    if compiled.config_file.is_none() {
        roots.extend(
            compiled
                .root_files
                .iter()
                .filter_map(|file| Some(Path::new(file).parent()?.to_path_buf())),
        );
    }
    if let Some(config) = &compiled.config_file {
        files.push(config.clone());
        files.extend(extended_configs(config));
        if let Some(root) = config.parent() {
            let root = if root.as_os_str().is_empty() {
                Path::new(".")
            } else {
                root
            };
            roots.push(root.to_path_buf());
        }
    }
    Watched::new(files, roots, output_directories(&compiled.options))
}

/// Config files named by `extends`, by path or from a package.
fn extended_configs(config: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![config.to_path_buf()];
    while let Some(config) = pending.pop() {
        if !seen.insert(config.clone()) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&config) else {
            continue;
        };
        let Some(directory) = config.parent() else {
            continue;
        };
        for reference in extends_of(&text) {
            if let Some(path) = resolve_extends(directory, &reference) {
                found.push(path.clone());
                pending.push(path);
            }
        }
    }
    found
}

/// The config an `extends` entry names: a path, or a config in a package
/// found in `node_modules` from `directory` up. Packages that map their
/// configs through `exports` are not followed.
fn resolve_extends(directory: &Path, reference: &str) -> Option<PathBuf> {
    if reference.starts_with('.') || Path::new(reference).is_absolute() {
        let mut path = directory.join(reference);
        if path.extension().is_none() {
            path.set_extension("json");
        }
        return Some(path);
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

/// Directories where a relative import that did not resolve (TS2307)
/// would find its file, so that the file appearing is noticed even outside
/// the directories the program is watched in otherwise.
fn missing_import_directories(diagnostics: &[Diagnostic]) -> Vec<PathBuf> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == 2307)
        .filter_map(|diagnostic| {
            let file = &diagnostic.location.as_ref()?.file;
            let specifier = diagnostic.message.split('\'').nth(1)?;
            if !specifier.starts_with("./") && !specifier.starts_with("../") {
                return None;
            }
            let target = Path::new(file).parent()?.join(specifier);
            Some(PathBuf::from(cli::normalize_path(target.parent()?)))
        })
        .collect()
}

/// The `extends` entries of a tsconfig, found without a JSONC parser: the
/// string or string array following the `"extends"` key.
fn extends_of(text: &str) -> Vec<String> {
    let Some(start) = text.find("\"extends\"") else {
        return Vec::new();
    };
    let rest = &text[start + "\"extends\"".len()..];
    let Some(colon) = rest.find(':') else {
        return Vec::new();
    };
    let rest = rest[colon + 1..].trim_start();
    let value = if rest.starts_with('[') {
        rest.find(']').map(|end| &rest[..=end])
    } else if let Some(inner) = rest.strip_prefix('"') {
        inner.find('"').map(|end| &rest[..end + 2])
    } else {
        None
    };
    match value.and_then(|value| serde_json::from_str::<Value>(value).ok()) {
        Some(Value::String(single)) => vec![single],
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// `tsc --build --watch`.
/// `stock` is the command line the stock compiler would be given.
pub fn build(
    upstream: &Upstream,
    args: &[String],
    flags: &Flags,
    rewrite_operators: bool,
    stock: &[String],
    start: Start,
) -> i32 {
    install_signal_handlers();
    watch_stdin();
    let started = Builder::start_with(
        upstream,
        args,
        flags.clone(),
        rewrite_operators,
        stop_compiler_on_stop,
        stopped,
    );
    let mut builder = match started {
        Ok(builder) => builder,
        Err(error) => return failed(&error),
    };
    // A build without operator scopes is the stock compiler's to watch,
    // unless it just came from there.
    match builder.stock_answers() {
        Ok(true) if start == Start::Fresh => {
            let plain = builder
                .plain_evidence()
                .map(|evidence| handover::Plain::from(&evidence))
                .unwrap_or_default();
            drop(builder);
            let supervised = match handover::Stock::find() {
                Ok(found) => supervise(&found, args, stock, &plain),
                Err(error) => return failed(&error),
            };
            return match Start::after(supervised) {
                Ok(start) => build(upstream, args, flags, rewrite_operators, stock, start),
                Err(code) => code,
            };
        }
        Ok(_) => {}
        Err(error) => return failed(&error),
    }
    let pretty = flags.pretty();
    let clear = !(flags.has("--preservewatchoutput")
        || flags.has("--diagnostics")
        || flags.has("--extendeddiagnostics"));
    let stdout = io::stdout();
    let mut message = start.message();
    let mut before: Option<Before> = None;
    loop {
        let started = SystemTime::now();
        let timer = Instant::now();
        let mut out = stdout.lock();
        status(&mut out, message, pretty, clear);
        let outcome = match builder.build(&mut out) {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = out.flush();
                return failed(&error);
            }
        };
        status(&mut out, &found(outcome.error_count()), pretty, false);
        drop(out);
        if std::env::var_os("TSOVER_WATCH_TIMING").is_some() {
            eprintln!(
                "tsover: built in {:.1}ms",
                timer.elapsed().as_secs_f64() * 1000.0
            );
        }

        let Inputs {
            files,
            directories: roots,
            outputs,
        } = match builder.inputs() {
            Ok(inputs) => inputs,
            Err(error) => return failed(&error),
        };
        let written: HashSet<String> = builder.written_files().into_iter().collect();
        let files: Vec<PathBuf> = files
            .into_iter()
            .chain(builder.read_files())
            .filter(|file| !written.contains(file))
            .map(PathBuf::from)
            .collect();
        let roots = roots
            .into_iter()
            .map(PathBuf::from)
            .chain(missing_import_directories(&outcome.diagnostics))
            .collect();
        let outputs = outputs.into_iter().map(PathBuf::from).collect();
        let mut watched = Watched::new(files, roots, outputs);
        let dirty = watched.changed_since(started, &written, before.as_ref());
        message = CHANGE_DETECTED;
        if !dirty && !wait_for_change(&mut watched) {
            return 0;
        }
        before = Some(watched.before());
    }
}

// --- The stock compiler's watcher, supervised ------------------------------------

/// The flag that makes tsover the guard of a stock watcher: the first word
/// after it is the compiler, the rest its arguments.
pub const GUARD_FLAG: &str = "--tsoverGuard";

/// The status line that ends a compilation of a watcher, in English.
const WATCHING: &str = "Watching for file changes.";

/// What became of a supervised stock watcher.
pub enum Supervised {
    /// It ended, with this exit code, or tsover was asked to stop.
    Exited(i32),
    /// The program came to need tsover, and the stock watcher is gone.
    /// `shown` says whether any of its compilations were shown.
    TakenOver { shown: bool },
}

/// Watches with the stock compiler, `stock_args` its command line and
/// `words` the same expanded, for as long as the program does without
/// tsover. Each compilation it prints is held back, with the files it
/// loaded and wrote listed, until those files show that no program that
/// needs tsover is reported by the stock compiler, not even once. What the
/// compilation that showed otherwise wrote is put back as it was, so that
/// tsover takes over from the outputs of the last compilation it accepted;
/// `plain` says where the program writes.
pub fn supervise(
    stock: &handover::Stock,
    words: &[String],
    stock_args: &[String],
    plain: &handover::Plain,
) -> Supervised {
    install_signal_handlers();
    watch_stdin();
    let configured = handover::compile_config(words)
        .and_then(|config| handover::config_options(&config))
        .unwrap_or_default();
    let asked = |flag: &str, option: &str| {
        cli::flag_value(words, &[flag]).unwrap_or_else(|| cli::is_true(&configured, option))
    };
    let keep = Listings {
        files: asked("--listfiles", "listFiles"),
        emitted: asked("--listemittedfiles", "listEmittedFiles"),
    };
    let roots: Vec<PathBuf> = plain.written.iter().chain(&plain.locks).cloned().collect();
    let mut kept = Kept::before(&roots);
    let args = watcher_args(words, stock_args, keep);
    let mut guard = match spawn_guard(&stock.compiler, &args) {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!("tsover: cannot run {}: {error}", stock.compiler.display());
            return Supervised::Exited(1);
        }
    };
    let lines = lines_of(guard.stdout.take());
    let mut block = Block::default();
    let mut plain_files = PlainFiles::default();
    let mut shown = false;
    loop {
        if stopped() {
            end_guard(guard);
            return Supervised::Exited(0);
        }
        let ended = match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                if !block.push(line, keep) {
                    continue;
                }
                false
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => true,
        };
        // A compilation that loaded nothing, over something it says about
        // tsover (the legacy `"tsover"` lib entry), is tsover's to report.
        let needs_tsover = match block.names.is_empty() {
            true => String::from_utf8_lossy(&block.bytes).contains("tsover"),
            false => plain_files.needs_tsover(stock, &block.names),
        };
        if needs_tsover {
            end_guard(guard);
            // What the compiler wrote before it was stopped goes too.
            let mut written = block.emitted;
            for line in lines.iter() {
                let mut rest = Block::default();
                rest.push(line, keep);
                written.extend(rest.emitted);
            }
            kept.restore(&written);
            return Supervised::TakenOver { shown };
        }
        kept.accept(&block.emitted);
        let mut out = io::stdout();
        let _ = out.write_all(&block.bytes);
        let _ = out.flush();
        shown |= !block.bytes.is_empty();
        block = Block::default();
        if ended {
            let code = guard.wait().ok().and_then(|status| status.code());
            return Supervised::Exited(if stopped() { 0 } else { code.unwrap_or(1) });
        }
    }
}

/// Which listings the user asked for, which are shown as they come; those
/// tsover adds for itself are not.
#[derive(Clone, Copy)]
struct Listings {
    /// `--listFiles`.
    files: bool,
    /// `--listEmittedFiles`.
    emitted: bool,
}

/// What the files a stock watcher may write were like before it wrote
/// them, or after it last wrote them for a compilation that was accepted.
#[derive(Default)]
struct Kept {
    /// Their contents, or `None` for files that were not there.
    files: HashMap<PathBuf, Option<Vec<u8>>>,
    /// Directories all of whose output-like files were kept: a file in one
    /// that is not kept was not there.
    complete: HashSet<PathBuf>,
}

/// The most bytes kept of what was there before a stock watcher started.
const KEPT_LIMIT: usize = 256 << 20;

impl Kept {
    /// What is there now in `roots` and the directories under them, but for
    /// dependencies and hidden directories: files a compiler writes, build
    /// info among them.
    fn before(roots: &[PathBuf]) -> Self {
        let mut kept = Self::default();
        let mut pending: Vec<PathBuf> = roots.to_vec();
        let mut size = 0;
        while let Some(directory) = pending.pop() {
            if kept.complete.contains(&directory) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            let mut complete = true;
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => {
                        if !name.starts_with('.') && name != "node_modules" {
                            pending.push(path);
                        }
                    }
                    Ok(_) if is_output_like(&name) => match fs::read(&path) {
                        Ok(bytes) if size + bytes.len() <= KEPT_LIMIT => {
                            size += bytes.len();
                            kept.files.insert(path, Some(bytes));
                        }
                        _ => complete = false,
                    },
                    _ => {}
                }
            }
            if complete {
                kept.complete.insert(directory);
            }
        }
        kept
    }

    /// Keeps `written` as an accepted compilation left them.
    fn accept(&mut self, written: &[PathBuf]) {
        for path in written {
            self.files.insert(path.clone(), fs::read(path).ok());
        }
    }

    /// Puts `written` back as they were kept. A file that was not there
    /// goes; one that is not known is left as it is.
    fn restore(&self, written: &[PathBuf]) {
        for path in written {
            let was_absent = || {
                path.parent()
                    .is_some_and(|directory| self.complete.contains(directory))
            };
            match self.files.get(path) {
                Some(Some(bytes)) => {
                    let _ = fs::write(path, bytes);
                }
                Some(None) => {
                    let _ = fs::remove_file(path);
                }
                None if was_absent() => {
                    let _ = fs::remove_file(path);
                }
                None => {}
            }
        }
    }
}

/// Whether a file is of a kind compilers write: JavaScript, declarations,
/// maps, JSON and build info.
fn is_output_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        ".d.ts",
        ".d.mts",
        ".d.cts",
        ".map",
        ".json",
        ".tsbuildinfo",
    ]
    .iter()
    .any(|extension| lower.ends_with(extension))
}

/// The stock watcher's command line: `stock_args`, the user's, with the
/// listings of the files each compilation loads and writes that `keep`
/// says the user did not ask for, and colour as tsover decides it. tsover's
/// flags go first (after `--build`), so that an option the user left
/// without its value cannot take one of them for it. A listing the user
/// turned off would turn tsover's off, so then the words go instead,
/// without it.
fn watcher_args(words: &[String], stock_args: &[String], keep: Listings) -> Vec<String> {
    let build = stock_args
        .first()
        .is_some_and(|first| matches!(cli::normalized_flag(first).as_str(), "--build" | "-b"));
    let (prefix, rest) = stock_args.split_at(usize::from(build));
    let mut args = prefix.to_vec();
    let listings = [
        (keep.files, "--listfiles", "--listFiles"),
        (keep.emitted, "--listemittedfiles", "--listEmittedFiles"),
    ];
    let mut added = Vec::new();
    for (kept, normalized, flag) in listings {
        if !kept {
            added.push(normalized);
            args.push(flag.to_string());
        }
    }
    if !cli::has_flag(words, &["--pretty"]) {
        args.push("--pretty".to_string());
        args.push(report::default_pretty().to_string());
    }
    match cli::has_flag(words, &added) {
        true => args.extend(cli::without_flag(words, &added)),
        false => args.extend_from_slice(rest),
    }
    args
}

/// One compilation of a stock watcher, as it prints it.
#[derive(Default)]
struct Block {
    /// What the user sees.
    bytes: Vec<u8>,
    /// The files the compiler loaded.
    names: Vec<String>,
    /// The files it wrote.
    emitted: Vec<PathBuf>,
    /// Its status lines so far.
    statuses: usize,
}

impl Block {
    /// Adds a line, keeping it from the user if it lists a file tsover asked
    /// for. Returns whether the compilation is complete: at its closing
    /// status line, told by its words in English and by being the second
    /// status line in any language.
    fn push(&mut self, line: Vec<u8>, keep: Listings) -> bool {
        let text = String::from_utf8_lossy(&line).into_owned();
        let text = text.trim_end_matches(['\r', '\n']);
        if let Some(file) = text.strip_prefix("TSFILE: ") {
            self.emitted.push(PathBuf::from(file));
            if !keep.emitted {
                return false;
            }
        } else if handover::is_listed_file(text) {
            self.names.push(text.to_string());
            if !keep.files {
                return false;
            }
        }
        self.bytes.extend_from_slice(&line);
        let visible = without_escapes(text);
        if is_status_line(&visible) {
            self.statuses += 1;
        }
        visible.contains(WATCHING) || self.statuses >= 2
    }
}

/// `text` without terminal escape sequences.
fn without_escapes(text: &str) -> String {
    let mut visible = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            visible.push(c);
            continue;
        }
        if chars.next_if_eq(&'[').is_some() {
            // Parameters and intermediates up to the final byte.
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    visible
}

/// Whether a line is a watcher's status line, which starts with the time.
fn is_status_line(visible: &str) -> bool {
    let time = visible.strip_prefix('[').unwrap_or(visible);
    let mut parts = time.splitn(3, ':');
    let digits = |part: Option<&str>, all: bool| {
        part.is_some_and(|part| {
            let digits = part.chars().take_while(char::is_ascii_digit).count();
            (1..=2).contains(&digits) && (!all || digits == part.len())
        })
    };
    digits(parts.next(), true) && digits(parts.next(), true) && digits(parts.next(), false)
}

/// Files found to need no tsover, with their size and modification time
/// then, so that unchanged ones are not read again for every compilation.
#[derive(Default)]
struct PlainFiles(HashMap<String, (u64, Option<SystemTime>)>);

impl PlainFiles {
    fn stamp(name: &str) -> Option<(u64, Option<SystemTime>)> {
        let metadata = fs::metadata(name).ok()?;
        Some((metadata.len(), metadata.modified().ok()))
    }

    /// Whether the program of `names` needs tsover. The files are stamped
    /// before they are read, so that one saved while they are read keeps
    /// the stamp from before and is read again next time.
    fn needs_tsover(&mut self, stock: &handover::Stock, names: &[String]) -> bool {
        let stamps: HashMap<String, (u64, Option<SystemTime>)> = names
            .iter()
            .filter_map(|name| Some((name.clone(), Self::stamp(name)?)))
            .collect();
        let mut files = stock.files();
        for (name, stamp) in &stamps {
            if self.0.get(name) == Some(stamp) {
                files.without_scopes.insert(name.clone());
            }
        }
        if cli::needs_tsover(&mut files, names) {
            return true;
        }
        self.0 = stamps;
        false
    }
}

/// Starts the stock compiler with `args` under a guard: a tsover process
/// that ends the compiler once its standard input closes, which happens
/// when tsover is done with the watcher and also when tsover is killed.
fn spawn_guard(compiler: &Path, args: &[String]) -> io::Result<Child> {
    let exe = std::env::current_exe()?;
    let named_tsc = exe.file_stem().is_some_and(|stem| {
        let stem = stem.to_string_lossy().to_ascii_lowercase();
        stem == "tsc" || stem == "tsgo"
    });
    let mut command = Command::new(exe);
    if !named_tsc {
        command.arg("tsc");
    }
    command
        .arg(GUARD_FLAG)
        .arg(compiler)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
}

/// Ends a guard and its compiler.
fn end_guard(mut guard: Child) {
    drop(guard.stdin.take());
    let _ = guard.wait();
}

/// The lines `pipe` gives, each with its line ending, as they come.
fn lines_of(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let Some(pipe) = pipe else { return };
        let mut reader = io::BufReader::new(pipe);
        loop {
            let mut line = Vec::new();
            match io::BufRead::read_until(&mut reader, b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    receiver
}

/// The guard of a stock watcher: runs the compiler `args` name with the rest
/// of `args`, and ends it once standard input closes. Its exit code is the
/// compiler's.
pub fn guard(args: &[String]) -> i32 {
    let Some((compiler, rest)) = args.split_first() else {
        return 1;
    };
    let child = Command::new(compiler)
        .args(rest)
        .stdin(Stdio::null())
        .spawn();
    let child = match child {
        Ok(child) => Arc::new(Mutex::new(child)),
        Err(error) => {
            eprintln!("tsover: cannot run {compiler}: {error}");
            return 1;
        }
    };
    let watched = Arc::clone(&child);
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        if let Ok(mut child) = watched.lock() {
            let _ = child.kill();
        }
    });
    loop {
        let status = child
            .lock()
            .ok()
            .and_then(|mut child| child.try_wait().ok());
        match status {
            Some(Some(status)) => return status.code().unwrap_or(1),
            Some(None) => thread::sleep(Duration::from_millis(50)),
            None => return 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{extends_of, is_status_line, without_escapes, Watched};
    use std::collections::HashSet;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    #[test]
    fn finds_extended_configs() {
        assert_eq!(
            extends_of("{ \"extends\": \"../tsconfig.base.json\", \"compilerOptions\": {} }"),
            ["../tsconfig.base.json"]
        );
        assert_eq!(
            extends_of("{\n  // comment\n  \"extends\": [\"./a\", \"pkg/b\"]\n}"),
            ["./a", "pkg/b"]
        );
        assert!(extends_of("{}").is_empty());
    }

    #[test]
    fn status_lines_start_with_the_time() {
        assert!(is_status_line(
            "[1:24:24 PM] Found 1 error. Watching for file changes."
        ));
        assert!(is_status_line(
            "13:24:24 - Starting compilation in watch mode..."
        ));
        assert!(!is_status_line("Found 1 error in a.ts:1"));
        assert!(!is_status_line("a.ts:1:14 - error TS2322: nope"));
        let pretty = "\u{1b}[2J\u{1b}[3J\u{1b}[H[\u{1b}[90m1:24:24 PM\u{1b}[0m] Starting";
        assert!(is_status_line(&without_escapes(pretty)));
    }

    /// A directory of its own for a test, empty.
    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("tsover-watch-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[cfg(unix)]
    #[test]
    fn a_file_renamed_into_place_while_compiling_is_a_change() {
        let directory = scratch("renamed");
        let file = directory.join("a.ts");
        fs::write(&file, "export const a = 1;\n").unwrap();
        // The editor writes its copy, the compilation starts and reads the
        // file, and only then is the copy renamed over it.
        fs::write(directory.join("a.tmp"), "export const a = 2;\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(20));
        fs::rename(directory.join("a.tmp"), &file).unwrap();
        let watched = Watched::new([file], Vec::new(), Vec::new());
        assert!(watched.changed_since(since, &HashSet::new(), None));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_file_rewritten_with_an_old_time_while_compiling_is_a_change() {
        let directory = scratch("old-time");
        let file = directory.join("a.ts");
        fs::write(&file, "export const a = 1;\n").unwrap();
        let watched = Watched::new([file.clone()], Vec::new(), Vec::new());
        let before = watched.before();
        let since = SystemTime::now();
        // Like a checkout or a copy that keeps the times of what it copies.
        fs::write(&file, "export const a = 22;\n").unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let watched = Watched::new([file], Vec::new(), Vec::new());
        assert!(watched.changed_since(since, &HashSet::new(), Some(&before)));
        fs::remove_dir_all(directory).unwrap();
    }
}
