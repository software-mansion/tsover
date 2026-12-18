//! End-to-end tests: the built binary, the real TypeScript 7 compiler, and the
//! fixture projects in `tests/fixtures`.
//!
//! They need `pnpm install` (for the native compiler and `tsover-runtime`) and
//! a built `tsover-runtime` (`pnpm --filter tsover-runtime build`).

#[path = "../src/rpc.rs"]
#[allow(dead_code)]
mod rpc;

use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

const BINARY: &str = env!("CARGO_BIN_EXE_tsover");

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn scratch(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("e2e")
        .join(name);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

struct Output {
    code: i32,
    stdout: String,
}

fn tsc(project: &str, extra: &[&str]) -> Output {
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

fn lines(output: &Output) -> Vec<&str> {
    output.stdout.lines().collect()
}

#[test]
fn overloads_resolve_like_the_fork() {
    let output = tsc("operators", &[]);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0);
}

#[test]
fn the_stock_compiler_rejects_the_same_project() {
    // Sanity check that the middleware, not the fixture, is what makes the
    // previous test pass.
    let location = Command::new(BINARY).arg("where").output().unwrap();
    let location = String::from_utf8_lossy(&location.stdout).into_owned();
    let compiler = location
        .lines()
        .find_map(|line| line.strip_prefix("compiler: "))
        .expect("`tsover where` names the compiler");
    let output = Command::new(compiler)
        .args(["-p", ".", "--pretty", "false"])
        .current_dir(fixture("operators"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_ne!(output.status.code(), Some(0));
    assert!(stdout.contains("error TS2365"), "{stdout}");
}

#[test]
fn bad_operands_are_reported_as_operator_errors() {
    let output = tsc("errors", &[]);
    assert_eq!(
        lines(&output),
        [
            "errors.ts(5,10): error TS2365: Operator '+' cannot be applied to types 'Vec2f' and 'Vec3f'.",
            "errors.ts(10,10): error TS2365: Operator '-' cannot be applied to types 'Vec2f' and 'Vec2f'.",
            "errors.ts(15,3): error TS2365: Operator '+=' cannot be applied to types 'Vec2f' and 'number'.",
            "errors.ts(21,10): error TS2365: Operator '-' cannot be applied to types 'string' and 'number'.",
            "errors.ts(29,12): error TS2365: Operator '+' cannot be applied to types 'Vec2f' and 'number'.",
            "errors.ts(36,9): error TS2322: Type 'Vec2f' is not assignable to type 'string'.",
            "errors.ts(37,16): error TS2304: Cannot find name 'missing'.",
        ]
    );
    assert_eq!(output.code, 2);
}

#[test]
fn operators_outside_a_scope_get_an_explanation() {
    let output = tsc("out-of-scope", &[]);
    let lines = lines(&output);
    assert_eq!(lines.len(), 2, "{}", output.stdout);
    assert!(lines[0]
        .starts_with("expr.ts(3,23): error TS2365: Operator '+' cannot be applied to types"));
    assert_eq!(
        lines[1],
        "expr.ts(3,39): warning TS95198: Operator overloading for '+' is disabled outside of a 'use tsover' or 'use gpu' scope."
    );
}

#[test]
fn tsover_runtime_disable_turns_overloading_off() {
    let output = tsc("disabled", &[]);
    assert_eq!(
        lines(&output),
        [
            "expr.ts(5,23): error TS2365: Operator '+' cannot be applied to types 'Vec2f' and 'Vec2f'.",
            "expr.ts(5,39): warning TS95199: Operator overloading for '+' is disabled because \"tsover-runtime/disable\" has been imported in the program.",
        ]
    );
}

#[test]
fn emit_keeps_operators_and_types_declarations() {
    let out = scratch("emit-preserve");
    let output = tsc("emit", &["--outDir", out.to_str().unwrap()]);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0);

    // JavaScript is what the stock compiler emits for the file on disk...
    let javascript = fs::read_to_string(out.join("emit").join("main.js")).unwrap();
    assert!(
        javascript.contains("return a * (1 - t) + b * t;"),
        "{javascript}"
    );
    assert!(!javascript.contains("__tsover"), "{javascript}");
    // ...while declarations carry the types the overloads produce.
    let declarations = fs::read_to_string(out.join("emit").join("main.d.ts")).unwrap();
    assert!(
        declarations
            .contains("export declare function lerp(a: Vec2f, b: Vec2f, t: number): Vec2f;"),
        "{declarations}"
    );
    assert!(
        declarations.contains("export declare const result: Vec2f;"),
        "{declarations}"
    );
}

#[test]
fn emit_can_rewrite_operators_into_runtime_calls() {
    let out = scratch("emit-rewrite");
    let output = tsc(
        "emit",
        &["--outDir", out.to_str().unwrap(), "--rewriteOperators"],
    );
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0);

    let javascript = fs::read_to_string(out.join("emit").join("main.js")).unwrap();
    assert!(
        javascript.contains(
            "return __tsover_add(__tsover_mul(a, (__tsover_sub(1, t))), __tsover_mul(b, t));"
        ),
        "{javascript}"
    );
    // 'use gpu' functions are left for TypeGPU's own tooling.
    assert!(javascript.contains("return a + b;"), "{javascript}");
    assert!(!javascript.contains("satisfies"), "{javascript}");

    // The result runs as is: no bundler plugin involved.
    fs::write(out.join("package.json"), "{ \"type\": \"module\" }").unwrap();
    let script = "import 'tsover-runtime'; const { result } = await import('./emit/main.js'); console.log(result.x, result.y);";
    let run = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .current_dir(&out)
        .output()
        .expect("node is available");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "1 2",
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn transform_prints_the_runtime_rewrite() {
    let mut child = Command::new(BINARY)
        .args(["transform", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"function f(a: V, b: V) {\n  'use tsover';\n  return a + b;\n}\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "function f(a: V, b: V) {\n  'use tsover';\n  return __tsover_add(a , b);\n}\n"
    );
}

// --- Language server --------------------------------------------------------

struct Editor {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    next_id: u64,
}

impl Editor {
    fn start(workspace: &Path) -> Self {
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

    fn send(&mut self, message: Value) {
        rpc::write_message(&mut self.stdin, &message).unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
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

    fn open(&mut self, path: &Path) -> String {
        let text = fs::read_to_string(path).unwrap();
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri(path), "languageId": "typescript", "version": 1, "text": text } }),
        );
        text
    }

    fn diagnostics(&mut self, path: &Path) -> Vec<Value> {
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

    fn hover(&mut self, path: &Path, line: u32, character: u32) -> String {
        let result = self.request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri(path) }, "position": { "line": line, "character": character } }),
        );
        result["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.to_str().unwrap())
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({
        "start": { "line": start.0, "character": start.1 },
        "end": { "line": end.0, "character": end.1 },
    })
}

