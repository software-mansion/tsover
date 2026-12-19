//! Which build info still describes the outputs in a directory.
//!
//! Build info says which outputs are current, but outputs can be written
//! by something that does not touch it: a compilation of the same config,
//! the stock compiler, or a build of another config that compiles the same
//! sources into the same place. tsover never deletes build info for that (it
//! could be any file the user named); it notes instead, per output directory
//! in its own state, which build infos describe what is there, and builds
//! trust their own build info only while it is noted, as it is now, for
//! every directory they write to. Anything else, notes that are gone, never
//! written or kept elsewhere, a directory reached another way, is no reason
//! to trust it, and the project is built again.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli;
use crate::cli::handover;
use crate::upstream;

/// Where the notes for the output directory `root` are kept: by its real
/// path, so that every way to it has the same notes.
fn notes(root: &Path) -> Option<PathBuf> {
    Some(upstream::state_dir("writers")?.join(format!("{:016x}", hash(&real(root)))))
}

/// `path` with the links of the part of it that is there resolved: the
/// same for every way to one place, there or not yet.
fn real(path: &Path) -> String {
    let mut key = path
        .ancestors()
        .find_map(|existing| {
            let real = fs::canonicalize(existing).ok()?;
            let rest = path.strip_prefix(existing).ok()?;
            Some(real.join(rest))
        })
        .map_or_else(
            || cli::normalize_path(path),
            |real| cli::normalize_path(&real),
        );
    if cfg!(windows) {
        key = key.to_lowercase();
    }
    key
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The note of `build_info` in a directory's notes.
fn note_of(notes: &Path, build_info: &str) -> PathBuf {
    notes.join(format!("{:016x}", hash(&real(Path::new(build_info)))))
}

/// Build info as it is now: which file it is, its size and modification
/// time. A change of its permissions alone changes nothing it says.
fn stamp(build_info: &str) -> Option<String> {
    let metadata = fs::metadata(build_info).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "{}.{}.{}",
        handover::inode(&metadata),
        metadata.len(),
        modified.as_nanos()
    ))
}

/// Whether `build_info`, as it is now, is noted to describe the outputs it
/// calls current in every one of `roots`.
pub fn trusts(roots: &[PathBuf], build_info: &str) -> bool {
    let stamp = stamp(build_info);
    stamp.is_some()
        && roots.iter().all(|root| {
            let Some(notes) = notes(root) else {
                return false;
            };
            let noted = fs::read_to_string(note_of(&notes, build_info)).ok();
            noted.as_deref().and_then(|text| text.lines().next()) == stamp.as_deref()
        })
}

/// Notes that `build_info` now describes the outputs in `roots`, compiled
/// from `sources`. Build infos of other configs that compile any of the same
/// sources into the same place no longer do. Notes that cannot be written
/// leave the build info untrusted.
pub fn committed(roots: &[PathBuf], build_info: &str, sources: &[String]) {
    let Some(stamp) = stamp(build_info) else {
        let _ = unfinished(roots, build_info);
        return;
    };
    let sources: HashSet<&str> = sources.iter().map(String::as_str).collect();
    for notes in roots.iter().filter_map(|root| notes(root)) {
        if fs::create_dir_all(&notes).is_err() {
            continue;
        }
        let own = note_of(&notes, build_info);
        for entry in fs::read_dir(&notes).into_iter().flatten().flatten() {
            let path = entry.path();
            let overlaps = path != own
                && fs::read_to_string(&path)
                    .is_ok_and(|text| text.lines().skip(2).any(|line| sources.contains(line)));
            if overlaps {
                let _ = fs::remove_file(path);
            }
        }
        let mut text = format!("{stamp}\n{build_info}\n");
        for source in &sources {
            text.push_str(source);
            text.push('\n');
        }
        let _ = fs::write(own, text);
    }
}

/// Notes that the outputs in `roots` were replaced by something that keeps
/// no build info of tsover's: none describes them any more. An error when
/// that cannot be noted, and the outputs must stay as they are.
pub fn replaced(roots: &[PathBuf]) -> Result<(), String> {
    for notes in roots.iter().filter_map(|root| notes(root)) {
        let entries = match fs::read_dir(&notes) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(cannot_note(&notes, error)),
        };
        for entry in entries {
            let removed = entry.and_then(|entry| fs::remove_file(entry.path()));
            removed.map_err(|error| cannot_note(&notes, error))?;
        }
    }
    Ok(())
}

/// Notes that a build of `build_info` began replacing outputs in `roots`
/// and did not finish: the build info no longer describes them. An error
/// when that cannot be noted.
pub fn unfinished(roots: &[PathBuf], build_info: &str) -> Result<(), String> {
    for notes in roots.iter().filter_map(|root| notes(root)) {
        match fs::remove_file(note_of(&notes, build_info)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(cannot_note(&notes, error));
            }
            _ => {}
        }
    }
    Ok(())
}

fn cannot_note(notes: &Path, error: io::Error) -> String {
    format!(
        "cannot note in {} that build info no longer describes its outputs: {error}",
        notes.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build info file of its own, in a directory of its own.
    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("tsover-writers-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn a_build_of_the_same_sources_takes_the_outputs_over() {
        let directory = scratch("same");
        let out = directory.join("out");
        let [x, y] = ["x", "y"].map(|name| {
            let path = cli::normalize_path(&directory.join(format!("{name}.tsbuildinfo")));
            fs::write(&path, name).unwrap();
            path
        });
        let sources = ["/a.ts".to_string()];
        let roots = [out];
        assert!(!trusts(&roots, &x), "nothing noted yet");
        committed(&roots, &y, &sources);
        committed(&roots, &x, &sources);
        assert!(trusts(&roots, &x));
        assert!(!trusts(&roots, &y));
        replaced(&roots).unwrap();
        assert!(!trusts(&roots, &x));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn builds_of_other_sources_share_a_directory() {
        let directory = scratch("shared");
        let roots = [directory.join("dist")];
        let [a, b] = ["a", "b"].map(|name| {
            let path = cli::normalize_path(&directory.join(format!("{name}.tsbuildinfo")));
            fs::write(&path, name).unwrap();
            committed(&roots, &path, &[format!("/{name}.ts")]);
            path
        });
        assert!(trusts(&roots, &a) && trusts(&roots, &b));
        unfinished(&roots, &a).unwrap();
        assert!(!trusts(&roots, &a) && trusts(&roots, &b));
        fs::remove_dir_all(directory).unwrap();
    }
}
