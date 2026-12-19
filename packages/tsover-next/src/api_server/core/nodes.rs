//! Syntax trees of rewritten files: fetching both versions, pairing their
//! nodes, and translating node handles and file identities between them.
//!
//! Trees are paired lazily, only for files a request or an answer names, and
//! a pair is reused for as long as the server keeps both trees (see
//! [`State::pairs`]).

use super::operators::Role;
use super::*;

/// The file IDs a request names: in node handles, and in source file
/// descriptors.
fn named_tree_ids(params: &Value) -> Vec<u64> {
    let mut ids = Vec::new();
    Core::visit_tree_ids(params, &mut |id| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    });
    ids
}

/// The rewritten trees an answer names, with a file name where the answer
/// gives one: handles carry the path of their file, descriptors its name.
/// Compact symbol references carry only an ID.
fn answered_tree_ids(value: &Value, keys: HandleKeys) -> Vec<(u64, Option<String>)> {
    let mut found: Vec<(u64, Option<String>)> = Vec::new();
    let mut add = |id: u64, name: Option<&str>| match found.iter_mut().find(|(seen, _)| *seen == id)
    {
        Some((_, known)) => {
            if known.is_none() {
                *known = name.map(str::to_string);
            }
        }
        None => found.push((id, name.map(str::to_string))),
    };
    visit_handles(value, keys, &mut |text| {
        if let Some(handle) = parse_handle(text) {
            add(handle.file, handle.path);
        }
    });
    fn walk(value: &Value, add: &mut impl FnMut(u64, Option<&str>)) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| walk(item, add)),
            Value::Object(object) => {
                let id = |key: &str| {
                    object
                        .get(key)
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse::<u64>().ok())
                };
                if is_descriptor(object) {
                    if let Some(id) = id("nodeId") {
                        add(id, object.get("fileName").and_then(Value::as_str));
                    }
                }
                if let Some(id) = id("file") {
                    add(id, None);
                }
                object.values().for_each(|item| walk(item, add));
            }
            _ => {}
        }
    }
    walk(value, &mut add);
    found
}

/// Drops the usages of a signature whose name or call is a copy the rewrite
/// made (an operand appears more than once in the call that replaces its
/// operator) or a call it added.
fn drop_copied_usages(value: &mut Value, by_rewritten: &HashMap<u64, Arc<FilePair>>) {
    let Value::Array(usages) = value else {
        return;
    };
    usages.retain(|usage| {
        ["name", "call"].iter().all(|key| {
            let Some(handle) = usage
                .get(*key)
                .and_then(Value::as_str)
                .and_then(parse_handle)
            else {
                return true;
            };
            by_rewritten
                .get(&handle.file)
                .is_none_or(|pair| pair.pairing.is_first_copy(handle.index))
        })
    });
}

impl Core {
    pub(super) fn check_tree(
        &self,
        bytes: &[u8],
        expected: &str,
        file_name: &str,
    ) -> Result<Decoded, RpcError> {
        let tree = encoded::decode(bytes)
            .map_err(|error| RpcError::new(format!("tsover: {file_name}: {error}")))?;
        if without_bom(&tree.text) != without_bom(expected) {
            return Err(RpcError::new(format!(
                "tsover: the server's copy of {file_name} is not the text tsover rewrote. \
                 It probably changed on disk without a fileNotifications entry; create or update a snapshot that reports the change."
            )));
        }
        Ok(tree)
    }

    fn fetch_tree(
        &self,
        up: &dyn Upstream,
        snapshot: u64,
        project: &Value,
        file: &PairedFile,
        expected: &str,
    ) -> Result<Decoded, RpcError> {
        let payload = up.call(
            "getSourceFile",
            &json!({ "snapshot": snapshot, "project": project, "file": file.file_name }),
        )?;
        let bytes = source_bytes(&payload)?.ok_or_else(|| {
            RpcError::new(format!(
                "tsover: the server has no tree for {}",
                file.file_name
            ))
        })?;
        self.check_tree(&bytes, expected, &file.file_name)
    }

    /// Records that the client holds a user tree from `snapshot`, and
    /// returns the one record of it.
    pub(super) fn remember_tree(
        &self,
        tree: Decoded,
        file: &Arc<PairedFile>,
        project: &Value,
        snapshot: u64,
    ) -> Arc<UserTree> {
        let mut state = lock(&self.state);
        let entry = state
            .trees
            .entry(tree.node_id)
            .or_insert_with(|| TreeEntry {
                user: Arc::new(UserTree {
                    tree,
                    file: file.clone(),
                    project: project.clone(),
                }),
                owners: Vec::new(),
            });
        if !entry.owners.contains(&snapshot) {
            entry.owners.push(snapshot);
        }
        entry.user.clone()
    }

