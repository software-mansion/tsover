//! The libraries as the client sees them: in the stock directory (see
//! [`LibPaths`]), and `lib.es5.d.ts` as the stock file.
//!
//! The overlay's `lib.es5.d.ts` is the stock text with tsover's declarations
//! appended ([`crate::upstream`] builds it). The server reads default
//! libraries from the overlay whatever file system a snapshot has, so every
//! program, plain or checked, holds that one tree. The client gets it cut back
//! to the stock file ([`encoded::stock_tree`]), under the server's identity:
//! the nodes before the appended part keep their indices, the end-of-file
//! token is the stock one, and nothing in the appended part reaches the
//! client, neither a node nor a position.

use super::libs::{HandleFields, LibPaths, Way};
use super::*;
use crate::upstream::GLOBALS;
use encoded::Cut;

/// What the overlay puts between the stock text and [`GLOBALS`].
const SEPARATOR: &str = "\n\n";

/// The library tsover appends to.
const APPENDED_LIB: &str = "lib.es5.d.ts";

/// tsover's `lib.es5.d.ts`, and how it is the stock one.
pub(super) struct LibFile {
    /// Its name in the overlay and in the stock directory.
    overlay_name: String,
    stock_name: String,
    /// The length of the stock text, in UTF-8 bytes and UTF-16 units, and
    /// of the overlay's in UTF-16 units.
    stock_bytes: u32,
    stock_units: u32,
    overlay_units: u32,
}

impl LibFile {
    /// The overlay's library, if it is the stock one with tsover's
    /// declarations appended.
    pub(super) fn read(lib_dir: &str, stock_dir: &str) -> Option<Self> {
        let overlay_name = format!("{lib_dir}/{APPENDED_LIB}");
        let text = fs::read_to_string(&overlay_name).ok()?;
        let stock = text.strip_suffix(GLOBALS)?.strip_suffix(SEPARATOR)?;
        let units = |text: &str| text.encode_utf16().count() as u32;
        Some(Self {
            stock_name: format!("{}/{APPENDED_LIB}", stock_dir.trim_end_matches(['/', '\\'])),
            stock_bytes: stock.len() as u32,
            stock_units: units(stock),
            overlay_units: units(&text),
            overlay_name,
        })
    }

    /// A position in the stock text as a position in the overlay's: past
    /// the stock text's end is past the overlay's, where the server answers
    /// as the stock server does past the end.
    fn to_overlay(&self, position: u64) -> u64 {
        if position >= u64::from(self.stock_units) {
            position + u64::from(self.overlay_units - self.stock_units)
        } else {
            position
        }
    }

    /// A position in the overlay's text as a position in the stock text, if
    /// it is not in the appended part.
    fn to_stock(&self, position: u64) -> Option<u64> {
        let stock = u64::from(self.stock_units);
        let overlay = u64::from(self.overlay_units);
        if position < stock {
            Some(position)
        } else if position >= overlay {
            Some(position - (overlay - stock))
        } else {
            None
        }
    }
}

/// The library state of a [`Core`].
pub(super) struct Libraries {
    /// Between the two library directories.
    pub paths: LibPaths,
    /// `lib.es5.d.ts`, if the overlay has it as tsover builds it.
    file: Option<LibFile>,
}

impl Libraries {
    pub(super) fn new(lib_dir: &str, stock_dir: &str, case_sensitive: bool) -> Option<Self> {
        Some(Self {
            paths: LibPaths::new(lib_dir, stock_dir, case_sensitive)?,
            file: LibFile::read(lib_dir, stock_dir),
        })
    }
}

/// The trees of `lib.es5.d.ts` the client may know, and where they are cut.
#[derive(Default)]
pub(super) struct LibTrees {
    /// The cut of the first tree tsover saw: the server parses the library
    /// alike for every program, so it is every tree's.
    cut: Option<Cut>,
    /// The trees answers named, by node ID, with their cuts.
    known: HashMap<u64, Cut>,
}

impl HandleFields for HandleKeys {
    fn is_handle_key(&self, key: &str) -> bool {
        self.contains(key)
    }

    fn whole(&self) -> bool {
        self.whole
    }
}

/// The methods of file system callbacks whose parameter is a path.
const PATH_CALLBACKS: &[&str] = &[
    "readFile",
    "fileExists",
    "directoryExists",
    "getAccessibleEntries",
    "realpath",
    "stat",
    "removeFile",
];

