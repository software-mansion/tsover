//! Locates the unmodified native TypeScript compiler and prepares the lib
//! overlay that makes tsover's declarations part of every program.
//!
//! The native compiler looks for its `lib.*.d.ts` files next to its own
//! executable. The overlay is a private directory holding a link to that
//! executable and the lib files, with tsover's declarations appended to
//! `lib.es5.d.ts`. Nothing inside the compiler changes.
//!
//! # Finding the compiler
//!
//! In order:
//!
//! 1. `TSOVER_TSC`, the path of a stock `tsc` executable.
//! 2. An `upstream/` directory next to this binary (a self-contained install).
//! 3. The stock platform package `@typescript/typescript-<platform>-<arch>`,
//!    searched from this binary's real location. A published tsover platform
//!    package depends on it, so every package manager puts it where Node's
//!    resolution from tsover finds it: hoisted (npm, yarn's `node-modules`
//!    linker, bun), beside it in a virtual store (pnpm, bun's isolated
//!    linker), nested (global installs), or unplugged (yarn Plug'n'Play).
//! 4. The same, searched from the working directory: a development build, or a
//!    project that installs stock `typescript` next to tsover.
//!
//! The closest compiler of the supported release (`7.1.x`) wins, so one of
//! another release never shadows it. Where a store holds several versions,
//! the newest `7.1.x` comes first. Only when no `7.1.x` is found anywhere is
//! another release used, for the version check to report.
//!
//! # Building the overlay
//!
//! Overlays live in the user's cache directory (`TSOVER_CACHE_DIR` overrides
//! it), with the system temp directory as a fallback when that is not
//! writable. A cache directory is only used if no other user can change what
//! is in it, because the overlay holds the executable tsover runs. An overlay
//! is built in a private staging directory, marked complete as its last step,
//! and moved into place with a rename, so concurrent processes never see half
//! of one. Its name hashes the compiler's path and the size and time of its
//! executable and lib files, so a compiler upgraded in place gets a new
//! overlay. The superseded one is deleted once no running process uses it.

use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Declarations appended to `lib.es5.d.ts`.
pub const GLOBALS: &str = include_str!(concat!(env!("OUT_DIR"), "/globals.d.ts"));

const EXE_NAME: &str = if cfg!(windows) { "tsc.exe" } else { "tsc" };

/// The compiler release this tsover is built against. Discovery prefers it
/// when several are installed; `api::check_version` enforces it.
const PREFERRED: (u64, u64) = (7, 1);

/// Written into an overlay as its last step.
const MARKER: &str = ".tsover-overlay";

pub struct Upstream {
    /// The compiler executable inside the overlay.
    pub exe: PathBuf,
    /// Where the overlay's lib files live.
    pub lib_dir: PathBuf,
}

/// Node's `process.platform` and `process.arch` for this build, the way npm
/// platform packages are named: `darwin-arm64`, `win32-x64`, ...
pub fn node_platform() -> String {
    format!(
        "{}-{}",
        node_os(env::consts::OS),
        node_arch(env::consts::ARCH)
    )
}

fn node_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        "windows" => "win32",
        "solaris" | "illumos" => "sunos",
        other => other,
    }
}

fn node_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        "mips64" => "mips64el",
        other => other,
    }
}

/// The stock platform package, without its `@typescript/` scope.
fn platform_package() -> String {
    format!("typescript-{}", node_platform())
}

/// Finds the stock compiler executable.
pub fn find_compiler() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("TSOVER_TSC") {
        let path = PathBuf::from(path);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!(
                "TSOVER_TSC points to {}, which does not exist",
                path.display()
            ))
        };
    }

    let own_dir = env::current_exe()
        .ok()
        .and_then(|exe| fs::canonicalize(exe).ok())
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    if let Some(dir) = &own_dir {
        let bundled = dir.join("upstream").join(EXE_NAME);
        if bundled.is_file() {
            return Ok(bundled);
        }
    }

    let package = platform_package();
    let starts = own_dir.into_iter().chain(env::current_dir().ok());
    let found = starts.flat_map(|start| candidates(&start, &package, EXE_NAME));
    if let Some(exe) = pick(found) {
        return Ok(exe);
    }

    Err(format!(
        "could not find the native TypeScript compiler (@typescript/{package}). \
         Install typescript@{}.{} next to tsover, or point TSOVER_TSC at its `tsc` executable.",
        PREFERRED.0, PREFERRED.1
    ))
}

/// A stock compiler found while searching.
struct Candidate {
    exe: PathBuf,
    /// The version its platform package declares.
    version: Option<(u64, u64, u64)>,
}

impl Candidate {
    fn preferred(&self) -> bool {
        self.version
            .is_some_and(|(major, minor, _)| (major, minor) == PREFERRED)
    }
}

/// The compiler to use among candidates in search order: the first of the
/// supported release, else the first at all, so that a compiler of another
/// release found closer never shadows a supported one further away.
fn pick(candidates: impl IntoIterator<Item = Candidate>) -> Option<PathBuf> {
    let mut first = None;
    for candidate in candidates {
        if candidate.preferred() {
            return Some(candidate.exe);
        }
        first.get_or_insert(candidate.exe);
    }
    first
}

/// Searches `start` and its ancestors for the stock compiler and picks one.
#[cfg(test)]
fn search(start: &Path, package: &str, exe_name: &str) -> Option<PathBuf> {
    pick(candidates(start, package, exe_name))
}

