//! `tsc`, driven through the native compiler's API.
//!
//! The stock compiler runs as a child process in `--api` mode. Files that
//! contain an operator scope are handed to it through the API's per-snapshot
//! virtual file system, so nothing is written to disk and the compiler itself
//! never learns that the text it checks differs from the text on disk.
//!
//! `--build` lives in `build.rs` and `--watch` in `watch.rs`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::{self, Api};
use crate::bind;
use crate::builtins;
use crate::diagnostics::directives::{self, Checking, Directives};
use crate::report::{self, Diagnostic, Files, Printer};
use crate::sourcemap::{self, TextMapping};
use crate::transform::{self, Mode};
use crate::upstream::{self, Upstream};
use crate::{build, unbound, watch};

#[path = "handover.rs"]
pub mod handover;
use handover::Handover;

/// Flags the stock compiler answers on its own, without building a program.
const PASSTHROUGH_FLAGS: &[&str] = &["--help", "-h", "-?", "--all", "--version", "-v", "--init"];

/// Flags that only inspect a config, which the stock compiler answers as
/// tsover reads the config: without the legacy `"tsover"` lib entry.
const INSPECTION_FLAGS: &[&str] = &["--showconfig", "--listfilesonly"];

/// tsover's own flag: emit JavaScript with operators already rewritten into
/// `tsover-runtime` calls, so no bundler plugin is needed afterwards.
pub const REWRITE_FLAG: &str = "--rewriteoperators";

pub const EMIT_ONLY_JS: u32 = 1;
pub const EMIT_ONLY_DTS: u32 = 2;

pub fn normalized_flag(argument: &str) -> String {
    argument.to_ascii_lowercase()
}

pub fn has_flag(args: &[String], names: &[&str]) -> bool {
    args.iter()
        .any(|argument| names.contains(&normalized_flag(argument).as_str()))
}

/// The stock compiler itself, with its own lib files, or the overlay's copy
/// of it when the original went away.
pub fn stock_compiler(upstream: &Upstream) -> PathBuf {
    upstream::stock_compiler(&upstream.lib_dir).unwrap_or_else(|| upstream.exe.clone())
}

/// Hands the command line to the stock compiler, which then prints and
/// writes exactly what it would have on its own.
pub fn passthrough(upstream: &Upstream, args: &[String]) -> i32 {
    exec_stock(&stock_compiler(upstream), args)
}

/// Remembers a program found not to need tsover, when it was found for a
/// config, and returns what its stock run needs to know.
pub fn remember_plain(
    known: &handover::Known,
    evidence: Option<handover::Evidence>,
) -> handover::Plain {
    let Some(evidence) = evidence else {
        return handover::Plain::default();
    };
    known.remember(&evidence);
    handover::Plain::from(&evidence)
}

/// Runs `compiler` with `args` in tsover's place for a program that does
/// not need tsover, with the directories it writes to locked against other
/// writers ([`lock_projects`]) for as long as it runs. On Unix the compiler
/// inherits the locks, which go when it ends. Build info of tsover's no
/// longer describes the outputs it may replace.
///
/// `None`, with nothing run, when it waited for another writer and what the
/// program was found plain by changed meanwhile: it is decided again.
pub fn exec_plain(compiler: &Path, args: &[String], plain: &handover::Plain) -> Option<i32> {
    let locks = match lock_projects(&plain.locks, api::never) {
        Ok(locks) => locks,
        Err(error) => {
            eprintln!("tsover: {error}");
            return Some(1);
        }
    };
    if locks.waited && !plain.still_holds() {
        return None;
    }
    #[cfg(unix)]
    for lock in &locks.files {
        keep_across_exec(lock);
    }
    if let Err(error) = build::writers::replaced(&plain.written) {
        eprintln!("tsover: {error}");
        return Some(1);
    }
    let code = exec_stock(compiler, args);
    drop(locks);
    Some(code)
}

/// Lets `file` stay open in the program this process becomes.
#[cfg(unix)]
fn keep_across_exec(file: &fs::File) {
    use std::os::raw::c_int;
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    }
    const F_SETFD: c_int = 2;
    // SAFETY: clears the close-on-exec flag of a descriptor this process owns.
    unsafe { fcntl(file.as_raw_fd(), F_SETFD, 0) };
}

/// The directories a writer of a project locks: the project's own, and
/// those its outputs and build info go to (or the nearest of their parents
/// that exists), so that two projects writing to one place wait for each
/// other. `options` name paths absolute, or relative to `cwd`.
pub fn lock_directories(project: &Path, options: &Map<String, Value>, cwd: &Path) -> Vec<PathBuf> {
    let mut directories = vec![project.to_path_buf()];
    for key in ["outDir", "declarationDir", "tsBuildInfoFile"] {
        let Some(value) = options.get(key).and_then(Value::as_str) else {
            continue;
        };
        let path = cwd.join(value);
        let path = match key {
            "tsBuildInfoFile" => path.parent().map(Path::to_path_buf).unwrap_or(path),
            _ => path,
        };
        if let Some(existing) = path.ancestors().find(|ancestor| ancestor.is_dir()) {
            directories.push(existing.to_path_buf());
        }
    }
    directories
}

/// `options` with the paths of [`build::output_roots`] absolute.
fn absolute_paths(options: &Map<String, Value>, cwd: &Path) -> Map<String, Value> {
    let mut absolute = options.clone();
    for key in ["outDir", "declarationDir"] {
        if let Some(Value::String(path)) = absolute.get_mut(key) {
            *path = normalize_path(&cwd.join(&*path));
        }
    }
    absolute
}

/// What the finding that the program of `config` does not need tsover
/// rests on: every look the compiler took at the disk to make it.
fn plain_evidence(
    session: &mut Session,
    config: &Path,
    root_files: &[String],
    options: &Map<String, Value>,
) -> handover::Evidence {
    let cwd = Path::new(&session.cwd_text);
    let project = config.parent().unwrap_or(cwd).to_path_buf();
    let written = build::output_roots(&absolute_paths(options, cwd), root_files);
    let locks = lock_directories(&project, options, cwd);
    handover::Evidence {
        lookups: session.api.take_lookups(),
        written,
        locks,
    }
}

/// Runs `compiler` with `args` in tsover's place.
///
/// On Unix the process becomes the compiler, so that signals and the end of
/// the process are the compiler's own. Elsewhere tsover waits for the
/// compiler under a guard, which ends it when tsover is stopped.
pub fn exec_stock(compiler: &Path, args: &[String]) -> i32 {
    let _ = io::stdout().flush();
    #[cfg(unix)]
    let result: io::Result<i32> = {
        use std::os::unix::process::CommandExt;
        Err(Command::new(compiler).args(args).exec())
    };
    #[cfg(not(unix))]
    let result = spawn_guard(compiler, args).and_then(|mut guard| {
        // The guard ends the compiler when this pipe closes, also when
        // tsover is killed.
        let _pipe = guard.stdin.take();
        guard.wait().map(|status| status.code().unwrap_or(1))
    });
    result.unwrap_or_else(|error| {
        eprintln!("tsover: cannot run {}: {error}", compiler.display());
        1
    })
}

/// The flag that makes tsover the guard of the stock compiler: the first
/// word after it is the compiler, the rest its arguments.
pub const GUARD_FLAG: &str = "--tsoverGuard";

/// Starts `compiler` with `args` under a guard: a tsover process that ends
/// the compiler once its standard input closes, which happens when tsover
/// is done with it and also when tsover is killed. Where tsover cannot
/// become the compiler, that keeps a compiler from writing on after tsover
/// is stopped.
#[cfg(not(unix))]
fn spawn_guard(compiler: &Path, args: &[String]) -> io::Result<std::process::Child> {
    use std::process::Stdio;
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
        .spawn()
}

/// The guard of the stock compiler: runs the compiler `args` name with the
/// rest of `args`, and ends it once standard input closes. Its exit code is
/// the compiler's.
pub fn guard(args: &[String]) -> i32 {
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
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
    std::thread::spawn(move || {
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
            Some(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            None => return 1,
        }
    }
}

/// Locks that keep two writers (tsover's builds and compilations, and the
/// stock compiler it runs) from writing the outputs of one project at once,
/// which would leave a mix of both under the build info of one: one per
/// project directory, taken in order and held while writing, so that the
/// second writer waits and then sees what the first left.
///
/// On Unix the lock is on the directory itself, so it is the same for every
/// spelling of its path and needs no file anywhere. Elsewhere it is a file
/// in tsover's cache, named after the directory's full path in lower case.
/// A lock that cannot be taken fails the build before anything is written,
/// and so does `cancelled` saying so while a lock is waited for: the locks
/// already taken go with it.
pub fn lock_projects(directories: &[PathBuf], cancelled: api::Cancelled) -> Result<Locks, String> {
    let mut locks: Vec<(String, fs::File)> = Vec::new();
    for directory in directories {
        let (key, file) = project_lock(directory).map_err(|error| {
            format!(
                "cannot lock {} against other builds: {error}",
                directory.display()
            )
        })?;
        if !locks.iter().any(|(taken, _)| *taken == key) {
            locks.push((key, file));
        }
    }
    // One order for everybody, so that two writers never wait for each other.
    locks.sort_by(|a, b| a.0.cmp(&b.0));
    let mut waited = false;
    for (_, file) in &locks {
        waited |= wait_for_lock(file, cancelled)?;
    }
    Ok(Locks {
        files: locks.into_iter().map(|(_, file)| file).collect(),
        waited,
    })
}

/// Writer locks on project directories ([`lock_projects`]), held until
/// dropped.
pub struct Locks {
    pub files: Vec<fs::File>,
    /// Whether another writer held one of them first, so that the tree may
    /// have changed since it was looked at.
    pub waited: bool,
}

/// Takes the lock on `file`, waiting while another writer holds it unless
/// `cancelled` says to stop. Whether it waited.
fn wait_for_lock(file: &fs::File, cancelled: api::Cancelled) -> Result<bool, String> {
    let mut waited = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(waited),
            Err(fs::TryLockError::WouldBlock) if cancelled() => {
                return Err("stopped while waiting for another build".to_string());
            }
            Err(fs::TryLockError::WouldBlock) => {
                waited = true;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(format!("cannot lock against other builds: {error}"));
            }
        }
    }
}

/// What locks `directory`, and the key that orders it among the others.
#[cfg(unix)]
fn project_lock(directory: &Path) -> io::Result<(String, fs::File)> {
    use std::os::unix::fs::MetadataExt;
    let file = fs::File::open(directory)?;
    let metadata = file.metadata()?;
    Ok((format!("{:x}:{:x}", metadata.dev(), metadata.ino()), file))
}

#[cfg(not(unix))]
fn project_lock(directory: &Path) -> io::Result<(String, fs::File)> {
    use std::hash::{Hash, Hasher};
    let path = fs::canonicalize(directory)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().to_lowercase().hash(&mut hasher);
    let key = format!("{:016x}", hasher.finish());
    let locks = upstream::state_dir("locks")
        .ok_or_else(|| io::Error::other("tsover has no cache directory for its locks"))?;
    fs::create_dir_all(&locks)?;
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join(&key))?;
    Ok((key, file))
}

/// A command line as tsover reads it and as the stock compiler gets it.
#[derive(Clone)]
pub struct CommandLine {
    /// The words, with response files expanded and tsover's flag taken out.
    pub words: Vec<String>,
    /// What the stock compiler gets: the command line as it was given, but
    /// for tsover's flag, so that a response file is still one (its first
    /// word is not the first of the command line).
    pub stock: Vec<String>,
    pub rewrite_operators: bool,
}

impl CommandLine {
    /// `args` after `prefix` (`--build` in build mode, which the stock
    /// command line starts with).
    pub fn parse(prefix: &[&str], args: &[String]) -> Result<Self, Vec<String>> {
        let mut stock: Vec<String> = prefix.iter().map(|word| word.to_string()).collect();
        stock.extend(without_flag(args, &[REWRITE_FLAG]));
        let Ok(expanded) = expand_response_files(args) else {
            return Err(stock);
        };
        let (words, rewrite_operators) = take_rewrite_flag(&expanded);
        // tsover's flag inside a response file would be an unknown option
        // to the stock compiler, which gets the expanded words instead.
        if has_flag(&expanded, &[REWRITE_FLAG]) && !has_flag(args, &[REWRITE_FLAG]) {
            stock.truncate(prefix.len());
            // The words of a response file are never the command line's
            // first, where `--build` would start build mode. Colour as the
            // compiler decides it goes first then, which changes nothing.
            if prefix.is_empty() && is_build(&words) {
                stock.push("--pretty".to_string());
                stock.push(report::default_pretty().to_string());
            }
            stock.extend(words.iter().cloned());
        }
        Ok(Self {
            words,
            stock,
            rewrite_operators,
        })
    }
}

/// What a `tsc` command line without `--build` asks for.
enum Route {
    /// The stock compiler's to answer, with this command line.
    Stock(Vec<String>),
    /// The stock compiler's to answer, with configs read as tsover reads
    /// them.
    Inspect(CommandLine),
    Watch(CommandLine),
    Compile(CommandLine),
}

fn route(args: &[String]) -> Route {
    let line = match CommandLine::parse(&[], args) {
        Ok(line) => line,
        // A response file tsover cannot expand: the stock compiler says
        // what is wrong with it.
        Err(stock) => return Route::Stock(stock),
    };
    // A flag given as `false` is not asked for.
    if PASSTHROUGH_FLAGS
        .iter()
        .any(|flag| flag_value(&line.words, &[flag]) == Some(true))
    {
        return Route::Stock(line.stock);
    }
    if INSPECTION_FLAGS
        .iter()
        .any(|flag| flag_value(&line.words, &[flag]) == Some(true))
    {
        return Route::Inspect(line);
    }
    // `--watch false` is not watching, and the compiler's own parser takes it
    // the same way.
    if flag_value(&line.words, &["--watch", "-w"]) == Some(true) {
        return Route::Watch(line);
    }
    Route::Compile(line)
}

