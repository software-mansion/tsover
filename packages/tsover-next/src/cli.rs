//! `tsc`, driven through the native compiler's API.
//!
//! The stock compiler runs as a child process in `--api` mode. Files that
//! contain an operator scope are handed to it through the API's per-snapshot
//! virtual file system, so nothing is written to disk and the compiler itself
//! never learns that the text it checks differs from the text on disk.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Map, Value};

use crate::diagnostics::{self, FileContext, Severity};
use crate::mapping::{LineIndex, Position};
use crate::rpc;
use crate::transform::{self, Mode, Transformed};
use crate::upstream::Upstream;

/// Flags the stock compiler answers on its own, without building a program.
const PASSTHROUGH_FLAGS: &[&str] = &[
    "--help",
    "-h",
    "-?",
    "--all",
    "--version",
    "-v",
    "--init",
    "--showconfig",
    "--listfilesonly",
];

/// tsover's own flag: emit JavaScript with operators already rewritten into
/// `tsover-runtime` calls, so no bundler plugin is needed afterwards.
const REWRITE_FLAG: &str = "--rewriteoperators";

const EMIT_ONLY_JS: u32 = 1;
const EMIT_ONLY_DTS: u32 = 2;

fn normalized_flag(argument: &str) -> String {
    argument.to_ascii_lowercase()
}

pub fn passthrough(upstream: &Upstream, args: &[String]) -> i32 {
    match Command::new(&upstream.exe).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("tsover: cannot run {}: {error}", upstream.exe.display());
            1
        }
    }
}

