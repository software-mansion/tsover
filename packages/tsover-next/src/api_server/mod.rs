//! `tsc --api`: a proxy in front of the stock compiler's API server.
//!
//! The client (the `typescript` package's `sync` or `async` API) talks to
//! tsover exactly as it would to `tsc --api`. tsover starts the stock server on
//! a pair of pipes and forwards every message. Requests that need tsover's
//! rewrite (see [`core`]) are answered with the help of extra requests to the
//! server; everything else is copied through without being decoded.
//!
//! The server is the stock compiler the overlay was made from, not the
//! overlay's: its libraries are the stock ones. tsover's declarations reach
//! only the programs it rewrites files of, in a file of their own (see
//! `core::helper_file`).

mod core;
mod encoded;
mod pipe;
mod stdio_async;
mod stdio_sync;
mod wire;

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::upstream::{self, Upstream};

pub use self::core::{Core, Writer};

/// The `--api` options tsover needs to know about. Everything else is the
/// server's business and is handed to it unchanged.
struct Options {
    asynchronous: bool,
    pipe: Option<String>,
    cwd: Option<String>,
    case_sensitive: Option<bool>,
    /// What `--callbacks` says about `writeFile`.
    writer: Writer,
    /// Arguments for the stock server, without `--pipe`.
    forwarded: Vec<String>,
}

/// Go's `flag` package: one or two dashes, `-name=value` or `-name value`,
/// and booleans only take the `=` form.
fn parse(args: &[String]) -> Options {
    let mut options = Options {
        asynchronous: false,
        pipe: None,
        cwd: None,
        case_sensitive: None,
        writer: Writer::Disk,
        forwarded: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        index += 1;
        let Some(flag) = argument
            .strip_prefix("--")
            .or_else(|| argument.strip_prefix('-'))
            .filter(|flag| !flag.is_empty() && !argument.starts_with("---"))
        else {
            options.forwarded.push(argument.clone());
            continue;
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (flag, None),
        };
        let boolean = |inline: &Option<String>| {
            inline
                .as_deref()
                .is_none_or(|value| matches!(value, "1" | "t" | "T" | "true" | "TRUE" | "True"))
        };
        match name {
            "pipe" | "cwd" => {
                let value = inline.or_else(|| {
                    let value = args.get(index).cloned();
                    index += 1;
                    value
                });
                if name == "pipe" {
                    options.pipe = value;
                    continue;
                }
                options.forwarded.push(argument.clone());
                if !argument.contains('=') {
                    if let Some(value) = &value {
                        options.forwarded.push(value.clone());
                    }
                }
                options.cwd = value;
            }
            "async" => {
                options.asynchronous = boolean(&inline);
                options.forwarded.push(argument.clone());
            }
            "useCaseSensitiveFileNames" => {
                options.case_sensitive = Some(boolean(&inline));
                options.forwarded.push(argument.clone());
            }
            "callbacks" => {
                let value = inline.clone().or_else(|| {
                    let value = args.get(index).cloned();
                    index += 1;
                    value
                });
                options.forwarded.push(argument.clone());
                if inline.is_none() {
                    if let Some(value) = &value {
                        options.forwarded.push(value.clone());
                    }
                }
                options.writer = value.as_deref().map_or(Writer::Disk, writer);
            }
            _ => options.forwarded.push(argument.clone()),
        }
    }
    options
}

/// The writer a `--callbacks` list configures: `writeFile` for the
/// client's function, `writeFile:noop` or `writeFile:error` for a sentinel.
fn writer(callbacks: &str) -> Writer {
    callbacks
        .split(',')
        .find_map(|entry| match entry.trim() {
            "writeFile" => Some(Writer::Callback),
            "writeFile:noop" => Some(Writer::Noop),
            "writeFile:error" => Some(Writer::Refuse),
            _ => None,
        })
        .unwrap_or(Writer::Disk)
}

fn default_case_sensitivity() -> bool {
    !(cfg!(windows) || cfg!(target_os = "macos"))
}

fn spawn(compiler: &Path, args: &[String]) -> std::io::Result<Child> {
    Command::new(compiler)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
}