/// Whether a command line is build mode, which needs `--build` first, like
/// stock `tsc`. Its flags differ (`-v` is `--verbose` there), so it is told
/// apart first.
fn is_build(args: &[String]) -> bool {
    args.first()
        .is_some_and(|first| matches!(normalized_flag(first).as_str(), "--build" | "-b"))
}

/// Splits off tsover's own flags, with an explicit `true` or `false` after
/// them.
pub fn take_rewrite_flag(args: &[String]) -> (Vec<String>, bool) {
    let rewrite = flag_value(args, &[REWRITE_FLAG]).unwrap_or(false);
    (without_flag(args, &[REWRITE_FLAG]), rewrite)
}

/// Whether a boolean flag is on, as its last occurrence says: a flag alone,
/// or followed by an explicit `true` or `false`.
pub fn flag_value(args: &[String], names: &[&str]) -> Option<bool> {
    let mut value = None;
    for (index, argument) in args.iter().enumerate() {
        if names.contains(&normalized_flag(argument).as_str()) {
            value = Some(args.get(index + 1).map(String::as_str) != Some("false"));
        }
    }
    value
}

/// `args` without a boolean flag and its explicit `true` or `false`.
pub fn without_flag(args: &[String], names: &[&str]) -> Vec<String> {
    let mut rest = Vec::new();
    let mut arguments = args.iter().peekable();
    while let Some(argument) = arguments.next() {
        if names.contains(&normalized_flag(argument).as_str()) {
            arguments.next_if(|next| matches!(next.as_str(), "true" | "false"));
        } else {
            rest.push(argument.clone());
        }
    }
    rest
}

/// A response file the compiler cannot read, or one that ends inside a
/// quoted word. The stock compiler reports it (TS5083 or TS6045) and builds
/// nothing.
#[derive(Debug, PartialEq, Eq)]
pub struct BadResponseFile;

/// Expands `@file` arguments the way the compiler does: the words of the
/// file, UTF-8 or UTF-16 after a byte order mark, separated by whitespace,
/// with double quotes around words that contain some.
pub fn expand_response_files(args: &[String]) -> Result<Vec<String>, BadResponseFile> {
    fn expand(args: &[String], depth: usize, out: &mut Vec<String>) -> Result<(), BadResponseFile> {
        for argument in args {
            match argument.strip_prefix('@').filter(|_| depth < 16) {
                Some(file) => {
                    let text = fs::read(file)
                        .ok()
                        .and_then(|bytes| report::decode_source(bytes).ok())
                        .ok_or(BadResponseFile)?;
                    expand(&response_file_words(&text)?, depth + 1, out)?;
                }
                None => out.push(argument.clone()),
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    expand(args, 0, &mut out)?;
    Ok(out)
}

fn response_file_words(text: &str) -> Result<Vec<String>, BadResponseFile> {
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&first) = chars.peek() {
        if first <= ' ' {
            chars.next();
            continue;
        }
        let mut word = String::new();
        if first == '"' {
            chars.next();
            loop {
                match chars.next() {
                    Some('"') => break,
                    Some(ch) => word.push(ch),
                    None => return Err(BadResponseFile),
                }
            }
        } else {
            while let Some(ch) = chars.next_if(|ch| *ch > ' ') {
                word.push(ch);
            }
        }
        words.push(word);
    }
    Ok(words)
}

/// `tsover tsc`, for neither the language server nor the API. The stock
/// compiler answers what does not need tsover before tsover prepares
/// anything of its own ([`handover`]).
pub fn main(args: &[String], locate: impl FnOnce() -> Result<Upstream, String>) -> i32 {
    if args.first().map(String::as_str) == Some(GUARD_FLAG) {
        return guard(&args[1..]);
    }
    let stock = match handover::Stock::find() {
        Ok(stock) => stock,
        Err(error) => {
            eprintln!("tsover: {error}");
            return 1;
        }
    };
    if let Handover::Answered(code) = front_door(&stock, args) {
        return code;
    }
    match locate() {
        Ok(upstream) => run(&upstream, args),
        Err(error) => {
            eprintln!("tsover: {error}");
            1
        }
    }
}

/// What the stock compiler answers of a command line, and what it leaves
/// to tsover.
fn front_door(stock: &handover::Stock, args: &[String]) -> Handover {
    if is_build(args) {
        return build::front_door(stock, &args[1..]);
    }
    match route(args) {
        Route::Stock(args) => Handover::Answered(exec_stock(&stock.compiler, &args)),
        Route::Inspect(line) => Handover::Answered(build::inspect(&stock.compiler, &line)),
        Route::Watch(_) => Handover::Takeover,
        Route::Compile(line) => handover::answer(stock, &line, handover::Kind::Compile),
    }
}

/// Runs a command line the front door left to tsover; a watcher starts as
/// `start` says.
fn run(upstream: &Upstream, args: &[String]) -> i32 {
    if is_build(args) {
        return build::run(upstream, &args[1..]);
    }
    match route(args) {
        Route::Stock(args) => passthrough(upstream, &args),
        Route::Inspect(line) => build::inspect(&stock_compiler(upstream), &line),
        Route::Watch(line) => watch::compile(upstream, &line),
        Route::Compile(line) => compile_through_tsover(upstream, &line),
    }
}

/// Compiles with tsover, which hands what turns out not to need it to the
/// stock compiler, and incremental projects to its own build.
fn compile_through_tsover(upstream: &Upstream, line: &CommandLine) -> i32 {
    let (args, rewrite_operators) = (&line.words, line.rewrite_operators);
    let known = handover::Known::new(handover::Kind::Compile, args);
    let needed_before = known.needed_before();
    let mut remember = match needed_before {
        true => Remember::No,
        false => Remember::Yes,
    };
    loop {
        let mut session = match Session::start(upstream, &[], remember, api::never) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("tsover: {error}");
                return 1;
            }
        };
        let compilation = compile(&mut session, args, rewrite_operators, Run::Once, None);
        if !needed_before
            && matches!(
                compilation,
                Ok(Compilation::Compiled(_) | Compilation::Incremental(..))
            )
        {
            known.needed();
        }
        let code = match compilation {
            Ok(Compilation::Stock(evidence)) => {
                drop(session);
                match run_plain(upstream, &line.stock, &known, &mut remember, evidence) {
                    Some(code) => code,
                    None => continue,
                }
            }
            Ok(Compilation::Compiled(compiled)) => {
                let stdout = io::stdout();
                let mut out = stdout.lock();
                match print(&mut session, &compiled, &mut out) {
                    Ok(()) => compiled.exit_code,
                    Err(error) => {
                        eprintln!("tsover: {error}");
                        1
                    }
                }
            }
            Ok(Compilation::Incremental(config, options)) => {
                drop(session);
                build::run(
                    upstream,
                    &incremental_build_args(&config, &options, rewrite_operators),
                )
            }
            Err(error) => {
                eprintln!("tsover: {error}");
                1
            }
        };
        return code;
    }
}

/// Runs the stock compiler for a program found plain, and remembers it.
/// `None` when the finding cannot be relied on: it was made without the
/// compiler's looks ([`Remember::No`]), so nothing can show that it still
/// holds once other writers are waited for, or what it rests on changed
/// while they were. The program is then decided again, seeing every look.
pub fn run_plain(
    upstream: &Upstream,
    stock: &[String],
    known: &handover::Known,
    remember: &mut Remember,
    evidence: Option<handover::Evidence>,
) -> Option<i32> {
    let unseen = evidence
        .as_ref()
        .is_some_and(|evidence| evidence.lookups.is_none());
    if unseen && *remember == Remember::No {
        *remember = Remember::Yes;
        return None;
    }
    let plain = remember_plain(known, evidence);
    let code = exec_plain(&stock_compiler(upstream), stock, &plain);
    if code.is_none() {
        *remember = Remember::Yes;
    }
    code
}

/// `tsc -b` arguments that build `config` with `options`, the options of a
/// `tsc -p` command line made only of `BUILD_COMPATIBLE_OPTIONS`. They are
/// spelled out in full: a short flag can mean something else in build mode
/// (`-d` is `--declaration` there and `--dry` here).
pub fn incremental_build_args(
    config: &Path,
    options: &Map<String, Value>,
    rewrite_operators: bool,
) -> Vec<String> {
    let mut build_args = vec![config.to_string_lossy().into_owned()];
    for (option, value) in options {
        let value = match value {
            Value::Bool(value) => value.to_string(),
            Value::String(value) => value.clone(),
            _ => continue,
        };
        if option != "project" {
            build_args.push(format!("--{option}"));
            build_args.push(value);
        }
    }
    if rewrite_operators {
        build_args.push("--rewriteOperators".to_string());
    }
    build_args
}

/// One API process, reused across compilations in watch mode.
pub struct Session {
    pub api: Api,
    /// The stock compiler itself, for what only its command line can tell.
    pub compiler: PathBuf,
    /// Its own lib directory, which listings name instead of the overlay.
    stock_lib_dir: Option<String>,
    pub cwd_text: String,
    pub files: Files,
    snapshots: Vec<Value>,
    /// Whether to give up, asked while waiting for other writers.
    pub cancelled: api::Cancelled,
    /// What a watcher's last compilation left for the next.
    kept: Option<Kept>,
    /// What a watcher found its outputs to hold.
    outputs: Outputs,
}

/// Whether a session's programs may be remembered as plain
/// ([`handover::Known`]), which takes seeing every look the compiler takes.
/// A watcher never hands its program over, so it remembers none, and a
/// command line whose program needed tsover last time
/// ([`handover::Known::needed_before`]) most likely needs it again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Remember {
    Yes,
    No,
}

impl Session {
    /// Starts the compiler. With [`Remember::Yes`] it looks at the disk
    /// through tsover, so that what its first programs rest on is known
    /// ([`Api::take_lookups`]) and a plain one can be remembered. Starting
    /// gives up once `cancelled` says so.
    pub fn start(
        upstream: &Upstream,
        callbacks: &[&str],
        remember: Remember,
        cancelled: api::Cancelled,
    ) -> Result<Self, String> {
        Self::start_with(upstream, callbacks, remember, |_| {}, cancelled)
    }

    /// [`Session::start`], calling `started` as soon as the compiler runs.
    /// Without [`Remember::Yes`], the compiler looks at the disk itself,
    /// which saves a round trip for each look.
    pub fn start_with(
        upstream: &Upstream,
        callbacks: &[&str],
        remember: Remember,
        started: impl FnOnce(api::Stopper),
        cancelled: api::Cancelled,
    ) -> Result<Self, String> {
        let cwd = std::env::current_dir()
            .map_err(|error| format!("cannot read the working directory: {error}"))?;
        let mut all = match remember {
            Remember::Yes => api::LOOKUPS.to_vec(),
            Remember::No => Vec::new(),
        };
        for callback in callbacks {
            if !all.contains(callback) {
                all.push(callback);
            }
        }
        let mut api = Api::spawn(upstream, &cwd, &all, cancelled)?;
        if remember == Remember::Yes {
            api.record_lookups(handover::seen);
        }
        started(api.stopper());
        let initialized = api.request("initialize", Value::Null)?;
        let cwd_text = initialized
            .get("currentDirectory")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| cwd.to_string_lossy().replace('\\', "/"));
        Ok(Self {
            api,
            compiler: stock_compiler(upstream),
            stock_lib_dir: upstream::stock_lib_dir(&upstream.lib_dir)
                .map(|dir| dir.to_string_lossy().replace('\\', "/")),
            cwd_text,
            files: Files::new(upstream.lib_dir.to_string_lossy().replace('\\', "/")),
            snapshots: Vec::new(),
            cancelled,
            kept: None,
            outputs: Outputs::default(),
        })
    }

    /// A file of a program as the stock compiler names it: a lib file in its
    /// own directory rather than in tsover's overlay.
    pub fn stock_name(&self, name: &str) -> String {
        match (&self.stock_lib_dir, name.strip_prefix(&self.files.lib_dir)) {
            (Some(dir), Some(rest)) if rest.starts_with('/') => format!("{dir}{rest}"),
            _ => name.to_string(),
        }
    }

    /// Releases `snapshots`.
    fn release(&mut self, snapshots: Vec<Value>) {
        for snapshot in snapshots {
            let _ = self.api.request("release", json!({ "snapshot": snapshot }));
        }
    }

    /// `base` brought up to date with the files in `changed`, which changed
    /// on disk, and with `layer`, text that replaces what it had: the
    /// compiler parses again only what changed.
    fn update_program(
        &mut self,
        base: &Program,
        changed: &[String],
        layer: Option<Map<String, Value>>,
    ) -> Result<Program, String> {
        let mut changes = json!({
            "fileNotifications": { "changed": changed },
            "ensurePrograms": true,
        });
        if let Some(files) = layer {
            changes["fileSystem"] = json!({ "kind": "layer", "files": files });
        }
        let response = self.api.request(
            "updateSnapshot",
            json!({ "snapshot": base.snapshot, "changes": changes }),
        )?;
        let snapshot = response
            .get("snapshot")
            .filter(|snapshot| snapshot.is_u64())
            .cloned()
            .ok_or_else(|| api::malformed("updateSnapshot"))?;
        self.snapshots.push(snapshot.clone());
        // Only the projects that changed are listed.
        let project = response
            .get("projects")
            .and_then(Value::as_array)
            .and_then(|projects| projects.first())
            .and_then(|project| project.get("handle"))
            .cloned()
            .unwrap_or_else(|| base.project.clone());
        Ok(Program { snapshot, project })
    }
}

/// What a watcher's compilation leaves for the next: how the command line
/// read, and the programs made, which the next compilation brings up to
/// date when only their files changed instead of making them again.
pub struct Kept {
    setup: Setup,
    programs: Programs,
}

impl Kept {
    /// Whether the programs can be brought up to date after `changed`
    /// changed: when each is a file of the program. Any other change, to
    /// the config or a file the compiler only looked at, can change what
    /// the program is made of, or how.
    fn holds(&self, changed: &[String]) -> bool {
        changed
            .iter()
            .all(|file| self.programs.names.contains(file))
    }
}