struct Api {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Api {
    fn spawn(upstream: &Upstream, cwd: &Path) -> io::Result<Self> {
        let mut child = Command::new(&upstream.exe)
            .arg("--api")
            .arg("--async")
            .arg("--cwd")
            .arg(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self {
            child,
            stdin,
            stdout,
            next_id: 0,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        rpc::write_message(&mut self.stdin, &message)
            .map_err(|error| format!("{method}: {error}"))?;
        loop {
            let reply = rpc::read_message(&mut self.stdout)
                .map_err(|error| format!("{method}: {error}"))?
                .ok_or_else(|| format!("{method}: the compiler exited unexpectedly"))?;
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                return Err(format!("{method}: {text}"));
            }
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A source file as read from disk, plus what the compiler was given instead.
struct SourceFile {
    original: String,
    lines: LineIndex,
    transformed: Option<Transformed>,
    virtual_lines: Option<LineIndex>,
}

impl SourceFile {
    fn load(path: &str, mode: Option<Mode>) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let original = text
            .strip_prefix('\u{feff}')
            .map(str::to_string)
            .unwrap_or(text);
        let transformed = mode.and_then(|mode| transform::transform(&original, path, mode));
        let virtual_lines = transformed
            .as_ref()
            .map(|output| LineIndex::new(&output.text));
        Some(Self {
            lines: LineIndex::new(&original),
            original,
            transformed,
            virtual_lines,
        })
    }

    /// Offset in the text the compiler saw.
    fn compiler_offset(&self, position: Position) -> u32 {
        match (&self.transformed, &self.virtual_lines) {
            (Some(output), Some(lines)) => lines.offset(&output.text, position),
            _ => self.lines.offset(&self.original, position),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Location {
    file: String,
    start: u32,
    end: u32,
}

#[derive(Clone, Debug)]
struct Diagnostic {
    location: Option<Location>,
    severity: Severity,
    /// Printed code prefix: `TS` for the compiler's own diagnostics.
    code: i64,
    message: String,
    /// Elaboration lines with their nesting depth.
    chain: Vec<(usize, String)>,
    related: Vec<Diagnostic>,
}

struct Files {
    lib_dir: String,
    disabled: bool,
    cache: HashMap<String, Option<SourceFile>>,
}

impl Files {
    fn is_user_source(&self, path: &str) -> bool {
        transform::is_supported_file(path)
            && !path.starts_with(&self.lib_dir)
            && !path.contains("/node_modules/")
    }

    /// Loads a file the way the checked snapshot saw it.
    fn get(&mut self, path: &str) -> Option<&SourceFile> {
        if !self.cache.contains_key(path) {
            let mode = self.is_user_source(path).then_some(Mode::Check);
            self.cache
                .insert(path.to_string(), SourceFile::load(path, mode));
        }
        self.cache.get(path).and_then(Option::as_ref)
    }
}

fn position_of(value: Option<&Value>) -> Option<Position> {
    let value = value?;
    Some(Position {
        line: value.get("line")?.as_u64()? as u32,
        character: value.get("character")?.as_u64()? as u32,
    })
}

fn flatten_chain(chain: Option<&Value>, depth: usize, out: &mut Vec<(usize, String)>) {
    let Some(items) = chain.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            out.push((depth, text.to_string()));
        }
        flatten_chain(item.get("messageChain"), depth + 1, out);
    }
}

/// Converts one diagnostic from the API into zero or more to print.
fn convert(raw: &Value, files: &mut Files, virtual_text: bool, out: &mut Vec<Diagnostic>) {
    let code = raw.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = raw
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let severity = match raw.get("category").and_then(Value::as_i64) {
        Some(1) => Severity::Error,
        _ => Severity::Warning,
    };
    let mut chain = Vec::new();
    flatten_chain(raw.get("messageChain"), 1, &mut chain);

    let mut related = Vec::new();
    if let Some(items) = raw.get("relatedInformation").and_then(Value::as_array) {
        for item in items {
            convert(item, files, virtual_text, &mut related);
        }
    }

    let file_name = raw
        .get("fileName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let (Some(file_name), Some(start), Some(end)) = (
        file_name,
        position_of(raw.get("startPosition")),
        position_of(raw.get("endPosition")),
    ) else {
        out.push(Diagnostic {
            location: None,
            severity,
            code,
            message,
            chain,
            related,
        });
        return;
    };

    let disabled = files.disabled;
    let Some(file) = files.get(file_name) else {
        out.push(Diagnostic {
            location: None,
            severity,
            code,
            message: format!("{file_name}: {message}"),
            chain,
            related,
        });
        return;
    };

    if !virtual_text || file.transformed.is_none() {
        let (from, to) = (
            file.lines.offset(&file.original, start),
            file.lines.offset(&file.original, end),
        );
        let flagged = file.original.get(from as usize..to as usize).unwrap_or("");
        if diagnostics::is_legacy_lib_complaint(code, flagged) {
            return;
        }
    }

    let (range, transformed) = if virtual_text {
        (
            file.compiler_offset(start)..file.compiler_offset(end),
            file.transformed.as_ref(),
        )
    } else {
        // This snapshot was given the file exactly as it is on disk.
        (
            file.lines.offset(&file.original, start)..file.lines.offset(&file.original, end),
            None,
        )
    };

    let mut full_message = message.clone();
    for (_, line) in &chain {
        full_message.push('\n');
        full_message.push_str(line);
    }
    let context = FileContext::new(file_name, &file.original, transformed, disabled);
    let outcome = diagnostics::rewrite(&context, range, code, &full_message);

    if let Some(range) = outcome.keep {
        out.push(Diagnostic {
            location: Some(Location {
                file: file_name.to_string(),
                start: range.start,
                end: range.end,
            }),
            severity,
            code,
            message,
            chain,
            related,
        });
    }
    for synthetic in outcome.added {
        out.push(Diagnostic {
            location: Some(Location {
                file: file_name.to_string(),
                start: synthetic.range.start,
                end: synthetic.range.end,
            }),
            severity: synthetic.severity,
            code: synthetic.code,
            message: synthetic.message,
            chain: Vec::new(),
            related: Vec::new(),
        });
    }
}

fn relative_path(path: &str, base: &str) -> String {
    let base = base.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix(base) {
        if let Some(rest) = rest.strip_prefix('/') {
            return rest.to_string();
        }
    }
    let path_parts: Vec<&str> = path.split('/').collect();
    let base_parts: Vec<&str> = base.split('/').collect();
    let common = path_parts
        .iter()
        .zip(&base_parts)
        .take_while(|(a, b)| a == b)
        .count();
    if common <= 1 {
        return path.to_string();
    }
    let mut parts: Vec<&str> = vec![".."; base_parts.len() - common];
    parts.extend(&path_parts[common..]);
    parts.join("/")
}

struct Printer<'a> {
    files: &'a mut Files,
    cwd: &'a str,
    pretty: bool,
}

const RESET: &str = "\x1b[0m";
const RED: &str = "\x1b[91m";
const YELLOW: &str = "\x1b[93m";
const CYAN: &str = "\x1b[96m";
const GREY: &str = "\x1b[90m";
const INVERSE: &str = "\x1b[7m";

impl Printer<'_> {
    fn label(severity: Severity) -> (&'static str, &'static str) {
        match severity {
            Severity::Error => ("error", RED),
            Severity::Warning => ("warning", YELLOW),
        }
    }

    fn line_and_column(&mut self, location: &Location) -> (u32, u32) {
        match self.files.get(&location.file) {
            Some(file) => {
                let position = file.lines.position(&file.original, location.start);
                (position.line + 1, position.character + 1)
            }
            None => (1, 1),
        }
    }

    fn print(&mut self, diagnostic: &Diagnostic, out: &mut impl Write) -> io::Result<()> {
        let (label, color) = Self::label(diagnostic.severity);
        match &diagnostic.location {
            Some(location) => {
                let path = relative_path(&location.file, self.cwd);
                let (line, column) = self.line_and_column(location);
                if self.pretty {
                    write!(
                        out,
                        "{CYAN}{path}{RESET}:{YELLOW}{line}{RESET}:{YELLOW}{column}{RESET} - {color}{label}{RESET}{GREY} TS{}: {RESET}{}",
                        diagnostic.code, diagnostic.message
                    )?;
                } else {
                    write!(
                        out,
                        "{path}({line},{column}): {label} TS{}: {}",
                        diagnostic.code, diagnostic.message
                    )?;
                }
            }
            None => {
                if self.pretty {
                    write!(
                        out,
                        "{color}{label}{RESET}{GREY} TS{}: {RESET}{}",
                        diagnostic.code, diagnostic.message
                    )?;
                } else {
                    write!(out, "{label} TS{}: {}", diagnostic.code, diagnostic.message)?;
                }
            }
        }
        writeln!(out)?;
        for (depth, line) in &diagnostic.chain {
            writeln!(out, "{}{line}", "  ".repeat(*depth))?;
        }
        if self.pretty {
            if let Some(location) = &diagnostic.location {
                self.print_frame(location, color, "", out)?;
            }
            for related in &diagnostic.related {
                if let Some(location) = &related.location {
                    let path = relative_path(&location.file, self.cwd);
                    let (line, column) = self.line_and_column(location);
                    writeln!(
                        out,
                        "  {CYAN}{path}{RESET}:{YELLOW}{line}{RESET}:{YELLOW}{column}{RESET}"
                    )?;
                    self.print_frame(location, CYAN, "    ", out)?;
                }
                writeln!(out, "    {}", related.message)?;
            }
            writeln!(out)?;
        }
        Ok(())
    }

    fn print_frame(
        &mut self,
        location: &Location,
        color: &str,
        indent: &str,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let Some(file) = self.files.get(&location.file) else {
            return Ok(());
        };
        let start = file.lines.position(&file.original, location.start);
        let end = file.lines.position(&file.original, location.end);
        let text = file
            .lines
            .line_text(&file.original, start.line)
            .replace('\t', " ");
        let line_length = text.encode_utf16().count() as u32;
        let last = if end.line == start.line {
            end.character
        } else {
            line_length
        };
        let width = last.saturating_sub(start.character).max(1);
        let number = (start.line + 1).to_string();
        writeln!(out)?;
        writeln!(out, "{indent}{INVERSE}{number}{RESET} {text}")?;
        writeln!(
            out,
            "{indent}{INVERSE}{}{RESET} {color}{}{}{RESET}",
            " ".repeat(number.len()),
            " ".repeat(start.character as usize),
            "~".repeat(width as usize),
        )
    }

    fn summary(&mut self, errors: &[&Diagnostic], out: &mut impl Write) -> io::Result<()> {
        if errors.is_empty() {
            return Ok(());
        }
        let mut per_file: BTreeMap<String, (usize, u32)> = BTreeMap::new();
        let mut order = Vec::new();
        for error in errors {
            if let Some(location) = &error.location {
                let (line, _) = self.line_and_column(location);
                let path = relative_path(&location.file, self.cwd);
                if !per_file.contains_key(&path) {
                    order.push(path.clone());
                }
                per_file.entry(path).or_insert((0, line)).0 += 1;
            }
        }
        let count = errors.len();
        match (count, order.len()) {
            (1, 1) => {
                let (_, line) = per_file[&order[0]];
                writeln!(out, "Found 1 error in {}{GREY}:{line}{RESET}\n", order[0])
            }
            (_, 1) => {
                let (_, line) = per_file[&order[0]];
                writeln!(
                    out,
                    "Found {count} errors in the same file, starting at: {}{GREY}:{line}{RESET}\n",
                    order[0]
                )
            }
            (1, _) => writeln!(out, "Found 1 error.\n"),
            (_, 0) => writeln!(out, "Found {count} errors.\n"),
            (_, files) => {
                writeln!(out, "Found {count} errors in {files} files.\n")?;
                writeln!(out, "Errors  Files")?;
                for path in &order {
                    let (errors, line) = per_file[path];
                    writeln!(out, "{errors:>6}  {path}{GREY}:{line}{RESET}")?;
                }
                writeln!(out)
            }
        }
    }
}

fn find_config(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join("tsconfig.json"))
        .find(|candidate| candidate.is_file())
}

fn is_true(options: &Map<String, Value>, key: &str) -> bool {
    options.get(key).and_then(Value::as_bool) == Some(true)
}

fn as_strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

struct Program {
    snapshot: Value,
    project: Value,
}

fn create_program(
    api: &mut Api,
    definition: &Value,
    layer: Option<&Map<String, Value>>,
) -> Result<Program, String> {
    let mut params = json!({ "createPrograms": [definition] });
    if let Some(files) = layer {
        params["fileSystem"] = json!({ "kind": "layer", "files": files });
    }
    let response = api.request("createSnapshot", params)?;
    let project = response
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|projects| projects.first())
        .and_then(|project| project.get("handle"))
        .cloned()
        .ok_or("createSnapshot: no project was created")?;
    Ok(Program {
        snapshot: response.get("snapshot").cloned().unwrap_or(Value::Null),
        project,
    })
}

fn program_request(api: &mut Api, method: &str, program: &Program) -> Result<Vec<Value>, String> {
    let response = api.request(
        method,
        json!({ "snapshot": program.snapshot, "project": program.project }),
    )?;
    Ok(response.as_array().cloned().unwrap_or_default())
}

fn emit(api: &mut Api, program: &Program, only: Option<u32>) -> Result<Value, String> {
    let mut params = json!({ "snapshot": program.snapshot, "project": program.project });
    if let Some(only) = only {
        params["emitOnly"] = json!(only);
    }
    api.request("emit", params)
}

/// Builds the virtual file system layer for one rewriting mode.
fn build_layer(names: &[String], files: &Files, mode: Mode) -> Map<String, Value> {
    let mut layer = Map::new();
    for name in names {
        if !files.is_user_source(name) {
            continue;
        }
        let Ok(text) = fs::read_to_string(name) else {
            continue;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Some(output) = transform::transform(text, name, mode) {
            layer.insert(name.clone(), Value::String(output.text));
        }
    }
    layer
}

pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    let flags: Vec<String> = args
        .iter()
        .map(|argument| normalized_flag(argument))
        .collect();
    if flags
        .iter()
        .any(|flag| PASSTHROUGH_FLAGS.contains(&flag.as_str()))
    {
        return passthrough(upstream, args);
    }
    for (unsupported, name) in [
        (["--build", "-b"], "--build"),
        (["--watch", "-w"], "--watch"),
    ] {
        if flags
            .iter()
            .any(|flag| unsupported.contains(&flag.as_str()))
        {
            eprintln!("tsover: {name} is not supported by this proof of concept yet.");
            return 1;
        }
    }
    let rewrite_operators = flags.iter().any(|flag| flag == REWRITE_FLAG);
    let args: Vec<String> = args
        .iter()
        .filter(|argument| normalized_flag(argument) != REWRITE_FLAG)
        .cloned()
        .collect();

    match compile(upstream, &args, rewrite_operators) {
        Ok(Some(code)) => code,
        Ok(None) => passthrough(upstream, &args),
        Err(error) => {
            eprintln!("tsover: {error}");
            1
        }
    }
}

/// Returns `None` when there is nothing to compile and the stock compiler
/// should answer instead (it prints its usage text).
fn compile(
    upstream: &Upstream,
    args: &[String],
    rewrite_operators: bool,
) -> Result<Option<i32>, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let mut api = Api::spawn(upstream, &cwd)
        .map_err(|error| format!("cannot start {}: {error}", upstream.exe.display()))?;

