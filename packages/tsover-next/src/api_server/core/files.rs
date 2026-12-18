//! What the server reads for a file, as far as tsover can tell.

use super::*;

impl Core {
    /// The text the server reads for a file, as far as the proxy can tell: the
    /// client's file system layers, then its `readFile` callback, then disk.
    pub(super) fn text_of(&self, fs: &ClientFs, key: &str, name: &str) -> Option<Arc<str>> {
        if let Some(entry) = fs.lookup(key) {
            return entry;
        }
        let mut state = lock(&self.state);
        if let Some(entry) = state.callback_files.get(key) {
            return entry.clone();
        }
        let metadata = fs::metadata(name).ok()?;
        let modified = metadata.modified().ok();
        if let Some(entry) = state.disk.get(key) {
            if entry.len == metadata.len() && entry.modified == modified && modified.is_some() {
                return entry.text.clone();
            }
        }
        let text: Option<Arc<str>> = fs::read_to_string(name).ok().map(Arc::from);
        state.disk.insert(
            key.to_string(),
            DiskEntry {
                len: metadata.len(),
                modified,
                text: text.clone(),
            },
        );
        text
    }

    /// Records what the client's `readFile` callback answered for `path`.
    pub fn observe_read_file(&self, path: &Value, response: &Value) {
        let Some(path) = path.as_str() else {
            return;
        };
        let mut state = lock(&self.state);
        let key = Self::key_in(&state, path);
        match response.get("kind").and_then(Value::as_str) {
            Some("value") => {
                let text = response.get("value").and_then(Value::as_str).map(Arc::from);
                state.callback_files.insert(key, text);
            }
            Some("missing") => {
                state.callback_files.insert(key, None);
            }
            _ => {
                state.callback_files.remove(&key);
            }
        }
    }

    pub(super) fn invalidate(&self, notifications: Option<&Value>) {
        let Some(notifications) = notifications else {
            return;
        };
        let mut state = lock(&self.state);
        if notifications.get("invalidateAll").and_then(Value::as_bool) == Some(true) {
            state.disk.clear();
            state.callback_files.clear();
            return;
        }
        for field in ["changed", "created", "deleted"] {
            for document in notifications
                .get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(key) = Self::document_key(&state, document) {
                    state.disk.remove(&key);
                    state.callback_files.remove(&key);
                }
            }
        }
    }

    /// Applies a request file system to a snapshot's model, and points
    /// references to client snapshots at the plain snapshots behind them.
    pub(super) fn derive_fs(&self, base: &ClientFs, request: Option<&mut Value>) -> ClientFs {
        let Some(request) = request else {
            return base.clone();
        };
        let state = lock(&self.state);
        Self::derive_fs_in(&state, base, request)
    }

    pub(super) fn derive_fs_in(state: &State, base: &ClientFs, request: &mut Value) -> ClientFs {
        let kind = request
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("layer")
            .to_string();
        if kind == "snapshot" {
            let source = snapshot_id(request.get("snapshot"))
                .and_then(|id| state.snapshots.get(&id).cloned());
            let mut result = base.clone();
            if let Some(source) = &source {
                request["snapshot"] = json!(source.plain);
                if source.fs.full {
                    result = source.fs.clone();
                } else {
                    result
                        .files
                        .extend(source.fs.files.iter().map(|(k, v)| (k.clone(), v.clone())));
                    result.removed.extend(source.fs.removed.iter().cloned());
                }
            }
            return match request.get_mut("fileSystem") {
                Some(inner) if !inner.is_null() => Self::derive_fs_in(state, &result, inner),
                _ => result,
            };
        }
        let mut result = if kind == "full" {
            ClientFs {
                full: true,
                ..ClientFs::default()
            }
        } else {
            base.clone()
        };
        for removed in request
            .get("removedPaths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let key = Self::key_in(state, removed);
            result
                .files
                .retain(|path, _| path != &key && !path.starts_with(&format!("{key}/")));
            result.removed.push(key);
        }
        if let Some(files) = request.get("files").and_then(Value::as_object) {
            for (name, text) in files {
                let key = Self::key_in(state, name);
                result.files.insert(key, text.as_str().map(Arc::from));
            }
        }
        result
    }
}
