//! `tsc --build`, on top of the compiler's own build orchestrator.
//!
//! The API exposes the orchestrator stock `tsc -b` uses, so build order,
//! up-to-date checks, `.tsbuildinfo` files and stop-on-error behaviour are
//! upstream's. What tsover adds goes through file system callbacks:
//!
//! * Reads of user sources with an operator scope are answered with the
//!   checked rewrite, so the orchestrator type-checks and declares overloads.
//! * JavaScript written from such a file is held back and replaced by what
//!   the compiler emits for the original text (or for the runtime rewrite
//!   with `--rewriteOperators`), so output matches non-build mode.
//! * `.d.ts.map` files are translated back to the original text.
//!
//! The orchestrator's console output never reaches the API client, so
//! diagnostics, `--verbose` status lines and summaries are printed here.
//! `--clean` and `--dry` touch no file contents and go to the stock compiler.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::api::Callbacks;
use crate::cli::{
    self, as_strings, normalized_flag, passthrough, take_rewrite_flag, Output, Rewritten, Session,
};
use crate::report::{self, Diagnostic, Files, Printer};
use crate::transform::{self, Mode};
use crate::upstream::Upstream;
use crate::watch;

/// Boolean flags `tsc -b` accepts, lowercased, with their short forms.
const BOOLEAN_FLAGS: &[&str] = &[
    "--help",
    "-h",
    "-?",
    "--watch",
    "-w",
    "--preservewatchoutput",
    "--listfiles",
    "--explainfiles",
    "--listemittedfiles",
    "--pretty",
    "--traceresolution",
    "--diagnostics",
    "--extendeddiagnostics",
    "--incremental",
    "-i",
    "--declaration",
    "--declarationmap",
    "--emitdeclarationonly",
    "--sourcemap",
    "--inlinesourcemap",
    "--nocheck",
    "--deduplicatepackages",
    "--noemit",
    "--assumechangesonlyaffectdirectdependencies",
    "--quiet",
    "-q",
    "--singlethreaded",
    "--runexternalcode",
    "--verbose",
    "-v",
    "--dry",
    "-d",
    "--force",
    "-f",
    "--clean",
    "--stopbuildonerrors",
];

/// Flags of `tsc -b` that take a value.
const VALUE_FLAGS: &[&str] = &[
    "--generatecpuprofile",
    "--generatetrace",
    "--locale",
    "--pprofdir",
    "--checkers",
    "--builders",
];

/// The build command line, as far as tsover needs to understand it.
#[derive(Clone, Debug, Default)]
pub struct Flags {
    pub projects: Vec<String>,
    /// Boolean flags that were given, lowercased and in long form.
    set: HashSet<String>,
    pretty: Option<bool>,
    /// A flag tsover does not know; the stock compiler reports it.
    pub unknown: bool,
}

impl Flags {
    pub fn parse(args: &[String]) -> Self {
        let mut flags = Self::default();
        let mut index = 0;
        while index < args.len() {
            let argument = &args[index];
            index += 1;
            if !argument.starts_with('-') {
                flags.projects.push(argument.clone());
                continue;
            }
            let name = normalized_flag(argument);
            if VALUE_FLAGS.contains(&name.as_str()) {
                index += 1;
                continue;
            }
            if !BOOLEAN_FLAGS.contains(&name.as_str()) {
                flags.unknown = true;
                continue;
            }
            let mut value = true;
            if let Some(next) = args.get(index) {
                match next.as_str() {
                    "true" => index += 1,
                    "false" => {
                        value = false;
                        index += 1;
                    }
                    _ => {}
                }
            }
            let long = match name.as_str() {
                "-w" => "--watch",
                "-i" => "--incremental",
                "-q" => "--quiet",
                "-v" => "--verbose",
                "-d" => "--dry",
                "-f" => "--force",
                "-h" | "-?" => "--help",
                other => other,
            }
            .to_string();
            if long == "--pretty" {
                flags.pretty = Some(value);
            } else if value {
                flags.set.insert(long);
            } else {
                flags.set.remove(&long);
            }
        }
        flags
    }

    pub fn has(&self, long: &str) -> bool {
        self.set.contains(long)
    }

    pub fn pretty(&self) -> bool {
        self.pretty.unwrap_or_else(report::default_pretty)
    }

    /// Whether output has to be told apart per project, which takes one
    /// build request per project.
    pub fn per_project(&self) -> bool {
        self.has("--verbose") || self.has("--listemittedfiles")
    }
}

