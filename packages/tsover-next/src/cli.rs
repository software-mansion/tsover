//! `tsc`, driven through the native compiler's API.
//!
//! The stock compiler runs as a child process in `--api` mode. Files that
//! contain an operator scope are handed to it through the API's per-snapshot
//! virtual file system, so nothing is written to disk and the compiler itself
//! never learns that the text it checks differs from the text on disk.
//!
//! `--build` lives in `build.rs` and `--watch` in `watch.rs`.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::report::{self, Diagnostic, Files, Printer};
use crate::sourcemap::{self, TextMapping};
use crate::transform::{self, Mode};
use crate::upstream::Upstream;
use crate::{build, watch};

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
pub const REWRITE_FLAG: &str = "--rewriteoperators";

pub const EMIT_ONLY_JS: u32 = 1;
pub const EMIT_ONLY_DTS: u32 = 2;

pub fn normalized_flag(argument: &str) -> String {
    argument.to_ascii_lowercase()
}

pub fn has_flag(args: &[String], names: &[&str]) -> bool {
    args.iter()
        .any(|argument| names.contains(&normalized_flag(argument).as_str()))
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

/// Splits off tsover's own flags.
pub fn take_rewrite_flag(args: &[String]) -> (Vec<String>, bool) {
    let rewrite = args
        .iter()
        .any(|argument| normalized_flag(argument) == REWRITE_FLAG);
    let rest = args
        .iter()
        .filter(|argument| normalized_flag(argument) != REWRITE_FLAG)
        .cloned()
        .collect();
    (rest, rewrite)
}

pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    // Like stock `tsc`, build mode needs `--build` to come first. Its flags
    // differ (`-v` is `--verbose` there), so it is told apart first.
    if args
        .first()
        .is_some_and(|first| matches!(normalized_flag(first).as_str(), "--build" | "-b"))
    {
        return build::run(upstream, &args[1..]);
    }
    if has_flag(args, PASSTHROUGH_FLAGS) {
        return passthrough(upstream, args);
    }
    let (args, rewrite_operators) = take_rewrite_flag(args);
    if has_flag(&args, &["--watch", "-w"]) {
        return watch::compile(upstream, &args, rewrite_operators);
    }

    let mut session = match Session::start(upstream, &[]) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("tsover: {error}");
            return 1;
        }
    };
    match compile(&mut session, &args, rewrite_operators, true) {
        Ok(Compilation::Compiled(compiled)) => {
            let stdout = io::stdout();
            let mut out = stdout.lock();
            match print(&mut session, &compiled, &mut out) {
                Ok(()) => compiled.exit_code,
                Err(error) => {
                    eprintln!("tsover: {error}");
                    1
                }
            }
        }
        Ok(Compilation::Stock) => {
            drop(session);
            passthrough(upstream, &args)
        }
        Ok(Compilation::Incremental(config)) => {
            drop(session);
            build::run(
                upstream,
                &incremental_build_args(&args, &config, rewrite_operators),
            )
        }
        Err(error) => {
            eprintln!("tsover: {error}");
            1
        }
    }
}

/// `tsc -b` arguments that build `config` with the flags of a `tsc -p`
/// command line made only of `BUILD_COMPATIBLE_OPTIONS`.
fn incremental_build_args(args: &[String], config: &Path, rewrite_operators: bool) -> Vec<String> {
    let mut build_args = vec![config.to_string_lossy().into_owned()];
    let mut rest = args.iter();
    while let Some(argument) = rest.next() {
        if matches!(normalized_flag(argument).as_str(), "-p" | "--project") {
            rest.next();
        } else {
            build_args.push(argument.clone());
        }
    }
    if rewrite_operators {
        build_args.push("--rewriteOperators".to_string());
    }
    build_args
}

/// One API process, reused across compilations in watch mode.
pub struct Session {
    pub api: Api,
    pub cwd_text: String,
    pub files: Files,
    snapshots: Vec<Value>,
}

