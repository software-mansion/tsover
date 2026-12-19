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
    /// The program's files, but for the compiler's libs, and its configs.
    pub files: Vec<String>,
    /// The directories of its configs, where new sources could appear.
    pub directories: Vec<PathBuf>,
    /// Its output directories, which are left out of that look.
    pub outputs: Vec<PathBuf>,
    /// Where the stock compiler writes for it ([`crate::build::output_roots`]).
    pub written: Vec<PathBuf>,
    /// What the stock compiler's run locks ([`cli::lock_projects`]).
    pub locks: Vec<PathBuf>,
    /// When the finding started. A file changed since may have been read
    /// before the change or after it, so then nothing is remembered.
    pub since: SystemTime,
}

/// The first line of what [`Known`] remembers, which changes with its form.
const KNOWN_HEADER: &str = "tsover plain program 1";

/// The most directories looked at for where new sources could appear; a
/// larger tree is decided anew every time.
const DIRECTORY_LIMIT: usize = 2000;

/// Programs found not to need tsover, by command line, with the state of
/// everything the finding rests on: the program's files and configs, the
/// directories new sources could appear in, the package manifests and
/// dependency directories imports resolve through, and the stock compiler.
/// While all of it is as it was, the program is known not to need tsover.
/// Anything changed, and tsover decides again.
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
        let mut skip = Vec::new();
        for line in lines {
            match line.split_once('\t')? {
                ("lock", path) => plain.locks.push(PathBuf::from(path)),
                ("out", path) => plain.written.push(PathBuf::from(path)),
                ("skip", path) => skip.push(PathBuf::from(path)),
                (stamp, path) if stamp == stamp_of(Path::new(path), &skip).0 => {}
                _ => return None,
            }
        }
        Some(plain)
    }

    /// Remembers that the program `evidence` describes does not need tsover,
    /// unless something it rests on changed while it was found.
    pub fn remember(&self, evidence: &Evidence) {
        let (Some(entry), Some(paths)) = (&self.entry, vouched_paths(evidence)) else {
            return;
        };
        let mut text = format!("{KNOWN_HEADER}\n");
        // Before the stamps, which leave them out of directories.
        for output in &evidence.outputs {
            text.push_str(&format!("skip\t{}\n", output.to_string_lossy()));
        }
        for path in paths {
            let (stamp, changed) = stamp_of(&path, &evidence.outputs);
            if changed.is_some_and(|changed| changed >= evidence.since) {
                return;
            }
            text.push_str(&format!("{stamp}\t{}\n", path.to_string_lossy()));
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

/// Everything a finding rests on, or `None` for a tree too large to look at.
fn vouched_paths(evidence: &Evidence) -> Option<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    if let Ok(compiler) = upstream::find_stock_compiler() {
        paths.insert(compiler);
    }
    for file in &evidence.files {
        let path = PathBuf::from(file);
        match package_of(file) {
            // A dependency's manifest says where its imports go.
            Some(package) => {
                paths.insert(package.join("package.json"));
            }
            // A new file next to a source can be a new source.
            None => {
                paths.extend(path.parent().map(Path::to_path_buf));
            }
        }
        paths.insert(path);
    }
    for directory in &evidence.directories {
        // Where imports could resolve that did not before.
        for ancestor in directory.ancestors() {
            paths.insert(ancestor.join("package.json"));
            paths.insert(ancestor.join("node_modules"));
            paths.insert(ancestor.join("node_modules").join("@types"));
        }
        let skip = &evidence.outputs;
        paths.extend(directories_under(directory, skip)?);
    }
    Some(paths)
}

/// The package directory a file under `node_modules` belongs to.
fn package_of(file: &str) -> Option<PathBuf> {
    let index = file.rfind("/node_modules/")? + "/node_modules/".len();
    let mut parts = file[index..].split('/');
    let first = parts.next()?;
    let name = match first.starts_with('@') {
        true => format!("{first}/{}", parts.next()?),
        false => first.to_string(),
    };
    Some(Path::new(&file[..index]).join(name))
}

/// `directory` and the directories under it, but for outputs, hidden
/// directories and dependencies. `None` past [`DIRECTORY_LIMIT`].
fn directories_under(directory: &Path, skip: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let mut found = vec![directory.to_path_buf()];
    let mut index = 0;
    while let Some(directory) = found.get(index).cloned() {
        index += 1;
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if !is_directory
                || name.starts_with('.')
                || name == "node_modules"
                || skip.iter().any(|skipped| path.starts_with(skipped))
            {
                continue;
            }
            if found.len() == DIRECTORY_LIMIT {
                return None;
            }
            found.push(path);
        }
    }
    Some(found)
}

/// A path as it is now, as text, and when it last changed; `-` and no time
/// for a path that is not there. A file is told by its size and that time;
/// on Unix a change of status counts too, which a rename sets, so that a
/// file renamed over another with an older modification time is a change.
/// A directory is told by what could be a source in it: the names of its
/// source-like files and of its directories, but for `skip` (outputs),
/// hidden ones and dependencies, which come and go with every build.
fn stamp_of(path: &Path, skip: &[PathBuf]) -> (String, Option<SystemTime>) {
    let Ok(metadata) = fs::metadata(path) else {
        return ("-".to_string(), None);
    };
    let changed = changed_time(&metadata);
    if metadata.is_dir() {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source_entries(path, skip).hash(&mut hasher);
        return (format!("dir.{:016x}", hasher.finish()), changed);
    }
    let nanos = changed
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    (format!("{}.{nanos}", metadata.len()), changed)
}

/// The names in `directory` that could be or hold a source, sorted.
fn source_entries(directory: &Path, skip: &[PathBuf]) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_directory = entry.file_type().ok()?.is_dir();
            let path = entry.path();
            let wanted = match is_directory {
                true => {
                    !name.starts_with('.')
                        && name != "node_modules"
                        && !skip.iter().any(|skipped| path.starts_with(skipped))
                }
                false => is_source_like(&name),
            };
            wanted.then_some(name)
        })
        .collect();
    names.sort();
    names
}

/// Whether a file could be a source: TypeScript, JavaScript or JSON.
fn is_source_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json",
    ]
    .iter()
    .any(|extension| lower.ends_with(extension))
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
