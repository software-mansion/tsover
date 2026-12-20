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
use std::collections::{HashMap, HashSet};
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

/// The first word of a note, which changes with its form.
const NOTE_FORM: &str = "2";

/// Whether `build_info`, as it is now, is noted to describe the outputs it
/// calls current in every one of `roots`, and they are as it left them:
/// every output it noted is the file it wrote, whoever wrote there since,
/// with whichever cache. A source or config that changed while keeping a
/// time no later than the build info's, which the compiler takes for no
/// change, makes it untrusted too.
pub fn trusts(roots: &[PathBuf], build_info: &str) -> bool {
    let Some(stamp) = stamp(build_info) else {
        return false;
    };
    let built = fs::metadata(build_info)
        .and_then(|metadata| metadata.modified())
        .ok();
    roots.iter().all(|root| {
        let Some(notes) = notes(root) else {
            return false;
        };
        let Ok(text) = fs::read_to_string(note_of(&notes, build_info)) else {
            return false;
        };
        let mut lines = text.lines();
        if lines.next() != Some(&format!("{NOTE_FORM} {stamp}")) {
            return false;
        }
        lines
            .skip(1)
            .all(|line| match line.splitn(3, '\t').collect::<Vec<_>>()[..] {
                ["out", then, file] => handover::seen("readFile", Path::new(file)) == then,
                ["src" | "cfg", then, file] => {
                    handover::seen("readFile", Path::new(file)) == then
                        || newer_than(Path::new(file), built)
                }
                _ => false,
            })
    })
}

/// Whether `file` was modified after `time`: a change the compiler sees.
fn newer_than(file: &Path, time: Option<SystemTime>) -> bool {
    let modified = fs::metadata(file)
        .and_then(|metadata| metadata.modified())
        .ok();
    matches!((modified, time), (Some(modified), Some(time)) if modified > time)
}

/// Notes that `build_info` now describes the outputs in `roots`: those it
/// noted before and those among `written` in them, each as it is now,
/// compiled from `sources` with `configs`, each as the build read it
/// (`read`, [`handover::seen`] just before it was first read) or else as it
/// is now. A source or config that changed while it was built is then one
/// the build info does not describe. Build infos of other configs whose
/// notes name any of the same outputs or sources no longer do; configs they
/// share, as those extending one base do, are no such overlap. An error
/// when that cannot be noted: the build info is then untrusted.
pub fn committed(
    roots: &[PathBuf],
    build_info: &str,
    sources: &[String],
    configs: &[String],
    read: &HashMap<String, String>,
    written: &[String],
) -> Result<(), String> {
    let Some(stamp) = stamp(build_info) else {
        return unfinished(roots, build_info);
    };
    for root in roots {
        let Some(notes) = notes(root) else {
            continue;
        };
        fs::create_dir_all(&notes).map_err(|error| cannot_note(&notes, error))?;
        let own = note_of(&notes, build_info);
        let before = fs::read_to_string(&own).unwrap_or_default();
        let mut outputs: Vec<&str> = noted(&before, "out").collect();
        outputs.extend(
            written.iter().map(String::as_str).filter(|file| {
                !file.ends_with(".tsbuildinfo") && Path::new(file).starts_with(root)
            }),
        );
        outputs.sort_unstable();
        outputs.dedup();
        let named: HashSet<&str> = outputs
            .iter()
            .copied()
            .chain(sources.iter().map(String::as_str))
            .collect();
        for entry in fs::read_dir(&notes).map_err(|error| cannot_note(&notes, error))? {
            let path = entry.map_err(|error| cannot_note(&notes, error))?.path();
            let overlaps = path != own
                && fs::read_to_string(&path).is_ok_and(|text| {
                    noted(&text, "out")
                        .chain(noted(&text, "src"))
                        .any(|file| named.contains(file))
                });
            if overlaps {
                fs::remove_file(&path).map_err(|error| cannot_note(&notes, error))?;
            }
        }
        let mut text = format!("{NOTE_FORM} {stamp}\n{build_info}\n");
        for file in &outputs {
            let now = handover::seen("readFile", Path::new(file));
            text.push_str(&format!("out\t{now}\t{file}\n"));
        }
        let inputs = sources
            .iter()
            .map(|file| ("src", file))
            .chain(configs.iter().map(|file| ("cfg", file)));
        for (kind, file) in inputs {
            let then = read
                .get(file)
                .cloned()
                .unwrap_or_else(|| handover::seen("readFile", Path::new(file)));
            text.push_str(&format!("{kind}\t{then}\t{file}\n"));
        }
        fs::write(&own, text).map_err(|error| cannot_note(&notes, error))?;
    }
    Ok(())
}