/// Every stock compiler visible from `start` and its ancestors, closest
/// first: where Node resolves `@typescript/<package>` from a file in
/// `start`, plus the package stores that resolution cannot see into. A
/// package without its executable is skipped.
fn candidates(start: &Path, package: &str, exe_name: &str) -> Vec<Candidate> {
    let mut found = Vec::new();
    let mut add = |package_dir: &Path| {
        let exe = package_dir.join("lib").join(exe_name);
        if exe.is_file() {
            found.push(Candidate {
                exe,
                version: package_version(package_dir),
            });
        }
    };
    for dir in start.ancestors() {
        if dir.file_name().is_some_and(|name| name == "node_modules") {
            continue;
        }
        let node_modules = dir.join("node_modules");

        add(&node_modules.join("@typescript").join(package));

        // A stock `typescript` package here brings its platform package along:
        // nested inside it (npm without hoisting), or beside its real location
        // (pnpm and bun link packages out of a store).
        let typescript = node_modules.join("typescript");
        if is_stock_typescript(&typescript) {
            add(&typescript
                .join("node_modules")
                .join("@typescript")
                .join(package));
            if let Ok(real) = fs::canonicalize(&typescript) {
                if real != typescript {
                    let beside = real
                        .ancestors()
                        .skip(1)
                        .find(|dir| dir.file_name().is_some_and(|name| name == "node_modules"))
                        .map(|dir| dir.join("@typescript").join(package));
                    if let Some(beside) = beside {
                        add(&beside);
                    }
                }
            }
        }

        // pnpm's and bun's virtual stores:
        // node_modules/.pnpm/@typescript+<package>@<version>/node_modules/@typescript/<package>
        for store in [".pnpm", ".bun"] {
            let prefix = format!("@typescript+{package}@");
            for entry in by_rank(&node_modules.join(store), &prefix) {
                add(&entry.join("node_modules").join("@typescript").join(package));
            }
        }

        // Yarn Plug'n'Play keeps packages in zip files, except the ones it
        // unplugs, which the stock platform package asks for:
        // .yarn/unplugged/@typescript-<package>-npm-<version>-<hash>/node_modules/@typescript/<package>
        let prefix = format!("@typescript-{package}-npm-");
        for entry in by_rank(&dir.join(".yarn").join("unplugged"), &prefix) {
            add(&entry.join("node_modules").join("@typescript").join(package));
        }
    }
    found
}

fn manifest(package_dir: &Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(package_dir.join("package.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn package_version(package_dir: &Path) -> Option<(u64, u64, u64)> {
    parse_version(manifest(package_dir)?["version"].as_str()?)
}

fn is_stock_typescript(package_dir: &Path) -> bool {
    manifest(package_dir).is_some_and(|manifest| manifest["name"] == "typescript")
        && package_version(package_dir).is_some_and(|(major, _, _)| major >= 7)
}

/// `7.1.2` or `7.1.2-dev.20260101` as `(7, 1, 2)`.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+', '_']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// The store entries named `<prefix><version>...`, best first: the preferred
/// release, newest first, then the others, newest first.
fn by_rank(store: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(store) else {
        return Vec::new();
    };
    let mut ranked: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let version = parse_version(name.strip_prefix(prefix)?)?;
            let preferred = (version.0, version.1) == PREFERRED;
            Some(((preferred, version), entry.path()))
        })
        .collect();
    ranked.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    ranked.into_iter().map(|(_, path)| path).collect()
}

// --- The lib overlay ----------------------------------------------------------

/// Where overlays may live, most preferred first.
fn cache_roots() -> Vec<PathBuf> {
    if let Some(dir) = env::var_os("TSOVER_CACHE_DIR") {
        // An explicit choice: failing to use it is an error, not a fallback.
        return vec![PathBuf::from(dir)];
    }
    let mut roots = Vec::new();
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    if cfg!(target_os = "macos") {
        if let Some(home) = &home {
            roots.push(home.join("Library").join("Caches").join("tsover"));
        }
    } else if cfg!(windows) {
        if let Some(dir) = env::var_os("LOCALAPPDATA").filter(|dir| !dir.is_empty()) {
            roots.push(PathBuf::from(dir).join("tsover"));
        }
    } else if let Some(dir) = env::var_os("XDG_CACHE_HOME").filter(|dir| !dir.is_empty()) {
        roots.push(PathBuf::from(dir).join("tsover"));
    } else if let Some(home) = &home {
        roots.push(home.join(".cache").join("tsover"));
    }
    // Shared between users on some systems, so one directory per user.
    let user = env::var("USER")
        .or_else(|_| env::var("USERNAME"))
        .unwrap_or_default();
    let user: String = user
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .collect();
    let name = if user.is_empty() {
        "tsover".to_string()
    } else {
        format!("tsover-{user}")
    };
    roots.push(env::temp_dir().join(name));
    roots
}

fn stamp(path: &Path, hasher: &mut DefaultHasher) {
    match fs::metadata(path) {
        Ok(metadata) => {
            metadata.len().hash(hasher);
            metadata.modified().ok().hash(hasher);
        }
        Err(_) => 0u8.hash(hasher),
    }
}

/// Identifies the overlay for a compiler: its location, the size and time of
/// the files the overlay is made of, and what tsover adds to them.
fn overlay_key(compiler: &Path) -> io::Result<String> {
    fs::metadata(compiler)?;
    let mut hasher = DefaultHasher::new();
    compiler.hash(&mut hasher);
    stamp(compiler, &mut hasher);
    if let Some(dir) = compiler.parent() {
        let mut libs = lib_files(dir)?;
        libs.sort();
        for lib in &libs {
            lib.hash(&mut hasher);
            stamp(&dir.join(lib), &mut hasher);
        }
    }
    GLOBALS.hash(&mut hasher);
    env!("CARGO_PKG_VERSION").hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn lib_files(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("lib.") && name.ends_with(".d.ts") {
            names.push(name);
        }
    }
    Ok(names)
}

/// Makes `to` a hard link to `from`, or a copy when they are on different
/// file systems or the file system has no hard links.
fn link_or_copy(from: &Path, to: &Path) -> io::Result<()> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map(|_| ())
}

/// Puts the compiler's executable at `to`. On macOS that is a copy, which
/// APFS makes a clone sharing the original's blocks, and not a hard link: a
/// link made to or taken from a signed executable has the system check the
/// signature again on the launches that follow, of every link to that file,
/// and a package manager's store links one file into every project. While
/// links came and went, launches of the stock compiler took some fourteen
/// times as long and about one in three hundred was ended by SIGKILL.
fn place_executable(from: &Path, to: &Path) -> io::Result<()> {
    if cfg!(target_os = "macos") {
        if fs::copy(from, to).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(to);
    }
    link_or_copy(from, to)
}

/// Like [`link_or_copy`], but a symbolic link is good enough: the compiler
/// only reads these files.
fn link_lib(from: &Path, to: &Path) -> io::Result<()> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    if std::os::unix::fs::symlink(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map(|_| ())
}

