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

/// Where `token`, the first time it appears on the generated line that
/// contains `line_marker`, comes from in the source.
fn origin(generated: &str, map: &Value, line_marker: &str, token: &str) -> (usize, usize) {
    let (line, text) = generated
        .lines()
        .enumerate()
        .find(|(_, text)| text.contains(line_marker))
        .unwrap_or_else(|| panic!("no line with {line_marker:?} in\n{generated}"));
    let column = text.find(token).unwrap() as i64;
    let segment = mappings(map)[line]
        .iter()
        .rev()
        .find(|segment| segment.0 <= column)
        .copied()
        .expect("a mapping for the token");
    assert_eq!(segment.0, column, "{token} starts a mapping segment");
    (segment.1 as usize, segment.2 as usize)
}

/// Line and column of `token` on the source line containing `line_marker`.
fn in_source(line_marker: &str, token: &str) -> (usize, usize) {
    let (line, text) = SOURCE
        .lines()
        .enumerate()
        .find(|(_, text)| text.contains(line_marker))
        .unwrap();
    (line, text.find(token).unwrap())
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
