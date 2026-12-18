//! `tsc` flags on projects without operators print exactly what stock `tsc`
//! prints, exit the same way and write the same files.
mod common;

use common::*;

#[test]
fn compiler_flags_match_the_stock_compiler() {
    for args in [
        &[][..],
        &["-p", "."],
        &["-p", "tsconfig.json"],
        &["--project", "."],
        &["--noEmit"],
        &["--listFiles"],
        &["--listEmittedFiles"],
        &["--outDir", "other"],
        &["--declaration"],
        &["--declaration", "--emitDeclarationOnly"],
        &["--noEmit", "--declaration"],
        &["--noEmitOnError"],
        &["--pretty"],
        &["--pretty", "false"],
        &["--noEmit", "--pretty"],
    ] {
        same_as_stock("plain", args);
    }
}

#[test]
fn command_line_mistakes_match_the_stock_compiler() {
    for args in [
        &["-p", "missing"][..],
        &["-p", "src"],
        &["-p", ".", "src/util.ts"],
        &["src/util.ts"],
        &["--ignoreConfig", "src/util.ts"],
        &["--ignoreConfig", "src/util.ts", "--outDir", "loose"],
        &["--ignoreConfig", "nothere.ts"],
        &["--bogus"],
        &["--target", "nope"],
    ] {
        same_as_stock("plain", args);
    }
}

#[test]
fn config_errors_match_the_stock_compiler() {
    same_as_stock("broken-config", &[]);
    same_as_stock("broken-config", &["--pretty"]);
}

/// Without a `rootDir`, TypeScript 7 points at the config file's `outDir`.
#[test]
fn option_errors_point_into_the_config_file() {
    let directory = copy_fixture("plain", "flags-root-dir");
    let config = directory.join("tsconfig.json");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("\"rootDir\": \"src\",", "")).unwrap();
    let ours = tsover(&[], &directory);
    let stock = run(&stock_tsc(), &[], &directory);
    assert_eq!(ours.stdout, stock.stdout);
    assert_eq!(ours.code, stock.code);
    assert!(
        ours.stdout.starts_with("tsconfig.json(10,5): error TS5011"),
        "{}",
        ours.stdout
    );
}

/// Output only the stock compiler can produce comes from it, as long as
/// nothing needs rewriting.
#[test]
fn introspection_flags_match_the_stock_compiler() {
    same_as_stock("plain", &["--explainFiles"]);
    same_as_stock("plain", &["--traceResolution"]);
    let output = tsover(
        &["--diagnostics"],
        &copy_fixture("plain", "flags-diagnostics"),
    );
    assert!(output.stdout.contains("Check time:"), "{}", output.stdout);
}