pub fn run(upstream: &Upstream, args: &[String]) -> i32 {
    let (args, rewrite_operators) = take_rewrite_flag(args);
    let flags = Flags::parse(&args);
    let mut stock = vec!["--build".to_string()];
    stock.extend(args.iter().cloned());
    // Unknown flags and help are the stock compiler's to report. `--clean`
    // and `--dry` only look at timestamps and build info, never at sources.
    if flags.unknown || flags.has("--help") || flags.has("--clean") || flags.has("--dry") {
        return passthrough(upstream, &stock);
    }
    if flags.has("--watch") {
        return watch::build(upstream, &args, &flags, rewrite_operators);
    }
    let mut builder = match Builder::start(upstream, &args, flags, rewrite_operators) {
        Ok(builder) => builder,
        Err(error) => {
            eprintln!("tsover: {error}");
            return 1;
        }
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match builder.build(&mut out) {
        Ok(outcome) => {
            let _ = builder.print_summary(&outcome, &mut out);
            outcome.status
        }
        Err(error) => {
            let _ = out.flush();
            eprintln!("tsover: {error}");
            1
        }
    }
}

const OUTPUT_KINDS: &[&str] = &[".js.map", ".js", ".d.ts.map", ".d.ts"];

/// Puts emitted files in the order stock `tsc` emits them: source by source in
/// program order, each source's JavaScript, then its declarations, and
/// anything else (build info) last. `sources` is the program order.
fn order_outputs(written: &mut [String], sources: &[String]) {
    // A source's outputs share its path without extension, give or take the
    // directories in front (`outDir` and `rootDir`).
    fn stem(path: &str) -> &str {
        let lower = path.to_ascii_lowercase();
        for extension in [
            ".d.ts.map",
            ".js.map",
            ".d.ts",
            ".d.mts",
            ".d.cts",
            ".tsx",
            ".ts",
            ".mts",
            ".cts",
            ".jsx",
            ".js",
            ".mjs",
            ".cjs",
        ] {
            if lower.ends_with(extension) {
                return &path[..path.len() - extension.len()];
            }
        }
        path
    }
    fn shared_tail(a: &str, b: &str) -> usize {
        a.rsplit('/')
            .zip(b.rsplit('/'))
            .take_while(|(a, b)| a == b)
            .count()
    }
    let key = |file: &String| {
        let kind = OUTPUT_KINDS
            .iter()
            .position(|kind| file.to_ascii_lowercase().ends_with(kind));
        let Some(kind) = kind else {
            return (usize::MAX, usize::MAX);
        };
        let source = sources
            .iter()
            .enumerate()
            .map(|(index, source)| (shared_tail(stem(source), stem(file)), index))
            .filter(|(shared, _)| *shared > 0)
            .max_by_key(|(shared, index)| (*shared, usize::MAX - index))
            .map_or(usize::MAX - 1, |(_, index)| index);
        (source, kind)
    };
    written.sort_by_key(key);
}

/// What the compiler reads and writes while the orchestrator builds.
struct Host<'a> {
    files: &'a mut Files,
    phase: Phase,
    /// Files read with their checked rewrite, for `.d.ts.map` files.
    checked: &'a mut Rewritten,
    /// Runtime rewrites handed out while re-emitting JavaScript.
    runtime: &'a mut Rewritten,
    /// JavaScript that may have been emitted from rewritten text, held back
    /// until it is known whether to replace it.
    held: &'a mut Vec<Output>,
    /// Everything written, in order, for `--listEmittedFiles`.
    written: &'a mut Vec<String>,
    /// Everything read outside the compiler's libs, for watch mode.
    reads: &'a mut Vec<String>,
    rewrite_operators: bool,
}

/// Build info written under `--rewriteOperators` carries this after the
/// compiler version. Stock `tsc` then sees a different version and rebuilds,
/// and so does tsover whenever the mode changes: JavaScript from one mode is
/// never up to date for the other.
const REWRITE_VERSION: &str = "+tsover-rewriteOperators";
const VERSION_PREFIX: &str = "{\"version\":\"";

/// The build info `text` with `edit` applied to its version.
fn with_version(text: &str, edit: impl FnOnce(&str) -> String) -> Option<String> {
    let rest = text.strip_prefix(VERSION_PREFIX)?;
    let end = rest.find('"')?;
    Some(format!(
        "{VERSION_PREFIX}{}{}",
        edit(&rest[..end]),
        &rest[end..]
    ))
}

