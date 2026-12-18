//! Creating, updating and releasing snapshots, and pairing each plain
//! snapshot with the checked one the client holds.

use super::*;

impl Core {
    pub(super) fn parse_projects(value: Option<&Value>) -> Vec<ProjectInfo> {
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|project| ProjectInfo {
                id: project.get("id").cloned().unwrap_or(Value::Null),
                handle: project.get("handle").cloned().unwrap_or(Value::Null),
                dirty: project
                    .get("dirty")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
            .collect()
    }

    /// The projects of a snapshot derived from `base`, from a response that
    /// lists only the projects added or replaced since.
    pub(super) fn merge_projects(base: &[ProjectInfo], response: &Value) -> Vec<ProjectInfo> {
        let removed: Vec<&Value> = response
            .pointer("/changes/removedProjects")
            .and_then(Value::as_array)
            .map(|items| items.iter().collect())
            .unwrap_or_default();
        let mut projects: Vec<ProjectInfo> = base
            .iter()
            .filter(|project| !removed.contains(&&project.id))
            .cloned()
            .collect();
        for project in Self::parse_projects(response.get("projects")) {
            match projects
                .iter_mut()
                .find(|existing| existing.id == project.id)
            {
                Some(existing) => *existing = project,
                None => projects.push(project),
            }
        }
        projects
    }

    pub(super) fn create_snapshot(
        &self,
        up: &dyn Upstream,
        mut params: Value,
    ) -> Result<Payload, RpcError> {
        self.invalidate(params.get("fileNotifications"));
        let fs = self.derive_fs(&ClientFs::default(), params.get_mut("fileSystem"));
        let mut response = json_result(up.call("createSnapshot", &params)?);
        let projects = Self::parse_projects(response.get("projects"));
        self.pair(up, &mut response, projects, fs, None)?;
        Ok(Payload::Json(response))
    }

    pub(super) fn update_snapshot(
        &self,
        up: &dyn Upstream,
        mut params: Value,
    ) -> Result<Payload, RpcError> {
        let base = snapshot_id(params.get("snapshot"))
            .and_then(|id| lock(&self.state).snapshots.get(&id).cloned());
        let Some(base) = base else {
            return up.call("updateSnapshot", &params);
        };
        let client_changes = params.get("changes").cloned().unwrap_or_else(|| json!({}));
        params["snapshot"] = json!(base.plain);
        self.invalidate(params.pointer("/changes/fileNotifications"));
        let fs = self.derive_fs(&base.fs, params.pointer_mut("/changes/fileSystem"));
        let mut response = json_result(up.call("updateSnapshot", &params)?);
        let projects = Self::merge_projects(&base.projects, &response);
        self.pair(
            up,
            &mut response,
            projects,
            fs,
            Some((&base, client_changes)),
        )?;
        Ok(Payload::Json(response))
    }

    pub(super) fn language_server_snapshot(
        &self,
        up: &dyn Upstream,
        mut params: Value,
    ) -> Result<Payload, RpcError> {
        let base = snapshot_id(params.get("baseSnapshot"))
            .and_then(|id| lock(&self.state).snapshots.get(&id).cloned());
        if let Some(base) = &base {
            params["baseSnapshot"] = json!(base.plain);
        }
        let mut response = json_result(up.call("getCurrentLanguageServerSnapshot", &params)?);
        let projects = match &base {
            Some(base) => Self::merge_projects(&base.projects, &response),
            None => Self::parse_projects(response.get("projects")),
        };
        self.pair(up, &mut response, projects, ClientFs::default(), None)?;
        Ok(Payload::Json(response))
    }

    /// Finds the files with operator scopes in a freshly created plain
    /// snapshot and, if there are any, creates the checked snapshot the client
    /// will hold instead.
    ///
    /// The checked counterpart of an update is derived from the checked
    /// snapshot it updates, with the same changes, so projects the server does
    /// not rebuild ("dirty" ones) keep the rewritten programs they had.
    pub(super) fn pair(
        &self,
        up: &dyn Upstream,
        response: &mut Value,
        projects: Vec<ProjectInfo>,
        fs: ClientFs,
        base: Option<(&Arc<Snap>, Value)>,
    ) -> Result<(), RpcError> {
        let Some(plain) = snapshot_id(response.get("snapshot")) else {
            return Ok(());
        };
        let release_plain = |error: RpcError| {
            let _ = up.call("release", &json!({ "snapshot": plain }));
            error
        };
        let (mut files, mut disabled) = self
            .find_rewrites(up, plain, &projects, &fs)
            .map_err(release_plain)?;
        if let Some((base, _)) = &base {
            // Programs not rebuilt are the base snapshot's.
            for project in projects.iter().filter(|project| project.dirty) {
                for (key, file) in &base.files {
                    if file.project == project.handle && !files.contains_key(key) {
                        files.insert(key.clone(), file.clone());
                    }
                }
                if base.disabled.contains(&handle_key(&project.handle)) {
                    disabled.insert(handle_key(&project.handle));
                }
            }
        }
        let mut snap = Snap {
            id: plain,
            plain,
            projects,
            fs,
            files,
            disabled,
            pins: HashMap::new(),
        };
        if snap.is_paired() {
            let derived = match &base {
                Some((base, changes)) if base.is_paired() => {
                    self.derive_from_checked(up, &mut snap, base, changes.clone())
                }
                _ => self.derive_from_plain(up, &mut snap),
            };
            let checked = derived.map_err(release_plain)?;
            snap.id = checked;
            response["snapshot"] = json!(checked);
        }
        let mut state = lock(&self.state);
        if snap.is_paired() {
            state.paired += 1;
        }
        state.snapshots.insert(snap.id, Arc::new(snap));
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn find_rewrites(
        &self,
        up: &dyn Upstream,
        plain: u64,
        projects: &[ProjectInfo],
        fs: &ClientFs,
    ) -> Result<(HashMap<String, Arc<PairedFile>>, HashSet<String>), RpcError> {
        let mut files: HashMap<String, Arc<PairedFile>> = HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut disabled = HashSet::new();
        for project in projects.iter().filter(|project| !project.dirty) {
            let names = json_result(up.call(
                "getSourceFileNames",
                &json!({ "snapshot": plain, "project": project.handle }),
            )?);
            let names: Vec<&str> = names
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if names
                .iter()
                .any(|name| name.contains("tsover-runtime") && name.ends_with("/disable.d.ts"))
            {
                disabled.insert(handle_key(&project.handle));
            }
            for name in names {
                if !self.is_user_source(name) {
                    continue;
                }
                let key = Self::key_in(&lock(&self.state), name);
                if !seen.insert(key.clone()) {
                    continue;
                }
                let Some(text) = self.text_of(fs, &key, name) else {
                    continue;
                };
                if !transform::may_contain_scope(&text) {
                    continue;
                }
                let bom = text.starts_with('\u{feff}');
                let original = without_bom(&text);
                let Some(transformed) = transform::transform(original, name, Mode::Check) else {
                    continue;
                };
                let file = PairedFile {
                    file_name: name.to_string(),
                    project: project.handle.clone(),
                    original_offsets: Offsets::new(original),
                    virtual_offsets: Offsets::new(&transformed.text),
                    original: original.to_string(),
                    bom,
                    transformed,
                    original_tree: Mutex::new(None),
                    pair: Mutex::new(None),
                };
                files.insert(key, Arc::new(file));
            }
        }
        Ok((files, disabled))
    }

    pub(super) fn clean_project_ids(snap: &Snap) -> Vec<Value> {
        snap.projects
            .iter()
            .filter(|project| !project.dirty)
            .map(|project| project.id.clone())
            .collect()
    }

    /// A checked snapshot for a plain one with no checked predecessor: the
    /// plain one, with a layer of rewritten files.
    pub(super) fn derive_from_plain(
        &self,
        up: &dyn Upstream,
        snap: &mut Snap,
    ) -> Result<u64, RpcError> {
        let mut layer = Map::new();
        for file in snap.files.values() {
            let text = file.layer_text();
            layer.insert(file.file_name.clone(), Value::String(text.to_string()));
            snap.pins.insert(
                Self::key_in(&lock(&self.state), &file.file_name),
                (file.file_name.clone(), Some(text)),
            );
        }
        let mut changes = json!({ "fileSystem": { "kind": "layer", "files": layer } });
        let ensure = Self::clean_project_ids(snap);
        if !ensure.is_empty() {
            changes["ensurePrograms"] = Value::Array(ensure);
        }
        self.checked_update(up, snap, snap.plain, changes)
    }

    /// A checked snapshot for an update of a paired snapshot: the client's
    /// changes applied to the checked snapshot, plus a layer that keeps every
    /// file tsover ever replaced in sync with what the plain side sees.
    pub(super) fn derive_from_checked(
        &self,
        up: &dyn Upstream,
        snap: &mut Snap,
        base: &Snap,
        mut changes: Value,
    ) -> Result<u64, RpcError> {
        let mut base_pins = base.pins.clone();
        let request = changes
            .get_mut("fileSystem")
            .filter(|request| !request.is_null());
        // Where our files go: the client's layer, or a new one.
        let target: &mut Value = match request {
            Some(request) => {
                let kind = request
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("layer")
                    .to_string();
                match kind.as_str() {
                    "full" => {
                        base_pins.clear();
                        request
                    }
                    "snapshot" => {
                        let source = snapshot_id(request.get("snapshot"))
                            .and_then(|id| lock(&self.state).snapshots.get(&id).cloned());
                        if let Some(source) = source {
                            base_pins = source.pins.clone();
                        }
                        let inner = request
                            .as_object_mut()
                            .expect("an object")
                            .entry("fileSystem")
                            .or_insert(Value::Null);
                        if inner.is_null() {
                            *inner = json!({ "kind": "layer" });
                        }
                        inner
                    }
                    _ => request,
                }
            }
            None => {
                changes["fileSystem"] = json!({ "kind": "layer" });
                &mut changes["fileSystem"]
            }
        };
        let mut wanted: HashMap<String, (String, Option<Arc<str>>)> = HashMap::new();
        for (key, file) in &snap.files {
            wanted.insert(
                key.clone(),
                (file.file_name.clone(), Some(file.layer_text())),
            );
        }
        for (key, (name, _)) in &base_pins {
            if wanted.contains_key(key) {
                continue;
            }
            // No longer rewritten: back to what the plain side reads.
            let text = self.text_of(&snap.fs, key, name);
            wanted.insert(key.clone(), (name.clone(), text));
        }
        let object = target.as_object_mut().expect("a file system request");
        for (key, (name, text)) in &wanted {
            let unchanged = base_pins
                .get(key)
                .is_some_and(|(_, pinned)| pinned.as_deref() == text.as_deref());
            if unchanged {
                continue;
            }
            match text {
                Some(text) => {
                    let files = object.entry("files").or_insert_with(|| json!({}));
                    if let Some(files) = files.as_object_mut() {
                        files.insert(name.clone(), Value::String(text.to_string()));
                    }
                }
                None => {
                    let removed = object.entry("removedPaths").or_insert_with(|| json!([]));
                    if let Some(removed) = removed.as_array_mut() {
                        removed.push(Value::String(name.clone()));
                    }
                }
            }
        }
        snap.pins = wanted;
        // Projects the plain side rebuilt are rebuilt here as well.
        let clean = Self::clean_project_ids(snap);
        match changes.get_mut("ensurePrograms") {
            Some(Value::Bool(true)) => {}
            Some(Value::Array(ids)) => {
                for id in clean {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            _ if !clean.is_empty() => changes["ensurePrograms"] = Value::Array(clean),
            _ => {}
        }
        self.checked_update(up, snap, base.id, changes)
    }

    pub(super) fn checked_update(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        from: u64,
        changes: Value,
    ) -> Result<u64, RpcError> {
        let response = json_result(up.call(
            "updateSnapshot",
            &json!({ "snapshot": from, "changes": changes }),
        )?);
        let checked = snapshot_id(response.get("snapshot")).ok_or_else(|| {
            RpcError::new("tsover: the server did not create the checked snapshot")
        })?;
        // Project handles must agree, since the client only learns them from
        // the plain snapshot.
        for project in Self::parse_projects(response.get("projects")) {
            if let Some(known) = snap.projects.iter().find(|known| known.id == project.id) {
                if known.handle != project.handle {
                    let _ = up.call("release", &json!({ "snapshot": checked }));
                    return Err(RpcError::new(format!(
                        "tsover: project {} has a different handle in the snapshot tsover type-checks",
                        project.id
                    )));
                }
            }
        }
        Ok(checked)
    }

    pub(super) fn release(&self, up: &dyn Upstream, params: Value) -> Result<Payload, RpcError> {
        let snap = snapshot_id(params.get("snapshot")).and_then(|id| {
            let mut state = lock(&self.state);
            let snap = state.snapshots.remove(&id)?;
            if snap.is_paired() {
                state.paired -= 1;
            }
            state.known_trees.retain(|_, owners| {
                owners.retain(|owner| *owner != id);
                !owners.is_empty()
            });
            Some(snap)
        });
        let result = up.call("release", &params)?;
        if let Some(snap) = snap {
            if snap.plain != snap.id {
                up.call("release", &json!({ "snapshot": snap.plain }))?;
            }
        }
        Ok(result)
    }
}