impl Session {
    pub fn start(upstream: &Upstream, callbacks: &[&str]) -> Result<Self, String> {
        let cwd = std::env::current_dir()
            .map_err(|error| format!("cannot read the working directory: {error}"))?;
        let mut api = Api::spawn(upstream, &cwd, callbacks)?;
        let initialized = api.request("initialize", Value::Null)?;
        let cwd_text = initialized
            .get("currentDirectory")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| cwd.to_string_lossy().replace('\\', "/"));
        Ok(Self {
            api,
            cwd_text,
            files: Files::new(upstream.lib_dir.to_string_lossy().replace('\\', "/")),
            snapshots: Vec::new(),
        })
    }

    /// Releases the snapshots of the previous compilation.
    pub fn release_snapshots(&mut self) {
        for snapshot in std::mem::take(&mut self.snapshots) {
            let _ = self.api.request("release", json!({ "snapshot": snapshot }));
        }
    }
}

pub fn find_config(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join("tsconfig.json"))
        .find(|candidate| candidate.is_file())
}

pub fn is_true(options: &Map<String, Value>, key: &str) -> bool {
    options.get(key).and_then(Value::as_bool) == Some(true)
}

pub fn as_strings(value: Option<&Value>) -> Vec<String> {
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

pub struct Program {
    pub snapshot: Value,
    pub project: Value,
}

pub fn create_program(
    session: &mut Session,
    definition: &Value,
    layer: Option<&Map<String, Value>>,
) -> Result<Program, String> {
    let mut params = json!({ "createPrograms": [definition] });
    if let Some(files) = layer {
        params["fileSystem"] = json!({ "kind": "layer", "files": files });
    }
    let response = session.api.request("createSnapshot", params)?;
    let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
    if !snapshot.is_null() {
        session.snapshots.push(snapshot.clone());
    }
    let project = response
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|projects| projects.first())
        .and_then(|project| project.get("handle"))
        .cloned()
        .ok_or("createSnapshot: no project was created")?;
    Ok(Program { snapshot, project })
}

pub fn program_request(
    session: &mut Session,
    method: &str,
    program: &Program,
) -> Result<Value, String> {
    session.api.request(
        method,
        json!({ "snapshot": program.snapshot, "project": program.project }),
    )
}

fn program_diagnostics(
    session: &mut Session,
    method: &str,
    program: &Program,
) -> Result<Vec<Value>, String> {
    Ok(program_request(session, method, program)?
        .as_array()
        .cloned()
        .unwrap_or_default())
}

/// One emitted file, before it is written.
pub struct Output {
    pub file: String,
    pub text: String,
    pub source: Option<String>,
}

fn outputs_of(response: &Value) -> Vec<Output> {
    response
        .get("outputFiles")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(Output {
                        file: item.get("fileName")?.as_str()?.to_string(),
                        text: item.get("text")?.as_str()?.to_string(),
                        source: item
                            .get("sourceFileName")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Lexically normalizes an absolute path with forward slashes.
pub fn normalize_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                parts.pop();
            }
            Component::CurDir | Component::RootDir => {}
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned());
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
        }
    }
    let joined = parts.join("/");
    if cfg!(windows)
        && path
            .components()
            .next()
            .is_some_and(|c| matches!(c, Component::Prefix(_)))
    {
        joined
    } else {
        format!("/{joined}")
    }
}

/// Rewritten sources, keyed by file name, for remapping source maps.
pub struct Rewritten {
    files: HashMap<String, (String, transform::Transformed)>,
}