    let initialized = api.request("initialize", Value::Null)?;
    let cwd_text = initialized
        .get("currentDirectory")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| cwd.to_string_lossy().replace('\\', "/"));

    let command_line = api.request("parseCommandLine", json!({ "commandLine": args }))?;
    let mut options = command_line
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut root_files = as_strings(command_line.get("fileNames"));
    let mut project_references = Value::Null;
    let mut config_errors: Vec<Value> = command_line
        .get("errors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if root_files.is_empty() {
        let config = match options.get("project").and_then(Value::as_str) {
            Some(project) => {
                let path = PathBuf::from(project);
                if path.is_dir() {
                    path.join("tsconfig.json")
                } else {
                    path
                }
            }
            None => match find_config(Path::new(&cwd_text)) {
                Some(config) => config,
                None => return Ok(None),
            },
        };
        let config_text = config.to_string_lossy().replace('\\', "/");
        let parsed = api.request("parseConfigFile", json!({ "file": config_text }))?;
        root_files = as_strings(parsed.get("fileNames"));
        project_references = parsed
            .get("projectReferences")
            .cloned()
            .unwrap_or(Value::Null);
        config_errors.extend(
            parsed
                .get("errors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        // Options given on the command line win over the config file's.
        let mut merged = parsed
            .get("options")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (key, value) in options {
            merged.insert(key, value);
        }
        options = merged;
    }
    options.remove("project");

    let pretty = match options.get("pretty").and_then(Value::as_bool) {
        Some(pretty) => pretty,
        None => io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let no_emit = is_true(&options, "noEmit");
    let no_emit_on_error = is_true(&options, "noEmitOnError");
    let declaration_only = is_true(&options, "emitDeclarationOnly");
    let declarations = is_true(&options, "declaration") || is_true(&options, "composite");

    let mut files = Files {
        lib_dir: upstream.lib_dir.to_string_lossy().replace('\\', "/"),
        disabled: false,
        cache: HashMap::new(),
    };
    let mut all: Vec<Diagnostic> = Vec::new();
    for error in &config_errors {
        convert(error, &mut files, false, &mut all);
    }

    let mut emit_skipped = no_emit;
    if !root_files.is_empty() {
        let mut definition = json!({ "rootFiles": root_files, "compilerOptions": options });
        if !project_references.is_null() {
            definition["options"] = json!({ "projectReferences": project_references });
        }

        // The untouched program: it says which files exist, and its JavaScript
        // is exactly what the stock compiler would have produced.
        let plain = create_program(&mut api, &definition, None)?;
        let names = as_strings(Some(&api.request(
            "getSourceFileNames",
            json!({ "snapshot": plain.snapshot, "project": plain.project }),
        )?));
        files.disabled = names
            .iter()
            .any(|name| name.contains("tsover-runtime") && name.ends_with("/disable.d.ts"));

        let check_layer = build_layer(&names, &files, Mode::Check);
        let checked = if check_layer.is_empty() {
            None
        } else {
            Some(create_program(&mut api, &definition, Some(&check_layer))?)
        };
        let program = checked.as_ref().unwrap_or(&plain);

        let mut raw = program_request(&mut api, "getConfigFileParsingDiagnostics", program)?;
        raw.extend(program_request(&mut api, "getProgramDiagnostics", program)?);
        let syntactic = program_request(&mut api, "getSyntacticDiagnostics", program)?;
        if syntactic.is_empty() {
            raw.extend(program_request(
                &mut api,
                "getSemanticDiagnostics",
                program,
            )?);
            raw.extend(program_request(&mut api, "getGlobalDiagnostics", program)?);
            if raw.is_empty() && declarations {
                raw.extend(program_request(
                    &mut api,
                    "getDeclarationDiagnostics",
                    program,
                )?);
            }
        } else {
            raw.extend(syntactic);
        }
        for diagnostic in &raw {
            convert(diagnostic, &mut files, true, &mut all);
        }

        let has_errors = all
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error);
        if !no_emit {
            if no_emit_on_error && has_errors {
                emit_skipped = true;
            } else {
                let mut emitted: Vec<(Value, bool)> = Vec::new();
                match &checked {
                    None => emitted.push((emit(&mut api, &plain, None)?, true)),
                    Some(checked) => {
                        if !declaration_only {
                            // JavaScript never comes from the text the checker
                            // saw: that text carries its type-only scaffolding
                            // and rewrites 'use gpu' functions too.
                            let runtime_layer = if rewrite_operators {
                                build_layer(&names, &files, Mode::Runtime)
                            } else {
                                Map::new()
                            };
                            if runtime_layer.is_empty() {
                                emitted.push((emit(&mut api, &plain, Some(EMIT_ONLY_JS))?, false));
                            } else {
                                let runtime =
                                    create_program(&mut api, &definition, Some(&runtime_layer))?;
                                emitted
                                    .push((emit(&mut api, &runtime, Some(EMIT_ONLY_JS))?, false));
                            }
                        }
                        // Declarations need the types of overloaded operators.
                        emitted.push((emit(&mut api, checked, Some(EMIT_ONLY_DTS))?, true));
                    }
                }
                for (result, virtual_text) in &emitted {
                    if let Some(items) = result.get("diagnostics").and_then(Value::as_array) {
                        for item in items {
                            convert(item, &mut files, *virtual_text, &mut all);
                        }
                    }
                }
            }
        }
    }

    // Stable, readable order: global diagnostics first, then by position.
    all.sort_by(|a, b| {
        let key = |diagnostic: &Diagnostic| {
            diagnostic
                .location
                .as_ref()
                .map(|location| (location.file.clone(), location.start))
        };
        key(a).cmp(&key(b))
    });
    all.dedup_by(|a, b| a.location == b.location && a.code == b.code && a.message == b.message);

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut printer = Printer {
        files: &mut files,
        cwd: &cwd_text,
        pretty,
    };
    for diagnostic in &all {
        printer
            .print(diagnostic, &mut out)
            .map_err(|error| error.to_string())?;
    }
    let errors: Vec<&Diagnostic> = all
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .collect();
    if pretty {
        printer
            .summary(&errors, &mut out)
            .map_err(|error| error.to_string())?;
    }

    Ok(Some(if errors.is_empty() {
        0
    } else if emit_skipped && !no_emit {
        1
    } else {
        2
    }))
}

#[cfg(test)]
mod tests {
    use super::relative_path;

    #[test]
    fn prints_paths_relative_to_the_working_directory() {
        assert_eq!(relative_path("/a/b/src/x.ts", "/a/b"), "src/x.ts");
        assert_eq!(relative_path("/a/b/src/x.ts", "/a/b/"), "src/x.ts");
        assert_eq!(relative_path("/a/c/x.ts", "/a/b/d"), "../../c/x.ts");
        assert_eq!(relative_path("/other/x.ts", "/a/b"), "/other/x.ts");
    }
}
