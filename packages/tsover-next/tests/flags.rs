//! `tsc` flags on projects without operators print exactly what stock `tsc`
//! prints, exit the same way and write the same files.
mod common;

use std::fs;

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

fn plain_project(extra_options: &str, source: &str) -> Vec<(String, String)> {
    vec![
        ("tsconfig.json".to_string(), options_with(extra_options)),
        ("a.ts".to_string(), source.to_string()),
    ]
}

fn as_files(files: &[(String, String)]) -> Vec<(&str, &str)> {
    files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect()
}

/// Expects tsover to print, exit and write what stock `tsc` does.
fn same_as_stock_everywhere(name: &str, files: &[(String, String)], args: &[&str]) {
    let (stock_dir, ours_dir) = same_as_stock_for(name, &as_files(files), args);
    let (expected, actual) = (tree(&stock_dir), tree(&ours_dir));
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "files after {args:?}"
    );
    for (path, contents) in &expected {
        assert!(actual[path] == *contents, "{path} differs after {args:?}");
    }
}

#[test]
fn file_discovery_options_on_the_command_line_find_files() {
    let mut files = plain_project("", "export const x = 1;\n");
    files.push((
        "b.js".to_string(),
        "/** @type {number} */ const y = \"x\";\n".to_string(),
    ));
    same_as_stock_everywhere("flags-allow-js", &files, &["--allowJs", "--checkJs"]);
    same_as_stock_everywhere(
        "flags-allow-js-no-emit",
        &files,
        &["--allowJs", "--checkJs", "--noEmit"],
    );
}