impl Rewritten {
    pub fn new() -> Self {
        Self {
            files: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn contains(&self, file: &str) -> bool {
        self.files.contains_key(file)
    }

    pub fn insert(&mut self, file: &str, original: String, transformed: transform::Transformed) {
        self.files.insert(file.to_string(), (original, transformed));
    }

    /// Rewrites `names` in `mode`, keeping the rewritten text for a layer.
    pub fn collect(names: &[String], files: &Files, mode: Mode) -> (Self, Map<String, Value>) {
        let mut rewritten = Self::new();
        let mut layer = Map::new();
        for name in names {
            if !files.is_user_source(name) {
                continue;
            }
            let Ok(text) = fs::read_to_string(name) else {
                continue;
            };
            let text = text
                .strip_prefix('\u{feff}')
                .map(str::to_string)
                .unwrap_or(text);
            if let Some(output) = transform::transform(&text, name, mode) {
                layer.insert(name.clone(), Value::String(output.text.clone()));
                rewritten.insert(name, text, output);
            }
        }
        (rewritten, layer)
    }

    /// Translates the source maps of `output` (a `.map` file, or JavaScript
    /// with an inline map) from rewritten text back to the original.
    pub fn remap(&self, output: &mut Output) {
        if self.files.is_empty() {
            return;
        }
        let mappings: HashMap<&str, TextMapping> = self
            .files
            .iter()
            .map(|(name, (original, transformed))| {
                (
                    name.as_str(),
                    TextMapping::new(original, &transformed.text, &transformed.map),
                )
            })
            .collect();
        let directory = Path::new(&output.file)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let lower = output.file.to_ascii_lowercase();
        let remapped = if lower.ends_with(".map") {
            let source_root = serde_json::from_str::<Value>(&output.text)
                .ok()
                .and_then(|map| map.get("sourceRoot")?.as_str().map(str::to_string))
                .unwrap_or_default();
            sourcemap::remap_text(&output.text, |_, source| {
                resolve_source(&directory, &source_root, source, &mappings)
                    .and_then(|name| mappings.get(name))
            })
        } else if lower.ends_with(".js")
            || lower.ends_with(".mjs")
            || lower.ends_with(".cjs")
            || lower.ends_with(".jsx")
        {
            sourcemap::remap_inline(&output.text, |_, source| {
                resolve_source(&directory, "", source, &mappings)
                    .and_then(|name| mappings.get(name))
            })
        } else {
            None
        };
        if let Some(text) = remapped {
            output.text = text;
        }
    }
}

impl Default for Rewritten {
    fn default() -> Self {
        Self::new()
    }
}

/// Finds which rewritten file a source map's `sources` entry names.
fn resolve_source<'a, T>(
    directory: &Path,
    source_root: &str,
    source: &str,
    candidates: &'a HashMap<&str, T>,
) -> Option<&'a str> {
    let source = source.strip_prefix("file://").unwrap_or(source);
    let resolved = if Path::new(source).is_absolute() {
        normalize_path(Path::new(source))
    } else {
        let mut base = directory.to_path_buf();
        if !source_root.is_empty() && !source_root.contains("://") {
            base = base.join(source_root);
        }
        normalize_path(&base.join(source))
    };
    if let Some((name, _)) = candidates.get_key_value(resolved.as_str()) {
        return Some(name);
    }
    // With `sourceRoot`, entries are relative to a directory the map does
    // not record. Fall back to an unambiguous suffix match.
    let mut rest = source;
    while let Some(stripped) = rest.strip_prefix("../").or_else(|| rest.strip_prefix("./")) {
        rest = stripped;
    }
    let suffix = format!("/{rest}");
    let mut matches = candidates.keys().filter(|name| name.ends_with(&suffix));
    match (matches.next(), matches.next()) {
        (Some(name), None) => Some(name),
        _ => None,
    }
}

/// Writes emitted files, reporting failures like the compiler does.
pub fn write_outputs(outputs: &[Output], diagnostics: &mut Vec<Diagnostic>) -> Vec<String> {
    let mut written = Vec::new();
    for output in outputs {
        let path = Path::new(&output.file);
        let result = match path.parent() {
            Some(parent) => fs::create_dir_all(parent),
            None => Ok(()),
        }
        .and_then(|()| fs::write(path, &output.text));
        match result {
            Ok(()) => written.push(output.file.clone()),
            Err(error) => diagnostics.push(Diagnostic {
                location: None,
                severity: crate::diagnostics::Severity::Error,
                code: 5033,
                message: format!("Could not write file '{}': {error}.", output.file),
                chain: Vec::new(),
                related: Vec::new(),
            }),
        }
    }
    written
}

/// The outcome of one compilation, ready to print.
pub struct Compiled {
    pub diagnostics: Vec<Diagnostic>,
    pub exit_code: i32,
    pub pretty: bool,
    pub emitted: Vec<String>,
    pub program_files: Vec<String>,
    pub list_files: bool,
    pub list_emitted_files: bool,
    pub statistics: Vec<(String, String)>,
    /// What a watcher needs to look at.
    pub config_file: Option<PathBuf>,
    pub root_files: Vec<String>,
    pub options: Map<String, Value>,
    pub preserve_watch_output: bool,
}

/// What `compile` decided to do.
pub enum Compilation {
    Compiled(Compiled),
    /// The stock compiler answers, with the same arguments: its usage text,
    /// or output only it can produce for a project with nothing to rewrite.
    Stock,
    /// An incremental project. `tsc -b <config>` does the same work, prints
    /// the same thing and keeps the build info the API would otherwise lose.
    Incremental(PathBuf),
}