/// The programs of a compilation, each made with a layer kept with the
/// layer it was given ([`layer_changes`]).
struct Programs {
    names: HashSet<String>,
    plain: Program,
    /// The program the checker sees.
    checked: Option<(Program, Map<String, Value>)>,
    /// The program JavaScript comes from, when not the plain one.
    javascript: Option<(Program, Map<String, Value>)>,
}

/// The program of `definition` with `layer`: `kept`, the program made last
/// time with the layer it was given, brought up to date with the files in
/// `changed` and the layer's changes, or else a new one. Returns it with
/// the layer it was given in all.
fn layered_program(
    session: &mut Session,
    definition: &Value,
    layer: &Map<String, Value>,
    kept: Option<(Program, Map<String, Value>)>,
    changed: &[String],
) -> Result<(Program, Map<String, Value>), String> {
    if let Some((base, given)) = kept {
        if let Some((changes, given)) = layer_changes(&given, layer, &mut session.files) {
            let program = session.update_program(&base, changed, Some(changes))?;
            return Ok((program, given));
        }
    }
    let program = create_program(session, definition, (!layer.is_empty()).then_some(layer))?;
    Ok((program, layer.clone()))
}

/// What brings a program given the layer `given` up to `layer`: the text
/// of each file `layer` has otherwise, and of each file only `given` has,
/// the file's own text, as it would be read without the layer, since a
/// layer given once stays. Returns it with the layer given in all, or
/// `None` when a file only `given` has cannot be read.
fn layer_changes(
    given: &Map<String, Value>,
    layer: &Map<String, Value>,
    files: &mut Files,
) -> Option<(Map<String, Value>, Map<String, Value>)> {
    let mut changes = Map::new();
    let mut all = layer.clone();
    for (name, text) in layer {
        if given.get(name) != Some(text) {
            changes.insert(name.clone(), text.clone());
        }
    }
    for (name, then) in given {
        if layer.contains_key(name) {
            continue;
        }
        let own = Value::String(files.get(name)?.original.clone());
        if *then != own {
            changes.insert(name.clone(), own.clone());
        }
        all.insert(name.clone(), own);
    }
    Some((changes, all))
}

/// Whether a program needs tsover, given the files it is made of. One that
/// does not is compiled by the stock compiler with its own lib files, so
/// that what it prints and writes, build info included, is the stock
/// compiler's by construction.
///
/// A program needs tsover when one of its sources has an operator scope
/// (`'use tsover'` or `'use gpu'`) with an operator to rewrite, or when it
/// includes the `tsover-runtime` declarations: its operators outside scopes
/// are explained, and `tsover-runtime/disable` is honoured. This is the one
/// place that decides it, and the rule may change, so nothing else may
/// depend on what it is.
pub fn needs_tsover(files: &mut Files, names: &[String]) -> bool {
    let mut packages = HashMap::new();
    if names
        .iter()
        .any(|name| is_runtime_declaration(name, &mut packages))
    {
        return true;
    }
    mentioning_scopes(files, names).into_iter().any(|name| {
        files
            .get(name)
            .is_some_and(|file| file.transformed.is_some())
    })
}

/// The user sources among `names` whose text mentions a scope. Those not
/// read before ([`Files::forget`]) are read in parallel: reading is most of
/// the time a decision takes.
fn mentioning_scopes<'a>(files: &mut Files, names: &'a [String]) -> Vec<&'a String> {
    let unknown: Vec<&String> = names
        .iter()
        .filter(|name| {
            files.is_user_source(name)
                && !files.without_scopes.contains(*name)
                && !files.with_scopes.contains(*name)
        })
        .collect();
    let mentions = in_parallel(&unknown, |name| {
        report::read_source(name).map(|text| transform::may_contain_scope(&text))
    });
    for (name, mentions) in unknown.into_iter().zip(mentions) {
        match mentions {
            Ok(true) => files.with_scopes.insert(name.clone()),
            Ok(false) => files.without_scopes.insert(name.clone()),
            // Not known: read again next time.
            Err(_) => false,
        };
    }
    names
        .iter()
        .filter(|name| files.with_scopes.contains(*name))
        .collect()
}

/// `work` done for each of `items`, on several threads when there are
/// enough of them to be worth it.
pub fn in_parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    if items.len() < 64 || threads < 2 {
        return items.iter().map(work).collect();
    }
    let work = &work;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Vec<R>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("a reading thread panicked"))
            .collect()
    })
}

/// Whether `name` is a declaration file of the `tsover-runtime` package, as
/// the `package.json` nearest to it says, wherever the package is (a
/// workspace package is listed by its real path). `packages` remembers the
/// name found for each directory.
fn is_runtime_declaration(name: &str, packages: &mut HashMap<PathBuf, bool>) -> bool {
    let lower = name.to_ascii_lowercase();
    if ![".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return false;
    }
    let mut visited = Vec::new();
    let mut found = false;
    for directory in Path::new(name).ancestors().skip(1) {
        if let Some(&known) = packages.get(directory) {
            found = known;
            break;
        }
        visited.push(directory.to_path_buf());
        // A `package.json` without a name (one that only sets `type` for a
        // directory) does not end a package.
        let package_name = fs::read_to_string(directory.join("package.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|package| Some(package.get("name")?.as_str()?.to_string()));
        if let Some(package_name) = package_name {
            found = package_name == RUNTIME_MODULE;
            break;
        }
    }
    for directory in visited {
        packages.insert(directory, found);
    }
    found
}

pub fn find_config(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join("tsconfig.json"))
        .find(|candidate| candidate.is_file())
}

/// [`find_config`], with every place it looked noted as a lookup of the
/// compiler's ([`Api::note_lookup`]): a config that starts to apply nearer
/// changes the program as much as one the compiler read.
fn find_config_noted(api: &mut Api, start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join("tsconfig.json"))
        .find(|candidate| {
            api.note_lookup("fileExists", candidate);
            candidate.is_file()
        })
}

pub fn is_true(options: &Map<String, Value>, key: &str) -> bool {
    options.get(key).and_then(Value::as_bool) == Some(true)
}

pub fn as_strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub struct Program {
    pub snapshot: Value,
    pub project: Value,
}

pub fn create_program(
    session: &mut Session,
    definition: &Value,
    layer: Option<&Map<String, Value>>,
) -> Result<Program, String> {
    let mut params = json!({ "createPrograms": [definition] });
    if let Some(files) = layer {
        params["fileSystem"] = json!({ "kind": "layer", "files": files });
    }
    let response = session.api.request("createSnapshot", params)?;
    let snapshot = response
        .get("snapshot")
        .filter(|snapshot| snapshot.is_u64())
        .cloned()
        .ok_or_else(|| api::malformed("createSnapshot"))?;
    session.snapshots.push(snapshot.clone());
    let project = response
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|projects| projects.first())
        .and_then(|project| project.get("handle"))
        .cloned()
        .ok_or("createSnapshot: no project was created")?;
    Ok(Program { snapshot, project })
}

pub fn program_request(
    session: &mut Session,
    method: &str,
    program: &Program,
) -> Result<Value, String> {
    session.api.request(
        method,
        json!({ "snapshot": program.snapshot, "project": program.project }),
    )
}

fn program_diagnostics(
    session: &mut Session,
    method: &str,
    program: &Program,
) -> Result<Vec<Value>, String> {
    let response = program_request(session, method, program)?;
    api::diagnostics(method, Some(&response))
}

/// The rewritten files of a program that have directives, and what their
/// diagnostics are under the directives of their original text
/// ([`report::under_directives`]).
pub struct Directed<'a> {
    /// The checked program, from which a check with directives neutralized
    /// is made.
    pub program: &'a Program,
    /// The text the checker was given, by file.
    pub layer: &'a Map<String, Value>,
    pub rewritten: &'a Rewritten,
    pub checking: Checking,
}

impl Directed<'_> {
    /// Replaces what `semantic`, the program's converted semantic
    /// diagnostics, says about each rewritten file with directives with
    /// what a check of the file with its directives neutralized says, under
    /// the directives of its original text. Programs without such files
    /// take no second check.
    pub fn apply(
        &self,
        session: &mut Session,
        semantic: &mut Vec<Diagnostic>,
    ) -> Result<(), String> {
        let directed = self.rewritten.with_directives();
        if directed.is_empty() {
            return Ok(());
        }
        let mut layer = Map::new();
        for name in &directed {
            let neutral = self
                .layer
                .get(name)
                .and_then(Value::as_str)
                .and_then(|text| directives::neutralized(text, name));
            if let Some(text) = neutral {
                layer.insert(name.clone(), Value::String(text));
            }
        }
        let program = session.update_program(self.program, &[], Some(layer))?;
        let response = session.api.request(
            "getSemanticDiagnostics",
            json!({ "snapshot": program.snapshot, "project": program.project, "files": directed }),
        )?;
        let raw = api::diagnostics("getSemanticDiagnostics", Some(&response))?;
        semantic.retain(|diagnostic| !is_in(diagnostic, &directed));
        semantic.extend(directed_diagnostics(
            &mut session.files,
            self.rewritten,
            &directed,
            self.checking,
            &raw,
        ));
        Ok(())
    }
}

/// What the checker reports about each of `names`, rewritten files with
/// directives, under the directives of their original text: `raw` is what
/// it reports about them with the directives neutralized.
pub fn directed_diagnostics(
    files: &mut Files,
    rewritten: &Rewritten,
    names: &[String],
    checking: Checking,
    raw: &[Value],
) -> Vec<Diagnostic> {
    let mut unsuppressed = Vec::new();
    for diagnostic in raw {
        report::convert(diagnostic, files, true, &mut unsuppressed);
    }
    let mut directed = Vec::new();
    for name in names {
        let in_file = unsuppressed
            .iter()
            .filter(|diagnostic| is_in(diagnostic, [name]))
            .cloned()
            .collect();
        let original = rewritten.original(name).unwrap_or_default();
        directed.extend(report::under_directives(name, original, checking, in_file));
    }
    directed
}

/// Puts what the stock compiler reports on the names only tsover declares
/// that `original`, the text of user source `path`, mentions ([`unbound`])
/// in place of what the checker, which tsover gives them, reports on them:
/// TS2304 for `__tsover_add`, where tsover's checker finds nothing wrong.
/// Directives in the text apply to them as to the stock compiler's.
/// Returns whether an error was added.
pub fn unbound_names(
    path: &str,
    original: &str,
    checking: Checking,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let names = unbound::Names::find(original, path, None, None);
    if names.unbound.is_empty() || !directives::is_checked(original, path, checking) {
        return false;
    }
    let at = |diagnostic: &Diagnostic| {
        let location = diagnostic.location.as_ref()?;
        (location.file == path).then_some(location.start..location.end)
    };
    diagnostics.retain(|diagnostic| {
        at(diagnostic).is_none_or(|range| !names.replace(diagnostic.code, &range))
    });
    let mut directives = Directives::of(original, path);
    let unused: Vec<_> = directives.iter().flat_map(Directives::unused).collect();
    let mut added = false;
    for name in names.unbound {
        if directives
            .as_mut()
            .is_some_and(|directives| directives.hides(name.range.start))
        {
            continue;
        }
        added = true;
        diagnostics.push(Diagnostic {
            location: Some(report::Location {
                file: path.to_string(),
                start: name.range.start,
                end: name.range.end,
            }),
            severity: crate::diagnostics::Severity::Error,
            code: name.code,
            message: name.message,
            chain: Vec::new(),
            related: Vec::new(),
        });
    }
    // An `@ts-expect-error` the checker found unused hides one of them.
    let still_unused: Vec<_> = directives.iter().flat_map(Directives::unused).collect();
    diagnostics.retain(|diagnostic| {
        diagnostic.code != directives::UNUSED
            || at(diagnostic)
                .is_none_or(|range| !unused.contains(&range) || still_unused.contains(&range))
    });
    added
}

/// Whether `diagnostic` is about one of `files`.
pub fn is_in<'a>(diagnostic: &Diagnostic, files: impl IntoIterator<Item = &'a String>) -> bool {
    let Some(location) = &diagnostic.location else {
        return false;
    };
    files.into_iter().any(|file| *file == location.file)
}

/// What decides whether the checker applies directives in a file of a
/// program with `options`.
pub fn checking_of(options: &Map<String, Value>) -> Checking {
    Checking {
        check_js: options.get("checkJs").and_then(Value::as_bool),
        no_check: is_true(options, "noCheck"),
    }
}

/// The files of a program, in the compiler's order.
pub fn source_file_names(
    api: &mut Api,
    snapshot: &Value,
    project: &Value,
) -> Result<Vec<String>, String> {
    let names = api::list(
        "getSourceFileNames",
        api.request(
            "getSourceFileNames",
            json!({ "snapshot": snapshot, "project": project }),
        )?,
    )?;
    names
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::to_string)
                .ok_or_else(|| api::malformed("getSourceFileNames"))
        })
        .collect()
}

/// What the compiler made of a command line or a config file.
pub struct Parsed {
    pub options: Map<String, Value>,
    pub file_names: Vec<String>,
    pub errors: Vec<Value>,
    pub project_references: Value,
    /// The config as written, for its `include` patterns.
    pub raw: Value,
}

impl Parsed {
    pub fn from_response(method: &str, response: &Value) -> Result<Self, String> {
        let options = api::object(method, response.get("options").unwrap_or(&Value::Null))?;
        let file_names = api::array_field(method, response, "fileNames")?
            .iter()
            .map(|name| {
                name.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| api::malformed(method))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            options: options.clone(),
            file_names,
            errors: api::diagnostics(method, response.get("errors"))?,
            project_references: response
                .get("projectReferences")
                .cloned()
                .unwrap_or(Value::Null),
            raw: response.get("raw").cloned().unwrap_or(Value::Null),
        })
    }
}

pub fn parse_config_file(api: &mut Api, config: &str) -> Result<Parsed, String> {
    let response = api.request("parseConfigFile", json!({ "file": config }))?;
    Parsed::from_response("parseConfigFile", &response)
}

/// One emitted file, before it is written.
pub struct Output {
    pub file: String,
    pub text: String,
    pub source: Option<String>,
}

