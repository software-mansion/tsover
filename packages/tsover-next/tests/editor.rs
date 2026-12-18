//! End-to-end tests of the language server proxy against the real server:
//! formatting, edits the server writes, and every other feature the server
//! advertises, compared with what the stock server says where that is the
//! right answer.

mod common;

use std::path::Path;
use std::time::Duration;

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
    let mut editor = Editor::start(&workspace);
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
        let path = workspace.join(name);
        let mut tsover = Editor::start_with(workspace, capabilities.clone());
        let mut stock = Editor::start_program(
            &Editor::stock_compiler(),
            &["--lsp", "--stdio"],
            workspace,
            capabilities,
        );
        let language = if name.ends_with(".tsx") {
            "typescriptreact"
        } else {
            "typescript"
        };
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
        let (tsover, stock) = self.ask(method, params.clone());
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
    let text = fs_text(&workspace.join("main.ts")).replace('\n', "\r\n");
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

/// What `use.ts` thinks `double` returns, from the error about assigning it
/// to a number.
fn double_returns(editor: &mut Editor, path: &Path) -> String {
    let diagnostics = editor.diagnostics(path);
    match diagnostics.as_slice() {
        [] => "number".to_string(),
        [diagnostic] => diagnostic["message"].as_str().unwrap().to_string(),
        _ => panic!("{diagnostics:?}"),
    }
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
    let vec2f = "Type 'Vec2f' is not assignable to type 'number'.";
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

    // Changed on disk while nobody is watching: the next diagnostics pull
    // notices.
    std::fs::write(&library, LIBRARY).unwrap();
    assert_eq!(double_returns(&mut editor, &user), vec2f);

    // Deleted, then created again under a new name.
    let renamed = workspace.join("lib2.ts");
    std::fs::rename(&library, &renamed).unwrap();
    watched(&mut editor, &[(&library, DELETED), (&renamed, CREATED)]);
    assert!(double_returns(&mut editor, &user).contains("Cannot find module './lib'"));
    editor.change(
        &user,
        2,
        json!([{ "range": range((1, 24), (1, 29)), "text": "./lib2" }]),
    );
    assert_eq!(double_returns(&mut editor, &user), vec2f);
}

// --- The protocol itself --------------------------------------------------------

#[test]
fn string_ids_and_cancellation_pass_through() {
    let workspace = fixture("editor");
    let main = workspace.join("main.ts");
    let mut editor = Editor::start(&workspace);
    editor.open(&main);
    // Signature help inside an operator is asked again by the proxy under an
    // id of its own; cancelling still reaches it, and the answer still
    // carries the editor's id.
    for (id, method, position) in [
        ("hover-1", "textDocument/hover", (5, 16)),
        ("signature-1", "textDocument/signatureHelp", (6, 20)),
    ] {
        let id = json!(id);
        editor.send(json!({
            "jsonrpc": "2.0", "id": id, "method": method,
            "params": { "textDocument": text_document(&main), "position": { "line": position.0, "character": position.1 } },
        }));
        editor.notify("$/cancelRequest", json!({ "id": id }));
        let (answer, _) = editor.wait_for(&id, method);
        assert_eq!(answer["id"], id);
        assert!(
            answer.get("result").is_some() || answer["error"]["code"] == -32800,
            "{answer}"
        );
    }
    // And the connection is still in order afterwards.
    assert!(editor.hover(&main, 5, 8).contains("const sum: Vec2f"));
}

// --- Shutting down --------------------------------------------------------------

/// Whether a process is running, as opposed to gone or a zombie.
fn alive(pid: u32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

fn wait_until_gone(pid: u32, within: Duration) -> bool {
    let deadline = std::time::Instant::now() + within;
    while std::time::Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !alive(pid)
}

/// The compiler the proxy started.
fn compiler_of(proxy: u32) -> u32 {
    let output = std::process::Command::new("pgrep")
        .args(["-P", &proxy.to_string()])
        .output()
        .unwrap();
    let children: Vec<u32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    assert_eq!(children.len(), 1, "{children:?}");
    children[0]
}

fn kill(pid: u32) {
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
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
    assert!(answer["result"].is_null(), "{answer}");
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
    use std::io::Write;
    let workspace = fixture("editor");
    let mut proxy = std::process::Command::new(common::BINARY)
        .args(["tsc", "--lsp", "--stdio"])
        .current_dir(&workspace)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut input = proxy.stdin.take().unwrap();
    let initialize = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "processId": null, "rootUri": uri(&workspace), "capabilities": {},
    } })
    .to_string();
    write!(
        input,
        "Content-Length: {}\r\n\r\n{initialize}",
        initialize.len()
    )
    .unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let compiler = compiler_of(proxy.id());
    drop(input);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while proxy.try_wait().unwrap().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the proxy is still running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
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
