//! End-to-end tests of the language server proxy against the real server:
//! formatting, edits the server writes, and every other feature the server
//! advertises, compared with what the stock server says where that is the
//! right answer.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::{fixture, range, uri, Editor};

/// Applies LSP text edits (UTF-16 positions) to a text.
fn apply(text: &str, edits: &Value) -> String {
    let offset = |position: &Value| {
        let (line, character) = (
            position["line"].as_u64().unwrap() as usize,
            position["character"].as_u64().unwrap() as usize,
        );
        let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
        let mut units = 0;
        for (index, ch) in text[start..].char_indices() {
            if units >= character || ch == '\n' {
                return start + index;
            }
            units += ch.len_utf16();
        }
        text.len()
    };
    let mut edits: Vec<(usize, usize, String)> = edits
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| {
            (
                offset(&edit["range"]["start"]),
                offset(&edit["range"]["end"]),
                edit["newText"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    edits.sort_by_key(|edit| std::cmp::Reverse((edit.0, edit.1)));
    let mut text = text.to_string();
    for (start, end, new_text) in edits {
        text.replace_range(start..end, &new_text);
    }
    text
}

fn assert_no_scaffolding(text: &str) {
    assert!(!text.contains("__tsover"), "{text}");
    assert!(!text.contains("satisfies unknown"), "{text}");
}

fn text_document(path: &Path) -> Value {
    json!({ "uri": uri(path) })
}

// --- Formatting ---------------------------------------------------------------

const UNFORMATTED: &str = "import { Vec2f } from '../shared/vec';\n\nexport function f(a: Vec2f, b: Vec2f) {\n  'use tsover';\n  const sum = a+b*2;\n  let   c=a;\n  c+=b;\n    return   (sum)*c;\n}\n";

/// The same request, through tsover and straight to the stock server.
fn both(path: &Path, text: &str, method: &str, params: Value) -> (Value, Value) {
    let workspace = path.parent().unwrap();
    let mut answers = Vec::new();
    for stock in [false, true] {
        let mut editor = if stock {
            Editor::start_stock(workspace)
        } else {
            Editor::start(workspace)
        };
        editor.open_text(path, text);
        answers.push(editor.request(method, params.clone()));
    }
    let stock = answers.pop().unwrap();
    (answers.pop().unwrap(), stock)
}

#[test]
fn formatting_matches_the_stock_server() {
    let path = fixture("editor").join("unsaved-format.ts");
    let options = json!({ "tabSize": 2, "insertSpaces": true });

    let (edits, stock) = both(
        &path,
        UNFORMATTED,
        "textDocument/formatting",
        json!({ "textDocument": text_document(&path), "options": options }),
    );
    assert_eq!(edits, stock);
    let formatted = apply(UNFORMATTED, &edits);
    assert!(formatted.contains("const sum = a + b * 2;"), "{formatted}");
    assert!(
        formatted.contains("  c += b;\n  return (sum) * c;"),
        "{formatted}"
    );

    let (edits, stock) = both(
        &path,
        UNFORMATTED,
        "textDocument/rangeFormatting",
        json!({ "textDocument": text_document(&path), "options": options, "range": range((4, 0), (5, 12)) }),
    );
    assert_eq!(edits, stock);
    assert!(!edits.as_array().unwrap().is_empty());

    let (edits, stock) = both(
        &path,
        UNFORMATTED,
        "textDocument/onTypeFormatting",
        json!({ "textDocument": text_document(&path), "options": options, "position": { "line": 6, "character": 7 }, "ch": ";" }),
    );
    assert_eq!(edits, stock);
    assert!(!edits.as_array().unwrap().is_empty());
}

#[test]
fn formatting_leaves_no_trace_on_the_server() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-trace.ts");
    // An editor that lets the server register file watchers.
    let mut editor = Editor::start_with(
        &workspace,
        json!({ "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": true } } }),
    );
    editor.open_text(&path, UNFORMATTED);
    let (answer, mut seen) = editor.exchange(
        "textDocument/formatting",
        json!({ "textDocument": text_document(&path), "options": { "tabSize": 2, "insertSpaces": true } }),
    );
    assert!(answer.get("error").is_none(), "{answer}");
    seen.extend(editor.idle(Duration::from_millis(1500)));
    let symbols = editor.request("workspace/symbol", json!({ "query": "f" }));
    let mentions = |value: &Value| value.to_string().contains("tsover-lsp-");
    assert!(!seen.iter().any(mentions), "{seen:?}");
    assert!(!mentions(&symbols), "{symbols}");
}

// --- Edits written by the server ----------------------------------------------

#[test]
fn a_code_fix_that_moves_rewritten_code_writes_operators() {
    let workspace = fixture("editor-fixes");
    let path = workspace.join("defaults.ts");
    let mut editor = Editor::start(&workspace);
    let text = editor.open(&path);

    let diagnostics = editor.diagnostics(&path);
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic["message"]
                .as_str()
                .unwrap()
                .contains("isolatedDeclarations")
        })
        .unwrap_or_else(|| panic!("{diagnostics:?}"))
        .clone();
    assert_eq!(diagnostic["range"], range((6, 15), (6, 24)));
    let actions = editor.request(
        "textDocument/codeAction",
        json!({
            "textDocument": text_document(&path),
            "range": diagnostic["range"],
            "context": { "diagnostics": [diagnostic], "only": ["quickfix"] },
        }),
    );
    let extract = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["title"] == "Extract default export to variable")
        .unwrap_or_else(|| panic!("{actions}"));
    // The action points at the editor's own diagnostic object.
    assert_eq!(extract["diagnostics"], json!([diagnostic]));
    let edits = &extract["edit"]["changes"][uri(&path)];
    let fixed = apply(&text, edits);
    assert_no_scaffolding(&fixed);
    assert_eq!(
        fixed,
        text.replace(
            "export default a + b * 2;",
            "const _default_1: Vec2f = a + b * 2;\nexport default _default_1;"
        )
    );
}

#[test]
fn a_fix_for_an_operand_is_the_stock_servers() {
    // The diagnostic is on the left operand, where the helper call begins.
    let text = "'use tsover';\nimport { Vec2f } from '../shared/vec';\nconst v = new Vec2f(1, 2);\nexport const m = midpoint(v, v) + v;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-import.ts", text, json!({}));
    let document = json!({ "textDocument": text_document(&pair.path) });
    let missing = |editor: &mut Editor| -> Value {
        let report = editor.request("textDocument/diagnostic", document.clone());
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["code"] == 2304)
            .unwrap_or_else(|| panic!("{report}"))
            .clone()
    };
    let (ours, stock) = (missing(&mut pair.tsover), missing(&mut pair.stock));
    assert_eq!(ours, stock);
    let actions = pair.same(
        "textDocument/codeAction",
        json!({
            "textDocument": text_document(&pair.path),
            "range": ours["range"],
            "context": { "diagnostics": [ours], "only": ["quickfix"] },
        }),
    );
    assert!(actions.to_string().contains("./math"), "{actions}");
}

// --- Features that must look like the stock server's ---------------------------

const SAMPLE: &str = "import { Vec2f } from '../shared/vec';\nimport { midpoint } from './math';\n\nexport function f(a: Vec2f, b: Vec2f) {\n  'use tsover';\n  let c = a + b * 2;\n  c += b;\n  if (c.x > 0) {\n    c = midpoint(c, a * b);\n  }\n  return [c, a ** 2];\n}\n";

/// tsover and the stock server, side by side, with the same document open.
struct Pair {
    tsover: Editor,
    stock: Editor,
    path: std::path::PathBuf,
}

impl Pair {
    fn open(workspace: &Path, name: &str, text: &str, capabilities: Value) -> Self {
        Self::open_in(workspace, name, text, capabilities, &[])
    }

    /// Like `open`, with tsover's environment variables.
    fn open_in(
        workspace: &Path,
        name: &str,
        text: &str,
        capabilities: Value,
        environment: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        let path = workspace.join(name);
        let mut tsover =
            Editor::launch(Path::new(common::BINARY), &["lsp"], workspace, environment);
        tsover.initialize(workspace, capabilities.clone());
        let mut stock = Editor::start_program(
            &Editor::stock_compiler(),
            &["--lsp", "--stdio"],
            workspace,
            capabilities,
        );
        let language = language_of(name);
        for editor in [&mut tsover, &mut stock] {
            editor.notify(
                "textDocument/didOpen",
                json!({ "textDocument": { "uri": uri(&path), "languageId": language, "version": 1, "text": text } }),
            );
        }
        Self {
            tsover,
            stock,
            path,
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> (Value, Value) {
        (
            self.tsover.request(method, params.clone()),
            self.stock.request(method, params),
        )
    }

    /// Asks both and insists on the same answer. With `TSOVER_DIFF` set to a
    /// directory, a mismatch is also written there as two JSON files.
    fn same(&mut self, method: &str, params: Value) -> Value {
        let (tsover, mut stock) = self.ask(method, params.clone());
        // The stock server here has tsover's declarations in its lib, which
        // the stock compiler does not.
        if method == "textDocument/references" {
            if let Value::Array(locations) = &mut stock {
                locations.retain(|location| !in_tsovers_lib(location));
            }
        }
        if tsover != stock {
            if let Ok(directory) = std::env::var("TSOVER_DIFF") {
                let name = method.replace('/', "_");
                let write = |side: &str, value: &Value| {
                    std::fs::write(
                        format!("{directory}/{name}.{side}.json"),
                        serde_json::to_string_pretty(value).unwrap(),
                    )
                    .unwrap()
                };
                write("tsover", &tsover);
                write("stock", &stock);
            }
        }
        assert_eq!(tsover, stock, "{method} {params}");
        tsover
    }

    fn at(&self, line: u32, character: u32) -> Value {
        json!({ "textDocument": text_document(&self.path), "position": { "line": line, "character": character } })
    }
}

/// The language an editor names a file in by its extension.
fn language_of(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("tsx") => "typescriptreact",
        Some("js") => "javascript",
        Some("jsx") => "javascriptreact",
        _ => "typescript",
    }
}

/// Opens unsaved text in the language its extension names.
fn open_in_language(editor: &mut Editor, path: &Path, text: &str) {
    let language = language_of(&path.to_string_lossy());
    editor.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri(path), "languageId": language, "version": 1, "text": text } }),
    );
}

/// Both servers are ended the way an editor ends them, so the proxy
/// removes the scratch project it may have made, which killing it leaves.
impl Drop for Pair {
    fn drop(&mut self) {
        for editor in [&mut self.tsover, &mut self.stock] {
            editor.start_request("shutdown", Value::Null);
            editor.send(json!({ "jsonrpc": "2.0", "method": "exit" }));
            editor.wait_exit(Duration::from_secs(5));
        }
    }
}

fn semantic_token_capabilities() -> Value {
    json!({ "textDocument": { "semanticTokens": {
        "requests": { "full": true, "range": true },
        "tokenTypes": ["namespace", "type", "class", "enum", "interface", "struct", "typeParameter", "parameter", "variable", "property", "enumMember", "event", "function", "method", "macro", "keyword", "modifier", "comment", "string", "number", "regexp", "operator", "decorator"],
        "tokenModifiers": ["declaration", "definition", "readonly", "static", "deprecated", "abstract", "async", "modification", "documentation", "defaultLibrary"],
        "formats": ["relative"],
    } } })
}

#[test]
fn document_structure_matches_the_stock_server() {
    let mut pair = Pair::open(
        &fixture("editor"),
        "unsaved-structure.ts",
        SAMPLE,
        semantic_token_capabilities(),
    );
    let document = json!({ "textDocument": text_document(&pair.path) });
    let symbols = pair.same("textDocument/documentSymbol", document.clone());
    assert!(!symbols.as_array().unwrap().is_empty());
    pair.same("textDocument/foldingRange", document.clone());
    // Inside `a + b * 2`, `c += b`, the call and `a ** 2`.
    let positions: Vec<Value> = [(5, 10), (5, 14), (6, 2), (6, 7), (8, 17), (10, 13)]
        .iter()
        .map(|&(line, character)| json!({ "line": line, "character": character }))
        .collect();
    pair.same(
        "textDocument/selectionRange",
        json!({ "textDocument": text_document(&pair.path), "positions": positions }),
    );
}

/// Operators on numbers: the stock server types them like tsover does, so
/// every answer must be the same, types included.
const NUMERIC: &str = "export function f(a: number, b: number) {\n  'use tsover';\n  let c = a + b * 2;\n  c += b;\n  if (c > 0) {\n    c = Math.max(c, a * b);\n  }\n  return [c.toFixed(2), a ** 2, `${c - 1}`];\n}\n";

#[test]
fn answers_about_number_operators_match_the_stock_server() {
    let mut pair = Pair::open(
        &fixture("editor"),
        "unsaved-numeric.ts",
        NUMERIC,
        semantic_token_capabilities(),
    );
    for editor in [&mut pair.tsover, &mut pair.stock] {
        editor.configure(json!({ "inlayHints": {
            "parameterNames": { "enabled": "all" },
            "variableTypes": { "enabled": true },
            "functionLikeReturnTypes": { "enabled": true },
        } }));
    }
    let document = json!({ "textDocument": text_document(&pair.path) });
    let tokens = pair.same("textDocument/semanticTokens/full", document.clone());
    assert!(!tokens["data"].as_array().unwrap().is_empty());
    pair.same(
        "textDocument/semanticTokens/range",
        json!({ "textDocument": text_document(&pair.path), "range": range((2, 0), (6, 0)) }),
    );
    pair.same("textDocument/documentSymbol", document.clone());
    pair.same("textDocument/foldingRange", document.clone());
    let hints = pair.same(
        "textDocument/inlayHint",
        json!({ "textDocument": text_document(&pair.path), "range": range((0, 0), (9, 0)) }),
    );
    assert!(!hints.as_array().unwrap().is_empty());
    // Every identifier and keyword, but not the operators themselves: their
    // hover is tsover's own.
    for (line, text) in NUMERIC.lines().enumerate() {
        for (character, ch) in text.char_indices() {
            if !ch.is_alphanumeric() {
                continue;
            }
            let (line, character) = (line as u32, character as u32);
            pair.same("textDocument/hover", pair.at(line, character));
            pair.same("textDocument/definition", pair.at(line, character));
            pair.same("textDocument/signatureHelp", pair.at(line, character));
        }
    }
    let mut params = pair.at(4, 6);
    params["context"] = json!({ "includeDeclaration": true });
    pair.same("textDocument/references", params);
    pair.same("textDocument/documentHighlight", pair.at(3, 2));
}

#[test]
fn every_use_counts_once() {
    let mut pair = Pair::open(&fixture("editor"), "unsaved-uses.ts", SAMPLE, json!({}));
    // `c` is written twice in `c += b` once the rewrite spells it out.
    for (line, character) in [(5, 6), (6, 2), (8, 17)] {
        let highlights = pair.same("textDocument/documentHighlight", pair.at(line, character));
        assert_eq!(highlights.as_array().unwrap().len(), 6, "{highlights}");
        let mut params = pair.at(line, character);
        params["context"] = json!({ "includeDeclaration": true });
        let references = pair.same("textDocument/references", params);
        assert_eq!(references.as_array().unwrap().len(), 6, "{references}");
    }
    let prepared = pair.same("textDocument/prepareRename", pair.at(6, 2));
    assert_eq!(prepared["range"], range((6, 2), (6, 3)));
}

