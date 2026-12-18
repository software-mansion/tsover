//! `tsc --watch` and `tsc --build --watch`.
//!
//! Change detection polls modification times, which needs no dependency and
//! behaves the same on every platform. One compiler process serves every
//! rebuild. The watcher stops on SIGINT, SIGTERM, or when stdin is a pipe
//! that gets closed, and the compiler process goes with it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::build::{Builder, Flags};
use crate::cli::{self, as_strings, Compilation, Compiled, Session};
use crate::report::{self, CLEAR_SCREEN};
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
        fn signal(signal: c_int, handler: extern "C" fn(c_int)) -> usize;
    }
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        signal(SIGINT, on_signal);
        signal(SIGTERM, on_signal);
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

/// What a compilation depended on, with the state it saw.
#[derive(Default)]
struct Watched {
    files: BTreeMap<PathBuf, Stamp>,
    directories: BTreeMap<PathBuf, Option<SystemTime>>,
}

impl Watched {
    fn new(
        files: impl IntoIterator<Item = PathBuf>,
        directories: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        let files = files
            .into_iter()
            .map(|path| {
                let stamp = stamp(&path);
                (path, stamp)
            })
            .collect();
        let directories = directories
            .into_iter()
            .map(|path| {
                let stamp = dir_stamp(&path);
                (path, stamp)
            })
            .collect();
        Self { files, directories }
    }

    /// Whether a watched file changed after `since` (during a compilation).
    fn changed_since(&self, since: SystemTime, ignore: &HashSet<String>) -> bool {
        self.files.iter().any(|(path, stamp)| {
            stamp.is_some_and(|(modified, _)| modified >= since)
                && !ignore.contains(path.to_string_lossy().as_ref())
        })
    }

    fn files_changed(&self) -> bool {
        self.files.iter().any(|(path, old)| stamp(path) != *old)
    }

    fn directories_changed(&self) -> bool {
        self.directories
            .iter()
            .any(|(path, old)| dir_stamp(path) != *old)
    }

    /// Whether a watched directory changed after `since`: a file may have
    /// appeared before its state was taken.
    fn directories_changed_since(&self, since: SystemTime) -> bool {
        self.directories
            .values()
            .any(|stamp| stamp.is_some_and(|modified| modified >= since))
    }

    fn refresh_directories(&mut self) {
        for (path, stamp) in self.directories.iter_mut() {
            *stamp = dir_stamp(path);
        }
    }
}

/// Directories under `root` where new source files could appear, skipping
/// dependencies, hidden directories and output directories.
fn source_directories(root: &Path, skip: &[PathBuf], out: &mut Vec<PathBuf>) {
    if skip.iter().any(|skipped| root.starts_with(skipped)) || out.len() > 10_000 {
        return;
    }
    out.push(root.to_path_buf());
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            source_directories(&entry.path(), skip, out);
        }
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
pub fn compile(upstream: &Upstream, args: &[String], rewrite_operators: bool) -> i32 {
    install_signal_handlers();
    watch_stdin();
    let mut session = match Session::start(upstream, &[]) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("tsover: {error}");
            return 1;
        }
    };
    // The compiler's own command line parser does not know `--watch` is
    // handled here; it only changes how the result is reported.
    let compile_args: Vec<String> = args
        .iter()
        .filter(|argument| !matches!(cli::normalized_flag(argument).as_str(), "--watch" | "-w"))
        .cloned()
        .collect();
    let stdout = io::stdout();
    let mut first = true;
    let mut message = STARTING;
    loop {
        let started = SystemTime::now();
        let timer = Instant::now();
        let compiled = match cli::compile(&mut session, &compile_args, rewrite_operators, false) {
            Ok(Compilation::Compiled(compiled)) => compiled,
            Ok(_) if first => {
                drop(session);
                return cli::passthrough(upstream, args);
            }
            Ok(_) => {
                eprintln!("tsover: nothing to compile any more");
                return 1;
            }
            Err(error) => {
                eprintln!("tsover: {error}");
                return 1;
            }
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
            eprintln!("tsover: {error}");
            return 1;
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
        let mut dirty = watched.changed_since(started, &written);
        let mut listing_dirty = watched.directories_changed_since(started);
        message = CHANGE_DETECTED;
        loop {
            if !dirty && !listing_dirty && !wait() {
                return 0;
            }
            if dirty || watched.files_changed() {
                break;
            }
            if std::mem::take(&mut listing_dirty) || watched.directories_changed() {
                // A file appeared or disappeared: recompile only if the
                // project's file list changed.
                if config_file_names(&mut session, &compiled) != Some(compiled.root_files.clone()) {
                    break;
                }
                watched.refresh_directories();
            }
            dirty = false;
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
    let mut directories = Vec::new();
    if let Some(config) = &compiled.config_file {
        files.push(config.clone());
        files.extend(extended_configs(config));
        if let Some(root) = config.parent() {
            let root = if root.as_os_str().is_empty() {
                Path::new(".")
            } else {
                root
            };
            source_directories(
                root,
                &output_directories(&compiled.options),
                &mut directories,
            );
        }
    }
    Watched::new(files, directories)
}

/// Config files named by `extends`, when they are relative paths.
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
            if reference.starts_with('.') || Path::new(&reference).is_absolute() {
                let mut path = directory.join(&reference);
                if path.extension().is_none() {
                    path.set_extension("json");
                }
                found.push(path.clone());
                pending.push(path);
            }
        }
    }
    found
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

