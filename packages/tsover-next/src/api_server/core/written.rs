//! Names of the helper file that the user writes: `globalThis.__tsover_add`,
//! `__tsover.any`, or `SymbolConstructor` in a program whose library is ES5.
//! The stock checker does not know them; the checked program does, in every
//! file of a project that has the helper file, rewritten or not, since its
//! declarations are global. The plain program has no helper file, so it
//! answers as the stock checker does: a name it types as `any` is `any` (the
//! checked program's), and its diagnostics there (TS2304, TS7017, ...) join
//! the checked program's, also where they decide whether to emit
//! (`noEmitOnError`, see [`Core::emit`]). The symbols are hidden with the
//! other helpers (see [`super::helpers`]).
//!
//! Only the names themselves answer so. What the user derives from them, such
//! as a variable initialized with one, keeps the checked program's type.

use super::helpers::helper_names;
use super::operators::is_word;
use super::*;

/// `TypeFlags.Any`.
const ANY: u64 = 1;

/// Type queries about nodes or positions, with the key of the items they
/// ask about.
const TYPE_QUERIES: &[(&str, &str)] = &[
    ("getTypeAtLocation", "location"),
    ("getTypeAtLocations", "locations"),
    ("getTypeAtPosition", "position"),
    ("getTypesAtPositions", "positions"),
];

/// The helper file's name that a text ends with, if any: the last name of an
/// identifier, a property access or a qualified name.
fn trailing_helper_name(text: &str) -> Option<&str> {
    let start = text.len() - text.bytes().rev().take_while(|byte| is_word(*byte)).count();
    let name = &text[start..];
    helper_names()
        .iter()
        .any(|helper| helper == name)
        .then_some(name)
}

/// The word around a UTF-8 offset of a text.
fn word_at(text: &str, at: usize) -> &str {
    let bytes = text.as_bytes();
    let start = at
        - bytes[..at]
            .iter()
            .rev()
            .take_while(|b| is_word(**b))
            .count();
    let end = at + bytes[at..].iter().take_while(|b| is_word(**b)).count();
    &text[start..end]
}

/// Whether a text has a name of the helper file anywhere.
fn mentions_helper_names(text: &str) -> bool {
    helper_names()
        .iter()
        .any(|name| text.contains(name.as_str()))
}

/// A user's file of a project that has the helper file, whose text has a
/// name of it somewhere.
pub(super) struct WrittenFile {
    name: String,
    key: String,
    text: Arc<str>,
    offsets: Offsets,
}

impl WrittenFile {
    /// Whether the UTF-16 position is on a name of the helper file.
    fn on_helper_name(&self, position: u32) -> bool {
        let at = self.offsets.to_utf8(position) as usize;
        at <= self.text.len() && trailing_helper_name(word_at(&self.text, at)).is_some()
    }

    /// Whether the UTF-16 range is exactly a name of the helper file.
    fn spans_helper_name(&self, pos: u32, end: u32) -> bool {
        let start = self.offsets.to_utf8(pos) as usize;
        let end = self.offsets.to_utf8(end) as usize;
        self.text
            .get(start..end)
            .is_some_and(|text| helper_names().iter().any(|name| name == text))
    }

    /// Whether a node that ends at a UTF-16 offset ends with a name of the
    /// helper file.
    fn ends_with_helper_name(&self, end: u32) -> bool {
        let end = self.offsets.to_utf8(end) as usize;
        self.text
            .get(..end)
            .and_then(trailing_helper_name)
            .is_some()
    }
}

/// The node ends of the checked program's trees of written files it did not
/// rewrite, by tree ID, with the file each tree is of.
type WrittenTrees = HashMap<u64, (Arc<WrittenFile>, Vec<u32>)>;

/// The written files of each project of a snapshot, and the node ends of the
/// trees the checked program has of those it did not rewrite, by tree ID.
#[derive(Default)]
pub(super) struct Written {
    files: HashMap<String, Arc<Vec<Arc<WrittenFile>>>>,
    trees: HashMap<String, Arc<WrittenTrees>>,
}