#[test]
fn the_language_server_speaks_in_the_users_coordinates() {
    let workspace = fixture("editor");
    let main = workspace.join("main.ts");
    let mut editor = Editor::start(&workspace);
    editor.open(&main);

    // `return a + b;` with a Vec2f and a Vec3f.
    let diagnostics = editor.diagnostics(&main);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["code"], 2365);
    assert_eq!(
        diagnostics[0]["message"],
        "Operator '+' cannot be applied to types 'Vec2f' and 'Vec3f'."
    );
    assert_eq!(diagnostics[0]["range"], range((11, 9), (11, 14)));

    // Hovering the operator shows the overload that was picked.
    assert!(editor
        .hover(&main, 5, 16)
        .contains("(operator) +<Vec2f, Vec2f>: Vec2f"));
    // Ordinary hovers land on the right identifier despite the rewrite.
    assert!(editor.hover(&main, 5, 8).contains("const sum: Vec2f"));
    assert!(editor.hover(&main, 5, 18).contains("(parameter) b: Vec2f"));
    // `math.ts` is not open in the editor. Its return type is only right
    // because the proxy showed the server the rewritten file.
    assert!(editor
        .hover(&main, 6, 9)
        .contains("midpoint(a: Vec2f, b: Vec2f): Vec2f"));

    // An incremental edit, expressed against the text the user sees.
    editor.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri(&main), "version": 2 },
            "contentChanges": [{ "range": range((11, 11), (11, 12)), "text": "*" }],
        }),
    );
    let diagnostics = editor.diagnostics(&main);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0]["message"],
        "Operator '*' cannot be applied to types 'Vec2f' and 'Vec3f'."
    );

    // Fixing the parameter type clears it.
    editor.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri(&main), "version": 3 },
            "contentChanges": [{ "range": range((9, 36), (9, 41)), "text": "Vec2f" }],
        }),
    );
    assert_eq!(editor.diagnostics(&main), Vec::<Value>::new());
}