#[test]
fn signature_help_shows_the_call_the_user_wrote() {
    let mut pair = Pair::open(
        &fixture("editor"),
        "unsaved-signature.ts",
        SAMPLE,
        json!({}),
    );
    // Inside `midpoint(c, a * b)`, on the second argument, around the operator.
    for character in [20, 21, 22] {
        // The stock server cannot type `a * b`; only the shape must agree.
        let (help, stock) = pair.ask("textDocument/signatureHelp", pair.at(8, character));
        for field in ["activeSignature", "activeParameter"] {
            assert_eq!(help[field], stock[field], "{help} {stock}");
        }
        assert_eq!(help["signatures"].as_array().unwrap().len(), 1, "{help}");
        assert_eq!(
            help["signatures"][0]["parameters"],
            stock["signatures"][0]["parameters"]
        );
        let label = help["signatures"][0]["label"].as_str().unwrap();
        assert_eq!(label, "midpoint(a: Vec2f, b: Vec2f): Vec2f");
        assert_eq!(help["activeParameter"], 1, "{help}");
    }
    // Operators outside any call: no help at all, like the stock server.
    let (help, stock) = pair.ask("textDocument/signatureHelp", pair.at(5, 12));
    assert_eq!(help, stock);
    assert!(help.is_null(), "{help}");
}

#[test]
fn inlay_hints_and_calls_leave_out_the_helpers() {
    let mut pair = Pair::open(&fixture("editor"), "unsaved-hints.ts", SAMPLE, json!({}));
    for editor in [&mut pair.tsover, &mut pair.stock] {
        editor.configure(json!({ "inlayHints": {
            "parameterNames": { "enabled": "all" },
            "variableTypes": { "enabled": true },
            "functionLikeReturnTypes": { "enabled": true },
        } }));
    }
    let (hints, stock) = pair.ask(
        "textDocument/inlayHint",
        json!({ "textDocument": text_document(&pair.path), "range": range((0, 0), (12, 0)) }),
    );
    // Types differ where the stock server gives up on an operator; where the
    // hints go, and the parameter names, must not.
    let shape = |hints: &Value| -> Vec<(Value, Value, Value)> {
        hints
            .as_array()
            .unwrap()
            .iter()
            .map(|hint| {
                let label = if hint["kind"] == 2 {
                    hint["label"].clone()
                } else {
                    Value::Null
                };
                (hint["position"].clone(), hint["kind"].clone(), label)
            })
            .collect()
    };
    assert_eq!(shape(&hints), shape(&stock));
    let text = hints.to_string();
    assert!(text.contains("\"value\":\"a\""), "{text}");
    assert!(text.contains("\"value\":\"Vec2f\""), "{text}");
    assert!(!text.contains("lhs") && !text.contains("rhs"), "{text}");

    let items = pair.same("textDocument/prepareCallHierarchy", pair.at(3, 17));
    let item = items[0].clone();
    let calls = pair.same(
        "callHierarchy/outgoingCalls",
        json!({ "item": item.clone() }),
    );
    let names: Vec<&str> = calls
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["to"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["midpoint"]);
}

#[test]
fn completions_and_their_imports_land_where_the_stock_server_puts_them() {
    let text = SAMPLE
        .replace("import { midpoint } from './math';\n", "")
        .replace("  return [c, a ** 2];", "  c = a + b;\n  return midp");
    let mut pair = Pair::open(
        &fixture("editor"),
        "unsaved-complete.ts",
        &text,
        json!({ "textDocument": { "completion": { "completionItem": {
            "snippetSupport": true,
            "insertReplaceSupport": true,
            "labelDetailsSupport": true,
            "resolveSupport": { "properties": ["documentation", "detail", "additionalTextEdits"] },
        } } } }),
    );
    let (list, stock_list) = pair.ask("textDocument/completion", pair.at(10, 13));
    let find = |list: &Value| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == "midpoint")
            .unwrap_or_else(|| panic!("{list}"))
            .clone()
    };
    let (item, stock_item) = (find(&list), find(&stock_list));
    assert_eq!(item["textEdit"], stock_item["textEdit"]);
    let resolved = pair.tsover.request("completionItem/resolve", item);
    let stock_resolved = pair.stock.request("completionItem/resolve", stock_item);
    assert_eq!(
        resolved["additionalTextEdits"],
        stock_resolved["additionalTextEdits"]
    );
    let mut edits = resolved["additionalTextEdits"].as_array().unwrap().clone();
    assert!(!edits.is_empty(), "{resolved}");
    let mut edit = resolved["textEdit"].clone();
    if edit.get("insert").is_some() {
        edit = json!({ "range": edit["replace"], "newText": edit["newText"] });
    }
    edits.push(edit);
    let completed = apply(&text, &json!(edits));
    assert_no_scaffolding(&completed);
    assert!(
        completed.starts_with(
            "import { Vec2f } from '../shared/vec';\nimport { midpoint } from './math';\n"
        ),
        "{completed}"
    );
    assert!(
        completed.contains("  c = a + b;\n  return midpoint"),
        "{completed}"
    );
}

// --- Positions and text -------------------------------------------------------

#[test]
fn positions_can_be_utf8() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-utf8.ts");
    let text = "import { Vec2f, Vec3f } from '../shared/vec';\n\nexport function broken(a: Vec2f, b: Vec3f) {\n  'use tsover';\n  return /*😀é*/ a + b;\n}\n\nexport function fine(a: Vec2f, b: Vec2f) {\n  'use tsover';\n  return /*😀é*/ a + b;\n}\n";
    let mut editor = Editor::start_with(
        &workspace,
        json!({ "general": { "positionEncodings": ["utf-8", "utf-16"] } }),
    );
    editor.open_text(&path, text);
    let diagnostics = editor.diagnostics(&path);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    // `  return /*` is 11 bytes, the emoji 4 and `é` 2, then `*/ `.
    assert_eq!(diagnostics[0]["range"], range((4, 20), (4, 25)));
    // The same columns, on the line where the operator applies.
    let hover = editor.hover(&path, 9, 22);
    assert!(
        hover.contains("(operator) +<Vec2f, Vec2f>: Vec2f"),
        "{hover}"
    );
}

#[test]
fn typing_through_crlf_astral_text_and_syntax_errors() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-typing.ts");
    let text = fs_text(&workspace.join("main.ts"))
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    let mut editor = Editor::start(&workspace);
    editor.open_text(&path, &text);
    let diagnostics = editor.diagnostics(&path);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["range"], range((11, 9), (11, 14)));

    // Two edits at once: an astral comment before the bad operator, and the
    // parameter type fixed on an earlier line.
    editor.change(
        &path,
        2,
        json!([
            { "range": range((11, 9), (11, 9)), "text": "/*𝒳*/" },
            { "range": range((9, 36), (9, 41)), "text": "Vec2f" },
        ]),
    );
    assert_eq!(editor.diagnostics(&path), Vec::<Value>::new());

    // Half-typed code: only the syntax error, and the operators elsewhere
    // are still checked through the helpers.
    editor.change(
        &path,
        3,
        json!([{ "range": range((6, 27), (6, 27)), "text": " +" }]),
    );
    let (report, _) = editor.exchange(
        "textDocument/diagnostic",
        json!({ "textDocument": text_document(&path) }),
    );
    let diagnostics = report["result"]["items"].as_array().unwrap().clone();
    assert!(!diagnostics.is_empty());
    for diagnostic in &diagnostics {
        let message = diagnostic["message"].as_str().unwrap();
        assert!(!message.contains("__tsover"), "{diagnostics:?}");
        assert_ne!(diagnostic["code"], 2365, "{diagnostics:?}");
    }
    assert!(editor.hover(&path, 5, 8).contains("const sum: Vec2f"));

    // Done typing.
    editor.change(
        &path,
        4,
        json!([{ "range": range((6, 27), (6, 29)), "text": "" }]),
    );
    assert_eq!(editor.diagnostics(&path), Vec::<Value>::new());
    assert!(editor.hover(&path, 5, 8).contains("const sum: Vec2f"));
    // And the operator after the astral comment is still where the user sees it.
    editor.change(
        &path,
        5,
        json!([{ "range": range((9, 36), (9, 41)), "text": "Vec3f" }]),
    );
    let diagnostics = editor.diagnostics(&path);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["range"], range((11, 15), (11, 20)));
}

fn fs_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn code_lenses_count_each_use_once() {
    let text = "import { Vec2f } from '../shared/vec';\n\nexport class Body {\n  position = new Vec2f(0, 0);\n  step(velocity: Vec2f) {\n    'use tsover';\n    this.position += velocity;\n    return this.position;\n  }\n}\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-lens.ts", text, json!({}));
    for editor in [&mut pair.tsover, &mut pair.stock] {
        editor.configure(json!({
            "referencesCodeLens": { "enabled": true, "showOnAllFunctions": true },
            "implementationsCodeLens": { "enabled": true },
        }));
    }
    let lenses = pair.same(
        "textDocument/codeLens",
        json!({ "textDocument": text_document(&pair.path) }),
    );
    let mut titles = Vec::new();
    for lens in lenses.as_array().unwrap() {
        let resolved = pair.same("codeLens/resolve", lens.clone());
        titles.push((
            resolved["range"]["start"]["line"].clone(),
            resolved["command"]["title"].clone(),
        ));
    }
    // `this.position += velocity` is one use, not two.
    assert!(
        titles.contains(&(json!(3), json!("2 references"))),
        "{titles:?}"
    );
}

// --- Files the editor has not opened --------------------------------------------

const LIBRARY: &str = "import { Vec2f } from '../../../tests/fixtures/shared/vec';\n\nexport function double(v: Vec2f) {\n  'use tsover';\n  return v + v;\n}\n";
const USE: &str = "import { Vec2f } from '../../../tests/fixtures/shared/vec';\nimport { double } from './lib';\n\nexport const n: number = double(new Vec2f(1, 2));\n";