/// The files of an `emitToString` or `getJavaScriptEmit` answer.
pub fn outputs_of(method: &str, response: &Value) -> Result<Vec<Output>, String> {
    api::array_field(method, response, "outputFiles")?
        .iter()
        .map(|item| {
            let output = || {
                Some(Output {
                    file: item.get("fileName")?.as_str()?.to_string(),
                    text: item.get("text")?.as_str()?.to_string(),
                    source: item
                        .get("sourceFileName")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
            };
            output().ok_or_else(|| api::malformed(method))
        })
        .collect()
}

/// Lexically normalizes an absolute path with forward slashes.
pub fn normalize_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                parts.pop();
            }
            Component::CurDir | Component::RootDir => {}
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned());
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
        }
    }
    let joined = parts.join("/");
    if cfg!(windows)
        && path
            .components()
            .next()
            .is_some_and(|c| matches!(c, Component::Prefix(_)))
    {
        joined
    } else {
        format!("/{joined}")
    }
}

/// The rewritten operators of each file that the builtin operator applies
/// to, by the start of their token in the original text: the runtime
/// rewrite leaves them as they are (see [`builtins`]).
pub type Natives = HashMap<String, HashSet<u32>>;

/// Rewritten sources, keyed by file name, for remapping source maps.
pub struct Rewritten {
    files: HashMap<String, (String, transform::Transformed)>,
    /// The user sources read, rewritten or not, that mention a name only
    /// tsover declares, with their text ([`unbound_names`]).
    mentions: HashMap<String, String>,
}

impl Rewritten {
    pub fn new() -> Self {
        Self {
            files: HashMap::new(),
            mentions: HashMap::new(),
        }
    }

    /// Notes the text of a user source, `original`, if it mentions a name
    /// only tsover declares.
    pub fn note_mentions(&mut self, file: &str, original: &str) {
        if original.contains(transform::SCAFFOLDING_PREFIX) {
            self.mentions.insert(file.to_string(), original.to_string());
        }
    }

    /// The user sources read that mention a name only tsover declares,
    /// with their text.
    pub fn mentions(&self) -> impl Iterator<Item = (&String, &String)> {
        self.mentions.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn contains(&self, file: &str) -> bool {
        self.files.contains_key(file)
    }

    /// The rewritten files.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }

    /// The rewritten files whose original text has directives.
    pub fn with_directives(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|(name, (original, _))| Directives::of(original, name).is_some())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The original text of a rewritten file.
    pub fn original(&self, file: &str) -> Option<&str> {
        self.files.get(file).map(|(original, _)| original.as_str())
    }

    pub fn insert(&mut self, file: &str, original: String, transformed: transform::Transformed) {
        self.files.insert(file.to_string(), (original, transformed));
    }

    /// Rewrites `names` for the checker, keeping the rewritten text for a
    /// layer. Files are read as [`Files::get`] reads them, once for as long
    /// as they do not change.
    pub fn collect(names: &[String], files: &mut Files) -> (Self, Map<String, Value>) {
        let mut rewritten = Self::new();
        let mut layer = Map::new();
        for name in names {
            if !files.is_user_source(name) {
                continue;
            }
            let Some(file) = files.get(name) else {
                continue;
            };
            rewritten.note_mentions(name, &file.original);
            if let Some(output) = &file.transformed {
                layer.insert(name.clone(), Value::String(output.text.clone()));
                rewritten.insert(name, file.original.clone(), output.clone());
            }
        }
        (rewritten, layer)
    }

    /// Finds which operators of the files of `names` rewritten here the
    /// builtin operator applies to, asking the program (`snapshot`,
    /// `project`) that holds their check-mode rewrite. Files in `natives`
    /// already are not asked about again.
    pub fn find_natives(
        &self,
        api: &mut Api,
        snapshot: &Value,
        project: &Value,
        names: &[String],
        natives: &mut Natives,
    ) -> Result<(), String> {
        for name in names {
            let Some((original, transformed)) = self.files.get(name) else {
                continue;
            };
            if !natives.contains_key(name) {
                let sites =
                    builtins::native_sites(api, snapshot, project, name, original, transformed)?;
                natives.insert(name.clone(), sites);
            }
        }
        Ok(())
    }

    /// Rewrites `names` for running ([`runtime_rewrite`]), keeping the
    /// rewritten text for a layer. Files whose helpers cannot be bound are
    /// reported in `errors` and left out.
    pub fn collect_runtime(
        names: &[String],
        files: &Files,
        options: &Map<String, Value>,
        natives: &Natives,
        errors: &mut Vec<Diagnostic>,
    ) -> (Self, Map<String, Value>) {
        let mut rewritten = Self::new();
        let mut layer = Map::new();
        for name in names {
            if !files.is_emitted_source(name) {
                continue;
            }
            let Ok(text) = report::read_source(name) else {
                continue;
            };
            match runtime_rewrite(&text, name, options, natives.get(name)) {
                Some(Ok(output)) => {
                    layer.insert(name.clone(), Value::String(output.text.clone()));
                    rewritten.insert(name, text, output);
                }
                Some(Err(message)) => errors.push(binding_error(name, message)),
                None => {}
            }
        }
        (rewritten, layer)
    }

    /// Translates the source maps of `output` (a `.map` file, or JavaScript
    /// with an inline map) from rewritten text back to the original.
    /// `sources` says where the `sources` entries of a map are relative to.
    pub fn remap(&self, output: &mut Output, sources: &SourceDirs) {
        if self.files.is_empty() {
            return;
        }
        let mappings: HashMap<&str, TextMapping> = self
            .files
            .iter()
            .map(|(name, (original, transformed))| {
                (
                    name.as_str(),
                    TextMapping::new(original, &transformed.text, &transformed.map),
                )
            })
            .collect();
        let lower = output.file.to_ascii_lowercase();
        let is_map = lower.ends_with(".map");
        if !is_map && !is_javascript(&lower) {
            return;
        }
        let resolve = |count: usize, source: &str| {
            // An emitted file has one source; the compiler says which.
            if let (Some(known), 1) = (&output.source, count) {
                return mappings.get(known.as_str());
            }
            sources
                .resolve(&output.file, &source_root_of(&output.text, is_map), source)
                .and_then(|name| mappings.get(name.as_str()))
        };
        let remapped = if is_map {
            sourcemap::remap_text(&output.text, resolve)
        } else {
            sourcemap::remap_inline(&output.text, resolve)
        };
        if let Some(text) = remapped {
            output.text = text;
        }
    }
}

impl Default for Rewritten {
    fn default() -> Self {
        Self::new()
    }
}

/// The module `--rewriteOperators` output takes its helpers from.
const RUNTIME_MODULE: &str = "tsover-runtime";

/// The runtime rewrite of `original` (the file `file`, compiled with
/// `options`), with the helpers it calls bound the way the compiler will
/// load them in that file ([`emitted_format`]): an `import` in an ES
/// module, a `require` in a CommonJS one. `None` when there is nothing to
/// rewrite, and an error for the user when the helpers cannot be bound.
///
/// A script (a file the compiler does not take for a module) stays one: an
/// `import` would make it a module, and a `require` may not exist where it
/// runs. It calls the helpers `tsover-runtime` installs as globals, so the
/// runtime has to be loaded before it.
///
/// The operators in `native` stay as they are; a file where every operator
/// does needs no rewrite, and gets no helpers.
pub fn runtime_rewrite(
    original: &str,
    file: &str,
    options: &Map<String, Value>,
    native: Option<&HashSet<u32>>,
) -> Option<Result<transform::Transformed, String>> {
    let rewrite = transform::Options {
        native: native.cloned().unwrap_or_default(),
        ..transform::Options::default()
    };
    let output = transform::transform_with(original, file, Mode::Runtime, &rewrite)?;
    let kind = match emitted_format(original, file, options) {
        Format::Script => return Some(Ok(output)),
        Format::CommonJs => bind::ModuleKind::CommonJs,
        Format::Esm => bind::ModuleKind::Esm,
    };
    Some(bind::bind_runtime_as(
        original,
        file,
        output,
        RUNTIME_MODULE,
        kind,
    ))
}

/// What the compiler makes of a file it emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Not a module: its top-level declarations are global.
    Script,
    /// A module emitted as CommonJS, which loads others with `require`.
    CommonJs,
    /// A module emitted with `import` declarations (any ES module format, and
    /// `module: preserve`, which keeps them).
    Esm,
}

/// `module`, `moduleResolution`, `moduleDetection` and `jsx` as the
/// compiler's options carry them.
const MODULE_COMMONJS: u64 = 1;
/// `node16`, `node18`, `node20` and `nodenext`.
const MODULE_NODE: std::ops::RangeInclusive<u64> = 100..=199;
const MODULE_NODENEXT: u64 = 199;
const RESOLUTION_NODE16: u64 = 3;
const RESOLUTION_NODENEXT: u64 = 99;
const RESOLUTION_BUNDLER: u64 = 100;
const DETECTION_AUTO: u64 = 1;
const DETECTION_LEGACY: u64 = 2;
const DETECTION_FORCE: u64 = 3;
const JSX_REACT_JSX: [u64; 2] = [4, 5];
/// `target` below ES2015, where an unset `module` means CommonJS.
const TARGET_ES2015: u64 = 2;
/// `module: preserve`, which emits each import and export as it is written.
const MODULE_PRESERVE: u64 = 200;

/// Whether the compiler takes `file` (with the text `text`) for a module, and
/// how it emits it, decided the way the compiler decides it: from the
/// options, the extension, the nearest `package.json` and the file's syntax
/// (`getEmitModuleFormatOfFile`, `getImpliedNodeFormatForFile` and
/// `isFileProbablyExternalModule` with the module detection in effect).
pub fn emitted_format(text: &str, file: &str, options: &Map<String, Value>) -> Format {
    let number = |key: &str| options.get(key).and_then(Value::as_u64);
    let module = number("module").unwrap_or_else(|| {
        if number("target").is_some_and(|target| target < TARGET_ES2015) {
            MODULE_COMMONJS
        } else {
            99
        }
    });
    let resolution = number("moduleResolution").unwrap_or(match module {
        MODULE_NODENEXT => RESOLUTION_NODENEXT,
        node if MODULE_NODE.contains(&node) => RESOLUTION_NODE16,
        _ => RESOLUTION_BUNDLER,
    });
    let lower = file.to_ascii_lowercase();
    let has_extension = |extensions: &[&str]| extensions.iter().any(|end| lower.ends_with(end));
    let package_type = || bind::package_type(Path::new(file));
    // The format Node would load the file in, where the compiler asks.
    let implied = if has_extension(&[".mts", ".mjs"]) {
        Some(Format::Esm)
    } else if has_extension(&[".cts", ".cjs"]) {
        Some(Format::CommonJs)
    } else if [RESOLUTION_NODE16, RESOLUTION_NODENEXT].contains(&resolution)
        || file.contains("/node_modules/")
    {
        Some(match package_type() {
            Some(bind::ModuleKind::Esm) => Format::Esm,
            _ => Format::CommonJs,
        })
    } else {
        None
    };
    let implied_for_emit = if MODULE_NODE.contains(&module) {
        implied
    } else {
        implied.filter(|format| {
            let (types, extensions) = match format {
                Format::Esm => (bind::ModuleKind::Esm, [".mts", ".mjs"]),
                _ => (bind::ModuleKind::CommonJs, [".cts", ".cjs"]),
            };
            has_extension(&extensions) || package_type() == Some(types)
        })
    };
    let detection = number("moduleDetection").unwrap_or(if MODULE_NODE.contains(&module) {
        DETECTION_FORCE
    } else {
        DETECTION_AUTO
    });
    let syntax = Syntax::of(text, file);
    let is_module = match detection {
        DETECTION_FORCE => true,
        DETECTION_LEGACY => syntax.module,
        _ => {
            syntax.module
                || (syntax.jsx && number("jsx").is_some_and(|jsx| JSX_REACT_JSX.contains(&jsx)))
                || implied_for_emit == Some(Format::Esm)
                || has_extension(&[".mts", ".mjs", ".cts", ".cjs"])
        }
    };
    if !is_module {
        return Format::Script;
    }
    implied_for_emit.unwrap_or(match module {
        MODULE_COMMONJS => Format::CommonJs,
        // `export =` and `import x = require(...)` come out as CommonJS, and
        // a file without module syntax (a module only by detection) comes
        // out as it is, for whatever loads it to decide.
        MODULE_PRESERVE
            if syntax.commonjs
                || (!syntax.module && package_type() == Some(bind::ModuleKind::CommonJs)) =>
        {
            Format::CommonJs
        }
        _ => Format::Esm,
    })
}

/// What a file's syntax says about it as a module.
struct Syntax {
    /// It is a module: it has an `import` or `export` declaration, `export
    /// =`, `import x = require(...)` or `import.meta`.
    module: bool,
    /// It has `export =` or a value `import x = require(...)`.
    commonjs: bool,
    /// It has JSX, which makes a module with the automatic JSX runtime.
    jsx: bool,
}

impl Syntax {
    fn of(text: &str, file: &str) -> Self {
        use oxc_ast::ast::{
            ImportMeta, ImportOrExportKind, JSXElement, JSXFragment, ModuleDeclaration, Statement,
            TSModuleReference,
        };
        use oxc_ast_visit::{walk, Visit};

        #[derive(Default)]
        struct Found {
            import_meta: bool,
            jsx: bool,
        }
        impl<'a> Visit<'a> for Found {
            fn visit_import_meta(&mut self, _: &ImportMeta) {
                self.import_meta = true;
            }
            fn visit_jsx_element(&mut self, element: &JSXElement<'a>) {
                self.jsx = true;
                walk::walk_jsx_element(self, element);
            }
            fn visit_jsx_fragment(&mut self, fragment: &JSXFragment<'a>) {
                self.jsx = true;
                walk::walk_jsx_fragment(self, fragment);
            }
        }

        let allocator = oxc_allocator::Allocator::default();
        let source_type = oxc_span::SourceType::from_path(file).unwrap_or_default();
        let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
        let body = &parsed.program.body;
        let required = |statement: &Statement, values_only: bool| {
            matches!(
                statement,
                Statement::TSImportEqualsDeclaration(declaration)
                    if matches!(declaration.module_reference, TSModuleReference::ExternalModuleReference(_))
                        && (!values_only || declaration.import_kind == ImportOrExportKind::Value)
            )
        };
        let declares = body.iter().any(|statement| {
            matches!(
                statement.as_module_declaration(),
                Some(declaration) if !matches!(declaration, ModuleDeclaration::TSNamespaceExportDeclaration(_))
            ) || required(statement, false)
        });
        let commonjs = body.iter().any(|statement| {
            matches!(statement, Statement::TSExportAssignment(_)) || required(statement, true)
        });
        let mut found = Found::default();
        found.visit_program(&parsed.program);
        Self {
            module: declares || found.import_meta,
            commonjs,
            jsx: found.jsx,
        }
    }
}

