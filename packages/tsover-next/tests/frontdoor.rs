//! Who compiles is decided before anything is written: the stock compiler
//! writes only for programs known not to need tsover, with the command line
//! it was given, and tsover never deletes a file of the user's tree.
mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;

/// Valid for the stock compiler, an error under the overload: `x` is a
/// string there.
const B: &str = "'use tsover'; import {Operator} from 'tsover-runtime'; type N=number & {[Operator.plus](a:N,b:number):string}; declare const a:N; export const x=a+1; export const y:number=x;\n";
/// The same without the line that fails.
const A: &str = "'use tsover'; import {Operator} from 'tsover-runtime'; type N=number & {[Operator.plus](a:N,b:number):string}; declare const a:N; export const x=a+1;\n";
/// tsover's error for `B`.
const B_ERROR: &str = "a.ts(1,164): error TS2322";
const SCOPED_SUM: &str = "'use tsover'; export const x = (Number(1) as any) + 2;\n";
const PLAIN_SUM: &str = "export const x = Number(1) + 2;\n";

/// A project that starts plain, with `x` 42, and turns to `A` or `B`.
fn transition(name: &str, extra: &str) -> PathBuf {
    project(
        name,
        &[
            (
                "tsconfig.json",
                &options_with(&format!(
                    r#", "incremental": true, "declaration": true{extra}"#
                )),
            ),
            ("a.ts", "export const x=42;\n"),
        ],
    )
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn expect_code(run: &Run, code: i32) {
    assert_eq!(run.code, code, "{}{}", run.stdout, run.stderr);
}

#[test]
fn no_input_or_config_is_deleted_for_build_info_options() {
    for (name, extra) in [
        (
            "frontdoor-build-info-source",
            &["--tsBuildInfoFile", "a.ts"][..],
        ),
        (
            "frontdoor-build-info-config",
            &["--tsBuildInfoFile", "tsconfig.json"],
        ),
        (
            "frontdoor-build-info-notes",
            &["--tsBuildInfoFile", "notes.txt", "--incremental", "false"],
        ),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with("")),
                ("a.ts", SCOPED_SUM),
                ("notes.txt", "mine\n"),
            ],
        );
        let mut args = vec!["-p", "."];
        args.extend_from_slice(extra);
        expect_code(&tsover(&args, &directory), 0);
        assert_eq!(read(&directory.join("a.ts")), SCOPED_SUM);
        assert!(read(&directory.join("tsconfig.json")).contains("outDir"));
        assert_eq!(read(&directory.join("notes.txt")), "mine\n");
        assert!(directory.join("out/a.js").is_file());
    }
}

