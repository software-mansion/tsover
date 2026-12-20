//! `tsc --build`, and `tsc -p` on incremental projects, which builds too.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

const DEFAULT_SOURCE: &str = "'use tsover';\nconst one: any = 1;\nexport const x = one + 2;\n";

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
    if !can_link() {
        // Status queries then run on the live tree, which they never change,
        // and call tsover's build info out of date.
        return;
    }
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

/// Bytes, modification time and permissions of a file.
fn snapshot(path: &std::path::Path) -> (Vec<u8>, std::time::SystemTime, bool) {
    let metadata = fs::metadata(path).unwrap();
    (
        fs::read(path).unwrap(),
        metadata.modified().unwrap(),
        metadata.permissions().readonly(),
    )
}

/// Whether this system lets tsover link files, which its status queries
/// need to read build info the way tsover does (Windows can forbid it).
fn can_link() -> bool {
    let directory = scratch("build-link-probe");
    fs::write(directory.join("target"), "").unwrap();
    let link = directory.join("link");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(directory.join("target"), &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(directory.join("target"), &link);
    linked.is_ok()
}

#[test]
fn status_queries_never_touch_build_info() {
    let directory = project(
        "build-status-read-only",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b", "--rewriteOperators"], &directory).code, 0);
    let build_info = directory.join("out/tsconfig.tsbuildinfo");
    let writable = fs::metadata(&build_info).unwrap().permissions();
    let mut permissions = writable.clone();
    permissions.set_readonly(true);
    fs::set_permissions(&build_info, permissions).unwrap();
    let before = snapshot(&build_info);

    // Another process watches the file the whole time: it never reads as
    // stock `tsc`'s.
    let watched = build_info.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watching = {
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let text = fs::read_to_string(&watched).unwrap_or_default();
                assert!(text.contains("+tsover-rewriteOperators\""), "{text}");
            }
        })
    };
    for args in [
        &["-b", "--dry", "--rewriteOperators"][..],
        &["-b", "--verbose", "--rewriteOperators"],
        &["-b", "--dry"],
    ] {
        let output = tsover(args, &directory);
        assert_eq!(output.code, 0, "{args:?}: {}", output.stdout);
        if can_link() && args.contains(&"--rewriteOperators") {
            assert!(
                output.stdout.contains("is up to date"),
                "{args:?}: {}",
                output.stdout
            );
        }
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    watching.join().unwrap();
    assert!(snapshot(&build_info) == before, "the build info changed");
    // So the next run can clean up.
    fs::set_permissions(&build_info, writable).unwrap();
}

