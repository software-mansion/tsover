//! What the server reads for a file, as far as tsover can tell.

use super::*;

impl Core {
    /// The text the server holds for a file, as far as the proxy can tell:
    /// the client's file system layers, then what this snapshot's server
    /// already read from the host, then the client's `readFile` callback,
    /// then disk. `host` learns what had to be read.
    pub(super) fn text_of(
        &self,
        fs: &ClientFs,
        host: &HostTexts,
        key: &str,
        name: &str,
    ) -> Option<Arc<str>> {
        let resolved = match fs.lookup(key) {
            Source::Known(text) => return text,
            Source::Host(resolved) => resolved,
        };
        if let Some(text) = lock(&host.0).get(&resolved) {
            return text.clone();
        }
        // A symbolic link is read where it leads.
        let path = if resolved == key { name } else { &resolved };
        let text = self.read_host(&resolved, path);
        lock(&host.0).insert(resolved, text.clone());
        text
    }

    /// What the client's `readFile` callback last answered, or the file on
    /// disk as the compiler decodes it (see [`decode_file`]).
    fn read_host(&self, key: &str, path: &str) -> Option<Arc<str>> {
        let mut state = lock(&self.state);
        if let Some(entry) = state.callback_files.get(key) {
            return entry.clone();
        }
        let metadata = fs::metadata(path).ok()?;
        let modified = metadata.modified().ok();
        if let Some(entry) = state.disk.get(key) {
            if entry.len == metadata.len() && entry.modified == modified && modified.is_some() {
                return entry.text.clone();
            }
        }
        let text: Option<Arc<str>> = fs::read(path).ok().and_then(decode_file).map(Arc::from);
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

    /// Forgets what the host said about the files a request's
    /// `fileNotifications` reports, and returns them.
    pub(super) fn invalidate(&self, notifications: Option<&Value>) -> Changed {
        let Some(notifications) = notifications else {
            return Changed::default();
        };
        let mut state = lock(&self.state);
        if notifications.get("invalidateAll").and_then(Value::as_bool) == Some(true) {
            state.disk.clear();
            state.callback_files.clear();
            return Changed {
                all: true,
                keys: Vec::new(),
            };
        }
        let mut keys = Vec::new();
        for field in ["changed", "created", "deleted"] {
            for document in notifications
                .get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(key) = Self::document_key(&state, document) {
                    state.disk.retain(|known, _| !is_within(known, &key));
                    state
                        .callback_files
                        .retain(|known, _| !is_within(known, &key));
                    keys.push(key);
                }
            }
        }
        Changed { all: false, keys }
    }

    /// Mounts tsover's lib directory into a full request file system that
    /// mounts the stock compiler's: the compiler runs from tsover's overlay
    /// and reads its default libraries there, a directory the client does
    /// not know about (`createFileSystemWithLib` mounts the stock one).
    pub(super) fn mount_libs(&self, request: Option<&mut Value>) {
        let Some(request) = request.filter(|request| request.is_object()) else {
            return;
        };
        if let Some(inner) = request.get_mut("fileSystem") {
            self.mount_libs(Some(inner));
        }
        if request.get("kind").and_then(Value::as_str) != Some("full") {
            return;
        }
        let Some(links) = request.get_mut("symlinks").and_then(Value::as_object_mut) else {
            return;
        };
        let mounts_stock = links.iter().any(|(name, link)| {
            link.get("host").and_then(Value::as_bool) == Some(true)
                && link
                    .get("target")
                    .and_then(Value::as_str)
                    .is_some_and(|target| target == name && self.is_stock_lib_dir(target))
        });
        if mounts_stock && !links.contains_key(&self.lib_dir) {
            links.insert(
                self.lib_dir.clone(),
                json!({ "target": self.lib_dir, "host": true }),
            );
        }
    }

