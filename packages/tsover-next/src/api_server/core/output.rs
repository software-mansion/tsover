//! Answers that need more than forwarding: source files and emit taken from
//! the right snapshot, and diagnostics moved back into the user's text.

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
                    self.remember_tree(tree.node_id, snap.id);
                    *lock(&file.original_tree) = Some(Arc::new(tree));
                }
                Ok(payload)
            }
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
            *diagnostics = self.finish(up, "", &Fix::Walk(snap.clone()), fixed)?;
        }
        Ok(())
    }

    /// Emit as the checked program decides it: whether `noEmitOnError`
    /// holds it back, and which files it writes, are the compiler's answer
    /// for the program the user meant. JavaScript of rewritten files comes
    /// from the plain program, and declaration maps point into the user's
    /// text. `emit` then writes what `emitToString` returns, through the
    /// writer the client configured.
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
        let skipped = output
            .get("emitSkipped")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !skipped {
            self.restore_javascript(up, snap, project.as_ref(), &mut output)?;
            self.remap_declaration_maps(snap, project.as_ref(), &mut output);
        }
        if method == "emitToString" {
            return Ok(Payload::Json(output));
        }
        let files = output
            .get("outputFiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut names = Vec::with_capacity(files.len());
        let mut contents = Vec::new();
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
            } else {
                self.write_output(up, name, text)?;
            }
            names.push(json!(name));
        }
        Ok(Payload::Json(json!({
            "emitSkipped": skipped,
            "diagnostics": output.get("diagnostics").cloned().unwrap_or_else(|| json!([])),
            "emittedFiles": names,
            "emittedFilesContents": contents,
        })))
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

    /// Writes one emitted file the way the server would have.
    fn write_output(&self, up: &dyn Upstream, name: &str, text: &str) -> Result<(), RpcError> {
        let refused = || {
            RpcError::new(format!(
                "tsover: cannot write {name}: writeFile is configured with serverFS.error"
            ))
        };
        match self.writer {
            Writer::Noop => return Ok(()),
            Writer::Refuse => return Err(refused()),
            Writer::Disk => {}
            Writer::Callback => {
                let answer = up.call_client("writeFile", &json!({ "path": name, "data": text }))?;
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
        written.map_err(|error| RpcError::new(format!("tsover: cannot write {name}: {error}")))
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
