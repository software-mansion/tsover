//! `tsover tsc --api`, driven by the official client of the `typescript`
//! package (installed as `typescript-native`) from Node, over both protocols.
//!
//! The scenarios live in `tests/fixtures/api-client/client.mjs`; each prints
//! what the client saw as JSON.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde_json::{json, Value};

use common::{fixture, lines, scratch, tsc, Editor, BINARY};

const MODES: [&str; 2] = ["sync", "async"];

/// tsover under the name `tsc`, which is how API clients start a server.
fn server() -> &'static Path {
    static SERVER: OnceLock<PathBuf> = OnceLock::new();
    SERVER.get_or_init(|| {
        let directory = scratch("api-bin");
        let name = if cfg!(windows) { "tsc.exe" } else { "tsc" };
        let path = directory.join(name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(BINARY, &path).unwrap();
        #[cfg(not(unix))]
        fs::copy(BINARY, &path).unwrap();
        path
    })
}

/// The stock compiler with its own libs, which the overlay tsover runs the
/// compiler from names on its marker's second line. The overlay's libs declare
/// tsover's helpers; a project without operators must not see them.
fn stock() -> &'static Path {
    static STOCK: OnceLock<PathBuf> = OnceLock::new();
    STOCK.get_or_init(|| {
        let overlay = Editor::stock_compiler();
        let marker = overlay.with_file_name(".tsover-overlay");
        let marker = fs::read_to_string(&marker).expect("the overlay has a marker");
        let compiler = PathBuf::from(
            marker
                .lines()
                .nth(1)
                .expect("the marker names the compiler"),
        );
        assert!(compiler.is_file(), "{}", compiler.display());
        compiler
    })
}

fn client_with(mode: &str, exe: &Path, scenario: &str, project: &Path, options: Value) -> Value {
    let script = fixture("api-client").join("client.mjs");
    let output = Command::new("node")
        .arg(&script)
        .arg(mode)
        .arg(exe)
        .arg(scenario)
        .arg(project)
        .arg(options.to_string())
        .output()
        .expect("node runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{scenario} ({mode}) failed:\n{stderr}"
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{scenario} ({mode}) printed no JSON ({error}):\n{}\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn client(mode: &str, scenario: &str, project: &str, options: Value) -> Value {
    client_with(mode, server(), scenario, &fixture(project), options)
}

/// One of the small cases of `tests/fixtures/api-client/cases.mjs`, in a
/// scratch directory of its own.
fn case_with(mode: &str, exe: &Path, name: &str) -> Value {
    case_in(mode, exe, name, &[])
}

/// [`case_with`], with environment variables for the client and the server.
fn case_in(mode: &str, exe: &Path, name: &str, env: &[(&str, &Path)]) -> Value {
    let which = if exe == stock() { "stock" } else { "tsover" };
    let directory = scratch(&format!("api-case-{name}-{mode}-{which}"));
    let script = fixture("api-client").join("cases.mjs");
    let output = Command::new("node")
        .arg(&script)
        .arg(mode)
        .arg(exe)
        .arg(name)
        .arg(&directory)
        .envs(env.iter().copied())
        .output()
        .expect("node runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{name} ({mode}, {which}) failed:\n{stderr}"
    );
    // An answer that names the directory names it the same for both servers.
    let stdout = String::from_utf8_lossy(&output.stdout).replace(
        &format!("api-case-{name}-{mode}-{which}"),
        &format!("api-case-{name}-{mode}"),
    );
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("{name} ({mode}, {which}) printed no JSON ({error}):\n{stdout}\n{stderr}")
    })
}

fn case(mode: &str, name: &str) -> Value {
    case_with(mode, server(), name)
}

/// The type of `sum` in the cases' `a.ts` and the project's diagnostic codes,
/// with the operator working.
fn overloaded() -> Value {
    json!(["V", []])
}

/// `file(line,col): category TScode: message`, as `tsover tsc` prints it.
fn command_line(project: &str) -> Vec<String> {
    let output = tsc(project, &[]);
    lines(&output)
        .into_iter()
        .filter(|line| !line.starts_with(' '))
        .map(str::to_string)
        .collect()
}

/// The same lines, from diagnostics the API returned.
fn as_command_line(diagnostics: &Value) -> Vec<String> {
    diagnostics
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| {
            let category = match diagnostic["category"].as_i64() {
                Some(0) => "warning",
                Some(1) => "error",
                Some(2) => "suggestion",
                _ => "message",
            };
            format!(
                "{}({},{}): {category} TS{}: {}",
                diagnostic["file"].as_str().unwrap(),
                diagnostic["line"].as_u64().unwrap() + 1,
                diagnostic["character"].as_u64().unwrap() + 1,
                diagnostic["code"],
                diagnostic["text"].as_str().unwrap()
            )
        })
        .collect()
}