fn build_overlay(compiler: &Path, target: &Path, key: &str) -> io::Result<()> {
    let source_dir = compiler.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "compiler has no parent directory")
    })?;
    fs::create_dir_all(target)?;
    // The executable must be a real file in the overlay: the compiler resolves
    // symlinks before looking for its libs.
    place_executable(compiler, &target.join(EXE_NAME))?;
    let mut marker = format!("{key}\n{}\n{}\n", compiler.display(), file_stamp(compiler));
    for name in lib_files(source_dir)? {
        let source = source_dir.join(&name);
        let destination = target.join(&name);
        if name == "lib.es5.d.ts" {
            let mut text = fs::read_to_string(&source)?;
            text.push_str("\n\n");
            text.push_str(GLOBALS);
            fs::write(&destination, text)?;
        } else {
            link_lib(&source, &destination)?;
        }
        // Each lib with its size, so a damaged overlay is told apart.
        marker.push_str(&format!("{name} {}\n", lib_entry(&destination, &name)?));
    }
    fs::write(target.join(MARKER), marker)
}

/// The size and modification time of a file, as text, or `missing`.
fn file_stamp(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_nanos());
            format!("{}:{modified}", metadata.len())
        }
        Err(_) => "missing".to_string(),
    }
}

/// Whether `overlay` is a finished overlay for `key`, with everything the
/// marker lists still in place: a lib file that went missing or changed
/// size gets the overlay rebuilt.
fn is_complete(overlay: &Path, key: &str) -> bool {
    let Ok(marker) = fs::read_to_string(overlay.join(MARKER)) else {
        return false;
    };
    let mut lines = marker.lines();
    if lines.next() != Some(key) {
        return false;
    }
    let (Some(compiler), Some(stamp)) = (lines.next(), lines.next()) else {
        return false;
    };
    if !executable_intact(overlay, Path::new(compiler), stamp) {
        return false;
    }
    lines.all(|line| {
        let Some((name, entry)) = line.rsplit_once(' ') else {
            return false;
        };
        let path = overlay.join(name);
        path.is_file() && lib_entry(&path, name).is_ok_and(|actual| actual == entry)
    })
}

/// What the marker records of a lib file: its size, and for the file tsover
/// patches, a digest of its contents too, since damage there need not
/// change the size.
fn lib_entry(path: &Path, name: &str) -> io::Result<String> {
    if name != "lib.es5.d.ts" {
        return Ok(fs::metadata(path)?.len().to_string());
    }
    let bytes = fs::read(path)?;
    // FNV-1a: no cryptography needed, only a different number for
    // different contents.
    let digest = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    Ok(format!("{}:{digest:016x}", bytes.len()))
}

/// Whether the overlay's executable is still the compiler it was made from,
/// whose [`file_stamp`] was `stamp`: of that size and, while the compiler is
/// unchanged, the same file (a hard link) or a copy that starts and ends with
/// the same bytes. An emptied, truncated or replaced executable gets the
/// overlay rebuilt, and so does a copy that cannot be run while the compiler
/// can (one restored from a cache without its permissions).
fn executable_intact(overlay: &Path, compiler: &Path, stamp: &str) -> bool {
    let exe = overlay.join(EXE_NAME);
    let Ok(copy) = fs::metadata(&exe) else {
        return false;
    };
    let size = stamp.split(':').next().and_then(|size| size.parse().ok());
    if !copy.is_file() || size != Some(copy.len()) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let runnable = |metadata: &fs::Metadata| metadata.permissions().mode() & 0o111 != 0;
        if !runnable(&copy) && fs::metadata(compiler).is_ok_and(|original| runnable(&original)) {
            return false;
        }
    }
    if file_stamp(compiler) != stamp {
        // Upgraded since: an overlay a running process still uses.
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(original) = fs::metadata(compiler) {
            if (copy.dev(), copy.ino()) == (original.dev(), original.ino()) {
                return true;
            }
        }
    }
    let ends = |path: &Path| -> io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        const SAMPLE: u64 = 64 * 1024;
        let mut file = fs::File::open(path)?;
        let mut bytes = Vec::new();
        (&mut file).take(SAMPLE).read_to_end(&mut bytes)?;
        file.seek(SeekFrom::Start(copy.len().saturating_sub(SAMPLE)))?;
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    matches!((ends(&exe), ends(compiler)), (Ok(a), Ok(b)) if a == b)
}

/// A name no other process or thread picks at the same time.
fn unique_name(key: &str, suffix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos());
    format!(
        ".{key}.{}.{nanos}.{}.{suffix}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn prepare_in(root: &Path, compiler: &Path, key: &str) -> io::Result<Upstream> {
    let overlay = root.join(key);
    let upstream = Upstream {
        exe: overlay.join(EXE_NAME),
        lib_dir: overlay.clone(),
    };
    // Works in a read-only cache that already has the overlay.
    if is_complete(&overlay, key) {
        return Ok(upstream);
    }

    fs::create_dir_all(root)?;
    let staging = root.join(unique_name(key, "tmp"));
    if let Err(error) = build_overlay(compiler, &staging, key) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    if fs::rename(&staging, &overlay).is_err() {
        if is_complete(&overlay, key) {
            // Another process finished first.
            let _ = fs::remove_dir_all(&staging);
            return Ok(upstream);
        }
        // Something broken is in the way: move it aside, then retry once.
        let aside = root.join(unique_name(key, "old"));
        let _ = fs::rename(&overlay, &aside);
        let renamed = fs::rename(&staging, &overlay);
        let _ = fs::remove_dir_all(&aside);
        if let Err(error) = renamed {
            let _ = fs::remove_dir_all(&staging);
            if !is_complete(&overlay, key) {
                return Err(error);
            }
        }
    }
    remove_stale(root, key);
    Ok(upstream)
}

/// Deletes what earlier runs left behind: overlays of a compiler that has
/// since been upgraded or removed, unless a process still uses them, and
/// staging directories of runs that died more than an hour ago. Best effort.
/// Overlays another tsover version made for a compiler that is still there are
/// left alone: they are in use. Anything not named the way tsover names its
/// directories is not tsover's and is never touched.
fn remove_stale(root: &Path, key: &str) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == key {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            // The lock of an overlay that is gone.
            if let Some(overlay) = lock_owner(&name) {
                if overlay != key && !root.join(overlay).exists() {
                    retire(root, overlay);
                }
            }
            continue;
        }
        if is_leftover_name(&name) {
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(3600));
            if old {
                let _ = fs::remove_dir_all(&path);
            }
            continue;
        }
        if !is_key(&name) {
            continue;
        }
        let Ok(marker) = fs::read_to_string(path.join(MARKER)) else {
            continue;
        };
        let mut lines = marker.lines().skip(1);
        let (Some(source), Some(stamp)) = (lines.next(), lines.next()) else {
            continue;
        };
        if file_stamp(Path::new(source)) != stamp {
            retire(root, &name);
        }
    }
}

