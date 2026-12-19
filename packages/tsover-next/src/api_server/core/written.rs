//! Names of the helper file that the user writes: `globalThis.__tsover_add`,
//! `__tsover.any`, or `SymbolConstructor` in a program whose library is ES5.
//! The stock checker does not know them; the checked program does. The plain
//! program has no helper file, so it answers as the stock checker does: a
//! name it types as `any` is `any` (the checked program's), and its
//! diagnostics there (TS2304, TS7017, ...) join the checked program's. The
//! symbols are hidden with the other helpers (see [`super::helpers`]).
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

impl PairedFile {
    /// Whether the user's text has a name of the helper file anywhere.
    fn mentions_helper_names(&self) -> bool {
        helper_names()
            .iter()
            .any(|name| self.original.contains(name.as_str()))
    }

    /// Whether the UTF-16 position is on a name of the helper file.
    fn on_helper_name(&self, position: u32) -> bool {
        let at = self.original_offsets.to_utf8(position) as usize;
        at <= self.original.len() && trailing_helper_name(word_at(&self.original, at)).is_some()
    }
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
        let candidates: Vec<bool> = items
            .iter()
            .map(|item| self.names_a_helper(snap, params, item))
            .collect();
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
    /// a name of the helper file in a rewritten file.
    fn names_a_helper(&self, snap: &Snap, params: &Value, item: &Value) -> bool {
        if let Some(position) = item.as_u64() {
            let project = params.get("project");
            return self
                .paired_file(snap, project, params.get("file"))
                .is_some_and(|file| file.on_helper_name(position as u32));
        }
        let Some(handle) = item.as_str().and_then(parse_handle) else {
            return false;
        };
        let state = lock(&self.state);
        let Some(entry) = state.trees.get(&handle.file) else {
            return false;
        };
        let user = &entry.user;
        let Some(node) = user.tree.nodes.get(handle.index as usize) else {
            return false;
        };
        let file = &user.file;
        let end = file.original_offsets.to_utf8(node.end) as usize;
        file.mentions_helper_names()
            && file
                .original
                .get(..end)
                .and_then(trailing_helper_name)
                .is_some()
    }

    /// The plain program's diagnostics on names of the helper file in the
    /// rewritten files an answer of `getSemanticDiagnostics` covers (`file`,
    /// or all of the project's), added to the answer: the stock checker
    /// reports them, and the checked program knows the names.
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
        let Some(files) = snap.files.get(&handle_key(project)) else {
            return Ok(());
        };
        let asked = request
            .get("file")
            .and_then(|file| Self::document_key(&lock(&self.state), file));
        let mut files: Vec<&Arc<PairedFile>> = files
            .iter()
            .filter(|(key, _)| asked.as_ref().is_none_or(|asked| asked == *key))
            .map(|(_, file)| file)
            .filter(|file| file.mentions_helper_names())
            .collect();
        files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        for file in files {
            let found = json_result(up.call(
                "getSemanticDiagnostics",
                &json!({ "snapshot": snap.plain, "project": project, "file": file.file_name }),
            )?);
            for diagnostic in found.as_array().into_iter().flatten() {
                if Self::is_on_helper_name(file, diagnostic)
                    && !diagnostics
                        .iter()
                        .any(|known| same_diagnostic(known, diagnostic))
                {
                    let at = diagnostics
                        .iter()
                        .position(|known| comes_after(known, diagnostic))
                        .unwrap_or(diagnostics.len());
                    diagnostics.insert(at, diagnostic.clone());
                }
            }
        }
        Ok(())
    }

    /// Whether a diagnostic of the plain program spans exactly a name of the
    /// helper file in the user's text.
    fn is_on_helper_name(file: &PairedFile, diagnostic: &Value) -> bool {
        let (Some(pos), Some(end)) = (
            diagnostic.get("pos").and_then(Value::as_u64),
            diagnostic.get("end").and_then(Value::as_u64),
        ) else {
            return false;
        };
        let start = file.original_offsets.to_utf8(pos as u32) as usize;
        let end = file.original_offsets.to_utf8(end as u32) as usize;
        file.original
            .get(start..end)
            .is_some_and(|text| helper_names().iter().any(|name| name == text))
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
