//! Helpers shared by the end-to-end test files: the built binary, the fixture
//! projects in `tests/fixtures`, and a minimal scripted editor for the
//! language server.
//!
//! Each test file is its own crate, so not every helper is used everywhere.
#![allow(dead_code)]

#[path = "../../src/rpc.rs"]
mod rpc;

use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

pub const BINARY: &str = env!("CARGO_BIN_EXE_tsover");

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

pub fn scratch(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("e2e")
        .join(name);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

pub struct Output {
    pub code: i32,
    pub stdout: String,
}

pub fn tsc(project: &str, extra: &[&str]) -> Output {
    let output = Command::new(BINARY)
        .args(["tsc", "-p", ".", "--pretty", "false"])
        .args(extra)
        .current_dir(fixture(project))
        .output()
        .expect("the tsover binary runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    Output {
        code: exit_code(output.status),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    }
}

pub fn lines(output: &Output) -> Vec<&str> {
    output.stdout.lines().collect()
}

pub struct Editor {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    next_id: u64,
    /// Answers that arrived while another one was awaited, by id.
    answers: HashMap<String, Value>,
}

impl Editor {
    pub fn start(workspace: &Path) -> Self {
        let mut editor = Self::launch(
            Path::new(BINARY),
            &["tsc", "--lsp", "--stdio"],
            workspace,
            &[],
        );
        editor.initialize(workspace, json!({}));
        editor
    }

    pub fn send(&mut self, message: Value) {
        rpc::write_message(self.stdin.as_mut().expect("stdin is open"), &message).unwrap();
    }

    /// Writes bytes as they are, framing and all.
    pub fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    /// Closes the server's input, as an editor that goes away does.
    pub fn close_input(&mut self) {
        self.stdin = None;
    }

    /// Sends a request without waiting for its answer. Returns its id.
    pub fn start_request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = json!(self.next_id);
        let mut message = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(message);
        id
    }

    /// Answers a request of the server's the way a minimal editor would.
    fn answer_server(&mut self, message: &Value) {
        if let Some(request_id) = message.get("id") {
            let result = match message["method"].as_str() {
                Some("workspace/configuration") => {
                    let count = message["params"]["items"].as_array().map_or(0, Vec::len);
                    json!(vec![Value::Null; count])
                }
                _ => Value::Null,
            };
            self.send(json!({ "jsonrpc": "2.0", "id": request_id, "result": result }));
        }
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let (message, _) = self.wait_for(&json!(id), method);
        assert!(message.get("error").is_none(), "{method} failed: {message}");
        message["result"].clone()
    }

    /// The answer to a request [`start_request`](Self::start_request) sent,
    /// which must not be an error.
    pub fn result_of(&mut self, id: &Value, method: &str) -> Value {
        let (message, _) = self.wait_for(id, method);
        assert!(message.get("error").is_none(), "{method} failed: {message}");
        message["result"].clone()
    }

    pub fn open(&mut self, path: &Path) -> String {
        let text = fs::read_to_string(path).unwrap();
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri(path), "languageId": "typescript", "version": 1, "text": text } }),
        );
        text
    }

    pub fn diagnostics(&mut self, path: &Path) -> Vec<Value> {
        let report = self.request(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri(path) } }),
        );
        assert_eq!(report["kind"], "full", "{report}");
        let items = report["items"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("a full report without items: {report}"));
        // Errors and warnings only: hints such as "unused import" are not the point here.
        items
            .into_iter()
            .filter(|item| {
                item["severity"]
                    .as_u64()
                    .is_some_and(|severity| severity <= 2)
            })
            .collect()
    }

    pub fn hover(&mut self, path: &Path, line: u32, character: u32) -> String {
        let result = self.request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": character } }),
        );
        result["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// The stock compiler, as `tsover where` names it: what tsover is
    /// compared against.
    pub fn stock_compiler() -> PathBuf {
        let location = Command::new(BINARY).arg("where").output().unwrap();
        let location = String::from_utf8_lossy(&location.stdout).into_owned();
        PathBuf::from(
            location
                .lines()
                .find_map(|line| line.strip_prefix("compiler: "))
                .expect("`tsover where` names the compiler"),
        )
    }

    /// The stock language server, with nothing in between.
    pub fn start_stock(workspace: &Path) -> Self {
        Self::start_program(
            &Self::stock_compiler(),
            &["--lsp", "--stdio"],
            workspace,
            json!({}),
        )
    }

    /// tsover's language server, with extra client capabilities.
    pub fn start_with(workspace: &Path, capabilities: Value) -> Self {
        Self::start_program(Path::new(BINARY), &["lsp"], workspace, capabilities)
    }

    /// Starts a language server and initializes it like `start` does, with
    /// `capabilities` merged into the client capabilities.
    pub fn start_program(
        program: &Path,
        args: &[&str],
        workspace: &Path,
        capabilities: Value,
    ) -> Self {
        let mut editor = Self::launch(program, args, workspace, &[]);
        editor.initialize(workspace, capabilities);
        editor
    }

    /// Starts a language server without initializing it, with extra
    /// environment variables.
    pub fn launch(
        program: &Path,
        args: &[&str],
        workspace: &Path,
        environment: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(workspace)
            .envs(environment.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the language server runs");
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(message)) = rpc::read_message(&mut stdout) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            messages,
            next_id: 0,
            answers: HashMap::new(),
        }
    }

    /// Initializes the server like `start` does, with `capabilities` merged
    /// into the client capabilities.
    pub fn initialize(&mut self, workspace: &Path, capabilities: Value) {
        let root = uri(workspace);
        let mut client = json!({
            "textDocument": {
                "diagnostic": {},
                "hover": { "contentFormat": ["markdown", "plaintext"] },
            },
            "workspace": { "configuration": true, "workspaceFolders": true },
        });
        Self::merge(&mut client, capabilities);
        self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": root,
                "workspaceFolders": [{ "uri": root, "name": "workspace" }],
                "capabilities": client,
            }),
        );
        self.notify("initialized", json!({}));
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn open_text(&mut self, path: &Path, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri(path), "languageId": "typescript", "version": 1, "text": text } }),
        );
    }

    pub fn change(&mut self, path: &Path, version: i64, changes: Value) {
        self.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": uri(path), "version": version }, "contentChanges": changes }),
        );
    }

    pub fn configure(&mut self, typescript: Value) {
        self.notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": { "typescript": typescript } }),
        );
    }

    /// Sends a request and waits for its answer, which may be an error. The
    /// server's requests and notifications seen meanwhile come back too.
    pub fn exchange(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.next_id += 1;
        let id = json!(format!("request-{}", self.next_id));
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.wait_for(&id, method)
    }

    /// Waits for the answer to the request with `id`.
    /// Answers to other requests that arrive meanwhile are kept for later.
    pub fn wait_for(&mut self, id: &Value, method: &str) -> (Value, Vec<Value>) {
        let mut seen = Vec::new();
        if let Some(message) = self.answers.remove(&id.to_string()) {
            return (message, seen);
        }
        loop {
            let message = self
                .messages
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no answer to {method}"));
            if message.get("method").is_some() {
                // Play a minimal editor for the server's own requests.
                self.answer_server(&message);
                seen.push(message);
                continue;
            }
            let Some(answered) = message.get("id").cloned() else {
                panic!("a message that is neither a request nor an answer: {message}");
            };
            if &answered == id {
                return (message, seen);
            }
            let previous = self.answers.insert(answered.to_string(), message);
            assert!(previous.is_none(), "two answers to {answered}");
        }
    }

    /// The next message the server sends that is not an answer, which is
    /// handled the way `wait_for` handles it. Answers are kept for later.
    pub fn next_from_server(&mut self, within: Duration) -> Option<Value> {
        let deadline = std::time::Instant::now() + within;
        loop {
            let left = deadline.checked_duration_since(std::time::Instant::now())?;
            let message = self.messages.recv_timeout(left).ok()?;
            if message.get("method").is_some() {
                self.answer_server(&message);
                return Some(message);
            }
            if let Some(answered) = message.get("id").cloned() {
                self.answers.insert(answered.to_string(), message);
            }
        }
    }

    /// Waits for the process to exit. Returns its exit code, or `None` if it
    /// is still running after `within`.
    pub fn wait_exit(&mut self, within: Duration) -> Option<i32> {
        let deadline = std::time::Instant::now() + within;
        while std::time::Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status.code().unwrap_or(-1));
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// Lets the server settle, returning what it said meanwhile.
    pub fn idle(&mut self, time: Duration) -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + time;
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            match self.messages.recv_timeout(left) {
                Ok(message) => {
                    if message.get("method").is_some() {
                        self.answer_server(&message);
                    } else if let Some(id) = message.get("id") {
                        self.answers.insert(id.to_string(), message.clone());
                    }
                    seen.push(message);
                }
                Err(_) => break,
            }
        }
        seen
    }

    /// Adds `extra` into `base`, object by object.
    pub fn merge(base: &mut Value, extra: Value) {
        match (base, extra) {
            (Value::Object(base), Value::Object(extra)) => {
                for (key, value) in extra {
                    Self::merge(base.entry(key).or_insert(Value::Null), value);
                }
            }
            (base, extra) => *base = extra,
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn uri(path: &Path) -> String {
    // `D:\dir\file.ts` is `file:///D:/dir/file.ts`.
    let text = path.to_str().unwrap().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

pub fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": { "line": start.0, "character": start.1 },
        "end": { "line": end.0, "character": end.1 },
    })
}