/// Flags whose output the API cannot reproduce. When nothing in the project
/// needs rewriting, a one-shot run hands them to the stock compiler.
const STOCK_OUTPUT_OPTIONS: &[&str] = &[
    "explainFiles",
    "diagnostics",
    "extendedDiagnostics",
    "traceResolution",
    "generateTrace",
    "generateCpuProfile",
];

/// Command line options that `tsc -b` understands the same way, so an
/// incremental project given only these can be built instead.
const BUILD_COMPATIBLE_OPTIONS: &[&str] = &["project", "pretty", "listEmittedFiles", "incremental"];

fn fatal(code: u32, text: String) -> Value {
    json!({ "code": code, "category": 1, "text": text })
}

/// `one_shot` is false in watch mode, which can neither build nor hand a
/// project over to the stock compiler.
pub fn compile(
    session: &mut Session,
    args: &[String],
    rewrite_operators: bool,
    one_shot: bool,
) -> Result<Compilation, String> {
    let started = Instant::now();
    session.release_snapshots();
    session.files.clear();

    let command_line = session
        .api
        .request("parseCommandLine", json!({ "commandLine": args }))?;
    let mut options = command_line
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let command_line_options: Vec<String> = options.keys().cloned().collect();
    let mut root_files = as_strings(command_line.get("fileNames"));
    let mut project_references = Value::Null;
    let mut config_errors: Vec<Value> = command_line
        .get("errors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut config_file = None;
    // Errors that stop stock `tsc` before it builds a program.
    let mut stopped = !config_errors.is_empty();

    if !stopped {
        let files_given = !root_files.is_empty();
        let config = match options.get("project").and_then(Value::as_str) {
            Some(_) if files_given => {
                config_errors.push(fatal(
                    5042,
                    "Option 'project' cannot be mixed with source files on a command line."
                        .to_string(),
                ));
                None
            }
            Some(project) => {
                let path = PathBuf::from(project);
                if path.is_dir() {
                    let config = path.join("tsconfig.json");
                    if config.is_file() {
                        Some(config)
                    } else {
                        config_errors.push(fatal(
                            5081,
                            format!(
                                "Cannot find a tsconfig.json file at the current directory: {}.",
                                config.to_string_lossy().replace('\\', "/")
                            ),
                        ));
                        None
                    }
                } else if path.is_file() {
                    Some(path)
                } else {
                    config_errors.push(fatal(
                        5058,
                        format!("The specified path does not exist: '{project}'."),
                    ));
                    None
                }
            }
            None if files_given && is_true(&options, "ignoreConfig") => None,
            None => match find_config(Path::new(&session.cwd_text)) {
                Some(_) if files_given => {
                    config_errors.push(fatal(
                        5112,
                        "tsconfig.json is present but will not be loaded if files are specified on commandline. Use '--ignoreConfig' to skip this error.".to_string(),
                    ));
                    None
                }
                Some(config) => Some(config),
                None if files_given => None,
                None => return Ok(Compilation::Stock),
            },
        };
        stopped = !config_errors.is_empty();

        if let Some(config) = config {
            let config_text = config.to_string_lossy().replace('\\', "/");
            let parsed = session
                .api
                .request("parseConfigFile", json!({ "file": config_text }))?;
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

            let has_references = project_references
                .as_array()
                .is_some_and(|references| !references.is_empty());
            if one_shot
                && (is_true(&options, "incremental") || is_true(&options, "composite"))
                && !has_references
                && config_errors.is_empty()
                && command_line_options
                    .iter()
                    .all(|key| BUILD_COMPATIBLE_OPTIONS.contains(&key.as_str()))
            {
                return Ok(Compilation::Incremental(config));
            }
            config_file = Some(config);
        }
    }
    options.remove("project");

    let pretty = options
        .get("pretty")
        .and_then(Value::as_bool)
        .unwrap_or_else(report::default_pretty);
    let no_emit = is_true(&options, "noEmit");
    let no_emit_on_error = is_true(&options, "noEmitOnError");
    let declaration_only = is_true(&options, "emitDeclarationOnly");
    let declarations = is_true(&options, "declaration") || is_true(&options, "composite");

    let mut all: Vec<Diagnostic> = Vec::new();
    for error in &config_errors {
        report::convert(error, &mut session.files, false, &mut all);
    }

    let mut emit_skipped = no_emit;
    let mut emitted: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut statistics = Vec::new();
    if !root_files.is_empty() && !stopped {
        let mut definition = json!({ "rootFiles": root_files, "compilerOptions": options });
        if !project_references.is_null() {
            definition["options"] = json!({ "projectReferences": project_references });
        }

        // The untouched program: it says which files exist, and its JavaScript
        // is exactly what the stock compiler would have produced.
        let plain = create_program(session, &definition, None)?;
        names = as_strings(Some(&program_request(
            session,
            "getSourceFileNames",
            &plain,
        )?));
        session.files.disabled = names
            .iter()
            .any(|name| name.contains("tsover-runtime") && name.ends_with("/disable.d.ts"));

        let (checked_files, check_layer) = Rewritten::collect(&names, &session.files, Mode::Check);
        let checked = if check_layer.is_empty() {
            None
        } else {
            Some(create_program(session, &definition, Some(&check_layer))?)
        };
        let program = checked.as_ref().unwrap_or(&plain);

        if one_shot
            && check_layer.is_empty()
            && !rewrite_operators
            && STOCK_OUTPUT_OPTIONS
                .iter()
                .any(|option| is_true(&options, option))
        {
            return Ok(Compilation::Stock);
        }

        // The order of `GetDiagnosticsOfAnyProgram`: each kind only when the
        // ones before it found nothing.
        for diagnostic in &program_diagnostics(session, "getConfigFileParsingDiagnostics", program)?
        {
            report::convert(diagnostic, &mut session.files, true, &mut all);
        }
        let mut raw = program_diagnostics(session, "getSyntacticDiagnostics", program)?;
        if raw.is_empty() {
            raw = program_diagnostics(session, "getProgramDiagnostics", program)?;
            raw.extend(program_diagnostics(
                session,
                "getGlobalDiagnostics",
                program,
            )?);
            if let Some(config) = &config_file {
                locate_option_diagnostics(session, config, &mut raw);
            }
            if raw.is_empty() {
                raw.extend(program_diagnostics(
                    session,
                    "getSemanticDiagnostics",
                    program,
                )?);
                raw.extend(program_diagnostics(
                    session,
                    "getGlobalDiagnostics",
                    program,
                )?);
            }
            // Otherwise emitting reports them.
            if raw.is_empty() && no_emit && declarations {
                raw.extend(program_diagnostics(
                    session,
                    "getDeclarationDiagnostics",
                    program,
                )?);
            }
        }
        for diagnostic in &raw {
            report::convert(diagnostic, &mut session.files, true, &mut all);
        }

        let has_errors = all.iter().any(Diagnostic::is_error);
        if !no_emit {
            if no_emit_on_error && has_errors {
                emit_skipped = true;
            } else {
                let mut responses: Vec<(Value, bool)> = Vec::new();
                match &checked {
                    None => {
                        let response = emit(session, &plain, None)?;
                        emitted.extend(as_strings(response.get("emittedFiles")));
                        responses.push((response, true));
                    }
                    Some(checked) => {
                        let mut outputs: Vec<Output> = Vec::new();
                        if !declaration_only {
                            // JavaScript never comes from the text the checker
                            // saw: that text carries its type-only scaffolding
                            // and rewrites 'use gpu' functions too.
                            let (runtime_files, runtime_layer) = if rewrite_operators {
                                Rewritten::collect(&names, &session.files, Mode::Runtime)
                            } else {
                                (Rewritten::new(), Map::new())
                            };
                            let response = if runtime_layer.is_empty() {
                                emit_to_string(session, &plain, EMIT_ONLY_JS)?
                            } else {
                                let runtime =
                                    create_program(session, &definition, Some(&runtime_layer))?;
                                emit_to_string(session, &runtime, EMIT_ONLY_JS)?
                            };
                            for mut output in outputs_of(&response) {
                                runtime_files.remap(&mut output);
                                outputs.push(output);
                            }
                            responses.push((response, false));
                        }
                        // Declarations need the types of overloaded operators.
                        let response = emit_to_string(session, checked, EMIT_ONLY_DTS)?;
                        for mut output in outputs_of(&response) {
                            checked_files.remap(&mut output);
                            outputs.push(output);
                        }
                        responses.push((response, true));

                        // Write in the compiler's order: file by file.
                        let order: HashMap<&str, usize> = names
                            .iter()
                            .enumerate()
                            .map(|(index, name)| (name.as_str(), index))
                            .collect();
                        outputs.sort_by_key(|output| {
                            output
                                .source
                                .as_deref()
                                .and_then(|source| order.get(source).copied())
                                .unwrap_or(usize::MAX)
                        });
                        emitted.extend(write_outputs(&outputs, &mut all));
                    }
                }
                for (response, virtual_text) in &responses {
                    if let Some(items) = response.get("diagnostics").and_then(Value::as_array) {
                        for item in items {
                            report::convert(item, &mut session.files, *virtual_text, &mut all);
                        }
                    }
                }
            }
        }

        if is_true(&options, "diagnostics") || is_true(&options, "extendedDiagnostics") {
            statistics = program_statistics(session, program, &names, started)?;
        }
    }

    if config_file.is_none() {
        name_root_files_as_given(&mut all, args, &session.cwd_text);
    }
    report::sort_and_dedup(&mut all);
    let has_errors = all.iter().any(Diagnostic::is_error);
    let exit_code = if !has_errors {
        0
    } else if (emit_skipped && !no_emit) || stopped {
        1
    } else {
        2
    };

    Ok(Compilation::Compiled(Compiled {
        diagnostics: all,
        exit_code,
        pretty,
        emitted,
        program_files: names,
        list_files: is_true(&options, "listFiles") || is_true(&options, "explainFiles"),
        list_emitted_files: is_true(&options, "listEmittedFiles"),
        statistics,
        config_file,
        root_files,
        preserve_watch_output: is_true(&options, "preserveWatchOutput")
            || is_true(&options, "diagnostics")
            || is_true(&options, "extendedDiagnostics"),
        options,
    }))
}

/// Stock `tsc` names a missing root file the way the command line did; the
/// API only knows its absolute path.
fn name_root_files_as_given(all: &mut [Diagnostic], args: &[String], cwd: &str) {
    for diagnostic in all.iter_mut().filter(|diagnostic| diagnostic.code == 6053) {
        for argument in args.iter().filter(|argument| !argument.starts_with('-')) {
            let absolute = normalize_path(&Path::new(cwd).join(argument));
            let quoted = format!("'{absolute}'");
            if diagnostic.message.contains(&quoted) {
                diagnostic.message = diagnostic
                    .message
                    .replace(&quoted, &format!("'{argument}'"));
            }
        }
    }
}

/// A synthetic program has no config file, so problems with options come
/// without a location. Opening the configured project finds where they are.
fn locate_option_diagnostics(session: &mut Session, config: &Path, raw: &mut [Value]) {
    if raw.iter().all(|diagnostic| {
        diagnostic
            .get("fileName")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty())
    }) {
        return;
    }
    let config_text = config.to_string_lossy().replace('\\', "/");
    let Ok(response) = session
        .api
        .request("createSnapshot", json!({ "openProjects": [config_text] }))
    else {
        return;
    };
    let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
    if snapshot.is_null() {
        return;
    }
    session.snapshots.push(snapshot.clone());
    let Some(project) = response
        .get("projects")
        .and_then(Value::as_array)
        .and_then(|projects| {
            projects.iter().find(|project| {
                project.get("configFileName").and_then(Value::as_str) == Some(&config_text)
            })
        })
        .and_then(|project| project.get("handle"))
        .cloned()
    else {
        return;
    };
    let Ok(located) = session.api.request(
        "getProgramDiagnostics",
        json!({ "snapshot": snapshot, "project": project }),
    ) else {
        return;
    };
    let located = located.as_array().cloned().unwrap_or_default();
    for diagnostic in raw.iter_mut() {
        if diagnostic.get("fileName").is_some_and(|name| name != "") {
            continue;
        }
        if let Some(found) = located.iter().find(|candidate| {
            candidate.get("code") == diagnostic.get("code")
                && candidate.get("text") == diagnostic.get("text")
        }) {
            *diagnostic = found.clone();
        }
    }
}

