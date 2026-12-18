//! `tsc --build`, and `tsc -p` on incremental projects, which builds too.
mod common;

use std::fs;

use common::*;

/// `build-plain` has no operators: three projects, two with errors, so
/// everything tsover prints must be exactly what stock `tsc -b` prints.
#[test]
fn builds_without_operators_match_the_stock_compiler() {
    for args in [
        &["-b"][..],
        &["-b", "--verbose"],
        &["-b", "--pretty"],
        &["-b", "--listEmittedFiles"],
        &["-b", "--force", "--verbose"],
        &["-b", "--listEmittedFiles", "--force"],
        &["-b", "app"],
        &["-b", "util", "--verbose"],
        &["-b", "core", "app"],
        &["-b", "--stopBuildOnErrors", "--verbose"],
        &["-b", "--stopBuildOnErrors", "--pretty"],
        &["-b", "-v", "-f", "--pretty"],
        &["-b", "-q"],
        &["-b", "--dry"],
        &["-b", "--clean"],
        &["-b", "nothere"],
        &["-b", "--bogus"],
    ] {
        same_as_stock("build-plain", args);
    }
}

#[test]
fn incremental_projects_without_operators_match_the_stock_compiler() {
    for args in [
        &["-p", "core"][..],
        &["-p", "core", "--listEmittedFiles"],
        &["-p", "core/tsconfig.json", "--pretty"],
    ] {
        same_as_stock("build-plain", args);
    }
    same_as_stock("plain", &["--incremental", "--listEmittedFiles"]);
}

#[test]
fn overloads_cross_project_boundaries() {
    let directory = copy_fixture("build", "build-overloads");
    let output = tsover(&["-b"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));

    // The consumer sees the producer's declarations, overloads included.
    let vec = fs::read_to_string(directory.join("out/vec/index.d.ts")).unwrap();
    assert!(
        vec.contains("export declare function lerp(a: Vec2f, b: Vec2f, t: number): Vec2f;"),
        "{vec}"
    );
    let app = fs::read_to_string(directory.join("out/app/main.d.ts")).unwrap();
    assert!(
        app.contains("export declare function scaled(v: Vec2f): Vec2f;"),
        "{app}"
    );
    assert!(app.contains("export declare const result: Vec2f;"), "{app}");
    // JavaScript keeps its operators unless asked otherwise.
    let javascript = fs::read_to_string(directory.join("out/app/main.js")).unwrap();
    assert!(javascript.contains("double(v) * 2"), "{javascript}");

    let stock = run(&stock_tsc(), &["-b", "--force"], &directory);
    assert_ne!(
        stock.code, 0,
        "the stock compiler accepts operator overloads"
    );
    assert!(stock.stdout.contains("error TS2365"), "{}", stock.stdout);
}

#[test]
fn an_unchanged_build_does_no_work() {
    let directory = copy_fixture("build", "build-unchanged");
    let first = tsover(&["-b", "--listEmittedFiles"], &directory);
    assert_eq!(first.code, 0, "{}", first.stdout);
    assert!(first.stdout.contains("out/app/main.js"), "{}", first.stdout);

    let again = tsover(&["-b", "--listEmittedFiles"], &directory);
    assert_eq!((again.code, again.stdout.as_str()), (0, ""));
    let verbose = tsover(&["-b", "--verbose"], &directory);
    assert!(
        verbose
            .stdout
            .contains("Project 'app/tsconfig.json' is up to date"),
        "{}",
        verbose.stdout
    );
}

#[test]
fn errors_stop_downstream_projects_like_the_stock_compiler() {
    let directory = copy_fixture("build", "build-errors");
    let source = directory.join("vec/index.ts");
    let text = fs::read_to_string(&source).unwrap();
    fs::write(&source, text.replace("return v + v;", "return v - v;")).unwrap();

    let output = tsover(&["-b", "--stopBuildOnErrors", "--verbose"], &directory);
    assert_eq!(output.code, 2, "{}", output.stdout);
    let text = without_times(&output.stdout);
    assert!(
        text.contains(
            "vec/index.ts(37,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type."
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "Project 'app/tsconfig.json' can't be built because its dependency 'vec' has errors"
        ),
        "{text}"
    );
    assert!(!directory.join("out/app/main.js").exists());
}

#[test]
fn switching_operator_rewriting_rebuilds() {
    let directory = copy_fixture("build", "build-rewrite");
    let javascript = directory.join("out/vec/index.js");
    let rewritten = || {
        fs::read_to_string(&javascript)
            .unwrap()
            .contains("__tsover_add")
    };

    assert_eq!(tsover(&["-b"], &directory).code, 0);
    assert!(!rewritten());
    let output = tsover(
        &["-b", "--rewriteOperators", "--listEmittedFiles"],
        &directory,
    );
    assert!(
        output.stdout.contains("out/vec/index.js"),
        "{}",
        output.stdout
    );
    assert!(rewritten());
    let output = tsover(
        &["-b", "--rewriteOperators", "--listEmittedFiles"],
        &directory,
    );
    assert_eq!(
        output.stdout, "",
        "a second rewriting build has nothing to do"
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    assert!(!rewritten());

    // Stock `tsc` does not take a rewritten build for its own.
    tsover(&["-b", "--rewriteOperators"], &directory);
    let stock = run(&stock_tsc(), &["-b", "--verbose", "vec"], &directory);
    assert!(
        stock.stdout.contains("+tsover-rewriteOperators"),
        "{}",
        stock.stdout
    );
}

#[test]
fn an_incremental_project_keeps_its_build_info() {
    let directory = copy_fixture("build", "build-incremental");
    let output = tsover(&["-p", "vec", "--listEmittedFiles"], &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    assert!(directory.join("out/vec/tsconfig.tsbuildinfo").is_file());
    let declarations = fs::read_to_string(directory.join("out/vec/index.d.ts")).unwrap();
    assert!(
        declarations.contains("export declare function double(v: Vec2f): Vec2f;"),
        "{declarations}"
    );
    let again = tsover(&["-p", "vec", "--listEmittedFiles"], &directory);
    assert_eq!((again.code, again.stdout.as_str()), (0, ""));
}
