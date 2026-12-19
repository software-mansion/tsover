//! Source maps of rewritten files point at the text on disk.
//!
//! The fixture has a rewritten operator and another token after it on the same
//! line: without remapping, that token's column would be the rewritten one.
mod common;

use std::fs;
use std::path::Path;

use common::*;
use serde_json::Value;

const SOURCE: &str = include_str!("fixtures/sourcemaps/main.ts");

fn base64(text: &str) -> Vec<u8> {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for byte in text.bytes().filter(|byte| *byte != b'=') {
        let value = alphabet.iter().position(|c| *c == byte).unwrap() as u32;
        bits = (bits << 6) | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    out
}

/// Decoded mappings: per generated line, `(column, source line, source column)`.
fn mappings(map: &Value) -> Vec<Vec<(i64, i64, i64)>> {
    let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut source_line, mut source_column) = (0, 0);
    let mut lines = Vec::new();
    for line in map["mappings"].as_str().unwrap().split(';') {
        let mut column = 0;
        let mut segments = Vec::new();
        for segment in line.split(',').filter(|segment| !segment.is_empty()) {
            let mut values = Vec::new();
            let (mut value, mut shift) = (0i64, 0);
            for c in segment.chars() {
                let digit = alphabet.find(c).unwrap() as i64;
                value |= (digit & 31) << shift;
                shift += 5;
                if digit & 32 == 0 {
                    values.push(if value & 1 == 1 {
                        -(value >> 1)
                    } else {
                        value >> 1
                    });
                    (value, shift) = (0, 0);
                }
            }
            column += values[0];
            if values.len() >= 4 {
                source_line += values[2];
                source_column += values[3];
                segments.push((column, source_line, source_column));
            }
        }
        lines.push(segments);
    }
    lines
}

/// The column of `token` in `line`, in UTF-16 code units like source maps
/// count them.
fn column_of(line: &str, token: &str) -> usize {
    line[..line.find(token).unwrap()].encode_utf16().count()
}

/// Where `token`, the first time it appears on the generated line that
/// contains `line_marker`, comes from in the source.
fn origin(generated: &str, map: &Value, line_marker: &str, token: &str) -> (usize, usize) {
    let (line, text) = generated
        .lines()
        .enumerate()
        .find(|(_, text)| text.contains(line_marker))
        .unwrap_or_else(|| panic!("no line with {line_marker:?} in\n{generated}"));
    let column = column_of(text, token) as i64;
    let segment = mappings(map)[line]
        .iter()
        .rev()
        .find(|segment| segment.0 <= column)
        .copied()
        .expect("a mapping for the token");
    assert_eq!(segment.0, column, "{token} starts a mapping segment");
    (segment.1 as usize, segment.2 as usize)
}

/// Line and column of `token` on the line of `source` containing
/// `line_marker`.
fn in_text(source: &str, line_marker: &str, token: &str) -> (usize, usize) {
    let (line, text) = source
        .lines()
        .enumerate()
        .find(|(_, text)| text.contains(line_marker))
        .unwrap();
    (line, column_of(text, token))
}

fn in_source(line_marker: &str, token: &str) -> (usize, usize) {
    in_text(SOURCE, line_marker, token)
}