impl Core {
    /// The answer to a type query whose items include names of the helper
    /// file the user wrote, which the plain program types as `any`: the
    /// checked answer with `any` in their place. `None` when no item is
    /// such a name.
    pub(super) fn written_helper_types(
        &self,
        up: &dyn Upstream,
        snap: &Arc<Snap>,
        method: &str,
        params: &Value,
    ) -> Result<Option<Value>, RpcError> {
        let Some((_, key)) = TYPE_QUERIES.iter().find(|(name, _)| *name == method) else {
            return Ok(None);
        };
        let items = match params.get(*key) {
            Some(Value::Array(items)) => items.clone(),
            Some(item) => vec![item.clone()],
            None => return Ok(None),
        };
        let candidates = items
            .iter()
            .map(|item| self.names_a_helper(up, snap, params, item))
            .collect::<Result<Vec<bool>, RpcError>>()?;
        if !candidates.contains(&true) {
            return Ok(None);
        }
        // What the plain program, which has no helper file, says they are.
        let mut plain = params.clone();
        plain["snapshot"] = json!(snap.plain);
        let stock = json_result(up.call(method, &plain)?);
        let stock: Vec<Value> = match stock {
            Value::Array(types) => types,
            single => vec![single],
        };
        let any: Vec<bool> = candidates
            .iter()
            .zip(&stock)
            .map(|(candidate, stock)| {
                *candidate && stock.get("flags").and_then(Value::as_u64) == Some(ANY)
            })
            .collect();
        if !any.contains(&true) {
            return Ok(None);
        }
        let mut answer =
            json_result(self.execute(up, self.plan_paired(up, snap, method, params.clone())?)?);
        let checked_any = json_result(up.call(
            "getAnyType",
            &json!({
                "snapshot": snap.id,
                "project": params.get("project").map(|project| snap.checked_handle(project)),
            }),
        )?);
        match &mut answer {
            Value::Array(types) => {
                for (slot, any) in types.iter_mut().zip(&any) {
                    if *any {
                        *slot = checked_any.clone();
                    }
                }
            }
            single if any[0] => *single = checked_any,
            _ => {}
        }
        Ok(Some(answer))
    }

    /// Whether an item of a type query (a node handle or a position) may be
    /// a name of the helper file in a file of the user's.
    fn names_a_helper(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        params: &Value,
        item: &Value,
    ) -> Result<bool, RpcError> {
        let Some(project) = params.get("project") else {
            return Ok(false);
        };
        let written = self.written_files(up, snap, project)?;
        if written.is_empty() {
            return Ok(false);
        }
        if let Some(position) = item.as_u64() {
            let key = params
                .get("file")
                .and_then(|file| Self::document_key(&lock(&self.state), file));
            return Ok(written.iter().any(|file| {
                Some(&file.key) == key.as_ref() && file.on_helper_name(position as u32)
            }));
        }
        let Some(handle) = item.as_str().and_then(parse_handle) else {
            return Ok(false);
        };
        // A tree of a rewritten file, which the client has from the plain
        // program, or of another file, which it has from the checked one.
        let paired = {
            let state = lock(&self.state);
            state.trees.get(&handle.file).map(|entry| {
                let user = &entry.user;
                let end = user
                    .tree
                    .nodes
                    .get(handle.index as usize)
                    .map(|node| node.end);
                (user.file.file_name.clone(), end)
            })
        };
        if let Some((name, end)) = paired {
            return Ok(end.is_some_and(|end| {
                written
                    .iter()
                    .any(|file| file.name == name && file.ends_with_helper_name(end))
            }));
        }
        let trees = self.written_trees(up, snap, project, &written)?;
        Ok(trees.get(&handle.file).is_some_and(|(file, ends)| {
            ends.get(handle.index as usize)
                .is_some_and(|end| file.ends_with_helper_name(*end))
        }))
    }

