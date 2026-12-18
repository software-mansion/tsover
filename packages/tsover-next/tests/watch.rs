//! `tsc --watch` and `tsc -b --watch`: edits show up as new diagnostics, and
//! shutting down leaves no compiler process behind.
mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::*;

const WAIT: Duration = Duration::from_secs(30);

struct Watcher {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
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
            .stderr(Stdio::inherit())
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
        Self {
            child,
            lines,
            seen: Vec::new(),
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
                Err(_) => panic!("no {text:?} in:\n{}", self.seen.join("\n")),
            }
        }
    }

    /// The compiler processes this watcher started.
    fn compilers(&self) -> Vec<u32> {
        let output = Command::new("pgrep")
            .args(["-P", &self.child.id().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }

    /// Waits for the watcher to exit and checks it took its compiler along.
    fn expect_exit(mut self, compilers: &[u32]) {
        let deadline = Instant::now() + WAIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the watcher did not stop");
            thread::sleep(Duration::from_millis(50));
        }
        for pid in compilers {
            let alive = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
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
            "vec/index.ts(37,10): error TS2365: Operator '-' cannot be applied to types 'Vec2f' and 'Vec2f'."
        )),
        "{lines:?}"
    );
    assert!(lines
        .last()
        .unwrap()
        .ends_with("Found 1 error. Watching for file changes."));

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
    let status = Command::new("kill")
        .args(["-INT", &watcher.child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    watcher.expect_exit(&compilers);
}
