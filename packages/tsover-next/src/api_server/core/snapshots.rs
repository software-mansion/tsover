//! Creating, updating and releasing snapshots, and pairing each plain
//! snapshot with the checked one the client holds.

use super::*;

/// A plain snapshot the server just made, as tsover models it.
pub(super) struct NewSnap {
    pub projects: Vec<ProjectInfo>,
    pub fs: ClientFs,
    pub host: HostTexts,
    /// The file the client asked to prepare auto-imports for.
    pub prepare: Option<Value>,
}

/// What a snapshot's programs hold, as [`Core::find_rewrites`] finds it.
#[derive(Default)]
pub(super) struct Found {
    /// Rewritten files, by project handle key.
    pub files: HashMap<String, ProjectFiles>,
    /// Projects whose program imports `tsover-runtime/disable`.
    pub disabled: HashSet<String>,
}

/// The snapshot a new one is derived from.
pub(super) struct Base<'a> {
    pub snap: &'a Arc<Snap>,
    /// The client's changes, when the checked snapshot follows them (an
    /// update); `None` makes it from the plain one.
    pub changes: Option<Value>,
}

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
                options: project
                    .pointer("/parsedCommandLine/options")
                    .cloned()
                    .unwrap_or(Value::Null),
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
        let new = NewSnap {
            projects,
            fs,
            host: HostTexts::default(),
            prepare: params.get("prepareAutoImports").cloned(),
        };
        self.pair(up, &mut response, new, None)?;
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
        let changed = self.invalidate(params.pointer("/changes/fileNotifications"));
        let host = base.host.inherit(&changed);
        let fs = self.derive_fs(&base.fs, params.pointer_mut("/changes/fileSystem"));
        let mut response = json_result(up.call("updateSnapshot", &params)?);
        let new = NewSnap {
            projects: Self::merge_projects(&base.projects, &response),
            fs,
            host,
            prepare: client_changes.get("prepareAutoImports").cloned(),
        };
        let base = Base {
            snap: &base,
            changes: Some(client_changes),
        };
        self.pair(up, &mut response, new, Some(base))?;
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
        let (projects, host) = match &base {
            Some(base) => (
                Self::merge_projects(&base.projects, &response),
                base.host.inherit(&Changed::default()),
            ),
            None => (
                Self::parse_projects(response.get("projects")),
                HostTexts::default(),
            ),
        };
        let new = NewSnap {
            projects,
            fs: ClientFs::default(),
            host,
            prepare: None,
        };
        // The language server's changes are its own, so the checked
        // snapshot is made from the plain one.
        let base = base.as_ref().map(|snap| Base {
            snap,
            changes: None,
        });
        self.pair(up, &mut response, new, base)?;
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
        new: NewSnap,
        base: Option<Base>,
    ) -> Result<(), RpcError> {
        let Some(plain) = snapshot_id(response.get("snapshot")) else {
            return Ok(());
        };
        let release_plain = |error: RpcError| {
            let _ = up.call("release", &json!({ "snapshot": plain }));
            error
        };
        let mut snap = Snap {
            id: plain,
            plain,
            projects: new.projects,
            checked_handles: HashMap::new(),
            fs: new.fs,
            host: new.host,
            files: HashMap::new(),
            disabled: HashSet::new(),
            pins: HashMap::new(),
            used: Mutex::new(Vec::new()),
            stand_ins: Mutex::new(HashMap::new()),
            written: Mutex::new(written::Written::default()),
        };
        let previous = base.as_ref().map(|base| &**base.snap);
        let found = self
            .find_rewrites(up, &snap, previous)
            .map_err(release_plain)?;
        snap.files = found.files;
        snap.disabled = found.disabled;
        let derive_from = base
            .as_ref()
            .and_then(|base| Some((base.snap, base.changes.clone()?)));
        if let Some((base, _)) = &derive_from {
            // Programs not rebuilt are the base snapshot's.
            for project in snap.projects.iter().filter(|project| project.dirty) {
                let key = handle_key(&project.handle);
                if let Some(files) = base.files.get(&key) {
                    snap.files.insert(key.clone(), files.clone());
                }
                if base.disabled.contains(&key) {
                    snap.disabled.insert(key);
                }
            }
        }
        if snap.is_paired() {
            let derived = match derive_from {
                Some((base, changes)) if base.is_paired() => {
                    self.derive_from_checked(up, &mut snap, base, changes)
                }
                _ => self.derive_from_plain(up, &mut snap, new.prepare),
            };
            snap.id = derived.map_err(release_plain)?;
            response["snapshot"] = json!(snap.id);
        }
        let mut state = lock(&self.state);
        if snap.is_paired() {
            state.paired += 1;
        }
        if let Some(base) = previous {
            Self::inherit_trees(&mut state, base, &snap);
        }
        state.snapshots.insert(snap.id, Arc::new(snap));
        Ok(())
    }

    /// Makes `snap` an owner of the user trees `base` owns that it still
    /// has: the same text of the same file, in any of its projects. The client
    /// keeps using those trees in the new snapshot without asking for them
    /// again, as the server keeps them while the text and the parse options
    /// stay the same.
    fn inherit_trees(state: &mut State, base: &Snap, snap: &Snap) {
        let mut inherited = Vec::new();
        for (id, entry) in &state.trees {
            if !entry.owners.contains(&base.id) || entry.owners.contains(&snap.id) {
                continue;
            }
            let user = &entry.user;
            let key = Self::key_in(state, &user.file.file_name);
            // Projects that parse the text alike share the tree, so any
            // project that still has the text keeps it.
            let same = snap.files.values().any(|files| {
                files
                    .get(&key)
                    .is_some_and(|file| file.original == user.file.original)
            });
            if same {
                inherited.push(*id);
            }
        }
        for id in inherited {
            if let Some(entry) = state.trees.get_mut(&id) {
                entry.owners.push(snap.id);
            }
        }
    }

    /// The rewritten files of every project the server built for `snap`
    /// (dirty ones keep their base's), and the projects that disable tsover.
    /// Files whose text is the same as in `base`, the snapshot `snap`
    /// updates, keep their rewrite.
    pub(super) fn find_rewrites(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        base: Option<&Snap>,
    ) -> Result<Found, RpcError> {
        let mut found = Found::default();
        // Clean projects of one snapshot see the same text for a path.
        let mut by_key: HashMap<String, Option<Arc<PairedFile>>> = HashMap::new();
        for project in snap.projects.iter().filter(|project| !project.dirty) {
            let names = json_result(up.call(
                "getSourceFileNames",
                &json!({ "snapshot": snap.plain, "project": project.handle }),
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
                found.disabled.insert(handle_key(&project.handle));
            }
            let mut own = ProjectFiles::new();
            for &name in &names {
                let key = Self::key_in(&lock(&self.state), name);
                let file = match by_key.get(&key) {
                    Some(file) => file.clone(),
                    None => {
                        let file = self.rewrite(snap, base, &names, &key, name);
                        by_key.insert(key.clone(), file.clone());
                        file
                    }
                };
                if let Some(file) = file {
                    own.insert(key, file);
                }
            }
            if !own.is_empty() {
                found.files.insert(handle_key(&project.handle), own);
            }
        }
        Ok(found)
    }

    /// The rewrite of one file of a program, if [`Self::transform_of`] says
    /// it has one: `base`'s, if it rewrote the same text under the same name.
    fn rewrite(
        &self,
        snap: &Snap,
        base: Option<&Snap>,
        program: &[&str],
        key: &str,
        name: &str,
    ) -> Option<Arc<PairedFile>> {
        if !self.is_user_source(name) {
            return None;
        }
        let text = self.text_of(&snap.fs, &snap.host, key, name)?;
        let unchanged = base
            .and_then(|base| base.file(None, key))
            .filter(|file| file.original == *text && file.file_name == name);
        if let Some(file) = unchanged {
            return Some(file.clone());
        }
        let transformed = self.transform_of(program, name, &text)?;
        Some(Arc::new(PairedFile {
            file_name: name.to_string(),
            original_offsets: Offsets::new(&text),
            virtual_offsets: Offsets::new(&transformed.text),
            original: text.to_string(),
            transformed,
        }))
    }

    /// Whether a file of a program is transformed for the checker, and how:
    /// the one place that decides it. `program` is every file name of the
    /// program `name` is in, so a decision can depend on the rest of it.
    /// Today it only depends on the file's own text: files without an
    /// operator scope stay as they are, and the rest are rewritten in
    /// [`Mode::Check`], referencing the helper file.
    fn transform_of(&self, program: &[&str], name: &str, text: &str) -> Option<Transformed> {
        let _ = program;
        if !self.is_user_source(name) || !transform::may_contain_scope(text) {
            return None;
        }
        let transformed = transform::transform(text, name, Mode::Check)?;
        Some(self.helpers.referenced_by(text, transformed))
    }

    /// The files the checked snapshot of `snap` has in place of the plain
    /// one's, by path key: the rewrites of `projects`, and the helper file
    /// they reference.
    fn checked_files<'a>(
        &self,
        snap: &Snap,
        projects: impl Iterator<Item = &'a ProjectInfo>,
    ) -> HashMap<String, (String, Option<Arc<str>>)> {
        let mut files = HashMap::new();
        for project in projects {
            for (key, file) in snap
                .files
                .get(&handle_key(&project.handle))
                .into_iter()
                .flatten()
            {
                files.insert(
                    key.clone(),
                    (file.file_name.clone(), Some(file.layer_text())),
                );
            }
        }
        let name = self.helpers.name().to_string();
        let key = Self::key_in(&lock(&self.state), &name);
        files.insert(key, (name, Some(HelperFile::text())));
        files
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
        prepare: Option<Value>,
    ) -> Result<u64, RpcError> {
        let mut layer = Map::new();
        for (key, (name, text)) in self.checked_files(snap, snap.projects.iter()) {
            if let Some(text) = &text {
                layer.insert(name.clone(), Value::String(text.to_string()));
            }
            snap.pins.insert(key, (name, text));
        }
        let mut changes = json!({ "fileSystem": { "kind": "layer", "files": layer } });
        let ensure = Self::clean_project_ids(snap);
        if !ensure.is_empty() {
            changes["ensurePrograms"] = Value::Array(ensure);
        }
        // Auto-import indexes are prepared per snapshot: the checked one
        // answers completions.
        if let Some(prepare) = prepare.filter(|prepare| !prepare.is_null()) {
            changes["prepareAutoImports"] = prepare;
        }
        // Projects keep their handles across updates of one snapshot.
        let (checked, _) = self.checked_update(up, snap, snap.plain, changes, HashMap::new())?;
        Ok(checked)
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
                            // The source's entries, its pins among them, go over ours.
                            if source.fs.full {
                                base_pins = source.pins.clone();
                            } else {
                                base_pins.extend(source.pins.clone());
                            }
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
        // Projects the server did not rebuild keep what the base gave them.
        let clean = snap.projects.iter().filter(|project| !project.dirty);
        let mut wanted = self.checked_files(snap, clean);
        for (key, (name, _)) in &base_pins {
            if wanted.contains_key(key) {
                continue;
            }
            // No longer rewritten: back to what the plain side reads.
            let text = self.text_of(&snap.fs, &snap.host, key, name);
            wanted.insert(key.clone(), (name.clone(), text));
        }
        let object = target.as_object_mut().expect("a file system request");
        let state = lock(&self.state);
        let named = Self::named_paths(&state, object);
        for (key, (name, text)) in &wanted {
            // The client's own entry for the path replaces the pinned text, so
            // ours must be sent again even when it did not change.
            let mentioned = named.iter().any(|named| is_within(key, named));
            let unchanged = !mentioned
                && base_pins
                    .get(key)
                    .is_some_and(|(_, pinned)| pinned.as_deref() == text.as_deref());
            if unchanged {
                continue;
            }
            // One entry per file, in the client's spelling if it has one: the
            // server refuses two names of the same path.
            let spelling = Self::take_entry(&state, object, key).unwrap_or_else(|| name.clone());
            match text {
                Some(text) => {
                    let files = object.entry("files").or_insert_with(|| json!({}));
                    if let Some(files) = files.as_object_mut() {
                        files.insert(spelling, Value::String(text.to_string()));
                    }
                }
                None => {
                    let removed = object.entry("removedPaths").or_insert_with(|| json!([]));
                    if let Some(removed) = removed.as_array_mut() {
                        removed.push(Value::String(spelling));
                    }
                }
            }
        }
        drop(state);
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
        let (checked, handles) =
            self.checked_update(up, snap, base.id, changes, base.checked_handles.clone())?;
        snap.checked_handles = handles;
        Ok(checked)
    }

    /// The path keys a request file system names: its files, symbolic links
    /// and removed paths.
    fn named_paths(state: &State, request: &Map<String, Value>) -> Vec<String> {
        let mut named = Vec::new();
        for field in ["files", "symlinks"] {
            if let Some(entries) = request.get(field).and_then(Value::as_object) {
                named.extend(entries.keys().map(|name| Self::key_in(state, name)));
            }
        }
        if let Some(removed) = request.get("removedPaths").and_then(Value::as_array) {
            named.extend(
                removed
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|name| Self::key_in(state, name)),
            );
        }
        named
    }

    /// Removes every entry the request has for the file at `key` (a file,
    /// a symbolic link, or a removal), returning its name.
    fn take_entry(state: &State, request: &mut Map<String, Value>, key: &str) -> Option<String> {
        let mut spelling = None;
        for field in ["files", "symlinks"] {
            if let Some(entries) = request.get_mut(field).and_then(Value::as_object_mut) {
                let names: Vec<String> = entries
                    .keys()
                    .filter(|name| Self::key_in(state, name) == key)
                    .cloned()
                    .collect();
                for name in names {
                    entries.remove(&name);
                    spelling.get_or_insert(name);
                }
            }
        }
        if let Some(removed) = request
            .get_mut("removedPaths")
            .and_then(Value::as_array_mut)
        {
            removed.retain(|name| {
                let same = name
                    .as_str()
                    .is_some_and(|name| Self::key_in(state, name) == key);
                if same {
                    spelling.get_or_insert_with(|| name.as_str().unwrap_or_default().to_string());
                }
                !same
            });
        }
        spelling
    }

    /// Creates the checked snapshot as an update of `from`, and returns it
    /// with the handles it gave projects that differ from the plain side's
    /// (`known` are those of the snapshot `from` came from).
    pub(super) fn checked_update(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        from: u64,
        changes: Value,
        known: HashMap<String, Value>,
    ) -> Result<(u64, HashMap<String, Value>), RpcError> {
        let response = json_result(up.call(
            "updateSnapshot",
            &json!({ "snapshot": from, "changes": changes }),
        )?);
        let checked = snapshot_id(response.get("snapshot")).ok_or_else(|| {
            RpcError::new("tsover: the server did not create the checked snapshot")
        })?;
        // A project opened by this update got a handle of its own on each side.
        let mut handles: HashMap<String, Value> = known
            .into_iter()
            .filter(|(plain, _)| {
                snap.projects
                    .iter()
                    .any(|project| &handle_key(&project.handle) == plain)
            })
            .collect();
        for project in Self::parse_projects(response.get("projects")) {
            if let Some(known) = snap.projects.iter().find(|known| known.id == project.id) {
                let plain = handle_key(&known.handle);
                if known.handle == project.handle {
                    handles.remove(&plain);
                } else {
                    handles.insert(plain, project.handle);
                }
            }
        }
        Ok((checked, handles))
    }

    pub(super) fn release(&self, up: &dyn Upstream, params: Value) -> Result<Payload, RpcError> {
        let snap = snapshot_id(params.get("snapshot")).and_then(|id| {
            let mut state = lock(&self.state);
            let snap = state.snapshots.remove(&id)?;
            if snap.is_paired() {
                state.paired -= 1;
            }
            state.trees.retain(|_, entry| {
                entry.owners.retain(|owner| *owner != id);
                !entry.owners.is_empty()
            });
            Some(snap)
        });
        if let Some(snap) = &snap {
            // Pairs only this snapshot used go with it.
            lock(&snap.used).clear();
            lock(&self.state)
                .pairs
                .retain(|_, pair| pair.strong_count() > 0);
        }
        let result = up.call("release", &params)?;
        if let Some(snap) = snap {
            if snap.plain != snap.id {
                up.call("release", &json!({ "snapshot": snap.plain }))?;
            }
        }
        Ok(result)
    }
}