fn codes(diagnostics: &Value) -> Vec<(u64, i64)> {
    diagnostics
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| {
            (
                diagnostic["line"].as_u64().unwrap_or(0) + 1,
                diagnostic["code"].as_i64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn diagnostics_match_the_command_line() {
    for project in ["errors", "generic-errors", "out-of-scope", "disabled"] {
        let expected = command_line(project);
        assert!(!expected.is_empty(), "{project} has diagnostics");
        for mode in MODES {
            let diagnostics = client(mode, "diagnostics", project, json!({}));
            assert_eq!(
                as_command_line(&diagnostics),
                expected,
                "{project} over the {mode} API"
            );
        }
    }
}

#[test]
fn diagnostics_carry_positions_and_lines_of_the_users_text() {
    let source = fs::read_to_string(fixture("errors").join("errors.ts")).unwrap();
    for mode in MODES {
        let diagnostics = client(mode, "diagnostics", "errors", json!({}));
        let first = &diagnostics[0];
        let (pos, end) = (
            first["pos"].as_u64().unwrap() as usize,
            first["end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&source[pos..end], "a + b");
        assert_eq!(
            first["sourceLines"],
            json!([{ "line": 4, "text": "  return a + b;\n" }])
        );
        for diagnostic in diagnostics.as_array().unwrap() {
            let text = diagnostic["text"].as_str().unwrap();
            assert!(!text.contains("__tsover"), "{text}");
        }
    }
}

#[test]
fn type_queries_see_overloaded_operators() {
    let options = json!({
        "file": "vectors.ts",
        "expressions": ["new Vec2f(1, 2) + new Vec2f(3, 4)", "new Vec2f(2, 3) ** 2"],
        "positions": ["result = value", "vec * 2"],
        "references": "vec * 2",
        "operatorToken": true,
    });
    let stock = client_with(
        "sync",
        stock(),
        "types",
        &fixture("operators"),
        options.clone(),
    );
    for mode in MODES {
        let types = client(mode, "types", "operators", options.clone());
        // Node handles of the user's tree resolve against the rewrite...
        assert_eq!(
            types["binary"],
            json!([
                { "expression": "new Vec2f(1, 2) + new Vec2f(3, 4)", "type": "Vec2f", "left": "Vec2f" },
                { "expression": "new Vec2f(2, 3) ** 2", "type": "Vec2f", "left": "Vec2f" },
            ]),
            "{mode}"
        );
        // ...and so do positions, including a variable initialised from one.
        assert_eq!(
            types["positions"]["result = value"],
            json!({
                "type": "number | Vec2f",
                "symbol": "result",
                "symbolType": "number | Vec2f",
                "declarations": [{ "kind": 261, "text": "result = value * 2" }],
            }),
            "{mode}"
        );
        // Declarations and references come back as nodes of the user's tree,
        // without the copies of operands the rewrite makes.
        assert_eq!(
            types["positions"]["vec * 2"], stock["positions"]["vec * 2"],
            "{mode}"
        );
        assert_eq!(types["references"], stock["references"], "{mode}");
        // The operator token the rewrite replaced answers like any token.
        assert_eq!(types["operatorToken"], json!({ "type": "any" }), "{mode}");
        assert_eq!(types["operatorToken"], stock["operatorToken"], "{mode}");
    }
    // The stock compiler does not know about the overloads.
    assert_eq!(stock["binary"][0]["type"], "any");
    assert_eq!(stock["positions"]["result = value"]["type"], "number");
}

#[test]
fn batched_requests_are_translated_like_single_ones() {
    // The async client sends requests that are in flight together as one
    // batchRequests message; the sync client sends them one by one.
    let options =
        json!({ "file": "vectors.ts", "positions": ["result = value", "vec * 2", "result = vec"] });
    let batched = client("async", "concurrent", "operators", options.clone());
    let single = client("sync", "concurrent", "operators", options);
    assert_eq!(batched["parallel"], batched["sequential"]);
    assert_eq!(
        batched["parallel"],
        json!(["number | Vec2f", "Vec2f", "Vec2f | Vec3f"])
    );
    assert_eq!(batched, single);

    let errors = client(
        "async",
        "concurrent",
        "errors",
        json!({ "file": "errors.ts", "positions": ["a + b;"] }),
    );
    let expected = command_line("errors");
    assert_eq!(as_command_line(&errors["diagnostics"]), expected);
}

#[test]
fn emit_writes_the_users_javascript_and_overloaded_declarations() {
    for mode in MODES {
        let out = scratch(&format!("api-emit-{mode}"));
        let emitted = client(
            mode,
            "emit",
            "emit",
            json!({ "outDir": out, "compilerOptions": { "noEmitOnError": true } }),
        );
        let files = &emitted["toString"]["files"];
        assert_eq!(emitted["toString"]["emitSkipped"], false);
        assert_eq!(emitted["toString"]["diagnostics"], json!([]));
        let javascript = files["out/emit/main.js"].as_str().unwrap();
        assert!(
            javascript.contains("return a * (1 - t) + b * t;"),
            "{javascript}"
        );
        assert!(!javascript.contains("__tsover"), "{javascript}");
        let declarations = files["out/emit/main.d.ts"].as_str().unwrap();
        assert!(
            declarations
                .contains("export declare function lerp(a: Vec2f, b: Vec2f, t: number): Vec2f;"),
            "{declarations}"
        );
        assert!(
            declarations.contains("export declare const result: Vec2f;"),
            "{declarations}"
        );

        // Written to disk, despite the errors the plain program would report
        // under noEmitOnError.
        assert_eq!(emitted["written"]["emitSkipped"], false, "{mode}");
        assert_eq!(
            fs::read_to_string(out.join("emit").join("main.js")).unwrap(),
            javascript
        );
        assert_eq!(
            fs::read_to_string(out.join("emit").join("main.d.ts")).unwrap(),
            declarations
        );
    }
}

#[test]
fn no_emit_on_error_follows_the_checked_program() {
    let expected = command_line("errors");
    for mode in MODES {
        let out = scratch(&format!("api-no-emit-{mode}"));
        let emitted = client(
            mode,
            "emit",
            "errors",
            json!({
                "outDir": out,
                "compilerOptions": { "noEmit": false, "noEmitOnError": true, "rootDir": ".." },
            }),
        );
        assert_eq!(emitted["written"]["emitSkipped"], true, "{mode}");
        assert_eq!(emitted["layered"]["emitSkipped"], true, "{mode}");
        assert_eq!(emitted["layered"]["files"], json!({}), "{mode}");
        let diagnostics = &emitted["written"]["diagnostics"];
        let got: Vec<String> = as_command_line(diagnostics)
            .into_iter()
            .map(|line| line.replacen("errors/errors.ts", "errors.ts", 1))
            .collect();
        assert_eq!(got, expected, "{mode}");
        assert!(
            fs::read_dir(&out).unwrap().next().is_none(),
            "nothing written"
        );
    }
}

const SUPPLIED: &str = r"import { Vec2f } from '../shared/vec';
export function f(a: Vec2f) {
  'use tsover';
  const sum = a + a;
  return sum + 1;
}
";

#[test]
fn files_the_client_supplies_are_rewritten() {
    for mode in MODES {
        // A file system layer with a file that is not on disk.
        let overlay = client(
            mode,
            "overlay",
            "operators",
            json!({ "file": "supplied.ts", "text": SUPPLIED, "position": "sum = " }),
        );
        assert_eq!(overlay["text"], true, "{mode}");
        assert_eq!(overlay["type"], "Vec2f", "{mode}");
        assert_eq!(codes(&overlay["diagnostics"]), [(5, 2365)], "{mode}");
        assert_eq!(
            overlay["diagnostics"][0]["text"],
            "Operator '+' cannot be applied to types 'Vec2f' and 'number'."
        );

        // The client's readFile callback, replacing a file on disk.
        let callbacks = client(
            mode,
            "callbacks",
            "errors",
            json!({ "file": "errors.ts", "text": SUPPLIED, "position": "sum = " }),
        );
        assert_eq!(callbacks["type"], "Vec2f", "{mode}");
        assert_eq!(codes(&callbacks["diagnostics"]), [(5, 2365)], "{mode}");
    }
}

#[test]
fn positions_count_utf16_units_of_the_users_text() {
    // A file with operators supplied as a layer, after a byte order mark,
    // characters outside ASCII and the BMP, and CRLF. Positions on the wire
    // are UTF-16 offsets of the text the server holds, which keeps the byte
    // order mark; the client's `text` does not. tsover counts like stock.
    for mode in MODES {
        let stock = case_with(mode, stock(), "positions");
        let tsover = case(mode, "positions");
        for field in ["text", "statements", "slices"] {
            assert_eq!(tsover[field], stock[field], "{mode}: {field}");
        }
        for (ours, theirs) in tsover["singles"]
            .as_array()
            .unwrap()
            .iter()
            .zip(stock["singles"].as_array().unwrap())
        {
            assert_eq!(ours[0], theirs[0], "{mode}");
            assert_eq!(ours[1], theirs[1], "{mode}");
        }
        // `a + a` has a type, and the error moves to `sum + 1`, one unit
        // past where the client's text has it, like stock's error on `a + a`.
        assert_eq!(tsover["singles"][0][2], "V", "{mode}");
        let at = |value: &Value| value.as_u64().unwrap();
        assert_eq!(
            at(&stock["diagnostics"][0][1]),
            at(&stock["singles"][0][0]) + 1,
            "{mode}"
        );
        assert_eq!(
            tsover["diagnostics"],
            json!([[
                2365,
                at(&tsover["singles"][2][0]) + 1,
                at(&tsover["singles"][2][0]) + 8
            ]]),
            "{mode}"
        );
    }
}

#[test]
fn byte_order_marks_are_counted_like_the_stock_server() {
    // From disk the compiler drops the mark; from a layer or a callback the
    // server keeps it in its text.
    for mode in MODES {
        for kind in ["bom-disk", "bom-layer", "bom-callback"] {
            let stock = case_with(mode, stock(), kind);
            let tsover = case(mode, kind);
            for field in ["text", "position", "symbol", "declaration", "binary"] {
                assert_eq!(tsover[field], stock[field], "{kind} ({mode}): {field}");
            }
            assert_eq!(stock["type"], "any", "{kind} ({mode})");
            assert_eq!(tsover["type"], "V", "{kind} ({mode})");
            assert_eq!(tsover["diagnostics"], json!([]), "{kind} ({mode})");
        }
    }
}

#[test]
fn resending_unchanged_text_keeps_the_rewrite() {
    for mode in MODES {
        assert_eq!(
            case(mode, "repeat"),
            json!({ "before": overloaded(), "after": overloaded(), "node": "V" }),
            "{mode}"
        );
    }
}

#[test]
fn no_emit_on_error_gates_every_kind_of_emit() {
    // The plain program has no error; the checked one does.
    for mode in MODES {
        assert_eq!(case_with(mode, stock(), "gate")["emitSkipped"], false);
        assert_eq!(
            case(mode, "gate"),
            json!({
                "emitSkipped": true,
                "codes": [2322],
                "all": [],
                "javascript": [],
                "written": true,
                "onDisk": false,
            }),
            "{mode}"
        );
    }
}

#[test]
fn updates_can_open_projects() {
    for mode in MODES {
        assert_eq!(
            case(mode, "open"),
            json!([overloaded(), overloaded()]),
            "{mode}"
        );
    }
}

#[test]
fn other_spellings_of_a_file_name_replace_it() {
    for mode in MODES {
        let tsover = case(mode, "alias");
        assert_eq!(tsover, case_with(mode, stock(), "alias"), "{mode}");
        // The edit (`a + 1`) is what the project sees.
        assert_eq!(
            tsover,
            json!({ "projects": 1, "sum": ["any", [2365]] }),
            "{mode}"
        );
    }
}

#[test]
fn full_file_systems_keep_the_bundled_libraries() {
    for mode in MODES {
        let tsover = case(mode, "full");
        // On Windows the stock server does not find the libraries its own
        // client mounts and reports every global type missing. tsover runs
        // that server with its own libraries, so it answers the same there.
        let stock = case_with(mode, stock(), "full");
        assert_eq!(tsover, stock, "{mode}");
        if cfg!(not(windows)) {
            assert_eq!(tsover["global"], json!([]), "{mode}");
            assert_eq!(tsover["semantic"], json!([]), "{mode}");
        }
    }
}

#[test]
fn change_notifications_stay_in_their_snapshot() {
    for mode in MODES {
        assert_eq!(
            case(mode, "branch"),
            json!({ "text": true, "sum": overloaded() }),
            "{mode}"
        );
    }
}

#[test]
fn shared_files_keep_each_projects_version() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "shared");
        let tsover = case(mode, "shared");
        assert_eq!(
            tsover,
            json!({ "dirty": true, "text": true, "sum": overloaded(), "clean": [false, true] }),
            "{mode}"
        );
        for field in ["dirty", "text", "clean"] {
            assert_eq!(tsover[field], stock[field], "{mode}: {field}");
        }
    }
}

#[test]
fn emit_writes_through_the_clients_file_system() {
    for mode in MODES {
        assert_eq!(
            case(mode, "write-noop"),
            json!({ "emitSkipped": false, "writes": [], "onDisk": false }),
            "{mode}"
        );
        // The JavaScript is the user's: no helper calls.
        assert_eq!(
            case(mode, "write-callback"),
            json!({
                "emitSkipped": false,
                "writes": [["a.d.ts", false], ["a.js", false]],
                "onDisk": false,
            }),
            "{mode}"
        );
    }
}

#[test]
fn emit_keeps_to_the_outputs_the_options_select() {
    for mode in MODES {
        assert_eq!(case(mode, "declarations-only"), json!(["a.d.ts"]), "{mode}");
        let stock = case_with(mode, stock(), "json-false");
        assert_eq!(stock, json!(["a.js", "data.json"]), "{mode}");
        assert_eq!(case(mode, "json-false"), stock, "{mode}");
        assert_eq!(case(mode, "json-true"), stock, "{mode}");
    }
}

#[test]
fn symbolic_links_in_layers_are_rewritten() {
    for mode in MODES {
        assert_eq!(
            case(mode, "symlink"),
            json!({ "text": true, "sum": overloaded() }),
            "{mode}"
        );
    }
}

#[test]
fn related_information_and_declaration_maps_point_into_the_users_text() {
    for mode in MODES {
        for name in ["related", "declaration-map"] {
            assert_eq!(
                case(mode, name),
                case_with(mode, stock(), name),
                "{name} ({mode})"
            );
        }
    }
}

#[test]
fn strings_that_look_like_node_handles_are_left_alone() {
    for mode in MODES {
        assert_eq!(case(mode, "literal"), json!([true, true]), "{mode}");
    }
}

#[test]
fn helpers_stay_out_of_lists_of_names() {
    for mode in MODES {
        for name in ["helpers-plain", "helpers-paired"] {
            let tsover = case(mode, name);
            for field in ["completions", "probe", "scope"] {
                assert_eq!(tsover[field], true, "{name} ({mode}): {field}");
            }
            assert_eq!(tsover["helperCompletions"], json!([]), "{name} ({mode})");
            assert_eq!(tsover["helperScope"], json!([]), "{name} ({mode})");
        }
    }
}

#[test]
fn raw_async_traffic_is_answered_like_the_stock_server() {
    // Ids in tsover's own namespace, page limits on batches that start with
    // a cold request for a rewritten file, and stdin closing on a request.
    let stock = case_with("async", stock(), "transport");
    let tsover = case("async", "transport");
    assert_eq!(tsover, stock);
    assert_eq!(
        stock["ids"],
        json!([
            [42, "error"],
            ["tsover:999", "error"],
            ["tsover:client", "result"],
            ["tsover:page:1", "result"],
        ])
    );
    let diagnostics = || json!(["getSemanticDiagnostics"]);
    assert_eq!(
        stock["pages"]["5"]["pages"],
        json!([
            ["getSourceFile"],
            diagnostics(),
            diagnostics(),
            diagnostics(),
            diagnostics()
        ])
    );
    for method in [
        "initialize",
        "getDefaultFormatCodeSettings",
        "createSnapshot",
    ] {
        assert_eq!(stock["closing"][method], json!([[7, "result"]]), "{method}");
    }
}

/// Cases whose answers are the stock server's, on both protocols.
fn same_as_stock(name: &str, modes: &[&str]) -> Value {
    let mut last = Value::Null;
    for mode in modes {
        let tsover = case(mode, name);
        assert_eq!(tsover, case_with(mode, stock(), name), "{name} ({mode})");
        last = tsover;
    }
    last
}

#[test]
fn partial_emit_keeps_the_users_javascript() {
    let seen = same_as_stock("partial-emit", &MODES);
    // Declarations are skipped (TS9010), JavaScript is not.
    assert_eq!(seen["codes"], json!([9010]));
    assert_eq!(
        seen["written"],
        json!([["a.js", false], ["a.js.map", false]])
    );
}

#[test]
fn projects_that_parse_a_file_differently_get_their_own_trees() {
    let seen = same_as_stock("parse-options", &MODES);
    assert_eq!(seen["types"], json!(["number", "number"]));
}

#[test]
fn file_uris_with_queries_fragments_and_any_case_scheme_are_translated() {
    let seen = same_as_stock("uris", &MODES);
    assert_eq!(seen[1], json!(["query", true, "after"]));
}

#[test]
fn failed_writes_are_reported_and_the_rest_written() {
    // A callback that throws ends the synchronous client, on both servers.
    let seen = same_as_stock("write-errors", &["async"]);
    assert_eq!(seen["result"]["diagnostics"][0]["code"], json!(5033));
    assert_eq!(seen["written"], json!(["a.js.map", "a.js", "a.d.ts"]));
    let seen = same_as_stock("write-errors-disk", &MODES);
    assert_eq!(seen["codes"], json!([5033, 5033]));
}

#[test]
fn positions_between_operands_answer_like_the_stock_server() {
    let seen = same_as_stock("between", &MODES);
    assert!(!seen.to_string().contains("Add<"), "{seen}");
}

#[test]
fn utf16_files_keep_their_overloads() {
    for mode in MODES {
        assert_eq!(
            case(mode, "encodings"),
            json!({ "utf16le": overloaded(), "utf16be": overloaded(), "utf8bom": overloaded() }),
            "{mode}"
        );
    }
}

#[test]
fn operator_tokens_in_node_lists_answer_like_any_token() {
    let seen = same_as_stock("token-list", &MODES);
    assert_eq!(seen["types"], json!(["number", "any", "2"]));
}

#[test]
fn a_cold_lookup_pairs_only_the_files_it_needs() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "cold-lookup");
        let tsover = case(mode, "cold-lookup");
        // As many requests with 30 rewritten files as with 2, and at most
        // the two trees of the file the answer names on top of the stock
        // server's.
        assert_eq!(tsover["2"], tsover["30"], "{mode}: {tsover}");
        let extra = tsover["30"].as_i64().unwrap() - stock["30"].as_i64().unwrap();
        assert!(extra <= 2, "{mode}: {tsover} against {stock}");
    }
}