fn emit(session: &mut Session, program: &Program, only: Option<u32>) -> Result<Value, String> {
    let mut params = json!({ "snapshot": program.snapshot, "project": program.project });
    if let Some(only) = only {
        params["emitOnly"] = json!(only);
    }
    session.api.request("emit", params)
}

fn emit_to_string(session: &mut Session, program: &Program, only: u32) -> Result<Value, String> {
    session.api.request(
        "emitToString",
        json!({ "snapshot": program.snapshot, "project": program.project, "emitOnly": only }),
    )
}

/// What `--diagnostics` reports, as far as the API can tell.
fn program_statistics(
    session: &mut Session,
    program: &Program,
    names: &[String],
    started: Instant,
) -> Result<Vec<(String, String)>, String> {
    let counts = program_request(session, "getProgramStatistics", program)?;
    let count = |key: &str| {
        counts
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .to_string()
    };
    let lines: usize = names
        .iter()
        .filter_map(|name| fs::read(name).ok())
        .map(|bytes| bytes.iter().filter(|byte| **byte == b'\n').count() + 1)
        .sum();
    Ok(vec![
        ("Files".to_string(), names.len().to_string()),
        ("Lines".to_string(), lines.to_string()),
        ("Identifiers".to_string(), count("identifierCount")),
        ("Symbols".to_string(), count("symbolCount")),
        ("Types".to_string(), count("typeCount")),
        ("Instantiations".to_string(), count("instantiationCount")),
        (
            "Total time".to_string(),
            format!("{:.3}s", started.elapsed().as_secs_f64()),
        ),
    ])
}

