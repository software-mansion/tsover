//! The front door for programs that do not need tsover: the stock compiler
//! answers them at the stock compiler's own cost.
//!
//! Who compiles is decided before anything is written. Whether a program
//! needs tsover is known exactly only once its files are known (see
//! [`cli::needs_tsover`]), and learning them takes the compiler's API. So
//! the finding is remembered ([`Known`]), with the state of everything it
//! rests on: while all of that is unchanged, the stock compiler gets the
//! command line as it was given, and nothing of tsover runs but a look at
//! file times. Otherwise tsover decides through the API, and hands a program
//! that does not need it to the stock compiler only then, remembering it.
//! The stock compiler never writes for a program that needs tsover, so
//! nothing it wrote has to be taken back. Watchers are never handed over:
//! a watched program can come to need tsover with any change, and the stock
//! compiler's watcher would write that change's outputs before tsover could
//! tell.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::api::Lookup;
use crate::cli::{self, CommandLine};
use crate::report;
use crate::upstream;

/// The stock compiler, found without preparing tsover's overlay, which a
/// program that does not need tsover never uses.
pub struct Stock {
    pub compiler: PathBuf,
}

impl Stock {
    pub fn find() -> Result<Self, String> {
        let compiler = upstream::find_stock_compiler()?;
        Ok(Self { compiler })
    }
}

/// What the front door did.
pub enum Handover {
    /// The stock compiler answered, with this exit code.
    Answered(i32),
    /// tsover compiles.
    Takeover,
}

// --- Configs, read without the compiler --------------------------------------