#[test]
fn helpers_are_hidden_by_their_exact_names() {
    let seen = same_as_stock("helpers-user", &MODES);
    assert_eq!(
        seen,
        json!({ "completions": ["__tsoverUser"], "scope": ["__tsoverUser"] })
    );
    let seen = same_as_stock("helpers-global", &MODES);
    assert_eq!(seen["exports"], json!([]));
}

#[test]
fn no_answer_names_a_helper_the_program_does_not() {
    for mode in MODES {
        assert_eq!(case(mode, "helpers-walk"), json!([]), "{mode}");
    }
}

#[test]
fn file_names_fold_case_like_the_stock_server() {
    assert_eq!(same_as_stock("case-folding", &MODES), json!(true));
}

#[test]
fn libraries_are_where_the_stock_server_keeps_them() {
    let seen = same_as_stock("lib-paths", &MODES);
    assert_eq!(seen["found"], json!(true));
}

#[test]
fn the_client_sees_the_stock_lib_es5() {
    let seen = same_as_stock("stock-lib", &MODES);
    // Its name and text, and its tree ends where the stock text does.
    assert_eq!(
        (&seen["tree"][0], &seen["tree"][1]),
        (&json!(true), &json!(true))
    );
    // Past its end, the answers of a position past the end of a file.
    assert_eq!(seen["past"][2], json!(["any", null]));
    // No reference past the stock text.
    assert_eq!(seen["references"][1], json!(0));
    // File URIs, plain and escaped, a path in a string literal of the
    // user's and in the JavaScript, the `readFile` callback, and the file
    // listed as a root.
    assert_eq!(seen["byUri"], json!([[true, true], [true, true]]));
    assert_eq!(seen["literal"], json!([true, true]));
    assert_eq!(seen["read"], json!([true]));
    assert_eq!(seen["root"], json!([true, true]));
}