fn read_map(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Checks the JavaScript and declaration maps in `out`.
fn check_outputs(out: &Path) {
    let javascript = fs::read_to_string(out.join("main.js")).unwrap();
    assert!(
        javascript.contains("__tsover_add(__tsover_add(one, one), one), marker = one;"),
        "{javascript}"
    );
    let map = read_map(&out.join("main.js.map"));
    assert_eq!(
        origin(&javascript, &map, "marker =", "marker"),
        in_source("marker =", "marker")
    );
    assert_eq!(
        origin(&javascript, &map, "rhs.value", "rhs"),
        in_source("rhs.value", "rhs")
    );
    assert_eq!(map["sourcesContent"][0].as_str(), Some(SOURCE));

    let declarations = fs::read_to_string(out.join("main.d.ts")).unwrap();
    assert!(
        declarations.contains("export declare const total: Num, marker: Num;"),
        "{declarations}"
    );
    let map = read_map(&out.join("main.d.ts.map"));
    assert_eq!(
        origin(&declarations, &map, "marker", "marker"),
        in_source("marker =", "marker")
    );
}

#[test]
fn maps_of_a_compilation_point_at_the_original_text() {
    let directory = copy_fixture("sourcemaps", "sourcemaps-compile");
    // `--outDir` on the command line keeps this off the build path.
    let output = tsover(
        &["-p", ".", "--outDir", "compiled", "--rewriteOperators"],
        &directory,
    );
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    check_outputs(&directory.join("compiled"));
}

#[test]
fn maps_of_a_build_point_at_the_original_text() {
    let directory = copy_fixture("sourcemaps", "sourcemaps-build");
    let output = tsover(&["-b", "--rewriteOperators"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    check_outputs(&directory.join("out"));
}

#[test]
fn inline_maps_point_at_the_original_text() {
    let directory = copy_fixture("sourcemaps", "sourcemaps-inline");
    let output = tsover(
        &[
            "-p",
            ".",
            "--outDir",
            "inline",
            "--rewriteOperators",
            "--inlineSourceMap",
            "--sourceMap",
            "false",
        ],
        &directory,
    );
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    let javascript = fs::read_to_string(directory.join("inline").join("main.js")).unwrap();
    let data = javascript
        .split("//# sourceMappingURL=data:application/json;base64,")
        .nth(1)
        .expect("an inline map");
    let map: Value = serde_json::from_slice(&base64(data.trim())).unwrap();
    assert_eq!(
        origin(&javascript, &map, "marker =", "marker"),
        in_source("marker =", "marker")
    );
    assert_eq!(map["sourcesContent"][0].as_str(), Some(SOURCE));
}

/// Columns count UTF-16 code units, which characters outside ASCII on the
/// line make different from bytes and from characters.
#[test]
fn maps_count_columns_in_utf16() {
    let directory = copy_fixture("sourcemaps", "sourcemaps-utf16");
    let source = SOURCE.replace(
        "export const total = one + one + one, marker = one;",
        "export const total = /* \u{e9}\u{1F600} */ one + one + one, marker = one;",
    );
    fs::write(directory.join("main.ts"), &source).unwrap();
    for args in [
        &["-p", ".", "--outDir", "compiled", "--rewriteOperators"][..],
        &["-b", "--rewriteOperators"],
    ] {
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        let out = directory.join(if args[0] == "-b" { "out" } else { "compiled" });
        let javascript = fs::read_to_string(out.join("main.js")).unwrap();
        let map = read_map(&out.join("main.js.map"));
        assert_eq!(
            origin(&javascript, &map, "marker =", "marker"),
            in_text(&source, "marker =", "marker"),
            "{args:?}"
        );
        let declarations = fs::read_to_string(out.join("main.d.ts")).unwrap();
        let map = read_map(&out.join("main.d.ts.map"));
        assert_eq!(
            origin(&declarations, &map, "marker", "marker"),
            in_text(&source, "marker =", "marker"),
            "{args:?}"
        );
    }
}

/// Two files with the same name, one rewritten: each map embeds its own
/// source, also when a `sourceRoot` hides where the sources are.
#[test]
fn maps_embed_the_source_they_name() {
    let root = "export const unmodified = 123;\n";
    let nested = "'use tsover';\nconst one = 1; export const x = one + 2;\n";
    let config = options_with(
        r#", "composite": true, "sourceMap": true, "inlineSources": true, "sourceRoot": "https://example.net/src""#,
    );
    for (name, args) in [
        (
            "sourcemaps-same-name",
            &["-p", ".", "--rewriteOperators", "--outDir", "out"][..],
        ),
        ("sourcemaps-same-name-build", &["-b", "--rewriteOperators"]),
        (
            "sourcemaps-same-name-inline",
            &[
                "-p",
                ".",
                "--rewriteOperators",
                "--outDir",
                "out",
                "--sourceMap",
                "false",
                "--inlineSourceMap",
            ],
        ),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &config),
                ("a.ts", root),
                ("sub/a.ts", nested),
            ],
        );
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        for (file, source) in [("out/a.js", root), ("out/sub/a.js", nested)] {
            let javascript = fs::read_to_string(directory.join(file)).unwrap();
            let map = match javascript
                .split("//# sourceMappingURL=data:application/json;base64,")
                .nth(1)
            {
                Some(data) => serde_json::from_slice(&base64(data.trim())).unwrap(),
                None => read_map(&directory.join(format!("{file}.map"))),
            };
            assert_eq!(
                map["sourcesContent"][0].as_str(),
                Some(source),
                "{file} after {args:?}"
            );
        }
    }
}

