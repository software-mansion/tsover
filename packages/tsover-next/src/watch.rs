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

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::api::Stopper;
use crate::build::{Builder, Flags, Inputs};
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
    Some((metadata.modified().ok()?, metadata.len()))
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
    /// disappeared since `before` was listed. Files the compilation wrote
    /// itself do not count. Without an earlier listing, new files are told
    /// by their modification time.
    fn changed_since(
        &self,
        since: SystemTime,
        written: &HashSet<String>,
        before: Option<&Listing>,
    ) -> bool {
        let recent = |path: &Path| {
            !written.contains(&key(path))
                && stamp(path).is_some_and(|(modified, _)| modified >= since)
        };
        if self.files.keys().any(|path| recent(path)) {
            return true;
        }
        match before {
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

/// `tsc --watch`.
pub fn compile(upstream: &Upstream, line: &cli::CommandLine) -> i32 {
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
    let mut message = STARTING;
    let mut before: Option<Listing> = None;
    loop {
        let started = SystemTime::now();
        let timer = Instant::now();
        let run = if first {
            cli::Run::WatchStart
        } else {
            cli::Run::Watching
        };
        let compiled = match cli::compile(&mut session, &compile_args, rewrite_operators, run) {
            Ok(Compilation::Compiled(compiled)) => compiled,
            // A program without operator scopes is the stock compiler's to
            // watch, and an incremental project build mode's, which keeps
            // its build info.
            Ok(Compilation::Stock) => {
                drop(session);
                return cli::passthrough(upstream, &line.stock);
            }
            Ok(Compilation::Incremental(config, options)) => {
                drop(session);
                let mut build_args =
                    cli::incremental_build_args(&config, &options, rewrite_operators);
                build_args.push("--watch".to_string());
                return crate::build::run(upstream, &build_args);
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
        before = Some(watched.rescan());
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
    // A build without operator scopes is the stock compiler's to watch.
    match builder.stock_answers() {
        Ok(true) => {
            drop(builder);
            return cli::passthrough(upstream, stock);
        }
        Ok(false) => {}
        Err(error) => return failed(&error),
    }
    let pretty = flags.pretty();
    let clear = !(flags.has("--preservewatchoutput")
        || flags.has("--diagnostics")
        || flags.has("--extendeddiagnostics"));
    let stdout = io::stdout();
    let mut message = STARTING;
    let mut before: Option<Listing> = None;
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
        before = Some(watched.rescan());
    }
}

#[cfg(test)]
mod tests {
    use super::extends_of;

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
}
