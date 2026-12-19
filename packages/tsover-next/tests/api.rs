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

fn stock() -> &'static Path {
    static STOCK: OnceLock<PathBuf> = OnceLock::new();
    STOCK.get_or_init(Editor::stock_compiler)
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
        // Nodes the rewrite does not keep are refused, not guessed.
        let refused = types["operatorToken"]["error"].as_str().unwrap_or_default();
        assert!(
            refused.contains("has no counterpart"),
            "{mode}: {}",
            types["operatorToken"]
        );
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
    // A byte order mark and characters outside ASCII and the BMP before the
    // operators: positions on the wire are UTF-16 offsets of this text.
    let text = format!("\u{feff}// π ≈ 3.14 🙂\n{SUPPLIED}export const wrong: string = 1;\n");
    // The compiler drops the byte order mark; positions start after it.
    let parsed = text.trim_start_matches('\u{feff}');
    let utf16 = |needle: &str| {
        parsed[..parsed.find(needle).unwrap()]
            .encode_utf16()
            .count() as u64
    };
    for mode in MODES {
        let overlay = client(
            mode,
            "overlay",
            "operators",
            json!({ "file": "unicode.ts", "text": text, "position": "sum = " }),
        );
        assert_eq!(overlay["text"], true, "{mode}");
        assert_eq!(overlay["type"], "Vec2f", "{mode}");
        let diagnostic = &overlay["diagnostics"][0];
        assert_eq!(diagnostic["code"], 2365, "{mode}");
        assert_eq!(diagnostic["pos"], utf16("sum + 1"), "{mode}");
        assert_eq!(diagnostic["end"], utf16("sum + 1") + 7, "{mode}");
        assert_eq!(diagnostic["line"], 5, "{mode}");
        assert_eq!(diagnostic["character"], 9, "{mode}");
        // An ordinary diagnostic is placed in the same coordinates.
        let wrong = &overlay["diagnostics"][1];
        assert_eq!(wrong["code"], 2322, "{mode}");
        assert_eq!(wrong["pos"], utf16("wrong"), "{mode}");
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
            for _ in 0..5 {
                stock_times.push(
                    client_with(mode, stock(), "timing", &fixture(project), options.clone())
                        ["milliseconds"]
                        .as_f64()
                        .unwrap(),
                );
                tsover_times.push(
                    client(mode, "timing", project, options.clone())["milliseconds"]
                        .as_f64()
                        .unwrap(),
                );
            }
            let median = |times: &mut Vec<f64>| {
                times.sort_by(f64::total_cmp);
                times[times.len() / 2]
            };
            println!(
                "{mode} {project}: stock {:.1} ms, tsover {:.1} ms",
                median(&mut stock_times),
                median(&mut tsover_times)
            );
        }
    }
}