/// Whether `name` is an overlay's: an [`overlay_key`].
fn is_key(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `name` is one [`unique_name`] made: `.<key>.<pid>.<nanos>.<n>.tmp`
/// or `.old`.
fn is_leftover_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    let [key, pid, nanos, counter, suffix] = parts[..] else {
        return false;
    };
    let number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    is_key(key)
        && number(pid)
        && number(nanos)
        && number(counter)
        && matches!(suffix, "tmp" | "old")
}

// --- Overlays in use ---------------------------------------------------------
//
// A process holds a shared lock on an overlay's lock file for as long as it
// runs. Deleting an overlay takes the exclusive lock first, so an overlay a
// running `--watch` or language server still reads is kept until it exits.

/// The lock file of the overlay `key`. It lives beside the overlay rather
/// than in it, so the overlay can be deleted while it is held.
fn lock_path(root: &Path, key: &str) -> PathBuf {
    root.join(format!(".{key}.lock"))
}

/// The overlay a lock file named `name` belongs to.
fn lock_owner(name: &str) -> Option<&str> {
    let key = name.strip_prefix('.')?.strip_suffix(".lock")?;
    is_key(key).then_some(key)
}

/// A shared lock on an overlay. `None` inside when the overlay cannot be
/// locked (a read-only cache, which nobody can delete from either, or a file
/// system without locks).
struct Lease {
    _file: Option<fs::File>,
}

/// Leases the overlay `key` in `root` and confirms that it is still a
/// finished overlay: a cleanup may have deleted it after it was found.
/// `None` if it is gone.
fn lease(root: &Path, key: &str) -> Option<Lease> {
    let path = lock_path(root, key);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .or_else(|_| fs::File::open(&path))
        .ok()
        .filter(|file| file.lock_shared().is_ok());
    is_complete(&root.join(key), key).then_some(Lease { _file: file })
}

/// Deletes the overlay `key` and its lock unless a process holds a lease on
/// it. The overlay is moved aside first, so nothing finds it by name while
/// it is half deleted.
fn retire(root: &Path, key: &str) {
    let path = lock_path(root, key);
    let Ok(lock) = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
    else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let overlay = root.join(key);
    let aside = root.join(unique_name(key, "old"));
    if fs::rename(&overlay, &aside).is_ok() {
        let _ = fs::remove_dir_all(&aside);
    } else {
        let _ = fs::remove_dir_all(&overlay);
    }
    let _ = fs::remove_file(&path);
}

/// Builds or finds the overlay for `compiler` in `root` and leases it. Also
/// deletes overlays that were kept because they were in use, once they no
/// longer are.
fn prepare_leased(root: &Path, compiler: &Path, key: &str) -> io::Result<(Upstream, Lease)> {
    // A second attempt covers an overlay deleted between finding and leasing.
    for _ in 0..2 {
        let upstream = prepare_in(root, compiler, key)?;
        if let Some(lease) = lease(root, key) {
            remove_stale(root, key);
            return Ok((upstream, lease));
        }
    }
    Err(io::Error::other("the overlay was deleted while in use"))
}

/// Leases held until the process exits.
static LEASES: std::sync::Mutex<Vec<Lease>> = std::sync::Mutex::new(Vec::new());

// --- Trusting the cache ----------------------------------------------------------
//
// The overlay holds the executable tsover runs, so a cache directory another
// user can write to would let them choose what runs. The temp directory
// fallback is shared between users on many systems and its name predictable.

/// Creates `root` (private to this user) if it is missing and checks that
/// nobody but this user or the superuser can change what is in it.
fn trusted_root(root: &Path) -> io::Result<()> {
    if !root.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(root)?;
    }
    check_ownership(root)
}

#[cfg(unix)]
fn check_ownership(root: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let me = unsafe { geteuid() };
    let refuse = |path: &Path, why: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} {why}", path.display()),
        ))
    };
    let trusted = |metadata: &fs::Metadata| metadata.uid() == me || metadata.uid() == 0;
    // A symbolic link someone else planted is refused before it is followed.
    if !trusted(&fs::symlink_metadata(root)?) {
        return refuse(root, "belongs to another user");
    }
    let real = fs::canonicalize(root)?;
    let metadata = fs::metadata(&real)?;
    if !metadata.is_dir() {
        return refuse(root, "is not a directory");
    }
    if !trusted(&metadata) {
        return refuse(&real, "belongs to another user");
    }
    // Group members are other users too: a CI runner's shared group, say.
    if metadata.mode() & 0o022 != 0 {
        return refuse(&real, "is writable by other users");
    }
    // Whoever can write to a parent can swap the directory for another,
    // unless the sticky bit (as on /tmp) stops them.
    for parent in real.ancestors().skip(1) {
        let metadata = fs::metadata(parent)?;
        if !trusted(&metadata) {
            return refuse(parent, "belongs to another user");
        }
        if metadata.mode() & 0o002 != 0 && metadata.mode() & 0o1000 == 0 {
            return refuse(parent, "is writable by every user");
        }
    }
    Ok(())
}

/// Windows keeps both the cache and the temp directory in the user's profile.
#[cfg(not(unix))]
fn check_ownership(_root: &Path) -> io::Result<()> {
    Ok(())
}

/// `fs::canonicalize` answers with a verbatim path on Windows (`\\?\D:\...`).
/// The compiler does not find its libraries when started under such a name,
/// and API clients name the same directory without the prefix.
#[cfg(windows)]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg(not(windows))]
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Returns the overlay for `compiler`, building it on first use.
pub fn prepare(compiler: &Path) -> Result<Upstream, String> {
    let compiler = fs::canonicalize(compiler)
        .map(without_verbatim_prefix)
        .map_err(|error| format!("cannot resolve {}: {error}", compiler.display()))?;
    let key = overlay_key(&compiler)
        .map_err(|error| format!("cannot read {}: {error}", compiler.display()))?;
    let mut failures = Vec::new();
    for root in cache_roots() {
        let prepared = trusted_root(&root).and_then(|()| prepare_leased(&root, &compiler, &key));
        match prepared {
            Ok((upstream, lease)) => {
                LEASES
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(lease);
                return Ok(upstream);
            }
            Err(error) => failures.push(format!("{}: {error}", root.display())),
        }
    }
    Err(format!(
        "cannot prepare the lib overlay for {} ({}). Set TSOVER_CACHE_DIR to a writable directory that only you can write to.",
        compiler.display(),
        failures.join("; ")
    ))
}