    /// Whether a directory is where the stock compiler keeps its libraries:
    /// next to its executable, or bundled into it.
    fn is_stock_lib_dir(&self, path: &str) -> bool {
        if path == "bundled:///libs" {
            return true;
        }
        let Some(stock) = &self.stock_lib_dir else {
            return false;
        };
        let canonical = |path: &str| {
            fs::canonicalize(path)
                .map(|path| paths::without_verbatim_prefix(&path.to_string_lossy()))
                .unwrap_or_else(|_| path.to_string())
        };
        let state = lock(&self.state);
        Self::key_in(&state, &canonical(path)) == Self::key_in(&state, &canonical(stock))
    }

    /// Applies a request file system to a snapshot's model, and points
    /// references to client snapshots at the plain snapshots behind them.
    pub(super) fn derive_fs(&self, base: &ClientFs, request: Option<&mut Value>) -> ClientFs {
        let Some(request) = request.filter(|request| !request.is_null()) else {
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
                    result.overlay(&source.fs);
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
            result.files.retain(|path, _| !is_within(path, &key));
            result.links.retain(|path, _| !is_within(path, &key));
            result.removed.push(key);
        }
        if let Some(files) = request.get("files").and_then(Value::as_object) {
            for (name, text) in files {
                let key = Self::key_in(state, name);
                result.links.remove(&key);
                result.files.insert(key, text.as_str().map(Arc::from));
            }
        }
        if let Some(links) = request.get("symlinks").and_then(Value::as_object) {
            for (name, link) in links {
                let Some(target) = link.get("target").and_then(Value::as_str) else {
                    continue;
                };
                let key = Self::key_in(state, name);
                result.files.remove(&key);
                result.links.insert(
                    key,
                    Link {
                        target: Self::link_target(state, name, target),
                        host: link.get("host").and_then(Value::as_bool) == Some(true),
                    },
                );
            }
        }
        result
    }

    /// The path key a symbolic link at `name` points to: a relative target
    /// is relative to the link's directory.
    fn link_target(state: &State, name: &str, target: &str) -> String {
        let normalized = target.replace('\\', "/");
        if paths::root_length(&normalized) > 0 {
            return Self::key_in(state, target);
        }
        let link = Self::key_in(state, name);
        let directory = link.rsplit_once('/').map_or("", |(directory, _)| directory);
        Self::key_in(state, &format!("{directory}/{normalized}"))
    }
}

/// The text of a file read from disk, as the compiler decodes it: UTF-16
/// in either byte order after its byte order mark, UTF-8 otherwise, without
/// the mark. `None` for bytes that are not text tsover can rewrite.
fn decode_file(bytes: Vec<u8>) -> Option<String> {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|pair| unit([pair[0], pair[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units))
    };
    match bytes.as_slice() {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => std::str::from_utf8(rest).ok().map(str::to_string),
        _ => String::from_utf8(bytes).ok(),
    }
}

impl ClientFs {
    /// Puts `top` over this file system, the way a snapshot file system
    /// reuses another snapshot's entries over the receiving one.
    fn overlay(&mut self, top: &ClientFs) {
        for removed in &top.removed {
            self.files.retain(|path, _| !is_within(path, removed));
            self.links.retain(|path, _| !is_within(path, removed));
        }
        self.removed.extend(top.removed.iter().cloned());
        for (key, text) in &top.files {
            self.links.remove(key);
            self.files.insert(key.clone(), text.clone());
        }
        for (key, link) in &top.links {
            self.files.remove(key);
            self.links.insert(key.clone(), link.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_decoded_by_their_byte_order_mark() {
        let text = "'use tsover'; π";
        let utf16 = |unit: fn(u16) -> [u8; 2], mark: [u8; 2]| {
            let mut bytes = mark.to_vec();
            bytes.extend(text.encode_utf16().flat_map(unit));
            bytes
        };
        for bytes in [
            text.as_bytes().to_vec(),
            [&[0xef, 0xbb, 0xbf], text.as_bytes()].concat(),
            utf16(u16::to_le_bytes, [0xff, 0xfe]),
            utf16(u16::to_be_bytes, [0xfe, 0xff]),
        ] {
            assert_eq!(decode_file(bytes).as_deref(), Some(text));
        }
        assert_eq!(decode_file(vec![0xc3]), None);
    }
}
