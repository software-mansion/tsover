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
        .current_dir(fixture("plain"))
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