#[test]
fn the_stock_lib_es5_listed_as_a_root_is_one_file() {
    let seen = same_as_stock("lib-root", &MODES);
    // One file, and a valid project emits; its operators stay overloaded
    // with no other library.
    assert_eq!(seen["beside"], json!([1, false, 1, [], [], "number"]));
    assert_eq!(seen["alone"], json!([1, false, 1, [], [], "number"]));
}

#[test]
fn a_lib_es5_the_client_supplies_leaves_the_helpers_in_place() {
    assert_eq!(
        same_as_stock("client-lib", &MODES),
        json!([1, "number", [], []])
    );
}

#[test]
fn libraries_are_what_the_read_callback_answers() {
    let seen = same_as_stock("lib-callback", &MODES);
    for label in ["crlf", "appended", "shorter"] {
        assert_eq!(seen[label][0], json!(true), "{label}");
    }
    assert_eq!(seen["appended"][3], json!("FromTheHost"));
}

#[test]
fn names_only_newer_libraries_declare_stay_unknown() {
    let seen = same_as_stock("es5-names", &MODES);
    assert_eq!(seen[1][0][0][0], json!(2304));
}

#[test]
fn helper_names_the_user_writes_are_unknown() {
    let seen = same_as_stock("written-helpers", &MODES);
    assert_eq!(seen["types"], json!(["any", "any", "any", "any", "42"]));
    // A slot for each item asked about.
    assert_eq!(seen["symbols"], json!([null, null, null, null, "after"]));
    assert_eq!(seen["symbolsAt"], json!([null, null, null, "after"]));
    assert_eq!(seen["all"], json!([[7017, 42], [2304, 73], [2304, 104]]));
}