/// A config file named by a project argument: a directory means its
/// `tsconfig.json`.
pub fn config_file(project: &Path) -> PathBuf {
    if project.is_dir() {
        project.join("tsconfig.json")
    } else {
        project.to_path_buf()
    }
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

// --- Programs known not to need tsover ----------------------------------------

/// The kinds of command line, each remembered on its own.
#[derive(Clone, Copy)]
pub enum Kind {
    Compile,
    Build,
}

/// What a finding that a program does not need tsover rests on.
pub struct Evidence {
    /// Every look the compiler took at the disk to make the program, from
    /// parsing its configs on, with what it saw ([`seen`]) as the compiler
    /// asked: `None` when that is not known.
    pub lookups: Option<BTreeMap<Lookup, String>>,
    /// Where the stock compiler writes for it ([`crate::build::output_roots`]).
    pub written: Vec<PathBuf>,
    /// What the stock compiler's run locks ([`cli::lock_projects`]).
    pub locks: Vec<PathBuf>,
}

/// The first line of what [`Known`] remembers, which changes with its form.
const KNOWN_HEADER: &str = "tsover plain program 3";

/// All [`Known`] holds for a command line whose program needed tsover.
const NEEDED: &str = "tsover needed program 1";

/// Programs found not to need tsover, by command line, with what each look
/// the compiler took at the disk to make the program saw (see
/// [`crate::api::LOOKUPS`]): the files it read, the files and directories
/// it found or found missing while resolving imports, configs and
/// packages, the directories it listed for `include` patterns and the
/// links it followed. While every look sees what it saw, the compiler makes
/// the same program, which is known not to need tsover; so does tsover
/// itself and the stock compiler, which are looked at too. Anything else,
/// and tsover decides again.
///
/// A command line whose program needed tsover is noted too, so that its next
/// run does not pay for seeing every look for evidence it most likely does
/// not use ([`Known::needed_before`]). A run that finds the program plain
/// without that evidence takes the note back, and the run after remembers.
pub struct Known {
    entry: Option<PathBuf>,
}

/// What a stock run for a program known not to need tsover needs to know.
#[derive(Default)]
pub struct Plain {
    /// The directories it locks.
    pub locks: Vec<PathBuf>,
    /// Where it writes.
    pub written: Vec<PathBuf>,
    /// The looks the finding rests on, each with what it saw ([`seen`]).
    rests_on: Vec<(Lookup, String)>,
}

impl Plain {
    /// Whether every look the finding rests on still sees what it saw: what
    /// a run that waited for other writers checks before it writes.
    pub fn still_holds(&self) -> bool {
        self.rests_on.iter().all(|((method, path), then)| {
            without_outputs(method, path, seen(method, Path::new(path)), &self.written) == *then
        })
    }
}

impl From<&Evidence> for Plain {
    fn from(evidence: &Evidence) -> Self {
        let lookups = evidence.lookups.iter().flatten();
        Self {
            locks: evidence.locks.clone(),
            written: evidence.written.clone(),
            rests_on: lookups
                .filter(|((_, path), _)| !is_build_info(path))
                .map(|((method, path), then)| {
                    let then = without_outputs(method, path, then.clone(), &evidence.written);
                    ((method.clone(), path.clone()), then)
                })
                .collect(),
        }
    }
}

impl Known {
    /// What is remembered for `words` of this `kind`, in the working
    /// directory.
    pub fn new(kind: Kind, words: &[String]) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (
            env!("CARGO_PKG_VERSION"),
            kind as u8,
            std::env::current_dir().ok(),
            words,
        )
            .hash(&mut hasher);
        let entry = upstream::state_dir("plain-programs")
            .map(|directory| directory.join(format!("{:016x}", hasher.finish())));
        Self { entry }
    }

    /// What the stock run needs to know, when the program is known not to
    /// need tsover; `None` when it is not known.
    pub fn recall(&self) -> Option<Plain> {
        let text = fs::read_to_string(self.entry.as_ref()?).ok()?;
        let mut lines = text.lines();
        if lines.next() != Some(KNOWN_HEADER) {
            return None;
        }
        let mut plain = Plain::default();
        let mut looks = Vec::new();
        for line in lines {
            let mut fields = line.splitn(3, '\t');
            match (fields.next()?, fields.next()?, fields.next()) {
                ("lock", path, None) => plain.locks.push(PathBuf::from(path)),
                ("out", path, None) => plain.written.push(PathBuf::from(path)),
                (method, then, Some(path)) => looks.push((method, then, path)),
                _ => return None,
            }
        }
        for (method, then, path) in looks {
            let now = without_outputs(method, path, seen(method, Path::new(path)), &plain.written);
            if now != then {
                return None;
            }
            let lookup = (method.to_string(), path.to_string());
            plain.rests_on.push((lookup, then.to_string()));
        }
        Some(plain)
    }

    /// Whether the program of this command line needed tsover when it was
    /// last decided ([`Known::needed`]).
    pub fn needed_before(&self) -> bool {
        let text = self
            .entry
            .as_ref()
            .and_then(|entry| fs::read_to_string(entry).ok());
        text.is_some_and(|text| text.lines().next() == Some(NEEDED))
    }

    /// Notes that the program of this command line needed tsover.
    pub fn needed(&self) {
        self.write(format!("{NEEDED}\n"));
    }

    /// Remembers that the program `evidence` describes does not need tsover,
    /// unless something it rests on changed since the compiler looked: then
    /// the program may have been made of what was there before and after.
    /// Without the compiler's looks, forgets what was known instead.
    pub fn remember(&self, evidence: &Evidence) {
        let Some(entry) = &self.entry else {
            return;
        };
        let Some(lookups) = &evidence.lookups else {
            let _ = fs::remove_file(entry);
            return;
        };
        let mut text = format!("{KNOWN_HEADER}\n");
        let programs = [
            std::env::current_exe().ok(),
            upstream::find_stock_compiler().ok(),
        ];
        for program in programs.into_iter().flatten() {
            let path = program.to_string_lossy();
            let now = seen("readFile", &program);
            text.push_str(&format!("readFile\t{now}\t{path}\n"));
        }
        let lookups = lookups.iter().filter(|((_, path), _)| !is_build_info(path));
        for ((method, path), then) in lookups {
            let written = &evidence.written;
            let then = without_outputs(method, path, then.clone(), written);
            let now = without_outputs(method, path, seen(method, Path::new(path)), written);
            if now != then {
                return;
            }
            text.push_str(&format!("{method}\t{now}\t{path}\n"));
        }
        for lock in &evidence.locks {
            text.push_str(&format!("lock\t{}\n", lock.to_string_lossy()));
        }
        for root in &evidence.written {
            text.push_str(&format!("out\t{}\n", root.to_string_lossy()));
        }
        self.write(text);
    }

    /// Replaces what is known with `text`, whole or not at all.
    fn write(&self, text: String) {
        let Some(entry) = &self.entry else {
            return;
        };
        let Some(directory) = entry.parent() else {
            return;
        };
        let temporary = entry.with_extension(std::process::id().to_string());
        let written = fs::create_dir_all(directory)
            .and_then(|()| fs::write(&temporary, text))
            .and_then(|()| fs::rename(&temporary, entry));
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }
}