fn is_build_info(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".tsbuildinfo")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The orchestrator is building: sources are checked rewrites.
    Build,
    /// JavaScript is re-emitted from the original text.
    Plain,
    /// JavaScript is re-emitted from the runtime rewrite.
    Runtime,
}

fn is_javascript(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".js", ".mjs", ".cjs", ".jsx"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

fn use_os() -> Value {
    json!({ "kind": "useOS" })
}

impl Host<'_> {
    fn read_file(&mut self, path: &str) -> Value {
        if path.contains("tsover-runtime") && path.ends_with("/disable.d.ts") {
            self.files.disabled = true;
        }
        if self.phase == Phase::Build && !path.starts_with(&self.files.lib_dir) {
            self.reads.push(path.to_string());
        }
        if self.rewrite_operators && is_build_info(path) {
            let Ok(text) = fs::read_to_string(path) else {
                return use_os();
            };
            let current = with_version(&text, |version| {
                match version.strip_suffix(REWRITE_VERSION) {
                    Some(version) => version.to_string(),
                    // Built without rewriting: out of date.
                    None => format!("{version}+plain"),
                }
            });
            return match current {
                Some(text) => json!({ "kind": "value", "value": text }),
                None => use_os(),
            };
        }
        if self.phase == Phase::Plain || !self.files.is_user_source(path) {
            return use_os();
        }
        if self.phase == Phase::Runtime {
            let Ok(text) = fs::read_to_string(path) else {
                return use_os();
            };
            let text = text
                .strip_prefix('\u{feff}')
                .map(str::to_string)
                .unwrap_or(text);
            return match transform::transform(&text, path, Mode::Runtime) {
                Some(output) => {
                    let rewritten = output.text.clone();
                    self.runtime.insert(path, text, output);
                    json!({ "kind": "value", "value": rewritten })
                }
                None => use_os(),
            };
        }
        let Some(file) = self.files.get(path) else {
            return use_os();
        };
        match &file.transformed {
            Some(output) => {
                let text = output.text.clone();
                if !self.checked.contains(path) {
                    self.checked
                        .insert(path, file.original.clone(), output.clone());
                }
                json!({ "kind": "value", "value": text })
            }
            None => use_os(),
        }
    }

    fn write_file(&mut self, params: &Value) -> Value {
        let (Some(path), Some(data)) = (
            params.get("path").and_then(Value::as_str),
            params.get("data").and_then(Value::as_str),
        ) else {
            return use_os();
        };
        // JavaScript from a rewritten file always calls an operator helper.
        if self.phase == Phase::Build && is_javascript(path) && data.contains("__tsover_") {
            self.written.push(path.to_string());
            self.held.push(Output {
                file: path.to_string(),
                text: data.to_string(),
                source: None,
            });
            return json!({ "kind": "noop" });
        }
        if self.rewrite_operators && is_build_info(path) {
            if let Some(text) = with_version(data, |version| format!("{version}{REWRITE_VERSION}"))
            {
                let output = Output {
                    file: path.to_string(),
                    text,
                    source: None,
                };
                let mut errors = Vec::new();
                let written = cli::write_outputs(std::slice::from_ref(&output), &mut errors);
                if errors.is_empty() {
                    self.written.extend(written);
                    return json!({ "kind": "value", "value": null });
                }
            }
        }
        if path.to_ascii_lowercase().ends_with(".map") && !self.checked.is_empty() {
            let mut output = Output {
                file: path.to_string(),
                text: data.to_string(),
                source: None,
            };
            self.checked.remap(&mut output);
            if output.text != data {
                let mut errors = Vec::new();
                let written = cli::write_outputs(std::slice::from_ref(&output), &mut errors);
                if errors.is_empty() {
                    self.written.extend(written);
                    return json!({ "kind": "value", "value": null });
                }
                // Let the compiler write it and report the failure.
            }
        }
        self.written.push(path.to_string());
        use_os()
    }
}

impl Callbacks for Host<'_> {
    fn call(&mut self, method: &str, params: &Value) -> Value {
        match method {
            "readFile" => match params.as_str() {
                Some(path) => self.read_file(path),
                None => use_os(),
            },
            "writeFile" => self.write_file(params),
            _ => use_os(),
        }
    }
}