    /// Makes a pair findable by both of its trees, and keeps it alive for as
    /// long as `snap` is. The client receives its user tree in answers about
    /// `snap`.
    fn adopt(&self, snap: &Snap, pair: &Arc<FilePair>) {
        {
            let mut used = lock(&snap.used);
            if !used.iter().any(|known| Arc::ptr_eq(known, pair)) {
                used.push(pair.clone());
            }
        }
        let mut state = lock(&self.state);
        for id in [pair.user.tree.node_id, pair.rewritten.node_id] {
            state.pairs.insert(id, Arc::downgrade(pair));
        }
        let entry = state
            .trees
            .entry(pair.user.tree.node_id)
            .or_insert_with(|| TreeEntry {
                user: pair.user.clone(),
                owners: Vec::new(),
            });
        if !entry.owners.contains(&snap.id) {
            entry.owners.push(snap.id);
        }
    }

    /// A live pair one of whose trees has this ID.
    fn cached_pair(&self, id: u64) -> Option<Arc<FilePair>> {
        lock(&self.state).pairs.get(&id)?.upgrade()
    }

    /// Fetches both trees of `file` as `project` parsed them for `snap`, and
    /// pairs them.
    fn fetch_pair(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: &Value,
        file: &Arc<PairedFile>,
    ) -> Result<Arc<FilePair>, RpcError> {
        let original = self.fetch_tree(up, snap.plain, project, file, &file.original)?;
        let user = match self.cached_pair(original.node_id) {
            Some(pair) if pair.user.tree.node_id == original.node_id => pair.user.clone(),
            _ => self.remember_tree(original, file, project, snap.id),
        };
        self.pair_user_tree(up, snap, project, user)
    }

    /// Fetches the rewritten counterpart of a user tree in `snap`, and pairs
    /// the two.
    fn pair_user_tree(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: &Value,
        user: Arc<UserTree>,
    ) -> Result<Arc<FilePair>, RpcError> {
        let file = &user.file;
        let rewritten = self.fetch_tree(
            up,
            snap.id,
            snap.checked_handle(project),
            file,
            file.virtual_text(),
        )?;
        let pairing = Pairing::new(&user.tree, &rewritten, &file.transformed.map);
        let pair = Arc::new(FilePair {
            user,
            rewritten,
            pairing,
        });
        self.adopt(snap, &pair);
        Ok(pair)
    }

    /// The pair of a user tree a request about `snap` names, if the tree is
    /// one of a rewritten file `snap` still has.
    pub(super) fn pair_of_user_tree(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        id: u64,
        project: Option<&Value>,
    ) -> Result<Option<Arc<FilePair>>, RpcError> {
        if let Some(pair) = self.cached_pair(id) {
            if pair.user.tree.node_id == id {
                self.adopt(snap, &pair);
                return Ok(Some(pair));
            }
        }
        let Some(user) = lock(&self.state)
            .trees
            .get(&id)
            .map(|entry| entry.user.clone())
        else {
            return Ok(None);
        };
        let project = project.unwrap_or(&user.project).clone();
        let key = Self::key_in(&lock(&self.state), &user.file.file_name);
        // A tree of text the snapshot no longer has is stale there, as it is
        // on the stock server: its handles stay untranslated, and fail.
        let current = snap
            .file(Some(&project), &key)
            .is_some_and(|file| file.original == user.file.original);
        if !current {
            return Ok(None);
        }
        self.pair_user_tree(up, snap, &project, user).map(Some)
    }

    /// The pair of a rewritten tree an answer about `snap` names, found by
    /// the name of its file.
    fn pair_of_rewritten(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        id: u64,
        name: Option<&str>,
        project: Option<&Value>,
    ) -> Result<Option<Arc<FilePair>>, RpcError> {
        if let Some(pair) = self.cached_pair(id) {
            if pair.rewritten.node_id == id {
                self.adopt(snap, &pair);
                return Ok(Some(pair));
            }
        }
        let Some(name) = name else {
            return Ok(None);
        };
        let key = Self::key_in(&lock(&self.state), name);
        // The project the request names first, then any that has the file.
        let candidates = project.into_iter().chain(
            snap.projects
                .iter()
                .map(|project| &project.handle)
                .filter(|handle| Some(*handle) != project),
        );
        for candidate in candidates {
            let Some(file) = snap.file(Some(candidate), &key) else {
                continue;
            };
            let pair = self.fetch_pair(up, snap, candidate, file)?;
            if pair.rewritten.node_id == id {
                return Ok(Some(pair));
            }
        }
        Ok(None)
    }