#[test]
fn maps_belong_to_the_project_that_emitted_them() {
    // One project's output directory is inside the other's.
    let source = "'use tsover'; const one = 1; export const x = one + 2, marker = 2;";
    let options = |out: &str| {
        options_with(&format!(
            r#", "outDir": "{out}", "composite": true, "sourceMap": true, "declarationMap": true, "inlineSources": true, "sourceRoot": "https://example.net/src""#
        ))
        .replace(r#", "outDir": "out""#, "")
    };
    let directory = project(
        "sourcemaps-nested-outputs",
        &[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./x" }, { "path": "./y" }] }"#,
            ),
            ("x/tsconfig.json", &options("../out")),
            ("x/a.ts", source),
            ("y/tsconfig.json", &options("../out/y")),
            ("y/a.ts", source),
        ],
    );
    let output = tsover(&["-b", "--rewriteOperators", "--builders", "1"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    for out in ["out", "out/y"] {
        let declarations = fs::read_to_string(directory.join(out).join("a.d.ts")).unwrap();
        let map = read_map(&directory.join(out).join("a.d.ts.map"));
        assert_eq!(
            origin(&declarations, &map, "marker", "marker"),
            in_text(source, "marker", "marker"),
            "{out}"
        );
    }
}

#[test]
fn maps_of_projects_sharing_an_output_directory_point_at_their_own_sources() {
    let source = |name: &str| {
        format!("'use tsover'; const one = 1; export const {name} = one + 2, marker = 2;")
    };
    let options = |build_info: &str| {
        options_with(&format!(
            r#", "outDir": "../out", "composite": true, "sourceMap": true, "declarationMap": true, "inlineSources": true, "sourceRoot": "https://example.net/src", "tsBuildInfoFile": "../out/{build_info}.tsbuildinfo""#
        ))
        .replace(r#", "outDir": "out""#, "")
    };
    let (x, y) = (source("x"), source("ylonger"));
    let directory = project(
        "sourcemaps-shared-outputs",
        &[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "./x" }, { "path": "./y" }] }"#,
            ),
            ("x/tsconfig.json", &options("x")),
            ("x/x.ts", &x),
            ("y/tsconfig.json", &options("y")),
            ("y/y.ts", &y),
        ],
    );
    for args in [
        &["-b", "--builders", "1"][..],
        &["-b", "--builders", "1", "--force", "--rewriteOperators"],
    ] {
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        for (name, text) in [("x", &x), ("y", &y)] {
            let declarations =
                fs::read_to_string(directory.join(format!("out/{name}.d.ts"))).unwrap();
            let map = read_map(&directory.join(format!("out/{name}.d.ts.map")));
            assert_eq!(
                origin(&declarations, &map, "marker", "marker"),
                in_text(text, "marker", "marker"),
                "{name} after {args:?}"
            );
        }
    }
}

/// With `--rewriteOperators`, operators of primitives stay as they are:
/// beside rewritten ones on one line, maps still point at the original
/// text, and a file with nothing but such operators gets no helpers.
#[test]
fn maps_point_at_the_original_text_around_native_operators() {
    let source = format!(
        "{SOURCE}// prettier-ignore\nexport const mixed = one + one, n = 1 + 2 * 3, after = n + one.value;\n"
    );
    let numbers = "'use tsover';\nexport const lerp = (a: number, b: number, t: number) => a * (1 - t) + b * t;\n";
    // `--outDir` on the command line keeps the compilation off the build
    // path.
    for (name, args) in [
        (
            "sourcemaps-native-compile",
            &["-p", ".", "--outDir", "out", "--rewriteOperators"][..],
        ),
        ("sourcemaps-native-build", &["-b", "--rewriteOperators"]),
    ] {
        let directory = copy_fixture("sourcemaps", name);
        fs::write(directory.join("main.ts"), &source).unwrap();
        fs::write(directory.join("numbers.ts"), numbers).unwrap();
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{name}");

        let out = directory.join("out");
        let javascript = fs::read_to_string(out.join("main.js")).unwrap();
        assert!(
            javascript
                .contains("mixed = __tsover_add(one, one), n = 1 + 2 * 3, after = n + one.value;"),
            "{name}: {javascript}"
        );
        let map = read_map(&out.join("main.js.map"));
        for token in ["n =", "3", "after", "one.value"] {
            assert_eq!(
                origin(&javascript, &map, "after =", token),
                in_text(&source, "after =", token),
                "{name}: {token}"
            );
        }

        let javascript = fs::read_to_string(out.join("numbers.js")).unwrap();
        assert!(
            !javascript.contains("tsover-runtime"),
            "{name}: {javascript}"
        );
        assert!(
            javascript.contains("a * (1 - t) + b * t"),
            "{name}: {javascript}"
        );
        let map = read_map(&out.join("numbers.js.map"));
        assert_eq!(
            origin(&javascript, &map, "lerp", "b * t"),
            in_text(numbers, "lerp", "b * t"),
            "{name}"
        );
    }
}