/// The stock compiler, and the directory of its libraries.
fn stock(upstream: &Upstream) -> Option<(PathBuf, String)> {
    let compiler = upstream::stock_compiler(&upstream.lib_dir)?;
    let lib_dir = compiler.parent()?.to_string_lossy().replace('\\', "/");
    Some((compiler, lib_dir))
}

pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    let Some((compiler, lib_dir)) = stock(upstream) else {
        eprintln!(
            "tsover: cannot find the stock compiler the overlay in {} was made from",
            upstream.lib_dir.display()
        );
        return 1;
    };
    let options = parse(args);
    let cwd = options.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let cwd = if Path::new(&cwd).is_absolute() {
        cwd
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(&cwd).to_string_lossy().into_owned())
            .unwrap_or(cwd)
    };
    let core = Core::new(
        lib_dir,
        &upstream.lib_dir.to_string_lossy().replace('\\', "/"),
        cwd.replace('\\', "/"),
        options
            .case_sensitive
            .unwrap_or_else(default_case_sensitivity),
        options.writer,
    );

    let (client_in, client_out): (Box<dyn Read + Send>, Box<dyn Write + Send>) = match &options.pipe
    {
        Some(path) => match pipe::accept(path) {
            Ok(streams) => streams,
            Err(error) => {
                eprintln!("tsover: failed to create pipe transport: {error}");
                return 1;
            }
        },
        None => (Box::new(std::io::stdin()), Box::new(std::io::stdout())),
    };

    let mut child = match spawn(&compiler, &options.forwarded) {
        Ok(child) => child,
        Err(error) => {
            eprintln!("tsover: cannot run {}: {error}", compiler.display());
            return 1;
        }
    };
    let server_in = child.stdin.take().expect("piped stdin");
    let server_out = BufReader::new(child.stdout.take().expect("piped stdout"));

    let result = if options.asynchronous {
        stdio_async::run(core, client_in, client_out, server_in, server_out)
    } else {
        stdio_sync::run(core, client_in, client_out, server_in, server_out)
    };
    if let Err(error) = &result {
        eprintln!("tsover: {error}");
        let _ = child.kill();
    }
    let status = child.wait().ok().and_then(|status| status.code());
    pipe::cleanup(options.pipe.as_deref());
    match (result, status) {
        (Err(_), _) => 1,
        (Ok(()), Some(code)) => code,
        (Ok(()), None) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn pipe_is_taken_and_the_rest_forwarded() {
        let options = parse(&strings(&[
            "--api",
            "--pipe",
            r"\\.\pipe\typescript-sync-1-ab",
            "--cwd",
            "/w",
            "--useCaseSensitiveFileNames=false",
            "--callbacks=readFile,fileExists",
        ]));
        assert_eq!(
            options.pipe.as_deref(),
            Some(r"\\.\pipe\typescript-sync-1-ab")
        );
        assert_eq!(options.cwd.as_deref(), Some("/w"));
        assert_eq!(options.case_sensitive, Some(false));
        assert!(!options.asynchronous);
        assert_eq!(
            options.forwarded,
            strings(&[
                "--api",
                "--cwd",
                "/w",
                "--useCaseSensitiveFileNames=false",
                "--callbacks=readFile,fileExists"
            ])
        );
        assert_eq!(options.writer, Writer::Disk);
        let options = parse(&strings(&["--api", "-async", "--pipe=/tmp/x"]));
        assert!(options.asynchronous);
        assert_eq!(options.pipe.as_deref(), Some("/tmp/x"));
        assert_eq!(options.forwarded, strings(&["--api", "-async"]));
    }

    #[test]
    fn the_writer_follows_the_callbacks() {
        for (callbacks, expected) in [
            ("--callbacks=readFile,writeFile", Writer::Callback),
            ("--callbacks=writeFile:noop,readFile", Writer::Noop),
            ("--callbacks=writeFile:error", Writer::Refuse),
            ("--callbacks=readFile,removeFile:noop", Writer::Disk),
        ] {
            assert_eq!(parse(&strings(&["--api", callbacks])).writer, expected);
        }
    }
}
