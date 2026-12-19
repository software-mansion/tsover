//! End-to-end tests: the built binary, the real TypeScript 7 compiler, and the
//! fixture projects in `tests/fixtures`.
//!
//! They need `pnpm install` (for the native compiler and `tsover-runtime`) and
//! a built `tsover-runtime` (`pnpm --filter tsover-runtime build`).

mod common;

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use common::{fixture, lines, range, scratch, tsc, uri, Editor, BINARY};

#[test]
fn overloads_resolve_like_the_fork() {
    let output = tsc("operators", &[]);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0);
}

#[test]
fn a_program_limited_to_the_es5_library_still_checks() {
    let output = tsc("lib-es5", &[]);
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
            // Where no overload applies, the operator is the builtin one,
            // with the stock checker's diagnostics.
            "errors.ts(10,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            "errors.ts(10,14): error TS2363: The right-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            "errors.ts(15,3): error TS2365: Operator '+=' cannot be applied to types 'Vec2f' and 'number'.",
            "errors.ts(21,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            // `right` is still `T`: the overload's `Vec2f` result is no `T`.
            "errors.ts(29,5): error TS2322: Type 'Vec2f' is not assignable to type 'T'.",
            "  'Vec2f' is assignable to the constraint of type 'T', but 'T' could be instantiated with a different subtype of constraint 'number | Vec2f'.",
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
    // `1 - t` subtracts numbers: the builtin operator stays.
    assert!(
        javascript.contains("return __tsover_add(__tsover_mul(a, (1 - t)), __tsover_mul(b, t));"),
        "{javascript}"
    );
    // 'use gpu' functions are left for TypeGPU's own tooling.
    assert!(javascript.contains("return a + b;"), "{javascript}");
    assert!(!javascript.contains("satisfies"), "{javascript}");

    // The helpers come from tsover-runtime by name...
    assert!(
        javascript.contains("import { __tsover_add, __tsover_mul } from \"tsover-runtime\";"),
        "{javascript}"
    );
    // ...and declarations know nothing of them.
    let declarations = fs::read_to_string(out.join("emit").join("main.d.ts")).unwrap();
    assert!(!declarations.contains("tsover"), "{declarations}");

    // The result runs as is: no bundler plugin and no runtime set up first.
    fs::write(out.join("package.json"), "{ \"type\": \"module\" }").unwrap();
    assert_eq!(
        node(
            &out,
            "--input-type=module",
            "const { result } = await import('./emit/main.js'); console.log(result.x, result.y);"
        ),
        "1 2"
    );
}

#[test]
fn rewritten_commonjs_requires_the_runtime() {
    let out = scratch("emit-rewrite-commonjs");
    let output = tsc(
        "emit",
        &[
            "--outDir",
            out.to_str().unwrap(),
            "--rewriteOperators",
            "--module",
            "commonjs",
        ],
    );
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    let javascript = fs::read_to_string(out.join("emit").join("main.js")).unwrap();
    assert!(
        javascript.contains("require(\"tsover-runtime\")"),
        "{javascript}"
    );
    fs::write(out.join("package.json"), "{ \"type\": \"commonjs\" }").unwrap();
    assert_eq!(
        node(
            &out,
            "--input-type=commonjs",
            "const { result } = require('./emit/main.js'); console.log(result.x, result.y);"
        ),
        "1 2"
    );
}

/// A script has no imports to add: it keeps calling the helpers that
/// tsover-runtime installs, and stays a script.
#[test]
fn rewritten_scripts_stay_scripts() {
    let directory = scratch("emit-rewrite-script");
    fs::write(
        directory.join("tsconfig.json"),
        r#"{ "compilerOptions": { "target": "ES2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "types": [], "skipLibCheck": true, "outDir": "out" }, "files": ["script.ts"] }"#,
    )
    .unwrap();
    fs::write(
        directory.join("script.ts"),
        "'use tsover';\nconst one: any = 1;\nconst sum = one + 2;\n",
    )
    .unwrap();
    let output = tsc(directory.to_str().unwrap(), &["--rewriteOperators"]);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    let javascript = fs::read_to_string(directory.join("out/script.js")).unwrap();
    assert!(javascript.contains("__tsover_add(one, 2)"), "{javascript}");
    assert!(!javascript.contains("import"), "{javascript}");
}

/// What `node <kind> -e <script>` prints in `directory`.
fn node(directory: &std::path::Path, kind: &str, script: &str) -> String {
    let run = Command::new("node")
        .args([kind, "-e", script])
        .current_dir(directory)
        .output()
        .expect("node is available");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8_lossy(&run.stdout).trim().to_string()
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
    // `Vec2f`'s `*` does not take a `Vec3f`, so it is the builtin `*`.
    let diagnostics = editor.diagnostics(&main);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["code"], 2362);
    assert_eq!(diagnostics[1]["code"], 2363);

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