/// Whether `path` is build info, which says nothing about which files a
/// program has, and changes with every build.
fn is_build_info(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".tsbuildinfo")
}

/// What one of the compiler's lookups of `path` sees now, as text: for a
/// read, a file's identity, size and change time, which on Unix counts a
/// change of status, so that a file renamed over another with an older
/// modification time is a change; whether a file or directory is there; the
/// names in a directory, with their kinds; where links lead.
pub fn seen(method: &str, path: &Path) -> String {
    match method {
        "fileExists" => path.is_file().to_string(),
        "directoryExists" => path.is_dir().to_string(),
        "getAccessibleEntries" => listing(path),
        "realpath" => fs::canonicalize(path).map_or_else(
            |_| "-".to_string(),
            |real| real.to_string_lossy().into_owned(),
        ),
        // A read, or a look at a file's times.
        _ => fs::metadata(path)
            .map_or_else(|_| "-".to_string(), |metadata| identity(path, &metadata)),
    }
}

/// The names in `directory` with whether each is a directory, following
/// links, as the compiler lists them: hashed, or `-` when it cannot be read.
fn listing(directory: &Path) -> String {
    let Ok(entries) = fs::read_dir(directory) else {
        return "-".to_string();
    };
    let (count, sum) = entries
        .flatten()
        .map(|entry| {
            // The kind the directory read gave, with links followed.
            let is_dir = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                _ => entry.path().is_dir(),
            };
            entry_hash(&entry.file_name().to_string_lossy(), is_dir)
        })
        .fold((0u64, 0u64), |(count, sum), hash| {
            (count + 1, sum.wrapping_add(hash))
        });
    format!("{count}.{sum:016x}")
}

/// One name of a listing, with whether it is a directory. A listing sums
/// them, so that one can be taken out again ([`without_outputs`]).
fn entry_hash(name: &str, is_dir: bool) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (name, is_dir).hash(&mut hasher);
    hasher.finish()
}

/// What a look at `path` saw, `seen`, but for the output directories among
/// `written` a listing of a directory above them names: a run's outputs
/// appear there after the compiler looked, and the compiler leaves them out
/// of the program unless it lists them too, which is a look of its own.
fn without_outputs(method: &str, path: &str, seen: String, written: &[PathBuf]) -> String {
    let Some((count, sum)) = (method == "getAccessibleEntries")
        .then(|| seen.split_once('.'))
        .flatten()
        .and_then(|(count, sum)| {
            Some((
                count.parse::<u64>().ok()?,
                u64::from_str_radix(sum, 16).ok()?,
            ))
        })
    else {
        return seen;
    };
    let directory = Path::new(path);
    let mut names: Vec<String> = written
        .iter()
        .filter_map(|root| root.strip_prefix(directory).ok()?.components().next())
        .map(|name| name.as_os_str().to_string_lossy().into_owned())
        .filter(|name| directory.join(name).is_dir())
        .collect();
    names.sort();
    names.dedup();
    let (count, sum) = names.iter().fold((count, sum), |(count, sum), name| {
        (
            count.saturating_sub(1),
            sum.wrapping_sub(entry_hash(name, true)),
        )
    });
    format!("{count}.{sum:016x}")
}

/// A file as a read sees it: which file it is, its size, its modification
/// time and, on Unix, its change of status, which no one can set back: a
/// file renamed over another, or edited in place with its time restored,
/// is a change. The bundled library files go by their modification time
/// alone ([`upstream::is_bundled_library`]): every overlay links them anew,
/// which changes their status and nothing a read sees.
fn identity(path: &Path, metadata: &fs::Metadata) -> String {
    identity_of(metadata, upstream::is_bundled_library(path))
}

/// [`identity`], for a bundled library file when `library` says so.
fn identity_of(metadata: &fs::Metadata, library: bool) -> String {
    let nanos = |time: Option<SystemTime>| {
        time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos())
    };
    let modified = nanos(metadata.modified().ok());
    let file = format!("{}.{}.{modified}", inode(metadata), metadata.len());
    match status_changed(metadata) {
        Some(status) if !library => format!("{file}.{}", nanos(Some(status))),
        _ => file,
    }
}

