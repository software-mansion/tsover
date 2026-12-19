//! tsover, as middleware around the unmodified native TypeScript compiler.
//!
//! One binary, three faces:
//!
//! * `tsc ...` - the command line compiler, driven through the compiler's API
//!   and its virtual file system.
//! * `tsc --lsp --stdio` - a proxy in front of the stock language server.
//! * `tsc --api` - a proxy in front of the stock API server, for the
//!   `typescript` package's programmatic API.
//! * `tsover transform` - the runtime rewrite on its own, for bundlers.

mod api;
mod api_server;
mod bind;
mod build;
mod builtins;
mod cli;
mod diagnostics;
mod directives;
mod lsp;
mod mapping;
mod report;
mod rpc;
mod serve;
mod sourcemap;
mod transform;
mod unbound;
mod upstream;
mod watch;

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "\
tsover - operator overloading for TypeScript, without forking the compiler

Usage:
  tsover tsc [tsc options]          Type-check and emit, like `tsc`
  tsover tsc --lsp --stdio          Run the language server
  tsover tsc --api [--async]        Serve the programmatic API (used by the
                                    `typescript` package's API clients)
  tsover transform [--check] FILE   Print FILE with operators rewritten into
                                    tsover-runtime calls (`-` reads stdin)
      --outside                     With --check: probe operators outside
                                    scopes for overloads too
  tsover transform --stdio          Serve rewrites to a bundler plugin
  tsover where                      Print the compiler and lib overlay in use

When invoked under the name `tsc`, the `tsc` subcommand is implied.

Extra tsc options:
  --rewriteOperators                Emit JavaScript with operators inside
                                    'use tsover' scopes already rewritten

Environment:
  TSOVER_TSC                        Path to the native TypeScript `tsc` executable
  TSOVER_CACHE_DIR                  Where the lib overlay is kept
  TSOVER_SKIP_VERSION_CHECK=1       Use a compiler other than TypeScript 7.1
  TSOVER_PROBE_OUTSIDE=1            Language server: warn about overloads used
                                    outside scopes in open files (slow on
                                    large files)
";

fn exit(code: i32) -> ExitCode {
    ExitCode::from(code.clamp(0, 255) as u8)
}

fn with_upstream(run: impl FnOnce(&upstream::Upstream) -> i32) -> ExitCode {
    match upstream::locate() {
        Ok(upstream) => exit(run(&upstream)),
        Err(error) => {
            eprintln!("tsover: {error}");
            exit(1)
        }
    }
}

fn tsc(args: &[String]) -> ExitCode {
    let has = |flag: &str| {
        args.iter()
            .any(|argument| argument.eq_ignore_ascii_case(flag))
    };
    if has("--lsp") {
        with_upstream(|upstream| lsp::run(upstream, args))
    } else if has("--api") {
        with_upstream(|upstream| api_server::run(upstream, args))
    } else {
        exit(cli::main(args, upstream::locate))
    }
}

fn transform_command(args: &[String]) -> ExitCode {
    let mut mode = transform::Mode::Runtime;
    let mut options = transform::Options::default();
    let mut input = None;
    let mut file_name = None;
    let mut arguments = args.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--check" => mode = transform::Mode::Check,
            "--outside" => options.outside = true,
            "--filename" => file_name = arguments.next().cloned(),
            other => input = Some(other.to_string()),
        }
    }
    let Some(input) = input else {
        eprint!("{USAGE}");
        return exit(1);
    };
    let source = if input == "-" {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        std::fs::read_to_string(&input)
    };
    let source = match source {
        Ok(source) => source,
        Err(error) => {
            eprintln!("tsover: cannot read {input}: {error}");
            return exit(1);
        }
    };
    let file_name = file_name.unwrap_or_else(|| {
        if input == "-" {
            "stdin.ts".to_string()
        } else {
            input
        }
    });
    let output = match transform::transform_with(&source, &file_name, mode, &options) {
        Some(output) if mode == transform::Mode::Runtime => {
            // Printed for reading: binding the helpers is a bundler's job.
            eprintln!(
                "tsover: the output calls tsover-runtime's helpers (__tsover_add and the others) \
                 without importing them, so it does not run on its own"
            );
            output.text
        }
        Some(output) => output.text,
        None => source,
    };
    match io::stdout().write_all(output.as_bytes()) {
        Ok(()) => exit(0),
        Err(_) => exit(1),
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().collect();
    let invoked_as = args
        .first()
        .map(|path| {
            Path::new(path)
                .file_stem()
                .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    args.remove(0);

    if invoked_as == "tsc" || invoked_as == "tsgo" {
        return tsc(&args);
    }
    match args.first().map(String::as_str) {
        Some("tsc") => tsc(&args[1..]),
        Some("lsp") => with_upstream(|upstream| {
            lsp::run(upstream, &["--lsp".to_string(), "--stdio".to_string()])
        }),
        Some("transform") if args[1..].iter().any(|argument| argument == "--stdio") => {
            exit(serve::run())
        }
        Some("transform") => transform_command(&args[1..]),
        Some("where") => with_upstream(|upstream| {
            println!("compiler: {}", upstream.exe.display());
            println!("libs:     {}", upstream.lib_dir.display());
            0
        }),
        Some("--version" | "-v") => {
            println!("tsover {}", env!("CARGO_PKG_VERSION"));
            exit(0)
        }
        _ => {
            print!("{USAGE}");
            exit(if args.is_empty() { 1 } else { 0 })
        }
    }
}