/// The client's file system callbacks are asked nothing about tsover's own
/// files, and a request that names the helper file is answered as for any
/// file not in the program.
#[test]
fn the_helper_file_is_out_of_the_clients_reach() {
    let cache = scratch("api-helper-cache");
    let env = [("TSOVER_CACHE_DIR", cache.as_path())];
    for mode in MODES {
        let tsover = case_in(mode, server(), "helper-path", &env);
        assert_eq!(
            tsover,
            case_in(mode, stock(), "helper-path", &env),
            "{mode}"
        );
        let direct = tsover["direct"].as_array().unwrap();
        assert!(!direct.is_empty(), "{tsover}");
        assert!(direct.iter().all(|seen| seen[0].is_null()), "{tsover}");
    }
}

/// A project that does not follow references (`noResolve`) still has the
/// helpers, and its config and roots are the user's.
#[test]
fn projects_that_do_not_resolve_references_keep_the_operators() {
    let seen = same_as_stock("no-resolve", &MODES);
    let gated = &seen["gated"];
    assert_eq!(gated["type"], json!("number"));
    assert_eq!(gated["semantic"], json!([]));
    assert_eq!(gated["emit"][0], json!(false));
    assert_eq!(gated["roots"], json!(["a.ts", "b.ts"]));
    assert_eq!(
        seen["options"]["program"],
        json!([[5069, "tsconfig.json", 162]])
    );
}