/// Copies a fixture into a fresh scratch directory and returns its path.
pub fn copy_fixture(fixture_name: &str, scratch_name: &str) -> PathBuf {
    let directory = scratch(scratch_name);
    copy_dir(&fixture(fixture_name), &directory);
    directory
}

pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The stock compiler itself, with its own lib files: the one the overlay
/// `tsover where` reports was made from, as the overlay's marker records it.
pub fn stock_tsc() -> PathBuf {
    let overlay = overlay_tsc();
    let marker = fs::read_to_string(overlay.parent().unwrap().join(".tsover-overlay"))
        .expect("the overlay has a marker");
    PathBuf::from(
        marker
            .lines()
            .nth(1)
            .expect("the marker names the compiler"),
    )
}

/// The stock compiler tsover drives, in its lib overlay, as `tsover where`
/// reports it.
pub fn overlay_tsc() -> PathBuf {
    let output = Command::new(BINARY)
        .arg("where")
        .output()
        .expect("the tsover binary runs");
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("compiler:"))
        .expect("tsover where names the compiler");
    PathBuf::from(line.trim())
}

pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run(program: &Path, args: &[&str], directory: &Path) -> Run {
    let output = Command::new(program)
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("cannot run {}: {error}", program.display()));
    Run {
        code: exit_code(output.status),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A process's exit code, or for one a signal ended, which has none, the
/// signal's number negated, so that a failed comparison says which it was.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None::<i32>;
    status
        .code()
        .unwrap_or_else(|| signal.map_or(-1, |signal| -signal))
}