/// Those of `written` in `roots` that the program `build_info` (its path
/// and text) describes emits: the outputs whose path below their root,
/// without its extensions, ends that of a source of the program. A build of
/// several projects writes them all in one request.
pub fn outputs_of(
    build_info: &str,
    text: &str,
    roots: &[PathBuf],
    written: &[String],
) -> Vec<String> {
    let directory = Path::new(build_info).parent().unwrap_or(Path::new(""));
    let names = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .map(|info| cli::as_strings(info.get("fileNames")))
        .unwrap_or_default();
    let stems: Vec<String> = names
        .iter()
        .filter(|name| !is_declaration(name))
        .map(|name| cli::normalize_path(&directory.join(name)))
        .filter_map(|path| Some(without_extension(&path, SOURCE_EXTENSIONS)?.to_string()))
        .collect();
    let roots: Vec<String> = roots.iter().map(|root| cli::normalize_path(root)).collect();
    written
        .iter()
        .filter(|file| {
            let Some(stem) = without_extension(file, OUTPUT_EXTENSIONS) else {
                return false;
            };
            roots.iter().any(|root| {
                let below = stem.strip_prefix(root.trim_end_matches('/'));
                below.is_some_and(|below| {
                    below.starts_with('/') && stems.iter().any(|source| source.ends_with(below))
                })
            })
        })
        .cloned()
        .collect()
}

const SOURCE_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json",
];
const OUTPUT_EXTENSIONS: &[&str] = &[
    ".d.ts.map",
    ".d.mts.map",
    ".d.cts.map",
    ".js.map",
    ".jsx.map",
    ".mjs.map",
    ".cjs.map",
    ".d.ts",
    ".d.mts",
    ".d.cts",
    ".js",
    ".jsx",
    ".mjs",
    ".cjs",
    ".json",
];

fn is_declaration(name: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|extension| name.ends_with(extension))
}

/// `path` without the first of `extensions` it ends with.
fn without_extension<'a>(path: &'a str, extensions: &[&str]) -> Option<&'a str> {
    extensions
        .iter()
        .find_map(|extension| path.strip_suffix(extension))
}