/// The error for a file whose helpers cannot be bound, at its start.
pub fn binding_error(file: &str, message: String) -> Diagnostic {
    Diagnostic {
        location: Some(report::Location {
            file: file.to_string(),
            start: 0,
            end: 0,
        }),
        severity: crate::diagnostics::Severity::Error,
        code: BINDING_ERROR,
        message,
        chain: Vec::new(),
        related: Vec::new(),
    }
}

/// tsover's code for a file whose runtime helpers cannot be bound.
const BINDING_ERROR: i64 = 95197;

/// Where an emitted file comes among the outputs of its source, in the
/// order the compiler writes them: JavaScript, then declarations, each
/// after its map. Anything else (build info) comes last.
pub fn output_kind(file: &str) -> usize {
    let lower = file.to_ascii_lowercase();
    let (mapped, is_map) = match lower.strip_suffix(".map") {
        Some(mapped) => (mapped, true),
        None => (lower.as_str(), false),
    };
    let kind = if is_declaration(mapped) {
        2
    } else if is_javascript(mapped) {
        0
    } else {
        return 4;
    };
    kind + usize::from(!is_map)
}

fn is_declaration(path: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|extension| path.ends_with(extension))
}

pub fn is_javascript(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".js", ".mjs", ".cjs", ".jsx"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// The `sourceRoot` of a map file, or of the map inlined into JavaScript.
fn source_root_of(text: &str, is_map: bool) -> String {
    let map = if is_map {
        serde_json::from_str::<Value>(text).ok()
    } else {
        sourcemap::inline_map(text)
    };
    map.and_then(|map| map.get("sourceRoot")?.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Where the `sources` of emitted source maps point.
///
/// Without `sourceRoot`, an entry is relative to the map's directory. With
/// one, the compiler writes it relative to the project's common source
/// directory instead, which the map does not record, so it comes from the
/// project that emitted the map.
#[derive(Default)]
pub struct SourceDirs {
    projects: Vec<SourceProject>,
}

struct SourceProject {
    /// Directories the project's outputs are written under.
    output_roots: Vec<String>,
    common_source_dir: String,
    /// The project's own files, to tell which project of several writing
    /// into one directory a map names a file of.
    files: HashSet<String>,
}

impl SourceDirs {
    /// One project, or the program of a `tsc -p` compilation.
    pub fn add(&mut self, options: &Map<String, Value>, config: Option<&str>, files: &[String]) {
        let Some(common_source_dir) = common_source_directory(options, config, files) else {
            return;
        };
        let mut output_roots: Vec<String> = ["declarationDir", "outDir"]
            .iter()
            .filter_map(|key| options.get(*key).and_then(Value::as_str))
            .map(|dir| normalize_path(Path::new(dir)))
            .collect();
        if output_roots.is_empty() {
            output_roots.push(common_source_dir.clone());
        }
        self.projects.push(SourceProject {
            output_roots,
            common_source_dir,
            files: files
                .iter()
                .map(|file| normalize_path(Path::new(file)))
                .collect(),
        });
    }

    /// The file a `sources` entry of the map in (or inlined into) `output`
    /// names, when it can be told for certain.
    pub fn resolve(&self, output: &str, source_root: &str, source: &str) -> Option<String> {
        let source = source.strip_prefix("file://").unwrap_or(source);
        // Rooted is enough: on Windows a map may name `/p/a.ts`, which has no
        // drive and so is not "absolute" there.
        if Path::new(source).has_root() {
            return Some(normalize_path(Path::new(source)));
        }
        if source_root.is_empty() {
            let directory = Path::new(output).parent()?;
            return Some(normalize_path(&directory.join(source)));
        }
        let output = normalize_path(Path::new(output));
        // The project the map belongs to writes into the innermost directory
        // around it: one project's `outDir` can hold another's.
        let depth = |project: &SourceProject| {
            project
                .output_roots
                .iter()
                .filter(|root| is_within(&output, root))
                .map(String::len)
                .max()
        };
        let innermost = self.projects.iter().filter_map(depth).max()?;
        let candidates: Vec<(&SourceProject, String)> = self
            .projects
            .iter()
            .filter(|project| depth(project) == Some(innermost))
            .map(|project| {
                let file = normalize_path(&Path::new(&project.common_source_dir).join(source));
                (project, file)
            })
            .collect();
        // Projects that share an output directory: the entry names a file of
        // the project that emitted the map, when only one has it; otherwise
        // it must name the same file for each of them.
        let own: Vec<&String> = candidates
            .iter()
            .filter(|(project, file)| project.files.contains(file))
            .map(|(_, file)| file)
            .collect();
        let found: Vec<&String> = match own.is_empty() {
            true => candidates.iter().map(|(_, file)| file).collect(),
            false => own,
        };
        let first = found.first()?;
        found
            .iter()
            .all(|other| other == first)
            .then(|| first.to_string())
    }
}

fn is_within(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory.trim_end_matches('/'))
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The directory the compiler mirrors into `outDir`: `rootDir`, the config
/// file's directory for a composite project, or else the longest common
/// directory of the files it emits.
pub fn common_source_directory(
    options: &Map<String, Value>,
    config: Option<&str>,
    files: &[String],
) -> Option<String> {
    if let Some(root) = options.get("rootDir").and_then(Value::as_str) {
        return Some(normalize_path(Path::new(root)));
    }
    if let (true, Some(config)) = (is_true(options, "composite"), config) {
        return Path::new(config).parent().map(normalize_path);
    }
    let mut common: Option<Vec<&str>> = None;
    for file in files {
        let lower = file.to_ascii_lowercase();
        let emitted = !lower.contains("/node_modules/")
            && (transform::is_supported_file(file) || is_javascript(file));
        if !emitted {
            continue;
        }
        let directory: Vec<&str> = file
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
            .split('/')
            .collect();
        common = Some(match common {
            None => directory,
            Some(previous) => previous
                .iter()
                .zip(&directory)
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| *a)
                .collect(),
        });
    }
    common.map(|parts| {
        let joined = parts.join("/");
        if joined.is_empty() {
            "/".to_string()
        } else {
            joined
        }
    })
}

/// An I/O error as the compiler words it: `open <path>: is a directory`.
pub fn describe_write_error(path: &str, error: &io::Error) -> String {
    let text = error.to_string();
    let text = match text.find(" (os error") {
        Some(end) => &text[..end],
        None => &text,
    };
    let mut chars = text.chars();
    let text = match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    };
    format!("Could not write file '{path}': open {path}: {text}.")
}

/// Writes one emitted file, reporting a failure like the compiler does.
pub fn write_output(output: &Output) -> Result<(), Diagnostic> {
    let path = Path::new(&output.file);
    let result = match path.parent() {
        Some(parent) => fs::create_dir_all(parent),
        None => Ok(()),
    }
    .and_then(|()| fs::write(path, &output.text));
    result.map_err(|error| write_error(describe_write_error(&output.file, &error)))
}

/// The compiler's diagnostic for a file it could not write.
pub fn write_error(message: String) -> Diagnostic {
    Diagnostic {
        location: None,
        severity: crate::diagnostics::Severity::Error,
        code: 5033,
        message,
        chain: Vec::new(),
        related: Vec::new(),
    }
}

/// Whether the file at the output's path holds exactly its text.
fn is_on_disk(output: &Output) -> bool {
    fs::read(&output.file).is_ok_and(|bytes| bytes == output.text.as_bytes())
}

/// What a watcher found its outputs to hold, with the stamp each had when
/// it was read, so that an output found there before and unchanged since
/// is not read again.
#[derive(Default)]
pub struct Outputs(HashMap<String, (String, crate::watch::Stamp)>);

impl Outputs {
    /// Whether the file at the output's path holds exactly its text
    /// ([`is_on_disk`]). Remembers what it found when `remember` says so.
    fn hold(&mut self, output: &Output, remember: bool) -> bool {
        // Stamped before it is read: a change after that shows next time.
        let stamp = crate::watch::stamp(Path::new(&output.file));
        let known = self
            .0
            .get(&output.file)
            .is_some_and(|(text, then)| stamp.is_some() && *then == stamp && *text == output.text);
        if known {
            return true;
        }
        let holds = is_on_disk(output);
        if holds && remember {
            self.0
                .insert(output.file.clone(), (output.text.clone(), stamp));
        }
        holds
    }
}

/// Writes `outputs`, in the order given, noting first that no build info
/// describes the outputs replaced ([`build::writers::replaced`]). Outputs
/// that are there already leave the build info that describes them as true
/// as it was: with `only_changed` only the others are written, and listed,
/// and otherwise every output is written again once one has changed.
/// Returns the outputs written or listed.
fn write_changed(
    session: &mut Session,
    outputs: &[Output],
    only_changed: bool,
    remember: bool,
    replaced: impl Fn() -> Result<(), String>,
    all: &mut Vec<Diagnostic>,
) -> Result<Vec<String>, String> {
    let stale: Vec<bool> = outputs
        .iter()
        .map(|output| !session.outputs.hold(output, remember))
        .collect();
    if !stale.contains(&true) {
        return Ok(match only_changed {
            true => Vec::new(),
            false => outputs.iter().map(|output| output.file.clone()).collect(),
        });
    }
    replaced()?;
    let writing = outputs
        .iter()
        .zip(&stale)
        .filter(|(_, stale)| !only_changed || **stale)
        .map(|(output, _)| output);
    Ok(write_outputs(writing, all))
}

/// Outputs a watcher's compilation emitted, held back until the watcher has
/// found that nothing the compilation read changed while it ran
/// ([`publish`]): a compilation reads its sources more than once, and only
/// then do its JavaScript, declarations and report all come from one state
/// of them.
pub struct Unwritten {
    outputs: Vec<Output>,
    only_changed: bool,
    /// Their output directories, whose build info no longer describes them
    /// once they are replaced.
    roots: Vec<PathBuf>,
    /// The directories locked while writing.
    locks: Vec<PathBuf>,
}

impl Unwritten {
    /// The files it writes.
    pub fn files(&self) -> impl Iterator<Item = &String> {
        self.outputs.iter().map(|output| &output.file)
    }

    /// Writes them ([`write_changed`]). Returns the outputs written or listed.
    fn write(
        self,
        session: &mut Session,
        remember: bool,
        all: &mut Vec<Diagnostic>,
    ) -> Result<Vec<String>, String> {
        let roots = self.roots;
        let replaced = || build::writers::replaced(&roots);
        write_changed(
            session,
            &self.outputs,
            self.only_changed,
            remember,
            replaced,
            all,
        )
    }
}

/// Writes what a watcher's compilation held back ([`Unwritten`]) under the
/// project's lock, and adds what it wrote and what could not be written to
/// the compilation.
pub fn publish(session: &mut Session, compiled: &mut Compiled) -> Result<(), String> {
    let Some(unwritten) = compiled.unwritten.take() else {
        return Ok(());
    };
    let _locks = lock_projects(&unwritten.locks, session.cancelled)?;
    let written = unwritten.write(session, true, &mut compiled.diagnostics)?;
    compiled.emitted.extend(written);
    report::sort_and_dedup(&mut compiled.diagnostics);
    Ok(())
}

/// Writes emitted files, reporting failures like the compiler does.
pub fn write_outputs<'a>(
    outputs: impl IntoIterator<Item = &'a Output>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<String> {
    let mut written = Vec::new();
    for output in outputs {
        match write_output(output) {
            Ok(()) => written.push(output.file.clone()),
            Err(error) => diagnostics.push(error),
        }
    }
    written
}

/// The outcome of one compilation, ready to print.
pub struct Compiled {
    /// Whether the compilation brought the last one's programs up to date,
    /// in which case the compiler looked again only at what changed.
    pub reused: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub exit_code: i32,
    pub pretty: bool,
    /// `--quiet`: no diagnostics, only the summary.
    pub quiet: bool,
    pub emitted: Vec<String>,
    /// What a watcher's compilation emitted and did not write yet.
    pub unwritten: Option<Unwritten>,
    pub program_files: Vec<String>,
    pub list_files: bool,
    /// What `--explainFiles` prints.
    pub explanation: Option<String>,
    pub list_emitted_files: bool,
    pub statistics: Vec<(String, String)>,
    /// What `--pprofDir` wrote, named the way the compiler names it.
    pub profiles: Vec<(&'static str, String)>,
    /// What a watcher needs to look at.
    pub config_file: Option<PathBuf>,
    /// The config the command line names, when it is not there: a watcher
    /// waits for it to come back.
    pub sought_config: Option<PathBuf>,
    pub root_files: Vec<String>,
    /// Where new inputs could appear besides the config's own directory.
    pub watch_directories: Vec<PathBuf>,
    pub options: Map<String, Value>,
    pub preserve_watch_output: bool,
}

/// What `compile` decided to do.
pub enum Compilation {
    Compiled(Box<Compiled>),
    /// The stock compiler answers, with the same arguments: its usage text,
    /// or output only it can produce for a project with nothing to rewrite.
    /// What the finding rests on, for a program of a config.
    Stock(Option<handover::Evidence>),
    /// An incremental project. `tsc -b <config>` does the same work, prints
    /// the same thing and keeps the build info the API would otherwise lose.
    Incremental(PathBuf, Map<String, Value>),
}

/// Options whose output only the stock compiler's own command line writes,
/// and which tsover cannot produce for a program it rewrites. A program
/// without operator scopes goes to the stock compiler and gets them; for
/// one with scopes, asking for them is an error rather than silence.
/// (`--generateCpuProfile` is not among them: stock 7.1 accepts it and
/// writes nothing either.)
pub const UNAVAILABLE_OPTIONS: &[&str] =
    &["generateTrace", "traceResolution", "extendedDiagnostics"];

/// The first option of `options` that tsover cannot honour for a program
/// with operator scopes.
/// Watching has no end to write profiles at.
fn unavailable_option(options: &Map<String, Value>, one_shot: bool) -> Option<&'static str> {
    UNAVAILABLE_OPTIONS
        .iter()
        .copied()
        .chain((!one_shot).then_some("pprofDir"))
        .find(|option| is_set(options, option))
        .or_else(|| {
            let locale = options.get("locale").and_then(Value::as_str);
            locale
                .is_some_and(|locale| !is_english(locale))
                .then_some("locale")
        })
}