#[test]
fn build_info_is_written_after_what_it_describes() {
    let directory = project(
        "build-info-last",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    let mut child = std::process::Command::new(BINARY)
        .args(["tsc", "-b", "--rewriteOperators"])
        .current_dir(&directory)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let build_info = directory.join("out/tsconfig.tsbuildinfo");
    let javascript = directory.join("out/a.js");
    // Stopped the moment its build info appears, the build has written the
    // JavaScript the build info calls up to date.
    while child.try_wait().unwrap().is_none() {
        if build_info.exists() {
            let _ = child.kill();
            break;
        }
    }
    let _ = child.wait();
    if build_info.exists() {
        let text = fs::read_to_string(&javascript).unwrap_or_default();
        assert!(text.contains("__tsover_add(one, 2)"), "{text}");
    }
}

#[test]
fn a_compilation_outside_build_mode_invalidates_build_info_of_any_project() {
    let directory = project(
        "build-after-compile-plain",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let output = tsover(&["-p", ".", "--rewriteOperators"], &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    let output = tsover(&["-b", "--verbose"], &directory);
    assert!(
        output.stdout.contains("Building project"),
        "{}",
        output.stdout
    );
    let text = fs::read_to_string(directory.join("out/a.js")).unwrap();
    assert!(!text.contains("__tsover_add"), "{text}");
}

#[test]
fn a_check_without_emit_keeps_build_info() {
    let directory = copy_fixture("build", "build-check-only");
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let build_info = directory.join("out/app/tsconfig.tsbuildinfo");
    let before = fs::read(&build_info).unwrap();
    let output = tsover(&["-p", "app", "--noEmit"], &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    assert_eq!(fs::read(&build_info).unwrap(), before);
}

#[test]
fn build_info_named_like_a_map_records_the_mode() {
    let directory = project(
        "build-info-map-name",
        &[
            (
                "tsconfig.json",
                &options_with(r#", "incremental": true, "tsBuildInfoFile": "out/test.map""#),
            ),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b", "--rewriteOperators"], &directory).code, 0);
    let cache = fs::read_to_string(directory.join("out/test.map")).unwrap();
    assert!(cache.contains("+tsover-rewriteOperators\""), "{cache}");
    // Stock `tsc` does not take it for its own.
    let stock = run(&stock_tsc(), &["-b", "--listEmittedFiles"], &directory);
    assert!(stock.stdout.contains("out/a.js"), "{}", stock.stdout);
}

#[test]
fn json_data_keeps_its_lib_entries() {
    let directory = project(
        "build-json-lib",
        &[
            (
                "tsconfig.json",
                &options_with(r#", "resolveJsonModule": true"#),
            ),
            (
                "a.ts",
                "import data from './data.json';\nexport const q = data;\n",
            ),
            ("data.json", r#"{"lib":["tsover","foo"]}"#),
        ],
    );
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    let data = fs::read_to_string(directory.join("out/data.json")).unwrap();
    assert!(data.contains("\"tsover\""), "{data}");
}

#[test]
fn the_legacy_lib_entry_is_found_past_comments() {
    let config = options_with(r#", "noEmitOnError": true"#).replace(
        r#""lib": ["ES2022"]"#,
        r#""lib" /* legacy */ : ["ES2022", "tsover", ]"#,
    );
    let directory = project(
        "build-legacy-lib-comments",
        &[("tsconfig.json", &config), ("a.ts", DEFAULT_SOURCE)],
    );
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    assert!(directory.join("out/a.js").is_file());
}

#[test]
fn javascript_is_replaced_by_the_source_it_comes_from() {
    let directory = project(
        "build-helper-names",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", DEFAULT_SOURCE),
            ("b.ts", "export const s = \"__tsover_add(1, 2)\";\n"),
        ],
    );
    for args in [&["-b"][..], &["-b", "--force", "--rewriteOperators"]] {
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        let text = fs::read_to_string(directory.join("out/b.js")).unwrap();
        assert!(text.contains("\"__tsover_add(1, 2)\""), "{text}");
    }
    let text = fs::read_to_string(directory.join("out/a.js")).unwrap();
    assert!(text.contains("__tsover_add(one, 2)"), "{text}");
}

#[test]
fn a_failed_javascript_write_stops_dependents() {
    for args in [
        &["-b", "--stopBuildOnErrors"][..],
        &["-b", "--stopBuildOnErrors", "--listEmittedFiles"],
    ] {
        let directory = copy_fixture("build", "build-stop-on-write-error");
        fs::create_dir_all(directory.join("out/vec/index.js")).unwrap();
        let output = tsover(args, &directory);
        assert_eq!(output.code, 2, "{args:?}: {}", output.stdout);
        assert!(output.stdout.contains("TS5033"), "{}", output.stdout);
        assert!(!directory.join("out/app/main.js").exists(), "{args:?}");
        // And nothing claims the failed project is up to date.
        assert!(!directory.join("out/vec/tsconfig.tsbuildinfo").exists());
    }
}

#[test]
fn response_files_with_byte_order_marks_name_projects() {
    let directory = project(
        "build-response-utf16",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(".".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(directory.join("args"), bytes).unwrap();
    let output = tsover(&["-b", "@args", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    let text = fs::read_to_string(directory.join("out/a.js")).unwrap();
    assert!(text.contains("one + 2"), "{text}");
}

/// Output only the stock command line writes is an error for a build with
/// operator scopes, never left out.
#[test]
fn reporting_flags_tsover_cannot_honour_fail_for_operator_scopes() {
    let directory = project(
        "build-diagnostics",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    for (flags, option) in [
        (&["--diagnostics"][..], "--diagnostics"),
        (&["--extendedDiagnostics"], "--extendedDiagnostics"),
        (&["--traceResolution"], "--traceResolution"),
        (&["--generateTrace", "trace"], "--generateTrace"),
    ] {
        let mut args = vec!["-b"];
        args.extend_from_slice(flags);
        let output = tsover(&args, &directory);
        assert_eq!(output.code, 1, "{args:?}: {}", output.stdout);
        assert!(
            output
                .stderr
                .contains(&format!("{option} is not available")),
            "{args:?}: {}",
            output.stderr
        );
        assert!(!directory.join("out").exists(), "{args:?}");
    }
}

/// A build without operator scopes is the stock compiler's: reporting flags
/// change nothing about what is current.
#[test]
fn reporting_flags_keep_a_plain_build_current() {
    let directory = project(
        "build-plain-diagnostics",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", "export const a = 1;\n"),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let output = tsover(&["-b", "--diagnostics", "--listEmittedFiles"], &directory);
    assert_eq!(output.code, 0, "{}", output.stdout);
    assert!(!output.stdout.contains("TSFILE"), "{}", output.stdout);
    let output = tsover(&["-b", "--listEmittedFiles"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
}

/// Two configs that compile one source into different directories each get
/// JavaScript of their own, never what only the checker reads.
#[test]
fn two_configs_compiling_one_source_keep_their_own_javascript() {
    let config = |out: &str| {
        options_with(r#", "incremental": true"#)
            .replace(r#""outDir": "out""#, &format!(r#""outDir": "{out}""#))
            .replace(" } }", r#" }, "files": ["a.ts"] }"#)
    };
    let directory = project(
        "build-shared-source",
        &[
            ("es.json", &config("es")),
            ("cjs.json", &config("cjs")),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    for (args, expected) in [
        (&["-b", "es.json", "cjs.json"][..], "one + 2"),
        (
            &["-b", "es.json", "cjs.json", "--rewriteOperators"],
            "__tsover_add(one, 2);",
        ),
    ] {
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        for out in ["es", "cjs"] {
            let text = fs::read_to_string(directory.join(out).join("a.js")).unwrap();
            assert!(text.contains(expected), "{args:?} {out}: {text}");
            assert!(!text.contains(".__tsover"), "{args:?} {out}: {text}");
        }
    }
}

/// `-d` is `--declaration`, not `--dry`, when a compilation goes through
/// build mode.
#[test]
fn compile_aliases_keep_their_meaning_in_incremental_compilations() {
    let directory = project(
        "build-declaration-alias",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    let output = tsover(&["-i", "-d"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    for file in ["a.js", "a.d.ts", "tsconfig.tsbuildinfo"] {
        assert!(directory.join("out").join(file).is_file(), "{file}");
    }
}

/// A compilation that keeps its build info elsewhere still invalidates the
/// build info of the outputs it replaces.
#[test]
fn redirected_build_info_still_invalidates_the_build() {
    let directory = project(
        "build-redirected-build-info",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let output = tsover(
        &[
            "-p",
            ".",
            "--rewriteOperators",
            "--tsBuildInfoFile",
            "other",
        ],
        &directory,
    );
    assert_eq!(output.code, 0, "{}", output.stdout);
    let output = tsover(&["-b", "--listEmittedFiles"], &directory);
    assert!(output.stdout.contains("out/a.js"), "{}", output.stdout);
    let text = fs::read_to_string(directory.join("out/a.js")).unwrap();
    assert!(text.contains("one + 2"), "{text}");
}

/// Whether removing entries of a directory without write permission fails
/// here (not for the superuser).
#[cfg(unix)]
fn permissions_hold(directory: &std::path::Path) -> bool {
    let probe = directory.join("probe");
    let held = fs::write(&probe, "").is_err();
    let _ = fs::remove_file(probe);
    held
}

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Nothing is deleted to keep build info from calling replaced outputs
/// current: a build that cannot write its build info fails as the stock
/// compiler's does, and the next build rebuilds what it replaced.
#[cfg(unix)]
#[test]
fn build_info_that_cannot_be_written_is_built_again() {
    for (name, args) in [
        (
            "build-locked-build-info-compile",
            &["-p", ".", "--rewriteOperators"][..],
        ),
        (
            "build-locked-build-info-build",
            &["-b", "--rewriteOperators"],
        ),
    ] {
        let directory = project(
            name,
            &[
                (
                    "tsconfig.json",
                    &options_with(r#", "incremental": true, "tsBuildInfoFile": "cache/meta""#),
                ),
                ("a.ts", DEFAULT_SOURCE),
            ],
        );
        assert_eq!(tsover(&["-b"], &directory).code, 0);
        let cache = directory.join("cache");
        let meta = fs::read(cache.join("meta")).unwrap();
        set_mode(&cache.join("meta"), 0o444);
        set_mode(&cache, 0o555);
        if !permissions_hold(&cache) {
            set_mode(&cache, 0o755);
            return;
        }
        let output = tsover(args, &directory);
        set_mode(&cache, 0o755);
        set_mode(&cache.join("meta"), 0o644);
        assert_eq!(fs::read(cache.join("meta")).unwrap(), meta, "{args:?}");
        assert_ne!(output.code, 0, "{args:?}: {}", output.stdout);
        assert!(output.stdout.contains("TS5033"), "{}", output.stdout);
        let output = tsover(&["-b", "--listEmittedFiles"], &directory);
        assert_eq!(output.code, 0, "{args:?}: {}", output.stdout);
        assert!(
            output.stdout.contains("out/a.js"),
            "{args:?}: {}",
            output.stdout
        );
        let text = fs::read_to_string(directory.join("out/a.js")).unwrap();
        assert!(text.contains("one + 2"), "{args:?}: {text}");
    }
}

/// `--force` rewrites every output it can, as the stock compiler does.
#[cfg(unix)]
#[test]
fn force_rewrites_what_it_can() {
    let directory = project(
        "build-force-read-only",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let out = directory.join("out");
    set_mode(&out, 0o555);
    if !permissions_hold(&out) {
        set_mode(&out, 0o755);
        return;
    }
    let output = tsover(&["-b", "--force", "--listEmittedFiles"], &directory);
    set_mode(&out, 0o755);
    assert_eq!(output.code, 0, "{}", output.stdout);
    assert!(output.stdout.contains("TSFILE: "), "{}", output.stdout);
}

/// Incremental compilations with flags build mode also takes keep their
/// build info.
#[test]
fn incremental_compilations_with_build_flags_keep_build_info() {
    for (name, flags) in [
        ("build-incremental-no-check", &["--noCheck"][..]),
        ("build-incremental-quiet", &["--quiet"]),
        ("build-incremental-list-files", &["--listFiles"]),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with(r#", "incremental": true"#)),
                ("a.ts", DEFAULT_SOURCE),
            ],
        );
        let output = tsover(flags, &directory);
        assert_eq!(output.code, 0, "{flags:?}: {}", output.stdout);
        assert!(
            directory.join("out/tsconfig.tsbuildinfo").is_file(),
            "{flags:?}"
        );
        assert!(directory.join("out/a.js").is_file(), "{flags:?}");
    }
}

/// A config with a byte order mark still hides its legacy lib entry.
#[test]
fn configs_with_byte_order_marks_hide_the_legacy_lib_entry() {
    let config = options_with(r#", "noEmitOnError": true"#)
        .replace(r#""lib": ["ES2022"]"#, r#""lib": ["ES2022", "tsover"]"#);
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend(config.encode_utf16().flat_map(u16::to_le_bytes));
    let mut utf8 = vec![0xEF, 0xBB, 0xBF];
    utf8.extend(config.as_bytes());
    for (name, bytes) in [("utf8", utf8), ("utf16", utf16)] {
        for args in [&["-b"][..], &["-p", "."]] {
            let directory = project(
                &format!(
                    "build-bom-config-{name}-{}",
                    args[0].trim_start_matches('-')
                ),
                &[("a.ts", DEFAULT_SOURCE)],
            );
            fs::write(directory.join("tsconfig.json"), &bytes).unwrap();
            let output = tsover(&[args, &["--pretty", "false"]].concat(), &directory);
            assert_eq!(
                (output.code, output.stdout.as_str()),
                (0, ""),
                "{name} {args:?}"
            );
            assert!(directory.join("out/a.js").is_file(), "{name} {args:?}");
        }
    }
}

/// Build info is written like the compiler writes it: never over a file
/// without write permission, and through a link to where the link points.
#[test]
fn build_info_keeps_its_permissions_and_links() {
    let files = [
        ("tsconfig.json", options_with(r#", "incremental": true"#)),
        ("a.ts", DEFAULT_SOURCE.to_string()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
    let edit = |directory: &std::path::Path| {
        fs::write(
            directory.join("a.ts"),
            format!("{DEFAULT_SOURCE}export const y = 2;\n"),
        )
        .unwrap();
    };

    let directory = project("build-info-read-only", &files);
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let build_info = directory.join("out/tsconfig.tsbuildinfo");
    let mut permissions = fs::metadata(&build_info).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&build_info, permissions).unwrap();
    edit(&directory);
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    let after = fs::metadata(&build_info).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut permissions = after.clone();
        permissions.set_readonly(false);
        fs::set_permissions(&build_info, permissions).unwrap();
    }
    assert!(after.readonly());
    assert_eq!(output.code, 2, "{}", output.stdout);
    assert!(output.stdout.contains("TS5033"), "{}", output.stdout);

    if !can_link() {
        return;
    }
    let directory = project("build-info-linked", &files);
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let target = directory.join("cache.tsbuildinfo");
    fs::rename(build_info_path(&directory), &target).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, build_info_path(&directory)).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&target, build_info_path(&directory)).unwrap();
    edit(&directory);
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let link = fs::symlink_metadata(build_info_path(&directory)).unwrap();
    assert!(link.file_type().is_symlink());
    let text = fs::read_to_string(&target).unwrap();
    assert!(text.contains("+tsover") && text.contains("a.ts"), "{text}");
}

fn build_info_path(directory: &std::path::Path) -> std::path::PathBuf {
    directory.join("out/tsconfig.tsbuildinfo")
}

/// Build info the compiler cannot read, older or empty, is a private file
/// of a status query too: a verbose build marks what it writes.
#[test]
fn verbose_builds_mark_build_info_that_was_unreadable() {
    let config = options_with(r#", "incremental": true"#);
    let directory = project(
        "build-verbose-old-build-info",
        &[
            ("x/tsconfig.json", &config),
            ("x/a.ts", DEFAULT_SOURCE),
            ("y/tsconfig.json", &config),
            ("y/a.ts", DEFAULT_SOURCE),
            ("x/out/tsconfig.tsbuildinfo", ""),
        ],
    );
    let output = tsover(
        &["-b", "x", "y", "--verbose", "--rewriteOperators"],
        &directory,
    );
    assert_eq!(output.code, 0, "{}", output.stdout);
    let text = fs::read_to_string(directory.join("x/out/tsconfig.tsbuildinfo")).unwrap();
    assert!(text.contains("+tsover-rewriteOperators"), "{text}");
    // The stock compiler takes none of it for its own and rebuilds.
    let stock = run(&stock_tsc(), &["-b", "x", "--listEmittedFiles"], &directory);
    assert!(stock.stdout.contains("x/out/a.js"), "{}", stock.stdout);
    let text = fs::read_to_string(directory.join("x/out/a.js")).unwrap();
    assert!(text.contains("one + 2"), "{text}");
}

/// Status queries read configs that name absolute paths the way the build
/// does.
#[test]
fn status_queries_follow_absolute_paths_in_configs() {
    let directory = scratch("build-absolute-paths");
    let absolute = |name: &str| {
        serde_json::Value::String(directory.join(name).to_string_lossy().into_owned()).to_string()
    };
    let config = options_with(&format!(
        r#", "incremental": true, "tsBuildInfoFile": {}"#,
        absolute("cache/meta")
    ))
    .replace(
        r#""outDir": "out""#,
        &format!(r#""outDir": {}"#, absolute("out")),
    );
    write_files(
        &directory,
        &[("tsconfig.json", &config), ("a.ts", DEFAULT_SOURCE)],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let dry = tsover(&["-b", "--dry", "--verbose"], &directory);
    assert!(dry.stdout.contains("is up to date"), "{}", dry.stdout);
    let output = tsover(&["-b", "--verbose", "--listEmittedFiles"], &directory);
    assert!(output.stdout.contains("is up to date"), "{}", output.stdout);
    assert!(!output.stdout.contains("TSFILE"), "{}", output.stdout);
}

/// Views of status queries that a process left behind go with the next
/// query, and terminating a query leaves none once their removal ends.
#[cfg(unix)]
#[test]
fn status_views_never_stay_behind() {
    let directory = project(
        "build-view-cleanup",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    for index in 0..1200 {
        fs::write(directory.join(format!("note{index}.txt")), "").unwrap();
    }
    let temporary = scratch("build-view-cleanup-tmp");
    let views = || {
        fs::read_dir(&temporary)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tsover-view-")
            })
            .count()
    };
    // A view goes in a process of its own after tsover exits.
    let gone = || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while views() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        views()
    };
    // Left by a process that is gone: its lock is free.
    let abandoned = temporary.join("tsover-view-1-0-0");
    fs::create_dir_all(abandoned.join("root/somewhere")).unwrap();
    fs::write(abandoned.join("lock"), "").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    fs::File::open(&abandoned)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let dry = |directory: &std::path::Path| {
        Command::new(BINARY)
            .args(["tsc", "-b", "--dry"])
            .current_dir(directory)
            .env("TMPDIR", &temporary)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    assert!(dry(&directory).wait().unwrap().success());
    assert_eq!(gone(), 0);

    for delay in [100, 200, 300] {
        let mut child = dry(&directory);
        std::thread::sleep(std::time::Duration::from_millis(delay));
        run(Path::new("kill"), &[&child.id().to_string()], &directory);
        child.wait().unwrap();
        assert_eq!(gone(), 0, "terminated after {delay} ms");
    }
}

/// Two builds in different modes at once leave outputs of one mode, under
/// build info of that mode.
#[test]
fn concurrent_builds_leave_one_mode() {
    let mut files = vec![(
        "tsconfig.json".to_string(),
        options_with(r#", "incremental": true"#),
    )];
    for index in 0..40 {
        files.push((format!("a{index}.ts"), DEFAULT_SOURCE.to_string()));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    for round in 0..3 {
        let directory = project(&format!("build-concurrent-{round}"), &files);
        let start = |extra: &[&str]| {
            Command::new(BINARY)
                .args(["tsc", "-b", "--force"])
                .args(extra)
                .current_dir(&directory)
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut plain = start(&[]);
        let mut rewriting = start(&["--rewriteOperators"]);
        assert!(plain.wait().unwrap().success());
        assert!(rewriting.wait().unwrap().success());
        let output = tsover(&["-b", "--rewriteOperators"], &directory);
        assert_eq!(output.code, 0, "{}", output.stdout);
        for index in 0..40 {
            let text = fs::read_to_string(directory.join(format!("out/a{index}.js"))).unwrap();
            assert!(
                text.contains("__tsover_add(one, 2)"),
                "round {round}, a{index}: {text}"
            );
        }
    }
}

// --- The stock compiler first -------------------------------------------------

/// A project in `app` whose only scopes are in a file of it outside its
/// directory, so that nothing tells before a compilation that it needs
/// tsover. The stock compiler reports the overloaded operators there
/// as errors.
fn scope_outside_the_project(name: &str, composite: bool) -> PathBuf {
    let vec = fs::read_to_string(fixture("build").join("vec/index.ts")).unwrap();
    let kind = if composite {
        "composite"
    } else {
        "incremental"
    };
    let config = format!(
        r#"{{ "compilerOptions": {{ "target": "ES2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "strict": true, "skipLibCheck": true, "types": [], "rootDir": "..", "outDir": "../out", "declaration": true, "{kind}": true }}, "files": ["main.ts", "../lib/vec.ts"] }}"#
    );
    project(
        name,
        &[
            ("app/tsconfig.json", &config),
            (
                "app/main.ts",
                "import { Vec2f, double } from '../lib/vec.js';\nexport const doubled: Vec2f = double(new Vec2f(1, 2));\n",
            ),
            ("lib/vec.ts", &vec),
        ],
    )
}

fn assert_compiled_by_tsover(output: &Run, directory: &Path) {
    assert_eq!(
        (output.code, output.stdout.as_str()),
        (0, ""),
        "{}",
        output.stderr
    );
    let build_info = fs::read_to_string(directory.join("out/app/tsconfig.tsbuildinfo")).unwrap();
    assert!(build_info.contains("+tsover"), "{build_info}");
    let declarations = fs::read_to_string(directory.join("out/lib/vec.d.ts")).unwrap();
    assert!(
        declarations.contains("export declare function double(v: Vec2f): Vec2f;"),
        "{declarations}"
    );
}

#[test]
fn a_scope_found_only_by_compiling_is_never_reported_by_the_stock_compiler() {
    let directory = scope_outside_the_project("front-door-compile", false);
    let output = tsover(&["-p", "app"], &directory);
    assert_compiled_by_tsover(&output, &directory);
    let again = tsover(&["-p", "app"], &directory);
    assert_eq!((again.code, again.stdout.as_str()), (0, ""));

    let directory = scope_outside_the_project("front-door-build", true);
    let output = tsover(&["-b", "app"], &directory);
    assert_compiled_by_tsover(&output, &directory);
    let again = tsover(&["-b", "app", "--verbose"], &directory);
    assert!(again.stdout.contains("is up to date"), "{}", again.stdout);
}

#[test]
fn a_scope_added_to_a_plain_project_is_taken_over() {
    let plain = "const one: any = 1;\nexport const x = one + 2;\n";
    for (name, args) in [
        ("front-door-added-compile", &["-p", "."][..]),
        ("front-door-added-build", &["-b"]),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with(r#", "incremental": true"#)),
                ("a.ts", plain),
            ],
        );
        // Twice, so that the second run finds the build info it found plain.
        for _ in 0..2 {
            assert_eq!(tsover(args, &directory).code, 0);
        }
        let build_info = directory.join("out/tsconfig.tsbuildinfo");
        assert!(!fs::read_to_string(&build_info).unwrap().contains("+tsover"));
        fs::write(
            directory.join("a.ts"),
            "'use tsover';\nimport { Operator } from 'tsover-runtime';\ntype N = number & { [Operator.plus](a: N, b: number): string };\ndeclare const n: N;\nexport const x: string = n + 1;\n",
        )
        .unwrap();
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{name}");
        assert!(
            fs::read_to_string(&build_info).unwrap().contains("+tsover"),
            "{name}"
        );
    }
}

#[test]
fn a_plain_program_handed_to_the_stock_compiler_invalidates_tsovers_build_info() {
    let config = options_with(
        r#", "incremental": true, "declaration": true, "sourceMap": true, "declarationMap": true, "inlineSources": true"#,
    );
    for (name, plain_args) in [
        (
            "handover-not-incremental",
            &["-p", ".", "--incremental", "false"][..],
        ),
        (
            "handover-other-build-info",
            &["-p", ".", "--tsBuildInfoFile", "other.tsbuildinfo"],
        ),
    ] {
        let directory = project(
            name,
            &[("tsconfig.json", &config), ("a.ts", DEFAULT_SOURCE)],
        );
        assert_eq!(tsover(&["-b", "--rewriteOperators"], &directory).code, 0);
        fs::write(directory.join("a.ts"), "export const x = \"plain\";\n").unwrap();
        let output = tsover(plain_args, &directory);
        assert_eq!(output.code, 0, "{name}: {}", output.stdout);
        fs::write(directory.join("a.ts"), DEFAULT_SOURCE).unwrap();
        let output = tsover(
            &["-b", "--rewriteOperators", "--listEmittedFiles"],
            &directory,
        );
        assert_eq!(output.code, 0, "{name}: {}", output.stdout);
        let javascript = fs::read_to_string(directory.join("out/a.js")).unwrap();
        assert!(
            javascript.contains("__tsover_add(one, 2)"),
            "{name}: {javascript}"
        );
        let declarations = fs::read_to_string(directory.join("out/a.d.ts")).unwrap();
        assert!(declarations.contains("x: any"), "{name}: {declarations}");
    }
}

#[test]
fn a_response_file_starting_with_build_is_not_build_mode() {
    let files = [
        ("tsconfig.json", options_with(r#", "incremental": true"#)),
        (
            "a.ts",
            "const one: any = 1;\nexport const x = one + 2;\n".to_string(),
        ),
        ("args", "-b --clean\n".to_string()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
    let (stock_dir, ours_dir) = same_as_stock_for("response-build-first", &files, &["-b"]);
    let stock = run(&stock_tsc(), &["@args"], &stock_dir);
    let ours = tsover(&["@args"], &ours_dir);
    assert_ne!(stock.code, 0, "{}", stock.stdout);
    assert_eq!((ours.code, &ours.stdout), (stock.code, &stock.stdout));
    assert!(ours_dir.join("out/a.js").is_file());
    assert!(ours_dir.join("out/tsconfig.tsbuildinfo").is_file());
}

#[test]
fn a_build_without_javascript_keeps_the_mode_of_the_javascript_there() {
    for (name, quiet) in [
        ("modes-no-emit", &["--noEmit"][..]),
        (
            "modes-declarations-only",
            &["--declaration", "--emitDeclarationOnly"],
        ),
    ] {
        // Not incremental: its build info records no pending output.
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with("")),
                ("a.ts", DEFAULT_SOURCE),
            ],
        );
        for (first, then, expected) in [
            (true, false, "one + 2"),
            (false, true, "__tsover_add(one, 2)"),
        ] {
            let with_mode = |rewrite: bool, extra: &[&str]| {
                let mut args = vec!["-b"];
                args.extend_from_slice(extra);
                if rewrite {
                    args.push("--rewriteOperators");
                }
                let output = tsover(&args, &directory);
                assert_eq!(output.code, 0, "{name} {args:?}: {}", output.stdout);
                output
            };
            with_mode(first, &["--force"]);
            with_mode(then, quiet);
            let output = with_mode(then, &["--listEmittedFiles"]);
            let javascript = fs::read_to_string(directory.join("out/a.js")).unwrap();
            assert!(
                javascript.contains(expected),
                "{name}, {first} then {then}: {}{javascript}",
                output.stdout
            );
        }
    }
}

#[test]
fn helpers_that_cannot_be_bound_are_errors_before_anything_is_written() {
    let source = "'use tsover';\nexport const __tsover_add = 1;\nconst one: any = 1;\nexport const x = one + 2;\n";
    for (name, extra, args) in [
        (
            "binding-compile-no-emit-on-error",
            r#", "noEmitOnError": true"#,
            &["-p", "."][..],
        ),
        (
            "binding-build-no-emit-on-error",
            r#", "noEmitOnError": true"#,
            &["-b"],
        ),
        ("binding-build", "", &["-b"]),
    ] {
        let directory = project(
            name,
            &[
                (
                    "tsconfig.json",
                    &options_with(&format!(
                        r#", "declaration": true, "sourceMap": true{extra}"#
                    )),
                ),
                ("a.ts", source),
                ("b.ts", "export const b = 1;\n"),
            ],
        );
        let mut all = args.to_vec();
        all.push("--rewriteOperators");
        let output = tsover(&all, &directory);
        assert_ne!(output.code, 0, "{name}");
        assert!(
            output.stdout.contains("TS95197"),
            "{name}: {}",
            output.stdout
        );
        assert!(
            !output.stdout.contains("TS5033"),
            "{name}: {}",
            output.stdout
        );
        let written: Vec<String> = fs::read_dir(directory.join("out"))
            .map(|entries| {
                let mut names: Vec<String> = entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.ends_with(".tsbuildinfo"))
                    .collect();
                names.sort();
                names
            })
            .unwrap_or_default();
        if extra.is_empty() {
            // Everything but the file that cannot be bound, and its map.
            assert_eq!(written, ["a.d.ts", "b.d.ts", "b.js", "b.js.map"], "{name}");
        } else {
            assert!(written.is_empty(), "{name}: {written:?}");
        }
        // The error is reported again next time.
        let again = tsover(&all, &directory);
        assert!(again.stdout.contains("TS95197"), "{name}: {}", again.stdout);
    }
}

/// Two writers at once leave either one's outputs, never build info that
/// calls a mix of both current.
#[test]
fn concurrent_writers_never_leave_mixed_outputs_current() {
    let mut files = vec![(
        "tsconfig.json".to_string(),
        options_with(r#", "incremental": true"#),
    )];
    for index in 0..121 {
        files.push((format!("f{index}.ts"), DEFAULT_SOURCE.to_string()));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let directory = project("concurrent-writers", &files);
    let temporary = |name: &str| {
        let path = directory.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    };
    // The same directory under another spelling, where the file system
    // ignores case.
    let upper = directory.with_file_name("CONCURRENT-WRITERS");
    let other_spelling = if upper.is_dir() {
        upper
    } else {
        directory.clone()
    };
    let races: [(&[&str], &Path, &[&str], &Path); 3] = [
        (
            &["-b", "--force"],
            &directory,
            &["-p", ".", "--rootDir", ".", "--rewriteOperators"],
            &directory,
        ),
        (
            &["-b", "--force"],
            &directory,
            &["-b", "--force", "--rewriteOperators"],
            &directory,
        ),
        (
            &["-b", "--force"],
            &directory,
            &["-b", "--force", "--rewriteOperators"],
            &other_spelling,
        ),
    ];
    for round in 0..2 {
        for (index, (first, first_dir, second, second_dir)) in races.iter().enumerate() {
            let spawn = |args: &[&str], cwd: &Path, tmp: &str| {
                Command::new(BINARY)
                    .arg("tsc")
                    .args(args)
                    .current_dir(cwd)
                    .env("TMPDIR", temporary(tmp))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            };
            let mut a = spawn(first, first_dir, "tmp-a");
            let mut b = spawn(second, second_dir, "tmp-b");
            assert!(a.wait().unwrap().success(), "round {round}, race {index}");
            assert!(b.wait().unwrap().success(), "round {round}, race {index}");
            let check = tsover(&["-b", "--listEmittedFiles"], &directory);
            if check.stdout.is_empty() {
                for index in 0..121 {
                    let javascript =
                        fs::read_to_string(directory.join(format!("out/f{index}.js"))).unwrap();
                    assert!(
                        !javascript.contains("__tsover_add"),
                        "round {round}, race {index}: f{index}.js is rewritten under ordinary build info"
                    );
                }
            }
        }
    }
}

/// Reports a project's own config asks for are printed the way the stock
/// compiler prints them, compiled or built, and keep the project
/// incremental. Those tsover cannot produce fail by name instead of going
/// silent.
#[test]
fn reports_a_config_asks_for_are_given_or_refused() {
    let configured = |name: &str, option: &str| {
        project(
            name,
            &[
                (
                    "tsconfig.json",
                    &options_with(&format!(r#", "incremental": true, {option}"#)),
                ),
                ("a.ts", DEFAULT_SOURCE),
            ],
        )
    };
    for option in ["listFiles", "listEmittedFiles", "explainFiles"] {
        let directory = configured(
            &format!("config-reports-{option}"),
            &format!(r#""{option}": true"#),
        );
        for args in [&["-p", "."][..], &["-b"]] {
            let _ = fs::remove_dir_all(directory.join("out"));
            let output = tsover(args, &directory);
            assert!(
                directory.join("out/tsconfig.tsbuildinfo").is_file(),
                "{option} {args:?}"
            );
            let _ = fs::remove_dir_all(directory.join("out"));
            let stock = run(&stock_tsc(), args, &directory);
            assert_eq!(
                (output.code, output.stdout.as_str()),
                (stock.code, stock.stdout.as_str()),
                "{option} {args:?}"
            );
        }
    }
    for (option, value, compiles) in [
        ("diagnostics", "true", true),
        ("extendedDiagnostics", "true", false),
        ("traceResolution", "true", false),
        ("generateTrace", r#""trace""#, false),
    ] {
        let directory = configured(
            &format!("config-reports-{option}"),
            &format!(r#""{option}": {value}"#),
        );
        let output = tsover(&["-p", "."], &directory);
        if compiles {
            assert_eq!(output.code, 0, "{option}: {}", output.stderr);
            assert!(
                output.stdout.contains("Files:"),
                "{option}: {}",
                output.stdout
            );
        } else {
            assert_eq!(output.code, 1, "{option}: {}", output.stdout);
            assert!(output
                .stderr
                .contains(&format!("--{option} is not available")));
        }
        // Stock `tsc -b` ignores a configured trace. A configured
        // `diagnostics` gets the statistics `-p` gives, for each project
        // that is built.
        let output = tsover(&["-b"], &directory);
        if option == "generateTrace" {
            assert_eq!(output.code, 0, "{option}: {}", output.stderr);
            assert!(!directory.join("trace").exists());
        } else if compiles {
            assert_eq!(output.code, 0, "{option}: {}", output.stderr);
            assert!(
                output.stdout.contains("Files:"),
                "{option}: {}",
                output.stdout
            );
            assert!(directory.join("out/a.js").is_file(), "{option}");
            let again = tsover(&["-b"], &directory);
            assert_eq!((again.code, again.stdout.as_str()), (0, ""), "{option}");
        } else {
            assert_eq!(output.code, 1, "{option}: {}", output.stdout);
            assert!(output
                .stderr
                .contains(&format!("--{option} is not available")));
        }
    }
}

/// Profiling an incremental compilation keeps its build info, and writes
/// one pair of profiles, as stock `tsc` does.
#[test]
fn profiling_an_incremental_compilation_keeps_build_info() {
    let directory = project(
        "profile-incremental",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let output = tsover(&["-p", ".", "--pprofDir", "profile"], &directory);
    assert_eq!(output.code, 0, "{}", output.stderr);
    assert!(directory.join("out/tsconfig.tsbuildinfo").is_file());
    let profiles = fs::read_dir(directory.join("profile")).unwrap().count();
    assert_eq!(profiles, 2, "{}", output.stdout);
    let output = tsover(&["-b", "--listEmittedFiles"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
}

/// Explaining files asks the stock compiler for the explanation, which must
/// not profile itself on top of the compilation.
#[test]
fn explaining_files_writes_one_pair_of_profiles() {
    let directory = project(
        "explain-profile",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    let output = tsover(
        &["-p", ".", "--explainFiles", "--pprofDir", "profile"],
        &directory,
    );
    assert_eq!(output.code, 0, "{}", output.stderr);
    let profiles = fs::read_dir(directory.join("profile")).unwrap().count();
    assert_eq!(profiles, 2, "{}", output.stdout);
}

/// The compiler's API reports in English only, so a program with operator
/// scopes fails for another `--locale` instead of ignoring it. A program
/// without scopes gets the stock compiler's translation.
#[test]
fn a_locale_other_than_english_fails_for_operator_scopes() {
    let error = "export const y: string = 1;\n";
    let scoped = project(
        "locale-scoped",
        &[
            ("tsconfig.json", &options_with("")),
            ("a.ts", &format!("{DEFAULT_SOURCE}{error}")),
        ],
    );
    for args in [&["-p", "."][..], &["-b"]] {
        for (locale, code) in [("pl", 1), ("en-US", 2), ("en", 2)] {
            let mut args = args.to_vec();
            args.extend(["--locale", locale]);
            let output = tsover(&args, &scoped);
            assert_eq!(output.code, code, "{args:?}: {}", output.stdout);
            assert_eq!(
                output.stderr.contains("--locale is not available"),
                locale == "pl",
                "{args:?}: {}",
                output.stderr
            );
        }
    }
    let plain = project(
        "locale-plain",
        &[("tsconfig.json", &options_with("")), ("a.ts", error)],
    );
    let args = ["-p", ".", "--locale", "pl"];
    let output = tsover(&args, &plain);
    let stock = run(&stock_tsc(), &args, &plain);
    assert_eq!(
        (output.code, output.stdout.as_str()),
        (stock.code, stock.stdout.as_str())
    );
}

/// A dependency's TypeScript source with an operator scope declares its
/// overloads like the program's own sources do, also when it is reached
/// through a workspace link the program keeps (`preserveSymlinks`).
#[test]
fn scopes_in_a_dependencys_sources_declare_their_overloads() {
    let library = "'use tsover';\nimport { Operator } from 'tsover-runtime';\ntype N = number & { [Operator.plus](lhs: N, rhs: number): string };\ndeclare const a: N;\nexport const x = a + 1;\n";
    let program = "import { x } from 'lib';\nexport const y: string = x;\n";
    let config = options_with(r#", "noEmit": true, "preserveSymlinks": true"#);
    let direct = project(
        "dependency-scope",
        &[
            ("tsconfig.json", &config),
            ("a.ts", program),
            ("node_modules/lib/package.json", r#"{ "name": "lib" }"#),
            ("node_modules/lib/index.ts", library),
        ],
    );
    let mut directories = vec![direct];
    if can_link() {
        let linked = project(
            "dependency-scope-linked",
            &[
                ("app/tsconfig.json", &config),
                ("app/a.ts", program),
                ("lib/package.json", r#"{ "name": "lib" }"#),
                ("lib/index.ts", library),
            ],
        );
        fs::create_dir_all(linked.join("app/node_modules")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../../lib", linked.join("app/node_modules/lib")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(linked.join("lib"), linked.join("app/node_modules/lib"))
            .unwrap();
        directories.push(linked.join("app"));
    }
    for directory in &directories {
        let stock = run(&stock_tsc(), &["-p", "."], directory);
        assert!(stock.stdout.contains("TS2322"), "{}", stock.stdout);
        for args in [&["-p", "."][..], &["-b"]] {
            let output = tsover(args, directory);
            assert_eq!(
                (output.code, output.stdout.as_str()),
                (0, ""),
                "{} {args:?}",
                directory.display()
            );
        }
    }
}

/// A status query tells the truth wherever the temporary directory is:
/// missing, read-only, or inside the project it looks at, where a view
/// would mirror itself. tsover's own state directory takes the view
/// instead.
#[test]
fn status_queries_hold_wherever_the_temporary_directory_is() {
    let directory = project(
        "status-temporary",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            ("a.ts", DEFAULT_SOURCE),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    let read_only = directory.join("read-only");
    fs::create_dir_all(&read_only).unwrap();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut temporaries = vec![directory.join("missing"), directory.clone()];
    #[cfg(unix)]
    {
        set_mode(&read_only, 0o555);
        if permissions_hold(&read_only) {
            temporaries.push(read_only.clone());
        }
    }
    for temporary in &temporaries {
        let mut child = Command::new(BINARY)
            .args(["tsc", "-b", "--dry", "--verbose"])
            .current_dir(&directory)
            .env("TMPDIR", temporary)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > std::time::Duration::from_secs(60) {
                kill_process(child.id());
                panic!(
                    "a status query with TMPDIR {} never ends",
                    temporary.display()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}: {stdout}", temporary.display());
        assert!(
            stdout.contains("is up to date") && !stdout.contains("would build"),
            "{}: {stdout}",
            temporary.display()
        );
    }
    #[cfg(unix)]
    set_mode(&read_only, 0o755);
}

/// A build reports the warnings about operators outside scopes where the
/// fork does, and in its order: by position within each file, though the
/// compiler meets a probe before the operator it probes. A warm build
/// reports them again.
#[test]
fn builds_get_the_forks_warnings_in_order() {
    let directory = probed_project("build-probed", r#", "incremental": true"#);
    for run in ["cold", "warm"] {
        let output = tsover(&["-b", "--pretty", "false"], &directory);
        assert_eq!(reported(&output.stdout), PROBED_REPORT, "{run}");
        assert_eq!(output.code, 2, "{run}");
    }
}

/// A build whose only findings are warnings fails like one with errors, as
/// the fork's does: with `noEmitOnError` only build info is written, and the
/// exit status is 1; otherwise everything is, and it is 2. A retry fails
/// the same way.
#[test]
fn a_build_with_only_warnings_fails() {
    for (no_emit_on_error, code, emitted) in [(true, 1, false), (false, 2, true)] {
        let directory = probed_project(
            &format!("build-probed-warnings-{no_emit_on_error}"),
            &format!(
                r#", "declaration": true, "incremental": true, "noEmitOnError": {no_emit_on_error}"#
            ),
        );
        let main = directory.join("main.ts");
        let text = fs::read_to_string(&main).unwrap();
        fs::write(&main, text.replace("c += a;\n", "")).unwrap();
        for _ in 0..2 {
            let output = tsover(&["-b", "--pretty", "false"], &directory);
            assert_eq!(reported(&output.stdout), PROBED_REPORT[..1]);
            assert_eq!(output.code, code, "{}", output.stdout);
            for file in ["out/main.js", "out/main.d.ts"] {
                assert_eq!(directory.join(file).is_file(), emitted, "{file}");
            }
            assert!(directory.join("out/tsconfig.tsbuildinfo").is_file());
        }
    }
}

/// A warning stops the projects that depend on its own, with
/// `--stopBuildOnErrors`, and the build fails, every time.
#[test]
fn a_warning_that_stops_a_build_fails_it() {
    let options = |extra: &str| options_with(&format!(r#", "composite": true{extra}"#));
    let directory = project(
        "build-warning-stops",
        &[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "y" }] }"#,
            ),
            ("x/tsconfig.json", &options("")),
            (
                "x/a.ts",
                "import { Operator } from 'tsover-runtime';\n\
                 export class V {\n  [Operator.plus](x: V, y: V): V { return x; }\n}\n\
                 const a = new V();\n\
                 export const s = a + 'x';\n",
            ),
            (
                "y/tsconfig.json",
                &options_with(r#", "composite": true"#).replacen(
                    '{',
                    r#"{ "references": [{ "path": "../x" }], "#,
                    1,
                ),
            ),
            ("y/a.ts", DEFAULT_SOURCE),
        ],
    );
    for _ in 0..2 {
        let output = tsover(
            &["-b", "--stopBuildOnErrors", "--pretty", "false"],
            &directory,
        );
        assert_eq!(reported(&output.stdout), ["x/a.ts(6,20): warning TS95198"]);
        assert_ne!(output.code, 0, "{}", output.stdout);
        assert!(!directory.join("y/out").exists());
    }
}

/// Errors stop the emit of their own project only, when one request builds
/// every project; the outputs it had stay as they were.
#[test]
fn errors_stop_the_emit_of_their_own_project() {
    let options = |name: &str| {
        options_with(&format!(
            r#", "composite": true, "noEmitOnError": true, "outDir": "../out/{name}""#
        ))
        .replace(r#""outDir": "out", "#, "")
    };
    let directory = project(
        "build-stopped-by-errors",
        &[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "a" }, { "path": "b" }] }"#,
            ),
            ("a/tsconfig.json", &options("a")),
            ("a/a.ts", DEFAULT_SOURCE),
            ("b/tsconfig.json", &options("b")),
            ("b/b.ts", DEFAULT_SOURCE),
        ],
    );
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));

    let broken = format!("{DEFAULT_SOURCE}export const y: string = 1;\n");
    fs::write(directory.join("a/a.ts"), &broken).unwrap();
    fs::write(directory.join("b/b.ts"), DEFAULT_SOURCE.replace("2", "3")).unwrap();
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!(output.code, 1, "{}", output.stdout);
    assert!(
        output.stdout.contains("a.ts(4,14): error TS2322"),
        "{}",
        output.stdout
    );
    let a = fs::read_to_string(directory.join("out/a/a.js")).unwrap();
    assert!(!a.contains("y ="), "{a}");
    let b = fs::read_to_string(directory.join("out/b/b.js")).unwrap();
    assert!(b.contains("one + 3"), "{b}");

    // Still stopped: its build info did not call the error current.
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!(output.code, 1, "{}", output.stdout);
    fs::write(directory.join("a/a.ts"), DEFAULT_SOURCE.replace("2", "4")).unwrap();
    let output = tsover(&["-b", "--pretty", "false"], &directory);
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    let a = fs::read_to_string(directory.join("out/a/a.js")).unwrap();
    assert!(a.contains("one + 4"), "{a}");
}

/// A compilation with options `tsc -b` does not take, whose outputs come
/// out as they are on disk, writes nothing and leaves the build info that
/// describes them current: the next build has nothing to do.
#[test]
fn a_compilation_that_changes_no_output_keeps_the_build() {
    for (name, flag) in [
        ("unchanged-unused", &["--noUnusedParameters"][..]),
        ("unchanged-returns", &["--noImplicitReturns", "true"]),
        ("unchanged-diagnostics", &["--diagnostics"]),
    ] {
        let directory = project(
            name,
            &[
                (
                    "tsconfig.json",
                    &options_with(r#", "incremental": true, "declaration": true"#),
                ),
                ("a.ts", DEFAULT_SOURCE),
            ],
        );
        assert_eq!(tsover(&["-b"], &directory).code, 0, "{name}");
        let javascript = directory.join("out/a.js");
        let modified = fs::metadata(&javascript).unwrap().modified().unwrap();
        let output = tsover(&[&["-p", "."], flag].concat(), &directory);
        assert_eq!(output.code, 0, "{name}: {}", output.stdout);
        assert_eq!(
            fs::metadata(&javascript).unwrap().modified().unwrap(),
            modified,
            "{name}"
        );
        let output = tsover(&["-b", "--listEmittedFiles"], &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{name}");
    }
}

/// Options `tsc -b` does not take, given as the config gives them, leave an
/// incremental project to its build info: an up-to-date one emits nothing,
/// as with the stock compiler.
#[test]
fn options_that_repeat_the_config_keep_a_compilation_incremental() {
    let directory = project(
        "repeated-options",
        &[
            ("tsconfig.json", &options_with(r#", "incremental": true"#)),
            // `??=` is downleveled before ES2021.
            (
                "a.ts",
                &format!("{DEFAULT_SOURCE}export let y: number | undefined;\ny ??= 1;\n"),
            ),
        ],
    );
    assert_eq!(tsover(&["-b"], &directory).code, 0);
    for flags in [&["--strict"][..], &["--target", "es2022", "--skipLibCheck"]] {
        let output = tsover(
            &[&["-p", ".", "--listEmittedFiles"], flags].concat(),
            &directory,
        );
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{flags:?}");
    }
    // Another value is no repeat: what it changes is written.
    let output = tsover(
        &["-p", ".", "--listEmittedFiles", "--target", "es2020"],
        &directory,
    );
    assert!(output.stdout.contains("TSFILE"), "{}", output.stdout);
}

/// A scoped build that fails writes the build info that holds its errors,
/// as the fork's does, so that a retry has nothing to write; a sibling
/// that succeeded is written too.
#[test]
fn a_failed_build_keeps_its_errors_in_build_info() {
    const FAILING: &str = "'use tsover'; import {Operator} from 'tsover-runtime'; type N=number & {[Operator.plus](a:N,b:number):string}; declare const a:N; export const x=a+1; export const y:number=x;\n";
    let options = |name: &str| {
        options_with(&format!(
            r#", "composite": true, "noEmitOnError": true, "outDir": "../out/{name}""#
        ))
        .replace(r#""outDir": "out", "#, "")
    };
    let directory = project(
        "build-failed-keeps-errors",
        &[
            (
                "tsconfig.json",
                r#"{ "files": [], "references": [{ "path": "a" }, { "path": "b" }] }"#,
            ),
            ("a/tsconfig.json", &options("a")),
            ("a/a.ts", FAILING),
            ("b/tsconfig.json", &options("b")),
            ("b/b.ts", DEFAULT_SOURCE),
        ],
    );
    let args = ["-b", "--listEmittedFiles", "--pretty", "false"];
    let first = tsover(&args, &directory);
    assert_eq!(first.code, 1, "{}", first.stdout);
    assert!(first.stdout.contains("error TS2322"), "{}", first.stdout);
    assert!(directory.join("out/a/tsconfig.tsbuildinfo").is_file());
    assert!(!directory.join("out/a/a.js").exists());
    assert!(directory.join("out/b/b.js").is_file());
    let retry = tsover(&args, &directory);
    assert_eq!(retry.code, 1, "{}", retry.stdout);
    assert!(retry.stdout.contains("error TS2322"), "{}", retry.stdout);
    assert!(!retry.stdout.contains("TSFILE"), "{}", retry.stdout);
}

/// `tsover tsc <args>` in `directory`, with its state in `cache`.
fn tsover_with_cache(args: &[&str], directory: &Path, cache: &Path) -> Run {
    let output = Command::new(BINARY)
        .arg("tsc")
        .args(args)
        .current_dir(directory)
        .env("TSOVER_CACHE_DIR", cache)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// An overloaded sum, which the runtime rewrite calls a helper for.
const OVERLOADED: &str = "'use tsover'; import {Operator} from 'tsover-runtime'; type N=number & {[Operator.plus](a:N,b:number):string}; declare const a:N; export const x=a+1;\n";

/// Build info is trusted only where tsover noted, as it now reaches the
/// outputs, that it describes them: once a compilation replaced the
/// rewritten JavaScript, a build from a moved project or with its state
/// elsewhere builds again rather than keep it.
#[test]
fn replaced_outputs_are_built_again_from_anywhere() {
    let config = options_with(r#", "incremental": true, "declaration": true"#);
    let files = [("tsconfig.json", config.as_str()), ("a.ts", OVERLOADED)];
    let cache = scratch("build-ledger-anywhere-cache");
    let other_cache = scratch("build-ledger-anywhere-other-cache");
    let moved = scratch("build-ledger-anywhere-moved");
    for case in ["moved", "other state"] {
        let directory = project("build-ledger-anywhere", &files);
        let build = ["-b", "--rewriteOperators"];
        expect_success(&tsover_with_cache(&build, &directory, &cache));
        let javascript = directory.join("out/a.js");
        assert!(read(&javascript).contains("__tsover_add"));
        let compile = ["-p", ".", "--incremental", "false"];
        expect_success(&tsover_with_cache(&compile, &directory, &cache));
        assert!(!read(&javascript).contains("__tsover_add"));
        let (directory, cache) = match case {
            "moved" => {
                fs::remove_dir_all(&moved).unwrap();
                fs::rename(&directory, &moved).unwrap();
                (moved.clone(), cache.clone())
            }
            _ => (directory, other_cache.clone()),
        };
        expect_success(&tsover_with_cache(&build, &directory, &cache));
        assert!(
            read(&directory.join("out/a.js")).contains("__tsover_add"),
            "{case}"
        );
    }
}

/// Notes of an output directory reached through a link are the notes of
/// the directory itself, and notes that cannot be kept trust nothing.
#[cfg(unix)]
#[test]
fn the_ledger_holds_through_links_and_failures() {
    let options = |name: &str, out_dir: &str| {
        options_with(&format!(
            r#", "incremental": true, "rootDir": "..", "outDir": "../{out_dir}", "tsBuildInfoFile": "../out/{name}.tsbuildinfo""#
        ))
        .replace(r#""rootDir": ".", "outDir": "out", "#, "")
        .replacen('{', r#"{ "files": ["../a.ts"], "#, 1)
    };
    let x = options("x", "alias");
    let y = options("y", "out");
    let directory = project(
        "build-ledger-links",
        &[
            ("x/tsconfig.json", &x),
            ("y/tsconfig.json", &y),
            ("a.ts", OVERLOADED),
        ],
    );
    fs::create_dir_all(directory.join("out")).unwrap();
    std::os::unix::fs::symlink("out", directory.join("alias")).unwrap();
    let cache = scratch("build-ledger-links-cache");
    let javascript = directory.join("out/a.js");
    let run = |args: &[&str]| expect_success(&tsover_with_cache(args, &directory, &cache));
    run(&["-b", "y", "--rewriteOperators"]);
    assert!(read(&javascript).contains("__tsover_add"));
    run(&["-b", "x", "--force"]);
    assert!(!read(&javascript).contains("__tsover_add"));
    run(&["-b", "y", "--rewriteOperators"]);
    assert!(read(&javascript).contains("__tsover_add"), "through a link");

    // Notes that cannot be kept: a file where they go.
    let writers = cache.join("writers");
    fs::remove_dir_all(&writers).unwrap();
    fs::write(&writers, "").unwrap();
    let _ = tsover_with_cache(&["-b", "x", "--force"], &directory, &cache);
    run(&["-b", "y", "--rewriteOperators"]);
    assert!(read(&javascript).contains("__tsover_add"), "without notes");
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn expect_success(run: &Run) {
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
}

/// Directives apply where the user wrote them, as the fork applies them,
/// though the rewrite reports what is about an operator on another line:
/// in a compilation, in a build, and in a build again from its build info.
#[test]
fn directives_apply_to_the_text_as_written() {
    let cases = [
        // Above the right operand of a multi-line operator expression.
        (
            "directive-operand",
            "'use tsover';\nexport function f(n: number) {\n  return n *\n    // @ts-expect-error\n    's'.toUpperCase(\n    );\n}\n",
            &[][..],
        ),
        // Above a compound assignment whose value is on the next line.
        (
            "directive-compound",
            "'use tsover';\nexport function f(o: { v: number }) {\n  // @ts-expect-error\n  o.v +=\n    's';\n}\n",
            &[],
        ),
        // Above the value of a compound assignment: the error is the
        // target's, on the line above, which no directive covers.
        (
            "directive-value",
            "'use tsover';\nexport const o = { x: 1 };\no.x +=\n// @ts-ignore\n\"bad\";\n",
            &["x.ts(3,1): error TS2322"],
        ),
        (
            "directive-value-expected",
            "'use tsover';\nexport const o = { x: 1 };\no.x +=\n// @ts-expect-error\n\"bad\";\n",
            &["x.ts(3,1): error TS2322", "x.ts(4,1): error TS2578"],
        ),
    ];
    for (name, source, expected) in cases {
        for incremental in [false, true] {
            let extra = match incremental {
                true => r#", "incremental": true"#,
                false => "",
            };
            let directory = project(
                &format!("{name}-{incremental}"),
                &[("tsconfig.json", &options_with(extra)), ("x.ts", source)],
            );
            for args in [&["-p", "."][..], &["-b"], &["-b"]] {
                let mut args = args.to_vec();
                args.extend(["--pretty", "false"]);
                let output = tsover(&args, &directory);
                assert_eq!(reported(&output.stdout), expected, "{name} {args:?}");
                assert_eq!(output.code == 0, expected.is_empty(), "{name} {args:?}");
            }
        }
    }
}

/// A directive in a checked rewrite takes away no diagnostic but the ones it
/// covers: an error in a declaration elsewhere in the file is still
/// reported, by builds and incremental compilations, on every run.
#[test]
fn directives_leave_declaration_errors_alone() {
    let source = "'use tsover';\nexport const x=Number(1)+2;\n// @ts-expect-error\nconst z:string=1;\nexport const fail = class {private x = 1};\n";
    for (args, incremental) in [(&["-b"][..], false), (&["-p", "."], true)] {
        let name = format!("directives-declaration{}", args[0]);
        let directory = project(
            &name,
            &[
                (
                    "tsconfig.json",
                    &options_with(&format!(
                        r#", "declaration": true, "noEmitOnError": true, "incremental": {incremental}"#
                    )),
                ),
                ("a.ts", source),
            ],
        );
        for _ in 0..2 {
            let run = tsover(args, &directory);
            assert!(
                run.stdout.contains("a.ts(5,14): error TS4094"),
                "{name}: {}{}",
                run.stdout,
                run.stderr
            );
            assert_ne!(run.code, 0, "{name}");
        }
    }
}

/// An error tsover finds under the directives of the text as written, which
/// a directive hid from the compiler in the checked rewrite, keeps a
/// project with `noEmitOnError` from emitting, as the fork does.
#[test]
fn an_error_a_directive_hid_from_the_compiler_stops_the_emit() {
    let source = "'use tsover';\nexport const o = { x: 1 };\no.x +=\n// @ts-ignore\n\"bad\";\n";
    for (args, incremental) in [(&["-b"][..], false), (&["-p", "."], true)] {
        let name = format!("directives-revealed{}", args[0]);
        let directory = project(
            &name,
            &[
                (
                    "tsconfig.json",
                    &options_with(&format!(
                        r#", "declaration": true, "noEmitOnError": true, "incremental": {incremental}"#
                    )),
                ),
                ("a.ts", source),
            ],
        );
        for _ in 0..2 {
            let run = tsover(args, &directory);
            assert!(
                run.stdout.contains("a.ts(3,1): error TS2322"),
                "{name}: {}{}",
                run.stdout,
                run.stderr
            );
            assert_eq!(run.code, 1, "{name}");
            assert!(!directory.join("out/a.js").exists(), "{name}");
            assert!(!directory.join("out/a.d.ts").exists(), "{name}");
        }
    }
}

/// What `-b y --rewriteOperators` writes for `a.ts` in the projects of
/// [`shared_outputs_rewritten_by_another_writer_are_built_again`].
fn shared_javascript(directory: &Path) -> String {
    let text = fs::read_to_string(directory.join("out/src/a.js")).unwrap();
    text.lines().last().unwrap_or_default().to_string()
}

/// Two projects that emit the same file into one place: one with runtime
/// dispatch, one natively. Once the other writes it, by a build of its own
/// that imports it or names it, with another cache, by the stock compiler
/// or in a build that fails, the first is built again.
#[test]
fn shared_outputs_rewritten_by_another_writer_are_built_again() {
    for case in ["transitive", "named", "other-cache", "stock", "failed"] {
        let name = format!("shared-outputs-{case}");
        let directory = scratch(&name);
        let cache = scratch(&format!("{name}-cache"));
        let other_cache = scratch(&format!("{name}-other-cache"));
        for project in ["x", "y"] {
            let root = match case {
                "transitive" => format!("{project}.ts"),
                _ => "../src/a.ts".to_string(),
            };
            write_files(
                &directory.join(project),
                &[(
                    "tsconfig.json",
                    &format!(
                        r#"{{ "compilerOptions": {{ "types": [], "skipLibCheck": true, "lib": ["ES2022"], "module": "esnext", "moduleResolution": "bundler", "incremental": true, "rootDir": "..", "outDir": "../out", "tsBuildInfoFile": "../out/{project}.tsbuildinfo" }}, "files": ["{root}"] }}"#
                    ),
                )],
            );
            if case == "transitive" {
                write_files(
                    &directory.join(project),
                    &[(&format!("{project}.ts"), "export {x} from '../src/a';\n")],
                );
            }
        }
        write_files(&directory, &[("src/a.ts", OVERLOADED)]);
        let tsover_in = |cache: &Path, args: &[&str]| {
            let output = Command::new(BINARY)
                .arg("tsc")
                .args(args)
                .current_dir(&directory)
                .env("TSOVER_CACHE_DIR", cache)
                .output()
                .unwrap();
            output.status.code()
        };
        let y = ["-b", "y", "--rewriteOperators"];
        assert_eq!(tsover_in(&cache, &y), Some(0), "{name}");
        assert!(
            shared_javascript(&directory).contains("__tsover_add"),
            "{name}"
        );
        if case == "failed" {
            fs::create_dir(directory.join("out/x.tsbuildinfo")).unwrap();
        }
        match case {
            "other-cache" => assert_eq!(tsover_in(&other_cache, &["-b", "x", "--force"]), Some(0)),
            "stock" => {
                let status = Command::new(stock_tsc())
                    .args(["-b", "x", "--force"])
                    .current_dir(&directory)
                    .status()
                    .unwrap();
                assert!(status.success(), "{name}");
            }
            _ => {
                tsover_in(&cache, &["-b", "x", "--force"]);
            }
        }
        assert!(
            !shared_javascript(&directory).contains("__tsover_add"),
            "{name}"
        );
        assert_eq!(tsover_in(&cache, &y), Some(0), "{name}");
        assert!(
            shared_javascript(&directory).contains("__tsover_add"),
            "{name}: {}",
            shared_javascript(&directory)
        );
    }
}

/// An incremental compilation of a source replaced by a file with an older
/// modification time, which the compiler takes for unchanged, checks it
/// again, as the fork does, and rejects it.
#[test]
fn a_source_replaced_by_an_older_file_is_compiled_again() {
    let directory = project(
        "replaced-by-older",
        &[
            (
                "tsconfig.json",
                &options_with(
                    r#", "incremental": true, "declaration": true, "noEmitOnError": true"#,
                ),
            ),
            ("a.ts", OVERLOADED),
        ],
    );
    expect_success(&tsover(&["-p", "."], &directory));
    let replacement = directory.join("replacement");
    let failing = format!("{} export const y:number=x;\n", OVERLOADED.trim_end());
    fs::write(&replacement, failing).unwrap();
    let older = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(older)
        .unwrap();
    fs::rename(&replacement, directory.join("a.ts")).unwrap();
    for _ in 0..2 {
        let run = tsover(&["-p", ".", "--pretty", "false"], &directory);
        assert!(
            run.stdout.contains("a.ts(1,164): error TS2322"),
            "{}{}",
            run.stdout,
            run.stderr
        );
        assert_eq!(run.code, 1);
    }
}

/// Names only tsover declares, written in a program tsover compiles, are
/// errors as the stock compiler finds them, though tsover's checker knows
/// them: TS2304 on `__tsover_add`, unless a directive hides it. They stop
/// the emit of a project that emits nothing on errors, every time.
#[test]
fn names_only_tsover_declares_are_unknown_to_the_user() {
    let scoped = "'use tsover';\nexport const a = (x: number) => x + 1;\n";
    let named = "export const b = __tsover_add(1, 2);\nexport let c: __tsover_add;\n// @ts-expect-error\nexport const d = __tsover.x;\n";
    for (args, incremental) in [(&["-b"][..], false), (&["-p", "."], true)] {
        let name = format!("unbound-names{}", args[0]);
        let directory = project(
            &name,
            &[
                (
                    "tsconfig.json",
                    &options_with(&format!(
                        r#", "noEmitOnError": true, "incremental": {incremental}"#
                    )),
                ),
                ("a.ts", scoped),
                ("b.ts", named),
            ],
        );
        for _ in 0..2 {
            let run = tsover(args, &directory);
            let errors: Vec<&str> = run
                .stdout
                .lines()
                .filter(|line| line.contains("error"))
                .collect();
            assert_eq!(
                errors,
                [
                    "b.ts(1,18): error TS2304: Cannot find name '__tsover_add'.",
                    "b.ts(2,15): error TS2304: Cannot find name '__tsover_add'.",
                ],
                "{name}: {}{}",
                run.stdout,
                run.stderr
            );
            assert_eq!(run.code, 1, "{name}");
            assert!(!directory.join("out/b.js").exists(), "{name}");
        }
    }
}

/// Of two directives on one line, the compiler applies the last.
#[test]
fn two_directives_on_a_line_apply_like_the_compilers() {
    let (expect, ignore) = ("/* @ts-expect-error */", "/* @ts-ignore */");
    for (index, (directives, operation)) in [
        (format!("{expect} {ignore}"), "a +\n a;"),
        (format!("{ignore} {expect}"), "a +\n a;"),
        (format!("{expect} {ignore}"), "a +=\n \"x\";"),
        (format!("{ignore} {expect}"), "a +=\n \"x\";"),
        (format!("{ignore} {expect}"), "a + a;"),
    ]
    .into_iter()
    .enumerate()
    {
        let source = format!("'use tsover';\nexport let a = 1;\n{directives}\n{operation}\n");
        let config = options_with("");
        let files = [
            ("tsconfig.json", config.as_str()),
            ("x.ts", source.as_str()),
        ];
        same_as_stock_for(
            &format!("two-directives-{index}"),
            &files,
            &["--pretty", "false"],
        );
    }
}
