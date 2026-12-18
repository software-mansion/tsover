//! Locates the unmodified native TypeScript compiler and prepares the lib
//! overlay that makes tsover's declarations part of every program.
//!
//! The native compiler looks for its `lib.*.d.ts` files next to its own
//! executable. The overlay is a private directory holding a link to that
//! executable and the lib files, with tsover's declarations appended to
//! `lib.es5.d.ts`. Nothing inside the compiler changes.

use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

/// Declarations appended to `lib.es5.d.ts`.
pub const GLOBALS: &str = include_str!("globals.d.ts");

const EXE_NAME: &str = if cfg!(windows) { "tsc.exe" } else { "tsc" };

pub struct Upstream {
    /// The compiler executable inside the overlay.
    pub exe: PathBuf,
    /// Where the overlay's lib files live.
    pub lib_dir: PathBuf,
}

fn platform_package() -> String {
    let platform = match env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("typescript-{platform}-{arch}")
}

fn ancestors_with_node_modules(start: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    start
        .ancestors()
        .filter(|dir| dir.file_name().is_none_or(|name| name != "node_modules"))
        .map(|dir| dir.join("node_modules"))
}

/// Finds the stock compiler executable.
///
/// Order: `TSOVER_TSC`, an `upstream` directory shipped next to this binary,
/// then the platform package of an installed `typescript` 7 in `node_modules`.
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
    let mut starts = Vec::new();
    if let Some(dir) = &own_dir {
        starts.push(dir.clone());
    }
    if let Ok(cwd) = env::current_dir() {
        starts.push(cwd);
    }
    for start in &starts {
        for node_modules in ancestors_with_node_modules(start) {
            let candidates = [
                node_modules.join("@typescript").join(&package),
                // pnpm keeps a package's dependencies beside it, not above it.
                node_modules
                    .join("typescript")
                    .join("node_modules")
                    .join("@typescript")
                    .join(&package),
            ];
            for candidate in candidates {
                let exe = candidate.join("lib").join(EXE_NAME);
                if exe.is_file() {
                    return Ok(exe);
                }
            }
            // pnpm's virtual store: node_modules/.pnpm/@typescript+<package>@<version>/...
            if let Ok(entries) = fs::read_dir(node_modules.join(".pnpm")) {
                let prefix = format!("@typescript+{package}@");
                let mut matches: Vec<PathBuf> = entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
                    .map(|entry| {
                        entry
                            .path()
                            .join("node_modules")
                            .join("@typescript")
                            .join(&package)
                            .join("lib")
                            .join(EXE_NAME)
                    })
                    .filter(|exe| exe.is_file())
                    .collect();
                matches.sort();
                if let Some(exe) = matches.pop() {
                    return Ok(exe);
                }
            }
        }
    }

    Err(format!(
        "could not find the native TypeScript compiler (@typescript/{package}). \
         Install typescript@7.1 next to tsover, or point TSOVER_TSC at its `tsc` executable."
    ))
}

fn cache_root() -> PathBuf {
    if let Some(dir) = env::var_os("TSOVER_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    if cfg!(target_os = "macos") {
        if let Some(home) = &home {
            return home.join("Library").join("Caches").join("tsover");
        }
    }
    if cfg!(windows) {
        if let Some(dir) = env::var_os("LOCALAPPDATA") {
            return PathBuf::from(dir).join("tsover");
        }
    }
    if let Some(dir) = env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(dir).join("tsover");
    }
    match home {
        Some(home) => home.join(".cache").join("tsover"),
        None => env::temp_dir().join("tsover"),
    }
}

fn overlay_key(compiler: &Path) -> io::Result<String> {
    let metadata = fs::metadata(compiler)?;
    let mut hasher = DefaultHasher::new();
    compiler.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    metadata.modified().ok().hash(&mut hasher);
    GLOBALS.hash(&mut hasher);
    env!("CARGO_PKG_VERSION").hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn link_or_copy(from: &Path, to: &Path) -> io::Result<()> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map(|_| ())
}

fn build_overlay(compiler: &Path, target: &Path) -> io::Result<()> {
    let source_dir = compiler.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "compiler has no parent directory")
    })?;
    fs::create_dir_all(target)?;
    // The executable must be a real file in the overlay: the compiler resolves
    // symlinks before looking for its libs.
    link_or_copy(compiler, &target.join(EXE_NAME))?;
    for entry in fs::read_dir(source_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if !(name_text.starts_with("lib.") && name_text.ends_with(".d.ts")) {
            continue;
        }
        let destination = target.join(&name);
        if name_text == "lib.es5.d.ts" {
            let mut text = fs::read_to_string(entry.path())?;
            text.push_str("\n\n");
            text.push_str(GLOBALS);
            fs::write(destination, text)?;
        } else {
            link_or_copy(&entry.path(), &destination)?;
        }
    }
    Ok(())
}

/// Returns the overlay for `compiler`, building it on first use.
pub fn prepare(compiler: &Path) -> Result<Upstream, String> {
    let compiler = fs::canonicalize(compiler)
        .map_err(|error| format!("cannot resolve {}: {error}", compiler.display()))?;
    let key = overlay_key(&compiler).map_err(|error| error.to_string())?;
    let root = cache_root();
    let overlay = root.join(&key);
    let exe = overlay.join(EXE_NAME);

    if !overlay.join("lib.es5.d.ts").is_file() || !exe.is_file() {
        // Build beside the final location and rename, so that concurrent
        // invocations never observe a half-written overlay.
        let staging = root.join(format!("{key}.{}.tmp", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        build_overlay(&compiler, &staging).map_err(|error| {
            format!("cannot prepare lib overlay in {}: {error}", root.display())
        })?;
        if fs::rename(&staging, &overlay).is_err() {
            // Someone else won the race, or a stale overlay is in the way.
            if !exe.is_file() {
                let _ = fs::remove_dir_all(&overlay);
                fs::rename(&staging, &overlay).map_err(|error| {
                    format!(
                        "cannot install lib overlay at {}: {error}",
                        overlay.display()
                    )
                })?;
            } else {
                let _ = fs::remove_dir_all(&staging);
            }
        }
    }

    Ok(Upstream {
        exe,
        lib_dir: overlay,
    })
}

/// Finds the compiler and prepares its overlay.
pub fn locate() -> Result<Upstream, String> {
    prepare(&find_compiler()?)
}
