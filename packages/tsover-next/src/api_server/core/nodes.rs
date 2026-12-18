//! Syntax trees of rewritten files: fetching both versions, pairing their
//! nodes, and translating node handles and file identities between them.

use super::*;

impl Core {
    pub(super) fn check_tree(
        &self,
        bytes: &[u8],
        expected: &str,
        file_name: &str,
    ) -> Result<Decoded, RpcError> {
        let tree = encoded::decode(bytes)
            .map_err(|error| RpcError::new(format!("tsover: {file_name}: {error}")))?;
        if without_bom(&tree.text) != expected {
            return Err(RpcError::new(format!(
                "tsover: the server's copy of {file_name} is not the text tsover rewrote. \
                 It probably changed on disk without a fileNotifications entry; create or update a snapshot that reports the change."
            )));
        }
        Ok(tree)
    }

    pub(super) fn fetch_tree(
        &self,
        up: &dyn Upstream,
        snapshot: u64,
        file: &PairedFile,
        expected: &str,
    ) -> Result<Decoded, RpcError> {
        let payload = up.call(
            "getSourceFile",
            &json!({ "snapshot": snapshot, "project": file.project, "file": file.file_name }),
        )?;
        let bytes = source_bytes(&payload)?.ok_or_else(|| {
            RpcError::new(format!(
                "tsover: the server has no tree for {}",
                file.file_name
            ))
        })?;
        self.check_tree(&bytes, expected, &file.file_name)
    }

    pub(super) fn remember_tree(&self, node_id: u64, snapshot: u64) {
        let mut state = lock(&self.state);
        let owners = state.known_trees.entry(node_id).or_default();
        if !owners.contains(&snapshot) {
            owners.push(snapshot);
        }
    }

    pub(super) fn ensure_pair(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        file: &PairedFile,
    ) -> Result<Arc<FilePair>, RpcError> {
        if let Some(pair) = lock(&file.pair).clone() {
            return Ok(pair);
        }
        let original = match lock(&file.original_tree).clone() {
            Some(tree) => tree,
            None => Arc::new(self.fetch_tree(up, snap.plain, file, &file.original)?),
        };
        let rewritten = self.fetch_tree(up, snap.id, file, file.virtual_text())?;
        let pairing = Pairing::new(&original, &rewritten, &file.transformed.map);
        let pair = Arc::new(FilePair {
            original,
            rewritten,
            pairing,
        });
        self.remember_tree(pair.original.node_id, snap.id);
        *lock(&file.pair) = Some(pair.clone());
        Ok(pair)
    }

    pub(super) fn ensure_all(&self, up: &dyn Upstream, snap: &Snap) -> Result<(), RpcError> {
        for file in snap.files.values() {
            self.ensure_pair(up, snap, file)?;
        }
        Ok(())
    }

    pub(super) fn pairs(snap: &Snap) -> Vec<(Arc<PairedFile>, Arc<FilePair>)> {
        snap.files
            .values()
            .filter_map(|file| lock(&file.pair).clone().map(|pair| (file.clone(), pair)))
            .collect()
    }

    pub(super) fn file_with_tree(&self, snap: &Snap, id: u64) -> Option<Arc<PairedFile>> {
        Self::pairs(snap)
            .into_iter()
            .find(|(_, pair)| pair.original.node_id == id)
            .map(|(file, _)| file)
    }

    /// User trees to rewritten trees, in a request.
    pub(super) fn translate_request(
        &self,
        snap: &Snap,
        params: &mut Value,
    ) -> Result<(), RpcError> {
        let pairs = Self::pairs(snap);
        if pairs.is_empty() {
            return Ok(());
        }
        let by_original: HashMap<u64, &FilePair> = pairs
            .iter()
            .map(|(_, pair)| (pair.original.node_id, &**pair))
            .collect();
        fn walk(value: &mut Value, by_original: &HashMap<u64, &FilePair>) -> Result<(), RpcError> {
            match value {
                Value::String(text) => {
                    let Some(handle) = parse_handle(text) else {
                        return Ok(());
                    };
                    let Some(pair) = by_original.get(&handle.file) else {
                        return Ok(());
                    };
                    let index = pair
                        .pairing
                        .rewritten_of(handle.index)
                        .ok_or_else(|| no_counterpart(text))?;
                    let id = pair.rewritten.node_id;
                    *text = match (handle.kind, handle.path) {
                        (Some(_), Some(path)) => {
                            let kind = pair.rewritten.nodes[index as usize].kind;
                            format!("{index}.{kind}.#{id}.{path}")
                        }
                        _ => format!("{index}.#{id}"),
                    };
                }
                Value::Array(items) => {
                    for item in items {
                        walk(item, by_original)?;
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
                            let mapped =
                                pair.pairing.rewritten_of(index as u32).ok_or_else(|| {
                                    no_counterpart(&format!("{index}.#{}", pair.original.node_id))
                                })?;
                            object.insert("index".into(), json!(mapped));
                        }
                    }
                    for item in object.values_mut() {
                        walk(item, by_original)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        walk(params, &by_original)
    }

    /// Rewritten trees to user trees, in a response.
    pub(super) fn translate_response(&self, snap: &Snap, value: &mut Value) {
        let pairs = Self::pairs(snap);
        if pairs.is_empty() {
            return;
        }
        let by_rewritten: HashMap<u64, &FilePair> = pairs
            .iter()
            .map(|(_, pair)| (pair.rewritten.node_id, &**pair))
            .collect();
        fn handle(
            text: &str,
            by_rewritten: &HashMap<u64, &FilePair>,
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
            let id = pair.original.node_id;
            Some(Some(match (handle.kind, handle.path) {
                (Some(_), Some(path)) => {
                    let kind = pair.original.nodes[index as usize].kind;
                    format!("{index}.{kind}.#{id}.{path}")
                }
                _ => format!("{index}.#{id}"),
            }))
        }
        fn walk(value: &mut Value, by_rewritten: &HashMap<u64, &FilePair>) {
            match value {
                Value::String(text) => {
                    if let Some(Some(mapped)) = handle(text, by_rewritten, false) {
                        *text = mapped;
                    }
                }
                Value::Array(items) => {
                    let all_handles = !items.is_empty()
                        && items.iter().all(|item| {
                            item.as_str()
                                .is_some_and(|text| parse_handle(text).is_some())
                        });
                    if all_handles {
                        // Lists of references: copies of an operand the rewrite
                        // made have no place in the user's text.
                        let mut seen = HashSet::new();
                        items.retain_mut(|item| {
                            let text = item.as_str().unwrap_or_default().to_string();
                            match handle(&text, by_rewritten, true) {
                                Some(None) => false,
                                Some(Some(mapped)) => {
                                    *item = Value::String(mapped.clone());
                                    seen.insert(mapped)
                                }
                                None => seen.insert(text),
                            }
                        });
                        return;
                    }
                    for item in items {
                        walk(item, by_rewritten);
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
                                .insert("nodeId".into(), json!(pair.original.node_id.to_string()));
                            object.insert("contentHash".into(), json!(pair.original.content_hash));
                        }
                    }
                    let compact = object
                        .get("file")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse::<u64>().ok());
                    if let Some(pair) = compact.and_then(|id| by_rewritten.get(&id)) {
                        object.insert("file".into(), json!(pair.original.node_id.to_string()));
                    }
                    for item in object.values_mut() {
                        walk(item, by_rewritten);
                    }
                }
                _ => {}
            }
        }
        walk(value, &by_rewritten);
    }
}