/// Finds the compiler and prepares its overlay.
pub fn locate() -> Result<Upstream, String> {
    prepare(&find_compiler()?)
}

/// The stock compiler tsover would make its overlay from, as it is: for
/// programs it compiles without tsover, which need no overlay.
pub fn find_stock_compiler() -> Result<PathBuf, String> {
    let compiler = find_compiler()?;
    fs::canonicalize(&compiler)
        .map(without_verbatim_prefix)
        .map_err(|error| format!("cannot resolve {}: {error}", compiler.display()))
}

/// A directory for what tsover remembers between runs, named `name`, in the
/// first cache directory that only this user can write to.
pub fn state_dir(name: &str) -> Option<PathBuf> {
    cache_roots()
        .into_iter()
        .find(|root| trusted_root(root).is_ok())
        .map(|root| root.join(name))
}

/// Whether `path` is one of the stock compiler's own files, or a file of an
/// overlay in a cache directory, which links to them: every overlay made
/// anywhere links them anew.
pub fn is_bundled_library(path: &Path) -> bool {
    static STOCK: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let stock = STOCK.get_or_init(|| Some(find_stock_compiler().ok()?.parent()?.to_path_buf()));
    stock
        .iter()
        .chain(&cache_roots())
        .any(|root| path.starts_with(root))
}

/// The lib directory of the compiler an overlay was made from, as its marker
/// records it. API clients know that directory, not the overlay.
pub fn stock_lib_dir(overlay: &Path) -> Option<PathBuf> {
    let marker = fs::read_to_string(overlay.join(MARKER)).ok()?;
    let compiler = marker.lines().nth(1)?;
    Path::new(compiler).parent().map(Path::to_path_buf)
}