    /// The user's files of `project` that have a name of the helper file,
    /// if the checked program has the helper file (it rewrote a file).
    pub(super) fn written_files(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: &Value,
    ) -> Result<Arc<Vec<Arc<WrittenFile>>>, RpcError> {
        let key = handle_key(project);
        if let Some(known) = lock(&snap.written).files.get(&key) {
            return Ok(known.clone());
        }
        let mut found = Vec::new();
        if let Some(rewritten) = snap.files.get(&key) {
            let names = json_result(up.call(
                "getSourceFileNames",
                &json!({ "snapshot": snap.plain, "project": project }),
            )?);
            for name in names
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !self.is_user_source(name) {
                    continue;
                }
                let file_key = Self::key_in(&lock(&self.state), name);
                let text = match rewritten.get(&file_key) {
                    Some(file) => Some(Arc::from(file.original.as_str())),
                    None => self.text_of(&snap.fs, &snap.host, &file_key, name),
                };
                if let Some(text) = text.filter(|text| mentions_helper_names(text)) {
                    found.push(Arc::new(WrittenFile {
                        name: name.to_string(),
                        key: file_key,
                        offsets: Offsets::new(&text),
                        text,
                    }));
                }
            }
        }
        let found = Arc::new(found);
        lock(&snap.written).files.insert(key, found.clone());
        Ok(found)
    }

    /// The node ends of the checked program's trees of the written files it
    /// did not rewrite, which the client has the same trees of.
    fn written_trees(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: &Value,
        written: &[Arc<WrittenFile>],
    ) -> Result<Arc<WrittenTrees>, RpcError> {
        let key = handle_key(project);
        if let Some(known) = lock(&snap.written).trees.get(&key) {
            return Ok(known.clone());
        }
        let mut trees = HashMap::new();
        for file in written {
            if snap.file(Some(project), &file.key).is_some() {
                continue;
            }
            let payload = up.call(
                "getSourceFile",
                &json!({
                    "snapshot": snap.id,
                    "project": snap.checked_handle(project),
                    "file": file.name,
                }),
            )?;
            let Some(bytes) = source_bytes(&payload)? else {
                continue;
            };
            let tree = encoded::decode(&bytes)
                .map_err(|error| RpcError::new(format!("tsover: {}: {error}", file.name)))?;
            let ends = tree.nodes.iter().map(|node| node.end).collect();
            trees.insert(tree.node_id, (file.clone(), ends));
        }
        let trees = Arc::new(trees);
        lock(&snap.written).trees.insert(key, trees.clone());
        Ok(trees)
    }

    /// The plain program's diagnostics on names of the helper file in the
    /// user's files of `project` (those of `asked`, document identifiers
    /// as `getSemanticDiagnostics` takes them, or all): the stock checker
    /// reports them, and the checked program knows the names.
    pub(super) fn written_helper_diagnostics(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: &Value,
        asked: Option<&Value>,
    ) -> Result<Vec<Value>, RpcError> {
        let asked: Option<Vec<String>> = asked.and_then(Value::as_array).map(|files| {
            let state = lock(&self.state);
            files
                .iter()
                .filter_map(|file| Self::document_key(&state, file))
                .collect()
        });
        let written = self.written_files(up, snap, project)?;
        let files: Vec<&Arc<WrittenFile>> = written
            .iter()
            .filter(|file| asked.as_ref().is_none_or(|asked| asked.contains(&file.key)))
            .collect();
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        let found = json_result(up.call(
            "getSemanticDiagnostics",
            &json!({ "snapshot": snap.plain, "project": project, "files": names }),
        )?);
        let state = lock(&self.state);
        Ok(found
            .as_array()
            .into_iter()
            .flatten()
            .filter(|diagnostic| {
                let key = diagnostic
                    .get("fileName")
                    .and_then(Value::as_str)
                    .map(|name| Self::key_in(&state, name));
                let (Some(pos), Some(end)) = (
                    diagnostic.get("pos").and_then(Value::as_u64),
                    diagnostic.get("end").and_then(Value::as_u64),
                ) else {
                    return false;
                };
                files.iter().any(|file| {
                    Some(&file.key) == key.as_ref()
                        && file.spans_helper_name(pos as u32, end as u32)
                })
            })
            .cloned()
            .collect())
    }

    /// [`Self::written_helper_diagnostics`] of the files an answer of
    /// `getSemanticDiagnostics` covers, added to it where it lacks them.
    pub(super) fn add_written_helper_diagnostics(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
        request: &Value,
        diagnostics: &mut Vec<Value>,
    ) -> Result<(), RpcError> {
        let Some(project) = project else {
            return Ok(());
        };
        for diagnostic in
            self.written_helper_diagnostics(up, snap, project, request.get("files"))?
        {
            if !diagnostics
                .iter()
                .any(|known| same_diagnostic(known, &diagnostic))
            {
                let at = diagnostics
                    .iter()
                    .position(|known| comes_after(known, &diagnostic))
                    .unwrap_or(diagnostics.len());
                diagnostics.insert(at, diagnostic);
            }
        }
        Ok(())
    }
}

/// Whether two diagnostics report the same thing at the same place.
fn same_diagnostic(a: &Value, b: &Value) -> bool {
    ["fileName", "pos", "end", "code"]
        .iter()
        .all(|key| a.get(key) == b.get(key))
}

/// Whether `known` comes after `added` in a list ordered by file and
/// position.
fn comes_after(known: &Value, added: &Value) -> bool {
    let place = |diagnostic: &Value| {
        (
            diagnostic
                .get("fileName")
                .and_then(Value::as_str)
                .map(str::to_string),
            diagnostic.get("pos").and_then(Value::as_u64),
        )
    };
    let (known_file, known_pos) = place(known);
    let (added_file, added_pos) = place(added);
    known_file == added_file && known_pos > added_pos
}