/// Reads `bytes` as JSON, lets `edit` change it, and writes it again if it
/// did; `bytes` as they are when `quick` says they cannot need it.
fn edited<'a>(
    bytes: &'a [u8],
    quick: bool,
    edit: impl FnOnce(&mut Value) -> bool,
) -> Cow<'a, [u8]> {
    if !quick {
        return Cow::Borrowed(bytes);
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(bytes) else {
        return Cow::Borrowed(bytes);
    };
    if edit(&mut value) {
        Cow::Owned(serde_json::to_vec(&value).expect("JSON values serialize"))
    } else {
        Cow::Borrowed(bytes)
    }
}

/// The method and the params of a JSON-RPC message.
fn method_and_params(message: &mut Value) -> Option<(String, &mut Value)> {
    let method = message.get("method")?.as_str()?.to_string();
    Some((method, message.get_mut("params")?))
}

impl Core {
    fn paths(&self) -> Option<&LibPaths> {
        self.libraries.as_ref().map(|libraries| &libraries.paths)
    }

    fn lib_file(&self) -> Option<&LibFile> {
        self.libraries.as_ref()?.file.as_ref()
    }

    /// Whether a path names the overlay's `lib.es5.d.ts`.
    pub(super) fn is_appended_lib(&self, path: &str) -> bool {
        let Some(lib) = self.lib_file() else {
            return false;
        };
        let state = lock(&self.state);
        Self::key_in(&state, path) == Self::key_in(&state, &lib.overlay_name)
    }

    /// Whether a node handle of an answer names a node of the part of the
    /// overlay's `lib.es5.d.ts` tsover appended: a declaration of a helper.
    pub(super) fn is_appended_node(&self, handle: &str) -> bool {
        let Some(handle) = parse_handle(handle) else {
            return false;
        };
        handle.path.is_some_and(|path| self.is_appended_lib(path))
            && self
                .lib_cut(handle.file)
                .is_some_and(|cut| cut.to_stock(handle.index).is_none())
    }

    /// Whether raw JSON may name a tree of `lib.es5.d.ts` in a request's
    /// node handle (`index.#id`).
    fn may_name_lib_tree(&self, json: &[u8]) -> bool {
        let state = lock(&self.state);
        state.lib_trees.known.keys().any(|id| {
            let needle = format!(".#{id}\"");
            json.windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
    }

    // --- Messages ---------------------------------------------------------------

    /// Whether a request may need [`Self::map_request`].
    fn request_may_change(&self, json: &[u8]) -> bool {
        self.paths()
            .is_some_and(|paths| paths.may_mention(json, Way::ToServer))
            || self.may_name_lib_tree(json)
    }

    /// Whether an answer, or a callback of the server's, may need mapping.
    fn answer_may_change(&self, json: &[u8]) -> bool {
        self.paths()
            .is_some_and(|paths| paths.may_mention(json, Way::ToClient))
    }

    /// The params of a request of the client's (sent as `method`) as the
    /// server sees them: library paths in the overlay, and `lib.es5.d.ts`
    /// nodes and positions in its tree.
    pub fn server_view<'a>(&self, method: &str, params: &'a [u8]) -> Cow<'a, [u8]> {
        edited(params, self.request_may_change(params), |params| {
            self.map_request(method, params)
        })
    }