    /// The pair of a rewritten file as `project` parsed it for `snap`: one a
    /// request about `snap` already used, or a new one.
    pub(super) fn pair_of_file(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: &Value,
        file: &Arc<PairedFile>,
    ) -> Result<Arc<FilePair>, RpcError> {
        let used = lock(&snap.used)
            .iter()
            .find(|pair| Arc::ptr_eq(&pair.user.file, file) && pair.user.project == *project)
            .cloned();
        match used {
            Some(pair) => Ok(pair),
            None => self.fetch_pair(up, snap, project, file),
        }
    }

    /// User trees to rewritten trees, in a request to `method`. What a node
    /// stands for depends on what the request asks about it (see
    /// [`operators::role`]).
    pub(super) fn translate_request(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
        method: &str,
        params: &mut Value,
    ) -> Result<(), RpcError> {
        let mut by_original: HashMap<u64, Arc<FilePair>> = HashMap::new();
        for id in named_tree_ids(params) {
            if let Some(pair) = self.pair_of_user_tree(up, snap, id, project)? {
                by_original.insert(id, pair);
            }
        }
        if by_original.is_empty() {
            return Ok(());
        }
        // An operator expression whose file has no binary expression to ask
        // for the unknown signature at.
        let signature = operators::role(method, "location");
        let lone = params
            .get("location")
            .and_then(Value::as_str)
            .and_then(parse_handle)
            .and_then(|handle| Some((by_original.get(&handle.file)?, handle.index)))
            .is_some_and(|(pair, index)| {
                pair.rewrite_of(index).is_some() && pair.counterpart(index, signature).is_none()
            });
        let stand_in = match signature {
            Role::Signature if lone => Some(self.unknown_signature_stand_in(up, snap, project)?),
            _ => None,
        };
        fn counterpart(
            pair: &FilePair,
            index: u32,
            role: Role,
            text: &str,
        ) -> Result<u32, RpcError> {
            pair.counterpart(index, role)
                .ok_or_else(|| no_counterpart(text))
        }
        fn handle(
            text: &mut String,
            role: Role,
            by_original: &HashMap<u64, Arc<FilePair>>,
            stand_in: Option<&str>,
        ) -> Result<(), RpcError> {
            let Some(parsed) = parse_handle(text) else {
                return Ok(());
            };
            let Some(pair) = by_original.get(&parsed.file) else {
                return Ok(());
            };
            if let Some(stand_in) = stand_in.filter(|_| {
                role == Role::Signature
                    && pair.rewrite_of(parsed.index).is_some()
                    && pair.counterpart(parsed.index, role).is_none()
            }) {
                *text = stand_in.to_string();
                return Ok(());
            }
            let index = counterpart(pair, parsed.index, role, text)?;
            let id = pair.rewritten.node_id;
            *text = match (parsed.kind, parsed.path) {
                (Some(_), Some(path)) => {
                    let kind = pair.rewritten.nodes[index as usize].kind;
                    format!("{index}.{kind}.#{id}.{path}")
                }
                _ => format!("{index}.#{id}"),
            };
            Ok(())
        }
        fn walk(
            value: &mut Value,
            method: &str,
            by_original: &HashMap<u64, Arc<FilePair>>,
            stand_in: Option<&str>,
        ) -> Result<(), RpcError> {
            match value {
                Value::Array(items) => {
                    for item in items {
                        walk(item, method, by_original, stand_in)?;
                    }
                }
                Value::Object(object) => {
                    if is_descriptor(object) {
                        let id = object
                            .get("nodeId")
                            .and_then(Value::as_str)
                            .and_then(|id| id.parse::<u64>().ok());
                        if let Some(pair) = id.and_then(|id| by_original.get(&id)) {
                            object
                                .insert("nodeId".into(), json!(pair.rewritten.node_id.to_string()));
                            object.insert("contentHash".into(), json!(pair.rewritten.content_hash));
                        }
                    }
                    // getSymbolOfDeclaration addresses a node by index next to the descriptor.
                    if let (Some(Value::Object(file)), Some(index)) = (
                        object.get("file"),
                        object.get("index").and_then(Value::as_u64),
                    ) {
                        let id = file
                            .get("nodeId")
                            .and_then(Value::as_str)
                            .and_then(|id| id.parse::<u64>().ok());
                        if let Some(pair) = id.and_then(|id| by_original.get(&id)) {
                            let text = format!("{index}.#{}", pair.user.tree.node_id);
                            let mapped = counterpart(pair, index as u32, Role::Node, &text)?;
                            object.insert("index".into(), json!(mapped));
                        }
                    }
                    for (key, item) in object.iter_mut() {
                        if HandleKeys::REQUEST.contains(key) {
                            let role = operators::role(method, key);
                            match item {
                                Value::String(text) => handle(text, role, by_original, stand_in)?,
                                Value::Array(items) => {
                                    for item in items {
                                        if let Value::String(text) = item {
                                            handle(text, role, by_original, stand_in)?;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        walk(item, method, by_original, stand_in)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        walk(params, method, &by_original, stand_in.as_deref())
    }

    /// Rewritten trees to user trees, in the answer to `method`.
    pub(super) fn translate_response(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
        method: &str,
        value: &mut Value,
    ) -> Result<(), RpcError> {
        let keys = HandleKeys::response(method);
        let mut by_rewritten: HashMap<u64, Arc<FilePair>> = HashMap::new();
        for (id, name) in answered_tree_ids(value, keys) {
            if let Some(pair) = self.pair_of_rewritten(up, snap, id, name.as_deref(), project)? {
                by_rewritten.insert(id, pair);
            }
        }
        if by_rewritten.is_empty() {
            return Ok(());
        }
        fn handle(
            text: &str,
            by_rewritten: &HashMap<u64, Arc<FilePair>>,
            own_only: bool,
        ) -> Option<Option<String>> {
            let handle = parse_handle(text)?;
            let pair = by_rewritten.get(&handle.file)?;
            if own_only && !pair.pairing.has_own_counterpart(handle.index) {
                return Some(None);
            }
            let index = pair
                .pairing
                .original_of(&pair.rewritten, handle.index)
                .unwrap_or(1);
            let id = pair.user.tree.node_id;
            Some(Some(match (handle.kind, handle.path) {
                (Some(_), Some(path)) => {
                    let kind = pair.user.tree.nodes[index as usize].kind;
                    format!("{index}.{kind}.#{id}.{path}")
                }
                _ => format!("{index}.#{id}"),
            }))
        }
        /// A value under a handle key: one handle, or a list of them.
        fn handles(value: &mut Value, by_rewritten: &HashMap<u64, Arc<FilePair>>) {
            match value {
                Value::String(text) => {
                    if let Some(Some(mapped)) = handle(text, by_rewritten, false) {
                        *text = mapped;
                    }
                }
                Value::Array(items) => {
                    // Lists of references: copies of an operand the rewrite
                    // made have no place in the user's text.
                    let mut seen = HashSet::new();
                    items.retain_mut(|item| {
                        let Some(text) = item.as_str().map(str::to_string) else {
                            return true;
                        };
                        match handle(&text, by_rewritten, true) {
                            Some(None) => false,
                            Some(Some(mapped)) => {
                                *item = Value::String(mapped.clone());
                                seen.insert(mapped)
                            }
                            None => seen.insert(text),
                        }
                    });
                }
                _ => {}
            }
        }
        fn walk(value: &mut Value, keys: HandleKeys, by_rewritten: &HashMap<u64, Arc<FilePair>>) {
            match value {
                Value::Array(items) => {
                    for item in items {
                        walk(item, keys, by_rewritten);
                    }
                }
                Value::Object(object) => {
                    if is_descriptor(object) {
                        let id = object
                            .get("nodeId")
                            .and_then(Value::as_str)
                            .and_then(|id| id.parse::<u64>().ok());
                        if let Some(pair) = id.and_then(|id| by_rewritten.get(&id)) {
                            object
                                .insert("nodeId".into(), json!(pair.user.tree.node_id.to_string()));
                            object.insert("contentHash".into(), json!(pair.user.tree.content_hash));
                        }
                    }
                    let compact = object
                        .get("file")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse::<u64>().ok());
                    if let Some(pair) = compact.and_then(|id| by_rewritten.get(&id)) {
                        object.insert("file".into(), json!(pair.user.tree.node_id.to_string()));
                    }
                    for (key, item) in object.iter_mut() {
                        if keys.contains(key) {
                            handles(item, by_rewritten);
                        }
                        walk(item, keys, by_rewritten);
                    }
                }
                _ => {}
            }
        }
        if keys.whole {
            handles(value, &by_rewritten);
        }
        if method == "getSignatureUsages" {
            drop_copied_usages(value, &by_rewritten);
        }
        walk(value, keys, &by_rewritten);
        if method == "getSignatureUsages" {
            if let Value::Array(usages) = value {
                let mut seen = HashSet::new();
                usages.retain(|usage| seen.insert(usage.to_string()));
            }
        }
        Ok(())
    }
}
