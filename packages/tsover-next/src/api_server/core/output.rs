//! Answers that need more than forwarding: source files and emit taken from
//! the right snapshot, and diagnostics moved back into the user's text.

use super::operators::{self, Touch};
use super::*;
use crate::sourcemap::{self, TextMapping};

/// Whether an emitted file is JavaScript, or the source map of JavaScript.
fn is_javascript(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let lower = lower.strip_suffix(".map").unwrap_or(&lower);
    [".js", ".mjs", ".cjs", ".jsx"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

pub(super) fn severity_category(severity: Severity) -> i64 {
    match severity {
        Severity::Error => 1,
        Severity::Warning => 0,
    }
}

/// ECMAScript line starts, in UTF-8 offsets.
pub(super) fn line_starts(text: &str) -> Vec<u32> {
    let mut starts = vec![0u32];
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                starts.push(index as u32 + 1);
            }
            b'\n' => starts.push(index as u32 + 1),
            0xe2 if bytes.get(index + 1) == Some(&0x80)
                && matches!(bytes.get(index + 2), Some(0xa8 | 0xa9)) =>
            {
                index += 2;
                starts.push(index as u32 + 1);
            }
            _ => {}
        }
        index += 1;
    }
    starts
}

/// Sets `pos`, `end`, `startPosition`, `endPosition` and `sourceLines` of a
/// diagnostic for a UTF-8 range of `text`, the way the server computes them.
pub(super) fn place_diagnostic(
    diagnostic: &mut Map<String, Value>,
    text: &str,
    offsets: &Offsets,
    start: u32,
    end: u32,
) {
    let starts = line_starts(text);
    let position = |offset: u32| {
        let line = starts
            .partition_point(|&start| start <= offset)
            .saturating_sub(1);
        let line_start = starts[line];
        let character = text
            .get(line_start as usize..offset as usize)
            .map_or(0, |slice| slice.encode_utf16().count());
        (line, character)
    };
    let (start_line, start_character) = position(start);
    let (end_line, end_character) = position(end);
    diagnostic.insert("pos".into(), json!(offsets.to_utf16(start)));
    diagnostic.insert("end".into(), json!(offsets.to_utf16(end)));
    diagnostic.insert(
        "startPosition".into(),
        json!({ "line": start_line, "character": start_character }),
    );
    diagnostic.insert(
        "endPosition".into(),
        json!({ "line": end_line, "character": end_character }),
    );
    let lines: Vec<usize> = if end_line - start_line >= 4 {
        vec![start_line, start_line + 1, end_line - 1, end_line]
    } else {
        (start_line..=end_line).collect()
    };
    let source_lines: Vec<Value> = lines
        .into_iter()
        .map(|line| {
            let from = starts[line] as usize;
            let to = starts
                .get(line + 1)
                .map_or(text.len(), |&next| next as usize);
            json!({ "line": line, "text": &text[from..to] })
        })
        .collect();
    diagnostic.insert("sourceLines".into(), Value::Array(source_lines));
}

/// The diagnostic the stock server reports for an output it could not write.
fn write_failure(name: &str, reason: &str) -> Value {
    json!({
        "pos": -1,
        "end": -1,
        "code": 5033,
        "category": 1,
        "text": format!("Could not write file '{name}': {reason}."),
    })
}

pub(super) fn full_message(diagnostic: &Value) -> String {
    fn flatten(chain: Option<&Value>, out: &mut String) {
        for item in chain.and_then(Value::as_array).into_iter().flatten() {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                out.push('\n');
                out.push_str(text);
            }
            flatten(item.get("messageChain"), out);
        }
    }
    let mut message = diagnostic
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    flatten(diagnostic.get("messageChain"), &mut message);
    message
}