    /// A whole JSON-RPC request of the client's, as [`Self::server_view`].
    pub fn server_frame<'a>(&self, body: &'a [u8]) -> Cow<'a, [u8]> {
        edited(body, self.request_may_change(body), |message| {
            method_and_params(message)
                .is_some_and(|(method, params)| self.map_request(&method, params))
        })
    }

    /// A result of the server's for `method` as the client sees it: library
    /// paths in the stock directory, and nothing in the part of
    /// `lib.es5.d.ts` the stock file does not have.
    pub fn client_view<'a>(&self, method: &str, result: &'a [u8]) -> Cow<'a, [u8]> {
        edited(result, self.answer_may_change(result), |result| {
            self.map_answer(method, result)
        })
    }

    /// A whole JSON-RPC answer of the server's to `method`, as
    /// [`Self::client_view`].
    pub fn client_frame<'a>(&self, method: &str, body: &'a [u8]) -> Cow<'a, [u8]> {
        edited(body, self.answer_may_change(body), |message| {
            message
                .get_mut("result")
                .is_some_and(|result| self.map_answer(method, result))
        })
    }

    fn map_request(&self, method: &str, params: &mut Value) -> bool {
        let mut changed = false;
        self.each_request(method, params, &mut |method, params| {
            changed |= self.request_to_server(method, params);
        });
        changed
    }

    fn map_answer(&self, method: &str, result: &mut Value) -> bool {
        let mut changed = false;
        self.each_answer(method, result, &mut |method, result| {
            changed |= self.answer_to_client(method, result);
        });
        changed
    }

    fn request_to_server(&self, method: &str, params: &mut Value) -> bool {
        let mut changed = false;
        if let Some(paths) = self.paths() {
            let snapshot = snapshot_id(params.get("snapshot"));
            let keep = |path: &str| self.program_has(snapshot, path);
            changed |=
                paths.map_message(method, params, Way::ToServer, &HandleKeys::REQUEST, &keep);
        }
        changed |= self.positions_to_overlay(params);
        let known = lock(&self.state).lib_trees.known.clone();
        if !known.is_empty() {
            edit_handles(params, HandleKeys::REQUEST, &mut |text| {
                let handle = parse_handle(text)?;
                let cut = known.get(&handle.file)?;
                let index = cut.to_overlay(handle.index);
                changed |= index != handle.index;
                Some(Some(format!("{index}.#{}", handle.file)))
            });
        }
        changed
    }

    /// Whether the program of a snapshot has a file under this name in the
    /// stock library directory (a library listed as a root), which the
    /// server reads from there.
    fn program_has(&self, snapshot: Option<u64>, path: &str) -> bool {
        let state = lock(&self.state);
        let Some(snap) = snapshot.and_then(|id| state.snapshots.get(&id)) else {
            return false;
        };
        !snap.stock_named.is_empty() && snap.stock_named.contains(&Self::key_in(&state, path))
    }

    /// Positions in the stock `lib.es5.d.ts` past its end, as positions past
    /// the end of the overlay's.
    fn positions_to_overlay(&self, params: &mut Value) -> bool {
        let Some(lib) = self.lib_file() else {
            return false;
        };
        let in_lib = params
            .get("file")
            .and_then(Value::as_str)
            .is_some_and(|name| self.is_appended_lib(name));
        if !in_lib {
            return false;
        }
        let mut changed = false;
        let mut shift = |position: &mut Value| {
            if let Some(value) = position.as_u64() {
                let mapped = lib.to_overlay(value);
                changed |= mapped != value;
                *position = json!(mapped);
            }
        };
        if let Some(position) = params.get_mut("position") {
            shift(position);
        }
        if let Some(positions) = params.get_mut("positions").and_then(Value::as_array_mut) {
            positions.iter_mut().for_each(&mut shift);
        }
        changed
    }

    /// The answer to `method` as the client sees it, in place.
    fn answer_to_client(&self, method: &str, result: &mut Value) -> bool {
        let keys = HandleKeys::response(method);
        let mut changed = self.cut_appended(result, keys);
        if let Some(paths) = self.paths() {
            changed |= paths.map_message(method, result, Way::ToClient, &keys, &|_| false);
        }
        changed
    }

    /// Drops what an answer says about the appended part of `lib.es5.d.ts`:
    /// handles of its nodes and diagnostics in its text. Its end-of-file
    /// token becomes the stock tree's.
    fn cut_appended(&self, value: &mut Value, keys: HandleKeys) -> bool {
        let Some(lib) = self.lib_file() else {
            return false;
        };
        let mut changed = false;
        edit_handles(value, keys, &mut |text| {
            let handle = parse_handle(text)?;
            let path = handle.path?;
            if !self.is_appended_lib(path) {
                return None;
            }
            let cut = self.lib_cut(handle.file)?;
            let index = cut.to_stock(handle.index);
            changed |= index != Some(handle.index);
            Some(index.map(|index| {
                format!(
                    "{index}.{}.#{}.{path}",
                    handle.kind.unwrap_or_default(),
                    handle.file
                )
            }))
        });
        changed | self.cut_positions(lib, value)
    }

    /// The cut of a tree of `lib.es5.d.ts` an answer names, which requests
    /// about it may name from now on.
    fn lib_cut(&self, id: u64) -> Option<Cut> {
        let mut state = lock(&self.state);
        let trees = &mut state.lib_trees;
        if let Some(cut) = trees.known.get(&id) {
            return Some(*cut);
        }
        let cut = trees.cut?;
        trees.known.insert(id, cut);
        Some(cut)
    }

    /// Diagnostics in `lib.es5.d.ts`: those in the appended part go,
    /// positions past it move back.
    fn cut_positions(&self, lib: &LibFile, value: &mut Value) -> bool {
        let mut changed = false;
        match value {
            Value::Array(items) => items.retain_mut(|item| {
                let in_lib = item
                    .get("fileName")
                    .and_then(Value::as_str)
                    .is_some_and(|name| self.is_appended_lib(name));
                if !in_lib {
                    changed |= self.cut_positions(lib, item);
                    return true;
                }
                let mut keep = true;
                for key in ["pos", "end"] {
                    let Some(position) = item.get(key).and_then(Value::as_u64) else {
                        continue;
                    };
                    let mapped = lib.to_stock(position);
                    changed |= mapped != Some(position);
                    match mapped {
                        Some(mapped) => item[key] = json!(mapped),
                        None => keep = false,
                    }
                }
                keep
            }),
            Value::Object(object) => {
                for item in object.values_mut() {
                    changed |= self.cut_positions(lib, item);
                }
            }
            _ => {}
        }
        changed
    }

    /// Calls `map` with every request of a message: itself, or those of a
    /// batch.
    fn each_request(
        &self,
        method: &str,
        params: &mut Value,
        map: &mut dyn FnMut(&str, &mut Value),
    ) {
        if method != "batchRequests" {
            return map(method, params);
        }
        let requests = params.get_mut("requests").and_then(Value::as_array_mut);
        for request in requests.into_iter().flatten() {
            if let Some((method, params)) = method_and_params(request) {
                map(&method, params);
            }
        }
    }

    /// Calls `map` with every answer of a message: itself, or those of a
    /// batch.
    fn each_answer(&self, method: &str, result: &mut Value, map: &mut dyn FnMut(&str, &mut Value)) {
        if method != "batchRequests" {
            return map(method, result);
        }
        let responses = result.get_mut("responses").and_then(Value::as_array_mut);
        for response in responses.into_iter().flatten() {
            let method = response
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if let Some(result) = response.get_mut("result") {
                map(&method, result);
            }
        }
    }

    // --- Callbacks --------------------------------------------------------------

    /// The params of a file system callback of the server's as the client
    /// sees them: the library it reads in the stock directory.
    pub fn callback_view<'a>(&self, method: &str, params: &'a [u8]) -> Cow<'a, [u8]> {
        edited(params, self.answer_may_change(params), |params| {
            self.map_callback(method, params)
        })
    }

    /// A whole JSON-RPC callback of the server's, as [`Self::callback_view`].
    pub fn callback_frame<'a>(&self, body: &'a [u8]) -> Cow<'a, [u8]> {
        edited(body, self.answer_may_change(body), |message| {
            method_and_params(message)
                .is_some_and(|(method, params)| self.map_callback(&method, params))
        })
    }

    fn map_callback(&self, method: &str, params: &mut Value) -> bool {
        let Some(paths) = self.paths() else {
            return false;
        };
        let target = match method {
            _ if PATH_CALLBACKS.contains(&method) => Some(params),
            "writeFile" => params.get_mut("path"),
            _ => None,
        };
        let Some(target) = target else {
            return false;
        };
        match target
            .as_str()
            .and_then(|path| paths.map(path, Way::ToClient))
        {
            Some(mapped) => {
                *target = Value::String(mapped);
                true
            }
            None => false,
        }
    }

    /// The client's answer (`{ kind, value }`) to a callback of the
    /// server's with `params` as the server sent them, as the server needs
    /// it: what the client read for the stock `lib.es5.d.ts` with tsover's
    /// declarations, as the overlay has them, and a real path in the stock
    /// directory as the overlay's.
    pub fn callback_answer(&self, method: &str, params: &Value, answer: &mut Value) -> bool {
        let (Some(paths), Some(path)) = (self.paths(), params.as_str()) else {
            return false;
        };
        if answer.get("kind").and_then(Value::as_str) != Some("value") {
            return false;
        }
        let Some(Value::String(text)) = answer.get_mut("value") else {
            return false;
        };
        match method {
            "readFile" if self.is_appended_lib(path) => {
                text.push_str(SEPARATOR);
                text.push_str(GLOBALS);
                true
            }
            "realpath" if paths.contains(path, Way::ToClient) => {
                match paths.map(text, Way::ToServer) {
                    Some(mapped) => {
                        *text = mapped;
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    // --- The tree -----------------------------------------------------------------

    /// Whether a request (as the server sees it) asks for the tree of
    /// `lib.es5.d.ts`.
    pub(super) fn asks_for_lib_tree(&self, method: &str, params: &Value) -> bool {
        let named = match method {
            "getSourceFile" => params.get("file").and_then(Value::as_str),
            "getCachedSourceFile" => params.pointer("/file/fileName").and_then(Value::as_str),
            _ => None,
        };
        named.is_some_and(|name| self.is_appended_lib(name))
    }

    /// The tree of `lib.es5.d.ts`, as the stock file.
    pub(super) fn lib_tree(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: &Value,
    ) -> Result<Payload, RpcError> {
        let payload = up.call(method, params)?;
        let Some(bytes) = source_bytes(&payload)? else {
            return Ok(payload);
        };
        Ok(Payload::Binary(self.cut_lib_tree(&bytes)?))
    }

    /// An encoded overlay `lib.es5.d.ts` as the stock one; remembers where
    /// it is cut.
    fn cut_lib_tree(&self, bytes: &[u8]) -> Result<Vec<u8>, RpcError> {
        let refuse = |error: &str| {
            RpcError::new(format!(
                "tsover: cannot present the stock lib.es5.d.ts: {error}"
            ))
        };
        let lib = self.lib_file().ok_or_else(|| refuse("no library"))?;
        let path = Self::key_in(&lock(&self.state), &lib.stock_name);
        let (tree, cut) = encoded::stock_tree(
            bytes,
            lib.stock_bytes,
            lib.stock_units,
            &lib.stock_name,
            &path,
        )
        .map_err(|error| refuse(&error))?;
        let id = encoded::node_id(bytes).ok_or_else(|| refuse("no node ID"))?;
        let mut state = lock(&self.state);
        state.lib_trees.cut.get_or_insert(cut);
        state.lib_trees.known.insert(id, cut);
        Ok(tree)
    }

    /// Learns where trees of `lib.es5.d.ts` are cut, from the tree the
    /// program of `project` (with the files `names`) holds, unless tsover
    /// knows already. Answers may name nodes of the library before the
    /// client asks for its tree, and are mapped on the way out, where the
    /// server cannot be asked.
    pub(super) fn learn_lib_cut(
        &self,
        up: &dyn Upstream,
        snapshot: u64,
        project: &Value,
        names: &[&str],
    ) -> Result<(), RpcError> {
        let Some(lib) = self.lib_file() else {
            return Ok(());
        };
        if lock(&self.state).lib_trees.cut.is_some()
            || !names.iter().any(|name| self.is_appended_lib(name))
        {
            return Ok(());
        }
        let payload = up.call(
            "getSourceFile",
            &json!({ "snapshot": snapshot, "project": project, "file": lib.overlay_name }),
        )?;
        if let Some(bytes) = source_bytes(&payload)? {
            self.cut_lib_tree(&bytes)?;
        }
        Ok(())
    }

    /// Whether a file name is in the stock library directory.
    pub(super) fn is_stock_lib(&self, name: &str) -> bool {
        self.paths()
            .is_some_and(|paths| paths.contains(name, Way::ToServer))
    }
}

/// Rewrites the handles under handle keys: `edit` answers `None` to leave a
/// handle, `Some(Some(new))` to replace it, and `Some(None)` to drop it (a
/// single handle becomes null).
fn edit_handles(
    value: &mut Value,
    keys: HandleKeys,
    edit: &mut impl FnMut(&str) -> Option<Option<String>>,
) {
    fn handles(value: &mut Value, edit: &mut impl FnMut(&str) -> Option<Option<String>>) {
        match value {
            Value::String(text) => match edit(text) {
                Some(Some(mapped)) => *text = mapped,
                Some(None) => *value = Value::Null,
                None => {}
            },
            Value::Array(items) => items.retain_mut(|item| {
                let Value::String(text) = item else {
                    return true;
                };
                match edit(text) {
                    Some(Some(mapped)) => {
                        *text = mapped;
                        true
                    }
                    Some(None) => false,
                    None => true,
                }
            }),
            _ => {}
        }
    }
    fn walk(
        value: &mut Value,
        keys: HandleKeys,
        edit: &mut impl FnMut(&str) -> Option<Option<String>>,
    ) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, keys, edit)),
            Value::Object(object) => {
                for (key, item) in object.iter_mut() {
                    if keys.contains(key) {
                        handles(item, edit);
                    }
                    walk(item, keys, edit);
                }
            }
            _ => {}
        }
    }
    if keys.whole {
        handles(value, edit);
    }
    walk(value, keys, edit);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> LibFile {
        LibFile {
            overlay_name: "/o/lib.es5.d.ts".into(),
            stock_name: "/s/lib.es5.d.ts".into(),
            stock_bytes: 100,
            stock_units: 100,
            overlay_units: 150,
        }
    }

    #[test]
    fn positions_past_the_stock_text_are_past_the_overlay_text() {
        let lib = lib();
        assert_eq!(lib.to_overlay(99), 99);
        assert_eq!(lib.to_overlay(100), 150);
        assert_eq!(lib.to_overlay(120), 170);
        assert_eq!(lib.to_stock(99), Some(99));
        assert_eq!(lib.to_stock(100), None);
        assert_eq!(lib.to_stock(149), None);
        assert_eq!(lib.to_stock(150), Some(100));
    }
}