/// Whether a `--locale` asks for English, the only language the compiler's
/// API reports in.
pub fn is_english(locale: &str) -> bool {
    let language = locale.split(['-', '_']).next().unwrap_or_default();
    language.eq_ignore_ascii_case("en")
}

/// The error for an option tsover cannot honour for a program with scopes.
pub fn unavailable(option: &str) -> String {
    if option == "locale" {
        return "--locale is not available for programs with operator scopes: tsover compiles them through the compiler's API, which reports in English only. Leave the flag out, or run the stock compiler for it.".to_string();
    }
    format!(
        "--{option} is not available for programs with operator scopes: tsover compiles them through the compiler's API, which cannot produce its output. Leave the flag out, or run the stock compiler for it."
    )
}

/// Whether config errors include the compiler's complaint about a legacy
/// `"tsover"` entry in `lib`, which tsover hides and the stock compiler
/// reports.
fn has_legacy_lib_entry(errors: &[Value], files: &mut Files) -> bool {
    errors.iter().any(|error| {
        let mut converted = Vec::new();
        report::convert(error, files, false, &mut converted);
        error.get("code").and_then(Value::as_i64) == Some(6046) && converted.is_empty()
    })
}

/// Command line options that `tsc -b` accepts and understands the same way,
/// so an incremental project given only these can be built instead, which
/// writes its build info like `tsc -p` does.
const BUILD_COMPATIBLE_OPTIONS: &[&str] = &[
    "project",
    "pretty",
    "listEmittedFiles",
    "incremental",
    "noEmit",
    "sourceMap",
    "inlineSourceMap",
    "declaration",
    "declarationMap",
    "emitDeclarationOnly",
    "noCheck",
    "quiet",
    "listFiles",
    "explainFiles",
    "assumeChangesOnlyAffectDirectDependencies",
    "deduplicatePackages",
    "singleThreaded",
    "preserveWatchOutput",
    "pprofDir",
];

/// Whether `options`, the config's merged with the command line's, ask for
/// a report that `tsc -p` gives and `tsc -b` does not give the same way:
/// program statistics, which tsover's build mode cannot produce, and a
/// configured trace, which stock `tsc -b` ignores.
fn reports_beyond_build_mode(options: &Map<String, Value>) -> bool {
    is_set(options, "diagnostics") || unavailable_option(options, true).is_some()
}

/// Options that decide which files a config's `include` matches: the
/// extensions it looks for (`checkJs` implies `allowJs`), and the output
/// directories it leaves out unless the config says what to exclude. Stock
/// `tsc` applies the command line's before it looks for files.
const DISCOVERY_OPTIONS: &[&str] = &[
    "allowJs",
    "checkJs",
    "resolveJsonModule",
    "outDir",
    "declarationDir",
];

/// TS18003, "No inputs were found in config file".
const NO_INPUTS: i64 = 18003;

fn fatal(code: u32, text: String) -> Value {
    json!({ "code": code, "category": 1, "text": text })
}

/// Whether an option is given: `true`, or a path for options such as
/// `generateTrace`.
pub fn is_set(options: &Map<String, Value>, key: &str) -> bool {
    match options.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => !value.is_empty(),
        _ => false,
    }
}

/// Parses `config` with the command line's file discovery options applied,
/// for the files and the errors that depend on them. The command line's
/// paths come absolute from the compiler, so they mean the same in the
/// config's directory.
fn discover_files(
    session: &mut Session,
    config: &str,
    overrides: &Map<String, Value>,
) -> Result<Parsed, String> {
    let read = session
        .api
        .request("readConfigFile", json!({ "file": config }))?;
    let mut json = read
        .get("config")
        .filter(|config| config.is_object())
        .cloned()
        .ok_or_else(|| api::malformed("readConfigFile"))?;
    let compiler_options = json
        .as_object_mut()
        .map(|config| config.entry("compilerOptions").or_insert(json!({})));
    if let Some(Value::Object(compiler_options)) = compiler_options {
        for (key, value) in overrides {
            compiler_options.insert(key.clone(), value.clone());
        }
    }
    let response = session.api.request(
        "parseJsonConfigFileContent",
        json!({ "json": json, "configFileName": config }),
    )?;
    Parsed::from_response("parseJsonConfigFileContent", &response)
}

/// What a compilation is part of.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// A command line that compiles once.
    Once,
    /// The first compilation of a watcher, which can still hand the watch
    /// over to build mode.
    WatchStart,
    /// A later compilation of a watcher.
    Watching,
}

impl Run {
    /// Whether the compilation may go to build mode instead of being
    /// compiled here.
    fn hands_over(self) -> bool {
        self != Run::Watching
    }
}

/// How a command line reads: its options merged with its config's, its
/// root files, and the errors that come of reading them. A watcher reads it
/// again only when the config or the directories it lists may have changed.
#[derive(Clone)]
struct Setup {
    options: Map<String, Value>,
    command_line_options: Map<String, Value>,
    root_files: Vec<String>,
    project_references: Value,
    config_raw: Value,
    config_errors: Vec<Value>,
    config_file: Option<PathBuf>,
    /// The config the command line names, when it is not there.
    sought_config: Option<PathBuf>,
    /// A config `tsc -b` builds the same way, keeping its build info.
    incremental: Option<PathBuf>,
    /// Whether errors stop stock `tsc` before it builds a program.
    stopped: bool,
}

/// Reads the command line `args` and the config it names or finds. `None`
/// when there is nothing to compile: no config and no files.
fn read_setup(session: &mut Session, args: &[String], run: Run) -> Result<Option<Setup>, String> {
    let command_line = Parsed::from_response(
        "parseCommandLine",
        &session
            .api
            .request("parseCommandLine", json!({ "commandLine": args }))?,
    )?;
    let mut options = command_line.options;
    let command_line_options = options.clone();
    let mut root_files = command_line.file_names;
    let mut project_references = Value::Null;
    let mut config_raw = Value::Null;
    let mut config_errors = command_line.errors;
    let mut config_file = None;
    let mut sought_config = None;
    // A config `tsc -b` builds the same way, keeping its build info.
    let mut incremental = None;
    // Errors that stop stock `tsc` before it builds a program.
    let mut stopped = !config_errors.is_empty();

    if !stopped {
        let files_given = !root_files.is_empty();
        let config = match options.get("project").and_then(Value::as_str) {
            Some(_) if files_given => {
                config_errors.push(fatal(
                    5042,
                    "Option 'project' cannot be mixed with source files on a command line."
                        .to_string(),
                ));
                None
            }
            Some(project) => {
                let path = PathBuf::from(project);
                if path.is_dir() {
                    let config = path.join("tsconfig.json");
                    if config.is_file() {
                        Some(config)
                    } else {
                        config_errors.push(match run {
                            Run::Watching => cannot_read(&config),
                            _ => fatal(
                                5081,
                                format!(
                                    "Cannot find a tsconfig.json file at the current directory: {}.",
                                    config.to_string_lossy().replace('\\', "/")
                                ),
                            ),
                        });
                        sought_config = Some(config);
                        None
                    }
                } else if path.is_file() {
                    Some(path)
                } else {
                    config_errors.push(match run {
                        Run::Watching => cannot_read(&path),
                        _ => fatal(
                            5058,
                            format!("The specified path does not exist: '{project}'."),
                        ),
                    });
                    sought_config = Some(path);
                    None
                }
            }
            None if files_given && is_true(&options, "ignoreConfig") => None,
            None => match find_config_noted(&mut session.api, Path::new(&session.cwd_text)) {
                Some(_) if files_given => {
                    config_errors.push(fatal(
                        5112,
                        "tsconfig.json is present but will not be loaded if files are specified on commandline. Use '--ignoreConfig' to skip this error.".to_string(),
                    ));
                    None
                }
                Some(config) => Some(config),
                None if files_given => None,
                None => return Ok(None),
            },
        };
        stopped = !config_errors.is_empty();

        if let Some(config) = config {
            let config_text = config.to_string_lossy().replace('\\', "/");
            let mut parsed = parse_config_file(&mut session.api, &config_text)?;
            let overrides: Map<String, Value> = DISCOVERY_OPTIONS
                .iter()
                .filter_map(|key| Some((key.to_string(), command_line_options.get(*key)?.clone())))
                .filter(|(key, value)| parsed.options.get(key) != Some(value))
                .collect();
            if !overrides.is_empty() {
                let discovered = discover_files(session, &config_text, &overrides)?;
                parsed.file_names = discovered.file_names;
                parsed
                    .errors
                    .retain(|error| error.get("code") != Some(&json!(NO_INPUTS)));
                parsed.errors.extend(
                    discovered
                        .errors
                        .into_iter()
                        .filter(|error| error.get("code") == Some(&json!(NO_INPUTS))),
                );
            }
            root_files = parsed.file_names;
            project_references = parsed.project_references;
            config_raw = parsed.raw;
            config_errors.extend(parsed.errors);
            // An option the command line gives as the config does changes
            // nothing, though `tsc -b` would not take it.
            let buildable = command_line_options.iter().all(|(key, value)| {
                BUILD_COMPATIBLE_OPTIONS.contains(&key.as_str())
                    || parsed.options.get(key) == Some(value)
            });
            // Options given on the command line win over the config file's.
            let mut merged = parsed.options;
            for (key, value) in options {
                merged.insert(key, value);
            }
            options = merged;

            let has_references = project_references
                .as_array()
                .is_some_and(|references| !references.is_empty());
            if run.hands_over()
                && (is_true(&options, "incremental") || is_true(&options, "composite"))
                && !has_references
                && config_errors.is_empty()
                && buildable
                && !reports_beyond_build_mode(&options)
            {
                incremental = Some(config.clone());
            }
            config_file = Some(config);
        }
    }
    options.remove("project");
    Ok(Some(Setup {
        options,
        command_line_options,
        root_files,
        project_references,
        config_raw,
        config_errors,
        config_file,
        sought_config,
        incremental,
        stopped,
    }))
}

/// What a watcher reports when the config it compiled is gone, as the stock
/// watcher does.
fn cannot_read(config: &Path) -> Value {
    fatal(
        5083,
        format!(
            "Cannot read file '{}'.",
            config.to_string_lossy().replace('\\', "/")
        ),
    )
}

