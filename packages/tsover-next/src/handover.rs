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
//! nothing it wrote has to be taken back.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value};

use crate::api::Lookup;
use crate::cli::{self, CommandLine};
use crate::report::{self, Files};
use crate::upstream;

/// The stock compiler, found without preparing tsover's overlay, which a
/// program that does not need tsover never uses.
pub struct Stock {
    pub compiler: PathBuf,
    /// Its lib directory, where the files it lists for a program's libs are.
    lib_dir: String,
}

impl Stock {
    pub fn find() -> Result<Self, String> {
        let compiler = upstream::find_stock_compiler()?;
        let lib_dir = compiler
            .parent()
            .map(|dir| dir.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        Ok(Self { compiler, lib_dir })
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

/// The compiler options of a config with those of the configs it extends,
/// with paths absolute. Only configs the reader fully understands are read;
/// anything else is `None`.
pub fn config_options(path: &Path) -> Option<Map<String, Value>> {
    let path = std::env::current_dir().ok()?.join(path);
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
    Some(options)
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

// --- Programs known not to need tsover ----------------------------------------

/// The kinds of command line, each remembered on its own.
#[derive(Clone, Copy)]
pub enum Kind {
    Compile,
    Watch,
    Build,
}

/// What a finding that a program does not need tsover rests on.
pub struct Evidence {
    /// Every look the compiler took at the disk to make the program, from
    /// parsing its configs on: `None` when that is not known.
    pub lookups: Option<BTreeSet<Lookup>>,
    /// Where the stock compiler writes for it ([`crate::build::output_roots`]).
    pub written: Vec<PathBuf>,
    /// What the stock compiler's run locks ([`cli::lock_projects`]).
    pub locks: Vec<PathBuf>,
    /// When the finding started. Anything looked at that changed since may
    /// have been seen before the change or after it, so then nothing is
    /// remembered.
    pub since: SystemTime,
}

/// The first line of what [`Known`] remembers, which changes with its form.
const KNOWN_HEADER: &str = "tsover plain program 2";

/// Programs found not to need tsover, by command line, with what each look
/// the compiler took at the disk to make the program saw (see
/// [`crate::api::LOOKUPS`]): the files it read, the files and directories
/// it found or found missing while resolving imports, configs and
/// packages, the directories it listed for `include` patterns and the
/// links it followed. While every look sees what it saw, the compiler makes
/// the same program, which is known not to need tsover; so does tsover
/// itself and the stock compiler, which are looked at too. Anything else,
/// and tsover decides again.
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
}

impl From<&Evidence> for Plain {
    fn from(evidence: &Evidence) -> Self {
        Self {
            locks: evidence.locks.clone(),
            written: evidence.written.clone(),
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
        for line in lines {
            let mut fields = line.splitn(3, '\t');
            match (fields.next()?, fields.next()?, fields.next()) {
                ("lock", path, None) => plain.locks.push(PathBuf::from(path)),
                ("out", path, None) => plain.written.push(PathBuf::from(path)),
                (method, seen, Some(path)) if look(method, Path::new(path)).0 == seen => {}
                _ => return None,
            }
        }
        Some(plain)
    }

    /// Remembers that the program `evidence` describes does not need tsover,
    /// unless something it rests on changed while it was found.
    pub fn remember(&self, evidence: &Evidence) {
        let (Some(entry), Some(lookups)) = (&self.entry, &evidence.lookups) else {
            return;
        };
        let mut text = format!("{KNOWN_HEADER}\n");
        let programs = [
            std::env::current_exe().ok(),
            upstream::find_stock_compiler().ok(),
        ];
        let programs = programs.into_iter().flatten().map(|program| {
            (
                "readFile".to_string(),
                program.to_string_lossy().into_owned(),
            )
        });
        let lookups = lookups
            .iter()
            .filter(|(_, path)| !is_build_info(path))
            .cloned()
            .chain(programs);
        for (method, path) in lookups {
            let (seen, changed) = look(&method, Path::new(&path));
            if changed.is_none_or(|changed| changed >= evidence.since) {
                return;
            }
            text.push_str(&format!("{method}\t{seen}\t{path}\n"));
        }
        for lock in &evidence.locks {
            text.push_str(&format!("lock\t{}\n", lock.to_string_lossy()));
        }
        for root in &evidence.written {
            text.push_str(&format!("out\t{}\n", root.to_string_lossy()));
        }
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

/// What one of the compiler's lookups of `path` sees now, as text, and when
/// that could last have changed: `None` when that cannot be told. A read
/// sees a file's identity, size and change time; on Unix that time counts a
/// change of status, which a rename sets, so a file renamed over another
/// with an older modification time is a change. Whether a file or directory
/// is there changes with its directory; a listing is of names and kinds; a
/// real path changes with the links on the way.
fn look(method: &str, path: &Path) -> (String, Option<SystemTime>) {
    // The nearest directory that is there changes when something appears in
    // it or goes, on the way to `path` too.
    let directory_changed = || {
        path.parent()
            .unwrap_or(path)
            .ancestors()
            .find_map(|directory| fs::metadata(directory).ok())
            .and_then(|metadata| changed_time(&metadata))
    };
    match method {
        "fileExists" => (path.is_file().to_string(), directory_changed()),
        "directoryExists" => (path.is_dir().to_string(), directory_changed()),
        "getAccessibleEntries" => {
            let changed = fs::metadata(path)
                .ok()
                .and_then(|metadata| changed_time(&metadata));
            (listing(path), changed.or_else(directory_changed))
        }
        "realpath" => {
            let real = fs::canonicalize(path).map_or_else(
                |_| "-".to_string(),
                |real| real.to_string_lossy().into_owned(),
            );
            let link = fs::symlink_metadata(path)
                .ok()
                .and_then(|metadata| changed_time(&metadata));
            let changed = match (link, directory_changed()) {
                (Some(link), Some(directory)) => Some(link.max(directory)),
                (link, directory) => link.or(directory),
            };
            (real, changed)
        }
        // A read, or a look at a file's times.
        _ => match fs::metadata(path) {
            Ok(metadata) => (identity(&metadata), changed_time(&metadata)),
            Err(_) => ("-".to_string(), directory_changed()),
        },
    }
}

/// The names in `directory` with whether each is a directory, following
/// links, as the compiler lists them: hashed, or `-` when it cannot be read.
fn listing(directory: &Path) -> String {
    let Ok(entries) = fs::read_dir(directory) else {
        return "-".to_string();
    };
    let mut names: Vec<(String, bool)> = entries
        .flatten()
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path().is_dir(),
            )
        })
        .collect();
    names.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    names.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// A file as a read sees it: which file it is, its size and its change time.
fn identity(metadata: &fs::Metadata) -> String {
    let nanos = changed_time(metadata)
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    format!("{}.{}.{nanos}", inode(metadata), metadata.len())
}

#[cfg(unix)]
fn inode(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ino()
}

#[cfg(not(unix))]
fn inode(_metadata: &fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
fn changed_time(metadata: &fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let modified = metadata.modified().ok()?;
    let status = SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(
        u64::try_from(metadata.ctime()).ok()?,
        u32::try_from(metadata.ctime_nsec()).ok()?,
    ));
    Some(status.map_or(modified, |status| status.max(modified)))
}

#[cfg(not(unix))]
fn changed_time(metadata: &fs::Metadata) -> Option<SystemTime> {
    metadata.modified().ok()
}

/// Whether a line of output is a file `--listFiles` named: an absolute path
/// of a file, alone on its line.
pub fn is_listed_file(line: &str) -> bool {
    let bytes = line.as_bytes();
    let absolute = bytes.first() == Some(&b'/')
        || (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":/");
    absolute && Path::new(line).is_file()
}

// --- Front doors --------------------------------------------------------------

/// `tsc` without `--build` or `--watch`, and `tsc --build` without
/// `--watch`: the stock compiler, in tsover's place, for a program known not
/// to need tsover.
pub fn answer(stock: &Stock, line: &CommandLine, kind: Kind) -> Handover {
    if line.rewrite_operators {
        return Handover::Takeover;
    }
    match Known::new(kind, &line.words).recall() {
        Some(plain) => Handover::Answered(cli::exec_plain(&stock.compiler, &line.stock, &plain)),
        None => Handover::Takeover,
    }
}

/// `tsc --watch` without `--build`: the stock compiler's watcher, under
/// supervision, for a program known not to need tsover.
pub fn watch(stock: &Stock, line: &CommandLine) -> Handover {
    let plain = match line.rewrite_operators {
        true => None,
        false => Known::new(Kind::Watch, &line.words).recall(),
    };
    let Some(plain) = plain else {
        return Handover::Takeover;
    };
    match crate::watch::supervise(stock, &line.words, &line.stock, &plain) {
        crate::watch::Supervised::Exited(code) => Handover::Answered(code),
        crate::watch::Supervised::TakenOver { shown } => Handover::Resumed { shown },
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

    #[test]
    fn every_look_can_be_timed_up_to_the_root() {
        let root = Path::new("/");
        for method in ["fileExists", "directoryExists", "realpath", "readFile"] {
            assert!(look(method, root).1.is_some(), "{method}");
            assert!(
                look(method, &root.join("tsover-surely-missing/a/b"))
                    .1
                    .is_some(),
                "{method}"
            );
        }
    }
}
