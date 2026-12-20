//! `tsc --watch` and `tsc --build --watch`.
//!
//! Changes are found by comparing modification times, as soon as the
//! system reports something changed in a watched directory ([`Events`]),
//! and by polling, which finds what it does not report. One compiler
//! process serves every rebuild, and after a change to the text of the
//! program's files only, it brings its programs up to date instead of
//! making them again ([`cli::Kept`]). The watcher stops on SIGINT, SIGTERM,
//! or when stdin is a pipe that gets closed, and the compiler process goes
//! with it, even in the middle of a request.
//!
//! New files are found by listing the directories they could appear in,
//! whenever one of those directories changes, and by looking again at what
//! the compiler looked for, wherever it looked, whenever the directory a
//! change to it would show in changes ([`Looks`]).
//!
//! Every program is watched here, with or without operator scopes: the
//! stock compiler's watcher would write each change's outputs before tsover
//! could tell whether the change made the program need tsover, and what it
//! wrote could not be told apart from what others wrote in the meantime.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::api::{Lookup, Stopper};
use crate::build::{Builder, Flags, Inputs};
use crate::cli::handover;
use crate::cli::{self, Compilation, Compiled, Session};
use crate::report::{self, Diagnostic, CLEAR_SCREEN};
use crate::upstream::{self, Upstream};

/// How often files are checked for changes when the system does not report
/// them.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How often files are checked for changes the system did not report while
/// it reports them.
const SAFETY_INTERVAL: Duration = Duration::from_secs(1);

/// How far behind the clock a file's times can be. Linux stamps a write
/// with a clock that advances once a tick, and Windows with one about as
/// coarse, so a file written just after a compilation began can look
/// written just before. A compilation counts from this long before it
/// began: a file written in that time costs a compilation again.
const CLOCK_SLACK: Duration = Duration::from_millis(50);

/// How long a config must have held still before a compilation reads it.
/// An editor that saves a file in place empties it first and writes it
/// after, and a config read in between has no options at all: a build of
/// it writes beside its sources.
const SETTLE: Duration = Duration::from_millis(30);

/// How long an empty config must have held still. A config with nothing in
/// it is most likely one being saved, and how long the editor leaves it
/// empty is up to the editor and to how busy the machine is.
const SETTLE_EMPTY: Duration = Duration::from_millis(250);

/// The longest a compilation waits for its configs to hold still.
const SETTLE_LIMIT: Duration = Duration::from_secs(1);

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

/// Wakes a waiting watcher as soon as the system reports a change in one of
/// the directories it watches, or when it is time to poll: often where the
/// system cannot report changes, seldom where it does. What changed is
/// always found by comparing stamps, so an event only says when to look.
struct Events {
    watcher: Option<notify::RecommendedWatcher>,
    receiver: mpsc::Receiver<()>,
    directories: BTreeSet<PathBuf>,
    /// Whether every directory is watched.
    complete: bool,
}