pub fn compile(
    session: &mut Session,
    args: &[String],
    rewrite_operators: bool,
    run: Run,
    changed: Option<&[String]>,
) -> Result<Compilation, String> {
    let one_shot = run == Run::Once;
    let started = Instant::now();
    // A watcher's last programs are brought up to date when only their
    // files changed, and made anew otherwise.
    let kept = session
        .kept
        .take()
        .zip(changed)
        .filter(|(kept, changed)| run == Run::Watching && kept.holds(changed));
    let mut retiring = std::mem::take(&mut session.snapshots);
    let (setup, mut kept) = match kept {
        Some((Kept { setup, programs }, changed)) => {
            session.files.forget(changed);
            (setup, Some(programs))
        }
        None => {
            session.release(std::mem::take(&mut retiring));
            session.files.clear();
            match read_setup(session, args, run)? {
                Some(setup) => (setup, None),
                None => return Ok(Compilation::Stock(None)),
            }
        }
    };
    let reused = kept.is_some();
    let changed = changed.unwrap_or_default();
    let Setup {
        options,
        command_line_options,
        root_files,
        project_references,
        config_raw,
        config_errors,
        config_file,
        sought_config,
        incremental,
        stopped,
    } = setup.clone();

    let pretty = options
        .get("pretty")
        .and_then(Value::as_bool)
        .unwrap_or_else(report::default_pretty);
    let no_emit = is_true(&options, "noEmit");
    let no_emit_on_error = is_true(&options, "noEmitOnError");
    let declaration_only = is_true(&options, "emitDeclarationOnly");
    let declarations = is_true(&options, "declaration") || is_true(&options, "composite");
    let incremental_options = is_true(&options, "incremental") || is_true(&options, "composite");

    let mut all: Vec<Diagnostic> = Vec::new();
    for error in &config_errors {
        report::convert(error, &mut session.files, false, &mut all);
    }

    let mut emit_skipped = no_emit;
    let mut explanation = None;
    let mut emitted: Vec<String> = Vec::new();
    let mut unwritten = None;
    let mut names: Vec<String> = Vec::new();
    let mut statistics = Vec::new();
    let mut kept_javascript = None;
    let mut definition = json!({ "rootFiles": root_files, "compilerOptions": options });
    if project_references
        .as_array()
        .is_some_and(|references| !references.is_empty())
    {
        definition["options"] = json!({ "projectReferences": project_references });
        // Like stock `tsc`, and unlike an editor, read what referenced
        // projects built, not their sources.
        definition["compilerOptions"]["disableSourceOfProjectReferenceRedirect"] = json!(true);
    }
    // The untouched program: it says which files exist, and its JavaScript
    // is exactly what the stock compiler would have produced.
    let plain = if !root_files.is_empty() && !stopped {
        let plain = match &kept {
            Some(kept) => session.update_program(&kept.plain, changed, None)?,
            None => create_program(session, &definition, None)?,
        };
        names = source_file_names(&mut session.api, &plain.snapshot, &plain.project)?;
        Some(plain)
    } else {
        None
    };
    let needed = has_legacy_lib_entry(&config_errors, &mut session.files)
        || needs_tsover(&mut session.files, &names);
    if needed {
        // A watcher watches every look; a single run only needs those of
        // a plain program.
        if one_shot {
            session.api.take_lookups();
        }
        session.files.probe_outside();
    } else if one_shot {
        let evidence = config_file
            .as_deref()
            .filter(|_| !stopped)
            .map(|config| plain_evidence(session, config, &root_files, &options));
        return Ok(Compilation::Stock(evidence));
    }
    if let Some(config) = incremental {
        let mut build_options = command_line_options;
        build_options.retain(|key, _| BUILD_COMPATIBLE_OPTIONS.contains(&key.as_str()));
        return Ok(Compilation::Incremental(config, build_options));
    }
    if let Some(option) = unavailable_option(&options, one_shot) {
        return Err(unavailable(option));
    }
    // CPU and memory profiles of the compiler process, which the API takes
    // the same way the command line does.
    let profile_dir = options
        .get("pprofDir")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(str::to_string);
    if let Some(dir) = &profile_dir {
        session
            .api
            .request("startCPUProfile", json!({ "dir": dir }))?;
    }
    if let Some(plain) = plain {
        session.files.disabled = names
            .iter()
            .any(|name| name.contains("tsover-runtime") && name.ends_with("/disable.d.ts"));

        let (checked_files, check_layer) = Rewritten::collect(&names, &mut session.files);
        // tsover decides from the converted diagnostics whether errors stop
        // emit: to the compiler, probes of operators outside scopes are
        // errors, which tsover reports as warnings.
        let mut check_definition = definition.clone();
        check_definition["compilerOptions"]["noEmitOnError"] = json!(false);
        let checked = match check_layer.is_empty() {
            true => None,
            false => Some(layered_program(
                session,
                &check_definition,
                &check_layer,
                kept.as_mut().and_then(|kept| kept.checked.take()),
                changed,
            )?),
        };
        let (checked, checked_layer) = checked.unzip();
        let program = checked.as_ref().unwrap_or(&plain);
        // A watcher writes its outputs itself, once it has judged them
        // ([`Unwritten`]), and its later compilations write only what
        // changed, as the stock compiler's do, without the compiler writing
        // every file to find out.
        let plain_to_string = run != Run::Once && !is_true(&options, "emitBOM");
        let mut ahead = Ahead::default();
        if !no_emit && !no_emit_on_error {
            ahead.send(
                session,
                &plain,
                checked.as_ref(),
                plain_to_string,
                !declaration_only && !rewrite_operators,
            )?;
        }

        // The order of `GetDiagnosticsOfAnyProgram`: each kind only when the
        // ones before it found nothing.
        for diagnostic in &program_diagnostics(session, "getConfigFileParsingDiagnostics", program)?
        {
            report::convert(diagnostic, &mut session.files, true, &mut all);
        }
        let mut raw = program_diagnostics(session, "getSyntacticDiagnostics", program)?;
        let mut semantic = Vec::new();
        if raw.is_empty() {
            raw = program_diagnostics(session, "getProgramDiagnostics", program)?;
            raw.extend(program_diagnostics(
                session,
                "getGlobalDiagnostics",
                program,
            )?);
            if let Some(config) = &config_file {
                locate_option_diagnostics(session, config, &mut raw);
            }
            if raw.is_empty() {
                let mut found = program_diagnostics(session, "getSemanticDiagnostics", program)?;
                found.extend(program_diagnostics(
                    session,
                    "getGlobalDiagnostics",
                    program,
                )?);
                for diagnostic in &found {
                    report::convert(diagnostic, &mut session.files, true, &mut semantic);
                }
                let neutral = Directed {
                    program,
                    layer: &check_layer,
                    rewritten: &checked_files,
                    checking: checking_of(&options),
                };
                neutral.apply(session, &mut semantic)?;
                let checking = checking_of(&options);
                for (name, original) in checked_files.mentions() {
                    unbound_names(name, original, checking, &mut semantic);
                }
                // Otherwise emitting reports them, unless errors stop
                // emitting.
                if semantic.is_empty() && (no_emit || no_emit_on_error) && declarations {
                    raw.extend(program_diagnostics(
                        session,
                        "getDeclarationDiagnostics",
                        program,
                    )?);
                }
            }
        }
        for diagnostic in &raw {
            report::convert(diagnostic, &mut session.files, true, &mut all);
        }
        all.append(&mut semantic);

        let mut sources = SourceDirs::default();
        sources.add(
            &options,
            config_file.as_deref().and_then(Path::to_str),
            &names,
        );
        // Helpers that cannot be bound are errors like the checker's, found
        // before anything is written.
        let mut runtime = None;
        if let Some(checked) = checked
            .as_ref()
            .filter(|_| rewrite_operators && !no_emit && !declaration_only)
        {
            let mut natives = Natives::new();
            let Program { snapshot, project } = checked;
            checked_files.find_natives(
                &mut session.api,
                snapshot,
                project,
                &names,
                &mut natives,
            )?;
            runtime = Some(Rewritten::collect_runtime(
                &names,
                &session.files,
                &options,
                &natives,
                &mut all,
            ));
        }
        let has_errors = all.iter().any(Diagnostic::fails);
        let project_directory = config_file
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(|| PathBuf::from(&session.cwd_text), Path::to_path_buf);
        let cwd = Path::new(&session.cwd_text);
        let locks = lock_directories(&project_directory, &options, cwd);
        // What a watcher holds back it writes under the lock later.
        let writes_now = one_shot || !plain_to_string;
        let _locks = match no_emit || !writes_now {
            true => None,
            false => Some(lock_projects(&locks, session.cancelled)?),
        };
        if !no_emit {
            if no_emit_on_error && has_errors {
                emit_skipped = true;
            } else {
                // No build info describes the outputs once they are replaced:
                // neither an incremental compilation's nor `tsc -b`'s.
                let roots = build::output_roots(&absolute_paths(&options, cwd), &root_files);
                let mut responses: Vec<(Value, bool)> = Vec::new();
                let only_changed = incremental_options || run == Run::Watching;
                let mut to_write = None;
                match &checked {
                    None if plain_to_string => {
                        let response = emit_text(session, ahead.plain.take(), &plain, None)?;
                        to_write = Some(outputs_of("emitToString", &response)?);
                        responses.push((response, true));
                    }
                    None => {
                        build::writers::replaced(&roots)?;
                        let response = emit(session, &plain, None)?;
                        let files = api::array_field("emit", &response, "emittedFiles")?;
                        emitted.extend(
                            files
                                .iter()
                                .filter_map(|file| file.as_str().map(str::to_string)),
                        );
                        responses.push((response, true));
                    }
                    Some(checked) => {
                        let mut outputs: Vec<Output> = Vec::new();
                        if !declaration_only {
                            // JavaScript never comes from the text the checker
                            // saw: that text carries its type-only scaffolding
                            // and rewrites 'use gpu' functions too. The checked
                            // program decided whether there are errors; the
                            // original operators are no reason to hold it back.
                            let mut javascript = definition.clone();
                            javascript["compilerOptions"]["noEmitOnError"] = json!(false);
                            let (runtime_files, runtime_layer) = runtime
                                .take()
                                .unwrap_or_else(|| (Rewritten::new(), Map::new()));
                            if !runtime_layer.is_empty() || no_emit_on_error {
                                kept_javascript = Some(layered_program(
                                    session,
                                    &javascript,
                                    &runtime_layer,
                                    kept.as_mut().and_then(|kept| kept.javascript.take()),
                                    changed,
                                )?);
                            }
                            let program = kept_javascript.as_ref().map(|(program, _)| program);
                            let response = emit_text(
                                session,
                                ahead.javascript.take(),
                                program.unwrap_or(&plain),
                                Some(EMIT_ONLY_JS),
                            )?;
                            // A file whose helpers cannot be bound gets no
                            // JavaScript rather than JavaScript that is not
                            // rewritten.
                            let unbound: Vec<String> = all
                                .iter()
                                .filter(|error| error.code == BINDING_ERROR)
                                .filter_map(|error| Some(error.location.as_ref()?.file.clone()))
                                .collect();
                            for mut output in outputs_of("emitToString", &response)? {
                                if output
                                    .source
                                    .as_ref()
                                    .is_some_and(|source| unbound.contains(source))
                                {
                                    continue;
                                }
                                runtime_files.remap(&mut output, &sources);
                                outputs.push(output);
                            }
                            responses.push((response, false));
                        }
                        // Declarations need the types of overloaded operators.
                        let response = emit_text(
                            session,
                            ahead.declarations.take(),
                            checked,
                            Some(EMIT_ONLY_DTS),
                        )?;
                        for mut output in outputs_of("emitToString", &response)? {
                            checked_files.remap(&mut output, &sources);
                            outputs.push(output);
                        }
                        responses.push((response, true));

                        // Write in the compiler's order: file by file, and each
                        // file's map before what it maps.
                        let order: HashMap<&str, usize> = names
                            .iter()
                            .enumerate()
                            .map(|(index, name)| (name.as_str(), index))
                            .collect();
                        outputs.sort_by_key(|output| {
                            let source = output
                                .source
                                .as_deref()
                                .and_then(|source| order.get(source).copied())
                                .unwrap_or(usize::MAX);
                            (source, output_kind(&output.file))
                        });
                        to_write = Some(outputs);
                    }
                }
                if let Some(outputs) = to_write {
                    let held = Unwritten {
                        outputs,
                        only_changed,
                        roots,
                        locks,
                    };
                    match writes_now {
                        true => emitted.extend(held.write(session, !one_shot, &mut all)?),
                        false => unwritten = Some(held),
                    }
                }
                for (response, virtual_text) in &responses {
                    let mut errors = false;
                    for item in &api::diagnostics("emit", response.get("diagnostics"))? {
                        errors |= item.get("category").and_then(Value::as_i64) == Some(1);
                        report::convert(item, &mut session.files, *virtual_text, &mut all);
                    }
                    if errors && response.get("emitSkipped").and_then(Value::as_bool) == Some(true)
                    {
                        emit_skipped = true;
                    }
                }
            }
        }

        if is_true(&options, "diagnostics") || is_true(&options, "extendedDiagnostics") {
            statistics = program_statistics(session, program, &names, started)?;
        }
        // The rewrite changes no import, so the stock compiler can explain
        // why each file is in the program.
        if is_true(&options, "explainFiles") {
            explanation = Some(explain_files(session, args));
        }
        if run != Run::Once {
            session.kept = Some(Kept {
                setup,
                programs: Programs {
                    names: names.iter().cloned().collect(),
                    plain,
                    checked: checked.zip(checked_layer),
                    javascript: kept_javascript,
                },
            });
        }
    }
    session.release(retiring);

    let mut profiles = Vec::new();
    if let Some(dir) = &profile_dir {
        let file = |method: &str, answer: Value| {
            answer
                .get("file")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| api::malformed(method))
        };
        let memory = session
            .api
            .request("saveHeapProfile", json!({ "dir": dir }))?;
        profiles.push(("Memory profile", file("saveHeapProfile", memory)?));
        let cpu = session.api.request("stopCPUProfile", Value::Null)?;
        profiles.push(("CPU profile", file("stopCPUProfile", cpu)?));
    }

    if config_file.is_none() {
        name_root_files_as_given(&mut all, args, &session.cwd_text);
    }
    report::sort_and_dedup(&mut all);
    let has_errors = all.iter().any(Diagnostic::fails);
    let exit_code = if !has_errors {
        0
    } else if (emit_skipped && !no_emit) || stopped {
        1
    } else {
        2
    };

    Ok(Compilation::Compiled(Box::new(Compiled {
        reused,
        diagnostics: all,
        exit_code,
        pretty,
        quiet: is_true(&options, "quiet"),
        emitted,
        unwritten,
        program_files: names,
        list_files: is_true(&options, "listFiles"),
        explanation,
        list_emitted_files: is_true(&options, "listEmittedFiles"),
        statistics,
        profiles,
        watch_directories: config_file
            .as_deref()
            .map(|config| include_directories(config, &config_raw))
            .unwrap_or_default(),
        config_file,
        sought_config,
        root_files,
        preserve_watch_output: is_true(&options, "preserveWatchOutput")
            || is_true(&options, "diagnostics")
            || is_true(&options, "extendedDiagnostics"),
        options,
    })))
}