fn config_file_names(session: &mut Session, compiled: &Compiled) -> Option<Vec<String>> {
    let config = compiled.config_file.as_ref()?;
    let parsed = session
        .api
        .request(
            "parseConfigFile",
            json!({ "file": config.to_string_lossy().replace('\\', "/") }),
        )
        .ok()?;
    Some(as_strings(parsed.get("fileNames")))
}

/// `tsc --build --watch`.
pub fn build(upstream: &Upstream, args: &[String], flags: &Flags, rewrite_operators: bool) -> i32 {
    install_signal_handlers();
    watch_stdin();
    let mut builder = match Builder::start(upstream, args, flags.clone(), rewrite_operators) {
        Ok(builder) => builder,
        Err(error) => {
            eprintln!("tsover: {error}");
            return 1;
        }
    };
    let pretty = flags.pretty();
    let clear = !(flags.has("--preservewatchoutput")
        || flags.has("--diagnostics")
        || flags.has("--extendeddiagnostics"));
    let stdout = io::stdout();
    let mut message = STARTING;
    loop {
        let started = SystemTime::now();
        let timer = Instant::now();
        let mut out = stdout.lock();
        status(&mut out, message, pretty, clear);
        let outcome = match builder.build(&mut out) {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = out.flush();
                eprintln!("tsover: {error}");
                return 1;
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

        let (files, roots) = match builder.watched_files() {
            Ok(watched) => watched,
            Err(error) => {
                eprintln!("tsover: {error}");
                return 1;
            }
        };
        let files_before = files.clone();
        let mut directories = Vec::new();
        for root in &roots {
            source_directories(Path::new(root), &[], &mut directories);
        }
        let outputs = builder.written_files();
        let output_set: HashSet<String> = outputs.iter().cloned().collect();
        let directories: Vec<PathBuf> = directories
            .into_iter()
            .filter(|directory| {
                // Output directories change whenever the build writes.
                !output_set
                    .iter()
                    .any(|output| Path::new(output).parent() == Some(directory.as_path()))
            })
            .collect();
        let files: Vec<PathBuf> = files
            .into_iter()
            .chain(builder.read_files())
            .filter(|file| !output_set.contains(file))
            .map(PathBuf::from)
            .collect();
        let mut watched = Watched::new(files, directories);
        let mut dirty = watched.changed_since(started, &output_set);
        let mut listing_dirty = watched.directories_changed_since(started);
        message = CHANGE_DETECTED;
        loop {
            if !dirty && !listing_dirty && !wait() {
                return 0;
            }
            if dirty || watched.files_changed() {
                break;
            }
            if std::mem::take(&mut listing_dirty) || watched.directories_changed() {
                // Rebuild only if a project's file list changed.
                match builder.watched_files() {
                    Ok((now, _)) if now == files_before => watched.refresh_directories(),
                    _ => break,
                }
            }
            dirty = false;
        }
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