impl Core {
    pub(super) fn custom(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: Value,
        snap: &Arc<Snap>,
    ) -> Result<Payload, RpcError> {
        let project = params.get("project").cloned();
        match method {
            "getSourceFile" => {
                let Some(file) = self.paired_file(snap, project.as_ref(), params.get("file"))
                else {
                    return up.call(method, &params);
                };
                let mut redirected = params.clone();
                redirected["snapshot"] = json!(snap.plain);
                let payload = up.call(method, &redirected)?;
                if let Some(bytes) = source_bytes(&payload)? {
                    let tree = self.check_tree(&bytes, &file.original, &file.file_name)?;
                    let project = project.unwrap_or(Value::Null);
                    self.remember_tree(tree, &file, &project, snap.id);
                }
                Ok(payload)
            }
            _ if POSITION_QUERIES.iter().any(|(name, _)| *name == method) => {
                self.positions(up, method, params, snap)
            }
            "getCompletionsAtPosition" => self.completions_with_symbols(up, params, snap),
            "emit" | "emitToString" => self.emit(up, method, params, snap),
            "getJavaScriptEmit" => {
                let mut redirected = params;
                redirected["snapshot"] = json!(snap.plain);
                up.call(method, &redirected)
            }
            "getDeclarationEmit" => {
                let mut checked = params;
                Self::to_checked(snap, &mut checked);
                let mut result = json_result(up.call(method, &checked)?);
                self.fix_emit_diagnostics(up, snap, project.as_ref(), &mut result)?;
                self.remap_declaration_maps(snap, project.as_ref(), &mut result);
                Ok(Payload::Json(result))
            }
            _ => up.call(method, &params),
        }
    }

