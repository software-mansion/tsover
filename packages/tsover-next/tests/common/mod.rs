//! Helpers shared by the end-to-end test files: the built binary, the fixture
//! projects in `tests/fixtures`, and a minimal scripted editor for the
//! language server.
//!
//! Each test file is its own crate, so not every helper is used everywhere.
#![allow(dead_code)]

#[path = "../../src/rpc.rs"]
mod rpc;

use std::fs;
use std::io::BufReader;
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
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    }
}

pub fn lines(output: &Output) -> Vec<&str> {
    output.stdout.lines().collect()
}

pub struct Editor {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    next_id: u64,
}

impl Editor {
    pub fn start(workspace: &Path) -> Self {
        let mut child = Command::new(BINARY)
            .args(["tsc", "--lsp", "--stdio"])
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the tsover binary runs");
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
        let mut editor = Self {
            child,
            stdin,
            messages,
            next_id: 0,
        };
        let root = uri(workspace);
        editor.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": root,
                "workspaceFolders": [{ "uri": root, "name": "workspace" }],
                "capabilities": {
                    "textDocument": {
                        "diagnostic": {},
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                    },
                    "workspace": { "configuration": true, "workspaceFolders": true },
                },
            }),
        );
        editor.notify("initialized", json!({}));
        editor
    }

    pub fn send(&mut self, message: Value) {
        rpc::write_message(&mut self.stdin, &message).unwrap();
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let message = self
                .messages
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no answer to {method}"));
            if message.get("method").is_some() {
                // Play a minimal editor for the server's own requests.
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
                continue;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                assert!(message.get("error").is_none(), "{method} failed: {message}");
                return message["result"].clone();
            }
        }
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
        let items = report["items"].as_array().cloned().unwrap_or_default();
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
        let mut child = Command::new(program)
            .args(args)
            .current_dir(workspace)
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
        let mut editor = Self {
            child,
            stdin,
            messages,
            next_id: 0,
        };
        let root = uri(workspace);
        let mut client = json!({
            "textDocument": {
                "diagnostic": {},
                "hover": { "contentFormat": ["markdown", "plaintext"] },
            },
            "workspace": { "configuration": true, "workspaceFolders": true },
        });
        Self::merge(&mut client, capabilities);
        editor.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": root,
                "workspaceFolders": [{ "uri": root, "name": "workspace" }],
                "capabilities": client,
            }),
        );
        editor.notify("initialized", json!({}));
        editor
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
    pub fn wait_for(&mut self, id: &Value, method: &str) -> (Value, Vec<Value>) {
        let mut seen = Vec::new();
        loop {
            let message = self
                .messages
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no answer to {method}"));
            if message.get("method").is_some() {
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
                seen.push(message);
                continue;
            }
            if message.get("id") == Some(id) {
                return (message, seen);
            }
        }
    }

    /// Lets the server settle, returning what it said meanwhile.
    pub fn idle(&mut self, time: Duration) -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + time;
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            match self.messages.recv_timeout(left) {
                Ok(message) => {
                    if let (Some(id), Some(_)) = (message.get("id"), message.get("method")) {
                        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null }));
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