#[test]
fn watching_can_be_turned_off_explicitly() {
    let files = plain_project("", "export const a: string = 1;\n");
    same_as_stock_everywhere("flags-watch-false", &files, &["--watch", "false"]);
    same_as_stock_everywhere("flags-w-false", &files, &["-w", "false", "--pretty"]);
    same_as_stock_everywhere(
        "flags-build-watch-false",
        &plain_project(r#", "composite": true"#, "export const a: string = 1;\n"),
        &["-b", "--watch", "false"],
    );
}

#[test]
fn output_flags_match_the_stock_compiler() {
    let files = plain_project("", "export const a: string = 1;\n");
    same_as_stock_everywhere("flags-quiet", &files, &["--quiet"]);
    same_as_stock_everywhere("flags-quiet-pretty", &files, &["-q", "--pretty"]);
    same_as_stock_everywhere(
        "flags-quiet-listed",
        &files,
        &["--quiet", "--listEmittedFiles"],
    );
    // Errors that make the compiler skip emit exit differently.
    same_as_stock_everywhere(
        "flags-ts4094",
        &plain_project(
            r#", "noEmitOnError": true, "declaration": true"#,
            "export const fail = class { private x = 1 };\n",
        ),
        &[],
    );

    let (_, ours) = same_as_stock_for(
        "flags-generate-trace",
        &as_files(&plain_project("", "export const x = 1;\n")),
        &["--generateTrace", "trace"],
    );
    assert!(ours.join("trace").is_dir());

    let directory = copy_fixture("plain", "flags-show-config");
    let ours = tsover(&["--showConfig", "--rewriteOperators"], &directory);
    let stock = run(&stock_tsc(), &["--showConfig"], &directory);
    assert_eq!((ours.code, ours.stdout), (stock.code, stock.stdout));
}

#[test]
fn line_separators_count_like_the_stock_compiler() {
    for separator in ["\u{2028}", "\u{2029}"] {
        let source = format!(
            "'use tsover';\nconst one: any = 1; export const x = one + 2;\nconst a: string = 1;{separator}const b: number = 'abc';\n"
        );
        same_as_stock_everywhere("flags-separators", &plain_project("", &source), &[]);
    }
}

#[test]
fn utf16_sources_are_rewritten() {
    let source = "'use tsover';\nconst one: any = 1;\nexport const x = one + 2;\n";
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(source.encode_utf16().flat_map(u16::to_le_bytes));
    for (name, args) in [
        ("flags-utf16", &["-p", ".", "--rewriteOperators"][..]),
        ("flags-utf16-build", &["-b", "--rewriteOperators"]),
    ] {
        let directory = project(
            name,
            &[("tsconfig.json", &options_with(r#", "composite": true"#))],
        );
        std::fs::write(directory.join("a.ts"), &bytes).unwrap();
        let output = tsover(args, &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{args:?}");
        let javascript = std::fs::read_to_string(directory.join("out/a.js")).unwrap();
        assert!(
            javascript.contains("__tsover_add(one, 2)"),
            "{args:?}: {javascript}"
        );
    }
}

#[test]
fn no_emit_on_error_accepts_overloads() {
    let directory = copy_fixture("build", "flags-no-emit-on-error");
    let output = tsover(
        &["-p", "vec", "--noEmitOnError", "--pretty", "false"],
        &directory,
    );
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
    assert!(directory.join("out/vec/index.js").is_file());
    assert!(directory.join("out/vec/index.d.ts").is_file());

    // The fixture shares files with its neighbours.
    let root = scratch("flags-no-emit-on-error-rewrite");
    copy_dir(&fixture("emit"), &root.join("emit"));
    copy_dir(&fixture("shared"), &root.join("shared"));
    std::fs::copy(
        fixture("tsconfig.base.json"),
        root.join("tsconfig.base.json"),
    )
    .unwrap();
    let directory = root.join("emit");
    let output = tsover(
        &["--rewriteOperators", "--noEmitOnError", "--pretty", "false"],
        &directory,
    );
    assert_eq!((output.code, output.stdout.as_str()), (0, ""));
}

#[test]
fn referenced_projects_are_read_from_their_outputs() {
    let directory = copy_fixture("build", "flags-missing-reference");
    let output = tsover(&["-p", "app", "--noEmit", "--pretty", "false"], &directory);
    assert_eq!(output.code, 2, "{}", output.stdout);
    assert!(output.stdout.contains("error TS6305"), "{}", output.stdout);
}

/// A source with an operator scope that stock `tsc` compiles the same way,
/// so tsover's checked path can be compared with it.
const SCOPED: &str = "'use tsover';\nconst one: any = 1; export const x = one + 2;\n";

#[test]
fn options_that_imply_inputs_and_outputs_find_the_same_files() {
    for (name, source) in [("plain", "export const x = 1;\n"), ("scoped", SCOPED)] {
        // `--checkJs` implies `--allowJs`.
        let mut files = plain_project("", source);
        files.push((
            "b.js".to_string(),
            "/** @type {number} */ const y = \"x\";\n".to_string(),
        ));
        same_as_stock_everywhere(&format!("flags-check-js-{name}"), &files, &["--checkJs"]);
        same_as_stock_everywhere(
            &format!("flags-check-js-no-emit-{name}"),
            &files,
            &["--checkJs", "--noEmit"],
        );
        // An output directory from the command line is not an input.
        let mut files = plain_project("", source);
        files.push((
            "dest/stale.ts".to_string(),
            "const z: string = 1;\n".to_string(),
        ));
        same_as_stock_everywhere(
            &format!("flags-out-dir-{name}"),
            &files,
            &["--outDir", "dest"],
        );
        same_as_stock_everywhere(
            &format!("flags-declaration-dir-{name}"),
            &files,
            &[
                "--declaration",
                "--emitDeclarationOnly",
                "--declarationDir",
                "dest",
            ],
        );
    }
}

#[test]
fn emitted_files_are_listed_in_the_stock_order() {
    let files = plain_project("", SCOPED);
    same_as_stock_everywhere(
        "flags-listed-order",
        &files,
        &[
            "--sourceMap",
            "--declaration",
            "--declarationMap",
            "--listEmittedFiles",
        ],
    );
    same_as_stock_everywhere(
        "flags-listed-order-build",
        &files,
        &[
            "-b",
            "--sourceMap",
            "--declaration",
            "--declarationMap",
            "--listEmittedFiles",
        ],
    );
    // A directory stands where the JavaScript goes, so writing it fails.
    let mut files = plain_project("", "export const x = 1;\n");
    files.push(("out/a.js/blocked".to_string(), String::new()));
    for (case, args) in [
        ("compile", &["--listEmittedFiles"][..]),
        ("build", &["-b", "--listEmittedFiles"]),
    ] {
        same_as_stock_everywhere(&format!("flags-listed-failure-{case}"), &files, args);
    }
}

#[test]
fn bad_response_files_are_reported_like_the_stock_compiler() {
    for (name, source) in [("plain", "export const x = 1;\n"), ("scoped", SCOPED)] {
        let mut files = plain_project("", source);
        files.push(("quoted".to_string(), "\".".to_string()));
        files.push(("marked".to_string(), "\u{feff}-p .".to_string()));
        for (case, args) in [
            ("missing", &["@missing"][..]),
            ("missing-build", &["-b", "@missing"]),
            ("quoted", &["@quoted"]),
            ("quoted-build", &["-b", "@quoted"]),
            ("marked", &["@marked"]),
        ] {
            same_as_stock_everywhere(&format!("flags-response-{case}-{name}"), &files, args);
        }
    }
}

#[test]
fn an_invalid_locale_is_rejected() {
    for (name, source) in [("plain", "export const x = 1;\n"), ("scoped", SCOPED)] {
        let files = plain_project("", source);
        for (case, args) in [
            ("build", &["-b", "--locale", "banana"][..]),
            ("compile", &["--locale", "banana"]),
            ("valid", &["-b", "--locale", "EN_us"]),
        ] {
            same_as_stock_everywhere(&format!("flags-locale-{case}-{name}"), &files, args);
        }
    }
}

#[test]
fn files_are_explained_for_projects_with_operator_scopes() {
    let files = plain_project("", SCOPED);
    same_as_stock_everywhere("flags-explain-build", &files, &["-b", "--explainFiles"]);
    same_as_stock_everywhere("flags-explain-compile", &files, &["--explainFiles"]);
}

/// Programs without operator scopes are the stock compiler's own: its
/// messages, its libraries and its build info.
#[test]
fn programs_without_scopes_are_the_stock_compilers() {
    let errors = plain_project("", "export const a: string = 1;\n");
    same_as_stock_everywhere("flags-plain-locale", &errors, &["--locale", "pl"]);
    same_as_stock_everywhere(
        "flags-plain-locale-build",
        &errors,
        &["-b", "--locale", "pl"],
    );
    let files = plain_project("", "export const a = 1;\n");
    same_as_stock_everywhere("flags-plain-declaration-map", &files, &["--declarationMap"]);
    same_as_stock_everywhere("flags-plain-list-files", &files, &["--listFiles"]);
    // Byte for byte, with the compiler's own version and library hashes.
    same_as_stock_everywhere(
        "flags-plain-incremental",
        &plain_project(r#", "incremental": true"#, "export const a = 1;\n"),
        &[],
    );

    // Counts, without the times and memory that vary from run to run.
    let counts = |run: &Run| -> Vec<String> {
        run.stdout
            .lines()
            .filter(|line| !line.contains("time") && !line.contains("Memory"))
            .map(str::to_string)
            .collect()
    };
    let directory = project("flags-plain-diagnostics", &as_files(&files));
    let ours = tsover(&["--diagnostics", "--noEmit"], &directory);
    let stock = run(&stock_tsc(), &["--diagnostics", "--noEmit"], &directory);
    assert_eq!(counts(&ours), counts(&stock));
}

/// Profiles and traces of a program without scopes are the stock
/// compiler's, failures included.
#[test]
fn plain_profiling_is_the_stock_compilers() {
    let files = plain_project("", "export const a = 1;\n");
    let directory = project("flags-plain-pprof", &as_files(&files));
    let output = tsover(&["--pprofDir", "profile"], &directory);
    assert_eq!(output.code, 0, "{}", output.stderr);
    assert!(output.stdout.contains("CPU profile: "), "{}", output.stdout);
    assert_eq!(fs::read_dir(directory.join("profile")).unwrap().count(), 2);

    // Stock 7.1.2 cannot write these relative to a build.
    for (name, args) in [
        ("trace", &["-b", "--generateTrace", "profile"][..]),
        ("pprof", &["-b", "--pprofDir", "profile"]),
    ] {
        let stock = run(
            &stock_tsc(),
            args,
            &project(
                &format!("stock/flags-plain-build-{name}"),
                &as_files(&files),
            ),
        );
        let ours = tsover(
            args,
            &project(&format!("ours/flags-plain-build-{name}"), &as_files(&files)),
        );
        assert_eq!(ours.code, stock.code, "{args:?}: {}", ours.stderr);
    }
}

/// Output tsover cannot produce for a program with operator scopes is an
/// error that names the flag; `--pprofDir` profiles are written.
#[test]
fn reporting_flags_on_scoped_compilations_are_honoured_or_refused() {
    let files = plain_project("", SCOPED);
    for flags in [
        &["--generateTrace", "trace"][..],
        &["--traceResolution"],
        &["--extendedDiagnostics"],
    ] {
        let directory = project(
            &format!("flags-scoped-refused{}", flags[0].to_lowercase()),
            &as_files(&files),
        );
        let output = tsover(flags, &directory);
        assert_eq!(output.code, 1, "{flags:?}: {}", output.stdout);
        assert!(
            output
                .stderr
                .contains(&format!("{} is not available", flags[0])),
            "{flags:?}: {}",
            output.stderr
        );
        assert!(!directory.join("out").exists(), "{flags:?}");
    }
    for (name, args) in [
        ("compile", &["--pprofDir", "profile"][..]),
        ("build", &["-b", "--pprofDir", "profile"]),
    ] {
        let directory = project(&format!("flags-scoped-pprof-{name}"), &as_files(&files));
        let output = tsover(args, &directory);
        assert_eq!(output.code, 0, "{args:?}: {}", output.stderr);
        for kind in ["Memory profile: ", "CPU profile: "] {
            assert!(output.stdout.contains(kind), "{args:?}: {}", output.stdout);
        }
        assert_eq!(
            fs::read_dir(directory.join("profile")).unwrap().count(),
            2,
            "{args:?}"
        );
        assert!(directory.join("out/a.js").is_file(), "{args:?}");
    }
}

#[test]
fn a_flag_given_as_false_is_not_asked_for() {
    let files = plain_project("", SCOPED);
    for flag in [
        "--listFilesOnly",
        "--showConfig",
        "--version",
        "--help",
        "--all",
        "--init",
    ] {
        let directory = project(
            &format!("flags-false{}", flag.to_lowercase()),
            &as_files(&files),
        );
        let output = tsover(&[flag, "false", "--rewriteOperators"], &directory);
        assert_eq!((output.code, output.stdout.as_str()), (0, ""), "{flag}");
        let javascript = fs::read_to_string(directory.join("out/a.js")).unwrap();
        assert!(javascript.contains("__tsover_"), "{flag}: {javascript}");
    }
    for flag in [
        "--diagnostics",
        "--traceResolution",
        "--extendedDiagnostics",
    ] {
        let directory = project(
            &format!("flags-false-build{}", flag.to_lowercase()),
            &as_files(&files),
        );
        let output = tsover(&["-b", flag, "false"], &directory);
        assert_eq!(
            (output.code, output.stdout.as_str(), output.stderr.as_str()),
            (0, "", ""),
            "{flag}"
        );
        assert!(directory.join("out/a.js").is_file(), "{flag}");
    }
}

/// Inspecting a config with the legacy `"tsover"` lib entry, which tsover
/// accepts, answers as the stock compiler does for the config without it.
#[test]
fn inspecting_a_config_takes_the_legacy_lib_entry() {
    let config =
        |lib: &str| options_with("").replace(r#""lib": ["ES2022"]"#, &format!(r#""lib": [{lib}]"#));
    const SOURCE: &str = "'use tsover';\nconst one: any = 1;\nexport const x = one + 2;\n";
    let directory = project(
        "inspect-legacy-lib",
        &[
            ("tsconfig.json", &config(r#""ES2022", "tsover""#)),
            ("a.ts", SOURCE),
        ],
    );
    let plain = project(
        "inspect-legacy-lib-plain",
        &[("tsconfig.json", &config(r#""ES2022""#)), ("a.ts", SOURCE)],
    );
    for args in [&["--showConfig"][..], &["-p", ".", "--listFilesOnly"]] {
        let output = tsover(args, &directory);
        let stock = run(&stock_tsc(), args, &plain);
        assert_eq!(
            output.code, 0,
            "{args:?}: {}{}",
            output.stdout, output.stderr
        );
        assert_eq!(
            output
                .stdout
                .replace("inspect-legacy-lib", "inspect-legacy-lib-plain"),
            stock.stdout,
            "{args:?}"
        );
    }
}