/// Synthetic programs that do not follow references have the helpers while
/// they have rewrites, and only then.
#[test]
fn synthetic_programs_that_do_not_resolve_references_keep_the_operators() {
    let seen = same_as_stock("no-resolve-programs", &MODES);
    assert_eq!(seen[0], json!(["number", [[7017, 77]]]));
    assert_eq!(seen[1], json!(["number", [[7017, 63]]]));
}

/// A global of the user's named like a helper is typed as the helper, which
/// cannot be helped while the helpers are globals; the conflict is reported
/// at the user's declaration (stock has none), without the helper file.
#[test]
fn globals_named_like_helpers_are_reported() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "helper-collisions");
        let tsover = case(mode, "helper-collisions");
        for (label, at) in [("module", [92, 104]), ("script", [18, 30])] {
            assert_eq!(stock[label]["semantic"], json!([]), "{mode}");
            assert_eq!(
                tsover[label],
                json!({
                    "semantic": [[2403, at[0], at[1], 0]],
                    "emit": [true, [2403]],
                    "helperFile": false,
                }),
                "{mode}"
            );
        }
    }
}

/// Helper names written in any file of a project with rewrites are unknown
/// as without tsover, diagnostics stay inside the files asked about, and
/// noEmitOnError holds back emit for them.
#[test]
fn helper_names_written_beside_a_rewrite_are_unknown() {
    let seen = same_as_stock("written-siblings", &MODES);
    assert_eq!(seen["clean"], json!([]));
    assert_eq!(seen["listed"], json!([]));
    assert_eq!(seen["sibling"].as_array().unwrap().len(), 2, "{seen}");
    assert_eq!(seen["types"], json!(["SymbolConstructor", "any"]));
    assert_eq!(seen["emit"][0], json!(true));
}

#[test]
fn global_members_named_like_helpers_are_not_listed() {
    let seen = same_as_stock("global-members", &MODES);
    assert_eq!(seen, json!([[[], []], [[], []]]));
}

#[test]
fn builds_without_operator_scopes_get_the_stock_orchestrator() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "build-orchestrator");
        assert_eq!(
            stock,
            json!({ "plain": "created", "scoped": "created" }),
            "{mode}"
        );
        let tsover = case(mode, "build-orchestrator");
        assert_eq!(tsover["plain"], stock["plain"], "{mode}");
        // A referenced project with a scope is named, with what to do.
        let error = tsover["scoped"]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("scoped/lib/tsconfig.json"),
            "{mode}: {error}"
        );
        assert!(error.contains("tsc --build"), "{mode}: {error}");
    }
}

/// Whether a build needs tsover is decided on the files the client's
/// `readFile` callback supplies, as the build reads them.
#[test]
fn builds_are_decided_on_the_clients_files() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "build-callback");
        assert_eq!(
            stock,
            json!({ "scoped": "created", "plain": "created", "runtime": "created" }),
            "{mode}"
        );
        let tsover = case(mode, "build-callback");
        assert_eq!(tsover["plain"], json!("created"), "{mode}");
        for label in ["scoped", "runtime"] {
            let error = tsover[label]["error"].as_str().unwrap_or_default();
            assert!(
                error.contains(&format!("{label}/lib/tsconfig.json")),
                "{mode}: {tsover}"
            );
        }
    }
}

#[test]
fn plain_assignments_of_operators_answer_like_the_stock_server() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "assignment-statements");
        let tsover = case(mode, "assignment-statements");
        for label in ["numbers", "used", "js"] {
            assert_eq!(tsover[label], stock[label], "{label} ({mode})");
        }
        // The variable of a narrowed assignment has its base type, as in a
        // compound assignment. (Its value's contextual type: see below.)
        for at in [0, 1, 2, 4] {
            assert_eq!(
                tsover["narrowed"][at], stock["narrowed"][at],
                "{at} ({mode})"
            );
        }
        // The overloaded operator answers as a call the user wrote would.
        assert_eq!(tsover["vectors"], stock["vectorsControl"], "{mode}");
    }
}

#[test]
fn the_value_of_a_narrowed_assignment_has_the_base_type_as_its_context() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "assignment-statements");
        let tsover = case(mode, "assignment-statements");
        assert_eq!(tsover["narrowed"], stock["narrowed"], "{mode}");
    }
}

#[test]
fn operators_inside_compound_targets_keep_their_overloads() {
    for mode in MODES {
        let stock = case_with(mode, stock(), "compound-targets");
        let tsover = case(mode, "compound-targets");
        assert_eq!(tsover["operator"], stock["control"], "{mode}");
        assert_eq!(tsover["control"], stock["control"], "{mode}");
    }
}

#[test]
fn shutdown_with_a_callback_in_flight_ends_the_server() {
    let seen = same_as_stock("eof-callback", &["async"]);
    assert_eq!(seen["callback"], json!("readFile"));
}

#[test]
fn invalid_frames_and_ids_end_the_server_like_the_stock_one() {
    let seen = same_as_stock("frames", &["async"]);
    for label in ["length", "truncated", "id true", "id {}", "id []", "id 3.5"] {
        assert_eq!(seen[label], json!([1, []]), "{label}");
    }
    assert_eq!(seen["escaped"], json!(false));
}

