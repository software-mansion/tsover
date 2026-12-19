//! A compiler tsover was not written for, or one that fails, ends the run
//! with one readable message and a failing exit code, never a panic.
#![cfg(unix)]
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;

/// A fake `tsc` that prints `version` and runs `api` for `--api`.
fn fake_compiler(name: &str, version: &str, api: &str) -> (PathBuf, PathBuf) {
    let directory = scratch(&format!("protocol/{name}"));
    let exe = directory.join("bin").join("tsc");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"Version {version}\"; exit 0; fi\n{api}\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    (exe, directory.join("cache"))
}

fn tsover_with(exe: &Path, cache: &Path, args: &[&str], skip_check: bool) -> Run {
    let mut command = Command::new(BINARY);
    command
        .arg("tsc")
        .args(args)
        // A program that needs tsover, so that the API is asked.
        .current_dir(fixture("operators"))
        .env("TSOVER_TSC", exe)
        .env("TSOVER_CACHE_DIR", cache)
        .env_remove("TSOVER_SKIP_VERSION_CHECK");
    if skip_check {
        command.env("TSOVER_SKIP_VERSION_CHECK", "1");
    }
    let output = command.output().unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn expect_failure(run: &Run, message: &str) {
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert_eq!(run.stdout, "");
    assert!(run.stderr.starts_with("tsover: "), "{}", run.stderr);
    assert!(run.stderr.contains(message), "{}", run.stderr);
    assert!(!run.stderr.contains("panicked"), "{}", run.stderr);
    assert_eq!(run.stderr.lines().count(), 1, "{}", run.stderr);
}

#[test]
fn another_compiler_version_is_refused() {
    let (exe, cache) = fake_compiler("newer", "7.2.0", "exit 3");
    for args in [&[][..], &["-b"], &["--watch"]] {
        let run = tsover_with(&exe, &cache, args, false);
        expect_failure(
            &run,
            "this version of tsover supports TypeScript 7.1.x, but found TypeScript 7.2.0",
        );
        assert!(
            run.stderr
                .contains("Set TSOVER_SKIP_VERSION_CHECK=1 to try anyway."),
            "{}",
            run.stderr
        );
    }
}

#[test]
fn a_compiler_that_exits_is_reported() {
    let (exe, cache) = fake_compiler("exits", "7.2.0", "exit 3");
    for args in [&[][..], &["-b"]] {
        let run = tsover_with(&exe, &cache, args, true);
        expect_failure(
            &run,
            "the compiler process exited (exit status: 3) while answering initialize",
        );
    }
}

#[test]
fn a_compiler_error_is_reported() {
    let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"boom"}}"#;
    let api = format!(
        "head -c 20 >/dev/null\nprintf 'Content-Length: {}\\r\\n\\r\\n%s' '{body}'\nexec sleep 5",
        body.len()
    );
    let (exe, cache) = fake_compiler("errors", "7.1.9", &api);
    let run = tsover_with(&exe, &cache, &[], false);
    expect_failure(&run, "the compiler API failed to answer initialize: boom");
}

/// A fake API server that answers each method with what `answers` gives
/// for it (a shell `case` body setting `result`), and stalls on anything
/// else.
fn scripted_api(answers: &str) -> String {
    format!(
        r#"while true; do
  length=
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    [ -z "$line" ] && break
    case "$line" in Content-Length:*) length=${{line#Content-Length: }};; esac
  done
  [ -z "$length" ] && exit 0
  body=$(dd bs=1 count="$length" 2>/dev/null)
  id=$(printf '%s' "$body" | sed -n 's/^{{"jsonrpc":"2.0","id":\([0-9]*\),.*/\1/p')
  method=$(printf '%s' "$body" | sed -n 's/^{{"jsonrpc":"2.0","id":[0-9]*,"method":"\([^"]*\)".*/\1/p')
  result=
  case "$method" in
    initialize) result='{{}}' ;;
{answers}
  esac
  [ -z "$result" ] && exec sleep 600
  reply="{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}}"
  printf 'Content-Length: %d\r\n\r\n%s' "${{#reply}}" "$reply"
done"#
    )
}

/// The answers that make a build of one project with an operator scope,
/// which tsover builds itself rather than handing to the stock compiler.
fn scoped_project() -> String {
    let source = fixture("emit").join("main.ts");
    format!(
        r#"    createBuildOrchestrator) result='{{"buildOrchestratorID":1}}' ;;
    parseConfigFile) result='{{"options":{{}},"fileNames":["{}"],"errors":[]}}' ;;
    getTsBuildInfoEmitOutputFilePath) result='null' ;;"#,
        source.display()
    )
}