/// Runs every emitted file of `files` (paths relative to `directory`) in one
/// Node process, in order, and returns what each printed by its name: its
/// line, or the error that stopped it. Files after `globals_from` run once
/// `tsover-runtime` is loaded, which installs its helpers as globals.
fn run_emitted(
    directory: &std::path::Path,
    files: &[String],
    globals_from: usize,
) -> std::collections::BTreeMap<String, String> {
    let runner = r#"
import { pathToFileURL } from 'node:url';
import { basename } from 'node:path';
const [globalsFrom, ...files] = process.argv.slice(2);
for (const [index, file] of files.entries()) {
  if (index === Number(globalsFrom)) await import('tsover-runtime');
  try {
    await import(pathToFileURL(file).href);
  } catch (error) {
    console.log(basename(file).split('.')[0], 'ERROR', error.constructor.name);
  }
}
"#;
    fs::write(directory.join("runner.mjs"), runner).unwrap();
    let run = Command::new("node")
        .arg("runner.mjs")
        .arg(globals_from.to_string())
        .args(files)
        .current_dir(directory)
        .output()
        .expect("node is available");
    String::from_utf8_lossy(&run.stdout)
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(' ')?;
            Some((name.to_string(), rest.to_string()))
        })
        .collect()
}

/// Whether emitted JavaScript is a script: nothing in it imports, requires
/// or exports.
fn is_emitted_script(javascript: &str) -> bool {
    ![
        "import ",
        "import(",
        "export ",
        "require(",
        "exports",
        "__esModule",
    ]
    .iter()
    .any(|word| javascript.contains(word))
}

