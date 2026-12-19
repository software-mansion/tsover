//! Which build info still describes the outputs in a directory.
//!
//! Build info says which outputs are current, but outputs can be written
//! by something that does not touch it: a compilation of the same config,
//! or a build of another config that compiles the same sources into the same
//! place. tsover never deletes build info for that (it could be any file the
//! user named); it notes instead, per output directory in its own state,
//! which build infos describe what is there, and builds trust their own
//! build info only while it is noted for every directory they write to.
//!
//! A directory with no notes at all was never written by tsover since
//! these notes exist, and its build info is trusted as before.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cli;
use crate::upstream;

/// Where the notes for the output directory `root` are kept.
fn notes(root: &Path) -> Option<PathBuf> {
    let mut key = cli::normalize_path(root);
    if cfg!(windows) {
        key = key.to_lowercase();
    }
    Some(upstream::state_dir("writers")?.join(format!("{:016x}", hash(&key))))
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The note of `build_info` in a directory's notes.
fn note_of(notes: &Path, build_info: &str) -> PathBuf {
    notes.join(format!("{:016x}", hash(build_info)))
}

/// Build info as it is now: its size and modification time.
fn stamp(build_info: &str) -> Option<String> {
    let metadata = fs::metadata(build_info).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    Some(format!("{} {}", metadata.len(), modified.as_nanos()))
}

/// Whether `build_info`, as it is now, still describes the outputs it
/// calls current in every one of `roots`.
pub fn trusts(roots: &[PathBuf], build_info: &str) -> bool {
    roots.iter().all(|root| {
        let Some(notes) = notes(root).filter(|notes| notes.is_dir()) else {
            return true;
        };
        let noted = fs::read_to_string(note_of(&notes, build_info)).ok();
        let first = noted.as_deref().and_then(|text| text.lines().next());
        first.is_some() && first.map(str::to_string) == stamp(build_info)
    })
}

/// Notes that `build_info` now describes the outputs in `roots`, compiled
/// from `sources`. Build infos of other configs that compile any of the same
/// sources into the same place no longer do.
pub fn committed(roots: &[PathBuf], build_info: &str, sources: &[String]) {
    let Some(stamp) = stamp(build_info) else {
        return unfinished(roots, build_info);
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

/// Notes that the outputs in `roots` were replaced by a compilation, which
/// keeps no build info: no build info describes them any more.
pub fn replaced(roots: &[PathBuf]) {
    for notes in roots.iter().filter_map(|root| notes(root)) {
        forget_all(&notes);
        let _ = fs::create_dir_all(&notes);
    }
}

/// Notes that the stock compiler may have replaced the outputs in `roots`:
/// no build info of tsover's describes them any more. Directories tsover
/// never wrote to have nothing to note.
pub fn overwritten(roots: &[PathBuf]) {
    for notes in roots.iter().filter_map(|root| notes(root)) {
        forget_all(&notes);
    }
}

fn forget_all(notes: &Path) {
    for entry in fs::read_dir(notes).into_iter().flatten().flatten() {
        let _ = fs::remove_file(entry.path());
    }
}

/// Notes that a build of `build_info` began replacing outputs in `roots`
/// and did not finish: the build info no longer describes them.
pub fn unfinished(roots: &[PathBuf], build_info: &str) {
    for notes in roots.iter().filter_map(|root| notes(root)) {
        let _ = fs::remove_file(note_of(&notes, build_info));
        let _ = fs::create_dir_all(&notes);
    }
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
        assert!(trusts(&roots, &x), "nothing noted yet");
        committed(&roots, &y, &sources);
        committed(&roots, &x, &sources);
        assert!(trusts(&roots, &x));
        assert!(!trusts(&roots, &y));
        replaced(&roots);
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
        unfinished(&roots, &a);
        assert!(!trusts(&roots, &a) && trusts(&roots, &b));
        fs::remove_dir_all(directory).unwrap();
    }
}