#[test]
fn a_compilation_skipped_for_errors_leaves_build_info_alone() {
    let directory = project(
        "frontdoor-build-info-kept",
        &[
            ("tsconfig.json", &options_with(r#", "noEmitOnError": true"#)),
            (
                "a.ts",
                "'use tsover'; export const x: string = Number(1) + 2;\n",
            ),
            ("out/tsconfig.tsbuildinfo", "{\"version\":\"7.1.2+tsover\"}"),
        ],
    );
    let run = tsover(&["-p", "."], &directory);
    expect_code(&run, 1);
    assert!(directory.join("out/tsconfig.tsbuildinfo").is_file());
}

/// A program that came to need tsover and fails under it keeps the outputs
/// of its last good compilation, as the fork leaves them.
#[test]
fn a_failed_takeover_keeps_the_last_good_outputs() {
    for (name, args) in [
        ("frontdoor-failed-p", &["-p", "."][..]),
        (
            "frontdoor-failed-p-listed",
            &["-p", ".", "--listEmittedFiles"],
        ),
        (
            "frontdoor-failed-p-unlisted",
            &["-p", ".", "--listEmittedFiles", "false"],
        ),
        ("frontdoor-failed-b", &["-b"]),
    ] {
        let directory = transition(name, r#", "noEmitOnError": true, "sourceMap": true"#);
        expect_code(&tsover(args, &directory), 0);
        fs::write(directory.join("a.ts"), B).unwrap();
        let run = tsover(args, &directory);
        assert_ne!(run.code, 0, "{name}");
        assert!(run.stdout.contains(B_ERROR), "{name}: {}", run.stdout);
        assert!(
            read(&directory.join("out/a.js")).contains("x = 42"),
            "{name}"
        );
        assert!(
            read(&directory.join("out/a.d.ts")).contains("x = 42"),
            "{name}"
        );
        assert!(directory.join("out/a.js.map").is_file(), "{name}");
        // And the next run is no different.
        let again = tsover(&["-p", "."], &directory);
        assert!(again.stdout.contains(B_ERROR), "{name}: {}", again.stdout);
        assert!(
            read(&directory.join("out/a.js")).contains("x = 42"),
            "{name}"
        );
    }
}

#[test]
fn a_failed_declaration_only_takeover_keeps_the_old_declaration() {
    let directory = transition("frontdoor-failed-declaration", r#", "noEmitOnError": true"#);
    expect_code(&tsover(&["-p", "."], &directory), 0);
    fs::write(directory.join("a.ts"), B).unwrap();
    let run = tsover(&["-p", ".", "--emitDeclarationOnly"], &directory);
    assert!(run.stdout.contains(B_ERROR), "{}", run.stdout);
    assert!(read(&directory.join("out/a.d.ts")).contains("x = 42"));
}

/// Reporting flags change what is printed, never who compiles.
#[test]
fn reporting_flags_do_not_hide_a_scope() {
    for (name, args) in [
        ("frontdoor-explain-b", &["-b", "--explainFiles"][..]),
        ("frontdoor-unlisted-b", &["-b", "--listFiles", "false"]),
        (
            "frontdoor-unlisted-p",
            &["-p", ".", "--listFiles", "true", "--listFiles", "false"],
        ),
    ] {
        let directory = transition(name, "");
        expect_code(&tsover(&["-b"], &directory), 0);
        fs::write(directory.join("a.ts"), B).unwrap();
        let run = tsover(args, &directory);
        assert!(run.stdout.contains(B_ERROR), "{name}: {}", run.stdout);
        let again = tsover(&["-b"], &directory);
        assert!(again.stdout.contains(B_ERROR), "{name}: {}", again.stdout);
    }
}

#[test]
fn a_configured_explanation_does_not_hide_a_scope() {
    let directory = transition("frontdoor-explain-configured", r#", "explainFiles": true"#);
    expect_code(&tsover(&["-p", "."], &directory), 0);
    fs::write(directory.join("a.ts"), B).unwrap();
    let run = tsover(&["-p", "."], &directory);
    assert!(run.stdout.contains(B_ERROR), "{}", run.stdout);
}

/// Stock build info names only the roots of a program, not the dependency
/// whose scope makes the program need tsover.
#[test]
fn a_scoped_dependency_behind_stock_build_info_is_found() {
    let directory = project(
        "frontdoor-root-only-build-info",
        &[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "target": "ES2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "skipLibCheck": true, "types": [], "rootDir": ".", "outDir": "out", "declaration": true }, "files": ["a.ts"] }"#,
            ),
            ("a.ts", "import {x} from 'lib';export const y:number=x;\n"),
            ("node_modules/lib/index.ts", A),
            (
                "node_modules/lib/package.json",
                r#"{"name":"lib","type":"module","exports":"./index.ts"}"#,
            ),
        ],
    );
    let seeded = run(&stock_tsc(), &["-b"], &directory);
    assert_eq!(seeded.code, 0, "{}", seeded.stdout);
    let run = tsover(&["-b", "--listEmittedFiles"], &directory);
    assert_ne!(run.code, 0, "{}", run.stdout);
    assert!(
        run.stdout.contains("a.ts(1,36): error TS2322"),
        "{}",
        run.stdout
    );
}

/// tsover's flag in a response file does not let the file's first word
/// become the command line's first.
#[test]
fn a_response_file_with_tsovers_flag_stays_one() {
    for (name, source) in [
        ("frontdoor-response-plain", PLAIN_SUM),
        ("frontdoor-response-scoped", SCOPED_SUM),
    ] {
        let directory = project(
            name,
            &[
                ("tsconfig.json", &options_with(r#", "incremental": true"#)),
                ("a.ts", source),
            ],
        );
        expect_code(&tsover(&["-b"], &directory), 0);
        for words in [
            "-b --clean --rewriteOperators false",
            "-b --clean --rewriteOperators",
        ] {
            fs::write(directory.join("args"), words).unwrap();
            let run = tsover(&["@args"], &directory);
            expect_code(&run, 1);
            assert!(run.stdout.contains("TS5093"), "{}", run.stdout);
            assert!(directory.join("out/a.js").is_file(), "{name}: {words}");
            assert!(directory.join("out/tsconfig.tsbuildinfo").is_file());
        }
    }
}

/// Two configs in different directories with one output directory: the
/// one built last decides what the outputs are, and the other's build info
/// does not call them its own.
#[test]
fn outputs_written_under_another_config_are_rebuilt() {
    let config = |name: &str| {
        format!(
            r#"{{ "compilerOptions": {{ "target": "ES2022", "module": "esnext", "lib": ["ES2022"], "types": [], "skipLibCheck": true, "incremental": true, "rootDir": "..", "outDir": "../out", "tsBuildInfoFile": "../out/{name}.tsbuildinfo" }}, "include": ["../*.ts"] }}"#
        )
    };
    let directory = project(
        "frontdoor-two-configs",
        &[
            ("a.ts", SCOPED_SUM),
            ("x/tsconfig.json", &config("x")),
            ("y/tsconfig.json", &config("y")),
        ],
    );
    let output = directory.join("out/a.js");
    expect_code(&tsover(&["-b", "y", "--rewriteOperators"], &directory), 0);
    assert!(read(&output).contains("__tsover_add"));
    expect_code(&tsover(&["-b", "x", "--force"], &directory), 0);
    assert!(!read(&output).contains("__tsover_add"));
    expect_code(&tsover(&["-b", "y", "--rewriteOperators"], &directory), 0);
    assert!(read(&output).contains("__tsover_add"), "{}", read(&output));
}

/// An option without its value takes nothing tsover adds for one: the
/// stock compiler's own error comes through, and nothing is written.
#[test]
fn a_missing_option_value_is_the_stock_compilers_error() {
    for option in ["--outDir", "--tsBuildInfoFile", "--declarationDir"] {
        let name = format!("frontdoor-missing-{}", option.trim_start_matches('-'));
        let directory = project(
            &name,
            &[
                (
                    "tsconfig.json",
                    &options_with(r#", "incremental": true, "declaration": true"#),
                ),
                ("a.ts", PLAIN_SUM),
            ],
        );
        let stock = run(&stock_tsc(), &["-p", ".", option], &directory);
        let run = tsover(&["-p", ".", option], &directory);
        assert_eq!(
            (run.code, &run.stdout),
            (stock.code, &stock.stdout),
            "{option}"
        );
        assert!(run.stdout.contains("TS6044"), "{}", run.stdout);
        assert!(!directory.join("--listFiles").exists());
        assert!(!directory.join("out").exists(), "{option}");
    }
}

/// A refused option leaves everything as it was, and writes no trace.
#[test]
fn a_refused_trace_changes_nothing() {
    let directory = transition("frontdoor-refused-trace", "");
    expect_code(&tsover(&["-p", "."], &directory), 0);
    let before = tree(&directory.join("out"));
    let build_info = read(&directory.join("out/tsconfig.tsbuildinfo"));
    fs::write(directory.join("a.ts"), A).unwrap();
    let profile = directory.join("profile");
    let run = tsover(
        &["-p", ".", "--generateTrace", profile.to_str().unwrap()],
        &directory,
    );
    expect_code(&run, 1);
    assert!(run.stderr.contains("--generateTrace"), "{}", run.stderr);
    assert!(!profile.exists());
    assert_eq!(tree(&directory.join("out")), before);
    assert_eq!(
        read(&directory.join("out/tsconfig.tsbuildinfo")),
        build_info
    );
}

/// Listings a config or a response file asks for are printed for a
/// program that does not need tsover, as the stock compiler prints them.
#[test]
fn configured_listings_come_through() {
    for (name, extra, args) in [
        (
            "frontdoor-listed-config-p",
            r#", "listEmittedFiles": true, "listFiles": true"#,
            &["-p", "."][..],
        ),
        (
            "frontdoor-listed-config-b",
            r#", "listEmittedFiles": true, "listFiles": true"#,
            &["-b"],
        ),
        ("frontdoor-listed-response-p", "", &["-p", ".", "@options"]),
        ("frontdoor-listed-response-b", "", &["-b", "@options"]),
    ] {
        let files = [
            ("tsconfig.json", options_with(extra)),
            ("a.ts", PLAIN_SUM.to_string()),
            ("options", "--listEmittedFiles --listFiles".to_string()),
        ];
        let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
        let directory = project(name, &files);
        let run = tsover(args, &directory);
        expect_code(&run, 0);
        assert!(run.stdout.contains("TSFILE: "), "{name}: {}", run.stdout);
        assert!(run.stdout.contains("/a.ts"), "{name}: {}", run.stdout);
    }
}

/// On Unix the stock compiler takes tsover's place: stopping tsover stops
/// it, and nothing is written once tsover is gone.
#[cfg(unix)]
#[test]
fn stopping_tsover_stops_the_stock_compiler() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut files = vec![("tsconfig.json".to_string(), options_with(""))];
    for index in 0..800 {
        let text: String = (0..340)
            .map(|line| format!("export const f{line} = {line};\n"))
            .collect();
        files.push((format!("f{index}.ts"), text));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let directory = project("frontdoor-stopped", &files);
    // Once, so that the program is known not to need tsover.
    expect_code(&tsover(&["-p", "."], &directory), 0);
    fs::remove_dir_all(directory.join("out")).unwrap();
    let mut child = Command::new(BINARY)
        .args(["tsc", "-p", "."])
        .current_dir(&directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stock = stock_tsc();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let command = Command::new("ps")
            .args(["-o", "comm=", "-p", &child.id().to_string()])
            .output()
            .unwrap();
        let command = String::from_utf8_lossy(&command.stdout).trim().to_string();
        let is_stock = !command.is_empty()
            && stock.ends_with(Path::new(&command).file_name().unwrap_or_default());
        if is_stock || !child_processes(child.id()).is_empty() || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(10));
    kill_process(child.id());
    child.wait().unwrap();
    let count = || {
        fs::read_dir(directory.join("out"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    };
    let at_exit = count();
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(count(), at_exit, "outputs written after tsover was stopped");
}

/// An output that is a link stays one, and what it links to gets the
/// outputs, as the stock compiler writes them.
#[cfg(unix)]
#[test]
fn linked_outputs_stay_links() {
    let directory = transition("frontdoor-linked", r#", "noEmitOnError": true"#);
    fs::create_dir_all(directory.join("out")).unwrap();
    std::os::unix::fs::symlink("../last.js", directory.join("out/a.js")).unwrap();
    expect_code(&tsover(&["-p", "."], &directory), 0);
    for (source, expected) in [(B, "x = 42"), (A, "a + 1")] {
        fs::write(directory.join("a.ts"), source).unwrap();
        tsover(&["-p", "."], &directory);
        let link = fs::symlink_metadata(directory.join("out/a.js")).unwrap();
        assert!(link.file_type().is_symlink());
        let text = read(&directory.join("last.js"));
        assert!(text.contains(expected), "{text}");
    }
}

/// Imports `x` of the package `lib` as a number: an error once `lib` is
/// [`A`], where `x` is a string.
const LIB_USER: &str = "import {x} from 'lib';export const y:number=x;\n";
const LIB_USER_ERROR: &str = "a.ts(1,36): error TS2322";
const FORTY_TWO: &str = "export const x=42;\n";

/// The compiler options of these projects, with `extra` and `rootDir`.
fn decided_options(root_dir: &str, extra: &str) -> String {
    format!(
        r#""compilerOptions": {{ "target": "ES2022", "module": "esnext", "moduleResolution": "bundler", "lib": ["ES2022"], "strict": true, "skipLibCheck": true, "types": [], "rootDir": "{root_dir}", "outDir": "out", "declaration": true{extra} }}"#
    )
}

/// A program found not to need tsover is decided again, in compilations
/// and builds, once anything the compiler looked at to make it changed:
/// `change` turns the tree of `files` into one that fails with `error`,
/// which every run after reports. The project is the tree's own, or that of
/// its directory `p` when it has one.
fn decided_again(name: &str, files: &[(&str, &str)], change: impl Fn(&Path), error: &str) {
    for args in [
        &["-p", ".", "--pretty", "false"][..],
        &["-b", "--pretty", "false"],
    ] {
        let root = project(&format!("{name}{}", args[0]), files);
        let directory = match root.join("p").is_dir() {
            true => root.join("p"),
            false => root.clone(),
        };
        for _ in 0..2 {
            expect_code(&tsover(args, &directory), 0);
        }
        change(&root);
        for _ in 0..2 {
            let run = tsover(args, &directory);
            assert!(
                run.stdout.contains(error),
                "{name} {args:?}: {}",
                run.stdout
            );
            assert_ne!(run.code, 0, "{name} {args:?}");
        }
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn a_new_file_in_a_hidden_include_is_decided_again() {
    let config = format!(
        r#"{{ {}, "files": ["a.ts"], "include": [".generated/**/*.ts"] }}"#,
        decided_options(".", "")
    );
    decided_again(
        "frontdoor-hidden-include",
        &[
            ("tsconfig.json", &config),
            ("a.ts", FORTY_TWO),
            (".generated/keep.txt", ""),
        ],
        |directory| write(&directory.join(".generated/b.ts"), B),
        "b.ts(1,164): error TS2322",
    );
}

#[test]
fn a_new_file_in_an_outside_include_is_decided_again() {
    let config = format!(
        r#"{{ {}, "files": ["a.ts"], "include": ["../src/**/*.ts"] }}"#,
        decided_options("..", "")
    );
    decided_again(
        "frontdoor-outside-include",
        &[
            ("p/tsconfig.json", &config),
            ("p/a.ts", FORTY_TWO),
            ("src/keep.txt", ""),
        ],
        |directory| write(&directory.join("src/b.ts"), B),
        "b.ts(1,164): error TS2322",
    );
}

#[cfg(unix)]
#[test]
fn a_new_file_behind_a_linked_include_is_decided_again() {
    let config = format!(
        r#"{{ {}, "files": ["a.ts"], "include": ["link/**/*.ts"] }}"#,
        decided_options("..", "")
    );
    let name = "frontdoor-linked-include";
    for args in [
        &["-p", ".", "--pretty", "false"][..],
        &["-b", "--pretty", "false"],
    ] {
        let root = project(
            &format!("{name}{}", args[0]),
            &[
                ("p/tsconfig.json", &config),
                ("p/a.ts", FORTY_TWO),
                ("target/keep.txt", ""),
            ],
        );
        let directory = root.join("p");
        std::os::unix::fs::symlink("../target", directory.join("link")).unwrap();
        for _ in 0..2 {
            expect_code(&tsover(args, &directory), 0);
        }
        write(&root.join("target/b.ts"), B);
        let run = tsover(args, &directory);
        assert!(
            run.stdout.contains("error TS2322"),
            "{args:?}: {}",
            run.stdout
        );
    }
}

/// `lib`, with its sources `old.ts` and `over.ts` and a `package.json`.
fn library(entry: &str) -> [(&'static str, String); 3] {
    [
        (
            "node_modules/lib/package.json",
            format!(r#"{{ "name": "lib", "type": "module", "exports": "{entry}" }}"#),
        ),
        ("node_modules/lib/old.ts", FORTY_TWO.to_string()),
        ("node_modules/lib/over.ts", A.to_string()),
    ]
}

fn user_project<'a>(
    config: &'a str,
    library: &'a [(&'static str, String)],
) -> Vec<(&'a str, &'a str)> {
    let mut files = vec![("tsconfig.json", config), ("a.ts", LIB_USER)];
    files.extend(library.iter().map(|(path, text)| (*path, text.as_str())));
    files
}

#[cfg(unix)]
#[test]
fn a_retargeted_link_to_an_import_is_decided_again() {
    let config = format!(r#"{{ {}, "files": ["a.ts"] }}"#, decided_options(".", ""));
    let library = library("./index.ts");
    let name = "frontdoor-retargeted-link";
    for args in [
        &["-p", ".", "--pretty", "false"][..],
        &["-b", "--pretty", "false"],
    ] {
        let directory = project(
            &format!("{name}{}", args[0]),
            &user_project(&config, &library),
        );
        let link = directory.join("node_modules/lib/index.ts");
        std::os::unix::fs::symlink("old.ts", &link).unwrap();
        for _ in 0..2 {
            expect_code(&tsover(args, &directory), 0);
        }
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("over.ts", &link).unwrap();
        let run = tsover(args, &directory);
        assert!(
            run.stdout.contains(LIB_USER_ERROR),
            "{args:?}: {}",
            run.stdout
        );
    }
}

#[test]
fn a_source_ahead_of_a_declaration_is_decided_again() {
    let config = format!(r#"{{ {}, "files": ["a.ts"] }}"#, decided_options(".", ""));
    let mut library = library("./index.js").to_vec();
    library.push((
        "node_modules/lib/index.d.ts",
        "export declare const x: number;\n".to_string(),
    ));
    decided_again(
        "frontdoor-source-ahead",
        &user_project(&config, &library),
        |directory| write(&directory.join("node_modules/lib/index.ts"), A),
        LIB_USER_ERROR,
    );
}

#[test]
fn a_nearer_dependency_is_decided_again() {
    let config = format!(r#"{{ {}, "files": ["a.ts"] }}"#, decided_options(".", ""));
    let mut library = library("./index.ts").to_vec();
    library.push((
        "node_modules/lib/index.ts",
        "export { x } from 'sub';\n".to_string(),
    ));
    library.push((
        "node_modules/sub/package.json",
        r#"{ "name": "sub", "type": "module", "exports": "./index.ts" }"#.to_string(),
    ));
    library.push(("node_modules/sub/index.ts", FORTY_TWO.to_string()));
    decided_again(
        "frontdoor-nearer-dependency",
        &user_project(&config, &library),
        |directory| {
            let nested = directory.join("node_modules/lib/node_modules/sub");
            write(
                &nested.join("package.json"),
                r#"{ "name": "sub", "type": "module", "exports": "./index.ts" }"#,
            );
            write(&nested.join("index.ts"), A);
        },
        LIB_USER_ERROR,
    );
}

#[test]
fn a_changed_local_manifest_is_decided_again() {
    let config = format!(r#"{{ {}, "files": ["a.ts"] }}"#, decided_options(".", ""));
    decided_again(
        "frontdoor-local-manifest",
        &[
            ("tsconfig.json", &config),
            ("a.ts", "import {x} from './sub';export const y:number=x;\n"),
            ("sub/package.json", r#"{ "types": "./index.ts" }"#),
            ("sub/index.ts", FORTY_TWO),
            ("sub/over.ts", A),
        ],
        |directory| {
            let manifest = directory.join("sub/package.json");
            fs::write(manifest, r#"{ "types": "./over.ts" }"#).unwrap();
        },
        "a.ts(1,38): error TS2322",
    );
}

#[test]
fn a_changed_config_extended_through_a_package_is_decided_again() {
    let base = format!(
        r#"{{ {} }}"#,
        decided_options(".", r#", "paths": { "lib": ["../../lib/index.ts"] }"#)
            .replace(r#""rootDir": ".", "outDir": "out", "#, "")
    );
    decided_again(
        "frontdoor-package-extends",
        &[
            (
                "tsconfig.json",
                r#"{ "extends": "my-config/base", "compilerOptions": { "rootDir": ".", "outDir": "out" }, "files": ["a.ts"] }"#,
            ),
            ("a.ts", LIB_USER),
            (
                "node_modules/my-config/package.json",
                r#"{ "name": "my-config", "exports": { "./base": "./actual.json" } }"#,
            ),
            ("node_modules/my-config/actual.json", &base),
            ("lib/index.ts", FORTY_TWO),
            ("lib/over.ts", A),
        ],
        |directory| {
            let actual = directory.join("node_modules/my-config/actual.json");
            let text = fs::read_to_string(&actual).unwrap();
            fs::write(&actual, text.replace("lib/index.ts", "lib/over.ts")).unwrap();
        },
        LIB_USER_ERROR,
    );
}

/// However many directories a project has, a program found not to need
/// tsover is remembered.
#[test]
fn many_directories_do_not_keep_a_program_from_being_remembered() {
    let cache = scratch("frontdoor-many-directories-cache");
    let directory = project(
        "frontdoor-many-directories",
        &[
            (
                "tsconfig.json",
                &format!(r#"{{ {}, "files": ["a.ts"] }}"#, decided_options(".", "")),
            ),
            ("a.ts", PLAIN_SUM),
        ],
    );
    for index in 0..2100 {
        fs::create_dir(directory.join(format!("d{index}"))).unwrap();
    }
    let output = std::process::Command::new(BINARY)
        .args(["tsc", "-p", "."])
        .current_dir(&directory)
        .env("TSOVER_CACHE_DIR", &cache)
        .output()
        .unwrap();
    assert!(output.status.success());
    let remembered = fs::read_dir(cache.join("plain-programs")).unwrap().count();
    assert_eq!(remembered, 1);
}

/// The first lines of what is remembered in `cache`, one per command line.
fn remembered(cache: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(cache.join("plain-programs")) else {
        return Vec::new();
    };
    let mut firsts: Vec<String> = entries
        .flatten()
        .map(|entry| read(&entry.path()).lines().next().unwrap_or("").to_string())
        .collect();
    firsts.sort();
    firsts
}

/// A program that needed tsover is not remembered, and compiles as it is
/// now while it turns plain and back: once plain, the run after the first
/// remembers it, and once scoped again it is decided again.
#[test]
fn a_program_that_needed_tsover_is_decided_as_it_is_now() {
    for args in [&["-p", "."][..], &["-b"]] {
        let name = format!("frontdoor-needed{}", args[0]);
        let cache = scratch(&format!("{name}-cache"));
        let directory = project(
            &name,
            &[("tsconfig.json", &options_with("")), ("a.ts", SCOPED_SUM)],
        );
        let run = || {
            let output = std::process::Command::new(BINARY)
                .arg("tsc")
                .args(args)
                .current_dir(&directory)
                .env("TSOVER_CACHE_DIR", &cache)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            read(&directory.join("out/a.js"))
        };
        let scoped = "'use tsover';\nexport const x = Number(1) + 2;\n";
        let plain = "export const x = Number(1) + 2;\n";
        for _ in 0..2 {
            assert_eq!(run(), scoped, "{args:?}");
            assert!(
                !remembered(&cache)
                    .iter()
                    .any(|first| first.contains("plain")),
                "{args:?}"
            );
        }
        fs::write(directory.join("a.ts"), PLAIN_SUM).unwrap();
        assert_eq!(run(), plain, "{args:?}");
        assert_eq!(run(), plain, "{args:?}");
        let firsts = remembered(&cache);
        assert!(
            firsts.len() == 1 && firsts[0].starts_with("tsover plain program"),
            "{args:?}: {firsts:?}"
        );
        assert_eq!(run(), plain, "{args:?}");
        fs::write(directory.join("a.ts"), SCOPED_SUM).unwrap();
        assert_eq!(run(), scoped, "{args:?}");
        assert_eq!(run(), scoped, "{args:?}");
    }
}

/// A config that starts to apply, nearer the working directory or as a
/// project of a build that was missing, is decided again: the program it
/// makes is checked by tsover, which rejects `B`.
#[test]
fn a_config_that_starts_to_apply_is_decided_again() {
    let config = format!(
        r#"{{ {}, "files": ["b.ts"] }}"#,
        decided_options(".", r#", "noEmitOnError": true"#)
    );
    let files = [
        (
            "tsconfig.json",
            format!(r#"{{ {}, "files": ["a.ts"] }}"#, decided_options(".", "")),
        ),
        ("a.ts", PLAIN_SUM.to_string()),
        ("app/b.ts", B.to_string()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    for (case, args, at) in [
        ("nearest", &["--pretty", "false"][..], "app"),
        ("project", &["-b", ".", "app", "--pretty", "false"], "."),
    ] {
        let root = project(&format!("frontdoor-starts-to-apply-{case}"), &files);
        let directory = root.join(at);
        for _ in 0..2 {
            tsover(args, &directory);
        }
        fs::write(root.join("app/tsconfig.json"), &config).unwrap();
        for _ in 0..2 {
            let run = tsover(args, &directory);
            assert!(
                run.stdout.contains("b.ts(1,164): error TS2322"),
                "{case}: {}{}",
                run.stdout,
                run.stderr
            );
            assert_ne!(run.code, 0, "{case}");
            assert!(!root.join("app/out/b.js").exists(), "{case}");
        }
    }
}

/// A run that finds a program plain, then waits for another writer while
/// the program changes, decides again instead of running the stock
/// compiler on what it no longer found: `B` is rejected and not written.
#[cfg(unix)]
#[test]
fn an_edit_while_waiting_for_another_writer_is_decided_again() {
    let config = format!(
        r#"{{ {}, "files": ["a.ts"] }}"#,
        decided_options(".", r#", "noEmitOnError": true"#)
    );
    for args in [
        &["-p", ".", "--pretty", "false"][..],
        &["-b", "--pretty", "false"],
    ] {
        for remembered in [false, true] {
            let name = format!("frontdoor-waited{}{remembered}", args[0]);
            let directory = project(&name, &[("tsconfig.json", &config), ("a.ts", PLAIN_SUM)]);
            fs::create_dir(directory.join("out")).unwrap();
            if remembered {
                expect_code(&tsover(args, &directory), 0);
            }
            let [first, last] = lock_order(&directory);
            let held = fs::File::open(&last).unwrap();
            held.lock().unwrap();
            let mut child = std::process::Command::new(BINARY)
                .arg("tsc")
                .args(args)
                .current_dir(&directory)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            until_locked_elsewhere(&first, &mut child);
            fs::write(directory.join("a.ts"), B).unwrap();
            drop(held);
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains(B_ERROR), "{name}: {stdout}");
            assert_ne!(output.status.code(), Some(0), "{name}");
            let declaration = fs::read_to_string(directory.join("out/a.d.ts")).unwrap_or_default();
            assert!(!declaration.contains("y"), "{name}: {declaration}");
        }
    }
}

/// A source edited in place with its size and modification time put back
/// is decided again: one with a second link, and one whose time is in the
/// future. The edit turns a plain program into `B`, which tsover rejects.
#[cfg(unix)]
#[test]
fn an_edit_with_its_time_put_back_is_decided_again() {
    let config = format!(
        r#"{{ {}, "files": ["a.ts"] }}"#,
        decided_options(".", r#", "noEmitOnError": true"#)
    );
    let padded = format!("{PLAIN_SUM:<width$}", width = B.len());
    for case in ["linked", "future"] {
        for args in [
            &["-p", ".", "--pretty", "false"][..],
            &["-b", "--pretty", "false"],
        ] {
            let name = format!("frontdoor-put-back-{case}{}", args[0]);
            let directory = project(&name, &[("tsconfig.json", &config), ("a.ts", &padded)]);
            let source = directory.join("a.ts");
            match case {
                "linked" => fs::hard_link(&source, directory.join("source")).unwrap(),
                _ => {
                    let ahead = std::time::SystemTime::now() + std::time::Duration::from_secs(7200);
                    fs::File::options()
                        .write(true)
                        .open(&source)
                        .unwrap()
                        .set_modified(ahead)
                        .unwrap();
                }
            }
            for _ in 0..2 {
                expect_code(&tsover(args, &directory), 0);
            }
            let modified = fs::metadata(&source).unwrap().modified().unwrap();
            fs::File::options()
                .write(true)
                .open(&source)
                .and_then(|mut file| std::io::Write::write_all(&mut file, B.as_bytes()))
                .unwrap();
            fs::File::options()
                .write(true)
                .open(&source)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            for _ in 0..2 {
                let run = tsover(args, &directory);
                assert!(run.stdout.contains(B_ERROR), "{name}: {}", run.stdout);
                assert_ne!(run.code, 0, "{name}");
            }
        }
    }
}

/// The second run of a plain program is answered from what the first
/// remembered, though the first created the output directory after the
/// compiler listed the project's.
#[test]
fn a_plain_program_is_remembered_from_its_first_run() {
    for args in [&["-p", "."][..], &["-b"]] {
        let name = format!("frontdoor-first-run{}", args[0]);
        let cache = scratch(&format!("{name}-cache"));
        let directory = project(
            &name,
            &[
                ("tsconfig.json", &options_with(r#", "incremental": true"#)),
                ("a.ts", PLAIN_SUM),
            ],
        );
        let entry = || {
            let entries: Vec<PathBuf> = fs::read_dir(cache.join("plain-programs"))
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .collect();
            assert_eq!(entries.len(), 1, "{name}");
            (
                read(&entries[0]),
                fs::metadata(&entries[0]).unwrap().modified().unwrap(),
            )
        };
        let run = || {
            let output = std::process::Command::new(BINARY)
                .arg("tsc")
                .args(args)
                .current_dir(&directory)
                .env("TSOVER_CACHE_DIR", &cache)
                .output()
                .unwrap();
            assert!(output.status.success(), "{name}: {output:?}");
        };
        run();
        assert!(directory.join("out/a.js").is_file(), "{name}");
        let first = entry();
        run();
        assert_eq!(entry(), first, "{name}: decided again");
    }
}