/// Which file `metadata` is of, where the system tells.
#[cfg(unix)]
pub fn inode(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ino()
}

#[cfg(not(unix))]
pub fn inode(_metadata: &fs::Metadata) -> u64 {
    0
}

/// When the file's status last changed, where the system tells.
#[cfg(unix)]
fn status_changed(metadata: &fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(
        u64::try_from(metadata.ctime()).ok()?,
        u32::try_from(metadata.ctime_nsec()).ok()?,
    ))
}

#[cfg(not(unix))]
fn status_changed(_metadata: &fs::Metadata) -> Option<SystemTime> {
    None
}

// --- Front doors --------------------------------------------------------------

/// `tsc` without `--build` or `--watch`, and `tsc --build` without
/// `--watch`: the stock compiler, in tsover's place, for a program known not
/// to need tsover.
pub fn answer(stock: &Stock, line: &CommandLine, kind: Kind) -> Handover {
    if line.rewrite_operators {
        return Handover::Takeover;
    }
    let plain = Known::new(kind, &line.words).recall();
    match plain.and_then(|plain| cli::exec_plain(&stock.compiler, &line.stock, &plain)) {
        Some(code) => Handover::Answered(code),
        None => Handover::Takeover,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Another overlay linking the same library is no change to it.
    #[cfg(unix)]
    #[test]
    fn a_new_link_to_a_linked_file_is_no_change() {
        let directory = std::env::temp_dir().join(format!("tsover-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("lib.d.ts");
        fs::write(&file, "declare const a: number;\n").unwrap();
        fs::hard_link(&file, directory.join("first")).unwrap();
        let read = |library| identity_of(&fs::metadata(&file).unwrap(), library);
        let (library, source) = (read(true), read(false));
        until_the_clock_moves(&file);
        fs::hard_link(&file, directory.join("second")).unwrap();
        // A library file linked anew by another overlay is the same.
        assert_eq!(read(true), library);
        // Any other file linked anew may have been edited in place.
        if cfg!(unix) {
            assert_ne!(read(false), source);
        }
        // What a read sees still is a change to either.
        fs::write(&file, "declare const a: string;\n").unwrap();
        assert_ne!(read(true), library);
        let _ = fs::remove_dir_all(&directory);
    }

    /// An edit in place that puts back the size and modification time, even
    /// one in the future, still changes what a read sees, where the system
    /// keeps a time of the last change of status.
    #[cfg(unix)]
    #[test]
    fn an_edit_with_its_time_put_back_is_a_change() {
        let directory =
            std::env::temp_dir().join(format!("tsover-put-back-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("a.ts");
        fs::write(&file, "export const x = 1;\n").unwrap();
        let ahead = SystemTime::now() + std::time::Duration::from_secs(7200);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(ahead)
            .unwrap();
        let before = seen("readFile", &file);
        until_the_clock_moves(&file);
        fs::write(&file, "export const x = 2;\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(ahead)
            .unwrap();
        assert_ne!(seen("readFile", &file), before);
        let _ = fs::remove_dir_all(&directory);
    }

    /// Waits until a change made now gets a later time than `file` has (of
    /// status change, where the system keeps one), polling a file beside it.
    fn until_the_clock_moves(file: &Path) {
        let time = |path: &Path| {
            let metadata = fs::metadata(path).unwrap();
            status_changed(&metadata).or(metadata.modified().ok())
        };
        let last = time(file);
        let probe = file.with_extension("clock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            fs::write(&probe, "").unwrap();
            if time(&probe) > last {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the clock never moved"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn every_look_sees_what_changes() {
        let directory = std::env::temp_dir().join(format!("tsover-seen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("a.ts");
        let looks = || {
            [
                "fileExists",
                "directoryExists",
                "getAccessibleEntries",
                "readFile",
            ]
            .map(|method| {
                seen(
                    method,
                    if method.ends_with("Entries") {
                        &directory
                    } else {
                        &file
                    },
                )
            })
        };
        let before = looks();
        fs::write(&file, "").unwrap();
        let after = looks();
        assert_ne!(before[0], after[0]);
        assert_eq!(before[1], after[1]);
        assert_ne!(before[2], after[2]);
        assert_ne!(before[3], after[3]);
        fs::remove_dir_all(directory).unwrap();
    }
}