/// A project and what its `tsconfig.json` says.
struct Project {
    config: String,
    definition: Option<Value>,
    /// Referenced config files.
    references: Vec<String>,
    /// The same references as status messages name them: their paths.
    reference_paths: Vec<String>,
}

impl Project {
    /// A config with references and no files of its own.
    fn is_solution(&self) -> bool {
        !self.references.is_empty()
            && self.definition.as_ref().is_some_and(|definition| {
                definition
                    .get("rootFiles")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            })
    }
}

/// Where a project reference points: a config file, or a directory with one.
fn resolve_config(path: &str, base: &str) -> String {
    let joined = Path::new(base).join(path);
    let normalized = cli::normalize_path(&joined);
    if normalized.to_ascii_lowercase().ends_with(".json") {
        normalized
    } else {
        format!("{}/tsconfig.json", normalized.trim_end_matches('/'))
    }
}

pub struct Outcome {
    pub status: i32,
    pub diagnostics: Vec<Diagnostic>,
}

impl Outcome {
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }
}

pub struct Builder {
    upstream_exe: PathBuf,
    session: Session,
    orchestrator: Value,
    pub flags: Flags,
    rewrite_operators: bool,
    /// Rebuild each project from scratch: `--force` with per-project requests.
    force_each: bool,
    reads: Vec<String>,
    writes: Vec<String>,
}

impl Builder {
    pub fn start(
        upstream: &Upstream,
        args: &[String],
        flags: Flags,
        rewrite_operators: bool,
    ) -> Result<Self, String> {
        let mut session = Session::start(upstream, &["readFile", "writeFile"])?;
        // The orchestrator parses the command line itself. Watching is done
        // here: the orchestrator's own watch loop would never return. When
        // projects are built one request at a time, each request would force
        // a rebuild of everything upstream again, so forcing is done here too.
        let force_each = flags.per_project() && flags.has("--force");
        // `--build` itself goes along: stock `tsc` hands the parser its whole
        // command line, and the flag decides whether projects that are not
        // incremental get build info.
        let build_flag = "--build".to_string();
        let root_names: Vec<&String> = std::iter::once(&build_flag)
            .chain(
                args.iter()
                    .filter(|argument| match normalized_flag(argument).as_str() {
                        "--watch" | "-w" => false,
                        "--force" | "-f" => !force_each,
                        _ => true,
                    }),
            )
            .collect();
        let created = session.api.request(
            "createBuildOrchestrator",
            json!({ "rootNames": root_names }),
        )?;
        let orchestrator = created
            .get("buildOrchestratorID")
            .cloned()
            .ok_or("createBuildOrchestrator: no orchestrator was created")?;
        Ok(Self {
            upstream_exe: upstream.exe.clone(),
            session,
            orchestrator,
            flags,
            rewrite_operators,
            force_each,
            reads: Vec::new(),
            writes: Vec::new(),
        })
    }

    pub fn cwd(&self) -> &str {
        &self.session.cwd_text
    }

    /// The projects named on the command line, as config files.
    fn root_projects(&self) -> Vec<String> {
        let projects = if self.flags.projects.is_empty() {
            vec![".".to_string()]
        } else {
            self.flags.projects.clone()
        };
        projects
            .iter()
            .map(|project| resolve_config(project, &self.session.cwd_text))
            .collect()
    }