/// A project in `target/e2e` whose `lib.ts` is only ever read from disk.
fn shadow_workspace(name: &str) -> std::path::PathBuf {
    let workspace = common::scratch(name);
    std::fs::write(
        workspace.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts", "../../../tests/fixtures/shared/*.ts"] }"#,
    )
    .unwrap();
    std::fs::write(workspace.join("lib.ts"), LIBRARY).unwrap();
    std::fs::write(workspace.join("use.ts"), USE).unwrap();
    workspace
}

/// What `use.ts` thinks `double` returns, from its hover.
fn double_returns(editor: &mut Editor, path: &Path) -> String {
    let hover = editor.hover(path, 3, 27);
    let signature = hover
        .lines()
        .find(|line| line.contains("double(v: Vec2f)"))
        .unwrap_or_else(|| panic!("{hover}"));
    signature
        .rsplit_once("): ")
        .unwrap_or_else(|| panic!("{hover}"))
        .1
        .to_string()
}

fn watched(editor: &mut Editor, changes: &[(&Path, u32)]) {
    let changes: Vec<Value> = changes
        .iter()
        .map(|(path, kind)| json!({ "uri": uri(path), "type": kind }))
        .collect();
    editor.notify(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": changes }),
    );
}

const CREATED: u32 = 1;
const CHANGED: u32 = 2;
const DELETED: u32 = 3;

#[test]
fn files_on_disk_follow_the_editor_and_the_disk() {
    let workspace = shadow_workspace("shadows");
    let (library, user) = (workspace.join("lib.ts"), workspace.join("use.ts"));
    let mut editor = Editor::start(&workspace);
    editor.open(&user);
    let vec2f = "Vec2f";
    // Only right if the server checks `lib.ts` as rewritten.
    assert_eq!(double_returns(&mut editor, &user), vec2f);

    // Changed on disk.
    std::fs::write(&library, LIBRARY.replace("v + v;", "(v + v).x;")).unwrap();
    watched(&mut editor, &[(&library, CHANGED)]);
    assert_eq!(double_returns(&mut editor, &user), "number");

    // Opened and edited in the editor, unsaved.
    let text = editor.open(&library);
    editor.change(
        &library,
        2,
        json!([{ "range": range((4, 9), (4, 18)), "text": "v + v" }]),
    );
    assert_eq!(double_returns(&mut editor, &user), vec2f);
    // Closed without saving: back to what is on disk, still rewritten.
    editor.notify(
        "textDocument/didClose",
        json!({ "textDocument": text_document(&library) }),
    );
    assert_eq!(double_returns(&mut editor, &user), "number");
    assert!(text.contains("(v + v).x"));

    // Changed on disk while nobody is watching: the next request notices.
    std::fs::write(&library, LIBRARY).unwrap();
    assert_eq!(double_returns(&mut editor, &user), vec2f);

    // Deleted, then created again under a new name.
    let renamed = workspace.join("lib2.ts");
    std::fs::rename(&library, &renamed).unwrap();
    watched(&mut editor, &[(&library, DELETED), (&renamed, CREATED)]);
    let diagnostics = editor.diagnostics(&user);
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("Cannot find module './lib'"),
        "{diagnostics:?}"
    );
    editor.change(
        &user,
        2,
        json!([{ "range": range((1, 24), (1, 29)), "text": "./lib2" }]),
    );
    assert_eq!(double_returns(&mut editor, &user), vec2f);
}

#[test]
fn a_change_on_disk_noticed_by_a_request_has_the_editor_pull_again() {
    let workspace = shadow_workspace("refresh-on-request");
    let (library, user) = (workspace.join("lib.ts"), workspace.join("use.ts"));
    let refresh = json!({ "refreshSupport": true });
    let mut editor = Editor::start_with(
        &workspace,
        json!({ "workspace": { "inlayHint": refresh, "diagnostics": refresh } }),
    );
    editor.open(&user);
    assert_eq!(double_returns(&mut editor, &user), "Vec2f");

    // The hover is answered from the new text; inlay hints and diagnostics
    // the editor holds are older, so it is asked to pull them again.
    std::fs::write(&library, LIBRARY.replace("v + v;", "(v + v).x;")).unwrap();
    let (hover, mut seen) = editor.exchange(
        "textDocument/hover",
        json!({ "textDocument": text_document(&user), "position": { "line": 3, "character": 27 } }),
    );
    assert!(hover.to_string().contains("): number"), "{hover}");
    while let Some(message) = editor.next_from_server(Duration::from_secs(3)) {
        seen.push(message);
    }
    let methods: Vec<&str> = seen
        .iter()
        .filter_map(|message| message["method"].as_str())
        .collect();
    for method in [
        "workspace/inlayHint/refresh",
        "workspace/diagnostic/refresh",
    ] {
        assert!(methods.contains(&method), "{methods:?}");
    }
}

#[test]
fn folders_added_to_the_workspace_are_shadowed() {
    let (first, added) = (
        common::scratch("folders-first"),
        common::scratch("folders-added"),
    );
    std::fs::write(
        first.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts"] }"#,
    )
    .unwrap();
    let user = first.join("use.ts");
    std::fs::write(&user, USE.replace("'./lib'", "'../folders-added/lib'")).unwrap();
    std::fs::write(added.join("lib.ts"), LIBRARY).unwrap();
    let refresh = json!({ "refreshSupport": true });
    let mut editor = Editor::start_with(
        &first,
        json!({ "workspace": { "inlayHint": refresh, "diagnostics": refresh } }),
    );
    editor.open(&user);
    editor.notify(
        "workspace/didChangeWorkspaceFolders",
        json!({ "event": { "added": [{ "uri": uri(&added), "name": "added" }], "removed": [] } }),
    );
    assert_eq!(double_returns(&mut editor, &user), "Vec2f");
    // `double` returns a `Vec2f`, not the `number` it is assigned to.
    let diagnostics = editor.diagnostics(&user);
    let codes: Vec<&Value> = diagnostics.iter().map(|item| &item["code"]).collect();
    assert_eq!(codes, [&json!(2322)], "{diagnostics:?}");
}

// --- The protocol itself --------------------------------------------------------

#[test]
fn string_ids_and_cancellation_pass_through() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-cancel.ts");
    let mut editor = Editor::start(&workspace);
    editor.open_text(&path, SAMPLE);
    // On the operator of `a + b * 2`, and inside `midpoint(c, a * b)`, where
    // the proxy asks again under an id of its own; cancelling still reaches
    // it, and the answer still carries the editor's id, which may look like
    // the proxy's own.
    let at = |line: u32, character: u32| json!({ "textDocument": text_document(&path), "position": { "line": line, "character": character } });
    for (id, method, position) in [
        ("tsover:1", "textDocument/hover", (5, 12)),
        ("signature-1", "textDocument/signatureHelp", (8, 22)),
    ] {
        let id = json!(id);
        editor.send(json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": at(position.0, position.1),
        }));
        editor.notify("$/cancelRequest", json!({ "id": id }));
        let (answer, _) = editor.wait_for(&id, method);
        assert_eq!(answer["id"], id);
        if answer.get("error").is_some() {
            assert_eq!(answer["error"]["code"], -32800, "{answer}");
            continue;
        }
        let shown = answer["result"].to_string();
        assert!(!shown.contains("__tsover"), "{answer}");
        if method == "textDocument/hover" {
            assert!(shown.contains("Vec2f"), "{answer}");
        } else {
            assert_eq!(answer["result"]["activeParameter"], 1, "{answer}");
            assert!(shown.contains("midpoint("), "{answer}");
        }
    }
    // Uncancelled, the same requests answer the same way.
    let help = editor.request("textDocument/signatureHelp", at(8, 22));
    assert_eq!(
        help["signatures"][0]["label"],
        "midpoint(a: Vec2f, b: Vec2f): Vec2f"
    );
    // And the connection is still in order afterwards.
    assert!(editor.hover(&path, 5, 6).contains("let c: Vec2f"));
}

// --- Shutting down --------------------------------------------------------------

fn wait_until_gone(pid: u32, within: Duration) -> bool {
    let deadline = std::time::Instant::now() + within;
    while std::time::Instant::now() < deadline {
        if !common::process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !common::process_alive(pid)
}

/// The compiler the proxy started.
fn compiler_of(proxy: u32) -> u32 {
    let children = common::child_processes(proxy);
    assert_eq!(children.len(), 1, "{children:?}");
    children[0]
}

fn kill(pid: u32) {
    common::kill_process(pid);
}

#[test]
fn shutdown_and_exit_stop_both_processes() {
    let workspace = fixture("editor");
    let mut editor = Editor::start(&workspace);
    editor.open(&workspace.join("main.ts"));
    let (proxy, compiler) = (editor.pid(), compiler_of(editor.pid()));
    let id = json!("shutdown-1");
    editor.send(json!({ "jsonrpc": "2.0", "id": id, "method": "shutdown" }));
    let (answer, _) = editor.wait_for(&id, "shutdown");
    assert!(answer.get("error").is_none(), "{answer}");
    assert_eq!(answer.get("result"), Some(&Value::Null), "{answer}");
    editor.send(json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert!(wait_until_gone(proxy, Duration::from_secs(5)));
    assert!(wait_until_gone(compiler, Duration::from_secs(5)));
}

#[test]
fn a_crashed_server_takes_the_proxy_down() {
    let workspace = fixture("editor");
    let mut editor = Editor::start(&workspace);
    editor.open(&workspace.join("main.ts"));
    let (proxy, compiler) = (editor.pid(), compiler_of(editor.pid()));
    kill(compiler);
    assert!(wait_until_gone(proxy, Duration::from_secs(5)));
}

#[test]
fn a_killed_proxy_leaves_no_compiler_behind() {
    let workspace = fixture("editor");
    let mut editor = Editor::start(&workspace);
    editor.open(&workspace.join("main.ts"));
    let (proxy, compiler) = (editor.pid(), compiler_of(editor.pid()));
    kill(proxy);
    // The compiler sees its input close.
    assert!(wait_until_gone(compiler, Duration::from_secs(10)));
}

#[test]
fn an_editor_that_goes_away_stops_both_processes() {
    // The proxy answers `initialize` once the compiler has: it runs by then.
    let mut editor = Editor::start(&fixture("editor"));
    let compiler = compiler_of(editor.pid());
    editor.close_input();
    assert!(
        editor.wait_exit(Duration::from_secs(10)).is_some(),
        "the proxy is still running"
    );
    assert!(wait_until_gone(compiler, Duration::from_secs(5)));
}

// --- Large workspaces -----------------------------------------------------------

/// A workspace of `count` files, every `every`th of them with an operator
/// scope that needs a shadow, plus as many again in `node_modules` and in
/// ignored output that must not be read.
fn large_workspace(count: usize, every: usize) -> std::path::PathBuf {
    let workspace = common::scratch("large");
    std::fs::write(
        workspace.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["src/**/*.ts", "../../../tests/fixtures/shared/*.ts"] }"#,
    )
    .unwrap();
    std::fs::write(workspace.join(".gitignore"), "generated/\n").unwrap();
    for index in 0..count {
        let module = format!("src/m{}/f{index}.ts", index / 100);
        let scope = if index % every == 0 {
            "'use tsover';"
        } else {
            ""
        };
        let text = format!(
            "import {{ Vec2f }} from '../../../../../tests/fixtures/shared/vec';\n\nexport function f{index}(a: Vec2f, b: Vec2f) {{\n  {scope}\n  return a + b;\n}}\n"
        );
        for directory in ["", "node_modules/pkg/", "generated/"] {
            let path = workspace.join(format!("{directory}{module}"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &text).unwrap();
        }
    }
    std::fs::write(
        workspace.join("src/main.ts"),
        "import { Vec2f } from '../../../../tests/fixtures/shared/vec';\nimport { f0 } from './m0/f0';\n\nexport const n: number = f0(new Vec2f(1, 2), new Vec2f(3, 4));\n",
    )
    .unwrap();
    workspace
}

#[test]
fn a_large_workspace_does_not_hold_up_the_editor() {
    let count: usize =
        std::env::var("TSOVER_LARGE_FILES").map_or(4000, |count| count.parse().unwrap());
    let every: usize =
        std::env::var("TSOVER_LARGE_EVERY").map_or(40, |every| every.parse().unwrap());
    let workspace = large_workspace(count, every);
    let main = workspace.join("src/main.ts");
    let started = std::time::Instant::now();
    let mut editor = Editor::start(&workspace);
    let initialized = started.elapsed();
    editor.open(&main);
    let first = std::time::Instant::now();
    let symbols = editor.request(
        "textDocument/documentSymbol",
        json!({ "textDocument": text_document(&main) }),
    );
    let first = first.elapsed();
    assert!(!symbols.as_array().unwrap().is_empty());
    // The scan may finish after the first answers; the shadow it opens for
    // `f0.ts` is there by the time the scan is done.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let diagnostics = editor.diagnostics(&main);
        if diagnostics.len() == 1
            && diagnostics[0]["message"] == "Type 'Vec2f' is not assignable to type 'number'."
        {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{diagnostics:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let settled = started.elapsed();
    eprintln!(
        "{count} files, {} shadows: initialize {initialized:?}, first answer {first:?}, shadows ready {settled:?}",
        count.div_ceil(every)
    );
    // The scan holds the editor up for at most its 1.5 s head start.
    assert!(first < Duration::from_secs(5), "{first:?}");
}

#[test]
fn navigation_across_files_matches_the_stock_server() {
    let workspace = fixture("editor");
    let mut pair = Pair::open(&workspace, "unsaved-navigation.ts", SAMPLE, json!({}));
    // On `a`, on `Vec2f`, on `midpoint`.
    for (line, character) in [(3, 18), (3, 22), (8, 9)] {
        let at = pair.at(line, character);
        pair.same("textDocument/definition", at.clone());
        pair.same("textDocument/typeDefinition", at.clone());
        pair.same("textDocument/implementation", at.clone());
        pair.same("custom/textDocument/sourceDefinition", at.clone());
        let mut highlight = at.clone();
        highlight["filesToSearch"] = json!([uri(&pair.path), uri(&workspace.join("main.ts"))]);
        pair.same("custom/textDocument/multiDocumentHighlight", highlight);
    }
    // `midpoint` is called from `main.ts`, which only the proxy's copy of the
    // file shows rewritten, and from here.
    let items = pair.same("textDocument/prepareCallHierarchy", pair.at(8, 9));
    let calls = pair.same(
        "callHierarchy/incomingCalls",
        json!({ "item": items[0].clone() }),
    );
    assert_eq!(calls.as_array().unwrap().len(), 2, "{calls}");
    let symbols = pair.same("workspace/symbol", json!({ "query": "midpoint" }));
    assert!(!symbols.as_array().unwrap().is_empty());
    let mut references = pair.at(8, 9);
    references["context"] = json!({ "includeDeclaration": true });
    // Visual Studio's flavour carries hover text, where only the stock
    // server's types differ.
    let (vs_references, stock) = pair.ask("textDocument/_vs_references", references.clone());
    let locations = |references: &Value| -> Vec<Value> {
        references
            .as_array()
            .unwrap()
            .iter()
            .map(|reference| reference["_vs_location"].clone())
            .collect()
    };
    assert_eq!(locations(&vs_references), locations(&stock));
    assert_eq!(
        vs_references.as_array().unwrap().len(),
        5,
        "{vs_references}"
    );
    let references = pair.same("textDocument/references", references);
    // Declaration, two imports, two calls.
    assert_eq!(references.as_array().unwrap().len(), 5, "{references}");

    // Renaming `math.ts` fixes the import in `main.ts`, a file only the
    // proxy holds rewritten.
    let rename = json!({ "files": [{
        "oldUri": uri(&workspace.join("math.ts")),
        "newUri": uri(&workspace.join("geometry.ts")),
    }] });
    let edit = pair.same("workspace/willRenameFiles", rename);
    assert!(edit.to_string().contains("./geometry"), "{edit}");
    assert_no_scaffolding(&edit.to_string());
}

#[test]
fn closing_tags_land_after_rewritten_code() {
    let text = "import { Vec2f } from '../shared/vec';\n\nexport function f(a: Vec2f, b: Vec2f) {\n  'use tsover';\n  const e = <span>{(a + b).x}</span>;\n  return [a + b, <div></div>];\n}\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-auto.tsx", text, json!({}));
    // Typing `<div>`, before the editor closes it.
    for editor in [&mut pair.tsover, &mut pair.stock] {
        editor.change(
            &pair.path,
            2,
            json!([{ "range": range((5, 22), (5, 28)), "text": "" }]),
        );
    }
    let insert = pair.same(
        "textDocument/_vs_onAutoInsert",
        json!({
            "_vs_textDocument": text_document(&pair.path),
            "_vs_position": { "line": 5, "character": 22 },
            "_vs_ch": ">",
        }),
    );
    assert_eq!(insert["_vs_textEdit"]["newText"], "$0</div>", "{insert}");
    let linked = pair.same("textDocument/linkedEditingRange", pair.at(4, 14));
    assert_eq!(
        linked["ranges"],
        json!([range((4, 13), (4, 17)), range((4, 31), (4, 35))]),
        "{linked}"
    );
}

// --- Edits, answers and documents over time ---------------------------------------

/// Whether two URIs name one file. The server answers with its own spelling,
/// which on Windows has a lower-case drive letter and an encoded colon.
fn same_file(left: &str, right: &str) -> bool {
    let plain = |uri: &str| {
        let uri = uri.replace("%3A", ":").replace("%3a", ":");
        if cfg!(windows) {
            uri.to_lowercase()
        } else {
            uri
        }
    };
    plain(left) == plain(right)
}

/// The edits for `path` in a workspace edit, either way it may be spelled.
fn edits_for(edit: &Value, path: &Path) -> Value {
    let wanted = uri(path);
    let is_wanted = |uri: &Value| uri.as_str().is_some_and(|uri| same_file(uri, &wanted));
    if let Some(changes) = edit["changes"].as_object() {
        if let Some((_, edits)) = changes.iter().find(|(uri, _)| same_file(uri, &wanted)) {
            return edits.clone();
        }
    }
    let changes = edit["documentChanges"]
        .as_array()
        .unwrap_or_else(|| panic!("{edit}"));
    let mut edits = Vec::new();
    for change in changes {
        if is_wanted(&change["textDocument"]["uri"]) {
            edits.extend(change["edits"].as_array().unwrap().iter().cloned());
        }
    }
    Value::Array(edits)
}

#[test]
fn sequential_changes_next_to_a_rewritten_operator() {
    // The first change cuts into a compound operator; the second is relative
    // to the text after it, next to a character wider than a byte.
    for operator in ["+=", "**=", "-="] {
        let text = format!("'use tsover';\nlet x = 1, é = 2;\nx {operator} é;\n");
        let after = operator.len() as u32 + 3;
        let mut pair = Pair::open(
            &fixture("editor"),
            "unsaved-sequential.ts",
            &text,
            json!({}),
        );
        for editor in [&mut pair.tsover, &mut pair.stock] {
            editor.change(
                &pair.path,
                2,
                json!([
                    { "range": range((2, 2), (2, 3)), "text": "" },
                    { "range": range((2, after), (2, after)), "text": "a" },
                ]),
            );
        }
        let document = json!({ "textDocument": text_document(&pair.path) });
        let report = pair.same("textDocument/diagnostic", document);
        assert!(report.to_string().contains("'éa'"), "{report}");
    }
}

#[test]
fn a_changed_operand_is_not_read_as_it_was() {
    // A line that does not parse keeps the rewrite from being made again, so
    // it is carried through the change; the copy of the changed operand, the
    // target read again or the operand's second view, must not stay `x`.
    for (statement, at) in [
        ("x += y;", 0),
        ("const r: number = (x += y);", 19),
        ("const r: number = x + y;", 18),
        ("const r: number = (x **= y);", 19),
    ] {
        // Replaced, and lengthened at its end.
        for (from, to) in [(at, at + 1), (at + 1, at + 1)] {
            let text = format!("'use tsover';\nlet x = 'a', z = 1, xz = 1, y = 2;\n{statement}\n");
            let mut pair = Pair::open(&fixture("editor"), "unsaved-copied.ts", &text, json!({}));
            for editor in [&mut pair.tsover, &mut pair.stock] {
                editor.change(
                    &pair.path,
                    2,
                    json!([
                        { "range": range((2, from), (2, to)), "text": "z" },
                        { "range": range((3, 0), (3, 0)), "text": "const broken = ;" },
                    ]),
                );
            }
            let document = json!({ "textDocument": text_document(&pair.path) });
            pair.same("textDocument/diagnostic", document);
        }
    }
}

#[test]
fn an_answer_is_about_the_text_it_was_asked_about() {
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-in-flight.ts");
    let text = "'use tsover';\nlet a = 1, b = 2;\nconst n = a + b; let tail = b;\n";
    let mut editor = Editor::start(&workspace);
    editor.open_text(&path, text);
    // Renaming `b`, and before the answer comes, the scope goes away.
    let rename = editor.start_request(
        "textDocument/rename",
        json!({ "textDocument": text_document(&path), "position": { "line": 1, "character": 11 }, "newName": "p" }),
    );
    let references = editor.start_request(
        "textDocument/references",
        json!({ "textDocument": text_document(&path), "position": { "line": 1, "character": 11 },
            "context": { "includeDeclaration": true } }),
    );
    editor.change(
        &path,
        2,
        json!([{ "range": range((0, 0), (0, 13)), "text": "'use strict';" }]),
    );
    let edit = editor.result_of(&rename, "textDocument/rename");
    assert_eq!(
        apply(text, &edits_for(&edit, &path)),
        text.replace(" b", " p")
    );
    let references = editor.result_of(&references, "textDocument/references");
    let ranges: Vec<&Value> = references
        .as_array()
        .unwrap()
        .iter()
        .map(|location| &location["range"])
        .collect();
    assert_eq!(
        ranges,
        [
            &range((1, 11), (1, 12)),
            &range((2, 14), (2, 15)),
            &range((2, 28), (2, 29))
        ]
    );
}

#[test]
fn formatting_keeps_to_a_scratch_directory_of_its_own() {
    use std::ffi::OsStr;
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-scratch.ts");
    let temp = common::scratch("scratch-temp");
    let environment: Vec<(&str, &OsStr)> = ["TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .map(|name| (name, temp.as_os_str()))
        .collect();
    let mut editor = Editor::launch(
        Path::new(common::BINARY),
        &["lsp"],
        &workspace,
        &environment,
    );
    editor.initialize(&workspace, json!({}));
    // Someone else's directory, under the name the proxy might pick.
    let foreign = temp.join(format!("tsover-lsp-{}", editor.pid()));
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join("format.ts"), "keep me\n").unwrap();
    std::fs::write(foreign.join("marker"), "").unwrap();

    editor.open_text(&path, UNFORMATTED);
    let edits = editor.request(
        "textDocument/formatting",
        json!({ "textDocument": text_document(&path), "options": { "tabSize": 2, "insertSpaces": true } }),
    );
    assert!(apply(UNFORMATTED, &edits).contains("const sum = a + b * 2;"));
    let own: Vec<std::path::PathBuf> = std::fs::read_dir(&temp)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|entry| entry != &foreign)
        .collect();
    assert_eq!(own.len(), 1, "{own:?}");
    let name = own[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with(&format!("tsover-lsp-{}-", editor.pid())),
        "{name}"
    );

    let id = editor.start_request("shutdown", Value::Null);
    editor.result_of(&id, "shutdown");
    editor.send(json!({ "jsonrpc": "2.0", "method": "exit" }));
    assert!(editor.wait_exit(Duration::from_secs(10)).is_some());
    assert_eq!(
        std::fs::read_to_string(foreign.join("format.ts")).unwrap(),
        "keep me\n"
    );
    assert!(foreign.join("marker").exists());
    assert!(!own[0].exists(), "{}", own[0].display());
}

#[test]
fn deep_selection_ranges_come_through() {
    let text = format!(
        "'use tsover';\nlet a = 1;\nconst x = {}a;\n",
        "a + ".repeat(45)
    );
    let mut pair = Pair::open(&fixture("editor"), "unsaved-deep.ts", &text, json!({}));
    let ranges = pair.same(
        "textDocument/selectionRange",
        json!({ "textDocument": text_document(&pair.path), "positions": [{ "line": 2, "character": 10 }] }),
    );
    let mut depth = 0;
    let mut link = &ranges[0];
    while link.is_object() {
        depth += 1;
        link = &link["parent"];
    }
    assert!(depth > 45, "{depth}");
}

#[test]
fn malformed_messages_are_answered_and_survived() {
    let workspace = fixture("editor");
    let mut editor = Editor::launch(Path::new(common::BINARY), &["lsp"], &workspace, &[]);
    // A workspace URI that decodes to no text at all, which the server
    // refuses.
    let (answer, _) = editor.exchange(
        "initialize",
        json!({ "processId": null, "rootUri": "file:///foo%😀", "capabilities": {},
            "workspaceFolders": [{ "uri": "file:///foo%F0%9F", "name": "odd" }] }),
    );
    assert!(
        answer.get("error").is_some() || answer.get("result").is_some(),
        "{answer}"
    );
    editor.initialize(&workspace, json!({}));
    // A body that is not JSON.
    editor.send_raw(b"Content-Length: 1\r\n\r\n{");
    let (answer, _) = editor.wait_for(&Value::Null, "a parse error");
    assert_eq!(answer["error"]["code"], -32700, "{answer}");
    // Parameters of the wrong shape, and a method that is not a string.
    let (answer, _) = editor.exchange("initialize", json!([]));
    assert!(
        answer.get("error").is_some() || answer.get("result").is_some(),
        "{answer}"
    );
    let (answer, _) = editor.exchange(
        "textDocument/hover",
        json!({ "textDocument": 7, "position": [] }),
    );
    assert!(
        answer.get("error").is_some() || answer.get("result").is_some(),
        "{answer}"
    );
    editor.send(json!({ "jsonrpc": "2.0", "id": "odd", "method": 4 }));
    let (answer, _) = editor.wait_for(&json!("odd"), "a request without a method");
    assert_eq!(answer["error"]["code"], -32600, "{answer}");
    // Still in order.
    let main = workspace.join("main.ts");
    editor.open(&main);
    assert!(editor.hover(&main, 5, 8).contains("const sum: Vec2f"));
    // A length nobody can mean: everything after it is its body. The proxy
    // waits for the rest rather than fail to allocate it.
    editor.send_raw(b"Content-Length: 18446744073709551615\r\n\r\n{}");
    assert_eq!(editor.wait_exit(Duration::from_millis(500)), None);
    editor.close_input();
    let code = editor.wait_exit(Duration::from_secs(10));
    assert!(matches!(code, Some(0 | 1)), "{code:?}");
}

#[test]
fn renamed_files_and_new_scopes_on_disk_are_noticed() {
    let workspace = shadow_workspace("shadow-renames");
    let (library, user) = (workspace.join("lib.ts"), workspace.join("use.ts"));
    let mut editor = Editor::start(&workspace);
    editor.open(&user);
    assert_eq!(double_returns(&mut editor, &user), "Vec2f");

    // Changed on disk, unannounced: the next hover knows.
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(&library, LIBRARY.replace("v + v;", "(v + v).x;")).unwrap();
    assert_eq!(double_returns(&mut editor, &user), "number");
    std::fs::write(&library, LIBRARY).unwrap();

    // Renamed by the editor, which says so with `workspace/didRenameFiles`
    // alone.
    let renamed = workspace.join("lib2.ts");
    std::fs::rename(&library, &renamed).unwrap();
    editor.notify(
        "workspace/didRenameFiles",
        json!({ "files": [{ "oldUri": uri(&library), "newUri": uri(&renamed) }] }),
    );
    editor.change(
        &user,
        2,
        json!([{ "range": range((1, 24), (1, 29)), "text": "./lib2" }]),
    );
    assert_eq!(double_returns(&mut editor, &user), "Vec2f");

    // A file that gains an operator scope on disk, with nobody saying so.
    let gained = workspace.join("lib3.ts");
    std::fs::write(&gained, LIBRARY.replace("'use tsover';", "")).unwrap();
    editor.change(
        &user,
        3,
        json!([{ "range": range((1, 24), (1, 30)), "text": "./lib3" }]),
    );
    assert_ne!(double_returns(&mut editor, &user), "Vec2f");
    std::fs::write(&gained, LIBRARY).unwrap();
    // Only the proxy's watcher can notice, whenever it next looks.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while double_returns(&mut editor, &user) != "Vec2f" {
        assert!(
            std::time::Instant::now() < deadline,
            "lib3.ts never got a shadow"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn renames_reach_every_kind_of_assignment() {
    let text =
        "'use tsover';\nlet x = 1, y = 2;\nx = x + y; x += y;\nconst w = y satisfies unknown;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-renames.ts", text, json!({}));
    for (line, character, name) in [(1, 4, "z"), (1, 11, "__tsover_test"), (3, 6, "v")] {
        let mut params = pair.at(line, character);
        params["newName"] = json!(name);
        let (edit, stock) = pair.ask("textDocument/rename", params);
        let path = pair.path.clone();
        assert_eq!(
            apply(text, &edits_for(&edit, &path)),
            apply(text, &edits_for(&stock, &path)),
            "{name}"
        );
    }
}

#[test]
fn inside_a_compact_operator_there_is_nothing_to_find() {
    let text = "'use tsover';\nlet a = 1, b=2;\na+=b;\nconst c = a**b;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-compact.ts", text, json!({}));
    for (line, character) in [(2, 2), (3, 12)] {
        let mut params = pair.at(line, character);
        params["context"] = json!({ "includeDeclaration": true });
        pair.same("textDocument/references", params);
        pair.same("textDocument/documentHighlight", pair.at(line, character));
        pair.same("textDocument/definition", pair.at(line, character));
        pair.same(
            "textDocument/selectionRange",
            json!({ "textDocument": text_document(&pair.path), "positions": [{ "line": line, "character": character }] }),
        );
    }
}

#[test]
fn files_spelled_differently_by_the_editor_are_one_file() {
    // Shadows opened by the scan under one spelling, then opened by the
    // editor under another, all at once: with two spellings the server could
    // apply a shadow's close after the editor's open, and check the file as
    // the user wrote it.
    let workspace = common::scratch("spellings");
    std::fs::write(
        workspace.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts", "../../../tests/fixtures/shared/*.ts"] }"#,
    )
    .unwrap();
    let count = 12;
    for index in 0..count {
        std::fs::write(
            workspace.join(format!("f{index}.ts")),
            "import { Vec2f } from '../../../tests/fixtures/shared/vec';\n\nexport function f(a: Vec2f, b: Vec2f) {\n  'use tsover';\n  const sum = a + b;\n  return sum;\n}\n",
        )
        .unwrap();
    }
    let mut editor = Editor::start(&workspace);
    let spelled = |index: usize| {
        let plain = uri(&workspace.join(format!("f{index}.ts")));
        format!("{}%2Ets", plain.strip_suffix(".ts").unwrap())
    };
    for index in 0..count {
        let path = workspace.join(format!("f{index}.ts"));
        let text = std::fs::read_to_string(&path).unwrap();
        editor.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": spelled(index), "languageId": "typescript", "version": 1, "text": text } }),
        );
    }
    for index in 0..count {
        let hover = editor.request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": spelled(index) }, "position": { "line": 4, "character": 9 } }),
        );
        let shown = hover["contents"]["value"].as_str().unwrap_or_default();
        assert!(shown.contains("const sum: Vec2f"), "f{index}.ts: {hover}");
        let report = editor.request(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": spelled(index) } }),
        );
        assert_eq!(report["kind"], "full", "{report}");
        assert_eq!(report["items"], json!([]), "f{index}.ts: {report}");
    }
}

// --- Operators themselves ---------------------------------------------------------

#[test]
fn selections_start_with_the_operator_token_like_the_stock_server() {
    let text = "'use tsover';\nlet a = 1, b = 2;\na+=b;\na + b;\nconst c = a**b;\nb -= a;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-selection.ts", text, json!({}));
    // Every column of every line with an operator, the token's start too.
    let positions: Vec<Value> = text
        .lines()
        .enumerate()
        .skip(2)
        .flat_map(|(line, content)| {
            (0..=content.len())
                .map(move |character| json!({ "line": line, "character": character }))
        })
        .collect();
    pair.same(
        "textDocument/selectionRange",
        json!({ "textDocument": text_document(&pair.path), "positions": positions }),
    );
}

#[test]
fn operator_hovers_show_the_operator_in_the_format_the_editor_reads() {
    let text = "'use tsover';\nlet a = 1, b = 2;\n({a:1}) + \"x\";\na + b;\n({\n  a: 1,\n  b: [1, 2],\n}) * a;\n";
    let workspace = fixture("editor");
    let path = workspace.join("unsaved-hover-format.ts");
    for format in ["markdown", "plaintext"] {
        let mut editor = Editor::start_with(
            &workspace,
            json!({ "textDocument": { "hover": { "contentFormat": [format] } } }),
        );
        editor.open_text(&path, text);
        let hover = |editor: &mut Editor, line: u32, character: u32| {
            editor.request(
                "textDocument/hover",
                json!({ "textDocument": text_document(&path), "position": { "line": line, "character": character } }),
            )
        };
        // An object type the server prints over several lines.
        let object = hover(&mut editor, 2, 8);
        assert_eq!(object["contents"]["kind"], format, "{object}");
        let shown = object["contents"]["value"].as_str().unwrap();
        assert!(
            shown.contains("(operator) +<{ a: number; }, string>: string"),
            "{object}"
        );
        assert!(!shown.contains("__tsover"), "{object}");
        assert_eq!(object["range"], range((2, 8), (2, 9)));
        // An operator spread over lines.
        let spread = hover(&mut editor, 7, 3);
        let shown = spread["contents"]["value"].as_str().unwrap();
        assert!(
            shown.starts_with("(operator) *<") || shown.starts_with("```typescript\n(operator) *<"),
            "{spread}"
        );
        assert!(!shown.contains("__tsover"), "{spread}");
        let plain = hover(&mut editor, 3, 2);
        let shown = plain["contents"]["value"].as_str().unwrap();
        assert_eq!(shown.contains("```"), format == "markdown", "{plain}");
        assert!(
            shown.contains("(operator) +<number, number>: number"),
            "{plain}"
        );
    }
}

#[test]
fn names_that_only_start_like_the_helpers_are_the_users() {
    let text = "export function __tsover_test(n: number) { return n; }\n__tsover_test(1);\nexport let x = 1;\nx++;\ndeclare const __tsover__user: number;\n__tsover\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-names.ts", text, json!({}));
    // The runtime declares the helpers too, which the stock server lists.
    let symbols = pair.same("workspace/symbol", json!({ "query": "__tsover" }));
    for name in ["__tsover_test", "__tsover__user"] {
        assert!(symbols.to_string().contains(name), "{symbols}");
    }
    let help = pair.same("textDocument/signatureHelp", pair.at(1, 14));
    assert!(!help.is_null());
    let items = pair.same("textDocument/prepareCallHierarchy", pair.at(0, 18));
    assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
    let completions = pair
        .tsover
        .request("textDocument/completion", pair.at(5, 8));
    let labels: Vec<&str> = completions["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    for label in ["__tsover_test", "__tsover__user"] {
        assert!(labels.contains(&label), "{label}: {labels:?}");
    }
    for label in ["__tsover_add", "__tsover", "__tsover__enabled"] {
        assert!(!labels.contains(&label), "{label}: {labels:?}");
    }

    // Renamed to exactly a helper's name, with and without an operator scope.
    let scoped = "'use tsover';\nlet x = 1, y = 2;\nx + y;\nx += y;\n";
    for (text, line, character) in [(text, 2, 11), (scoped, 1, 4)] {
        let mut pair = Pair::open(&fixture("editor"), "unsaved-names.ts", text, json!({}));
        let mut params = pair.at(line, character);
        params["newName"] = json!("__tsover_add");
        let (edit, stock) = pair.ask("textDocument/rename", params);
        let path = pair.path.clone();
        let renamed = apply(text, &edits_for(&edit, &path));
        assert_eq!(renamed, apply(text, &edits_for(&stock, &path)));
        assert!(renamed.contains("__tsover_add"), "{renamed}");
    }
}

#[test]
fn moved_code_keeps_what_the_user_wrote() {
    // Only what the rewrite wrote is turned back: an assignment of an
    // operator expression to what it reads is no compound assignment, and a
    // `satisfies unknown` of the user's stays.
    let expressions = [
        "arr[i++] = arr[i++] + b",
        "get().x = get().x + b",
        "(a = a + b) + b",
        "a + (b += a)",
        "(a satisfies unknown) + b",
        "a + b satisfies unknown",
        "a + (b ? a : b)",
    ];
    for expression in expressions {
        let text = format!("'use tsover';\nlet arr = [1, 2], i = 0, a = 1, b = 2;\ndeclare function get(): {{ x: number }};\nexport default {expression};\n");
        let mut pair = Pair::open(
            &fixture("editor-fixes"),
            "unsaved-moved.ts",
            &text,
            json!({}),
        );
        let document = json!({ "textDocument": text_document(&pair.path) });
        let (report, stock_report) = pair.ask("textDocument/diagnostic", document);
        let find = |report: &Value| {
            report["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| {
                    item["message"]
                        .as_str()
                        .unwrap()
                        .contains("isolatedDeclarations")
                })
                .cloned()
                .unwrap_or_else(|| panic!("{report}"))
        };
        let (diagnostic, stock_diagnostic) = (find(&report), find(&stock_report));
        assert_eq!(
            diagnostic["range"], stock_diagnostic["range"],
            "{expression}"
        );
        let params = json!({
            "textDocument": text_document(&pair.path),
            "range": diagnostic["range"],
            "context": { "diagnostics": [diagnostic], "only": ["quickfix"] },
        });
        let (actions, stock) = pair.ask("textDocument/codeAction", params);
        let extracted = |actions: &Value| {
            let action = actions
                .as_array()
                .unwrap()
                .iter()
                .find(|action| action["title"] == "Extract default export to variable")
                .unwrap_or_else(|| panic!("{actions}"));
            apply(&text, &edits_for(&action["edit"], &pair.path))
        };
        let fixed = extracted(&actions);
        assert_eq!(fixed, extracted(&stock), "{expression}");
        assert!(fixed.contains(&format!("= {expression};")), "{fixed}");
    }
}

#[test]
fn locals_only_written_are_reported_unread_like_the_stock_server() {
    // The rewrite writes an assigned variable once more; it must not read it.
    let probing = [("TSOVER_PROBE_OUTSIDE", std::ffi::OsStr::new("1"))];
    for (text, environment, unread) in [
        (
            "'use tsover';\nexport function f(a: number, b: number) { let x = 0;\nx = a + b; }\n",
            &[][..],
            true,
        ),
        (
            "'use tsover';\nexport function f(a: number, b: number) { let x = 0;\nx += a * b; }\n",
            &[][..],
            false,
        ),
        (
            "export function f(a: any, b: any) { let x = 0;\nx = a + b; }\n",
            &probing[..],
            true,
        ),
    ] {
        let mut pair = Pair::open_in(
            &fixture("editor"),
            "unsaved-unread.ts",
            text,
            json!({}),
            environment,
        );
        let report = pair.same(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
        assert_eq!(report.to_string().contains("6133"), unread, "{report}");
    }
}

#[test]
fn members_of_a_compound_target_are_completed() {
    let capabilities = json!({ "textDocument": { "completion": { "completionItem": {
        "insertReplaceSupport": true, "snippetSupport": true,
    } } } });
    let probing = [("TSOVER_PROBE_OUTSIDE", std::ffi::OsStr::new("1"))];
    for (text, environment) in [
        (
            "'use tsover';\nlet o = { size: 1, side: 2 };\no.si += 1;\n",
            &[][..],
        ),
        ("let o = { size: 1, side: 2 };\no.si += 1;\n", &probing[..]),
        (
            "'use tsover';\nlet o = { size: 1, side: 2 }, n = 0;\nn = o.si + 1;\n",
            &[][..],
        ),
    ] {
        let mut pair = Pair::open_in(
            &fixture("editor"),
            "unsaved-members.ts",
            text,
            capabilities.clone(),
            environment,
        );
        let line = text.lines().count() as u32 - 1;
        let column = text.lines().last().unwrap().find("si").unwrap() as u32;
        for character in column..=column + 2 {
            let (mut ours, mut stock) =
                pair.ask("textDocument/completion", pair.at(line, character));
            for list in [&mut ours, &mut stock] {
                for item in list["items"].as_array_mut().unwrap() {
                    item.as_object_mut().unwrap().remove("data");
                }
            }
            assert_eq!(ours, stock, "{text} at {character}");
            assert!(ours.to_string().contains("\"size\""), "{ours}");
        }
    }
}

#[test]
fn names_inside_nested_operators_are_renamed() {
    let probing = [("TSOVER_PROBE_OUTSIDE", std::ffi::OsStr::new("1"))];
    for (text, environment) in [
        (
            "'use tsover';\nlet a = 1, b = 2, arr = [1];\narr[a + b] += b;\n",
            &[][..],
        ),
        (
            "'use tsover';\nlet a = 1, b = 2, arr = [[1]];\narr[a * b][b - a] -= a + b;\n",
            &[][..],
        ),
        (
            "function f(n: number) { return n; }\nlet a = 1, b = 2;\na + f(a + b);\n",
            &probing[..],
        ),
    ] {
        let mut pair = Pair::open_in(
            &fixture("editor"),
            "unsaved-nested.ts",
            text,
            json!({}),
            environment,
        );
        for (line, character) in name_starts(text) {
            let mut rename = pair.at(line, character);
            rename["newName"] = json!("total");
            let renamed = pair.same("textDocument/rename", rename);
            assert!(!renamed.is_null(), "{text} at {line}:{character}");
        }
    }
}

#[test]
fn a_statement_typed_after_an_assignment_stays_out_of_its_rewrite() {
    // At the end of the file, the unfinished line right after the rewrite.
    for target in ["o.x", "b"] {
        let text = format!("'use tsover';\nlet o = {{ x: 1 }}, b = 2;\n{target} += 1");
        let end = text.lines().last().unwrap().len() as u32;
        let mut pair = Pair::open(&fixture("editor"), "unsaved-boundary.ts", &text, json!({}));
        let typed = json!([{ "range": { "start": { "line": 2, "character": end }, "end": { "line": 2, "character": end } }, "text": "\nconst y =" }]);
        for editor in [&mut pair.tsover, &mut pair.stock] {
            editor.change(&pair.path, 2, typed.clone());
        }
        let report = pair.same(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
        assert!(report.to_string().contains("1109"), "{report}");
        let mut rename = pair.at(1, 4);
        rename["newName"] = json!("renamed");
        pair.same("textDocument/rename", rename);
    }
}

#[test]
fn strings_of_an_operands_text_are_found_like_the_stock_server() {
    let text = "'use tsover';\nlet a = 1;\na + \"foo\";\nlet x = \"foo\";\na + 'foo';\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-strings.ts", text, json!({}));
    for (line, character) in [(2, 5), (4, 5)] {
        let mut references = pair.at(line, character);
        references["context"] = json!({ "includeDeclaration": true });
        let found = pair.same("textDocument/references", references);
        assert_eq!(found.as_array().map(Vec::len), Some(3), "{found}");
        pair.same("textDocument/documentHighlight", pair.at(line, character));
    }
}

#[test]
fn a_target_in_parentheses_is_reported_whole() {
    for target in ["(arr[i++] as number)", "(o.x)", "((o).x)", "( o.x )", "o.x"] {
        let text =
            format!("'use tsover';\nlet arr = [1], i = 0, o = {{ x: 1 }};\n{target} += \"bad\";\n");
        let mut pair = Pair::open(&fixture("editor"), "unsaved-target.ts", &text, json!({}));
        let report = pair.same(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
        assert!(report.to_string().contains("2322"), "{report}");
    }
}

/// Whether a location is in what tsover appends to `lib.es5.d.ts`.
fn in_tsovers_lib(location: &Value) -> bool {
    let uri = location["uri"].as_str().unwrap_or_default();
    if !uri.ends_with("/lib.es5.d.ts") {
        return false;
    }
    let text = std::fs::read_to_string(path_of(uri)).unwrap();
    let appended = text[..text.find("// tsover: type-level implementation").unwrap()]
        .lines()
        .count() as u64;
    location["range"]["start"]["line"].as_u64().unwrap() >= appended
}

/// The file a `file:` URI from the server names.
fn path_of(uri: &str) -> std::path::PathBuf {
    let path = uri.strip_prefix("file://").unwrap();
    let mut bytes = Vec::new();
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' && tail.len() >= 2 {
            let hex = std::str::from_utf8(&tail[..2]).unwrap();
            bytes.push(u8::from_str_radix(hex, 16).unwrap());
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    // `file:///C:/dir` is `C:/dir`, and the server writes it
    // `file:///c%3A/dir`.
    if let [b'/', _, b':', ..] = bytes[..] {
        bytes.remove(0);
    }
    std::path::PathBuf::from(String::from_utf8(bytes).unwrap())
}

#[test]
fn uris_of_either_platform_name_their_files() {
    for (uri, path) in [
        (
            "file:///c%3A/Users/a%20b/lib.es5.d.ts",
            "c:/Users/a b/lib.es5.d.ts",
        ),
        ("file:///D:/a/lib.es5.d.ts", "D:/a/lib.es5.d.ts"),
        ("file:///home/a/lib.es5.d.ts", "/home/a/lib.es5.d.ts"),
    ] {
        assert_eq!(path_of(uri), std::path::Path::new(path), "{uri}");
    }
}

#[test]
fn nothing_is_found_in_what_tsover_adds_to_the_lib() {
    // `null` is all over tsover's declarations, which the compiler behind
    // both editors has at the end of `lib.es5.d.ts`.
    let text = "'use tsover';\nlet a = 1;\nexport const b = a + null;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-null.ts", text, json!({}));
    let mut params = pair.at(2, 21);
    params["context"] = json!({ "includeDeclaration": true });
    let (references, stock) = pair.ask("textDocument/references", params);
    let in_lib = |locations: &Value| -> Vec<(String, u64)> {
        locations
            .as_array()
            .unwrap()
            .iter()
            .filter(|location| location["uri"].as_str().unwrap().ends_with("/lib.es5.d.ts"))
            .map(|location| {
                let uri = location["uri"].as_str().unwrap().to_string();
                (uri, location["range"]["start"]["line"].as_u64().unwrap())
            })
            .collect()
    };
    let (lib, _) = in_lib(&stock)[0].clone();
    let lib_text = std::fs::read_to_string(path_of(&lib)).unwrap();
    let appended = lib_text[..lib_text
        .find("// tsover: type-level implementation")
        .unwrap()]
        .lines()
        .count() as u64;
    let added =
        |found: &[(String, u64)]| found.iter().filter(|(_, line)| *line >= appended).count();
    assert!(added(&in_lib(&stock)) > 0, "{stock}");
    assert_eq!(added(&in_lib(&references)), 0, "{references}");
    assert_eq!(
        in_lib(&references).len(),
        in_lib(&stock).len() - added(&in_lib(&stock))
    );

    // Highlights in the lib itself, on a `null` before what tsover adds.
    for editor in [&mut pair.tsover, &mut pair.stock] {
        editor.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": lib, "languageId": "typescript", "version": 1, "text": lib_text } }),
        );
    }
    let (line, character) = lib_text
        .lines()
        .enumerate()
        .find_map(|(line, content)| Some((line, content.find("| null")? + 2)))
        .unwrap();
    let position = json!({ "textDocument": { "uri": lib }, "position": { "line": line, "character": character } });
    let (highlights, stock) = pair.ask("textDocument/documentHighlight", position);
    let lines = |highlights: &Value| -> Vec<u64> {
        highlights
            .as_array()
            .unwrap()
            .iter()
            .map(|highlight| highlight["range"]["start"]["line"].as_u64().unwrap())
            .collect()
    };
    assert!(
        lines(&stock).iter().any(|line| *line >= appended),
        "{stock}"
    );
    let expected: Vec<u64> = lines(&stock)
        .into_iter()
        .filter(|line| *line < appended)
        .collect();
    assert_eq!(lines(&highlights), expected);
}

#[test]
fn names_only_tsover_declares_are_reported_like_the_stock_compiler() {
    // What the stock compiler reports, without tsover's globals in its lib.
    let text = "'use tsover';\nlet z = 1;\nz = z + z;\n\
        export const a = __tsover_add;\n\
        export const b = globalThis.__tsover_sub;\n\
        export const c = globalThis['__tsover'];\n\
        export let d: __tsover.Skip;\n\
        export let e: __tsover_mul;\n\
        export let f: __tsover;\n\
        export const g = __tsover_w;\n\
        // @ts-ignore\n\
        export const h = __tsover_add;\n\
        // @ts-expect-error\n\
        export const i = __tsover__enabled;\n\
        export function j(__tsover_add: number) { return __tsover_add; }\n";
    let expected = [
        (3, 17, 29, 2304, "Cannot find name '__tsover_add'."),
        (4, 28, 40, 7017, "Element implicitly has an 'any' type because type 'typeof globalThis' has no index signature."),
        (5, 17, 39, 7053, "Element implicitly has an 'any' type because expression of type '\"__tsover\"' can't be used to index type 'typeof globalThis'.\n  Property '__tsover' does not exist on type 'typeof globalThis'."),
        (6, 14, 22, 2503, "Cannot find namespace '__tsover'."),
        (7, 14, 26, 2304, "Cannot find name '__tsover_mul'."),
        (8, 14, 22, 2304, "Cannot find name '__tsover'."),
        (9, 17, 27, 2304, "Cannot find name '__tsover_w'."),
    ];
    let mut pair = Pair::open(&fixture("editor"), "unsaved-names.ts", text, json!({}));
    let report = pair.tsover.request(
        "textDocument/diagnostic",
        json!({ "textDocument": text_document(&pair.path) }),
    );
    let found: Vec<_> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let range = &item["range"];
            (
                range["start"]["line"].as_u64().unwrap(),
                range["start"]["character"].as_u64().unwrap(),
                range["end"]["character"].as_u64().unwrap(),
                item["code"].as_i64().unwrap(),
                item["message"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(found, expected, "{report}");
}

/// A pair with `text` open as `name`, written to a project of its own with
/// `options`, so that they apply to it.
fn project_pair(project: &str, name: &str, text: &str, options: Value) -> Pair {
    let workspace = common::scratch(project);
    let mut config = json!({
        "extends": "../../../tests/fixtures/tsconfig.base.json",
        "compilerOptions": { "allowJs": true },
        "include": ["*.ts", "*.js"],
    });
    if let (Value::Object(all), Value::Object(more)) = (&mut config["compilerOptions"], options) {
        all.extend(more);
    }
    std::fs::write(workspace.join("tsconfig.json"), config.to_string()).unwrap();
    std::fs::write(workspace.join(name), text).unwrap();
    Pair::open(&workspace, name, text, json!({}))
}

#[test]
fn directives_by_rewrites_apply_only_where_the_file_is_checked() {
    let expect = "'use tsover';\nlet a = 1;\n// @ts-expect-error\na +\n  missing;\n";
    for (name, text, options) in [
        ("nocheck.ts", format!("// @ts-nocheck\n{expect}"), json!({})),
        ("plain.js", expect.to_string(), json!({})),
        (
            "unchecked.ts",
            expect.to_string(),
            json!({ "noCheck": true }),
        ),
        ("checked.js", expect.to_string(), json!({ "checkJs": true })),
        ("pragma.js", format!("// @ts-check\n{expect}"), json!({})),
        ("used.ts", expect.to_string(), json!({})),
        ("unused.ts", expect.replace("missing", "a"), json!({})),
    ] {
        let mut pair = project_pair("directives-checked", name, &text, options);
        pair.same(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
    }
}

#[test]
fn directives_stacked_by_a_rewrite_apply_like_the_stock_servers() {
    let (expect, ignore) = ("// @ts-expect-error\n", "// @ts-ignore\n");
    for stack in [
        format!("{expect}{ignore}"),
        format!("{ignore}{expect}"),
        format!("{expect}{expect}"),
        format!("{expect}\n// why\n{ignore}"),
    ] {
        for operation in ["a + missing;", "a +\n  missing;", "a +=\n  missing;"] {
            let text = format!("'use tsover';\nlet a = 1;\n{stack}{operation}\n");
            let mut pair = project_pair("directives-stacked", "stacked.ts", &text, json!({}));
            pair.same(
                "textDocument/diagnostic",
                json!({ "textDocument": text_document(&pair.path) }),
            );
        }
    }
}

#[test]
fn directives_reach_the_editor_as_written() {
    for directive in [
        "/** @ts-expect-error */",
        "/**\n * Doubles.\n * @ts-ignore */",
    ] {
        let text = format!(
            "'use tsover';\nlet a = 1;\n{directive}\nexport function f(n: number) {{ return a +\n  missing; }}\nf(1);\n"
        );
        let mut pair = project_pair("directives-written", "written.ts", &text, json!({}));
        pair.same(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
        let call = text.lines().count() as u32 - 1;
        let hover = pair.same("textDocument/hover", pair.at(call, 0));
        assert!(hover.to_string().contains("@ts-"), "{hover}");
        pair.same("textDocument/signatureHelp", pair.at(call, 2));
    }
}

#[test]
fn names_only_tsover_declares_are_reported_by_the_projects_options() {
    // What the stock compiler reports, without tsover's globals in its lib.
    let text = "\
        export const a = window.__tsover_add;\n\
        export const b = self['__tsover_sub'];\n\
        export const c = globalThis.__tsover_mul;\n\
        export const d = globalThis['__tsover'];\n\
        export class T implements __tsover.Skip {}\n\
        export const e = __tsover_div;\n";
    let window = "Property '__tsover_add' does not exist on type 'Window & typeof globalThis'.";
    let namespace = "Cannot find namespace '__tsover'.";
    let name = "Cannot find name '__tsover_div'.";
    let cases = [
        (
            json!({ "lib": ["ES2022", "DOM"] }),
            vec![
                (0, 24, 2339, window),
                (1, 22, 7015, "Element implicitly has an 'any' type because index expression is not of type 'number'."),
                (2, 28, 7017, "Element implicitly has an 'any' type because type 'typeof globalThis' has no index signature."),
                (3, 17, 7053, "Element implicitly has an 'any' type because expression of type '\"__tsover\"' can't be used to index type 'typeof globalThis'.\n  Property '__tsover' does not exist on type 'typeof globalThis'."),
                (4, 26, 2503, namespace),
                (5, 17, 2304, name),
            ],
        ),
        (
            json!({ "lib": ["ES2022", "DOM"], "noImplicitAny": false }),
            vec![(0, 24, 2339, window), (4, 26, 2503, namespace), (5, 17, 2304, name)],
        ),
    ];
    for (options, expected) in cases {
        let mut pair = project_pair("names-options", "names.ts", text, options.clone());
        let report = pair.tsover.request(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
        let found: Vec<_> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let start = &item["range"]["start"];
                (
                    start["line"].as_u64().unwrap(),
                    start["character"].as_u64().unwrap(),
                    item["code"].as_i64().unwrap(),
                    item["message"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(found, expected, "{options}: {report}");
        // Nothing of tsover's own is found for them.
        let hover = pair.tsover.request("textDocument/hover", pair.at(5, 20));
        assert!(!hover.to_string().contains("zqjxkw"), "{hover}");
        let definition = pair
            .tsover
            .request("textDocument/definition", pair.at(5, 20));
        assert_eq!(definition, json!([]), "{definition}");
    }
}

#[test]
fn directives_apply_by_the_lines_written() {
    // The rewrite checks an assigned property on the right operand's line,
    // so a directive there must not hide it, and one above the target must.
    let texts = [
        "let o = { x: 1 };\no.x +=\n// @ts-expect-error\n  \"bad\";\n",
        "let o = { x: 1 };\no.x +=\n// @ts-ignore\n  \"bad\";\n",
        "let o = { x: 1 };\n// @ts-expect-error\no.x +=\n  \"bad\";\n",
        "let o = { x: 1 };\n/* @ts-ignore */\n\n// note\no.x +=\n  \"bad\";\n",
        "let o = { x: 1 };\n// @ts-expect-error\nconst n = o.x + o.x;\nlet u = 1;\n",
        "let o = { x: 1 };\nlet a = o.x + o.x;\n// @ts-expect-error\nconst q: number = \"x\";\n// @ts-expect-error\nconst r: number = 1;\n",
    ];
    for text in texts {
        let text = format!("'use tsover';\n{text}");
        let mut pair = Pair::open(
            &fixture("editor"),
            "unsaved-directives.ts",
            &text,
            json!({}),
        );
        pair.same(
            "textDocument/diagnostic",
            json!({ "textDocument": text_document(&pair.path) }),
        );
    }
}

#[test]
fn an_added_assertion_keeps_what_it_asserts() {
    // The quick fix for an export without a declared type asserts the
    // whole operator expression, a compound assignment included.
    for (expression, stock_text) in [("s += b", true), ("a + b", false), ("a ** b", false)] {
        let text =
            format!("'use tsover';\nlet s = '', a = 1, b = 2;\nexport default {expression};\n");
        let mut pair = Pair::open(
            &fixture("editor-fixes"),
            "unsaved-asserted.ts",
            &text,
            json!({}),
        );
        let document = json!({ "textDocument": text_document(&pair.path) });
        let mut fixed = Vec::new();
        for editor in [&mut pair.tsover, &mut pair.stock] {
            let report = editor.request("textDocument/diagnostic", document.clone());
            let diagnostic = report["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["code"] == 9037)
                .cloned()
                .unwrap_or_else(|| panic!("{report}"));
            let actions = editor.request(
                "textDocument/codeAction",
                json!({
                    "textDocument": text_document(&pair.path),
                    "range": diagnostic["range"],
                    "context": { "diagnostics": [diagnostic], "only": ["quickfix"] },
                }),
            );
            let action = actions
                .as_array()
                .unwrap()
                .iter()
                .find(|action| {
                    action["title"]
                        .as_str()
                        .unwrap()
                        .starts_with("Add satisfies and an inline type assertion")
                })
                .cloned()
                .unwrap_or_else(|| panic!("{actions}"));
            let edited = apply(&text, &edits_for(&action["edit"], &pair.path));
            editor.change(&pair.path, 2, json!([{ "text": edited }]));
            let report = editor.request("textDocument/diagnostic", document.clone());
            fixed.push((edited, report["items"].clone()));
        }
        // What is left is that `a` or `s` is never read.
        assert_eq!(fixed[0].1, fixed[1].1, "{}", fixed[0].0);
        assert!(!fixed[0].1.to_string().contains("9037"), "{}", fixed[0].0);
        if stock_text {
            assert_eq!(fixed[0].0, fixed[1].0);
        }
    }
}

/// Every shape check mode writes: compound assignments in statement and
/// value position, reported apart under a directive, with member and element
/// targets, whose value is awaited or yielded; a plain assignment of an
/// operator expression; operands with views and without.
const SHAPES: &str = "'use tsover';\n// @ts-ignore\nlet t = 0, x = 3, a = 1, b = 2, i = 0;\nconst xs = [1, 2];\nt +=\n  x;\nconst r = (t -=\n  x);\nx = a * b;\nxs[i] += 1;\nclass P { v = 1; p = this; m() { this.p.v **= 2; return this.p.v * 2; } }\nasync function h(p: Promise<number>) { t += await p; return t; }\nfunction* g(): Generator<number, void, number> { t += yield 1; }\nexport const n = a + null + (r + h.length) * b;\nt *= Math.max(a, b) + 1;\n";

/// Where each name in `text` starts, other than keywords and library names.
fn name_starts(text: &str) -> Vec<(u32, u32)> {
    const SKIP: &[&str] = &[
        "use", "tsover", "ts", "ignore", "let", "const", "class", "this", "return", "async",
        "function", "await", "yield", "export", "null", "Promise", "number", "length", "Math",
        "max",
    ];
    let mut starts = Vec::new();
    for (line, content) in text.lines().enumerate() {
        let bytes = content.as_bytes();
        let mut column = 0;
        while column < bytes.len() {
            let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
            if word(bytes[column]) && (column == 0 || !word(bytes[column - 1])) {
                let end = (column..bytes.len())
                    .find(|&at| !word(bytes[at]))
                    .unwrap_or(bytes.len());
                let name = &content[column..end];
                if !SKIP.contains(&name) && !bytes[column].is_ascii_digit() {
                    starts.push((line as u32, column as u32));
                }
                column = end;
            } else {
                column += 1;
            }
        }
    }
    starts
}

#[test]
fn every_rewritten_shape_answers_like_the_stock_server() {
    for (name, text) in [
        ("unsaved-shapes.ts", SHAPES.to_string()),
        (
            "unsaved-shapes.js",
            SHAPES.replace("(p: Promise<number>)", "(p)"),
        ),
    ] {
        let mut pair = Pair::open(
            &fixture("editor"),
            name,
            &text,
            semantic_token_capabilities(),
        );
        for editor in [&mut pair.tsover, &mut pair.stock] {
            editor.configure(json!({ "inlayHints": {
                "parameterNames": { "enabled": "all" },
                "parameterTypes": { "enabled": true },
                "variableTypes": { "enabled": true },
                "propertyDeclarationTypes": { "enabled": true },
                "functionLikeReturnTypes": { "enabled": true },
            } }));
        }
        let document = json!({ "textDocument": text_document(&pair.path) });
        // Every use of every name once, none in a copy.
        for (line, character) in name_starts(&text) {
            let at = pair.at(line, character);
            let mut references = at.clone();
            references["context"] = json!({ "includeDeclaration": true });
            pair.same("textDocument/references", references);
            pair.same("textDocument/documentHighlight", at.clone());
            pair.same("textDocument/definition", at.clone());
            pair.same("textDocument/hover", at.clone());
            let mut rename = at.clone();
            rename["newName"] = json!("zz");
            pair.same("textDocument/rename", rename);
        }
        for method in [
            "textDocument/semanticTokens/full",
            "textDocument/documentSymbol",
            "textDocument/foldingRange",
        ] {
            pair.same(method, document.clone());
        }
        let lines = text.lines().count() as u32;
        let mut hints = document.clone();
        hints["range"] = range((0, 0), (lines, 0));
        pair.same("textDocument/inlayHint", hints);
        let positions: Vec<Value> = text
            .lines()
            .enumerate()
            .flat_map(|(line, content)| {
                (0..content.len())
                    .map(move |character| json!({ "line": line, "character": character }))
            })
            .collect();
        let mut selection = document.clone();
        selection["positions"] = json!(positions);
        pair.same("textDocument/selectionRange", selection);
        for (line, content) in text.lines().enumerate() {
            let line = line as u32;
            let mut actions = document.clone();
            actions["range"] = range((line, 0), (line, content.len() as u32));
            actions["context"] = json!({ "diagnostics": [] });
            pair.same("textDocument/codeAction", actions);
        }
        // Inside the arguments of a call in a compound assignment's value.
        let call = text.lines().nth(14).unwrap().find("b)").unwrap() as u32;
        let help = pair.same("textDocument/signatureHelp", pair.at(14, call));
        assert!(help.to_string().contains("max"), "{help}");
        let async_function = pair.at(11, 15);
        let items = pair.same("textDocument/prepareCallHierarchy", async_function);
        pair.same("callHierarchy/outgoingCalls", json!({ "item": items[0] }));
        // Nothing the rewrite wrote is offered where an operator is.
        for (line, content) in text.lines().enumerate() {
            for (column, _) in content.match_indices(['+', '-', '*']) {
                let completions = pair.tsover.request(
                    "textDocument/completion",
                    pair.at(line as u32, column as u32 + 1),
                );
                assert!(
                    !completions.to_string().contains("__tsover"),
                    "{name} {line}:{column}"
                );
            }
        }
    }
}

/// Operators outside scopes, some with operands that have overloads: the
/// source `tests/parity.rs` compares with the fork.
const OUTSIDE: &str = "import 'tsover-runtime';
interface V { x: number; [Symbol.operatorPlus](a: V, b: V): V; [Symbol.operatorStar](a: V | number, b: V | number): V }
declare const v: V;
declare const w: V;
declare function mk(): V;
declare const n: number;
let u = v;
export const a = v + w;
export const b = v + 'x';
u += w;
export const c = v * 2;
export const d = n * 2;
export const e = ({}) * 2;
export const f = mk() * 2;
export const g = v * w * 2;
export const h = 2 * mk();
export function k<T extends V>(t: T) { return t * 2; }
export function m<T extends V | number>(t: T) { return t * 2; }
export const p = (v + w, 1);
export const q = (v + w) ?? 1;
export const r = 'a' + 1;
export const s = n + n;
export function t() { 'use tsover'; return v * 2; }
export const y = v *
  w;
export const z = [v].map((x) => x * x);
";

#[test]
fn probed_operators_outside_scopes_warn_and_answer_like_the_stock_server() {
    let probing = [("TSOVER_PROBE_OUTSIDE", std::ffi::OsStr::new("1"))];
    let mut pair = Pair::open_in(
        &fixture("editor"),
        "unsaved-outside.ts",
        OUTSIDE,
        semantic_token_capabilities(),
        &probing,
    );
    for editor in [&mut pair.tsover, &mut pair.stock] {
        editor.configure(json!({ "inlayHints": {
            "parameterNames": { "enabled": "all" },
            "variableTypes": { "enabled": true },
            "functionLikeReturnTypes": { "enabled": true },
        } }));
    }
    let document = json!({ "textDocument": text_document(&pair.path) });
    // What the stock server reports, and a warning where the fork warned:
    // an operand has an overload that only applies inside a scope.
    let (ours, stock) = pair.ask("textDocument/diagnostic", document.clone());
    let mut warned: Vec<u64> = ours["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["code"] == 95198)
        .map(|item| item["range"]["start"]["line"].as_u64().unwrap() + 1)
        .collect();
    warned.sort_unstable();
    assert_eq!(
        warned,
        [8, 9, 10, 11, 14, 15, 16, 17, 18, 19, 20, 24, 26],
        "{ours}"
    );
    // Inside the scope, `v * 2` has its overload: the line is tsover's own.
    const SCOPE: u32 = 22;
    // Where one diagnostic
    // stands for what the probe hid, it comes after those on the same range.
    let sorted = |items: &Value| {
        let mut items: Vec<String> = items
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["code"] != 95198 && item["range"]["start"]["line"] != SCOPE)
            .map(|item| {
                let fields: std::collections::BTreeMap<String, Value> =
                    serde_json::from_value(item.clone()).unwrap();
                serde_json::to_string(&fields).unwrap()
            })
            .collect();
        items.sort();
        items
    };
    assert_eq!(sorted(&ours["items"]), sorted(&stock["items"]));

    // Typed a character at a time, through text that does not parse, then
    // renamed: the probes come along and are found where they were.
    let lines = OUTSIDE.lines().count() as u32;
    let typed = "export const x = (v + mk()) * w;";
    for (index, _) in typed.char_indices() {
        let character = index as u32;
        let change = json!([{ "range": range((lines, character), (lines, character)), "text": &typed[index..=index] }]);
        for editor in [&mut pair.tsover, &mut pair.stock] {
            editor.change(&pair.path, 2 + index as i64, change.clone());
        }
        let (ours, stock) = pair.ask("textDocument/diagnostic", document.clone());
        assert_eq!(
            sorted(&ours["items"]),
            sorted(&stock["items"]),
            "{}",
            &typed[..=index]
        );
    }
    let (ours, _) = pair.ask("textDocument/diagnostic", document.clone());
    let typed_warnings = ours["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["code"] == 95198 && item["range"]["start"]["line"] == lines)
        .count();
    assert_eq!(typed_warnings, 2, "{ours}");
    let mut rename = pair.at(lines, typed.find("mk").unwrap() as u32);
    rename["newName"] = json!("make");
    pair.same("textDocument/rename", rename);

    for (line, character) in name_starts(OUTSIDE) {
        if line == SCOPE {
            continue;
        }
        let at = pair.at(line, character);
        let mut references = at.clone();
        references["context"] = json!({ "includeDeclaration": true });
        pair.same("textDocument/references", references);
        pair.same("textDocument/definition", at.clone());
        pair.same("textDocument/hover", at.clone());
        let mut rename = at.clone();
        rename["newName"] = json!("zz");
        pair.same("textDocument/rename", rename);
    }
    // Every operator token, and right after it.
    for (line, content) in OUTSIDE.lines().enumerate() {
        if line as u32 == SCOPE {
            continue;
        }
        for (column, _) in content.match_indices(['+', '*']) {
            for character in [column, column + 1] {
                let at = pair.at(line as u32, character as u32);
                pair.same("textDocument/hover", at.clone());
                // Where an operand is typed. In the blank in front of an
                // operator, the previous token is the probe's parenthesis,
                // and auto-imports are offered where stock offers none.
                if character == column {
                    continue;
                }
                // Where to resolve an item is the server's own business.
                let (mut ours, mut stock) = pair.ask("textDocument/completion", at);
                let resolved = |editor: &mut Editor, list: &Value| {
                    let mut item =
                        editor.request("completionItem/resolve", list["items"][0].clone());
                    item.as_object_mut().unwrap().remove("data");
                    item
                };
                assert_eq!(
                    resolved(&mut pair.tsover, &ours),
                    resolved(&mut pair.stock, &stock)
                );
                // The stock server's lib has tsover's globals, which tsover
                // does not offer.
                if let Some(items) = stock["items"].as_array_mut() {
                    items.retain(|item| !item["label"].as_str().unwrap().starts_with("__tsover"));
                }
                // Editors order items by their sort text and label; among
                // equals, auto-imports come in whatever order the server
                // found the modules in.
                for list in [&mut ours, &mut stock] {
                    let items = list["items"].as_array_mut().unwrap();
                    for item in items.iter_mut() {
                        item.as_object_mut().unwrap().remove("data");
                    }
                    items.sort_by_key(|item| {
                        (item["sortText"].to_string(), item["label"].to_string())
                    });
                }
                assert_eq!(ours, stock, "{line}:{character}");
            }
        }
    }
    for method in [
        "textDocument/semanticTokens/full",
        "textDocument/documentSymbol",
        "textDocument/foldingRange",
    ] {
        pair.same(method, document.clone());
    }
    let lines = OUTSIDE.lines().count() as u32;
    let mut hints = document.clone();
    hints["range"] = range((0, 0), (lines, 0));
    let (mut ours, mut stock) = pair.ask("textDocument/inlayHint", hints);
    for hints in [&mut ours, &mut stock] {
        hints
            .as_array_mut()
            .unwrap()
            .retain(|hint| hint["position"]["line"] != SCOPE);
    }
    assert_eq!(ours, stock);
    for (line, content) in OUTSIDE.lines().enumerate() {
        let line = line as u32;
        // Inside the arguments of a call that is an operand.
        for (column, _) in content.match_indices("mk(") {
            pair.same(
                "textDocument/signatureHelp",
                pair.at(line, column as u32 + 3),
            );
        }
        let mut actions = document.clone();
        actions["range"] = range((line, 0), (line, content.len() as u32));
        actions["context"] = json!({ "diagnostics": [] });
        pair.same("textDocument/codeAction", actions);
    }
}

/// `main.js` of the `editor-js` fixtures, and the same functions in JSX.
fn javascript_sources(workspace: &Path) -> [(&'static str, String); 2] {
    let text = fs_text(&workspace.join("main.js")).replace("\r\n", "\n");
    let jsx = text.replace("return sum.x;", "return <i>{sum.x}</i>;");
    [("unsaved-main.js", text), ("unsaved-view.jsx", jsx)]
}

#[test]
fn javascript_is_checked_and_edited_through_the_rewrite() {
    let workspace = fixture("editor-js");
    for (name, text) in javascript_sources(&workspace) {
        let path = workspace.join(name);
        let mut editor = Editor::start(&workspace);
        open_in_language(&mut editor, &path, &text);
        let diagnostics = editor.diagnostics(&path);
        assert_eq!(diagnostics.len(), 1, "{name} {diagnostics:?}");
        assert_eq!(diagnostics[0]["range"], range((18, 9), (18, 14)), "{name}");
        assert!(
            editor.hover(&path, 8, 8).contains("const sum: Vec2f"),
            "{name}"
        );
        let edit = editor.request(
            "textDocument/rename",
            json!({ "textDocument": text_document(&path), "position": { "line": 8, "character": 8 }, "newName": "total" }),
        );
        let renamed = apply(&text, &edits_for(&edit, &path));
        assert_eq!(renamed, text.replace("sum", "total"), "{name}");

        // The type of the second operand fixed: the operator is fine.
        let line = text.lines().nth(14).unwrap();
        let column = line.find("Vec3f").unwrap() as u32;
        editor.change(
            &path,
            2,
            json!([{ "range": range((14, column), (14, column + 5)), "text": "Vec2f" }]),
        );
        assert_eq!(editor.diagnostics(&path), Vec::<Value>::new(), "{name}");
        assert!(editor.hover(&path, 18, 9).contains("Vec2f"), "{name}");
    }
}

#[test]
fn unchecked_javascript_answers_like_the_stock_server() {
    // With `checkJs` off nothing in a JavaScript file is reported, whatever
    // its operators do. A member of an operator's value is another matter:
    // the overload gives `sum` its type, where the stock server has none.
    let workspace = fixture("editor-js-unchecked");
    let [(name, text), _] = javascript_sources(&workspace);
    let mut pair = Pair::open(&workspace, name, &text, json!({}));
    let document = json!({ "textDocument": text_document(&pair.path) });
    let diagnostics = pair.same("textDocument/diagnostic", document.clone());
    assert_eq!(diagnostics["items"], json!([]), "{diagnostics}");
    let lines: Vec<&str> = text.lines().collect();
    let declared = |&(line, character): &(u32, u32)| {
        !lines[line as usize][..character as usize].ends_with('.')
    };
    for (line, character) in name_starts(&text).into_iter().filter(declared) {
        let at = pair.at(line, character);
        pair.same("textDocument/definition", at.clone());
        let mut rename = at.clone();
        rename["newName"] = json!("zz");
        pair.same("textDocument/rename", rename);
    }
    pair.same("textDocument/documentSymbol", document);
}

/// Asks both servers about every character of `line`, and insists on the
/// same answers, errors included. Hovers on operator tokens are tsover's own.
fn every_character_answers_alike(pair: &mut Pair, line: u32, content: &str) {
    for character in 0..=content.len() as u32 {
        let at = pair.at(line, character);
        let mut references = at.clone();
        references["context"] = json!({ "includeDeclaration": true });
        let mut rename = at.clone();
        rename["newName"] = json!("total");
        let on_operator = content
            .as_bytes()
            .get(character as usize)
            .is_some_and(|byte| b"+-*/%=".contains(byte));
        for (method, params) in [
            ("textDocument/hover", at.clone()),
            ("textDocument/definition", at.clone()),
            ("textDocument/documentHighlight", at.clone()),
            ("textDocument/references", references),
            ("textDocument/prepareRename", at.clone()),
            ("textDocument/rename", rename),
        ] {
            if method == "textDocument/hover" && on_operator {
                continue;
            }
            let (ours, _) = pair.tsover.exchange(method, params.clone());
            let (stock, _) = pair.stock.exchange(method, params);
            assert_eq!(
                (
                    ours.get("result"),
                    ours.get("error").map(|error| &error["code"])
                ),
                (
                    stock.get("result"),
                    stock.get("error").map(|error| &error["code"])
                ),
                "{method} at {line}:{character} of {content}"
            );
        }
    }
}

#[test]
fn positions_next_to_an_operator_answer_like_the_stock_server() {
    // Right after a compact `+=` is the right operand, though the rewrite
    // inserts the read of the target there.
    let text = "'use tsover';\nlet a=1,b=2;\na+=b;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-compact.ts", text, json!({}));
    every_character_answers_alike(&mut pair, 2, "a+=b;");
    // A probed operator stays where it is: inside it there is nothing to
    // find, not the expression the probe passes on.
    let text = "let o={x:1},b=2;\no.x += b;\n";
    let mut pair = Pair::open_in(
        &fixture("editor"),
        "unsaved-probed.ts",
        text,
        json!({}),
        &[("TSOVER_PROBE_OUTSIDE", std::ffi::OsStr::new("1"))],
    );
    every_character_answers_alike(&mut pair, 1, "o.x += b;");
}

#[test]
fn string_operands_are_neither_renamed_nor_completed() {
    // Rewritten, a string operand is an argument whose parameter type would
    // suggest it and rename it as a string literal type.
    let text = "'use tsover';\nlet a = 1; a + \"foo\"; let x = \"foo\"; a + ('foo'); x += `foo`;\n";
    let mut pair = Pair::open(&fixture("editor"), "unsaved-strings.ts", text, json!({}));
    let line = text.lines().nth(1).unwrap();
    for character in 0..=line.len() as u32 {
        let at = pair.at(1, character);
        let mut rename = at.clone();
        rename["newName"] = json!("bar");
        for (method, params) in [
            ("textDocument/prepareRename", at.clone()),
            ("textDocument/rename", rename),
        ] {
            let (tsover, _) = pair.tsover.exchange(method, params.clone());
            let (stock, _) = pair.stock.exchange(method, params);
            assert_eq!(
                (tsover.get("result"), tsover.get("error")),
                (stock.get("result"), stock.get("error")),
                "{method} at {character}"
            );
        }
        // The lists elsewhere hold tsover's globals; inside a string there
        // is none.
        let (tsover, stock) = pair.ask("textDocument/completion", at);
        assert_eq!(tsover.is_null(), stock.is_null(), "at {character}");
        assert!(!tsover.to_string().contains("\"foo\""), "at {character}");
    }
}

#[test]
fn closing_a_file_the_disk_disagrees_with_has_the_editor_pull_again() {
    let workspace = shadow_workspace("refresh-on-close");
    let (library, user) = (workspace.join("lib.ts"), workspace.join("use.ts"));
    let refresh = json!({ "refreshSupport": true });
    let mut editor = Editor::start_with(
        &workspace,
        json!({ "workspace": { "inlayHint": refresh, "diagnostics": refresh } }),
    );
    editor.open(&user);
    // The refresh requests closing the library brings: the proxy sends them
    // as it passes the close on, so ahead of its answer to what follows.
    // Waiting for quiet instead lets in those of a workspace scan that
    // outlasted `initialize`, which come whenever it ends.
    let close = |editor: &mut Editor| {
        editor.notify(
            "textDocument/didClose",
            json!({ "textDocument": text_document(&library) }),
        );
        let (_, seen) = editor.exchange(
            "textDocument/hover",
            json!({ "textDocument": text_document(&user), "position": { "line": 3, "character": 27 } }),
        );
        seen.into_iter()
            .filter_map(|message| message["method"].as_str().map(str::to_string))
            .filter(|method| method.ends_with("/refresh"))
            .collect::<Vec<_>>()
    };

    // Unsaved, `double` returns a number; closed, the disk has it return a
    // vector again.
    open_in_language(
        &mut editor,
        &library,
        &LIBRARY.replace("v + v;", "(v + v).x;"),
    );
    assert_eq!(double_returns(&mut editor, &user), "number");
    assert_eq!(
        close(&mut editor),
        [
            "workspace/diagnostic/refresh",
            "workspace/inlayHint/refresh"
        ]
    );
    assert_eq!(double_returns(&mut editor, &user), "Vec2f");

    // Closed as it is on disk, nothing changes for anyone.
    open_in_language(&mut editor, &library, LIBRARY);
    double_returns(&mut editor, &user);
    assert_eq!(close(&mut editor), Vec::<String>::new());
}

#[test]
fn a_missing_import_is_offered_as_often_as_by_the_stock_server() {
    // In the rewritten file the missing name is read twice, once in the
    // second view of the operand, and the server offers to fix both.
    let workspace = common::scratch("missing-import");
    std::fs::write(
        workspace.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts"] }"#,
    )
    .unwrap();
    std::fs::write(
        workspace.join("sibling.ts"),
        "export const myLongConstant = 1;\n",
    )
    .unwrap();
    for text in [
        "'use tsover';\nlet a = 1; a + myLongConstant;\n",
        "'use tsover';\nlet a = 1; a + myLongConstant; myLongConstant;\n",
    ] {
        let mut pair = Pair::open(&workspace, "unsaved-imports.ts", text, json!({}));
        let diagnostics = pair.tsover.diagnostics(&pair.path);
        let missing: Vec<Value> = diagnostics
            .into_iter()
            .filter(|diagnostic| diagnostic["code"] == 2304)
            .collect();
        let mut actions = json!({ "textDocument": text_document(&pair.path) });
        actions["range"] = missing[0]["range"].clone();
        actions["context"] = json!({ "diagnostics": [missing[0]] });
        let titles = pair.same("textDocument/codeAction", actions);
        assert!(!titles.as_array().unwrap().is_empty(), "{text}");
    }
}

#[test]
fn names_spelled_like_the_helpers_that_the_user_declares_are_found() {
    let text = "export const o = { __tsover_add: 1 };\no.__tsover_add;\nexport function __tsover_sub(n: number) { return n; }\n__tsover_sub(1);\n";
    let mut pair = Pair::open(
        &fixture("editor"),
        "unsaved-own-helpers.ts",
        text,
        json!({}),
    );
    let labels = |completions: &Value| -> Vec<String> {
        completions["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["label"].as_str())
            .filter(|label| label.starts_with("__tsover"))
            .map(str::to_string)
            .collect()
    };
    // The server compared with has tsover's globals as well; the user's
    // names are what both offer.
    for (line, character, own) in [(1, 2, "__tsover_add"), (3, 0, "__tsover_sub")] {
        let completions = pair
            .tsover
            .request("textDocument/completion", pair.at(line, character));
        assert_eq!(labels(&completions), [own], "{line}:{character}");
    }
    let items = pair.same("textDocument/prepareCallHierarchy", pair.at(2, 17));
    assert_eq!(items.as_array().map(Vec::len), Some(1), "{items}");
    pair.same("callHierarchy/incomingCalls", json!({ "item": items[0] }));
}

#[test]
fn selections_and_folds_follow_the_code_the_user_wrote() {
    // The calls the operators became nest differently, and their copies of
    // operands hold blanked comments.
    for text in [
        "'use tsover';\nlet a = 1; `sum ${a + a}`;\n",
        "'use tsover';\nlet a = 1, b = 2;\n/*c*/ a + b;\nconst o = {\n  v: a *\n    b,\n};\n",
    ] {
        let mut pair = Pair::open(&fixture("editor"), "unsaved-structure.ts", text, json!({}));
        let document = json!({ "textDocument": text_document(&pair.path) });
        pair.same("textDocument/foldingRange", document.clone());
        let positions: Vec<Value> = text
            .lines()
            .enumerate()
            .flat_map(|(line, content)| {
                (0..=content.len())
                    .map(move |character| json!({ "line": line, "character": character }))
            })
            .collect();
        let mut selection = document;
        selection["positions"] = json!(positions);
        pair.same("textDocument/selectionRange", selection);
    }
}

#[test]
fn files_outside_the_workspace_imported_late_or_indirectly_are_shadowed() {
    let (first, other) = (common::scratch("late-first"), common::scratch("late-other"));
    std::fs::write(
        first.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts"] }"#,
    )
    .unwrap();
    std::fs::write(other.join("lib.ts"), LIBRARY).unwrap();
    let library = "'../late-other/lib'";
    // A barrel in the workspace without a scope of its own.
    std::fs::write(
        first.join("index.ts"),
        format!("export {{ double }} from {library};\n"),
    )
    .unwrap();
    let user = first.join("use.ts");
    for (case, import) in [
        ("edited in", library.to_string()),
        ("through a barrel", "'./index'".to_string()),
        ("after a comment", format!("/* the library */ {library}")),
    ] {
        let text = USE.replace("'./lib'", &import);
        let mut editor = Editor::start(&first);
        if case == "edited in" {
            std::fs::write(&user, "export {};\n").unwrap();
            editor.open(&user);
            assert_eq!(editor.diagnostics(&user), Vec::<Value>::new());
            editor.change(&user, 2, json!([{ "text": text }]));
        } else {
            std::fs::write(&user, &text).unwrap();
            editor.open(&user);
        }
        assert_eq!(double_returns(&mut editor, &user), "Vec2f", "{case}");
        let diagnostics = editor.diagnostics(&user);
        let codes: Vec<&Value> = diagnostics.iter().map(|item| &item["code"]).collect();
        assert_eq!(codes, [&json!(2322)], "{case}: {diagnostics:?}");
    }
}

#[test]
fn a_barrel_changed_on_disk_shadows_what_it_now_imports() {
    let (first, other) = (
        common::scratch("barrel-first"),
        common::scratch("barrel-other"),
    );
    std::fs::write(
        first.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts"] }"#,
    )
    .unwrap();
    std::fs::write(other.join("lib.ts"), LIBRARY).unwrap();
    let (barrel, user) = (first.join("index.ts"), first.join("use.ts"));
    std::fs::write(&user, USE.replace("'./lib'", "'./index'")).unwrap();
    // Told of the change, or left to notice it.
    for notified in [true, false] {
        std::fs::write(
            &barrel,
            "export function double(v: unknown) { return 1; }\n",
        )
        .unwrap();
        let mut editor = Editor::start(&first);
        editor.open(&user);
        assert!(editor
            .hover(&user, 3, 27)
            .contains("double(v: unknown): number"));
        std::fs::write(&barrel, "export { double } from '../barrel-other/lib';\n").unwrap();
        if notified {
            editor.notify(
                "workspace/didChangeWatchedFiles",
                json!({ "changes": [{ "uri": uri(&barrel), "type": 2 }] }),
            );
            assert_eq!(double_returns(&mut editor, &user), "Vec2f");
        } else {
            // Only the proxy's watcher can notice, whenever it next looks.
            let deadline = Instant::now() + Duration::from_secs(60);
            while !editor
                .hover(&user, 3, 27)
                .contains("double(v: Vec2f): Vec2f")
            {
                assert!(Instant::now() < deadline, "lib.ts never got a shadow");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let diagnostics = editor.diagnostics(&user);
        let codes: Vec<&Value> = diagnostics.iter().map(|item| &item["code"]).collect();
        assert_eq!(codes, [&json!(2322)], "{notified}: {diagnostics:?}");
    }
}

#[test]
fn files_outside_the_workspace_that_it_imports_are_shadowed() {
    // The same answers whether the folder with the library was never in the
    // workspace, or was and has been taken out of it.
    let (first, other) = (
        common::scratch("imports-first"),
        common::scratch("imports-other"),
    );
    std::fs::write(
        first.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts"] }"#,
    )
    .unwrap();
    let user = first.join("use.ts");
    std::fs::write(&user, USE.replace("'./lib'", "'../imports-other/lib'")).unwrap();
    std::fs::write(other.join("lib.ts"), LIBRARY).unwrap();
    let folder = json!([{ "uri": uri(&other), "name": "other" }]);
    for removed in [false, true] {
        let mut editor = Editor::start(&first);
        if removed {
            editor.notify(
                "workspace/didChangeWorkspaceFolders",
                json!({ "event": { "added": folder, "removed": [] } }),
            );
        }
        editor.open(&user);
        if removed {
            assert_eq!(double_returns(&mut editor, &user), "Vec2f");
            editor.notify(
                "workspace/didChangeWorkspaceFolders",
                json!({ "event": { "added": [], "removed": folder } }),
            );
        }
        assert_eq!(double_returns(&mut editor, &user), "Vec2f", "{removed}");
        let diagnostics = editor.diagnostics(&user);
        let codes: Vec<&Value> = diagnostics.iter().map(|item| &item["code"]).collect();
        assert_eq!(codes, [&json!(2322)], "{removed}: {diagnostics:?}");
    }
}

/// Types `typed` at `line` and `character` of `text`, a file named `name`
/// in the editor fixture's project, in both servers, then opens what that
/// gives afresh in both: `check` sees each pair, the one typed in first.
fn typed_and_afresh(
    name: &str,
    text: &str,
    (line, character): (u32, u32),
    typed: &str,
    mut check: impl FnMut(&mut Pair),
) {
    // A stock server asked nothing is slow to exit: each is asked once.
    let mut checked = |pair: &mut Pair| {
        check(pair);
        pair.stock.diagnostics(&pair.path);
    };
    let mut live = Pair::open(&fixture("editor"), name, text, json!({}));
    let at = json!({ "line": line, "character": character });
    let change = json!([{ "range": { "start": at, "end": at }, "text": typed }]);
    for editor in [&mut live.tsover, &mut live.stock] {
        editor.change(&live.path, 2, change.clone());
    }
    checked(&mut live);
    drop(live);
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let edited = &mut lines[line as usize];
    let split = edited
        .char_indices()
        .map(|(index, _)| index)
        .chain([edited.len()])
        .nth(character as usize)
        .unwrap();
    edited.insert_str(split, typed);
    let mut fresh = Pair::open(&fixture("editor"), name, &lines.join("\n"), json!({}));
    checked(&mut fresh);
}

/// Both servers' diagnostics for the pair's file, insisting they agree.
fn same_diagnostics(pair: &mut Pair) -> Value {
    pair.same(
        "textDocument/diagnostic",
        json!({ "textDocument": text_document(&pair.path) }),
    )
}

#[test]
fn errors_at_the_end_of_a_file_with_a_moved_directive_are_reported() {
    for operand in ["missing", "a"] {
        let text = format!("'use tsover';\nlet a = 1;\n// @ts-expect-error\n{operand} +\n a;");
        for typed in [
            "\nMath.abs(",
            "\nfunction f() {",
            "\nlet y = [",
            "\n/*",
            "\nlet t = `",
            "\nlet s = 'x\\",
        ] {
            typed_and_afresh("unsaved-end.ts", &text, (4, 3), typed, |pair| {
                let report = same_diagnostics(pair);
                assert!(report["items"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty()));
            });
        }
    }
}

#[test]
fn what_the_user_spells_like_a_disarmed_directive_reaches_the_editor_as_written() {
    let text = "'use tsover';\nlet a = 1;\n// @ts-expect-error\nmissing +\n a;";
    let typed = "\n/** Keep @ts_ignore */\nexport function demo(text: '@ts_ignore') { return text; }\ndemo('@ts_ignore');\nexport const text = '@ts_ignore';";
    typed_and_afresh("unsaved-spelled.ts", text, (4, 3), typed, |pair| {
        same_diagnostics(pair);
        let (list, stock_list) = pair.ask("textDocument/completion", pair.at(7, 6));
        let find = |list: &Value| {
            list["items"]
                .as_array()
                .and_then(|items| items.iter().find(|item| item["label"] == "@ts_ignore"))
                .cloned()
                .unwrap_or_else(|| panic!("{list}"))
        };
        let (item, stock_item) = (find(&list), find(&stock_list));
        assert_eq!(item["textEdit"], stock_item["textEdit"]);
        let resolved = pair.tsover.request("completionItem/resolve", item);
        let stock_resolved = pair.stock.request("completionItem/resolve", stock_item);
        assert_eq!(resolved["detail"], stock_resolved["detail"]);
        for (line, character) in [(7, 0), (8, 13)] {
            let hover = pair.same("textDocument/hover", pair.at(line, character));
            assert!(hover.to_string().contains("@ts_ignore"), "{hover}");
        }
        pair.same("textDocument/signatureHelp", pair.at(7, 5));
    });
}

#[test]
fn closing_a_file_the_disk_has_changed_shadows_what_it_now_imports() {
    let (first, other) = (
        common::scratch("closing-first"),
        common::scratch("closing-other"),
    );
    std::fs::write(
        first.join("tsconfig.json"),
        r#"{ "extends": "../../../tests/fixtures/tsconfig.base.json", "include": ["*.ts"] }"#,
    )
    .unwrap();
    std::fs::write(other.join("lib.ts"), LIBRARY).unwrap();
    let (barrel, user) = (first.join("index.ts"), first.join("use.ts"));
    std::fs::write(&user, USE.replace("'./lib'", "'./index'")).unwrap();
    std::fs::write(
        &barrel,
        "export function double(v: unknown) { return 1; }\n",
    )
    .unwrap();
    let mut editor = Editor::start(&first);
    editor.open(&user);
    editor.open(&barrel);
    assert!(editor
        .hover(&user, 3, 27)
        .contains("double(v: unknown): number"));
    // The editor keeps its text until the file is closed.
    std::fs::write(&barrel, "export { double } from '../closing-other/lib';\n").unwrap();
    watched(&mut editor, &[(&barrel, CHANGED)]);
    editor.notify(
        "textDocument/didClose",
        json!({ "textDocument": text_document(&barrel) }),
    );
    // Live, and afresh.
    let mut fresh = Editor::start(&first);
    fresh.open(&user);
    for editor in [&mut editor, &mut fresh] {
        assert_eq!(double_returns(editor, &user), "Vec2f");
        let diagnostics = editor.diagnostics(&user);
        let codes: Vec<&Value> = diagnostics.iter().map(|item| &item["code"]).collect();
        assert_eq!(codes, [&json!(2322)], "{diagnostics:?}");
    }
}

#[test]
fn two_directives_on_a_line_apply_like_the_stock_servers() {
    let (expect, ignore) = ("/* @ts-expect-error */", "/* @ts-ignore */");
    for (directives, operator, operand) in [
        (format!("{expect} {ignore}"), "a +", " a;"),
        (format!("{ignore} {expect}"), "a +", " a;"),
        (format!("{expect} {ignore}"), "a +=", " \"x\";"),
        (format!("{ignore} {expect}"), "a +=", " \"x\";"),
    ] {
        let text = format!("'use tsover';\nlet a = 1;\n{directives}\n{operator}");
        let end = operator.len() as u32;
        typed_and_afresh(
            "unsaved-two.ts",
            &text,
            (3, end),
            &format!("\n{operand}"),
            |pair| {
                same_diagnostics(pair);
            },
        );
    }
}

#[test]
fn an_access_typed_right_after_a_rewrite_is_read_as_the_text_says() {
    for (text, typed) in [
        ("'use tsover';\nlet o = { x: 1 };\no.x += 1", "["),
        ("'use tsover';\nlet o = { x: 1 };\no.x += 1", "?."),
        ("'use tsover';\nlet a = 1, b = 2;\na + b", ",f("),
    ] {
        let end = text.lines().last().unwrap().len() as u32;
        typed_and_afresh("unsaved-access.ts", text, (2, end), typed, |pair| {
            same_diagnostics(pair);
        });
    }
}

/// Where each diagnostic of a report starts and ends, with its code.
fn placed_codes(report: &Value) -> Vec<(u64, u64, u64, u64, i64)> {
    report["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let (start, end) = (&item["range"]["start"], &item["range"]["end"]);
            (
                start["line"].as_u64().unwrap(),
                start["character"].as_u64().unwrap(),
                end["line"].as_u64().unwrap(),
                end["character"].as_u64().unwrap(),
                item["code"].as_i64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn names_only_tsover_declares_reached_indirectly_are_reported_like_the_stock_compiler() {
    // What the stock compiler gives, without tsover's globals in its lib.
    let indirect = "\nexport const q=g.__tsover_add;\nexport type A=typeof globalThis.__tsover_add;\nexport const k=globalThis[`__tsover_add`];";
    typed_and_afresh(
        "unsaved-indirect.ts",
        "'use tsover';\nconst g=globalThis;",
        (1, 19),
        indirect,
        |pair| {
            let report = pair.tsover.request(
                "textDocument/diagnostic",
                json!({ "textDocument": text_document(&pair.path) }),
            );
            assert_eq!(
                placed_codes(&report),
                [
                    (2, 17, 2, 29, 7017),
                    (3, 32, 3, 44, 7017),
                    (4, 15, 4, 41, 7053)
                ],
                "{report}"
            );
            let hover = pair.tsover.request("textDocument/hover", pair.at(2, 13));
            assert!(hover.to_string().contains("const q: any"), "{hover}");
        },
    );
    // Before the file parses again.
    typed_and_afresh(
        "unsaved-incomplete.ts",
        "'use tsover';\nexport const q=__tsover_add;",
        (1, 28),
        "\nconst b =",
        |pair| {
            let report = pair.tsover.request(
                "textDocument/diagnostic",
                json!({ "textDocument": text_document(&pair.path) }),
            );
            assert_eq!(
                placed_codes(&report),
                [(2, 9, 2, 9, 1109), (1, 15, 1, 27, 2304)],
                "{report}"
            );
        },
    );
}

#[test]
fn a_shorthand_property_named_like_a_helper_is_one_property() {
    typed_and_afresh(
        "unsaved-shorthand.ts",
        "'use tsover';\nconst o = {__tsover_add};",
        (1, 25),
        "\no.__tsover_add;",
        |pair| {
            let report = pair.tsover.request(
                "textDocument/diagnostic",
                json!({ "textDocument": text_document(&pair.path) }),
            );
            assert_eq!(placed_codes(&report), [(1, 11, 1, 23, 18004)], "{report}");
            let hover = pair.tsover.request("textDocument/hover", pair.at(2, 2));
            assert!(
                hover.to_string().contains("(property) __tsover_add: any"),
                "{hover}"
            );
            let mut references = pair.at(2, 2);
            references["context"] = json!({ "includeDeclaration": true });
            let found = pair.tsover.request("textDocument/references", references);
            assert_eq!(found.as_array().map(Vec::len), Some(2), "{found}");
            let mut rename = pair.at(2, 2);
            rename["newName"] = json!("renamed");
            let edits = pair.tsover.request("textDocument/rename", rename);
            let texts: Vec<&str> = edits["changes"]
                .as_object()
                .and_then(|changes| changes.values().next())
                .and_then(Value::as_array)
                .map(|edits| {
                    edits
                        .iter()
                        .filter_map(|edit| edit["newText"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            assert_eq!(texts, ["renamed: __tsover_add", "renamed"], "{edits}");
        },
    );
}