#[test]
fn malformed_answers_fail_the_build() {
    let project = scoped_project();
    for (name, build) in [
        ("status", r#"'{"status":"done"}'"#),
        ("missing-status", r#"'{}'"#),
        ("diagnostics", r#"'{"status":0,"diagnostics":{}}'"#),
    ] {
        let api = scripted_api(&format!("{project}\n    build) result={build} ;;"));
        let (exe, cache) = fake_compiler(&format!("malformed-{name}"), "7.1.9", &api);
        let run = tsover_with(&exe, &cache, &["-b"], false);
        expect_failure(&run, "the compiler API gave a malformed answer to build");
    }
}

#[test]
fn a_stalled_compiler_does_not_keep_a_watcher_alive() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    // The compiler never answers anything but `initialize`.
    let (exe, cache) = fake_compiler("stalled", "7.1.9", &scripted_api(""));
    for (args, signal) in [
        (&["--watch"][..], None),
        (&["-b", "--watch"], None),
        (&["--watch"], Some("-TERM")),
    ] {
        let mut child = Command::new(BINARY)
            .arg("tsc")
            .args(args)
            // Its legacy lib entry has tsover watch, not the stock compiler.
            .current_dir(fixture("operators"))
            .env("TSOVER_TSC", &exe)
            .env("TSOVER_CACHE_DIR", &cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let compilers = child_processes(child.id());
        assert_eq!(compilers.len(), 1, "{args:?}");
        match signal {
            Some(signal) => {
                let status = Command::new("kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            None => drop(child.stdin.take()),
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("the watcher waited for the compiler: {args:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status.code(), Some(0), "{args:?}: {stderr}");
        assert_eq!(stderr, "", "{args:?}");
        for pid in compilers {
            assert!(!process_alive(pid), "{args:?}: compiler {pid} survived");
        }
    }
}

#[test]
fn a_failed_build_stays_failed() {
    let project = scoped_project();
    // Without a diagnostic to say why, or with outputs skipped.
    for (name, build, code) in [
        ("errors", r#"'{"status":2,"diagnostics":[]}'"#, 2),
        ("skipped", r#"'{"status":1}'"#, 1),
    ] {
        let api = scripted_api(&format!("{project}\n    build) result={build} ;;"));
        let (exe, cache) = fake_compiler(&format!("failed-{name}"), "7.1.9", &api);
        let run = tsover_with(&exe, &cache, &["-b"], false);
        assert_eq!(run.code, code, "{name}: {}{}", run.stdout, run.stderr);
    }
    // A diagnostic without a code, a category or a message is no diagnostic.
    for (name, diagnostics) in [
        ("empty", "[{}]"),
        ("no-text", r#"[{"code":1,"category":1}]"#),
        ("no-code", r#"[{"category":1,"text":"x"}]"#),
    ] {
        let build = format!(r#"'{{"status":0,"diagnostics":{diagnostics}}}'"#);
        let api = scripted_api(&format!("{project}\n    build) result={build} ;;"));
        let (exe, cache) = fake_compiler(&format!("malformed-entry-{name}"), "7.1.9", &api);
        let run = tsover_with(&exe, &cache, &["-b"], false);
        expect_failure(&run, "the compiler API gave a malformed answer to build");
    }
}

#[test]
fn a_slow_version_check_does_not_keep_a_watcher_alive() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let (exe, _) = fake_compiler("slow-version", "7.1.9", "exec sleep 600");
    fs::write(
        &exe,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then sleep 5; echo \"Version 7.1.9\"; exit 0; fi\nexec sleep 600\n",
    )
    .unwrap();
    for signal in [None, Some("-TERM")] {
        // A fresh cache, so the version is checked.
        let cache = scratch(&format!("protocol/slow-version-cache-{}", signal.is_some()));
        let mut child = Command::new(BINARY)
            .args(["tsc", "--watch"])
            .current_dir(fixture("plain"))
            .env("TSOVER_TSC", &exe)
            .env("TSOVER_CACHE_DIR", &cache)
            .env_remove("TSOVER_SKIP_VERSION_CHECK")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let stopped = Instant::now();
        match signal {
            Some(signal) => {
                let status = Command::new("kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            None => drop(child.stdin.take()),
        }
        let status = child.wait().unwrap();
        assert!(
            stopped.elapsed() < Duration::from_secs(2),
            "{signal:?}: stopping took {:?}",
            stopped.elapsed()
        );
        assert_eq!(status.code(), Some(0), "{signal:?}");
    }
}