    /// Completions with symbols in a rewritten operator expression (see
    /// [`PairedFile::completes_from_user_text`]): the entries of the plain
    /// snapshot, whose symbols the client could not use with the checked
    /// one, each with the symbol of its name in scope there. That is the
    /// symbol the stock server gives a name in scope; an entry the scope
    /// does not name, such as an import, keeps the plain snapshot's.
    fn completions_with_symbols(
        &self,
        up: &dyn Upstream,
        params: Value,
        snap: &Arc<Snap>,
    ) -> Result<Payload, RpcError> {
        let project = params.get("project").cloned();
        let file = self.paired_file(snap, project.as_ref(), params.get("file"));
        let position = params.get("position").and_then(Value::as_u64);
        let (Some(file), Some(position)) = (file, position) else {
            return up.call("getCompletionsAtPosition", &params);
        };
        let mut plain = params.clone();
        plain["snapshot"] = json!(snap.plain);
        let mut completions = json_result(up.call("getCompletionsAtPosition", &plain)?);
        let mut scope = json!({
            "snapshot": snap.id,
            "project": project,
            "file": params.get("file"),
            "position": file.virtual_position(position as u32),
            "meaning": helpers::ANY_MEANING,
        });
        Self::to_checked(snap, &mut scope);
        let fix = Fix::Walk(snap.clone(), project);
        let found = json_result(up.call("getSymbolsInScope", &scope)?);
        let found = self.finish(up, "getSymbolsInScope", &scope, &fix, found)?;
        let by_name: HashMap<&str, &Value> = found
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|symbol| Some((symbol.get("name")?.as_str()?, symbol)))
            .collect();
        let entries = completions.get_mut("entries").and_then(Value::as_array_mut);
        for entry in entries.into_iter().flatten() {
            let imported = entry.get("source").is_some() || entry.get("data").is_some();
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            if let (false, Some(symbol)) = (imported, by_name.get(name)) {
                if entry.get("symbol").is_some() {
                    entry["symbol"] = (*symbol).clone();
                }
            }
        }
        Ok(Payload::Json(completions))
    }

    /// A position query about a rewritten file with positions in an
    /// operator expression (see [`PairedFile::in_rewrite`]). Those positions
    /// are asked about as the nodes that answer for them, the others as
    /// positions in the rewrite; a list is split into the two queries and
    /// merged back.
    fn positions(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: Value,
        snap: &Arc<Snap>,
    ) -> Result<Payload, RpcError> {
        let project = params.get("project").cloned().unwrap_or(Value::Null);
        let Some(file) = self.paired_file(snap, Some(&project), params.get("file")) else {
            return up.call(method, &params);
        };
        let pair = self.pair_of_file(up, snap, &project, &file)?;
        let location_method = POSITION_QUERIES
            .iter()
            .find(|(name, _)| *name == method)
            .map_or(method, |(_, location)| location);
        // Each position as a node handle of the rewritten tree, or as a
        // position in the rewrite.
        let role = operators::role(location_method, "location");
        let targets: Vec<Result<String, u32>> = Self::positions_of(&params)
            .into_iter()
            .map(|position| {
                file.in_rewrite(position)
                    .and_then(|at| match pair.touching(at) {
                        Touch::Node(index) => pair.counterpart(index, role),
                        Touch::Token => pair.rewritten.end_of_file(),
                    })
                    .map(|index| format!("{index}.#{}", pair.rewritten.node_id))
                    .ok_or_else(|| file.virtual_position(position))
            })
            .collect();
        let checked = snap.checked_handle(&project).clone();
        let answer = if params.get("positions").is_none() {
            match targets.into_iter().next() {
                Some(Ok(location)) => json_result(up.call(
                    location_method,
                    &json!({ "snapshot": snap.id, "project": checked, "location": location }),
                )?),
                _ => return up.call(method, &params),
            }
        } else {
            let locations: Vec<&String> = targets.iter().filter_map(|t| t.as_ref().ok()).collect();
            let positions: Vec<u32> = targets
                .iter()
                .filter_map(|t| t.as_ref().err().copied())
                .collect();
            let base = json!({ "snapshot": snap.id, "project": checked });
            let mut by_location =
                Self::list_query(up, location_method, &base, "locations", &locations)?.into_iter();
            let mut at_positions = base.clone();
            at_positions["file"] = params["file"].clone();
            let mut by_position =
                Self::list_query(up, method, &at_positions, "positions", &positions)?.into_iter();
            let merged = targets.iter().map(|target| {
                let next = match target {
                    Ok(_) => by_location.next(),
                    Err(_) => by_position.next(),
                };
                next.unwrap_or(Value::Null)
            });
            Value::Array(merged.collect())
        };
        let fix = Fix::Walk(snap.clone(), Some(project));
        Ok(Payload::Json(
            self.finish(up, method, &params, &fix, answer)?,
        ))
    }

    /// The answers to a query about a list (of positions or nodes), in
    /// order; none for an empty list.
    fn list_query(
        up: &dyn Upstream,
        method: &str,
        base: &Value,
        key: &str,
        items: &[impl serde::Serialize],
    ) -> Result<Vec<Value>, RpcError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut params = base.clone();
        params[key] = json!(items);
        match json_result(up.call(method, &params)?) {
            Value::Array(answers) => Ok(answers),
            _ => Err(RpcError::new(format!(
                "tsover: the server answered {method} with no list"
            ))),
        }
    }

    pub(super) fn fix_emit_diagnostics(
        &self,
        up: &dyn Upstream,
        snap: &Arc<Snap>,
        project: Option<&Value>,
        result: &mut Value,
    ) -> Result<(), RpcError> {
        if let Some(diagnostics) = result.get_mut("diagnostics") {
            let items = std::mem::take(diagnostics.as_array_mut().unwrap_or(&mut Vec::new()));
            let fixed = Value::Array(self.rewrite_diagnostics(snap, project, items));
            let fix = Fix::Walk(snap.clone(), project.cloned());
            *diagnostics = self.finish(up, "", &Value::Null, &fix, fixed)?;
        }
        Ok(())
    }

    /// `noEmitOnError` as the stock checker decides it: the diagnostics
    /// tsover adds on names of the helper file the user wrote (see
    /// [`super::written`]) hold the emit back as the checker's own do, and
    /// are the emit's diagnostics then.
    fn hold_back_for_written_helpers(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
        output: &mut Value,
    ) -> Result<(), RpcError> {
        let Some(project) = project else {
            return Ok(());
        };
        let skipped = output.get("emitSkipped").and_then(Value::as_bool) == Some(true);
        let gated = snap
            .project(project)
            .is_some_and(|info| info.option("noEmitOnError"));
        if skipped || !gated {
            return Ok(());
        }
        let added = self.written_helper_diagnostics(up, snap, project, None)?;
        if added.is_empty() {
            return Ok(());
        }
        output["emitSkipped"] = json!(true);
        output["outputFiles"] = json!([]);
        match output.get_mut("diagnostics").and_then(Value::as_array_mut) {
            Some(diagnostics) => diagnostics.extend(added),
            None => output["diagnostics"] = json!(added),
        }
        Ok(())
    }

    /// Emit as the checked program decides it: whether `noEmitOnError`
    /// holds it back, and which files it writes, are the compiler's answer
    /// for the program the user meant, with the diagnostics tsover adds
    /// (see [`Self::hold_back_for_written_helpers`]). JavaScript of
    /// rewritten files comes from the plain program, and declaration maps
    /// point into the user's text, also when the compiler skipped some
    /// outputs (`emitSkipped` with the rest still returned). `emit` then
    /// writes what `emitToString` returns, through the writer the client
    /// configured; like the stock server, a file it cannot write is reported
    /// (TS5033) and the others are still written.
    pub(super) fn emit(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: Value,
        snap: &Arc<Snap>,
    ) -> Result<Payload, RpcError> {
        let project = params.get("project").cloned();
        let mut checked = params;
        Self::to_checked(snap, &mut checked);
        let mut output = json_result(up.call("emitToString", &checked)?);
        self.fix_emit_diagnostics(up, snap, project.as_ref(), &mut output)?;
        self.hold_back_for_written_helpers(up, snap, project.as_ref(), &mut output)?;
        let skipped = output
            .get("emitSkipped")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.restore_javascript(up, snap, project.as_ref(), &mut output)?;
        self.remap_declaration_maps(snap, project.as_ref(), &mut output);
        if method == "emitToString" {
            return Ok(Payload::Json(output));
        }
        let mut files = output
            .get("outputFiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.order_writes(up, snap, project.as_ref(), &mut files)?;
        let mut names = Vec::with_capacity(files.len());
        let mut contents = Vec::new();
        let mut diagnostics = match output.get_mut("diagnostics").map(Value::take) {
            Some(Value::Array(diagnostics)) => diagnostics,
            _ => Vec::new(),
        };
        for file in &files {
            let (Some(name), Some(text)) = (
                file.get("fileName").and_then(Value::as_str),
                file.get("text").and_then(Value::as_str),
            ) else {
                continue;
            };
            if snap.fs.full {
                // The server answers with the contents instead of writing.
                contents.push(json!(text));
            } else if let Err(reason) = self.write_output(up, name, text) {
                diagnostics.push(write_failure(name, &reason));
                continue;
            }
            names.push(json!(name));
        }
        Ok(Payload::Json(json!({
            "emitSkipped": skipped,
            "diagnostics": diagnostics,
            "emittedFiles": names,
            "emittedFilesContents": contents,
        })))
    }

    /// Puts outputs in the order the stock server writes them: by source
    /// file in program order, and for each, the JavaScript's map, the
    /// JavaScript, the declarations' map, the declarations. `emitToString`
    /// lists them by name instead.
    fn order_writes(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
        files: &mut [Value],
    ) -> Result<(), RpcError> {
        if files.len() < 2 {
            return Ok(());
        }
        let names = json_result(up.call(
            "getSourceFileNames",
            &json!({ "snapshot": snap.plain, "project": project }),
        )?);
        let state = lock(&self.state);
        let order: HashMap<String, usize> = names
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .enumerate()
            .map(|(index, name)| (Self::key_in(&state, name), index))
            .collect();
        let rank = |file: &Value| {
            let source = file
                .get("sourceFileName")
                .and_then(Value::as_str)
                .and_then(|source| order.get(&Self::key_in(&state, source)).copied())
                .unwrap_or(usize::MAX);
            let name = file
                .get("fileName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let declaration = [".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|extension| name.trim_end_matches(".map").ends_with(extension));
            let kind = 2 * usize::from(declaration) + usize::from(!name.ends_with(".map"));
            (source, kind)
        };
        files.sort_by_cached_key(rank);
        Ok(())
    }

    /// The outputs of a rewritten file the checked program emitted as
    /// JavaScript (or its source map) are replaced by the plain program's,
    /// which has the user's operators.
    fn restore_javascript(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
        output: &mut Value,
    ) -> Result<(), RpcError> {
        let Some(files) = output.get_mut("outputFiles").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        let state = lock(&self.state);
        let rewritten = |file: &Value| {
            let name = file.get("fileName").and_then(Value::as_str)?;
            let source = file.get("sourceFileName").and_then(Value::as_str)?;
            let javascript = is_javascript(name);
            let key = Self::key_in(&state, source);
            (javascript && snap.file(project, &key).is_some()).then(|| source.to_string())
        };
        let mut sources: Vec<String> = files.iter().filter_map(rewritten).collect();
        drop(state);
        if sources.is_empty() {
            return Ok(());
        }
        sources.sort();
        sources.dedup();
        let plain = json_result(up.call(
            "getJavaScriptEmit",
            &json!({ "snapshot": snap.plain, "project": project, "files": sources }),
        )?);
        let state = lock(&self.state);
        let texts: HashMap<String, Value> = plain
            .get("outputFiles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let name = file.get("fileName")?.as_str()?;
                Some((Self::key_in(&state, name), file.get("text")?.clone()))
            })
            .collect();
        for file in files.iter_mut() {
            let Some(name) = file.get("fileName").and_then(Value::as_str) else {
                continue;
            };
            if !is_javascript(name) {
                continue;
            }
            let key = Self::key_in(&state, name);
            match texts.get(&key) {
                Some(text) => file["text"] = text.clone(),
                None if sources.iter().any(|source| {
                    file.get("sourceFileName").and_then(Value::as_str) == Some(source)
                }) =>
                {
                    return Err(RpcError::new(format!(
                        "tsover: the compiler emitted no JavaScript for {name} from the user's text"
                    )));
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Points the declaration maps of rewritten files at the user's text:
    /// the checked program maps declarations to the rewrite.
    fn remap_declaration_maps(&self, snap: &Snap, project: Option<&Value>, output: &mut Value) {
        let Some(files) = output.get_mut("outputFiles").and_then(Value::as_array_mut) else {
            return;
        };
        for file in files.iter_mut() {
            let is_map = file
                .get("fileName")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    let lower = name.to_ascii_lowercase();
                    [".d.ts.map", ".d.mts.map", ".d.cts.map"]
                        .iter()
                        .any(|extension| lower.ends_with(extension))
                });
            let source = file
                .get("sourceFileName")
                .and_then(Value::as_str)
                .map(|source| Self::key_in(&lock(&self.state), source));
            let (true, Some(source), Some(text)) =
                (is_map, source, file.get("text").and_then(Value::as_str))
            else {
                continue;
            };
            let Some(paired) = snap.file(project, &source) else {
                continue;
            };
            let mapping = TextMapping::new(
                &paired.original,
                &paired.transformed.text,
                &paired.transformed.map,
            );
            // A declaration map has one source: the file it was emitted for.
            if let Some(remapped) =
                sourcemap::remap_text(text, |count, _| (count == 1).then_some(&mapping))
            {
                file["text"] = Value::String(remapped);
            }
        }
    }

    /// Writes one emitted file the way the server would have, or says why
    /// it could not.
    fn write_output(&self, up: &dyn Upstream, name: &str, text: &str) -> Result<(), String> {
        let refused = || "writeFile is configured with serverFS.error".to_string();
        match self.writer {
            Writer::Noop => return Ok(()),
            Writer::Refuse => return Err(refused()),
            Writer::Disk => {}
            Writer::Callback => {
                let answer = up
                    .call_client("writeFile", &json!({ "path": name, "data": text }))
                    .map_err(|error| {
                        format!("ipc: remote error [{}]: {}", error.code, error.message)
                    })?;
                match answer.get("kind").and_then(Value::as_str) {
                    Some("useOS") => {}
                    Some("error") => return Err(refused()),
                    _ => return Ok(()),
                }
            }
        }
        let path = std::path::Path::new(name);
        let written = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(path, text));
        written.map_err(|error| error.to_string())
    }

    pub(super) fn rewrite_diagnostics(
        &self,
        snap: &Snap,
        project: Option<&Value>,
        items: Vec<Value>,
    ) -> Vec<Value> {
        let disabled = project.is_some_and(|project| snap.disabled.contains(&handle_key(project)));
        let mut texts: HashMap<String, Option<Arc<(String, Offsets)>>> = HashMap::new();
        let mut out: Vec<Value> = Vec::with_capacity(items.len());
        for mut item in items {
            // Related locations in rewritten files, whichever file the
            // diagnostic itself is in.
            if let Some(object) = item.as_object_mut() {
                self.map_related(snap, project, object);
            }
            let Some(file_name) = item
                .get("fileName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
            else {
                out.push(item);
                continue;
            };
            let key = Self::key_in(&lock(&self.state), &file_name);
            let code = item.get("code").and_then(Value::as_i64).unwrap_or(0);
            let pos = item.get("pos").and_then(Value::as_u64).unwrap_or(0) as u32;
            let end = item.get("end").and_then(Value::as_u64).unwrap_or(0) as u32;
            let message = full_message(&item);

            if let Some(file) = snap.file(project, &key) {
                let (start, stop) = file.virtual_bytes(pos, end);
                let context = FileContext::new(
                    &file.file_name,
                    &file.original,
                    Some(&file.transformed),
                    disabled,
                );
                let outcome = diagnostics::rewrite(&context, start..stop, code, &message);
                if let Some(range) = outcome.keep {
                    let mut kept = item.clone();
                    if let Value::Object(object) = &mut kept {
                        place_diagnostic(
                            object,
                            &file.original,
                            &file.original_offsets,
                            range.start,
                            range.end,
                        );
                    }
                    out.push(kept);
                }
                for synthetic in outcome.added {
                    let mut object = Map::new();
                    object.insert("fileName".into(), json!(file_name));
                    place_diagnostic(
                        &mut object,
                        &file.original,
                        &file.original_offsets,
                        synthetic.range.start,
                        synthetic.range.end,
                    );
                    object.insert("code".into(), json!(synthetic.code));
                    object.insert(
                        "category".into(),
                        json!(severity_category(synthetic.severity)),
                    );
                    object.insert("text".into(), json!(synthetic.message));
                    out.push(Value::Object(object));
                }
                continue;
            }

            let entry = texts.entry(key.clone()).or_insert_with(|| {
                self.text_of(&snap.fs, &snap.host, &key, &file_name)
                    .map(|text| Arc::new((text.to_string(), Offsets::new(&text))))
            });
            let Some(entry) = entry.clone() else {
                out.push(item);
                continue;
            };
            let (text, offsets) = &*entry;
            let (start, stop) = (offsets.to_utf8(pos), offsets.to_utf8(end));
            if diagnostics::is_legacy_lib_complaint(
                code,
                text.get(start as usize..stop as usize).unwrap_or(""),
            ) {
                continue;
            }
            if !self.is_user_source(&file_name) {
                out.push(item);
                continue;
            }
            let context = FileContext::new(&file_name, text, None, disabled);
            let outcome = diagnostics::rewrite(&context, start..stop, code, &message);
            if outcome.keep.is_some() {
                out.push(item);
            }
            for synthetic in outcome.added {
                let mut object = Map::new();
                object.insert("fileName".into(), json!(file_name));
                place_diagnostic(
                    &mut object,
                    text,
                    offsets,
                    synthetic.range.start,
                    synthetic.range.end,
                );
                object.insert("code".into(), json!(synthetic.code));
                object.insert(
                    "category".into(),
                    json!(severity_category(synthetic.severity)),
                );
                object.insert("text".into(), json!(synthetic.message));
                out.push(Value::Object(object));
            }
        }
        let mut seen = HashSet::new();
        out.retain(|diagnostic| {
            seen.insert((
                diagnostic.get("fileName").cloned(),
                diagnostic.get("pos").cloned(),
                diagnostic.get("end").cloned(),
                diagnostic.get("code").cloned(),
                diagnostic.get("text").cloned(),
            ))
        });
        out
    }

    /// Moves the related locations of a diagnostic that are in rewritten
    /// files into the user's text.
    pub(super) fn map_related(
        &self,
        snap: &Snap,
        project: Option<&Value>,
        diagnostic: &mut Map<String, Value>,
    ) {
        let Some(related) = diagnostic
            .get_mut("relatedInformation")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for item in related {
            let Some(object) = item.as_object_mut() else {
                continue;
            };
            let Some(file_name) = object.get("fileName").and_then(Value::as_str) else {
                continue;
            };
            let key = Self::key_in(&lock(&self.state), file_name);
            let Some(file) = snap.file(project, &key) else {
                continue;
            };
            let pos = object.get("pos").and_then(Value::as_u64).unwrap_or(0) as u32;
            let end = object.get("end").and_then(Value::as_u64).unwrap_or(0) as u32;
            let (start, stop) = file.virtual_bytes(pos, end);
            let (start, stop) = file.transformed.map.to_original_range(start, stop);
            place_diagnostic(object, &file.original, &file.original_offsets, start, stop);
        }
    }
}