#[test]
fn references_inside_compound_assignments_match_the_stock_server() {
    let options = json!({
        "file": "vectors.ts",
        "expressions": [],
        "positions": ["position += velocity", "body.position +="],
        "references": ["position: Vec2f", "|position += velocity", "body.|position +=", "velocity * dt"],
    });
    let stock = client_with(
        "sync",
        stock(),
        "types",
        &fixture("operators"),
        options.clone(),
    );
    assert_eq!(
        stock["references"]["body.|position +="]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    for mode in MODES {
        assert_eq!(
            client(mode, "types", "operators", options.clone()),
            stock,
            "{mode}"
        );
    }
}

#[test]
fn snapshots_follow_edits_and_keep_their_own_state() {
    for mode in MODES {
        let update = client(
            mode,
            "update",
            "errors",
            json!({
                "file": "errors.ts",
                "replace": ["return a + b;", "return a + a;"],
                "again": ["return a - a;", "return a * 2;"],
            }),
        );
        let all = [
            (5, 2365),
            (10, 2362),
            (10, 2363),
            (15, 2365),
            (21, 2362),
            (29, 2322),
            (36, 2322),
            (37, 2304),
        ];
        assert_eq!(codes(&update["before"]), all, "{mode}");
        assert_eq!(codes(&update["after"]), all[1..], "{mode}");
        assert_eq!(codes(&update["third"]), all[3..], "{mode}");
        assert_eq!(update["afterText"], true, "{mode}");
        assert_eq!(update["sameHandle"], true, "{mode}");
    }
}

#[test]
fn several_projects_share_a_snapshot() {
    let fixtures = fixture("");
    for mode in MODES {
        let result = client_with(
            mode,
            server(),
            "projects",
            &fixtures,
            json!({ "projects": ["errors", "operators", "api-plain"] }),
        );
        let errors: Vec<String> = as_command_line(&result["errors"])
            .into_iter()
            .map(|line| line.replacen("errors/errors.ts", "errors.ts", 1))
            .collect();
        assert_eq!(errors, command_line("errors"), "{mode}");
        assert_eq!(result["operators"], json!([]), "{mode}");
        assert_eq!(
            codes(&result["api-plain"]),
            [(14, 2322), (15, 2304)],
            "{mode}"
        );
        assert_eq!(result["type"], "number | Vec2f", "{mode}");
        assert_eq!(result["distinct"], true, "{mode}");
    }
}

#[test]
fn projects_without_scopes_are_indistinguishable_from_the_stock_server() {
    for mode in MODES {
        let stock = client_with(mode, stock(), "dump", &fixture("api-plain"), json!({}));
        let tsover = client(mode, "dump", "api-plain", json!({}));
        assert!(!stock["diagnostics"].as_array().unwrap().is_empty());
        assert_eq!(tsover, stock, "{mode}");
    }
}

#[cfg(unix)]
#[test]
fn the_async_api_works_over_a_private_socket() {
    // Socket paths are short-lived and limited in length, so not in target/.
    let directory = std::env::temp_dir().join(format!("tsover-api-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    let mut server = Command::new(server())
        .args(["--api", "--async", "--pipe"])
        .arg(&directory)
        .arg("--cwd")
        .arg(fixture("operators"))
        .spawn()
        .unwrap();
    let types = client(
        "async",
        "types",
        "operators",
        json!({
            "pipe": directory.join("socket"),
            "file": "vectors.ts",
            "expressions": [],
            "positions": ["result = value"],
        }),
    );
    assert_eq!(
        types["positions"]["result = value"]["type"],
        "number | Vec2f"
    );
    assert!(server.wait().unwrap().success());
    assert!(!directory.exists(), "the socket directory is cleaned up");
}

/// Run with `cargo test --release --test api -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn overhead() {
    for mode in MODES {
        for (project, file, rounds) in [
            ("api-plain", "main.ts", 100),
            ("operators", "vectors.ts", 10),
        ] {
            let options = json!({ "file": file, "rounds": rounds });
            let mut stock_times = Vec::new();
            let mut tsover_times = Vec::new();
            let mut requests = 0.0;
            for _ in 0..5 {
                stock_times.push(
                    client_with(mode, stock(), "timing", &fixture(project), options.clone())
                        ["milliseconds"]
                        .as_f64()
                        .unwrap(),
                );
                let timing = client(mode, "timing", project, options.clone());
                requests = timing["requests"].as_f64().unwrap();
                tsover_times.push(timing["milliseconds"].as_f64().unwrap());
            }
            let median = |times: &mut Vec<f64>| {
                times.sort_by(f64::total_cmp);
                times[times.len() / 2]
            };
            let (stock_ms, tsover_ms) = (median(&mut stock_times), median(&mut tsover_times));
            println!(
                "{mode} {project}: stock {stock_ms:.1} ms, tsover {tsover_ms:.1} ms, \
                 {requests} requests, {:.1} µs more per request",
                (tsover_ms - stock_ms) * 1000.0 / requests
            );
        }
    }
}

#[test]
fn trees_outlive_the_snapshot_they_came_from() {
    let seen = same_as_stock("release-parent", &MODES);
    assert_eq!(seen["other file"], json!([false, "number"]));
    assert_eq!(seen["dirty"], json!([true, "number"]));
}

#[test]
fn prepared_snapshots_complete_with_symbols() {
    let seen = same_as_stock("prepared-completions", &MODES);
    assert_eq!(seen, json!([[["a", "a"]], [["a", null]]]));
}

/// Inside an operator expression, asking for symbols keeps the names in
/// scope, and each symbol leads to its declaration in the client's tree.
#[test]
fn completions_with_symbols_inside_operators_keep_the_scope() {
    let seen = same_as_stock("symbol-completions", &MODES);
    assert_eq!(seen[1][2], json!("x"));
    assert_eq!(seen[1][4], json!("x = 1"));
    assert_eq!(seen[0][0], seen[1][0]);
}

/// Every position of operator expressions, their operands' ends, the
/// operator, parentheses, space and comments, answers what the stock checker
/// finds there, never the helper the rewrite reads the result from.
#[test]
fn positions_in_operator_expressions_answer_as_stock() {
    let seen = same_as_stock("operator-positions", &MODES);
    let text = seen.to_string();
    assert!(!text.contains("Add<") && !text.contains("Sub<"), "{text}");
}

/// Calls and variables among operands are used once each, as written.
#[test]
fn copied_operands_are_used_once() {
    let seen = same_as_stock("copied-usages", &MODES);
    assert_eq!(seen[0].as_array().unwrap().len(), 4);
    assert!(seen[1]
        .as_array()
        .unwrap()
        .iter()
        .all(|usage| usage[1] == 79));
}

/// The target of a compound assignment has the type it is read with, which
/// narrowing decides.
#[test]
fn compound_targets_are_read_where_narrowed() {
    let seen = same_as_stock("compound-read", &MODES);
    // `x` of `x += 1`: its type, that of its symbol there, and at its end.
    assert_eq!(seen[1], json!([79, 68, "number", "number", "number"]));
}

/// An operator token looks names up where its expression is.
#[test]
fn operator_tokens_have_the_scope_of_their_expression() {
    let seen = same_as_stock("operator-token-scope", &MODES);
    assert_eq!(seen[1], "b");
    assert_eq!(seen[2], json!(["a", "b", "f"]));
}

/// Names of the user's spelled like a helper stay: a parameter in scope and
/// completions, an export among a module's members.
#[test]
fn own_names_like_a_helpers_stay() {
    let seen = same_as_stock("own-helper-names", &MODES);
    assert_eq!(
        seen,
        json!([
            "__tsover_add",
            ["__tsover_add"],
            ["__tsover_add"],
            ["__tsover_add"]
        ])
    );
}

/// An operator expression has the unknown signature, as without tsover,
/// not the helper's.
#[test]
fn operator_expressions_have_no_helper_signature() {
    let seen = same_as_stock("operator-signature", &MODES);
    assert_eq!(seen[0], json!(["(): any", null, 0, "any"]));
}

/// The same where the file has no binary expression of the unknown
/// signature: none at all, or only the assignments the rewrite makes of a
/// plain assignment; and every other binary expression has it too.
#[test]
fn lone_operator_expressions_have_the_unknown_signature() {
    let seen = same_as_stock("lone-operator-signature", &MODES);
    for file in seen.as_array().unwrap() {
        assert_eq!(file[0], json!([true, "(): any", null, 0, "any"]));
        let unknown = file[3].as_array().unwrap();
        assert!(unknown.iter().all(|is| *is == json!(true)), "{file}");
    }
}

/// `globalThis.__tsover_add` names nothing, as without tsover.
#[test]
fn written_helpers_name_nothing() {
    let seen = same_as_stock("written-helper", &MODES);
    assert_eq!(seen[1], Value::Null);
}

/// Operands of an arithmetic operator have no contextual type; the right
/// operand of `||` and `??` in one has the type of the left.
#[test]
fn operands_have_the_stock_contextual_type() {
    same_as_stock("operand-context", &MODES);
}

/// Every node-, symbol-, type-, signature- and position-taking query about
/// every node and position of programs with operators (see
/// `tests/fixtures/api-client/sweep.mjs`) answers as the stock server does,
/// types of overloaded operators aside, and no answer names a helper, a
/// position past the user's text or anything twice.
#[test]
fn the_rewrite_is_invisible_to_every_query() {
    for mode in MODES {
        let directory = scratch(&format!("api-sweep-{mode}"));
        let sweep = || {
            let output = Command::new("node")
                .arg(fixture("api-client").join("sweep.mjs"))
                .arg(mode)
                .arg(stock())
                .arg(server())
                .arg(&directory)
                .output()
                .expect("node runs");
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "sweep ({mode}) failed:\n{stderr}");
            let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!("sweep ({mode}) printed no JSON ({error}):\n{stderr}")
            });
            (report, stderr)
        };
        // The stock server crashes in its own runtime on Windows, a few
        // requests in ("exception dispatched below goroutine stack bottom"):
        // on some CI machines never, on others every time. A sweep it ends
        // compared nothing and is run again; where it ends every one of them
        // on Windows there is nothing of tsover's to judge, and the mode is
        // left out with a note. tsover dying is a failure the first time.
        let mut tries = 0;
        let report = loop {
            let (report, stderr) = sweep();
            let Some(died) = report.get("died") else {
                break Some(report);
            };
            tries += 1;
            let stock_died = died["server"] == "the stock server";
            if stock_died && tries == STOCK_TRIES && cfg!(windows) {
                eprintln!("sweep ({mode}) left out: the stock server died {tries} times");
                break None;
            }
            if !stock_died || tries == STOCK_TRIES {
                panic!("sweep ({mode}): {}", death(died, &stderr));
            }
            eprintln!("sweep ({mode}), try {tries}: {}", death(died, ""));
        };
        let Some(report) = report else {
            continue;
        };
        assert_eq!(report["differences"], json!([]), "{mode}");
        assert_eq!(report["problems"], json!([]), "{mode}");
        assert!(report["expected"].as_u64().unwrap() > 0, "{mode}: {report}");
    }
}

/// How often a sweep is run before a stock server that keeps dying fails it.
const STOCK_TRIES: u32 = 4;

/// What the sweep says when a server died: which, where, and that nothing
/// was compared, so a dying stock server reads as no difference of tsover's.
fn death(died: &Value, stderr: &str) -> String {
    let server = died["server"].as_str().unwrap_or("a server");
    let blame = if server == "the stock server" {
        "The stock server failed on its own; this is no difference tsover makes."
    } else {
        "tsover failed."
    };
    let last: Vec<&str> = died["last"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    format!(
        "{server} died ({}) on program '{}' after {} requests, so the sweep compared nothing. \
         {blame}\nThe last requests:\n  {}\n{stderr}",
        died["detail"].as_str().unwrap_or(""),
        died["program"].as_str().unwrap_or(""),
        died["after"],
        last.join("\n  "),
    )
}