/// The helpers are bound the way the compiler emits each file, and every
/// rewritten file runs under Node as the stock compiler's output does:
/// across `module` settings, `package.json` types, extensions, module
/// detection and the module syntax a file has. A script binds nothing and
/// runs once the runtime is loaded.
#[test]
fn rewritten_files_run_wherever_the_stock_compilers_do() {
    let bodies = [
        ("none", "console.log('{id}', one + 2);\n"),
        ("comment", "// import.meta\nconsole.log('{id}', one + 2);\n"),
        (
            "export",
            "export const sum = one + 2;\nconsole.log('{id}', sum);\n",
        ),
        (
            "require",
            "import rt = require('tsover-runtime');\nvoid rt;\nconsole.log('{id}', one + 2);\n",
        ),
        (
            "assign",
            "const sum = one + 2;\nconsole.log('{id}', sum);\nexport = { sum };\n",
        ),
    ];
    let extensions = ["ts", "mts", "cts", "tsx"];
    let mut compared = 0;
    for module in ["commonjs", "esnext", "node16", "nodenext", "preserve"] {
        for package in [Some("module"), Some("commonjs"), None] {
            for detection in [None, Some("legacy"), Some("force")] {
                let name = format!(
                    "module-formats/{module}-{}-{}",
                    package.unwrap_or("none"),
                    detection.unwrap_or("auto")
                );
                let directory = scratch(&name);
                let detection_option = detection
                    .map(|detection| format!(r#", "moduleDetection": "{detection}""#))
                    .unwrap_or_default();
                fs::write(
                    directory.join("tsconfig.json"),
                    format!(
                        r#"{{ "compilerOptions": {{ "target": "ES2022", "module": "{module}", "lib": ["ES2022", "DOM"], "types": [], "skipLibCheck": true{detection_option} }}, "include": ["*.ts", "*.mts", "*.cts", "*.tsx"] }}"#
                    ),
                )
                .unwrap();
                if let Some(package) = package {
                    fs::write(
                        directory.join("package.json"),
                        format!(r#"{{ "type": "{package}" }}"#),
                    )
                    .unwrap();
                }
                let mut stems = Vec::new();
                for extension in extensions {
                    for (kind, body) in bodies {
                        let id = format!("{extension}_{kind}");
                        let text = format!(
                            "'use tsover';\nconst one: any = 1;\n{}",
                            body.replace("{id}", &id)
                        );
                        fs::write(directory.join(format!("{id}.{extension}")), text).unwrap();
                        stems.push((id, extension));
                    }
                }
                let stock = common::run(
                    &common::stock_tsc(),
                    &["-p", ".", "--outDir", "stock", "--pretty", "false"],
                    &directory,
                );
                let ours = common::tsover(
                    &[
                        "-p",
                        ".",
                        "--outDir",
                        "ours",
                        "--rewriteOperators",
                        "--pretty",
                        "false",
                    ],
                    &directory,
                );
                assert_eq!(
                    ours.code, stock.code,
                    "{name}: {}{}",
                    ours.stdout, stock.stdout
                );
                // Files the stock compiler rejects in this setting are not
                // ones anybody runs.
                let rejected = |id: &str| stock.stdout.contains(&format!("{id}."));
                let emitted = |root: &str, id: &str, extension: &str| {
                    let output = match extension {
                        "mts" => "mjs",
                        "cts" => "cjs",
                        _ => "js",
                    };
                    format!("{root}/{id}.{output}")
                };
                let (mut modules, mut scripts) = (Vec::new(), Vec::new());
                for (id, extension) in &stems {
                    if rejected(id) {
                        continue;
                    }
                    let javascript =
                        fs::read_to_string(directory.join(emitted("stock", id, extension)))
                            .unwrap();
                    // A script stays one: nothing is imported or required.
                    // (`preserve` adds nothing to a module without module
                    // syntax, so its output does not tell the two apart.)
                    if is_emitted_script(&javascript) && module != "preserve" {
                        let ours =
                            fs::read_to_string(directory.join(emitted("ours", id, extension)))
                                .unwrap();
                        assert!(is_emitted_script(&ours), "{name}, {id}:\n{ours}");
                    }
                    // Files that load the runtime themselves go last.
                    if is_emitted_script(&javascript) || id.ends_with("_require") {
                        scripts.push((id.clone(), *extension));
                    } else {
                        modules.push((id.clone(), *extension));
                    }
                }
                let in_order = |root: &str| -> Vec<String> {
                    modules
                        .iter()
                        .chain(&scripts)
                        .map(|(id, extension)| emitted(root, id, extension))
                        .collect()
                };
                let expected = run_emitted(&directory, &in_order("stock"), modules.len());
                let actual = run_emitted(&directory, &in_order("ours"), modules.len());
                for (id, line) in &expected {
                    if line.contains("ERROR") {
                        continue;
                    }
                    let javascript = fs::read_to_string(
                        directory.join(
                            in_order("ours")
                                .iter()
                                .find(|file| file.contains(&format!("/{id}.")))
                                .unwrap(),
                        ),
                    )
                    .unwrap();
                    assert_eq!(actual.get(id), Some(line), "{name}, {id}:\n{javascript}");
                    compared += 1;
                }
            }
        }
    }
    assert!(compared > 200, "only {compared} files ran");
}

/// Operators outside scopes are probed for overloads, which the fork warns
/// about whether or not the operator is an error; nothing of the probes
/// reaches the outputs.
#[test]
fn operators_outside_scopes_get_the_forks_warnings() {
    for (name, extra) in [
        ("probed", &[][..]),
        ("probed-rewritten", &["--rewriteOperators"]),
    ] {
        let directory = common::probed_project(name, r#", "declaration": true"#);
        let output = common::tsover(
            &[&["-p", ".", "--pretty", "false"], extra].concat(),
            &directory,
        );
        assert_eq!(
            common::reported(&output.stdout),
            common::PROBED_REPORT,
            "{name}"
        );
        assert_eq!(output.code, 2, "{name}");
        for file in ["out/main.js", "out/main.d.ts"] {
            let text = fs::read_to_string(directory.join(file)).unwrap();
            assert!(!text.contains("outside"), "{name}: {file}: {text}");
        }
    }
}

/// A warning fails the compilation like an error, as the fork's do: with
/// `noEmitOnError` nothing is emitted and the exit status is 1, otherwise
/// it is 2. It is not counted with the errors.
#[test]
fn warnings_fail_like_errors() {
    for (no_emit_on_error, code, emitted) in [(true, 1, false), (false, 2, true)] {
        let directory = common::probed_project(
            &format!("probed-warnings-{no_emit_on_error}"),
            &format!(r#", "declaration": true, "noEmitOnError": {no_emit_on_error}"#),
        );
        let main = directory.join("main.ts");
        let text = fs::read_to_string(&main).unwrap();
        fs::write(&main, text.replace("c += a;\n", "")).unwrap();
        let output = common::tsover(&["-p", ".", "--pretty", "false"], &directory);
        assert_eq!(common::reported(&output.stdout), common::PROBED_REPORT[..1]);
        assert_eq!(output.code, code);
        for file in ["out/main.js", "out/main.d.ts", "out/vec.js", "out/vec.d.ts"] {
            assert_eq!(directory.join(file).is_file(), emitted, "{file}");
        }
        let output = common::tsover(&["-p", ".", "--pretty", "true"], &directory);
        assert_eq!(output.code, code);
        assert!(!output.stdout.contains("Found"), "{}", output.stdout);
    }
}

/// An operator whose operand is an assignment is probed like any other: it
/// gets the fork's warning, and a directive above it is used.
#[test]
fn operators_on_assignments_are_probed() {
    let source = |directive: &str| {
        format!(
            "import {{ Operator }} from 'tsover-runtime';\n\
             export class V {{\n  [Operator.plus](x: V, y: V): V {{ return x; }}\n}}\n\
             const a = new V();\n\
             let z: V;\n\
             {directive}\n\
             export const r = (z = a) + '!';\n"
        )
    };
    let directory = common::project(
        "probed-assignment",
        &[
            ("tsconfig.json", &common::options_with("")),
            ("a.ts", &source("")),
        ],
    );
    let output = common::tsover(&["-p", ".", "--pretty", "false"], &directory);
    assert_eq!(
        common::reported(&output.stdout),
        ["a.ts(8,26): warning TS95198"]
    );
    assert_eq!(output.code, 2);
    fs::write(directory.join("a.ts"), source("// @ts-expect-error")).unwrap();
    let output = common::tsover(&["-p", ".", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
}

/// An error tsover words itself carries the compiler's elaboration, as the
/// fork prints it.
#[test]
fn synthesized_errors_are_elaborated() {
    let directory = common::project(
        "synthesized-elaboration",
        &[
            ("tsconfig.json", &common::options_with("")),
            (
                "x.ts",
                "'use tsover';\nexport function f(x: bigint & { tag: 1 }) { x += 1n; return x; }\n",
            ),
        ],
    );
    let output = common::tsover(&["-p", ".", "--pretty", "false"], &directory);
    assert_eq!(
        output.stdout,
        "x.ts(2,45): error TS2322: Type 'bigint' is not assignable to type 'bigint & { tag: 1; }'.\n  Type 'bigint' is not assignable to type '{ tag: 1; }'.\n"
    );
}

/// An operand whose type control flow narrowed to a primitive keeps its
/// runtime dispatch where its declared type may hold an overload: a call
/// can store one in the variable behind the checker's back.
#[test]
fn narrowed_operands_keep_runtime_dispatch() {
    let source = "'use tsover';\n\
        import { Operator, __tsover_add as refAdd } from 'tsover-runtime';\n\
        class V {\n  [Operator.plus](x: V, y: number): number { return 100; }\n  valueOf() { return 2; }\n}\n\
        const v = new V();\n\
        let fake: number | V = 2;\n\
        function change() { fake = v; }\n\
        change();\n\
        export const lie = fake + 1;\n\
        export const control = refAdd(fake, 1);\n\
        export const result = [lie, control];\n";
    for args in [&["-p", "."][..], &["-b", "--force"]] {
        let directory = common::project(
            &format!("narrowed-dispatch{}", args[0]),
            &[
                ("tsconfig.json", &common::options_with("")),
                ("package.json", r#"{ "type": "module" }"#),
                ("a.ts", source),
            ],
        );
        let mut args = args.to_vec();
        args.push("--rewriteOperators");
        let output = common::tsover(&args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        let printed = node(
            &directory,
            "--input-type=module",
            "import('./out/a.js').then((m) => console.log(JSON.stringify(m.result)))",
        );
        assert_eq!(printed, "[100,100]", "{args:?}");
    }
}

/// An incremental project compiled with options build mode does not take
/// lists only what it wrote, as an incremental compilation writes only what
/// changed: nothing, the second time.
#[test]
fn an_unchanged_incremental_compilation_lists_no_writes() {
    let directory = common::project(
        "incremental-unchanged-listing",
        &[
            (
                "tsconfig.json",
                &common::options_with(r#", "incremental": true, "declaration": true"#),
            ),
            (
                "a.ts",
                "'use tsover';\nimport { Operator } from 'tsover-runtime';\n\
                 export class V {\n  [Operator.plus](a: V, b: V): V { return a; }\n}\n\
                 export const v = new V() + new V();\n",
            ),
        ],
    );
    let args = [
        "-p",
        ".",
        "--listEmittedFiles",
        "--noUnusedLocals",
        "--pretty",
        "false",
    ];
    let listed = |output: &common::Run| -> Vec<String> {
        output
            .stdout
            .lines()
            .filter_map(|line| line.strip_prefix("TSFILE: "))
            .filter_map(|path| {
                Some(
                    std::path::Path::new(path)
                        .file_name()?
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect()
    };
    let first = common::tsover(&args, &directory);
    assert_eq!(first.code, 0, "{}", first.stdout);
    assert!(
        listed(&first).contains(&"a.js".to_string()),
        "{}",
        first.stdout
    );
    let modified = fs::metadata(directory.join("out/a.js"))
        .unwrap()
        .modified()
        .unwrap();
    let second = common::tsover(&args, &directory);
    assert_eq!(
        (second.code, listed(&second)),
        (0, Vec::<String>::new()),
        "{}",
        second.stdout
    );
    let again = fs::metadata(directory.join("out/a.js"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(modified, again);
}
