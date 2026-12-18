//! Answers that need more than forwarding: source files and emit taken from
//! the right snapshot, and diagnostics moved back into the user's text.

use super::*;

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
        match method {
            "getSourceFile" => {
                let Some(file) = self.paired_file(snap, params.get("file")) else {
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
                let mut result = json_result(up.call(method, &params)?);
                self.fix_emit_diagnostics(up, snap, params.get("project"), &mut result)?;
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
            *diagnostics = self.finish(up, &Fix::Walk(snap.clone()), fixed)?;
        }
        Ok(())
    }

    /// JavaScript from the plain snapshot, declarations from the checked one.
    pub(super) fn emit(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: Value,
        snap: &Arc<Snap>,
    ) -> Result<Payload, RpcError> {
        let only = params
            .get("emitOnly")
            .and_then(Value::as_u64)
            .unwrap_or(EMIT_ALL);
        let skipped = |value: &Value| {
            value
                .get("emitSkipped")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let mut javascript = None;
        let mut declarations = None;
        if only != EMIT_DTS {
            let mut request = params.clone();
            request["snapshot"] = json!(snap.plain);
            request["emitOnly"] = json!(EMIT_JS);
            javascript = Some(json_result(up.call(method, &request)?));
        }
        if only != EMIT_JS {
            let mut request = params.clone();
            request["emitOnly"] = json!(EMIT_DTS);
            let mut result = json_result(up.call(method, &request)?);
            self.fix_emit_diagnostics(up, snap, params.get("project"), &mut result)?;
            declarations = Some(result);
        }
        if let Some(part) = javascript.as_mut().filter(|part| skipped(part)) {
            // `noEmitOnError` held back JavaScript because of the errors the
            // plain program has and tsover hides. Whether there really are
            // errors is for the checked program to say.
            let gate = match &declarations {
                Some(declarations) => (skipped(declarations), Vec::new()),
                None => {
                    let mut request = params.clone();
                    request["emitOnly"] = json!(EMIT_DTS);
                    let mut probe = json_result(up.call("emitToString", &request)?);
                    self.fix_emit_diagnostics(up, snap, params.get("project"), &mut probe)?;
                    let diagnostics = probe
                        .get("diagnostics")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    (skipped(&probe), diagnostics)
                }
            };
            match gate {
                (true, diagnostics) => part["diagnostics"] = Value::Array(diagnostics),
                (false, _) => *part = self.ungated_javascript(up, method, &params, snap)?,
            }
        }
        let mut parts: Vec<Value> = javascript.into_iter().chain(declarations).collect();
        let mut merged = parts.remove(0);
        for part in parts {
            merged["emitSkipped"] = json!(skipped(&merged) && skipped(&part));
            for field in [
                "diagnostics",
                "emittedFiles",
                "emittedFilesContents",
                "outputFiles",
            ] {
                if let Some(items) = part.get(field).and_then(Value::as_array) {
                    if let Some(target) = merged.get_mut(field).and_then(Value::as_array_mut) {
                        target.extend(items.iter().cloned());
                    } else {
                        merged[field] = Value::Array(items.clone());
                    }
                }
            }
        }
        Ok(Payload::Json(merged))
    }

    /// JavaScript for every file of the plain program, regardless of
    /// `noEmitOnError`, in the shape `method` answers with.
    pub(super) fn ungated_javascript(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: &Value,
        snap: &Snap,
    ) -> Result<Value, RpcError> {
        let names = json_result(up.call(
            "getSourceFileNames",
            &json!({ "snapshot": snap.plain, "project": params.get("project") }),
        )?);
        let sources: Vec<&Value> = names
            .as_array()
            .into_iter()
            .flatten()
            .filter(|name| {
                name.as_str().is_some_and(|name| {
                    let lower = name.to_ascii_lowercase();
                    !name.starts_with(&self.lib_dir)
                        && !name.contains("/node_modules/")
                        && ![".d.ts", ".d.mts", ".d.cts", ".json"]
                            .iter()
                            .any(|extension| lower.ends_with(extension))
                })
            })
            .collect();
        let output = json_result(up.call(
            "getJavaScriptEmit",
            &json!({ "snapshot": snap.plain, "project": params.get("project"), "files": sources }),
        )?);
        if method == "emitToString" {
            return Ok(output);
        }
        let files = output
            .get("outputFiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let names: Vec<Value> = files
            .iter()
            .filter_map(|file| file.get("fileName").cloned())
            .collect();
        let texts: Vec<Value> = files
            .iter()
            .filter_map(|file| file.get("text").cloned())
            .collect();
        let mut result = json!({
            "emitSkipped": false,
            "diagnostics": output.get("diagnostics").cloned().unwrap_or_else(|| json!([])),
            "emittedFiles": names,
            "emittedFilesContents": [],
        });
        if snap.fs.full {
            result["emittedFilesContents"] = Value::Array(texts);
            return Ok(result);
        }
        if self.write_callback {
            return Err(RpcError::new(
                "tsover: with noEmitOnError, tsover writes JavaScript itself, which it cannot do through the writeFile callback. \
                 Use emitToString, or a full file system.",
            ));
        }
        for file in &files {
            let (Some(name), Some(text)) = (
                file.get("fileName").and_then(Value::as_str),
                file.get("text").and_then(Value::as_str),
            ) else {
                continue;
            };
            let path = std::path::Path::new(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    RpcError::new(format!("tsover: cannot write {name}: {error}"))
                })?;
            }
            fs::write(path, text)
                .map_err(|error| RpcError::new(format!("tsover: cannot write {name}: {error}")))?;
        }
        Ok(result)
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
        for item in items {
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

            if let Some(file) = snap.files.get(&key) {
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
                        self.map_related(snap, object);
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
                self.text_of(&snap.fs, &key, &file_name).map(|text| {
                    let text = without_bom(&text).to_string();
                    let offsets = Offsets::new(&text);
                    Arc::new((text, offsets))
                })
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

    pub(super) fn map_related(&self, snap: &Snap, diagnostic: &mut Map<String, Value>) {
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
            let Some(file) = snap.files.get(&key) else {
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