impl Events {
    fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        // Reads are no changes, and a watcher reads all the time.
        let config = notify::Config::default().with_event_kinds(notify::EventKindMask::CORE);
        let report = move |_: notify::Result<notify::Event>| {
            let _ = sender.send(());
        };
        let watcher = <notify::RecommendedWatcher as notify::Watcher>::new(report, config).ok();
        Self {
            complete: watcher.is_some(),
            watcher,
            receiver,
            directories: BTreeSet::new(),
        }
    }

    /// Watches `directories`, and no others. A directory that cannot be
    /// watched leaves finding changes to polling from then on.
    fn watch(&mut self, directories: BTreeSet<PathBuf>) {
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        let config = notify::WatchPathConfig::new(notify::RecursiveMode::NonRecursive);
        let mut operations: Vec<notify::PathOp> = self
            .directories
            .difference(&directories)
            .map(|directory| notify::PathOp::Unwatch(directory.clone()))
            .chain(
                directories
                    .difference(&self.directories)
                    .map(|directory| notify::PathOp::Watch(directory.clone(), config.clone())),
            )
            .collect();
        while let Err(error) = notify::Watcher::update_paths(watcher, operations) {
            // A directory that went cannot be unwatched, which is no loss.
            if !matches!(error.origin, Some(notify::PathOp::Unwatch(_))) {
                self.complete = false;
            }
            operations = error.remaining;
        }
        self.directories = directories;
    }

    /// Waits until the system reports a change or it is time to poll.
    /// Returns `false` when asked to stop.
    fn wait(&self) -> bool {
        let interval = match self.complete {
            true => SAFETY_INTERVAL,
            false => POLL_INTERVAL,
        };
        let deadline = Instant::now() + interval;
        while Instant::now() < deadline {
            if stopped() {
                return false;
            }
            match self.receiver.recv_timeout(Duration::from_millis(20)) {
                Ok(()) => {
                    while self.receiver.try_recv().is_ok() {}
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        !stopped()
    }
}

/// What a file was like: its modification time, on Unix its status change
/// time, and its size. Both times are kept, not the later of them: a file
/// whose modification time lies ahead of its status change time, written
/// and given that time back, still changed.
pub type Stamp = Option<(SystemTime, Option<SystemTime>, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    stamp_of(&fs::metadata(path).ok()?)
}

fn stamp_of(metadata: &fs::Metadata) -> Stamp {
    Some((
        metadata.modified().ok()?,
        status_changed(metadata),
        metadata.len(),
    ))
}

/// When a file's status last changed on Unix, which writing it and
/// renaming it set. A file saved by writing a copy and renaming it over the
/// original keeps the copy's modification time, which can be older than
/// the compilation that missed it.
#[cfg(unix)]
fn status_changed(metadata: &fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(
        u64::try_from(metadata.ctime()).ok()?,
        u32::try_from(metadata.ctime_nsec()).ok()?,
    ))
}

#[cfg(not(unix))]
fn status_changed(_: &fs::Metadata) -> Option<SystemTime> {
    None
}

/// Whether `file` changed at `since` or later, by either of its times.
fn changed_after(file: &str, since: SystemTime) -> bool {
    stamp(Path::new(file)).is_some_and(|(modified, status, _)| {
        modified >= since || status.is_some_and(|status| status >= since)
    })
}

/// Waits until none of `paths` changed in the last [`SETTLE`], by either
/// of its times, and none that is empty in the last [`SETTLE_EMPTY`], or
/// [`SETTLE_LIMIT`] passed. A time ahead of the clock is no sign of a write
/// in progress.
pub fn settle(paths: &[PathBuf]) {
    let deadline = Instant::now() + SETTLE_LIMIT;
    loop {
        let now = SystemTime::now();
        let wait = paths
            .iter()
            .filter_map(|path| stamp(path))
            .flat_map(|(modified, status, length)| {
                let still = match length {
                    0 => SETTLE_EMPTY,
                    _ => SETTLE,
                };
                [Some(modified), status]
                    .into_iter()
                    .flatten()
                    .filter(|time| *time <= now)
                    .filter_map(move |time| (time + still).duration_since(now).ok())
            })
            .max();
        let Some(wait) = wait else {
            return;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        thread::sleep(wait.min(left));
    }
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
/// input-like files in them. Each directory is stamped just before it is
/// read: a file that appears while it is, as a copy renamed into place
/// does, changes the directory after its stamp, and is looked for again.
#[derive(Clone, Default)]
struct Listing {
    directories: BTreeMap<PathBuf, Option<SystemTime>>,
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
            || self.directories.contains_key(directory)
        {
            return;
        }
        self.directories
            .insert(directory.to_path_buf(), dir_stamp(directory));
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

/// The compiler's looks at the disk in a compilation ([`crate::api::LOOKUPS`]),
/// each with what it sees now ([`seen`]), by the directory a change to what
/// it sees shows in: a file appearing where the compiler
/// looked for one, one going, a link pointing elsewhere. Unlike the listing
/// of the program's directories, they reach wherever the compiler looked,
/// `node_modules` and lookups that found nothing included. Only those
/// directories are polled, which costs one look at each.
#[derive(Default)]
struct Looks {
    looks: Vec<(String, PathBuf, String)>,
    /// Each directory with its modification time and the looks under it.
    directories: BTreeMap<PathBuf, (Option<SystemTime>, Vec<usize>)>,
    /// Whether a look was found to see something else.
    changed: bool,
}

impl Looks {
    /// Watches `path`, which `method` looked at and found `seen`.
    fn add(&mut self, method: String, path: PathBuf, seen: String) {
        self.looks.push((method, path, seen));
        self.anchor(self.looks.len() - 1);
    }

    /// Files a look under the directory a change to what it sees shows in:
    /// the listed directory, or the one holding the path, or the nearest
    /// one above that is there.
    fn anchor(&mut self, index: usize) {
        let (method, path, _) = &self.looks[index];
        let start = match method.as_str() {
            "getAccessibleEntries" => path.as_path(),
            _ => path.parent().unwrap_or(path),
        };
        let Some(directory) = start.ancestors().find(|directory| directory.is_dir()) else {
            return;
        };
        self.directories
            .entry(directory.to_path_buf())
            .or_insert_with(|| (dir_stamp(directory), Vec::new()))
            .1
            .push(index);
    }

    /// Whether a look sees something else now, found by looking again at
    /// the looks under the directories that changed. The looks of those
    /// that changed otherwise are anchored again, since a directory nearer
    /// to what they look at may have appeared.
    fn changed(&mut self) -> bool {
        let moved: Vec<PathBuf> = self
            .directories
            .iter()
            .filter(|(directory, (stamp, _))| dir_stamp(directory) != *stamp)
            .map(|(directory, _)| directory.clone())
            .collect();
        let mut again = Vec::new();
        for directory in moved {
            if let Some((_, indices)) = self.directories.remove(&directory) {
                again.extend(indices);
            }
        }
        let sees_otherwise = |index: &usize| {
            let (method, path, then) = &self.looks[*index];
            seen(method, path) != *then
        };
        if again.iter().any(sees_otherwise) {
            self.changed = true;
            return true;
        }
        for index in again {
            self.anchor(index);
        }
        false
    }
}

/// The compiler's looks at the disk a compile watcher is told of: all but
/// reads, which are as many as the program's files and would cost a round
/// trip each. Whether a file is there comes before reading it, and a file
/// found is watched like the program's.
const COMPILE_LOOKUPS: &[&str] = &[
    "fileExists",
    "directoryExists",
    "getAccessibleEntries",
    "realpath",
    "stat",
];

/// Whether a look at the disk is at a file, which once there is watched
/// like the program's files.
fn is_file_look(method: &str) -> bool {
    matches!(method, "readFile" | "stat" | "fileExists")
}

/// What a look at the disk sees, as a watcher records it while the compiler
/// looks ([`seen`]): nothing for a read, whose file is stamped after the
/// compilation.
fn observe(method: &str, path: &Path) -> String {
    match method {
        "readFile" | "stat" => String::new(),
        _ => seen(method, path),
    }
}

/// What a look at the disk sees ([`handover::seen`]), but of a listing only
/// the files in it: a directory that appears changes nothing until a file
/// does, which the look that finds it sees.
fn seen(method: &str, path: &Path) -> String {
    if method != "getAccessibleEntries" {
        return handover::seen(method, path);
    }
    let Ok(entries) = fs::read_dir(path) else {
        return "-".to_string();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|entry| !entry.path().is_dir())
        .map(|entry| entry.file_name())
        .collect();
    files.sort_unstable();
    let mut hasher = DefaultHasher::new();
    files.hash(&mut hasher);
    format!("{}.{:016x}", files.len(), hasher.finish())
}

/// Files with their stamps, by the names the compiler gives them.
type Stamps = BTreeMap<String, Stamp>;

/// What the watched files and directories were like just before a
/// compilation, to tell what changed while it ran.
struct Before {
    listing: Listing,
    stamps: Stamps,
}

/// What a compilation depended on, with the state it saw.
#[derive(Default)]
struct Watched {
    files: Stamps,
    roots: Vec<PathBuf>,
    skip: Vec<PathBuf>,
    listing: Listing,
    looks: Looks,
}

impl Watched {
    fn new(
        files: impl IntoIterator<Item = PathBuf>,
        roots: Vec<PathBuf>,
        skip: Vec<PathBuf>,
    ) -> Self {
        let files = files
            .into_iter()
            .map(|path| (key(&path), stamp(&path)))
            .collect();
        let mut watched = Self {
            files,
            roots,
            skip,
            ..Self::default()
        };
        watched.listing = watched.rescan();
        watched
    }

    /// Watches the compiler's looks at the disk in the compilation,
    /// `lookups`, but those at its libs and at the files the compilation
    /// wrote: a file it read is watched like the program's, and any other
    /// look by its directory ([`Looks`]). Returns whether a look sees
    /// something else now than when the compiler looked, which the
    /// compilation then missed; a listing of a directory the compilation
    /// wrote in counts as it is now.
    fn watch_looks(
        &mut self,
        lookups: BTreeMap<Lookup, String>,
        written: &HashSet<String>,
    ) -> bool {
        let mut wrote_in: Option<HashSet<&Path>> = None;
        let mut missed = false;
        for ((method, path), then) in lookups {
            if written.contains(&path) || upstream::is_bundled_library(Path::new(&path)) {
                continue;
            }
            if is_file_look(&method) {
                if self.files.contains_key(&path) {
                    continue;
                }
                if let Some(metadata) = fs::metadata(&path).ok().filter(fs::Metadata::is_file) {
                    // A file that appeared where the compiler found none.
                    missed |= then == "false";
                    self.files.insert(path, stamp_of(&metadata));
                    continue;
                }
            }
            let path = PathBuf::from(path);
            let now = seen(&method, &path);
            let listed_output = method == "getAccessibleEntries"
                && wrote_in
                    .get_or_insert_with(|| {
                        written
                            .iter()
                            .flat_map(|file| Path::new(file).ancestors().skip(1))
                            .collect()
                    })
                    .contains(path.as_path());
            missed |= !is_file_look(&method) && now != then && !listed_output;
            self.looks.add(method, path, now);
        }
        missed
    }

    fn rescan(&self) -> Listing {
        Listing::scan(&self.roots, &self.skip)
    }

    /// The stamps of the watched files now, taken on several threads.
    fn stamps(&self) -> Stamps {
        let files: Vec<&String> = self.files.keys().collect();
        let stamps = cli::in_parallel(&files, |file| stamp(Path::new(file)));
        files.into_iter().cloned().zip(stamps).collect()
    }

    /// The state now, taken before the next compilation reads anything.
    fn before(&self) -> Before {
        Before {
            listing: self.rescan(),
            stamps: self.stamps(),
        }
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
        let recent = |file: &String| {
            !written.contains(file)
                && match before.and_then(|before| before.stamps.get(file)) {
                    Some(old) => stamp(Path::new(file)) != *old,
                    None => changed_after(file, since),
                }
        };
        if self.files.keys().any(recent) {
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
            None => self.listing.files.iter().any(recent),
        }
    }

    /// What changed since the compilation it now describes began to read,
    /// if anything, `added` being the files it depends on that a compilation
    /// which built on the last one's programs added ([`Watched::refresh`]).
    /// Such a compilation's files are stamped as they were before it read
    /// them, so the files that changed are known one by one; files it added,
    /// and those of any other compilation ([`Watched::changed_since`]), were
    /// stamped after, so only that something changed is.
    fn changed_while_compiling(
        &self,
        added: Option<&[String]>,
        since: SystemTime,
        written: &HashSet<String>,
        before: Option<&Before>,
    ) -> Option<Change> {
        let Some(added) = added else {
            return self
                .changed_since(since, written, before)
                .then_some(Change::Other);
        };
        if added
            .iter()
            .any(|file| !written.contains(file) && changed_after(file, since))
        {
            return Some(Change::Other);
        }
        match self.changed_files(&self.stamps()) {
            Some(files) if files.is_empty() => None,
            Some(files) => Some(Change::Files(files)),
            None => Some(Change::Other),
        }
    }

    /// Takes the outputs the watcher just wrote for what they are: input-like
    /// files that appeared in a listed directory because it wrote them, not
    /// new inputs.
    fn note_written(&mut self, written: &[String]) {
        for file in written {
            let listed = Path::new(file)
                .parent()
                .is_some_and(|directory| self.listing.directories.contains_key(directory));
            if listed && is_input_like(file) {
                self.listing.files.insert(file.clone());
            }
        }
    }

    /// The watched files whose stamps in `now` ([`Watched::stamps`])
    /// differ, those that are gone among them.
    fn differing(&self, now: &Stamps) -> Vec<String> {
        self.files
            .iter()
            .filter(|(file, old)| now.get(*file) != Some(*old))
            .map(|(file, _)| file.clone())
            .collect()
    }

    /// The watched files whose stamps in `now` ([`Watched::stamps`])
    /// differ, or `None` when one of them is gone.
    fn changed_files(&self, now: &Stamps) -> Option<Vec<String>> {
        let mut changed = Vec::new();
        for ((file, old), now) in self.files.iter().zip(now.values()) {
            if now != old {
                now.as_ref()?;
                changed.push(file.clone());
            }
        }
        Some(changed)
    }

    /// Brings what is watched up to date after a compilation that built on
    /// the last one's programs ([`cli::Compiled::reused`]), for which the
    /// compiler looked again only at what changed: the files are stamped
    /// as `before` found them just before the compilation read them, the
    /// program's new `files` are watched too, and new inputs are looked
    /// for under `roots`. Returns the files added, which were stamped only
    /// now.
    fn refresh(
        &mut self,
        before: &Before,
        files: Vec<PathBuf>,
        roots: Vec<PathBuf>,
    ) -> Vec<String> {
        self.files.clone_from(&before.stamps);
        let mut added = Vec::new();
        for path in files {
            let file = key(&path);
            if !self.files.contains_key(&file) {
                self.files.insert(file.clone(), stamp(&path));
                added.push(file);
            }
        }
        if roots != self.roots {
            self.roots = roots;
            self.listing = self.rescan();
        }
        added
    }

    /// The directories a change to what is watched shows in.
    fn directories(&self) -> BTreeSet<PathBuf> {
        let parents = self
            .files
            .keys()
            .filter_map(|file| Path::new(file).parent());
        let parents: BTreeSet<&Path> = parents.collect();
        parents
            .into_iter()
            .map(Path::to_path_buf)
            .chain(self.listing.directories.keys().cloned())
            .chain(self.looks.directories.keys().cloned())
            .filter(|directory| directory.is_dir())
            .collect()
    }

    /// Whether an input-like file appeared or disappeared. A directory that
    /// only gained directories is watched from now on.
    fn listing_changed(&mut self) -> bool {
        if !self
            .listing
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
        self.listing = listing;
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
    // Through tsover, the compiler's looks at the disk are known, and
    // watched ([`Watched::watch_looks`]).
    let mut session = match Session::start_with(
        upstream,
        COMPILE_LOOKUPS,
        cli::Remember::No,
        stop_compiler_on_stop,
        stopped,
    ) {
        Ok(session) => session,
        Err(error) => return failed(&error),
    };
    // The compiler's own command line parser does not know `--watch` is
    // handled here; it only changes how the result is reported.
    let compile_args = cli::without_flag(args, &["--watch", "-w"]);
    let stdout = io::stdout();
    let mut events = Events::new();
    let mut first = true;
    let mut message = STARTING;
    let mut before: Option<Before> = None;
    let mut watched: Option<Watched> = None;
    let mut change = Change::Other;
    // The configs of the last compilation, which the next one reads once
    // they hold still.
    let mut configs = Vec::new();
    loop {
        settle(&configs);
        let started = SystemTime::now() - CLOCK_SLACK;
        let timer = Instant::now();
        let run = match first {
            true => cli::Run::WatchStart,
            false => cli::Run::Watching,
        };
        let changed = match &change {
            Change::Files(files) => Some(files.as_slice()),
            Change::Other => None,
        };
        session.api.record_lookups(observe);
        let mut compiled =
            match cli::compile(&mut session, &compile_args, rewrite_operators, run, changed) {
                Ok(Compilation::Compiled(compiled)) => compiled,
                // Nothing to compile, no config and no files: the stock
                // compiler's answer, its help.
                Ok(Compilation::Stock(_)) => {
                    drop(session);
                    return cli::passthrough(upstream, &line.stock);
                }
                // An incremental project is build mode's, which keeps its build
                // info.
                Ok(Compilation::Incremental(config, options)) => {
                    drop(session);
                    let mut build_args =
                        cli::incremental_build_args(&config, &options, rewrite_operators);
                    build_args.push("--watch".to_string());
                    return crate::build::run(upstream, &build_args);
                }
                Err(error) => return failed(&error),
            };
        // What is watched is stamped before anything of the compilation is
        // published, so that the watcher sees whatever changes once it has
        // said it watches, even a file replaced by an older one, which on
        // Windows has nothing newer than the compilation to show for it.
        // The compiler looked again only at what changed when it built on
        // the last programs; what it looked at before is still watched.
        let written: HashSet<String> = compiled
            .emitted
            .iter()
            .chain(compiled.unwritten.iter().flat_map(cli::Unwritten::files))
            .cloned()
            .collect();
        let lookups = session.api.take_lookups().unwrap_or_default();
        configs = configs_of(&compiled);
        let (files, roots, skip) = inputs_of(&session, &compiled);
        let (mut now, added) = match (watched.take(), &before) {
            (Some(mut watched), Some(before)) if compiled.reused => {
                let added = watched.refresh(before, files, roots);
                (watched, Some(added))
            }
            _ => (Watched::new(files, roots, skip), None),
        };
        let missed = now.watch_looks(lookups, &written);
        // A compilation reads its files more than once. One that something
        // it read changed under is not published: nothing of it is written
        // or reported, and the next compilation starts at once.
        let stale = match missed {
            true => Some(Change::Other),
            false => {
                now.changed_while_compiling(added.as_deref(), started, &written, before.as_ref())
            }
        };
        if let Some(stale) = stale {
            if stopped() {
                return 0;
            }
            change = stale;
            before = Some(now.before());
            watched = Some(now);
            continue;
        }
        if let Err(error) = cli::publish(&mut session, &mut compiled) {
            return failed(&error);
        }
        now.note_written(&compiled.emitted);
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
        events.watch(now.directories());
        message = CHANGE_DETECTED;
        let (next, seen) = match wait_for_change(&mut now, &events) {
            Some(next) => next,
            None => return 0,
        };
        change = next;
        before = Some(seen);
        watched = Some(now);
    }
}

/// What changed while a watcher waited.
enum Change {
    /// Only the text of these files, which are all still there.
    Files(Vec<String>),
    /// Something else, which may change what a program is made of.
    Other,
}

/// Waits until a watched file changes or an input-like file appears or
/// disappears, and says what changed, with what the next compilation will
/// see, to tell what changes while it runs. `None` when asked to stop.
fn wait_for_change(watched: &mut Watched, events: &Events) -> Option<(Change, Before)> {
    loop {
        if !events.wait() {
            return None;
        }
        // Each is looked at, so that whether looks changed is known.
        let looks = watched.looks.changed();
        let listing = watched.listing_changed();
        let stamps = watched.stamps();
        let change = match watched.changed_files(&stamps) {
            Some(files) if !looks && !listing => match files.is_empty() {
                true => continue,
                false => Change::Files(files),
            },
            _ => Change::Other,
        };
        // No directory changed when only files did, so the listing is as
        // it was.
        let listing = match change {
            Change::Files(_) => watched.listing.clone(),
            Change::Other => watched.rescan(),
        };
        return Some((change, Before { listing, stamps }));
    }
}

/// What a compilation depends on: its files, the directories new inputs
/// could appear in, and the output directories, which are not among them.
fn inputs_of(session: &Session, compiled: &Compiled) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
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
    files.extend(configs_of(compiled));
    if let Some(config) = compiled
        .config_file
        .as_ref()
        .or(compiled.sought_config.as_ref())
    {
        if let Some(root) = config.parent() {
            let root = if root.as_os_str().is_empty() {
                Path::new(".")
            } else {
                root
            };
            roots.push(root.to_path_buf());
        }
    }
    (files, roots, output_directories(&compiled.options))
}

/// The configs a compilation read, its own and those it extends, or the one
/// it looked for and did not find, which is watched until it comes back.
fn configs_of(compiled: &Compiled) -> Vec<PathBuf> {
    match &compiled.config_file {
        Some(config) => std::iter::once(config.clone())
            .chain(extended_configs(config))
            .collect(),
        None => compiled.sought_config.iter().cloned().collect(),
    }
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
pub fn build(upstream: &Upstream, args: &[String], flags: &Flags, rewrite_operators: bool) -> i32 {
    install_signal_handlers();
    watch_stdin();
    let started = Builder::start_with(
        upstream,
        args,
        flags.clone(),
        rewrite_operators,
        cli::Remember::Yes,
        stop_compiler_on_stop,
        stopped,
    );
    let mut builder = match started {
        Ok(builder) => builder,
        Err(error) => return failed(&error),
    };
    // Built here either way, and checked as a build that needs tsover is,
    // which it may come to need at any change.
    if let Err(error) = builder.stock_answers() {
        return failed(&error);
    }
    builder.probe_always();
    let pretty = flags.pretty();
    let clear = !(flags.has("--preservewatchoutput")
        || flags.has("--diagnostics")
        || flags.has("--extendeddiagnostics"));
    let stdout = io::stdout();
    let mut events = Events::new();
    let mut message = STARTING;
    let mut before: Option<Before> = None;
    loop {
        // Reads are judged by their stamps ([`Builder::stale_reads`]); the
        // clock only judges what the build did not read.
        let started = SystemTime::now();
        let timer = Instant::now();
        // What a build reports is held back until it is judged.
        let mut report = Vec::new();
        status(&mut report, message, pretty, clear);
        builder.record_lookups(observe);
        if before.is_some() {
            if let Err(error) = builder.renew_orchestrator() {
                return failed(&error);
            }
        }
        let outcome = match builder.build(&mut report) {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = stdout.lock().write_all(&report);
                return failed(&error);
            }
        };
        // What is watched is stamped before the watcher says it watches
        // (see [`compile`]).
        let Inputs {
            files,
            directories: roots,
            outputs,
        } = builder.inputs();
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
        let missed = watched.watch_looks(builder.take_lookups(), &written);
        // A build that a file it read changed under, a config among them,
        // is not reported, and the next build starts at once. Its outputs
        // all come from the texts it first read, but its build info does
        // not describe them: the note of a root file or config says so
        // ([`crate::build::writers::committed`]), and a project with a
        // changed config or other file is built again from scratch.
        let stale = builder.stale_reads();
        if !stale.is_empty() {
            if stopped() {
                return 0;
            }
            builder.invalidate(&stale);
            before = Some(watched.before());
            continue;
        }
        let mut out = stdout.lock();
        let _ = out.write_all(&report);
        status(&mut out, &found(outcome.error_count()), pretty, false);
        drop(out);
        if std::env::var_os("TSOVER_WATCH_TIMING").is_some() {
            eprintln!(
                "tsover: built in {:.1}ms",
                timer.elapsed().as_secs_f64() * 1000.0
            );
        }
        // Anything else that changed while building, a look that sees
        // something else or a file that appeared, may not have been seen:
        // the next build starts at once.
        let dirty = missed || watched.changed_since(started, &written, before.as_ref());
        if let Some(before) = before.as_ref().filter(|_| dirty) {
            builder.invalidate(&watched.differing(&before.stamps));
        }
        events.watch(watched.directories());
        message = CHANGE_DETECTED;
        let seen = match dirty {
            true => watched.before(),
            false => match wait_for_change(&mut watched, &events) {
                Some((_, seen)) => seen,
                None => return 0,
            },
        };
        builder.invalidate(&watched.differing(&seen.stamps));
        if missed || watched.looks.changed {
            builder.force_next();
        }
        before = Some(seen);
    }
}

#[cfg(test)]
mod tests {
    use super::{extends_of, settle, Events, Watched, SETTLE_EMPTY};
    use std::collections::HashSet;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime};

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

    /// An editor that saves in place leaves the config empty for as long
    /// as it takes it, which on a busy machine is longer than the moment a
    /// config with text in it is given.
    #[test]
    fn an_empty_config_is_given_longer_to_be_written() {
        let directory = scratch("settle");
        let config = directory.join("tsconfig.json");
        fs::write(&config, "").unwrap();
        let emptied = Instant::now();
        settle(std::slice::from_ref(&config));
        // The file's time comes from a clock up to a tick behind.
        let slack = Duration::from_millis(50);
        assert!(emptied.elapsed() + slack >= SETTLE_EMPTY);
        fs::write(&config, "{}").unwrap();
        std::thread::sleep(SETTLE_EMPTY);
        let held = Instant::now();
        settle(std::slice::from_ref(&config));
        assert!(held.elapsed() < SETTLE_EMPTY);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_system_reports_a_change_in_a_watched_directory() {
        let directory = scratch("events");
        let mut events = Events::new();
        events.watch([directory.clone()].into());
        assert!(events.complete);
        fs::write(directory.join("a.ts"), "export {};\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut reported = false;
        while !reported && Instant::now() < deadline {
            reported = events
                .receiver
                .recv_timeout(Duration::from_millis(100))
                .is_ok();
        }
        assert!(reported);
        fs::remove_dir_all(directory).unwrap();
    }
}