/// Prints `name:   value` lines aligned the way `tsc --diagnostics` does.
pub fn print_statistics(statistics: &[(String, String)], out: &mut impl Write) -> io::Result<()> {
    let width = statistics
        .iter()
        .map(|(name, value)| name.len() + 2 + value.len())
        .max()
        .unwrap_or(0);
    for (name, value) in statistics {
        let padding = width - name.len() - 1 - value.len();
        writeln!(out, "{name}:{}{value}", " ".repeat(padding))?;
    }
    Ok(())
}

/// Prints a compilation the way stock `tsc` does: diagnostics, emitted and
/// listed files, the error summary and statistics.
pub fn print(
    session: &mut Session,
    compiled: &Compiled,
    out: &mut impl Write,
) -> Result<(), String> {
    let mut printer = Printer {
        files: &mut session.files,
        cwd: &session.cwd_text,
        pretty: compiled.pretty,
    };
    let result = (|| -> io::Result<()> {
        printer.print_all(&compiled.diagnostics, out)?;
        if compiled.list_emitted_files {
            for file in &compiled.emitted {
                writeln!(out, "TSFILE: {file}")?;
            }
        }
        if compiled.list_files {
            for file in &compiled.program_files {
                writeln!(out, "{file}")?;
            }
        }
        if compiled.pretty {
            let errors: Vec<&Diagnostic> = compiled
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.is_error())
                .collect();
            printer.summary(&errors, out)?;
        }
        print_statistics(&compiled.statistics, out)?;
        out.flush()
    })();
    result.map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize_path(Path::new("/a/b/../c/./d.ts")), "/a/c/d.ts");
    }

    #[test]
    fn finds_the_source_of_a_map_entry() {
        let mut candidates: HashMap<&str, ()> = HashMap::new();
        candidates.insert("/p/src/main.ts", ());
        candidates.insert("/p/lib/main.ts", ());
        assert_eq!(
            resolve_source(
                Path::new("/p/out/src"),
                "",
                "../../src/main.ts",
                &candidates
            ),
            Some("/p/src/main.ts")
        );
        assert_eq!(
            resolve_source(Path::new("/x"), "/somewhere/", "lib/main.ts", &candidates),
            Some("/p/lib/main.ts")
        );
        assert_eq!(
            resolve_source(Path::new("/x"), "/somewhere/", "main.ts", &candidates),
            None,
            "ambiguous"
        );
    }

    #[test]
    fn aligns_statistics() {
        let mut out = Vec::new();
        print_statistics(
            &[
                ("Files".to_string(), "91".to_string()),
                ("Memory allocs".to_string(), "272646".to_string()),
            ],
            &mut out,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Files:             91\nMemory allocs: 272646\n"
        );
    }
}
