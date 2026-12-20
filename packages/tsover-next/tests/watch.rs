//! `tsc --watch` and `tsc -b --watch`: edits show up as new diagnostics, and
//! shutting down leaves no compiler process behind.
mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::*;

const WAIT: Duration = Duration::from_secs(30);

struct Watcher {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
    /// The command line, to say which watcher failed.
    args: Vec<String>,
    /// What the watcher wrote to stderr, which is passed on as well.
    errors: Arc<Mutex<Vec<String>>>,
}

impl Watcher {
    fn start(args: &[&str], directory: &Path) -> Self {
        let mut child = Command::new(BINARY)
            .arg("tsc")
            .args(args)
            .args(["--pretty", "false"])
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the tsover binary runs");
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let errors = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&errors);
        thread::spawn(move || {
            for line in stderr.lines() {
                let Ok(line) = line else { break };
                eprintln!("{line}");
                kept.lock().unwrap().push(line);
            }
        });
        Self {
            child,
            lines,
            seen: Vec::new(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            errors,
        }
    }

    /// Lines up to the next one containing `text`.
    fn wait_for(&mut self, text: &str) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        let mut lines = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    let done = line.contains(text);
                    lines.push(line);
                    if done {
                        return lines;
                    }
                }
                Err(_) => panic!(
                    "tsc {}: no {text:?} in:\n{}\nand on stderr:\n{}",
                    self.args.join(" "),
                    self.seen.join("\n"),
                    self.errors.lock().unwrap().join("\n")
                ),
            }
        }
    }

    /// Compilations up to the first that `wanted` accepts, all their lines.
    /// A watcher may compile more than once for one save, e.g. for the copy
    /// an editor writes before renaming it.
    fn wait_for_compilation(&mut self, wanted: impl Fn(&[String]) -> bool) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let compilation = self.wait_for("Watching for file changes.");
            let done = wanted(&compilation);
            lines.extend(compilation);
            if done {
                return lines;
            }
        }
    }

    /// Every line the watcher printed so far, without waiting for more.
    fn drain(&mut self) -> &[String] {
        while let Ok(line) = self.lines.try_recv() {
            self.seen.push(line);
        }
        &self.seen
    }

    /// The compiler processes this watcher started.
    fn compilers(&self) -> Vec<u32> {
        common::child_processes(self.child.id())
    }

    /// Waits for the watcher to exit and checks it took its compiler along.
    fn expect_exit(mut self, compilers: &[u32]) {
        let deadline = Instant::now() + WAIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the watcher did not stop");
            thread::sleep(Duration::from_millis(50));
        }
        for pid in compilers {
            let alive = common::process_alive(*pid);
            assert!(!alive, "compiler process {pid} outlived the watcher");
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Saves the way editors do, all at once: a watcher polling in between
/// `fs::write`'s truncation and its write would compile twice.
fn save(path: &Path, text: &str) {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, text).unwrap();
    fs::rename(&temporary, path).unwrap();
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from:?} not in {}", path.display());
    save(path, &text.replace(from, to));
}

#[test]
fn watch_reports_edits_and_stops_when_stdin_closes() {
    let directory = copy_fixture("build", "watch-compile");
    let source = directory.join("vec/index.ts");
    let mut watcher = Watcher::start(&["-p", "vec", "--watch"], &directory);
    let first = watcher.wait_for("Watching for file changes.");
    assert!(
        first
            .iter()
            .any(|line| line.ends_with("Starting compilation in watch mode...")),
        "{first:?}"
    );
    assert!(first
        .last()
        .unwrap()
        .ends_with("Found 0 errors. Watching for file changes."));

    edit(&source, "return v + v;", "return v - v + v;");
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(
        lines
            .iter()
            .any(|line| line.ends_with("File change detected. Starting incremental compilation...")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.starts_with(
            "vec/index.ts(37,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type."
        )),
        "{lines:?}"
    );
    assert!(lines
        .last()
        .unwrap()
        .ends_with("Found 3 errors. Watching for file changes."));

    // Once idle, changes are found by polling.
    thread::sleep(Duration::from_millis(500));
    edit(&source, "return v - v + v;", "return v + v;");
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(
        lines
            .last()
            .unwrap()
            .ends_with("Found 0 errors. Watching for file changes."),
        "{lines:?}"
    );

    // New files in the project are picked up.
    thread::sleep(Duration::from_millis(500));
    save(
        &directory.join("vec/extra.ts"),
        "export const n: number = 'one';\n",
    );
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("vec/extra.ts(1,14): error TS2322")),
        "{lines:?}"
    );

    let compilers = watcher.compilers();
    assert_eq!(compilers.len(), 1, "one compiler for the whole session");
    drop(watcher.child.stdin.take());
    watcher.expect_exit(&compilers);
}

#[test]
fn build_watch_reports_errors_across_projects_and_stops_on_sigint() {
    let directory = copy_fixture("build", "watch-build");
    let mut watcher = Watcher::start(&["-b", "--watch"], &directory);
    let first = watcher.wait_for("Watching for file changes.");
    assert!(first
        .last()
        .unwrap()
        .ends_with("Found 0 errors. Watching for file changes."));

    // A change upstream that breaks the downstream project.
    edit(
        &directory.join("vec/index.ts"),
        "export function double(v: Vec2f) {",
        "export function double(v: Vec2f): number {\n  return 1;\n}\nexport function unused(v: Vec2f) {",
    );
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("app/main.ts(") && line.contains("error TS")),
        "{lines:?}"
    );
    assert!(lines.last().unwrap().contains("Found 1 error"), "{lines:?}");

    thread::sleep(Duration::from_millis(500));
    edit(
        &directory.join("vec/index.ts"),
        "export function double(v: Vec2f): number {\n  return 1;\n}\nexport function unused(v: Vec2f) {",
        "export function double(v: Vec2f) {",
    );
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(lines
        .last()
        .unwrap()
        .ends_with("Found 0 errors. Watching for file changes."));
    assert!(directory.join("out/app/main.js").is_file());

    let compilers = watcher.compilers();
    assert_eq!(compilers.len(), 1, "one compiler for the whole session");
    if cfg!(unix) {
        let status = Command::new("kill")
            .args(["-INT", &watcher.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    } else {
        // No signals to send on Windows; closing stdin is the other way out.
        drop(watcher.child.stdin.take());
    }
    watcher.expect_exit(&compilers);
}

/// Waits for the first compilation, and long enough after it for a change
/// to be told apart from it.
fn settle(watcher: &mut Watcher) -> Vec<String> {
    let lines = watcher.wait_for("Watching for file changes.");
    thread::sleep(Duration::from_millis(500));
    lines
}

fn expect_line(lines: &[String], start: &str) {
    assert!(
        lines.iter().any(|line| line.starts_with(start)),
        "no {start:?} in {lines:?}"
    );
}

#[test]
fn build_watch_finds_new_files_next_to_outputs() {
    // Without `outDir`, JavaScript is written next to the sources.
    let directory = project(
        "watch-no-out-dir",
        &[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "target": "ES2022", "module": "esnext", "lib": ["ES2022"], "strict": true, "types": [], "composite": true } }"#,
            ),
            ("a.ts", "export const a = 1;\n"),
        ],
    );
    let mut watcher = Watcher::start(&["-b", "--watch"], &directory);
    let first = settle(&mut watcher);
    assert!(first
        .last()
        .unwrap()
        .ends_with("Found 0 errors. Watching for file changes."));
    assert!(directory.join("a.js").is_file());
    save(&directory.join("b.ts"), "export const x: string = 1;\n");
    let lines =
        watcher.wait_for_compilation(|lines| lines.iter().any(|line| line.starts_with("b.ts")));
    expect_line(&lines, "b.ts(1,14): error TS2322");
}