#[test]
fn formatting_leaves_overloaded_expressions_alone() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved.ts");
    let text = "import { Vec2f } from '../shared/vec';\n\nexport function f(a: Vec2f, b: Vec2f) {\n  'use tsover';\n  const sum = a+b;\n  return   sum;\n}\n";
    let mut editor = Editor::start(&workspace);
    editor.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri(&path), "languageId": "typescript", "version": 1, "text": text } }),
    );
    let edits = editor.request(
        "textDocument/formatting",
        json!({ "textDocument": { "uri": uri(&path) }, "options": { "tabSize": 2, "insertSpaces": true } }),
    );
    // The stray spaces after `return` go; `a+b` is not touched, because the
    // formatter only ever saw `__tsover_add(a,b)` there.
    assert_eq!(
        edits,
        json!([{ "range": range((5, 8), (5, 11)), "newText": " " }])
    );
}

#[test]
fn rename_and_completions_ignore_the_scaffolding() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-rename.ts");
    let text = "import { Vec2f } from '../shared/vec';\n\nexport function f(position: Vec2f, velocity: Vec2f) {\n  'use tsover';\n  position += velocity;\n  return position.x;\n}\n";
    let mut editor = Editor::start(&workspace);
    editor.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri(&path), "languageId": "typescript", "version": 1, "text": text } }),
    );

    // `position += velocity` is checked as `position = __tsover_add(position, velocity)`.
    // The second `position` there is not the user's to rename.
    let edit = editor.request(
        "textDocument/rename",
        json!({ "textDocument": { "uri": uri(&path) }, "position": { "line": 2, "character": 18 }, "newName": "p" }),
    );
    let mut ranges: Vec<String> = Vec::new();
    let mut collect = |edits: &Value| {
        for edit in edits.as_array().into_iter().flatten() {
            assert_eq!(edit["newText"], "p");
            ranges.push(edit["range"].to_string());
        }
    };
    for (_, edits) in edit["changes"].as_object().into_iter().flatten() {
        collect(edits);
    }
    for change in edit["documentChanges"].as_array().into_iter().flatten() {
        collect(&change["edits"]);
    }
    ranges.sort();
    let mut expected = vec![
        range((2, 18), (2, 26)).to_string(),
        range((4, 2), (4, 10)).to_string(),
        range((5, 9), (5, 17)).to_string(),
    ];
    expected.sort();
    assert_eq!(ranges, expected);

    // Member completions after `position.` on the last line.
    let completions = editor.request(
        "textDocument/completion",
        json!({ "textDocument": { "uri": uri(&path) }, "position": { "line": 5, "character": 18 } }),
    );
    let labels: Vec<&str> = completions["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert_eq!(labels, ["x", "y"]);

    // Global completions never offer the helpers.
    let completions = editor.request(
        "textDocument/completion",
        json!({ "textDocument": { "uri": uri(&path) }, "position": { "line": 4, "character": 2 } }),
    );
    let labels: Vec<&str> = completions["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"position"), "{labels:?}");
    assert!(
        !labels.iter().any(|label| label.starts_with("__tsover")),
        "{labels:?}"
    );
}
