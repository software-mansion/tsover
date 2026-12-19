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
        &["-b", "--builders", "oops"],
        &["-b", "--checkers"],
        &["-b", "--listFiles"],
        &["-b", "--listFiles", "--listEmittedFiles", "--verbose"],
        &["-b", "--listFiles", "-q"],
        &["-b", "-q", "--pretty"],
    ] {
        same_as_stock("build-plain", args);
    }
    for args in [
        &["-b"][..],
        &["-b", "--verbose"],
        &["-b", "--listEmittedFiles"],
    ] {
        same_as_stock_with_build_info("build-plain", args);
        same_as_stock("build-solution-errors", args);
        same_as_stock("build-cycle", args);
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

    // Stock `tsc` checks again instead of taking tsover's build for its own.
    let stock = run(&stock_tsc(), &["-b"], &directory);
    assert_ne!(
        stock.code, 0,
        "the stock compiler accepts operator overloads"
    );
    assert!(stock.stdout.contains("error TS2365"), "{}", stock.stdout);
}

/// A result type tsover declares and stock `tsc` does not.
const STRING_RESULT: &str = "'use tsover';
import { Operator } from 'tsover-runtime';
type N = number & { [Operator.plus](lhs: N, rhs: number): string };
declare const a: N;
export const x = a + 1;
export const y: number = x;
";