/// `tsover tsc <args>` in `directory`.
pub fn tsover(args: &[&str], directory: &Path) -> Run {
    let mut full = vec!["tsc"];
    full.extend_from_slice(args);
    run(Path::new(BINARY), &full, directory)
}

/// Replaces the clock time that starts build and watch status lines.
pub fn without_times(text: &str) -> String {
    text.lines()
        .map(|line| {
            let (prefix, rest) = match line.strip_prefix("[\u{1b}[90m") {
                Some(rest) => ("[", rest),
                None => ("", line),
            };
            let is_time = rest.len() > 11
                && rest.as_bytes()[2] == b':'
                && rest.as_bytes()[5] == b':'
                && (rest[8..].starts_with(" AM") || rest[8..].starts_with(" PM"));
            if is_time {
                format!("{prefix}<time>{}", &rest[11..])
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every file under `directory` but build info, by relative path.
pub fn tree(directory: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, directory: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path
                .extension()
                .is_none_or(|extension| extension != "tsbuildinfo")
            {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(directory, directory, &mut out);
    out
}

/// Runs `args` with the stock compiler and with tsover, each in its own copy
/// of `fixture`, twice in a row, and expects the same output, exit codes and
/// files. Returns tsover's first run.
pub fn same_as_stock(fixture_name: &str, args: &[&str]) -> Run {
    let name = format!(
        "{fixture_name}-{}",
        args.join("_").replace(['/', '.', '-'], "")
    );
    let stock_dir = copy_fixture(fixture_name, &format!("stock/{name}"));
    let ours_dir = copy_fixture(fixture_name, &format!("ours/{name}"));
    let stock = stock_tsc();
    let mut first = None;
    for round in 1..=2 {
        let expected = run(&stock, args, &stock_dir);
        let actual = tsover(args, &ours_dir);
        let clean = |run: &Run, directory: &Path| {
            // The compiler prints paths with forward slashes on every platform.
            let native = directory.to_str().unwrap();
            without_times(&run.stdout)
                .replace(native, "<dir>")
                .replace(&native.replace('\\', "/"), "<dir>")
        };
        assert_eq!(
            clean(&actual, &ours_dir),
            clean(&expected, &stock_dir),
            "output of {args:?}, round {round}"
        );
        assert_eq!(
            actual.code, expected.code,
            "exit code of {args:?}, round {round}"
        );
        assert_eq!(
            actual.stderr, expected.stderr,
            "stderr of {args:?}, round {round}"
        );
        first.get_or_insert(actual);
    }
    let (expected, actual) = (tree(&stock_dir), tree(&ours_dir));
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "files after {args:?}"
    );
    for (path, contents) in &expected {
        assert!(actual[path] == *contents, "{path} differs after {args:?}");
    }
    first.unwrap()
}

// --- Processes ----------------------------------------------------------------

/// Whether a process is running, as opposed to gone or a zombie.
pub fn process_alive(pid: u32) -> bool {
    if cfg!(windows) {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        return String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""));
    }
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

/// The processes `pid` started that are still around.
pub fn child_processes(pid: u32) -> Vec<u32> {
    let output = if cfg!(windows) {
        // A console host can be attached to a child; it is not ours.
        let script = format!(
            "Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid}' | Where-Object {{ $_.Name -ne 'conhost.exe' }} | ForEach-Object {{ $_.ProcessId }}"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .unwrap()
    } else {
        Command::new("pgrep")
            .args(["-P", &pid.to_string()])
            .output()
            .unwrap()
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

/// Ends a process without giving it a chance to clean up.
pub fn kill_process(pid: u32) {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("taskkill");
        command.args(["/F", "/PID", &pid.to_string()]);
        command
    } else {
        let mut command = Command::new("kill");
        command.args(["-9", &pid.to_string()]);
        command
    };
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
}

// --- Projects written by the test -----------------------------------------------

/// Compiler options for a project written by a test: like the fixtures', with
/// `extra` (JSON members, with a leading comma) added.
pub fn options_with(extra: &str) -> String {
    format!(
        r#"{{ "compilerOptions": {{ "target": "ES2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "strict": true, "skipLibCheck": true, "types": [], "rootDir": ".", "outDir": "out"{extra} }} }}"#
    )
}

/// A scratch project with these files.
pub fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let directory = scratch(name);
    write_files(&directory, files);
    directory
}

pub fn write_files(directory: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = directory.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// Runs `program` with stdin a pipe that is closed at once, which stops a
/// watcher, so that a run that wrongly starts watching still ends.
pub fn run_closing_stdin(program: &Path, args: &[&str], directory: &Path) -> Run {
    let child = Command::new(program)
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("cannot run {}: {error}", program.display()));
    let output = child.wait_with_output().unwrap();
    Run {
        code: exit_code(output.status),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Runs `args` with the stock compiler and with tsover, each in its own
/// copy of `files`, and expects the same output and exit code. Returns the
/// directories, stock's first.
pub fn same_as_stock_for(name: &str, files: &[(&str, &str)], args: &[&str]) -> (PathBuf, PathBuf) {
    let stock_dir = project(&format!("stock/{name}"), files);
    let ours_dir = project(&format!("ours/{name}"), files);
    let expected = run_closing_stdin(&stock_tsc(), args, &stock_dir);
    let mut full = vec!["tsc"];
    full.extend_from_slice(args);
    let actual = run_closing_stdin(Path::new(BINARY), &full, &ours_dir);
    let clean = |run: &Run, directory: &Path| {
        let native = directory.to_str().unwrap();
        without_times(&run.stdout)
            .replace(native, "<dir>")
            .replace(&native.replace('\\', "/"), "<dir>")
    };
    assert_eq!(
        clean(&actual, &ours_dir),
        clean(&expected, &stock_dir),
        "output of {args:?}"
    );
    assert_eq!(actual.code, expected.code, "exit code of {args:?}");
    assert_eq!(actual.stderr, expected.stderr, "stderr of {args:?}");
    (stock_dir, ours_dir)
}

// --- Build info -----------------------------------------------------------------

/// The build info files under `directory`, by relative path, with the mark
/// tsover adds to the compiler version taken out.
pub fn build_infos(directory: &Path) -> std::collections::BTreeMap<String, Value> {
    fn walk(root: &Path, directory: &Path, out: &mut std::collections::BTreeMap<String, Value>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "tsbuildinfo")
            {
                let mut value: Value =
                    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
                if let Some(version) = value["version"].as_str() {
                    let version = version.split('+').next().unwrap().to_string();
                    value["version"] = Value::String(version);
                }
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, value);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(directory, directory, &mut out);
    out
}

/// [`same_as_stock`], and build info that says the same as stock's.
pub fn same_as_stock_with_build_info(fixture_name: &str, args: &[&str]) -> Run {
    let run = same_as_stock(fixture_name, args);
    let name = format!(
        "{fixture_name}-{}",
        args.join("_").replace(['/', '.', '-'], "")
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("e2e");
    let expected = build_infos(&root.join("stock").join(&name));
    let actual = build_infos(&root.join("ours").join(&name));
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "build info after {args:?}"
    );
    for (path, value) in &expected {
        assert_eq!(&actual[path], value, "{path} after {args:?}");
    }
    run
}

/// A project with one scope and operators outside it on a type with an
/// overload: one beside an error, others that only get a warning, and
/// some suppressed (see [`PROBED_REPORT`]).
pub fn probed_project(name: &str, extra_options: &str) -> PathBuf {
    project(
        name,
        &[
            ("tsconfig.json", &options_with(extra_options)),
            (
                "vec.ts",
                "import { Operator } from 'tsover-runtime';\n\
                 export class V {\n  \
                   constructor(public x: number) {}\n  \
                   [Operator.plus](lhs: V, rhs: V): V {\n    \
                     return new V(lhs.x + rhs.x);\n  \
                   }\n\
                 }\n",
            ),
            (
                "main.ts",
                "import { V } from './vec';\n\
                 const a = new V(1);\n\
                 export function inside() {\n  \
                   'use tsover';\n  \
                   return a + a;\n\
                 }\n\
                 export const s = a + 'x';\n\
                 // @ts-ignore\n\
                 export const ignored = a + 'x';\n\
                 // @ts-expect-error\n\
                 export const expected = a + 'x';\n\
                 export let c = a;\n\
                 c += a;\n",
            ),
        ],
    )
}

/// What the fork reports for [`probed_project`], by location, category and
/// code, in its order.
pub const PROBED_REPORT: [&str; 3] = [
    "main.ts(7,20): warning TS95198",
    "main.ts(13,1): error TS2365",
    "main.ts(13,3): warning TS95198",
];

/// The location, category and code of each diagnostic line.
pub fn reported(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|line| !line.starts_with(' '))
        .filter_map(|line| {
            Some(line.split_once(": ")?.0.to_string() + ": " + line.split(": ").nth(1)?)
        })
        .collect()
}

/// The writer locks a run in `project` takes, the project and its `out`
/// directory, in the order every writer takes them (by device and inode).
#[cfg(unix)]
pub fn lock_order(project: &Path) -> [PathBuf; 2] {
    use std::os::unix::fs::MetadataExt;
    let key = |path: &Path| {
        let metadata = fs::metadata(path).unwrap();
        format!("{:x}:{:x}", metadata.dev(), metadata.ino())
    };
    let mut both = [project.to_path_buf(), project.join("out")];
    both.sort_by_key(|path| key(path));
    both
}

/// Waits until another process holds the lock on `directory`.
#[cfg(unix)]
pub fn until_locked_elsewhere(directory: &Path, child: &mut std::process::Child) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let file = fs::File::open(directory).unwrap();
        if file.try_lock().is_err() {
            return;
        }
        drop(file);
        assert!(child.try_wait().unwrap().is_none(), "ended before waiting");
        assert!(
            std::time::Instant::now() < deadline,
            "never took the first lock"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