/// The files of `kind` (`out` or `src`) a note names.
fn noted<'a>(text: &'a str, kind: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    text.lines().skip(2).filter_map(move |line| {
        let mut fields = line.splitn(3, '\t');
        (fields.next() == Some(kind))
            .then(|| fields.nth(1))
            .flatten()
    })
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
        committed(&roots, &y, &sources, &[], &HashMap::new(), &[]).unwrap();
        committed(&roots, &x, &sources, &[], &HashMap::new(), &[]).unwrap();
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
            committed(
                &roots,
                &path,
                &[format!("/{name}.ts")],
                &[],
                &HashMap::new(),
                &[],
            )
            .unwrap();
            path
        });
        assert!(trusts(&roots, &a) && trusts(&roots, &b));
        unfinished(&roots, &a).unwrap();
        assert!(!trusts(&roots, &a) && trusts(&roots, &b));
        fs::remove_dir_all(directory).unwrap();
    }

    /// Builds of configs that extend one base each note it, without taking
    /// each other's notes away. The base replaced by a text no newer than
    /// their build info, as it is after a build that read it before it was
    /// saved, untrusts both.
    #[test]
    fn a_config_a_build_read_is_noted_and_untrusts_it_when_changed() {
        let directory = scratch("configs");
        let roots = [directory.join("dist")];
        let base = cli::normalize_path(&directory.join("base.json"));
        let earlier = SystemTime::now() - std::time::Duration::from_secs(3600);
        let save = |text: &str| {
            fs::write(&base, text).unwrap();
            fs::File::options()
                .write(true)
                .open(&base)
                .unwrap()
                .set_modified(earlier)
                .unwrap();
        };
        save("{}");
        let [a, b] = ["a", "b"].map(|name| {
            let path = cli::normalize_path(&directory.join(format!("{name}.tsbuildinfo")));
            fs::write(&path, name).unwrap();
            committed(
                &roots,
                &path,
                &[format!("/{name}.ts")],
                std::slice::from_ref(&base),
                &HashMap::new(),
                &[],
            )
            .unwrap();
            path
        });
        assert!(trusts(&roots, &a) && trusts(&roots, &b));
        save("{\"compilerOptions\":{}}");
        assert!(!trusts(&roots, &a) && !trusts(&roots, &b));
        fs::remove_dir_all(directory).unwrap();
    }

    /// Outputs a build wrote are its own while they are as it left them:
    /// another build that writes one takes it over, whatever its sources,
    /// and so does anyone who writes one without a note.
    #[test]
    fn written_outputs_are_trusted_while_they_are_as_written() {
        let directory = scratch("written");
        let out = directory.join("out");
        fs::create_dir_all(&out).unwrap();
        let output = cli::normalize_path(&out.join("a.js"));
        fs::write(&output, "a").unwrap();
        let roots = [out];
        let [x, y] = ["x", "y"].map(|name| {
            let path = cli::normalize_path(&directory.join(format!("{name}.tsbuildinfo")));
            fs::write(&path, name).unwrap();
            path
        });
        committed(
            &roots,
            &y,
            &["/y.ts".to_string()],
            &[],
            &HashMap::new(),
            std::slice::from_ref(&output),
        )
        .unwrap();
        assert!(trusts(&roots, &y));
        committed(
            &roots,
            &x,
            &["/x.ts".to_string()],
            &[],
            &HashMap::new(),
            std::slice::from_ref(&output),
        )
        .unwrap();
        assert!(!trusts(&roots, &y), "x wrote y's output");
        assert!(trusts(&roots, &x));
        // Written by something that keeps no notes here.
        fs::remove_file(&output).unwrap();
        fs::write(&output, "b").unwrap();
        assert!(!trusts(&roots, &x));
        fs::remove_dir_all(directory).unwrap();
    }

    /// A source replaced by a file no newer than the build info, which the
    /// compiler takes for unchanged, untrusts it; an edit it sees does not.
    #[test]
    fn a_source_replaced_by_an_older_file_untrusts_the_build_info() {
        let directory = scratch("older");
        let roots = [directory.join("out")];
        let source = cli::normalize_path(&directory.join("a.ts"));
        fs::write(&source, "a").unwrap();
        let info = cli::normalize_path(&directory.join("a.tsbuildinfo"));
        fs::write(&info, "info").unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let set = |path: &str, time: SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        set(&source, SystemTime::now() - hour);
        committed(
            &roots,
            &info,
            std::slice::from_ref(&source),
            &[],
            &HashMap::new(),
            &[],
        )
        .unwrap();
        assert!(trusts(&roots, &info));
        fs::write(&source, "b").unwrap();
        set(&source, SystemTime::now() + hour);
        assert!(trusts(&roots, &info), "the compiler sees a newer source");
        let replacement = directory.join("replacement");
        fs::write(&replacement, "c").unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * hour)
            .unwrap();
        fs::rename(&replacement, &source).unwrap();
        assert!(!trusts(&roots, &info));
        fs::remove_dir_all(directory).unwrap();
    }

    /// A build of several projects into one directory writes them all in
    /// one request: each takes the outputs of its own program's sources.
    #[test]
    fn outputs_go_to_the_program_that_emits_them() {
        let info = r#"{"fileNames":["lib.es5.d.ts","../vec/index.d.ts","../../app/main.ts","../../src/index.ts"]}"#;
        let written = [
            "/p/out/app/main.js",
            "/p/out/app/main.d.ts",
            "/p/out/vec/index.js",
            "/p/out/src/index.js.map",
            "/p/out/app/tsconfig.tsbuildinfo",
        ]
        .map(String::from);
        let roots = [PathBuf::from("/p/out")];
        let outputs = outputs_of("/p/out/app/tsconfig.tsbuildinfo", info, &roots, &written);
        assert_eq!(
            outputs,
            [
                "/p/out/app/main.js",
                "/p/out/app/main.d.ts",
                "/p/out/src/index.js.map"
            ]
        );
    }
}