/// The stock compiler an overlay was made from, as its marker records it:
/// the unmodified executable, which finds its own unpatched lib files. It
/// compiles programs that tsover has nothing to rewrite in, so that what
/// they print and write is the stock compiler's by construction.
pub fn stock_compiler(overlay: &Path) -> Option<PathBuf> {
    let marker = fs::read_to_string(overlay.join(MARKER)).ok()?;
    let compiler = PathBuf::from(marker.lines().nth(1)?);
    compiler.is_file().then_some(compiler)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    const EXE: &str = "tsc";

    fn temp(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("unit")
            .join("upstream")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    /// A fake stock platform package of TypeScript 7.1.2 in `dir`.
    fn platform_package_at(dir: &Path, marker: &str) -> PathBuf {
        platform_package_of(dir, "7.1.2", marker)
    }

    fn platform_package_of(dir: &Path, version: &str, marker: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"@typescript/{PACKAGE}","version":"{version}"}}"#),
        )
        .unwrap();
        let lib = dir.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join(EXE), marker).unwrap();
        fs::write(lib.join("lib.es5.d.ts"), "interface Array<T> {}").unwrap();
        fs::write(lib.join("lib.d.ts"), "/// <reference lib=\"es5\" />").unwrap();
        lib.join(EXE)
    }

    fn stock_typescript_at(dir: &Path, version: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"typescript","version":"{version}"}}"#),
        )
        .unwrap();
    }

    const PACKAGE: &str = "typescript-test-arch";

    #[test]
    fn node_names() {
        assert_eq!(node_os("macos"), "darwin");
        assert_eq!(node_os("windows"), "win32");
        assert_eq!(node_os("linux"), "linux");
        assert_eq!(node_arch("x86_64"), "x64");
        assert_eq!(node_arch("aarch64"), "arm64");
        assert_eq!(node_arch("arm"), "arm");
        assert_eq!(node_arch("loongarch64"), "loong64");
        assert!(platform_package().starts_with("typescript-"));
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(platform_package(), "typescript-darwin-arm64");
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("7.1.2"), Some((7, 1, 2)));
        assert_eq!(parse_version("7.1.2-dev.2026"), Some((7, 1, 2)));
        assert_eq!(parse_version("7.10.0_abc"), Some((7, 10, 0)));
        assert_eq!(parse_version("seven"), None);
    }

    #[test]
    fn npm_hoisted() {
        let root = temp("npm");
        let exe = platform_package_at(
            &root.join("node_modules/@typescript").join(PACKAGE),
            "stock",
        );
        // tsover's own binary, hoisted beside it.
        let own = root.join("node_modules/@tsover/typescript-test-arch/lib");
        fs::create_dir_all(&own).unwrap();
        assert_eq!(search(&own, PACKAGE, EXE), Some(exe.clone()));
        // A project directory deep below.
        let nested = root.join("packages/app/src");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(search(&nested, PACKAGE, EXE), Some(exe));
    }

    #[test]
    fn global_install_nests_dependencies() {
        let root = temp("global");
        let package = root.join("lib/node_modules/@tsover/typescript");
        let exe = platform_package_at(
            &package.join("node_modules/@typescript").join(PACKAGE),
            "stock",
        );
        let own = package.join("node_modules/@tsover/typescript-test-arch/lib");
        fs::create_dir_all(&own).unwrap();
        assert_eq!(search(&own, PACKAGE, EXE), Some(exe));
    }

    #[test]
    fn pnpm_sibling_wins_over_other_versions() {
        let root = temp("pnpm");
        let store = root.join("node_modules/.pnpm");
        // tsover's platform package, with its pinned stock dependency beside it.
        let tsover = store.join("@tsover+typescript-test-arch@1.0.0/node_modules");
        let own = tsover.join("@tsover/typescript-test-arch/lib");
        fs::create_dir_all(&own).unwrap();
        let pinned = platform_package_at(&tsover.join("@typescript").join(PACKAGE), "pinned");
        // Another project's newer compiler in the same store.
        platform_package_at(
            &store
                .join(format!(
                    "@typescript+{PACKAGE}@7.1.9/node_modules/@typescript"
                ))
                .join(PACKAGE),
            "other",
        );
        assert_eq!(search(&own, PACKAGE, EXE), Some(pinned));
    }

    #[test]
    fn pnpm_store_scan_prefers_the_supported_release() {
        let root = temp("pnpm-scan");
        let store = root.join("node_modules/.pnpm");
        let at = |version: &str| {
            platform_package_of(
                &store
                    .join(format!(
                        "@typescript+{PACKAGE}@{version}/node_modules/@typescript"
                    ))
                    .join(PACKAGE),
                version,
                version,
            )
        };
        at("7.0.5");
        at("7.1.2");
        let best = at("7.1.10");
        at("7.2.0");
        let project = root.join("app");
        fs::create_dir_all(&project).unwrap();
        assert_eq!(search(&project, PACKAGE, EXE), Some(best));
    }

    #[cfg(unix)]
    #[test]
    fn linked_typescript() {
        // pnpm links `typescript` out of a store the scan does not know about.
        let root = temp("linked");
        let real = root.join("store/typescript@7.1.2/node_modules");
        stock_typescript_at(&real.join("typescript"), "7.1.2");
        let exe = platform_package_at(&real.join("@typescript").join(PACKAGE), "stock");
        let project = root.join("packages/app");
        fs::create_dir_all(project.join("node_modules")).unwrap();
        std::os::unix::fs::symlink(
            real.join("typescript"),
            project.join("node_modules/typescript"),
        )
        .unwrap();
        assert_eq!(search(&project, PACKAGE, EXE), Some(exe));
    }

    #[test]
    fn typescript_5_is_ignored() {
        let root = temp("ts5");
        let typescript = root.join("node_modules/typescript");
        stock_typescript_at(&typescript, "5.9.3");
        platform_package_at(
            &typescript.join("node_modules/@typescript").join(PACKAGE),
            "stock",
        );
        assert_eq!(search(&root, PACKAGE, EXE), None);
        stock_typescript_at(&typescript, "7.1.2");
        assert!(search(&root, PACKAGE, EXE).is_some());
    }

    #[test]
    fn yarn_unplugged() {
        let root = temp("yarn");
        let unplugged = root.join(".yarn/unplugged");
        let own = unplugged
            .join("@tsover-typescript-test-arch-npm-1.0.0-0123456789/node_modules/@tsover/typescript-test-arch/lib");
        fs::create_dir_all(&own).unwrap();
        let exe = platform_package_at(
            &unplugged
                .join(format!(
                    "@typescript-{PACKAGE}-npm-7.1.2-abcdef0123/node_modules/@typescript"
                ))
                .join(PACKAGE),
            "stock",
        );
        assert_eq!(search(&own, PACKAGE, EXE), Some(exe));
    }

    #[test]
    fn bun_isolated_store() {
        let root = temp("bun");
        let exe = platform_package_at(
            &root
                .join(format!(
                    "node_modules/.bun/@typescript+{PACKAGE}@7.1.2/node_modules/@typescript"
                ))
                .join(PACKAGE),
            "stock",
        );
        assert_eq!(search(&root, PACKAGE, EXE), Some(exe));
    }

    #[test]
    fn another_release_found_first_does_not_shadow_a_supported_one() {
        // A hoisted 7.0 platform package, and the supported release in the
        // pnpm store further along.
        let root = temp("mixed");
        platform_package_of(
            &root.join("node_modules/@typescript").join(PACKAGE),
            "7.0.2",
            "old",
        );
        let supported = platform_package_at(
            &root
                .join(format!(
                    "node_modules/.pnpm/@typescript+{PACKAGE}@7.1.2/node_modules/@typescript"
                ))
                .join(PACKAGE),
            "stock",
        );
        assert_eq!(search(&root, PACKAGE, EXE), Some(supported));
        // With nothing supported anywhere, the closest is still used, and the
        // version check explains the problem.
        let alone = temp("mixed-alone");
        let old = platform_package_of(
            &alone.join("node_modules/@typescript").join(PACKAGE),
            "7.0.2",
            "old",
        );
        assert_eq!(search(&alone, PACKAGE, EXE), Some(old));
    }

    #[test]
    fn an_incomplete_store_entry_is_skipped() {
        let root = temp("pnpm-empty");
        let store = root.join("node_modules/.pnpm");
        // Ranked first, but its package was never extracted.
        fs::create_dir_all(store.join(format!(
            "@typescript+{PACKAGE}@7.1.9/node_modules/@typescript/{PACKAGE}"
        )))
        .unwrap();
        let complete = platform_package_at(
            &store
                .join(format!(
                    "@typescript+{PACKAGE}@7.1.2/node_modules/@typescript"
                ))
                .join(PACKAGE),
            "stock",
        );
        // A parent directory's compiler is not a reason to skip it either.
        let project = root.join("app");
        fs::create_dir_all(&project).unwrap();
        assert_eq!(search(&project, PACKAGE, EXE), Some(complete));
    }

    #[test]
    fn nothing_found() {
        let root = temp("empty");
        assert_eq!(search(&root, PACKAGE, EXE), None);
    }

    #[test]
    fn overlay_is_built_once_and_reused() {
        let root = temp("overlay");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        let first = prepare_in(&cache, &compiler, &key).unwrap();
        assert_eq!(fs::read_to_string(&first.exe).unwrap(), "v1");
        let es5 = fs::read_to_string(first.lib_dir.join("lib.es5.d.ts")).unwrap();
        assert!(es5.starts_with("interface Array<T> {}"));
        assert!(es5.contains("__tsover_add"));
        assert!(first.lib_dir.join("lib.d.ts").is_file());
        let second = prepare_in(&cache, &compiler, &key).unwrap();
        assert_eq!(first.exe, second.exe);
        // Nothing but the overlay is left in the cache.
        let names: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(&key)]);
    }

    #[test]
    fn concurrent_builders_agree() {
        let root = temp("race");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (barrier, cache, compiler, key) = (
                    barrier.clone(),
                    cache.clone(),
                    compiler.clone(),
                    key.clone(),
                );
                std::thread::spawn(move || {
                    barrier.wait();
                    prepare_in(&cache, &compiler, &key).map(|upstream| upstream.exe)
                })
            })
            .collect();
        for handle in handles {
            let exe = handle.join().unwrap().unwrap();
            assert_eq!(fs::read_to_string(exe).unwrap(), "v1");
        }
        assert!(is_complete(&cache.join(&key), &key));
        let leftovers = fs::read_dir(&cache)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_name() != key.as_str())
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn broken_overlay_is_replaced() {
        let root = temp("broken");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        // An overlay that lost its executable, and one that was never finished.
        fs::create_dir_all(cache.join(&key)).unwrap();
        fs::write(cache.join(&key).join("lib.es5.d.ts"), "").unwrap();
        let upstream = prepare_in(&cache, &compiler, &key).unwrap();
        assert_eq!(fs::read_to_string(upstream.exe).unwrap(), "v1");
        assert!(is_complete(&cache.join(&key), &key));
    }

    #[test]
    fn damaged_overlay_is_rebuilt() {
        let root = temp("damaged");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        let overlay = prepare_in(&cache, &compiler, &key).unwrap().lib_dir;
        // The executable survives, a lib goes missing.
        fs::remove_file(overlay.join("lib.es5.d.ts")).unwrap();
        assert!(!is_complete(&overlay, &key));
        prepare_in(&cache, &compiler, &key).unwrap();
        assert!(fs::read_to_string(overlay.join("lib.es5.d.ts"))
            .unwrap()
            .contains("__tsover_add"));
        // Or comes back short.
        fs::write(overlay.join("lib.es5.d.ts"), "interface Array<T> {}").unwrap();
        prepare_in(&cache, &compiler, &key).unwrap();
        assert!(fs::read_to_string(overlay.join("lib.es5.d.ts"))
            .unwrap()
            .contains("__tsover_add"));
        assert!(is_complete(&overlay, &key));
        // Or is damaged without changing size.
        let patched = fs::read_to_string(overlay.join("lib.es5.d.ts")).unwrap();
        let damaged = patched.replacen("__tsover_add", "__tsover_adX", 1);
        fs::write(overlay.join("lib.es5.d.ts"), &damaged).unwrap();
        assert!(!is_complete(&overlay, &key));
        prepare_in(&cache, &compiler, &key).unwrap();
        assert_eq!(
            fs::read_to_string(overlay.join("lib.es5.d.ts")).unwrap(),
            patched
        );
    }

    /// A new hard link to a signed executable has macOS check its signature
    /// again on the launches that follow, of every link to it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_overlays_executable_is_no_link_to_the_compilers() {
        use std::os::unix::fs::MetadataExt;
        let root = temp("exe-clone");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let links = fs::metadata(&compiler).unwrap().nlink();
        let upstream = prepare_in(
            &root.join("cache"),
            &compiler,
            &overlay_key(&compiler).unwrap(),
        )
        .unwrap();
        assert_eq!(fs::metadata(&compiler).unwrap().nlink(), links);
        assert_ne!(
            fs::metadata(&upstream.exe).unwrap().ino(),
            fs::metadata(&compiler).unwrap().ino()
        );
        assert_eq!(fs::read_to_string(&upstream.exe).unwrap(), "v1");
    }

    #[test]
    fn a_damaged_executable_is_replaced() {
        let root = temp("damaged-exe");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        let overlay = prepare_in(&cache, &compiler, &key).unwrap().lib_dir;
        // Emptied, or replaced by another file of the same size. Replacing
        // the file, not writing through it, leaves a hard-linked compiler be.
        for replacement in ["", "v2"] {
            fs::remove_file(overlay.join(EXE_NAME)).unwrap();
            fs::write(overlay.join(EXE_NAME), replacement).unwrap();
            assert!(!is_complete(&overlay, &key), "{replacement:?}");
            let upstream = prepare_in(&cache, &compiler, &key).unwrap();
            assert_eq!(fs::read_to_string(&upstream.exe).unwrap(), "v1");
            assert!(is_complete(&overlay, &key));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_without_its_execute_bit_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("exe-mode");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        let overlay = prepare_in(&cache, &compiler, &key).unwrap().lib_dir;
        // An identical copy, restored without its permissions.
        fs::remove_file(overlay.join(EXE_NAME)).unwrap();
        fs::write(overlay.join(EXE_NAME), "v1").unwrap();
        fs::set_permissions(overlay.join(EXE_NAME), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_complete(&overlay, &key));
        let upstream = prepare_in(&cache, &compiler, &key).unwrap();
        let mode = fs::metadata(&upstream.exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "{mode:o}");
        assert!(is_complete(&overlay, &key));
    }

    #[test]
    fn upgrade_in_place_gets_a_new_overlay() {
        let root = temp("upgrade");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let old_key = overlay_key(&compiler).unwrap();
        prepare_in(&cache, &compiler, &old_key).unwrap();
        // A package manager writes a new file over the old one.
        std::thread::sleep(Duration::from_millis(20));
        fs::remove_file(&compiler).unwrap();
        fs::write(&compiler, "v2, which is longer").unwrap();
        let new_key = overlay_key(&compiler).unwrap();
        assert_ne!(old_key, new_key);
        let upstream = prepare_in(&cache, &compiler, &new_key).unwrap();
        assert_eq!(
            fs::read_to_string(upstream.exe).unwrap(),
            "v2, which is longer"
        );
        // The superseded overlay is gone.
        assert!(!cache.join(&old_key).exists());

        // A lib file changing alone also counts.
        let lib = compiler.parent().unwrap().join("lib.d.ts");
        fs::write(&lib, "/// changed, and longer than before").unwrap();
        assert_ne!(overlay_key(&compiler).unwrap(), new_key);
    }

    #[test]
    fn overlays_of_other_tsover_versions_are_kept() {
        // Another tsover version made its own overlay of the same, unchanged
        // compiler, and may be using it right now.
        let root = temp("other-version");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let other = prepare_in(&cache, &compiler, "0000000000000000").unwrap();
        let key = overlay_key(&compiler).unwrap();
        prepare_in(&cache, &compiler, &key).unwrap();
        assert!(is_complete(&other.lib_dir, "0000000000000000"));
    }

    #[test]
    fn overlay_of_a_removed_compiler_is_deleted() {
        let root = temp("removed");
        let cache = root.join("cache");
        let gone = platform_package_at(&root.join("gone"), "old");
        let gone_key = overlay_key(&gone).unwrap();
        prepare_in(&cache, &gone, &gone_key).unwrap();
        fs::remove_dir_all(root.join("gone")).unwrap();
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let key = overlay_key(&compiler).unwrap();
        prepare_in(&cache, &compiler, &key).unwrap();
        assert!(!cache.join(&gone_key).exists());
    }

    #[test]
    fn leftovers_are_recognised_by_name() {
        assert!(is_leftover_name(&unique_name("0123456789abcdef", "tmp")));
        assert!(is_leftover_name(&unique_name("0123456789abcdef", "old")));
        for name in [
            ".backup.old",
            ".draft.tmp",
            ".0123456789abcdef.1.2.3.bak",
            ".0123456789abcdef.x.2.3.tmp",
            "0123456789abcdef.1.2.3.tmp",
            ".0123456789abcdeg.1.2.3.tmp",
        ] {
            assert!(!is_leftover_name(name), "{name}");
        }
    }

    /// Makes a directory two hours old.
    fn age(dir: &Path) {
        let mut options = fs::OpenOptions::new();
        #[cfg(windows)]
        {
            // FILE_FLAG_BACKUP_SEMANTICS opens a directory.
            std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0200_0000);
            options.write(true);
        }
        #[cfg(not(windows))]
        options.read(true);
        let two_hours_ago = SystemTime::now() - Duration::from_secs(7200);
        options
            .open(dir)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
    }

    #[test]
    fn cleanup_keeps_what_tsover_did_not_make() {
        let root = temp("foreign");
        let cache = root.join("cache");
        // Hidden directories that look like leftovers, an overlay-like name
        // with a marker that is not tsover's, and a real leftover. All old.
        let foreign = [".backup.old", ".draft.tmp", "not-an-overlay"];
        for name in foreign {
            fs::create_dir_all(cache.join(name)).unwrap();
            fs::write(cache.join(name).join("file"), "keep").unwrap();
        }
        fs::write(cache.join("not-an-overlay").join(MARKER), "x\n/gone\n0:0\n").unwrap();
        let leftover = cache.join(unique_name("0123456789abcdef", "tmp"));
        fs::create_dir_all(&leftover).unwrap();
        for name in foreign {
            age(&cache.join(name));
        }
        age(&leftover);

        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let key = overlay_key(&compiler).unwrap();
        prepare_in(&cache, &compiler, &key).unwrap();
        for name in foreign {
            assert_eq!(
                fs::read_to_string(cache.join(name).join("file")).unwrap(),
                "keep"
            );
        }
        assert!(!leftover.exists());
    }

    #[test]
    fn an_overlay_in_use_survives_an_upgrade() {
        let root = temp("in-use");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let old_key = overlay_key(&compiler).unwrap();
        // A watch process is running on the old overlay.
        let (watching, lease) = prepare_leased(&cache, &compiler, &old_key).unwrap();

        std::thread::sleep(Duration::from_millis(20));
        fs::remove_file(&compiler).unwrap();
        fs::write(&compiler, "v2, which is longer").unwrap();
        let new_key = overlay_key(&compiler).unwrap();
        prepare_leased(&cache, &compiler, &new_key).unwrap();
        assert!(is_complete(&watching.lib_dir, &old_key));
        assert_eq!(fs::read_to_string(&watching.exe).unwrap(), "v1");

        // Once it exits, the next run cleans up, the lock too.
        drop(lease);
        prepare_leased(&cache, &compiler, &new_key).unwrap();
        let mut names: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, vec![format!(".{new_key}.lock"), new_key]);
    }

    #[test]
    fn a_lease_on_a_deleted_overlay_fails() {
        let root = temp("lease-gone");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        let upstream = prepare_in(&cache, &compiler, &key).unwrap();
        fs::remove_dir_all(&upstream.lib_dir).unwrap();
        assert!(lease(&cache, &key).is_none());
        // Leasing through the front door builds it again.
        let (upstream, _lease) = prepare_leased(&cache, &compiler, &key).unwrap();
        assert!(is_complete(&upstream.lib_dir, &key));
    }

    #[cfg(unix)]
    #[test]
    fn a_cache_others_can_write_to_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("trust");
        let mode = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };

        // A missing cache is created private.
        let fresh = root.join("fresh/cache");
        trusted_root(&fresh).unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let open = root.join("open");
        fs::create_dir(&open).unwrap();
        mode(&open, 0o777);
        assert!(trusted_root(&open).is_err());
        mode(&open, 0o770);
        assert!(trusted_root(&open).is_err());

        // Under a parent everyone can write to, only the sticky bit protects
        // the cache from being swapped.
        let shared = root.join("shared");
        fs::create_dir_all(shared.join("cache")).unwrap();
        mode(&shared, 0o777);
        let refused = trusted_root(&shared.join("cache"));
        mode(&shared, 0o1777);
        let sticky = trusted_root(&shared.join("cache"));
        mode(&shared, 0o755);
        mode(&open, 0o755);
        assert!(refused.is_err());
        sticky.unwrap();

        // The user's own symbolic link is fine.
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("fresh/cache"), &link).unwrap();
        trusted_root(&link).unwrap();
        let file = root.join("file");
        fs::write(&file, "").unwrap();
        assert!(trusted_root(&file).is_err());
    }

    #[test]
    fn complete_overlay_in_a_read_only_cache() {
        let root = temp("read-only");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let cache = root.join("cache");
        let key = overlay_key(&compiler).unwrap();
        prepare_in(&cache, &compiler, &key).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
            let result = prepare_in(&cache, &compiler, &key);
            // A cache that cannot take a new overlay fails cleanly.
            let other = platform_package_at(&root.join("other"), "v2");
            let other_key = overlay_key(&other).unwrap();
            let failed = prepare_in(&cache, &other, &other_key);
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(result.is_ok());
            assert!(failed.is_err());
        }
    }

    #[test]
    fn a_failed_build_leaves_nothing_behind() {
        let root = temp("failed");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let key = overlay_key(&compiler).unwrap();
        // The compiler disappears between finding it and linking it.
        fs::remove_file(&compiler).unwrap();
        let cache = root.join("cache");
        assert!(prepare_in(&cache, &compiler, &key).is_err());
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
    }

    #[test]
    fn a_compiler_without_libs_still_gets_an_overlay() {
        let root = temp("no-libs");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        fs::remove_file(compiler.parent().unwrap().join("lib.es5.d.ts")).unwrap();
        let key = overlay_key(&compiler).unwrap();
        let upstream = prepare_in(&root.join("cache"), &compiler, &key).unwrap();
        assert!(upstream.exe.is_file());
    }

    #[test]
    fn cache_roots_fall_back_to_temp() {
        let roots = cache_roots();
        if env::var_os("TSOVER_CACHE_DIR").is_none() {
            assert!(roots.last().unwrap().starts_with(env::temp_dir()));
        }
    }

    #[test]
    fn the_overlay_knows_the_stock_lib_dir() {
        let root = temp("stock-lib-dir");
        let compiler = platform_package_at(&root.join("compiler"), "v1");
        let key = overlay_key(&compiler).unwrap();
        let overlay = prepare_in(&root.join("cache"), &compiler, &key).unwrap();
        assert_eq!(
            stock_lib_dir(&overlay.lib_dir).as_deref(),
            compiler.parent()
        );
        assert_eq!(stock_lib_dir(&root), None);
    }
}