#[test]
fn watch_resolves_an_import_once_its_file_appears() {
    let directory = project(
        "watch-failed-import",
        &[
            (
                "tsconfig.json",
                &options_with("").replace(" } }", r#" }, "files": ["a.ts"] }"#),
            ),
            (
                "a.ts",
                "'use tsover';\nimport { b } from './b.js';\nexport const a = b + 1;\n",
            ),
        ],
    );
    let mut watcher = Watcher::start(&["--watch"], &directory);
    let first = settle(&mut watcher);
    expect_line(&first, "a.ts(2,19): error TS2307");
    save(&directory.join("b.ts"), "export const b = 1;\n");
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(
        lines
            .last()
            .unwrap()
            .ends_with("Found 0 errors. Watching for file changes."),
        "{lines:?}"
    );
}

/// A source with an operator scope.
const SCOPED: &str = "'use tsover';\nconst one = 1; export const a = one + 1;\n";

#[test]
fn watch_finds_files_in_new_directories() {
    let directory = project(
        "watch-new-directory",
        &[("tsconfig.json", &options_with("")), ("a.ts", SCOPED)],
    );
    let mut watcher = Watcher::start(&["--watch"], &directory);
    settle(&mut watcher);
    fs::create_dir(directory.join("sub")).unwrap();
    thread::sleep(Duration::from_millis(900));
    save(&directory.join("sub/b.ts"), "export const x: string = 1;\n");
    let lines = watcher.wait_for("Watching for file changes.");
    expect_line(&lines, "sub/b.ts(1,14): error TS2322");
}

#[test]
fn watch_finds_new_files_included_from_outside_the_project() {
    for (name, args) in [
        ("watch-sibling-include", &["--watch"][..]),
        ("watch-sibling-include-build", &["-b", "--watch"]),
    ] {
        let root = scratch(name);
        let config = options_with(r#", "noEmit": true"#)
            .replace(r#""rootDir": ".""#, r#""rootDir": "..""#)
            .replace(" } }", r#" }, "include": ["a.ts", "../shared/*.ts"] }"#);
        write_files(
            &root,
            &[("app/tsconfig.json", &config), ("app/a.ts", SCOPED)],
        );
        fs::create_dir_all(root.join("shared")).unwrap();
        let mut watcher = Watcher::start(args, &root.join("app"));
        let first = settle(&mut watcher);
        assert!(
            first
                .last()
                .unwrap()
                .ends_with("Found 0 errors. Watching for file changes."),
            "{args:?}: {first:?}"
        );
        save(&root.join("shared/b.ts"), "export const x: string = 1;\n");
        let lines = watcher.wait_for("Watching for file changes.");
        expect_line(&lines, "../shared/b.ts(1,14): error TS2322");
    }
}

#[test]
fn watch_resolves_an_import_of_a_root_file_without_a_config() {
    let directory = project(
        "watch-no-config-import",
        &[(
            "a.ts",
            "'use tsover';\nimport { b } from './b.js';\nexport const a = b + 1;\n",
        )],
    );
    let mut watcher = Watcher::start(
        &[
            "--watch",
            "--ignoreConfig",
            "a.ts",
            "--noEmit",
            "--skipLibCheck",
            "--types",
            "",
            "--module",
            "esnext",
            "--moduleResolution",
            "bundler",
        ],
        &directory,
    );
    let first = settle(&mut watcher);
    expect_line(&first, "a.ts(2,19): error TS2307");
    save(&directory.join("b.ts"), "export const b = 1;\n");
    let lines = watcher.wait_for("Watching for file changes.");
    assert!(
        lines
            .last()
            .unwrap()
            .ends_with("Found 0 errors. Watching for file changes."),
        "{lines:?}"
    );
}

#[test]
fn watch_resolves_an_import_from_outside_the_project_once_it_appears() {
    for (name, args) in [
        ("watch-external-import", &["--watch"][..]),
        ("watch-external-import-build", &["-b", "--watch"]),
    ] {
        let root = scratch(name);
        let config = options_with(r#", "noEmit": true"#)
            .replace(r#""rootDir": ".""#, r#""rootDir": "..""#)
            .replace(" } }", r#" }, "files": ["a.ts"] }"#);
        write_files(
            &root,
            &[
                ("app/tsconfig.json", &config),
                (
                    "app/a.ts",
                    "'use tsover';\nimport { b } from '../shared/b.js';\nexport const a = b + 1;\n",
                ),
            ],
        );
        let mut watcher = Watcher::start(args, &root.join("app"));
        let first = settle(&mut watcher);
        expect_line(&first, "a.ts(2,19): error TS2307");
        // The directory can be compiled for on its own, before the file in
        // it is there.
        fs::create_dir_all(root.join("shared")).unwrap();
        save(&root.join("shared/b.ts"), "export const b = 2;\n");
        watcher.wait_for_compilation(|lines| {
            lines
                .last()
                .is_some_and(|line| line.ends_with("Found 0 errors. Watching for file changes."))
        });
    }
}

#[test]
fn watch_follows_configs_extended_from_packages() {
    for (name, args) in [
        ("watch-package-config", &["--watch"][..]),
        ("watch-package-config-build", &["-b", "--watch"]),
    ] {
        let base = options_with(r#", "noEmit": true, "strictNullChecks": false"#)
            .replace(r#", "rootDir": ".", "outDir": "out""#, "");
        let directory = project(
            name,
            &[
                (
                    "node_modules/@org/base/package.json",
                    r#"{ "name": "@org/base" }"#,
                ),
                ("node_modules/@org/base/tsconfig.json", &base),
                (
                    "tsconfig.json",
                    r#"{ "extends": "@org/base/tsconfig.json", "files": ["a.ts"] }"#,
                ),
                (
                    "a.ts",
                    "'use tsover';\nconst one = 1; export const a = one + 1;\nexport const x: string = null;\n",
                ),
            ],
        );
        let mut watcher = Watcher::start(args, &directory);
        let first = settle(&mut watcher);
        assert!(
            first
                .last()
                .unwrap()
                .ends_with("Found 0 errors. Watching for file changes."),
            "{args:?}: {first:?}"
        );
        edit(
            &directory.join("node_modules/@org/base/tsconfig.json"),
            r#""strictNullChecks": false"#,
            r#""strictNullChecks": true"#,
        );
        let lines = watcher.wait_for("Watching for file changes.");
        expect_line(&lines, "a.ts(3,14): error TS2322");
    }
}

/// Watching an incremental project keeps its build info, as stock `tsc -w`
/// does, also when the output is not cleared between compilations.
#[test]
fn watching_an_incremental_project_keeps_build_info() {
    for (name, args) in [
        ("watch-incremental", &["--watch"][..]),
        (
            "watch-incremental-preserved",
            &["--watch", "--preserveWatchOutput"],
        ),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with(r#", "incremental": true"#)),
                ("a.ts", SCOPED),
            ],
        );
        let build_info = directory.join("out/tsconfig.tsbuildinfo");
        let mut watcher = Watcher::start(args, &directory);
        settle(&mut watcher);
        let first = fs::read_to_string(&build_info).unwrap();
        save(
            &directory.join("a.ts"),
            &format!("{SCOPED}export const b: string = 1;\n"),
        );
        let lines = watcher.wait_for("Watching for file changes.");
        expect_line(&lines, "a.ts(3,14): error TS2322");
        let second = fs::read_to_string(&build_info).unwrap();
        assert_ne!(first, second, "{args:?}");
    }
}

/// A program without operator scopes is watched by tsover too, and the
/// compiler it asks goes when tsover is killed.
#[cfg(unix)]
#[test]
fn a_plain_watcher_goes_with_tsover() {
    let directory = project(
        "watch-plain-handover",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", "export const a: string = 1;\n"),
        ],
    );
    let mut watcher = Watcher::start(&["--watch"], &directory);
    let first = settle(&mut watcher);
    expect_line(&first, "a.ts(1,14): error TS2322");
    let mut processes = watcher.compilers();
    let mut index = 0;
    while let Some(pid) = processes.get(index).copied() {
        processes.extend(common::child_processes(pid));
        index += 1;
    }
    processes.push(watcher.child.id());
    drop(watcher);
    let deadline = Instant::now() + Duration::from_secs(5);
    for pid in processes {
        while common::process_alive(pid) {
            assert!(Instant::now() < deadline, "{pid} outlived tsover");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A watched program that gains an operator scope is rewritten from the
/// next compilation on: the stock compiler's error for the overload is
/// never shown.
#[test]
fn a_scope_added_to_a_watched_plain_program_is_rewritten() {
    // The stock compiler's error for the overload.
    const OVERLOAD: &str = "a.ts(5,14)";
    let has =
        |text: &'static str| move |lines: &[String]| lines.iter().any(|line| line.contains(text));
    for (name, args) in [
        ("watch-plain-gains-scope", &["--watch"][..]),
        ("build-watch-plain-gains-scope", &["--build", "--watch"]),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with("")),
                ("a.ts", "export const a: string = 1;\n"),
            ],
        );
        let mut watcher = Watcher::start(args, &directory);
        let first = settle(&mut watcher);
        expect_line(&first, "a.ts(1,14): error TS2322");
        save(
            &directory.join("a.ts"),
            "'use tsover';\nimport { Operator } from 'tsover-runtime';\ntype N = number & { [Operator.plus](a: N, b: number): string };\ndeclare const n: N;\nexport const a: string = n + 1;\n",
        );
        let lines = watcher.wait_for_compilation(has("Found 0 errors."));
        assert!(!has(OVERLOAD)(&lines), "{lines:?}");
        edit(
            &directory.join("a.ts"),
            "n + 1;",
            "n + 1;\nexport const b: string = 2;",
        );
        let lines = watcher.wait_for_compilation(has("a.ts(6,14): error TS2322"));
        assert!(!has(OVERLOAD)(&lines), "{lines:?}");
    }
}

/// A watched program that comes to need tsover and fails under it keeps
/// the outputs of its last good compilation, as the fork leaves them.
#[test]
fn a_scope_that_fails_keeps_the_last_good_outputs() {
    const B: &str = "'use tsover'; import {Operator} from 'tsover-runtime'; type N=number & {[Operator.plus](a:N,b:number):string}; declare const a:N; export const x=a+1; export const y:number=x;\n";
    for (name, args) in [
        (
            "watch-failed-takeover",
            &["-p", ".", "-w", "--preserveWatchOutput"][..],
        ),
        (
            "build-watch-failed-takeover",
            &["-b", "-w", "--preserveWatchOutput"],
        ),
    ] {
        let directory = project(
            name,
            &[
                (
                    "tsconfig.json",
                    &options_with(
                        r#", "incremental": true, "declaration": true, "noEmitOnError": true"#,
                    ),
                ),
                ("a.ts", "export const x=42;\n"),
            ],
        );
        let mut watcher = Watcher::start(args, &directory);
        settle(&mut watcher);
        save(&directory.join("a.ts"), B);
        watcher.wait_for_compilation(|lines| {
            lines
                .iter()
                .any(|line| line.contains("a.ts(1,164): error TS2322"))
        });
        for output in ["out/a.js", "out/a.d.ts"] {
            let text = fs::read_to_string(directory.join(output)).unwrap();
            assert!(text.contains("x = 42"), "{name}: {output}: {text}");
        }
    }
}

/// A plain program that gains a file needing tsover, which fails under it,
/// writes none of that file's outputs and leaves alone what another tool
/// wrote after the watcher started, as the fork does: no compilation of the
/// program reaches the disk before tsover has decided.
#[test]
fn a_new_file_that_fails_under_tsover_writes_nothing() {
    const B: &str = "'use tsover'; import {Operator} from 'tsover-runtime'; type N=number & {[Operator.plus](a:N,b:number):string}; declare const a:N; export const x=a+1; export const y:number=x;\n";
    const SENTINEL: &str = "// another tool wrote this\n";
    for (name, args) in [
        (
            "watch-late-file",
            &["-p", ".", "-w", "--preserveWatchOutput"][..],
        ),
        (
            "build-watch-late-file",
            &["-b", "-w", "--preserveWatchOutput"],
        ),
    ] {
        for sentinel in [true, false] {
            let name = format!("{name}{}", if sentinel { "-sentinel" } else { "" });
            let directory = project(
                &name,
                &[
                    (
                        "tsconfig.json",
                        &options_with(
                            r#", "incremental": true, "declaration": true, "noEmitOnError": true"#,
                        ),
                    ),
                    ("a.ts", "export const x=42;\n"),
                ],
            );
            let mut watcher = Watcher::start(args, &directory);
            settle(&mut watcher);
            if sentinel {
                save(&directory.join("out/b.js"), SENTINEL);
            }
            save(&directory.join("b.ts"), B);
            watcher.wait_for_compilation(|lines| {
                lines
                    .iter()
                    .any(|line| line.contains("b.ts(1,164): error TS2322"))
            });
            let written = fs::read_to_string(directory.join("out/b.js")).ok();
            assert_eq!(written.as_deref(), sentinel.then_some(SENTINEL), "{name}");
            assert!(!directory.join("out/b.d.ts").exists(), "{name}");
            let kept = fs::read_to_string(directory.join("out/a.js")).unwrap();
            assert!(kept.contains("x = 42"), "{name}: {kept}");
        }
    }
}

/// With `noEmitOnError`, a warning stops a watcher's emit as an error does,
/// though the watcher counts no error, as the fork's watchers do.
#[test]
fn warnings_stop_a_watchers_emit() {
    let runs = [
        (
            "watch-probed-stop",
            &["-p", ".", "-w", "--preserveWatchOutput"][..],
        ),
        (
            "build-watch-probed-stop",
            &["-b", "-w", "--preserveWatchOutput"],
        ),
    ]
    .map(|(name, args)| {
        let directory = common::probed_project(name, r#", "noEmitOnError": true"#);
        (name, args, directory)
    });
    for (name, args, directory) in runs {
        let mut watcher = Watcher::start(args, &directory);
        watcher.wait_for("Watching for file changes.");
        edit(&directory.join("main.ts"), "c += a;\n", "");
        let lines =
            watcher.wait_for_compilation(|lines| !lines.iter().any(|line| line.contains("TS2365")));
        assert!(
            lines.iter().any(|line| line.contains("Found 0 errors")),
            "{name}: {lines:?}"
        );
        assert!(!directory.join("out/main.js").exists(), "{name}");
    }
}

/// Both watchers report the warnings about operators outside scopes, after
/// an edit too.
#[test]
fn watchers_get_the_forks_warnings() {
    // Both projects are made first: a watcher compiles again when another
    // project appears beside it.
    let runs = [
        (
            "watch-probed",
            &["-p", ".", "-w", "--preserveWatchOutput"][..],
        ),
        ("build-watch-probed", &["-b", "-w", "--preserveWatchOutput"]),
    ]
    .map(|(name, args)| (name, args, common::probed_project(name, "")));
    for (name, args, directory) in runs {
        let mut watcher = Watcher::start(args, &directory);
        let lines = watcher.wait_for("Watching for file changes.");
        assert_eq!(
            common::reported(&lines.join("\n")),
            common::PROBED_REPORT,
            "{name}"
        );
        edit(&directory.join("main.ts"), "c += a;\n", "");
        let lines =
            watcher.wait_for_compilation(|lines| !lines.iter().any(|line| line.contains("TS2365")));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(common::PROBED_REPORT[0])),
            "{name}: {lines:?}"
        );
    }
}

/// Ctrl-C stops a watcher that waits for another writer's lock, and frees
/// the locks it already took.
#[cfg(unix)]
#[test]
fn an_interrupted_wait_for_a_lock_frees_the_others() {
    for (args, incremental) in [
        (&["-p", ".", "-w"][..], false),
        (&["-p", ".", "-w"], true),
        (&["-b", "-w"], false),
    ] {
        let name = format!("watch-interrupted-wait{}{incremental}", args[0]);
        let directory = common::project(
            &name,
            &[
                (
                    "tsconfig.json",
                    &common::options_with(&format!(r#", "incremental": {incremental}"#)),
                ),
                ("a.ts", "export const x = Number(1) + 2;\n"),
            ],
        );
        fs::create_dir(directory.join("out")).unwrap();
        let [first, last] = common::lock_order(&directory);
        let held = fs::File::open(&last).unwrap();
        held.lock().unwrap();
        let mut watcher = Watcher::start(args, &directory);
        common::until_locked_elsewhere(&first, &mut watcher.child);
        let status = Command::new("kill")
            .args(["-INT", &watcher.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = Instant::now() + WAIT;
        while watcher.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "{name}: the watcher did not stop"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(fs::File::open(&first).unwrap().try_lock().is_ok(), "{name}");
        drop(held);
    }
}

/// A watcher whose program starts plain decides again on every change: an
/// operator outside a scope on a type with an overload gets the fork's
/// warning, which stops the emit, and the build info it leaves makes the
/// next run report it again.
#[test]
fn a_watcher_that_starts_plain_warns_after_an_edit() {
    const OVERLOADED: &str = "import {Operator} from 'tsover-runtime';\n\
        export class V {\n  [Operator.plus](x:V,y:V):V {return x}\n}\n\
        const a = new V();\nexport const s = a + 'x';\n";
    let runs = [
        (
            "watch-plain-start",
            &["-p", ".", "-w", "--preserveWatchOutput"][..],
            &["-p", "."][..],
        ),
        (
            "build-watch-plain-start",
            &["-b", "-w", "--preserveWatchOutput"],
            &["-b"],
        ),
    ]
    .map(|(name, args, once)| {
        let directory = common::project(
            name,
            &[
                (
                    "tsconfig.json",
                    &common::options_with(r#", "incremental": true, "noEmitOnError": true"#),
                ),
                ("a.ts", "export const x = 42;\n"),
            ],
        );
        (name, args, once, directory)
    });
    for (name, args, once, directory) in runs {
        let mut watcher = Watcher::start(args, &directory);
        settle(&mut watcher);
        save(&directory.join("a.ts"), OVERLOADED);
        let lines =
            watcher.wait_for_compilation(|lines| lines.iter().any(|line| line.contains("TS95198")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("a.ts(6,20): warning TS95198")),
            "{name}: {lines:?}"
        );
        let written = fs::read_to_string(directory.join("out/a.js")).unwrap();
        assert!(written.contains("42"), "{name}: {written}");
        drop(watcher);
        let run = common::tsover(once, &directory);
        assert!(run.stdout.contains("TS95198"), "{name}: {}", run.stdout);
        assert_ne!(run.code, 0, "{name}");
    }
}

/// `--watch` with nothing to compile is the stock compiler's: its help,
/// and exit code 1.
#[test]
fn watching_nothing_prints_the_help() {
    // A directory no config applies to: one at the root of the temporary
    // directory, not under this package.
    let directory =
        std::env::temp_dir().join(format!("tsover-watch-nothing-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    assert!(
        directory
            .ancestors()
            .all(|dir| !dir.join("tsconfig.json").is_file()),
        "a config applies to {}",
        directory.display()
    );
    // Stdin stays open, as in a terminal: a watcher stops when it closes.
    let mut child = Command::new(BINARY)
        .args(["tsc", "--watch", "--pretty", "false"])
        .current_dir(&directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "it kept running");
        thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("COMMON COMMANDS"), "{stdout}");
    let _ = fs::remove_dir_all(&directory);
}

/// What an import of a package resolves to changes without any file of the
/// program changing: a file that takes precedence appears where the
/// compiler looked for it in `node_modules`, the package's `exports` name
/// another file, or a link in it points elsewhere. Every watcher sees the
/// change, at once.
#[test]
fn a_watcher_sees_what_an_import_resolves_to_change() {
    const STRING: &str = "export const x: string = 'x';\n";
    let mut cases = vec!["higher", "exports"];
    if cfg!(unix) {
        cases.push("link");
    }
    for case in cases {
        for args in [&["-p", ".", "-w"][..], &["-b", "-w"]] {
            let name = format!("watch-resolution-{case}{}", args[0]);
            let directory = project(
                &name,
                &[
                    (
                        "tsconfig.json",
                        &options_with(r#", "noEmitOnError": true"#)
                            .replace(" } }", r#" }, "files": ["a.ts"] }"#),
                    ),
                    (
                        "a.ts",
                        "import { x } from 'lib';\nexport const y: number = x;\n",
                    ),
                    ("node_modules/lib/number.ts", "export const x = 42;\n"),
                    ("node_modules/lib/string.ts", STRING),
                ],
            );
            let lib = directory.join("node_modules/lib");
            let exports = match case {
                "higher" => "./index.js",
                "exports" => "./number.ts",
                _ => "./index.ts",
            };
            fs::write(
                lib.join("package.json"),
                format!(r#"{{ "name": "lib", "exports": "{exports}" }}"#),
            )
            .unwrap();
            match case {
                "higher" => {
                    fs::write(lib.join("index.d.ts"), "export declare const x: number;\n").unwrap()
                }
                #[cfg(unix)]
                "link" => std::os::unix::fs::symlink("number.ts", lib.join("index.ts")).unwrap(),
                _ => {}
            }
            let mut watcher = Watcher::start(args, &directory);
            let first = watcher.wait_for("Watching for file changes.");
            assert!(
                first.last().unwrap().contains("Found 0 errors."),
                "{name}: {first:?}"
            );
            match case {
                "higher" => save(&lib.join("index.ts"), STRING),
                "exports" => edit(&lib.join("package.json"), "number", "string"),
                #[cfg(unix)]
                _ => {
                    std::os::unix::fs::symlink("string.ts", lib.join("link.tmp")).unwrap();
                    fs::rename(lib.join("link.tmp"), lib.join("index.ts")).unwrap();
                }
                #[cfg(not(unix))]
                _ => unreachable!(),
            }
            watcher.wait_for_compilation(|lines| {
                lines
                    .iter()
                    .any(|line| line.starts_with("a.ts(2,14): error TS2322"))
            });
        }
    }
}

/// A source replaced by a file with an older modification time, as a
/// checkout or a copy that keeps times leaves it, is compiled again by
/// every watcher, though the compiler behind a build watcher keeps what it
/// parsed from build to build.
#[test]
fn a_watcher_sees_a_file_replaced_by_an_older_one() {
    for args in [&["-p", ".", "-w"][..], &["-b", "-w"]] {
        let name = format!("watch-older{}", args[0]);
        let directory = project(
            &name,
            &[
                ("tsconfig.json", &options_with(r#", "noEmitOnError": true"#)),
                ("a.ts", "export const y: number = 1;\n"),
            ],
        );
        let mut watcher = Watcher::start(args, &directory);
        let first = watcher.wait_for("Watching for file changes.");
        assert!(
            first.last().unwrap().contains("Found 0 errors."),
            "{name}: {first:?}"
        );
        let copy = directory.join("a.tmp");
        fs::write(&copy, "export const y: number = 'y';\n").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(7200);
        fs::File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::rename(&copy, directory.join("a.ts")).unwrap();
        watcher.wait_for_compilation(|lines| {
            lines
                .iter()
                .any(|line| line.starts_with("a.ts(1,14): error TS2322"))
        });
    }
}

/// A source whose operator is overloaded, which makes its program need
/// tsover.
const OVERLOADED: &str = "'use tsover';\nimport { Operator } from 'tsover-runtime';\ntype N = number & { [Operator.plus](a: N, b: number): N };\ndeclare const n: N;\nexport const b = n + 1;\n";

/// The time a file last changed, as the file system keeps it.
fn modified(path: &Path) -> std::time::SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

/// After its first compilation, a watcher writes and lists only the outputs
/// that change, as the stock compiler's watcher does, whether its program
/// needs tsover or not. An output someone else changed is written again.
#[test]
fn a_watcher_writes_only_the_outputs_that_change() {
    let found = |lines: &[String]| lines.iter().any(|line| line.contains("Found 0 errors."));
    for (name, b) in [
        ("watch-writes-plain", "export const b = 1;\n"),
        ("watch-writes-scoped", OVERLOADED),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with("")),
                ("a.ts", "export const a = 1;\n"),
                ("b.ts", b),
            ],
        );
        let out = directory.join("out");
        let mut watcher = Watcher::start(&["--watch", "--listEmittedFiles"], &directory);
        watcher.wait_for("Watching for file changes.");
        let untouched = std::time::SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(out.join("b.js"))
            .unwrap()
            .set_modified(untouched)
            .unwrap();
        let untouched = modified(&out.join("b.js"));
        edit(&directory.join("a.ts"), "= 1", "= 2");
        let lines = watcher.wait_for_compilation(found);
        let a = fs::read_to_string(out.join("a.js")).unwrap();
        assert!(a.contains("a = 2"), "{name}: {a}");
        assert_eq!(modified(&out.join("b.js")), untouched, "{name}");
        expect_line(&lines, "TSFILE: ");
        assert!(
            lines
                .iter()
                .filter(|line| line.starts_with("TSFILE: "))
                .all(|line| line.ends_with("/out/a.js")),
            "{name}: {lines:?}"
        );
        fs::write(out.join("b.js"), "overwritten\n").unwrap();
        edit(&directory.join("a.ts"), "= 2", "= 3");
        watcher.wait_for_compilation(found);
        let b = fs::read_to_string(out.join("b.js")).unwrap();
        assert!(b.contains("export const b"), "{name}: {b}");
    }
}

/// A file that loses its operator scope, in a program that still needs
/// tsover, is checked as it reads from then on, though the checker was
/// given its rewritten text before.
#[test]
fn a_file_that_loses_its_scope_is_checked_as_it_reads() {
    let directory = project(
        "watch-loses-scope",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", &OVERLOADED.replace("const b", "const a")),
            ("b.ts", OVERLOADED),
        ],
    );
    let mut watcher = Watcher::start(&["--watch"], &directory);
    let first = watcher.wait_for("Watching for file changes.");
    assert!(
        first.last().unwrap().contains("Found 0 errors."),
        "{first:?}"
    );
    save(&directory.join("a.ts"), "export const a = 1;\n");
    watcher.wait_for_compilation(|lines| lines.iter().any(|line| line.contains("Found 0 errors.")));
    save(&directory.join("a.ts"), "export const a: string = 1;\n");
    watcher.wait_for_compilation(|lines| {
        lines
            .iter()
            .any(|line| line.starts_with("a.ts(1,14): error TS2322"))
    });
}

/// What a one-shot compilation of a project whose `a.ts` holds one text
/// gives: whether it is accepted, and `a.ts`'s JavaScript and declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Verdict {
    accepted: bool,
    outputs: [Option<String>; 2],
}

/// `a.ts`'s JavaScript and declaration in `directory` now.
fn outputs_of_a(directory: &Path) -> [Option<String>; 2] {
    ["out/a.js", "out/a.d.ts"].map(|file| fs::read_to_string(directory.join(file)).ok())
}

/// The `Found N errors.` counts a watcher reported, in order.
fn reported_errors(lines: &[String]) -> Vec<usize> {
    lines
        .iter()
        .filter_map(|line| {
            let found = line.split("Found ").nth(1)?;
            found.split(' ').next()?.parse().ok()
        })
        .collect()
}

/// Plain files beside `a.ts`, so that compiling takes a while.
const FILLERS: usize = 150;

/// A project whose `a.ts` holds `text`, beside the fillers.
fn burst_project(name: &str, incremental: bool, text: &str) -> std::path::PathBuf {
    let options = options_with(&format!(
        r#", "declaration": true, "noEmitOnError": true, "incremental": {incremental}"#
    ));
    let fillers: Vec<(String, String)> = (0..FILLERS)
        .map(|index| {
            (
                format!("f{index}.ts"),
                format!("export const f{index} = {index};\n"),
            )
        })
        .collect();
    let mut files: Vec<(&str, &str)> = vec![("tsconfig.json", &options), ("a.ts", text)];
    files.extend(
        fillers
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str())),
    );
    project(name, &files)
}

/// Waits until the watcher's last report, made after it had made
/// `reports`, and what is on disk agree with `expected`, the verdict of a
/// fresh compilation of what `a.ts` holds now: the same verdict, and the
/// fresh outputs, or for a rejected text those of one of the `accepted`
/// texts, or none before one was accepted. Returns how many reports it
/// made by then.
fn settles(
    watcher: &mut Watcher,
    directory: &Path,
    reports: usize,
    expected: &Verdict,
    accepted: &[&Verdict],
) -> usize {
    let deadline = Instant::now() + WAIT;
    loop {
        let counts = reported_errors(watcher.drain());
        let disk = outputs_of_a(directory);
        let verdict = counts.len() > reports && (counts.last() == Some(&0)) == expected.accepted;
        let published = match expected.accepted {
            true => disk == expected.outputs,
            false => disk == [None, None] || accepted.iter().any(|verdict| verdict.outputs == disk),
        };
        if verdict && published {
            return counts.len();
        }
        assert!(
            Instant::now() < deadline,
            "tsc {}: expected {expected:?}, have reports {counts:?} and {disk:?}\n{}",
            watcher.args.join(" "),
            watcher.seen.join("\n")
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Bursts of saves, some while a compilation runs, others while the first
/// one does: a watcher publishes JavaScript, declarations, build info and
/// its report from one state of the sources, and a save it sees after it
/// read them starts another compilation. Once a burst settles, its last
/// report and its outputs are those of a fresh compilation of the final
/// text; for a text it rejects (`noEmitOnError`), those of an accepted one.
/// A later run in place rejects it too: no build info calls it a success.
#[test]
fn a_watcher_publishes_what_one_state_of_its_sources_gives() {
    let brand = "'use tsover'; import { Operator } from 'tsover-runtime'; type N = number & { [Operator.plus](a: N, b: number): string }; declare const a: N; export const x = a + 1;\n";
    let rejected_brand = format!("{brand}export const y: number = x;\n");
    let kinds: [(&str, [&str; 3]); 2] = [
        (
            "plain",
            [
                "export const x = 42;\n",
                "export const x = 22;\n",
                "export const x: number = 'bad';\n",
            ],
        ),
        ("scoped", ["export const x = 42;\n", brand, &rejected_brand]),
    ];
    let modes: [(&str, &[&str], bool); 3] = [
        ("p", &["-p", "."], false),
        ("i", &["-p", "."], true),
        ("b", &["-b"], false),
    ];
    thread::scope(|scope| {
        for (kind, texts) in &kinds {
            // A fresh compilation of each text, which gives the same
            // verdict and outputs in every mode.
            let verdicts: Vec<Verdict> = texts
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    let directory =
                        burst_project(&format!("burst-fresh-{kind}-{index}"), false, text);
                    let run = tsover(&["-p", "."], &directory);
                    Verdict {
                        accepted: run.code == 0,
                        outputs: outputs_of_a(&directory),
                    }
                })
                .collect();
            assert_eq!(
                verdicts
                    .iter()
                    .map(|verdict| verdict.accepted)
                    .collect::<Vec<_>>(),
                [true, true, false],
                "{kind}"
            );
            for (mode, args, incremental) in modes {
                let verdicts = verdicts.clone();
                scope.spawn(move || {
                    let name = format!("burst-{kind}-{mode}");
                    let directory = burst_project(&name, incremental, texts[0]);
                    let source = directory.join("a.ts");
                    let accepted = [&verdicts[0], &verdicts[1]];
                    let watch: Vec<&str> = args.iter().copied().chain(["-w"]).collect();
                    let mut watcher = Watcher::start(&watch, &directory);
                    // Saves while the first compilation runs.
                    for index in [1, 2, 1, 2, 0, 2] {
                        thread::sleep(Duration::from_millis(30));
                        save(&source, texts[index]);
                    }
                    let mut reports = settles(&mut watcher, &directory, 0, &verdicts[2], &accepted);
                    // Two saves a few milliseconds apart, the last one in
                    // turn accepted and rejected.
                    for (round, delay) in [5, 10, 15, 20, 25, 30].into_iter().enumerate() {
                        let last = match round % 2 {
                            0 => [0, 1][round / 2 % 2],
                            _ => 2,
                        };
                        let first = if last == 2 { 1 - round / 2 % 2 } else { 2 };
                        save(&source, texts[first]);
                        thread::sleep(Duration::from_millis(delay));
                        save(&source, texts[last]);
                        reports = settles(
                            &mut watcher,
                            &directory,
                            reports,
                            &verdicts[last],
                            &accepted,
                        );
                    }
                    drop(watcher);
                    let again = tsover(args, &directory);
                    assert_ne!(again.code, 0, "{name}: {}", again.stdout);
                });
            }
        }
    });
}

/// A file edited in place whose modification time, two hours ahead, is put
/// back afterwards still changed: its status change time moved. Windows
/// keeps no such time that the standard library reads, so there such an
/// edit goes unseen.
#[cfg(unix)]
#[test]
fn a_watcher_sees_an_edit_that_keeps_a_future_time() {
    let accepted = "export const y: number = 1; \n";
    let rejected = "export const y: number = '';\n";
    assert_eq!(accepted.len(), rejected.len());
    for args in [&["-p", ".", "-w"][..], &["-b", "-w"]] {
        let name = format!("watch-future{}", args[0]);
        let directory = project(
            &name,
            &[("tsconfig.json", &options_with("")), ("a.ts", accepted)],
        );
        let source = directory.join("a.ts");
        let ahead = std::time::SystemTime::now() + Duration::from_secs(7200);
        let set_time = |time| {
            fs::File::options()
                .write(true)
                .open(&source)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        set_time(ahead);
        let ahead = modified(&source);
        let mut watcher = Watcher::start(args, &directory);
        // A time ahead can make a watcher compile again at once; the edit
        // comes once it waits.
        watcher.wait_for_compilation(|lines| {
            lines.iter().any(|line| line.contains("Found 0 errors."))
        });
        thread::sleep(Duration::from_secs(1));
        fs::write(&source, rejected).unwrap();
        set_time(ahead);
        assert_eq!(modified(&source), ahead, "{name}");
        watcher.wait_for_compilation(|lines| {
            lines
                .iter()
                .any(|line| line.starts_with("a.ts(1,14): error TS2322"))
        });
    }
}

/// A build watcher sees a change to a file its program imports that is not
/// among the project's root files, beside it or in a package, though the
/// orchestrator finds a project up to date by its root files alone: it
/// builds the project again, as a build run afresh would.
#[test]
fn a_build_watcher_sees_imports_outside_the_root_files() {
    let config = r#"{ "compilerOptions": { "target": "ES2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "strict": true, "skipLibCheck": true, "types": [], "rootDir": ".", "outDir": "out", "declaration": true }, "files": ["a.ts"] }"#;
    for incremental in [false, true] {
        let config = config.replace(
            r#""declaration": true"#,
            &format!(r#""declaration": true, "incremental": {incremental}"#),
        );
        let name = format!("watch-unlisted-{incremental}");
        let directory = project(
            &name,
            &[
                ("tsconfig.json", &config),
                (
                    "a.ts",
                    "import { x } from './dep';\nimport { z } from 'lib';\nexport const y: number = x + z;\n",
                ),
                ("dep.ts", "export const x = 42;\n"),
                (
                    "node_modules/lib/package.json",
                    r#"{ "name": "lib", "type": "module", "exports": "./index.ts" }"#,
                ),
                ("node_modules/lib/index.ts", "export const z = 1;\n"),
            ],
        );
        let mut watcher = Watcher::start(&["-b", "-w"], &directory);
        watcher.wait_for_compilation(|lines| {
            lines.iter().any(|line| line.contains("Found 0 errors."))
        });
        save(&directory.join("dep.ts"), "export const x = 17;\n");
        watcher.wait_for_compilation(|lines| {
            lines.iter().any(|line| line.contains("Found 0 errors."))
        });
        let dep = fs::read_to_string(directory.join("out/dep.js")).unwrap();
        assert!(dep.contains("17"), "{name}: {dep}");
        save(
            &directory.join("node_modules/lib/index.ts"),
            "export const z = '';\n",
        );
        watcher.wait_for_compilation(|lines| {
            lines
                .iter()
                .any(|line| line.starts_with("a.ts(3,14): error TS2322"))
        });
        save(
            &directory.join("node_modules/lib/index.ts"),
            "export const z = 2;\n",
        );
        watcher.wait_for_compilation(|lines| {
            lines.iter().any(|line| line.contains("Found 0 errors."))
        });
        fs::remove_file(directory.join("dep.ts")).unwrap();
        watcher.wait_for_compilation(|lines| {
            lines
                .iter()
                .any(|line| line.starts_with("a.ts(1,19): error TS2307"))
        });
    }
}

/// A config for the config tests: with strict null checks or without,
/// compiling to `target`, with declarations, maps and, when `incremental`,
/// build info.
fn config_for(strict: bool, target: &str, incremental: bool) -> String {
    format!(
        r#"{{ "compilerOptions": {{ "target": "{target}", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "strictNullChecks": {strict}, "skipLibCheck": true, "types": [], "rootDir": ".", "outDir": "out", "declaration": true, "sourceMap": true, "incremental": {incremental} }} }}"#
    )
}

/// `a.ts` of the config tests: rejected under strict null checks, and
/// compiled to other JavaScript for an older target. `scoped` gives it a
/// tsover scope.
fn config_source(scoped: bool) -> String {
    let first = match scoped {
        true => "'use tsover'; import { Operator } from 'tsover-runtime'; type N = number & { [Operator.plus](a: N, b: number): string }; declare const a: N; export const x = a + 1;",
        false => "export const x = 42;",
    };
    format!("{first}\nexport const y: number = null;\nexport const z = globalThis?.Number(2);\n")
}

/// A config test's project: `a.ts` with `config`, and with `fillers` plain
/// files beside it, so that compiling takes a while.
fn config_project(name: &str, config: &str, source: &str, fillers: usize) -> std::path::PathBuf {
    let fillers: Vec<(String, String)> = (0..fillers)
        .map(|index| {
            (
                format!("f{index}.ts"),
                format!("export const f{index} = {index};\n"),
            )
        })
        .collect();
    let mut files: Vec<(&str, &str)> = vec![("tsconfig.json", config), ("a.ts", source)];
    files.extend(
        fillers
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str())),
    );
    project(name, &files)
}

/// What a compilation of a config test's project left: `a.ts`'s
/// JavaScript, map and declaration, the options its build info records,
/// and the outputs it wrote beside the sources, where no config of the
/// tests puts any.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Left {
    outputs: [Option<String>; 3],
    options: Option<serde_json::Value>,
    beside: Vec<&'static str>,
}

fn left(directory: &Path) -> Left {
    let outputs = ["out/a.js", "out/a.js.map", "out/a.d.ts"]
        .map(|file| fs::read_to_string(directory.join(file)).ok());
    let options = fs::read_to_string(directory.join("out/tsconfig.tsbuildinfo"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|info| info.get("options").cloned());
    let beside = ["a.js", "a.d.ts", "tsconfig.tsbuildinfo"]
        .into_iter()
        .filter(|file| directory.join(file).exists())
        .collect();
    Left {
        outputs,
        options,
        beside,
    }
}

/// What a fresh run of `args` gives for `a.ts` with `config`: its exit
/// code, how many errors it reports, and what it leaves.
struct Fresh {
    code: i32,
    errors: usize,
    left: Left,
}

fn fresh(name: &str, config: &str, source: &str, args: &[&str]) -> Fresh {
    let directory = config_project(name, config, source, 0);
    let run = tsover(args, &directory);
    Fresh {
        code: run.code,
        errors: run
            .stdout
            .lines()
            .filter(|line| line.contains("error TS"))
            .count(),
        left: left(&directory),
    }
}

/// Waits until the watcher reported again after its first `reports`
/// reports, its last report counts the errors `fresh` reports, and it left
/// what `fresh` left. Returns how many reports it made by then.
fn settles_as(watcher: &mut Watcher, directory: &Path, reports: usize, fresh: &Fresh) -> usize {
    let deadline = Instant::now() + WAIT;
    loop {
        let counts = reported_errors(watcher.drain());
        let now = left(directory);
        if counts.len() > reports && counts.last() == Some(&fresh.errors) && now == fresh.left {
            return counts.len();
        }
        assert!(
            Instant::now() < deadline,
            "tsc {}: expected {} errors and {:?}, have reports {counts:?} and {now:?}\n{}",
            watcher.args.join(" "),
            fresh.errors,
            fresh.left,
            watcher.seen.join("\n")
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Stops the watcher and runs `args` once in its directory, which must
/// give what `fresh` gave: no build info of the watcher's calls an
/// outdated build current.
fn agrees_in_place(watcher: Watcher, directory: &Path, args: &[&str], fresh: &Fresh) {
    let name = watcher.args.join(" ");
    drop(watcher);
    let again = tsover(args, directory);
    assert_eq!(
        (again.code, left(directory)),
        (fresh.code, fresh.left.clone()),
        "{name} in {}: {}",
        directory.display(),
        again.stdout
    );
}

/// Waits until the watcher is compiling: it holds the lock on the project
/// directory, which a build holds while it builds and a `-p` watcher while
/// it writes. Once the watcher reported instead, it compiled too fast to be
/// caught, and what follows comes after. Elsewhere than on Unix, where a
/// directory is not opened to be locked, until a moment after it started.
#[cfg(unix)]
fn while_compiling(directory: &Path, watcher: &mut Watcher) {
    let deadline = Instant::now() + WAIT;
    loop {
        let file = fs::File::open(directory).unwrap();
        if file.try_lock_shared().is_err() {
            return;
        }
        drop(file);
        if !reported_errors(watcher.drain()).is_empty() {
            return;
        }
        assert!(
            watcher.child.try_wait().unwrap().is_none(),
            "the watcher ended"
        );
        assert!(Instant::now() < deadline, "the watcher never compiled");
        thread::sleep(Duration::from_micros(300));
    }
}

#[cfg(not(unix))]
fn while_compiling(_: &Path, _: &mut Watcher) {
    thread::sleep(Duration::from_millis(40));
}

/// Saves `text` in place, as some editors do: the file is empty for `gap`
/// first.
fn save_in_place(path: &Path, text: &str, gap: Duration) {
    fs::File::create(path).unwrap();
    thread::sleep(gap);
    fs::write(path, text).unwrap();
}

/// The modes of the config tests: `-p -w`, `-p -w` of an incremental
/// project, which build mode watches, and `-b -w`.
const CONFIG_MODES: [(&str, &[&str], bool); 3] = [
    ("p", &["-p", "."], false),
    ("i", &["-p", "."], true),
    ("b", &["-b"], true),
];

/// A config saved while a build watcher builds, after the build read it: the
/// watcher reports, writes and records in its build info what the new
/// config gives, as a fresh build of it does, and a run in place afterwards
/// agrees. The config is saved by renaming a copy over it, or in place.
#[test]
fn a_build_watcher_follows_a_config_saved_while_it_builds() {
    thread::scope(|scope| {
        for scoped in [false, true] {
            for (mode, args, incremental) in &CONFIG_MODES[1..] {
                for trial in 0..3 {
                    scope.spawn(move || {
                        let source = config_source(scoped);
                        let after = config_for(true, "ES2017", *incremental);
                        let name = format!("config-during-{scoped}-{mode}-{trial}");
                        let fresh = fresh(&format!("{name}-fresh"), &after, &source, args);
                        assert_eq!(fresh.errors, 1, "{name}");
                        let before = config_for(false, "ES2022", *incremental);
                        let directory = config_project(&name, &before, &source, FILLERS);
                        let watch: Vec<&str> = args.iter().copied().chain(["-w"]).collect();
                        let mut watcher = Watcher::start(&watch, &directory);
                        while_compiling(&directory, &mut watcher);
                        let config = directory.join("tsconfig.json");
                        match trial % 2 {
                            0 => save(&config, &after),
                            _ => fs::write(&config, &after).unwrap(),
                        }
                        settles_as(&mut watcher, &directory, 0, &fresh);
                        agrees_in_place(watcher, &directory, args, &fresh);
                    });
                }
            }
        }
    });
}

/// Saves of a config a few milliseconds apart after a watcher reported:
/// once they settle, what it reports and leaves, JavaScript, maps and the
/// options in its build info, are what the last config gives, and not what
/// one in between did.
#[test]
fn a_watcher_settles_on_what_its_last_config_gives() {
    let sequences: [&[(bool, &str)]; 2] = [
        &[(false, "ES2017"), (true, "ES2019"), (false, "ES2022")],
        &[(true, "ES2017"), (false, "ES2019"), (true, "ES2017")],
    ];
    thread::scope(|scope| {
        for scoped in [false, true] {
            for (mode, args, incremental) in CONFIG_MODES {
                for (index, sequence) in sequences.into_iter().enumerate() {
                    scope.spawn(move || {
                        let source = config_source(scoped);
                        let (strict, target) = sequence[sequence.len() - 1];
                        let last = config_for(strict, target, incremental);
                        let name = format!("config-sequence-{scoped}-{mode}-{index}");
                        let fresh = fresh(&format!("{name}-fresh"), &last, &source, args);
                        let first = config_for(!sequence[0].0, "ES2022", incremental);
                        let directory = config_project(&name, &first, &source, 0);
                        let watch: Vec<&str> = args.iter().copied().chain(["-w"]).collect();
                        let mut watcher = Watcher::start(&watch, &directory);
                        let reports =
                            reported_errors(&watcher.wait_for("Watching for file changes.")).len();
                        let config = directory.join("tsconfig.json");
                        for (step, (strict, target)) in sequence.iter().enumerate() {
                            if step > 0 {
                                thread::sleep(Duration::from_millis(12));
                            }
                            save(&config, &config_for(*strict, target, incremental));
                        }
                        settles_as(&mut watcher, &directory, reports, &fresh);
                        agrees_in_place(watcher, &directory, args, &fresh);
                    });
                }
            }
        }
    });
}

/// A config deleted while a watcher waits, and written again a moment
/// later or once the watcher reported it missing, as the stock watcher
/// reports it: the watcher keeps watching for it, and compiles what the
/// new one gives.
#[test]
fn a_watcher_waits_for_a_deleted_config_to_come_back() {
    thread::scope(|scope| {
        for scoped in [false, true] {
            for delay in [Some(12), Some(25), Some(50), None] {
                scope.spawn(move || {
                    let source = config_source(scoped);
                    let after = config_for(true, "ES2019", false);
                    let name = format!("config-deleted-{scoped}-{delay:?}");
                    let fresh = fresh(&format!("{name}-fresh"), &after, &source, &["-p", "."]);
                    assert_eq!(fresh.errors, 1, "{name}");
                    let before = config_for(false, "ES2022", false);
                    let directory = config_project(&name, &before, &source, 0);
                    let mut watcher = Watcher::start(&["-p", ".", "-w"], &directory);
                    watcher.wait_for("Watching for file changes.");
                    let config = directory.join("tsconfig.json");
                    fs::remove_file(&config).unwrap();
                    match delay {
                        Some(delay) => thread::sleep(Duration::from_millis(delay)),
                        None => {
                            let lines = watcher.wait_for("Watching for file changes.");
                            assert!(
                                lines.iter().any(|line| line
                                    .starts_with("error TS5083: Cannot read file '")
                                    && line.ends_with("tsconfig.json'.")),
                                "{name}: {lines:?}"
                            );
                        }
                    }
                    save(&config, &after);
                    settles_as(&mut watcher, &directory, 1, &fresh);
                    agrees_in_place(watcher, &directory, &["-p", "."], &fresh);
                });
            }
        }
    });
}

/// A config saved in place, empty for a moment, while a watcher compiles
/// or as the change it then compiles: the watcher reads it once it holds
/// still, and never compiles the empty config, which would write beside
/// the sources.
#[test]
fn a_watcher_reads_a_config_saved_in_place_once_it_holds_still() {
    thread::scope(|scope| {
        for scoped in [false, true] {
            for (mode, args, incremental) in CONFIG_MODES {
                for during in [true, false] {
                    scope.spawn(move || {
                        let source = config_source(scoped);
                        let after = config_for(true, "ES2017", incremental);
                        let name = format!("config-in-place-{scoped}-{mode}-{during}");
                        let fresh = fresh(&format!("{name}-fresh"), &after, &source, args);
                        let before = config_for(false, "ES2022", incremental);
                        let fillers = if during { FILLERS } else { 0 };
                        let directory = config_project(&name, &before, &source, fillers);
                        let watch: Vec<&str> = args.iter().copied().chain(["-w"]).collect();
                        let mut watcher = Watcher::start(&watch, &directory);
                        let reports = match during {
                            true => {
                                while_compiling(&directory, &mut watcher);
                                0
                            }
                            false => {
                                reported_errors(&watcher.wait_for("Watching for file changes."))
                                    .len()
                            }
                        };
                        let config = directory.join("tsconfig.json");
                        save_in_place(&config, &after, Duration::from_millis(60));
                        settles_as(&mut watcher, &directory, reports, &fresh);
                        agrees_in_place(watcher, &directory, args, &fresh);
                    });
                }
            }
        }
    });
}