    fn load_project(&mut self, config: &str) -> Result<Project, String> {
        if !Path::new(config).is_file() {
            return Ok(Project {
                config: config.to_string(),
                definition: None,
                references: Vec::new(),
                reference_paths: Vec::new(),
            });
        }
        let parsed = self
            .session
            .api
            .request("parseConfigFile", json!({ "file": config }))?;
        let directory = Path::new(config)
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        let references_value = parsed
            .get("projectReferences")
            .cloned()
            .unwrap_or(Value::Null);
        let reference_paths: Vec<String> = references_value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("path").and_then(Value::as_str))
                    .map(|path| cli::normalize_path(&Path::new(&directory).join(path)))
                    .collect()
            })
            .unwrap_or_default();
        let references = reference_paths
            .iter()
            .map(|path| resolve_config(path, &directory))
            .collect();
        let mut definition = json!({
            "rootFiles": parsed.get("fileNames").cloned().unwrap_or(json!([])),
            "compilerOptions": parsed.get("options").cloned().unwrap_or(json!({})),
        });
        if !references_value.is_null() {
            definition["options"] = json!({ "projectReferences": references_value });
        }
        Ok(Project {
            config: config.to_string(),
            definition: Some(definition),
            references,
            reference_paths,
        })
    }

    /// The build order, upstream first, like the orchestrator computes it.
    fn build_order(&mut self) -> Result<Vec<Project>, String> {
        fn visit(
            builder: &mut Builder,
            config: String,
            seen: &mut HashSet<String>,
            order: &mut Vec<Project>,
        ) -> Result<(), String> {
            if !seen.insert(config.clone()) {
                return Ok(());
            }
            let project = builder.load_project(&config)?;
            for reference in project.references.clone() {
                visit(builder, reference, seen, order)?;
            }
            order.push(project);
            Ok(())
        }
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        for config in self.root_projects() {
            visit(self, config, &mut seen, &mut order)?;
        }
        Ok(order)
    }

    fn status_line(&self, message: &str, out: &mut impl Write) -> io::Result<()> {
        if self.flags.has("--quiet") {
            return Ok(());
        }
        out.write_all(report::status(message, self.flags.pretty()).as_bytes())
    }

    /// Builds everything once. Diagnostics are printed as they come.
    pub fn build(&mut self, out: &mut impl Write) -> Result<Outcome, String> {
        self.session.files.clear();
        self.reads.clear();
        self.writes.clear();
        if !self.flags.per_project() {
            let step = self.build_request(None, &[])?;
            self.print_step(&step, out)?;
            return Ok(Outcome {
                status: step.status,
                diagnostics: step.diagnostics,
            });
        }

        let order = self.build_order()?;
        let verbose = self.flags.has("--verbose");
        if verbose {
            let list: String = order
                .iter()
                .map(|project| {
                    format!(
                        "\r\n    * {}",
                        report::relative_path(&project.config, self.cwd())
                    )
                })
                .collect();
            self.status_line(&format!("Projects in this build: {list}"), out)
                .map_err(|error| error.to_string())?;
        }
        let mut status = 0;
        let mut reported: Vec<Diagnostic> = Vec::new();
        let mut listed: HashSet<String> = HashSet::new();
        // Projects that failed, and whether because of their own errors.
        let mut failed: HashMap<String, bool> = HashMap::new();
        for project in &order {
            if project.is_solution() {
                // Nothing to build or report, and building would only check
                // what its references reported already.
                continue;
            }
            if verbose && self.flags.has("--stopbuildonerrors") {
                // A dry run cannot know that an upstream project just failed.
                let blocker = project
                    .references
                    .iter()
                    .zip(&project.reference_paths)
                    .find_map(|(config, path)| failed.get(config).map(|own| (path, *own)));
                if let Some((path, own_errors)) = blocker {
                    let relative = report::relative_path(&project.config, self.cwd());
                    let dependency = report::relative_path(path, self.cwd());
                    let reason = if own_errors {
                        "has errors"
                    } else {
                        "was not built"
                    };
                    self.status_line(
                        &format!("Project '{relative}' can't be built because its dependency '{dependency}' {reason}"),
                        out,
                    )
                    .map_err(|error| error.to_string())?;
                    self.status_line(
                        &format!("Skipping build of project '{relative}' because its dependency '{dependency}' {reason}"),
                        out,
                    )
                    .map_err(|error| error.to_string())?;
                    failed.insert(project.config.clone(), false);
                    status = status.max(1);
                    continue;
                }
            }
            if verbose {
                for line in self.verbose_status(&project.config) {
                    self.status_line(&line, out)
                        .map_err(|error| error.to_string())?;
                }
            }
            if self.force_each {
                self.forget_build_info(project)?;
            }
            let mut step = self.build_request(Some(&project.config), &reported)?;
            // An upstream project with errors is checked and emitted again by
            // every request that includes it; it was listed the first time.
            step.written.retain(|file| listed.insert(file.clone()));
            if step.written.len() > 1 {
                if let Some(definition) = &project.definition {
                    let names = self.source_order(definition);
                    order_outputs(&mut step.written, &names);
                }
            }
            self.print_step(&step, out)?;
            if step.diagnostics.iter().any(Diagnostic::is_error) {
                failed.insert(project.config.clone(), true);
            }
            status = status.max(step.status);
            reported.extend(step.diagnostics);
        }
        Ok(Outcome {
            status,
            diagnostics: reported,
        })
    }

    /// The project's files in program order, which is the order stock `tsc`
    /// lists what it emitted. The orchestrator writes files in parallel.
    fn source_order(&mut self, definition: &Value) -> Vec<String> {
        let mut ignored = (
            Rewritten::new(),
            Rewritten::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let Session { api, files, .. } = &mut self.session;
        let Ok(response) = api.request_with(
            "createSnapshot",
            json!({ "createPrograms": [definition] }),
            &mut Host {
                files,
                phase: Phase::Plain,
                checked: &mut ignored.0,
                runtime: &mut ignored.1,
                held: &mut ignored.2,
                written: &mut ignored.3,
                reads: &mut ignored.4,
                rewrite_operators: false,
            },
        ) else {
            return Vec::new();
        };
        let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
        let handle = response
            .get("projects")
            .and_then(Value::as_array)
            .and_then(|projects| projects.first())
            .and_then(|project| project.get("handle"))
            .cloned();
        let names = match handle {
            Some(handle) => self
                .session
                .api
                .request(
                    "getSourceFileNames",
                    json!({ "snapshot": snapshot, "project": handle }),
                )
                .map(|names| as_strings(Some(&names)))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        if !snapshot.is_null() {
            let _ = self
                .session
                .api
                .request("release", json!({ "snapshot": snapshot }));
        }
        names
    }

    /// Deletes a project's build info, so that the next build starts over
    /// the way `--force` does.
    fn forget_build_info(&mut self, project: &Project) -> Result<(), String> {
        let Some(options) = project
            .definition
            .as_ref()
            .and_then(|definition| definition.get("compilerOptions"))
        else {
            return Ok(());
        };
        // Build mode keeps build info for every project, incremental or not.
        let mut options = options.clone();
        options["incremental"] = json!(true);
        let path = self.session.api.request(
            "getTsBuildInfoEmitOutputFilePath",
            json!({ "compilerOptions": options }),
        )?;
        if let Some(path) = path.as_str() {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }

    /// One `build` request, for one project (and what it references) or
    /// everything. Diagnostics in `already_reported` were printed for an
    /// upstream project that the orchestrator checked again.
    fn build_request(
        &mut self,
        project: Option<&str>,
        already_reported: &[Diagnostic],
    ) -> Result<Step, String> {
        let mut checked = Rewritten::new();
        let mut runtime = Rewritten::new();
        let mut held = Vec::new();
        let mut written = Vec::new();
        let mut reads = Vec::new();
        let mut params = json!({ "buildOrchestratorID": self.orchestrator });
        if let Some(project) = project {
            params["project"] = json!(project);
        }
        let Session { api, files, .. } = &mut self.session;
        let response = api.request_with(
            "build",
            params,
            &mut Host {
                files,
                phase: Phase::Build,
                checked: &mut checked,
                runtime: &mut runtime,
                held: &mut held,
                written: &mut written,
                reads: &mut reads,
                rewrite_operators: self.rewrite_operators,
            },
        )?;
        self.reads.extend(reads);
        self.writes.extend(written.iter().cloned());

        let mut diagnostics = report::convert_all(
            response
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            &mut self.session.files,
            true,
        );
        diagnostics.dedup();
        for old in already_reported {
            if let Some(index) = diagnostics.iter().position(|new| new == old) {
                diagnostics.remove(index);
            }
        }

        if !held.is_empty() {
            self.replace_javascript(&checked, &mut held)?;
            let mut errors = Vec::new();
            cli::write_outputs(&held, &mut errors);
            diagnostics.extend(errors);
        }

        let mut status = response.get("status").and_then(Value::as_i64).unwrap_or(1) as i32;
        // Errors the middleware explained away do not fail the build.
        if matches!(status, 1 | 2) && !diagnostics.iter().any(Diagnostic::is_error) {
            status = 0;
        }
        Ok(Step {
            status,
            diagnostics,
            written,
        })
    }

    /// Replaces JavaScript the orchestrator emitted from checked rewrites
    /// with what the compiler emits for the original text, or for the
    /// runtime rewrite with `--rewriteOperators`.
    fn replace_javascript(
        &mut self,
        checked: &Rewritten,
        held: &mut [Output],
    ) -> Result<(), String> {
        let order = self.build_order()?;
        let mut pending: HashMap<String, usize> = held
            .iter()
            .enumerate()
            .map(|(index, output)| (output.file.clone(), index))
            .collect();
        let phase = if self.rewrite_operators {
            Phase::Runtime
        } else {
            Phase::Plain
        };
        for project in order {
            if pending.is_empty() {
                break;
            }
            let Some(definition) = project.definition else {
                continue;
            };
            let mut runtime = Rewritten::new();
            let (snapshot, handle) = {
                let mut ignored_checked = Rewritten::new();
                let mut ignored_held = Vec::new();
                let mut ignored_written = Vec::new();
                let mut ignored_reads = Vec::new();
                let Session { api, files, .. } = &mut self.session;
                let response = api.request_with(
                    "createSnapshot",
                    json!({ "createPrograms": [definition] }),
                    &mut Host {
                        files,
                        phase,
                        checked: &mut ignored_checked,
                        runtime: &mut runtime,
                        held: &mut ignored_held,
                        written: &mut ignored_written,
                        reads: &mut ignored_reads,
                        rewrite_operators: self.rewrite_operators,
                    },
                )?;
                let snapshot = response.get("snapshot").cloned().unwrap_or(Value::Null);
                let handle = response
                    .get("projects")
                    .and_then(Value::as_array)
                    .and_then(|projects| projects.first())
                    .and_then(|project| project.get("handle"))
                    .cloned();
                (snapshot, handle)
            };
            let result = (|| -> Result<(), String> {
                let Some(handle) = handle else {
                    return Ok(());
                };
                let names = as_strings(Some(&self.session.api.request(
                    "getSourceFileNames",
                    json!({ "snapshot": snapshot, "project": handle }),
                )?));
                let rewritten: Vec<&String> =
                    names.iter().filter(|name| checked.contains(name)).collect();
                if rewritten.is_empty() {
                    return Ok(());
                }
                let response = self.session.api.request(
                    "getJavaScriptEmit",
                    json!({ "snapshot": snapshot, "project": handle, "files": rewritten }),
                )?;
                let outputs = response
                    .get("outputFiles")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let replaced: HashSet<String> = outputs
                    .iter()
                    .filter_map(|output| output.get("fileName")?.as_str())
                    .filter(|file| pending.contains_key(*file))
                    .map(str::to_string)
                    .collect();
                for output in outputs {
                    let (Some(file), Some(text)) = (
                        output.get("fileName").and_then(Value::as_str),
                        output.get("text").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    let mut output = Output {
                        file: file.to_string(),
                        text: text.to_string(),
                        source: None,
                    };
                    runtime.remap(&mut output);
                    if let Some(index) = pending.remove(file) {
                        held[index].text = output.text;
                    } else if let Some(javascript) = file.strip_suffix(".map") {
                        // The map of a replaced file was written already.
                        if replaced.contains(javascript) {
                            let mut errors = Vec::new();
                            cli::write_outputs(&[output], &mut errors);
                        }
                    }
                }
                Ok(())
            })();
            if !snapshot.is_null() {
                let _ = self
                    .session
                    .api
                    .request("release", json!({ "snapshot": snapshot }));
            }
            result?;
        }
        Ok(())
    }

    /// The `--verbose` status lines for one project.
    ///
    /// The orchestrator's own status lines never reach the API client. They
    /// come from the stock compiler instead: a dry build of the project tells
    /// why it is or is not up to date, given everything built before it.
    fn verbose_status(&self, config: &str) -> Vec<String> {
        let mut command = Command::new(&self.upstream_exe);
        command
            .args(["--build", config, "--verbose", "--dry", "--pretty", "false"])
            .current_dir(&self.session.cwd_text);
        for flag in ["--force", "--stopbuildonerrors"] {
            if self.flags.has(flag) {
                command.arg(flag);
            }
        }
        let Ok(output) = command.output() else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\u{1}");
        let relative = report::relative_path(config, &self.session.cwd_text);
        let mine = format!("Project '{relative}'");
        let mut lines = Vec::new();
        for block in text.split("\n\n") {
            let Some((_, message)) = block.split_once(" - ") else {
                continue;
            };
            let message = message.trim_end().replace('\u{1}', "\r\n");
            if message == format!("A non-dry build would build project '{config}'") {
                lines.push(format!("Building project '{relative}'..."));
            } else if message
                == format!(
                    "A non-dry build would update timestamps for output of project '{config}'"
                )
            {
                lines.push(format!(
                    "Updating output timestamps of project '{relative}'..."
                ));
            } else if message.starts_with(&mine)
                || message.starts_with(&format!("Skipping build of project '{relative}'"))
            {
                lines.push(message);
            }
        }
        lines
    }

    fn print_step(&mut self, step: &Step, out: &mut impl Write) -> Result<(), String> {
        let quiet = self.flags.has("--quiet");
        let pretty = self.flags.pretty();
        let mut printer = Printer {
            files: &mut self.session.files,
            cwd: &self.session.cwd_text,
            pretty,
        };
        let result = (|| -> io::Result<()> {
            if !quiet {
                printer.print_all(&step.diagnostics, out)?;
            }
            if self.flags.has("--listemittedfiles") {
                for file in &step.written {
                    writeln!(out, "TSFILE: {file}")?;
                }
            }
            out.flush()
        })();
        result.map_err(|error| error.to_string())
    }

    /// The error summary after a build that is not watched.
    pub fn print_summary(&mut self, outcome: &Outcome, out: &mut impl Write) -> io::Result<()> {
        if self.flags.pretty() {
            let errors: Vec<&Diagnostic> = outcome
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.is_error())
                .collect();
            let mut printer = Printer {
                files: &mut self.session.files,
                cwd: &self.session.cwd_text,
                pretty: true,
            };
            printer.summary(&errors, out)?;
        }
        out.flush()
    }

    /// Every file a rebuild could depend on: configs and project inputs.
    pub fn watched_files(&mut self) -> Result<(Vec<String>, Vec<String>), String> {
        let order = self.build_order()?;
        let mut files = Vec::new();
        let mut directories = Vec::new();
        for project in order {
            files.push(project.config.clone());
            if let Some(directory) = Path::new(&project.config).parent() {
                directories.push(directory.to_string_lossy().into_owned());
            }
            if let Some(definition) = &project.definition {
                files.extend(as_strings(definition.get("rootFiles")));
            }
        }
        Ok((files, directories))
    }

    /// Files the last build read, outside the compiler's libs.
    pub fn read_files(&self) -> Vec<String> {
        self.reads.clone()
    }

    /// Files the last build wrote.
    pub fn written_files(&self) -> Vec<String> {
        self.writes.clone()
    }
}

struct Step {
    status: i32,
    diagnostics: Vec<Diagnostic>,
    written: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn orders_outputs_like_the_stock_compiler() {
        let mut written: Vec<String> = [
            "/p/out/index.d.ts",
            "/p/out/tsconfig.tsbuildinfo",
            "/p/out/index.js",
            "/p/out/util.js",
            "/p/out/util.js.map",
            "/p/out/index.js.map",
            "/p/out/util.d.ts",
        ]
        .map(str::to_string)
        .to_vec();
        let sources = ["/p/src/util.ts", "/p/src/index.ts"].map(str::to_string);
        order_outputs(&mut written, &sources);
        assert_eq!(
            written,
            [
                "/p/out/util.js.map",
                "/p/out/util.js",
                "/p/out/util.d.ts",
                "/p/out/index.js.map",
                "/p/out/index.js",
                "/p/out/index.d.ts",
                "/p/out/tsconfig.tsbuildinfo",
            ]
        );
    }

    #[test]
    fn marks_build_info_written_with_rewritten_operators() {
        let text = r#"{"version":"7.1.2","root":[1]}"#;
        assert_eq!(
            with_version(text, |version| format!("{version}{REWRITE_VERSION}")).unwrap(),
            r#"{"version":"7.1.2+tsover-rewriteOperators","root":[1]}"#
        );
        assert_eq!(with_version("[]", str::to_string), None);
    }

    #[test]
    fn understands_build_flags() {
        let flags = Flags::parse(&strings(&[
            "a",
            "-v",
            "--pretty",
            "false",
            "--builders",
            "4",
            "b",
            "--force",
        ]));
        assert_eq!(flags.projects, ["a", "b"]);
        assert!(flags.has("--verbose"));
        assert!(flags.has("--force"));
        assert!(!flags.pretty());
        assert!(!flags.unknown);
        assert!(Flags::parse(&strings(&["--bogus"])).unknown);
        assert!(Flags::parse(&strings(&["-d"])).has("--dry"));
    }

    #[test]
    fn resolves_project_references() {
        assert_eq!(resolve_config("../a", "/p/b"), "/p/a/tsconfig.json");
        assert_eq!(
            resolve_config("../a/tsconfig.build.json", "/p/b"),
            "/p/a/tsconfig.build.json"
        );
    }
}