/// What `--explainFiles` prints for the program `args` describe, from the
/// stock compiler, which stops after listing files.
fn explain_files(session: &Session, args: &[String]) -> String {
    // The compilation itself writes the profiles that were asked for.
    let output = Command::new(&session.compiler)
        .arg("--listFilesOnly")
        .args(build::without_value_flags(args, build::PROFILE_FLAGS))
        .current_dir(&session.cwd_text)
        .stdin(std::process::Stdio::null())
        .output();
    output
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// The directories new inputs of a config could appear in: those its
/// `include` patterns start from, which may be outside its own directory.
pub fn include_directories(config: &Path, raw: &Value) -> Vec<PathBuf> {
    let Some(directory) = config.parent() else {
        return Vec::new();
    };
    let included = as_strings(raw.get("include")).into_iter().map(|pattern| {
        let path = directory.join(pattern);
        let fixed: PathBuf = path
            .components()
            .take_while(|part| !part.as_os_str().to_string_lossy().contains(['*', '?']))
            .collect();
        // A pattern without wildcards names a directory or a file.
        if fixed == path && !path.is_dir() {
            fixed.parent().map(Path::to_path_buf).unwrap_or(fixed)
        } else {
            fixed
        }
    });
    // A file the config lists can appear later too.
    let listed = as_strings(raw.get("files"))
        .into_iter()
        .filter_map(|file| Some(directory.join(file).parent()?.to_path_buf()));
    included
        .chain(listed)
        .map(|path| PathBuf::from(normalize_path(&path)))
        .collect()
}

/// Stock `tsc` names a missing root file the way the command line did; the
/// API only knows its absolute path.
fn name_root_files_as_given(all: &mut [Diagnostic], args: &[String], cwd: &str) {
    for diagnostic in all.iter_mut().filter(|diagnostic| diagnostic.code == 6053) {
        for argument in args.iter().filter(|argument| !argument.starts_with('-')) {
            let absolute = normalize_path(&Path::new(cwd).join(argument));
            let quoted = format!("'{absolute}'");
            if diagnostic.message.contains(&quoted) {
                diagnostic.message = diagnostic
                    .message
                    .replace(&quoted, &format!("'{argument}'"));
            }
        }
    }
}

/// A synthetic program has no config file, so problems with options come
/// without a location. Opening the configured project finds where they are.
fn locate_option_diagnostics(session: &mut Session, config: &Path, raw: &mut [Value]) {
    if raw.iter().all(|diagnostic| {
        diagnostic
            .get("fileName")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty())
    }) {
        return;
    }
    let config_text = config.to_string_lossy().replace('\\', "/");
    let Ok(response) = session
        .api
        .request("createSnapshot", json!({ "openProjects": [config_text] }))
    else {
        return;
    };
    let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
    if snapshot.is_null() {
        return;
    }
    session.snapshots.push(snapshot.clone());
    let Some(project) = response
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|projects| {
            projects.iter().find(|project| {
                project.get("configFileName").and_then(Value::as_str) == Some(&config_text)
            })
        })
        .and_then(|project| project.get("handle"))
        .cloned()
    else {
        return;
    };
    let Ok(located) = session.api.request(
        "getProgramDiagnostics",
        json!({ "snapshot": snapshot, "project": project }),
    ) else {
        return;
    };
    let located = located.as_array().cloned().unwrap_or_default();
    for diagnostic in raw.iter_mut() {
        if diagnostic.get("fileName").is_some_and(|name| name != "") {
            continue;
        }
        if let Some(found) = located.iter().find(|candidate| {
            candidate.get("code") == diagnostic.get("code")
                && candidate.get("text") == diagnostic.get("text")
        }) {
            *diagnostic = found.clone();
        }
    }
}

fn emit(session: &mut Session, program: &Program, only: Option<u32>) -> Result<Value, String> {
    let mut params = json!({ "snapshot": program.snapshot, "project": program.project });
    if let Some(only) = only {
        params["emitOnly"] = json!(only);
    }
    session.api.request("emit", params)
}

/// The emits of a compilation asked for ahead of its check
/// ([`Api::send`]), so that the compiler does both at once. They are text,
/// written only once the check allows it, and only the emits the
/// compilation is sure to ask for are asked for ahead: none when errors
/// could hold the emit back.
#[derive(Default)]
struct Ahead {
    /// Every output of a plain program.
    plain: Option<api::Pending>,
    /// The JavaScript of a checked program, from the plain one.
    javascript: Option<api::Pending>,
    /// The declarations of a checked program.
    declarations: Option<api::Pending>,
}

impl Ahead {
    /// Asks for the emits of `plain`, the plain program, and `checked`,
    /// the checked program if there is one: every output of the plain
    /// program with `to_string`, and with `javascript`, the JavaScript of
    /// the checked program, which then comes from the plain one.
    fn send(
        &mut self,
        session: &mut Session,
        plain: &Program,
        checked: Option<&Program>,
        to_string: bool,
        javascript: bool,
    ) -> Result<(), String> {
        let mut send = |program: &Program, only: Option<u32>| {
            session.api.send("emitToString", emit_params(program, only))
        };
        match checked {
            None if to_string => self.plain = Some(send(plain, None)?),
            None => {}
            Some(checked) => {
                if javascript {
                    self.javascript = Some(send(plain, Some(EMIT_ONLY_JS))?);
                }
                self.declarations = Some(send(checked, Some(EMIT_ONLY_DTS))?);
            }
        }
        Ok(())
    }
}

/// The emit of `program` ([`emit_to_string`]), as asked for `ahead`, or
/// asked for now.
fn emit_text(
    session: &mut Session,
    ahead: Option<api::Pending>,
    program: &Program,
    only: Option<u32>,
) -> Result<Value, String> {
    match ahead {
        Some(pending) => session.api.receive(pending),
        None => emit_to_string(session, program, only),
    }
}

fn emit_params(program: &Program, only: Option<u32>) -> Value {
    let mut params = json!({ "snapshot": program.snapshot, "project": program.project });
    if let Some(only) = only {
        params["emitOnly"] = json!(only);
    }
    params
}

/// The outputs of `program`, as text: only JavaScript or only declarations,
/// or every output.
fn emit_to_string(
    session: &mut Session,
    program: &Program,
    only: Option<u32>,
) -> Result<Value, String> {
    session
        .api
        .request("emitToString", emit_params(program, only))
}

/// What `--diagnostics` reports, as far as the API can tell.
pub fn program_statistics(
    session: &mut Session,
    program: &Program,
    names: &[String],
    started: Instant,
) -> Result<Vec<(String, String)>, String> {
    let counts = program_request(session, "getProgramStatistics", program)?;
    let count = |key: &str| {
        counts
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .to_string()
    };
    let lines: usize = names
        .iter()
        .filter_map(|name| fs::read(session.stock_name(name)).ok())
        .map(|bytes| bytes.iter().filter(|byte| **byte == b'\n').count() + 1)
        .sum();
    Ok(vec![
        ("Files".to_string(), names.len().to_string()),
        ("Lines".to_string(), lines.to_string()),
        ("Identifiers".to_string(), count("identifierCount")),
        ("Symbols".to_string(), count("symbolCount")),
        ("Types".to_string(), count("typeCount")),
        ("Instantiations".to_string(), count("instantiationCount")),
        (
            "Total time".to_string(),
            format!("{:.3}s", started.elapsed().as_secs_f64()),
        ),
    ])
}

/// Prints `name:   value` lines aligned the way `tsc --diagnostics` does.
pub fn print_statistics(statistics: &[(String, String)], out: &mut impl Write) -> io::Result<()> {
    let width = statistics
        .iter()
        .map(|(name, value)| name.len() + 2 + value.len())
        .max()
        .unwrap_or(0);
    for (name, value) in statistics {
        let padding = width - name.len() - 1 - value.len();
        writeln!(out, "{name}:{}{value}", " ".repeat(padding))?;
    }
    Ok(())
}

/// Prints a compilation the way stock `tsc` does: diagnostics, emitted and
/// listed files, the error summary and statistics.
pub fn print(
    session: &mut Session,
    compiled: &Compiled,
    out: &mut impl Write,
) -> Result<(), String> {
    let names: Vec<String> = compiled
        .program_files
        .iter()
        .map(|file| session.stock_name(file))
        .collect();
    let mut printer = Printer {
        files: &mut session.files,
        cwd: &session.cwd_text,
        pretty: compiled.pretty,
    };
    let result = (|| -> io::Result<()> {
        if !compiled.quiet {
            printer.print_all(&compiled.diagnostics, out)?;
        }
        if compiled.list_emitted_files {
            for file in &compiled.emitted {
                writeln!(out, "TSFILE: {file}")?;
            }
        }
        if compiled.list_files {
            for file in &names {
                writeln!(out, "{file}")?;
            }
        }
        if let Some(explanation) = &compiled.explanation {
            out.write_all(explanation.as_bytes())?;
        }
        // Even `--quiet` ends with the error summary.
        if compiled.pretty {
            let errors: Vec<&Diagnostic> = compiled
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.is_error())
                .collect();
            printer.summary(&errors, out)?;
        }
        print_statistics(&compiled.statistics, out)?;
        for (kind, file) in &compiled.profiles {
            writeln!(out, "{kind}: {file}")?;
        }
        out.flush()
    })();
    result.map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize_path(Path::new("/a/b/../c/./d.ts")), "/a/c/d.ts");
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn options(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn finds_the_source_of_a_map_entry() {
        let mut sources = SourceDirs::default();
        let files = strings(&["/p/a.ts", "/p/sub/a.ts"]);
        sources.add(
            &options(json!({ "outDir": "/p/out", "rootDir": "/p" })),
            Some("/p/tsconfig.json"),
            &files,
        );
        // Without a source root, entries are relative to the map.
        assert_eq!(
            sources.resolve("/p/out/sub/a.js.map", "", "../../sub/a.ts"),
            Some("/p/sub/a.ts".to_string())
        );
        // With one, to the directory the compiler mirrors into `outDir`,
        // never to whatever file has the same name.
        assert_eq!(
            sources.resolve("/p/out/a.js.map", "/somewhere/", "a.ts"),
            Some("/p/a.ts".to_string())
        );
        assert_eq!(
            sources.resolve("/p/out/sub/a.js.map", "/somewhere/", "sub/a.ts"),
            Some("/p/sub/a.ts".to_string())
        );
        assert_eq!(sources.resolve("/x/a.js.map", "/somewhere/", "a.ts"), None);
        assert_eq!(
            sources.resolve("/x/a.js.map", "/somewhere/", "/p/a.ts"),
            Some("/p/a.ts".to_string())
        );
    }

    #[test]
    fn a_map_belongs_to_the_project_with_the_innermost_output_directory() {
        let mut sources = SourceDirs::default();
        let x = strings(&["/p/x/a.ts"]);
        let y = strings(&["/p/y/a.ts"]);
        sources.add(&options(json!({ "outDir": "/p/out" })), None, &x);
        sources.add(&options(json!({ "outDir": "/p/out/y" })), None, &y);
        assert_eq!(
            sources.resolve("/p/out/y/a.d.ts.map", "https://example.net/src", "a.ts"),
            Some("/p/y/a.ts".to_string())
        );
        assert_eq!(
            sources.resolve("/p/out/a.d.ts.map", "https://example.net/src", "a.ts"),
            Some("/p/x/a.ts".to_string())
        );
    }

    #[test]
    fn projects_sharing_an_output_directory_must_agree() {
        let mut sources = SourceDirs::default();
        sources.add(
            &options(json!({ "outDir": "/p/out" })),
            None,
            &strings(&["/p/a/x.ts"]),
        );
        sources.add(
            &options(json!({ "outDir": "/p/out" })),
            None,
            &strings(&["/p/b/x.ts"]),
        );
        assert_eq!(sources.resolve("/p/out/x.js.map", "/r/", "x.ts"), None);
    }

    #[test]
    fn finds_the_common_source_directory() {
        let files = strings(&["/p/src/a.ts", "/p/src/sub/b.ts", "/p/types.d.ts"]);
        assert_eq!(
            common_source_directory(&Map::new(), None, &files),
            Some("/p/src".to_string())
        );
        assert_eq!(
            common_source_directory(&options(json!({ "rootDir": "/p" })), None, &files),
            Some("/p".to_string())
        );
        assert_eq!(
            common_source_directory(
                &options(json!({ "composite": true })),
                Some("/q/tsconfig.json"),
                &files
            ),
            Some("/q".to_string())
        );
    }

    #[test]
    fn reads_boolean_flags_like_the_compiler() {
        let args = strings(&["--watch", "false", "-p", "."]);
        assert_eq!(flag_value(&args, &["--watch", "-w"]), Some(false));
        assert_eq!(without_flag(&args, &["--watch", "-w"]), ["-p", "."]);
        let args = strings(&["-w", "--pretty", "false"]);
        assert_eq!(flag_value(&args, &["--watch", "-w"]), Some(true));
        assert_eq!(flag_value(&args, &["--pretty"]), Some(false));
        assert_eq!(flag_value(&args, &["--force"]), None);
        // The last one counts.
        let args = strings(&["--watch", "--watch", "false"]);
        assert_eq!(flag_value(&args, &["--watch"]), Some(false));
    }

    #[test]
    fn expands_response_files() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("unit")
            .join("response-files");
        fs::create_dir_all(&dir).unwrap();
        let inner = dir.join("inner.txt");
        fs::write(&inner, "--rewriteOperators").unwrap();
        let outer = dir.join("outer.txt");
        fs::write(
            &outer,
            format!("-p \"my project\"\n  --pretty\tfalse @{}", inner.display()),
        )
        .unwrap();
        assert_eq!(
            expand_response_files(&strings(&["--noEmit", &format!("@{}", outer.display())]))
                .ok()
                .unwrap(),
            [
                "--noEmit",
                "-p",
                "my project",
                "--pretty",
                "false",
                "--rewriteOperators"
            ]
        );
        // Byte order marks are not part of the first argument.
        let utf8 = dir.join("utf8.txt");
        fs::write(&utf8, b"\xEF\xBB\xBF--pretty").unwrap();
        let utf16 = dir.join("utf16.txt");
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("--pretty".encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(&utf16, bytes).unwrap();
        for file in [utf8, utf16] {
            let argument = format!("@{}", file.display());
            assert_eq!(
                expand_response_files(&strings(&[&argument])).ok().unwrap(),
                ["--pretty"]
            );
        }
        // The compiler reports a file it cannot read, and an unterminated
        // quote.
        assert!(expand_response_files(&strings(&["@missing.txt"])).is_err());
        let quoted = dir.join("quoted.txt");
        fs::write(&quoted, "-p \"open").unwrap();
        let argument = format!("@{}", quoted.display());
        assert!(expand_response_files(&strings(&[&argument])).is_err());
    }

    #[test]
    fn describes_write_errors_like_the_compiler() {
        let error = io::Error::from_raw_os_error(13);
        let message = describe_write_error("/p/out/a.js", &error);
        assert!(
            message.starts_with("Could not write file '/p/out/a.js': open /p/out/a.js: "),
            "{message}"
        );
        assert!(!message.contains("os error"), "{message}");
        assert!(message.ends_with('.'), "{message}");
    }

    #[test]
    fn aligns_statistics() {
        let mut out = Vec::new();
        print_statistics(
            &[
                ("Files".to_string(), "91".to_string()),
                ("Memory allocs".to_string(), "272646".to_string()),
            ],
            &mut out,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Files:             91\nMemory allocs: 272646\n"
        );
    }
}