#[test]
fn tsover_does_not_take_a_stock_build_for_its_own() {
    let directory = project(
        "build-after-stock",
        &[
            ("tsconfig.json", &options_with(r#", "composite": true"#)),
            ("a.ts", STRING_RESULT),
        ],
    );
    let stock = run(&stock_tsc(), &["-b"], &directory);
    assert_eq!(stock.code, 0, "{}", stock.stdout);
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!(output.code, 2, "{}", output.stdout);
    assert!(
        output.stdout.contains(
            "a.ts(6,14): error TS2322: Type 'string' is not assignable to type 'number'."
        ),
        "{}",
        output.stdout
    );
    let declarations = fs::read_to_string(directory.join("out/a.d.ts")).unwrap();
    assert!(
        declarations.contains("export declare const x: string;"),
        "{declarations}"
    );
}

const DEFAULT_SOURCE: &str = "'use tsover';\nconst one = 1;\nexport const x = one + 2;\n";

/// What `tsover tsc -p` emits for `a.ts` in a copy of `files`, without
/// build mode.
fn compiled_javascript(name: &str, files: &[(&str, &str)], rewrite: bool) -> String {
    let directory = project(name, files);
    let mut args = vec!["-p", ".", "--outDir", "compiled", "--pretty", "false"];
    if rewrite {
        args.push("--rewriteOperators");
    }
    let output = tsover(&args, &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    fs::read_to_string(directory.join("compiled/a.js")).unwrap()
}

#[test]
fn response_files_name_projects_and_flags() {
    let files = [
        ("tsconfig.json", options_with(r#", "incremental": true"#)),
        ("a.ts", DEFAULT_SOURCE.to_string()),
        ("args", ".\n".to_string()),
        ("rewrite", "--rewriteOperators\n.".to_string()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
    let plain = compiled_javascript("build-response-plain", &files, false);
    let rewritten = compiled_javascript("build-response-rewritten", &files, true);
    assert!(rewritten.contains("__tsover_add(one, 2)"), "{rewritten}");

    let directory = project("build-response", &files);
    let output = tsover(&["-b", "@args"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    assert_eq!(
        fs::read_to_string(directory.join("out/a.js")).unwrap(),
        plain
    );
    let output = tsover(&["-b", "@rewrite", "--verbose"], &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    assert!(
        output.stdout.contains("Building project 'tsconfig.json'"),
        "{}",
        output.stdout
    );
    assert_eq!(
        fs::read_to_string(directory.join("out/a.js")).unwrap(),
        rewritten
    );
}

#[test]
fn a_failed_write_fails_the_build() {
    let directory = project(
        "build-write-error",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    // Nothing can be written where a directory is.
    fs::create_dir_all(directory.join("out/a.js")).unwrap();
    for round in 1..=2 {
        let output = tsover(
            &["-b", "--listEmittedFiles", "--pretty", "false"],
            &directory,
        );
        assert_eq!(output.code, 2, "round {round}: {}", output.stdout);
        assert!(
            output.stdout.contains("error TS5033: Could not write file"),
            "round {round}: {}",
            output.stdout
        );
        assert!(
            !output
                .stdout
                .lines()
                .any(|line| line.starts_with("TSFILE: ") && line.ends_with("out/a.js")),
            "round {round}: {}",
            output.stdout
        );
    }
}

#[test]
fn a_compilation_outside_build_mode_invalidates_build_info() {
    let directory = project(
        "build-after-compile",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let output = tsover(
        &["-p", ".", "--rewriteOperators", "--outDir", "out"],
        &directory,
    );
    assert_eq!(output.code, 0, "{}", output.stdout);
    let javascript = directory.join("out/a.js");
    assert!(fs::read_to_string(&javascript)
        .unwrap()
        .contains("__tsover_add"));
    let output = tsover(&["-b", "--verbose"], &directory);
    assert!(
        output.stdout.contains("Building project"),
        "{}",
        output.stdout
    );
    let text = fs::read_to_string(&javascript).unwrap();
    assert!(!text.contains("__tsover_add"), "{text}");
}

#[test]
fn build_info_under_any_name_records_the_mode() {
    let directory = project(
        "build-info-name",
        &[
            (
                "tsconfig.json",
                &options_with(r#", "incremental": true, "tsBuildInfoFile": "out/cache""#),
            ),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let cache = fs::read_to_string(directory.join("out/cache")).unwrap();
    assert!(cache.contains("+tsover\""), "{cache}");
    assert_eq!(tsover(&["-b", "--rewriteOperators"], &directory).code, 0);
    let javascript = fs::read_to_string(directory.join("out/a.js")).unwrap();
    assert!(javascript.contains("__tsover_add(one, 2)"), "{javascript}");
    let cache = fs::read_to_string(directory.join("out/cache")).unwrap();
    assert!(cache.contains("+tsover-rewriteOperators\""), "{cache}");
}

#[test]
fn the_legacy_lib_entry_does_not_stop_emit() {
    let config = options_with(r#", "incremental": true, "noEmitOnError": true"#)
        .replace(r#""lib": ["ES2022"]"#, r#""lib": ["ES2022", "tsover"]"#);
    let directory = project(
        "build-legacy-lib",
        &[("tsconfig.json", &config), ("a.ts", DEFAULT_SOURCE)],
    );
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    assert!(directory.join("out/a.js").is_file());
}

#[test]
fn command_line_options_reach_rewritten_javascript() {
    let directory = copy_fixture("build", "build-overrides");
    let output = tsover(&["-b", "--sourceMap", "false"], &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    let javascript = fs::read_to_string(directory.join("out/vec/index.js")).unwrap();
    assert!(!javascript.contains("sourceMappingURL"), "{javascript}");
    assert!(!directory.join("out/vec/index.js.map").exists());

    let output = tsover(
        &["-b", "--force", "--sourceMap", "false", "--inlineSourceMap"],
        &directory,
    );
    assert_eq!(output.code, 0, "{}", output.stdout);
    let javascript = fs::read_to_string(directory.join("out/vec/index.js")).unwrap();
    assert!(
        javascript.contains("sourceMappingURL=data:application/json;base64,"),
        "{javascript}"
    );
}

#[test]
fn dry_and_verbose_builds_know_the_mode_that_built() {
    let directory = copy_fixture("build", "build-dry");
    assert_eq!(tsover(&["-b", "--rewriteOperators"], &directory).code, 0);
    let dry = tsover(&["-b", "--dry", "--rewriteOperators"], &directory);
    assert_eq!(dry.code, 0, "{}", dry.stdout);
    assert!(dry.stdout.contains("is up to date"), "{}", dry.stdout);
    assert!(!dry.stdout.contains("would build"), "{}", dry.stdout);
    let verbose = tsover(&["-b", "--verbose", "--rewriteOperators"], &directory);
    assert!(
        verbose
            .stdout
            .contains("Project 'app/tsconfig.json' is up to date"),
        "{}",
        verbose.stdout
    );
    // Without rewriting, everything is out of date.
    let dry = tsover(&["-b", "--dry"], &directory);
    assert!(
        dry.stdout.contains("A non-dry build would build project"),
        "{}",
        dry.stdout
    );
    // And the dry run left the build info as it was.
    let verbose = tsover(&["-b", "--verbose", "--rewriteOperators"], &directory);
    assert!(
        verbose
            .stdout
            .contains("Project 'vec/tsconfig.json' is up to date"),
        "{}",
        verbose.stdout
    );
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

    // What a compilation outside build mode emits.
    let expected = |rewrite: bool| {
        let mut args = vec!["-p", "vec", "--outDir", "compiled"];
        if rewrite {
            args.push("--rewriteOperators");
        }
        assert_eq!(tsover(&args, &directory).code, 0);
        fs::read_to_string(directory.join("compiled/vec/index.js")).unwrap()
    };
    let (plain, runtime) = (expected(false), expected(true));

    assert_eq!(tsover(&["-b"], &directory).code, 0);
    assert_eq!(fs::read_to_string(&javascript).unwrap(), plain);
    let output = tsover(
        &["-b", "--rewriteOperators", "--listEmittedFiles"],
        &directory,
    );
    assert!(
        output.stdout.contains("out/vec/index.js"),
        "{}",
        output.stdout
    );
    assert_eq!(fs::read_to_string(&javascript).unwrap(), runtime);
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

#[test]
fn incremental_on_the_command_line_keeps_build_info() {
    let files = [
        ("tsconfig.json", options_with("").as_str()),
        ("a.ts", "export const a: string = 1;\n"),
    ]
    .map(|(path, text)| (path, text.to_string()));
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
    for (name, args) in [
        ("build-cli-incremental", &["--incremental"][..]),
        (
            "build-cli-incremental-no-emit",
            &["--incremental", "--noEmit"],
        ),
        (
            "build-cli-incremental-maps",
            &[
                "--incremental",
                "--sourceMap",
                "--declaration",
                "--declarationMap",
            ],
        ),
        (
            "build-cli-incremental-inline",
            &["--incremental", "--inlineSourceMap", "--listEmittedFiles"],
        ),
        (
            "build-cli-incremental-declarations",
            &["--incremental", "--declaration", "--emitDeclarationOnly"],
        ),
    ] {
        let (stock, ours) = same_as_stock_for(name, &files, args);
        assert_eq!(build_infos(&ours), build_infos(&stock), "{args:?}");
        assert_eq!(
            tree(&ours).keys().collect::<Vec<_>>(),
            tree(&stock).keys().collect::<Vec<_>>(),
            "{args:?}"
        );
    }
}
