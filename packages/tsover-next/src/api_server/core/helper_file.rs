//! tsover's declarations ([`GLOBALS`]: the helpers the rewritten files call,
//! the `__tsover` namespace, ...) in a file of their own, which only the
//! checked snapshots have. Their file system layer holds it, and every
//! rewritten file references it (`/// <reference path>`), so it is part of
//! exactly the programs tsover rewrites files of. The libraries, and the plain
//! snapshots, are the stock server's, byte for byte.
//!
//! The stock server cannot be given a root file the client does not list,
//! so the reference is what brings the file in: a directive tsover writes
//! into the rewrite in front of the user's text, after a `#!` line, where the
//! compiler reads directives. A project that does not follow references
//! (`noResolve`) lists the file among its roots instead: the checked layer
//! has its config with the roots appended (see [`HelperFile::config_listing`]).
//! Nothing of the file reaches the client: answers lose its name, the handles
//! of its nodes and its diagnostics, and the symbols only it declares (see
//! [`super::helpers`]).

use super::*;
use crate::upstream::GLOBALS;
use std::sync::OnceLock;

/// The name of the file in its directory.
const NAME: &str = "tsover-helpers.d.ts";

/// A binary expression, where the checker answers its unknown signature:
/// what the stock checker answers for an operator expression, whose rewrite
/// is a call. The binary expressions of a rewritten file may not answer it
/// (the value of an assignment the rewrite makes, `x += __tsover.any`,
/// has a signature of its own), so tsover asks here.
const UNKNOWN_SIGNATURE: &str = "declare enum __tsover_unknown_signature { at = 0 | 0 }\n";

/// Where the checked snapshots have tsover's declarations.
pub(super) struct HelperFile {
    /// Its directory.
    dir: String,
    /// Its path, with forward slashes.
    name: String,
    /// The directive that references it, with the line break after it.
    reference: String,
}

impl HelperFile {
    /// The file in `dir`, a directory of tsover's that no program has
    /// files in.
    pub(super) fn new(dir: &str) -> Self {
        let dir = dir.trim_end_matches(['/', '\\']).to_string();
        let name = format!("{dir}/{NAME}");
        Self {
            reference: format!("/// <reference path=\"{name}\" />\n"),
            name,
            dir,
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// The package manifest beside the file, where the compiler's search
    /// for the package the file is in stops: it does not go on into
    /// directories that are not tsover's, whose callbacks would go to the
    /// client (see [`Core::is_own_callback`]).
    pub(super) fn manifest(&self) -> (String, Arc<str>) {
        (format!("{}/package.json", self.dir), Arc::from("{}"))
    }

    /// [`GLOBALS`], then [`UNKNOWN_SIGNATURE`].
    pub(super) fn text() -> Arc<str> {
        static TEXT: OnceLock<Arc<str>> = OnceLock::new();
        TEXT.get_or_init(|| Arc::from(format!("{GLOBALS}\n{UNKNOWN_SIGNATURE}")))
            .clone()
    }

    /// A config's text with its root files set to `roots` and the helper
    /// file: `files` and an empty `include` appended to its root object,
    /// where they replace the config's own (the last of two keys wins), so
    /// that everything else keeps its position. `None` when the text has no
    /// root object.
    pub(super) fn config_listing(&self, text: &str, roots: &[String]) -> Option<String> {
        let (close, needs_comma) = root_object_end(text)?;
        let files: Vec<&str> = roots
            .iter()
            .map(String::as_str)
            .chain([self.name.as_str()])
            .collect();
        let comma = if needs_comma { ", " } else { " " };
        let members = json!({ "files": files }).to_string();
        let members = &members[1..members.len() - 1];
        Some(format!(
            "{}{comma}{members}, \"include\": [] {}",
            &text[..close],
            &text[close..]
        ))
    }

    /// `transformed`, the rewrite of `original`, with the reference to the
    /// file in front of the user's text.
    pub(super) fn referenced_by(&self, original: &str, transformed: Transformed) -> Transformed {
        insert(transformed, directives_start(original), &self.reference)
    }
}

/// Where a file's leading comments start: after a `#!` line, which only the
/// very start of a file may hold.
fn directives_start(text: &str) -> u32 {
    if !text.starts_with("#!") {
        return 0;
    }
    let Some(end) = text.find(['\n', '\r', '\u{2028}', '\u{2029}']) else {
        return text.len() as u32;
    };
    let rest = &text[end..];
    let line_break = if rest.starts_with("\r\n") {
        2
    } else {
        rest.chars().next().map_or(0, char::len_utf8)
    };
    (end + line_break) as u32
}

/// Where the root object of a JSON text with comments ends (the offset of
/// its `}`), and whether a member added there needs a comma in front: not
/// after `{` or after a trailing comma.
fn root_object_end(text: &str) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    // The last byte outside strings and comments that is not white space.
    let mut last = 0u8;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                last = b'"';
            }
            b'/' if bytes.get(at + 1) == Some(&b'/') => {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at = text[at + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| at + 2 + end + 1);
            }
            b'{' | b'[' => {
                if depth == 0 && bytes[at] == b'[' {
                    return None;
                }
                depth += 1;
                last = bytes[at];
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((at, !matches!(last, b'{' | b',')));
                }
                last = bytes[at];
            }
            byte if byte.is_ascii_whitespace() => {}
            byte => last = byte,
        }
        at += 1;
    }
    None
}

/// `transformed` with `text` inserted at the original offset `at`, ahead of
/// any rewrite that starts there. (`crate::bind` inserts its statements the
/// same way.)
fn insert(transformed: Transformed, at: u32, text: &str) -> Transformed {
    let virtual_at = transformed.map.to_virtual_boundary(at);
    let len = text.len() as u32;
    let mut virtual_text = transformed.text;
    virtual_text.insert_str(virtual_at as usize, text);
    let shift = |range: std::ops::Range<u32>| {
        if range.start >= virtual_at {
            range.start + len..range.end + len
        } else {
            range
        }
    };
    let rewrites = transformed
        .rewrites
        .into_iter()
        .map(|rewrite| Rewrite {
            helper: shift(rewrite.helper),
            callee: shift(rewrite.callee),
            read: rewrite.read.map(shift),
            check: rewrite.check.map(shift),
            right_report: rewrite.right_report.map(shift),
            views: rewrite.views.map(|view| view.map(shift)),
            target: rewrite.target.map(|target| crate::mapping::Copied {
                copy: shift(target.copy),
                ..target
            }),
            end: if rewrite.end >= virtual_at {
                rewrite.end + len
            } else {
                rewrite.end
            },
            ..rewrite
        })
        .collect();
    Transformed {
        text: virtual_text,
        map: transformed.map.with_insertion(at, virtual_at, len),
        rewrites,
    }
}

/// Methods whose answer is a list of file names.
const LISTS_FILES: &[&str] = &["getSourceFileNames"];

impl Core {
    /// Whether a file name is the helper file's.
    pub(super) fn is_helper_file(&self, name: &str) -> bool {
        let state = lock(&self.state);
        Self::key_in(&state, name) == Self::key_in(&state, self.helpers.name())
    }

    /// Whether a request names the helper file (`file`, or among `files`),
    /// which is not in the client's programs: the plain snapshot answers it,
    /// as the stock server answers for any file not in the program.
    pub(super) fn names_helper_file(&self, params: &Value) -> bool {
        let files = params.get("files").and_then(Value::as_array);
        let named: Vec<&Value> = params
            .get("file")
            .into_iter()
            .chain(files.into_iter().flatten())
            .filter(|file| self.mentions_helper_file(file))
            .collect();
        if named.is_empty() {
            return false;
        }
        let state = lock(&self.state);
        let helper = Self::key_in(&state, self.helpers.name());
        named
            .into_iter()
            .any(|file| Self::document_key(&state, file).as_ref() == Some(&helper))
    }

    /// Whether a callback of the server's is about tsover's own files: the
    /// helper file and what the compiler looks for beside it, which only
    /// checked programs have. Its answer is then the server's own file
    /// system (`useOS`), as without a callback; the client is not asked.
    /// `raw` is the JSON of the callback's parameters, or of its message.
    pub fn is_own_callback(&self, raw: &[u8]) -> bool {
        // Most callbacks are about other paths, which do not have the
        // directory's name.
        let dir = &self.helpers.dir;
        let marker = dir
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .as_bytes();
        if marker.is_empty() || !raw.windows(marker.len()).any(|window| window == marker) {
            return false;
        }
        let Ok(value) = serde_json::from_slice::<Value>(raw) else {
            return false;
        };
        let params = match value.get("jsonrpc") {
            Some(_) => value.get("params").unwrap_or(&Value::Null),
            None => &value,
        };
        let Some(path) = params.as_str() else {
            return false;
        };
        let state = lock(&self.state);
        let dir = Self::key_in(&state, dir);
        let key = Self::key_in(&state, path);
        key.strip_prefix(&dir)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// The handle a request names the binary expression of
    /// [`UNKNOWN_SIGNATURE`] by in the checked program of `project` in
    /// `snap`.
    pub(super) fn unknown_signature_stand_in(
        &self,
        up: &dyn Upstream,
        snap: &Snap,
        project: Option<&Value>,
    ) -> Result<String, RpcError> {
        let key = project.map(handle_key).unwrap_or_default();
        if let Some(known) = lock(&snap.stand_ins).get(&key) {
            return Ok(known.clone());
        }
        let name = self.helpers.name();
        let mut request = json!({ "snapshot": snap.id, "project": project, "file": name });
        Self::to_checked(snap, &mut request);
        // The errors do not name the file, which the client cannot open.
        let bytes = source_bytes(&up.call("getSourceFile", &request)?)?
            .ok_or_else(|| RpcError::new("tsover: the program has no helper declarations"))?;
        let tree = encoded::decode(&bytes)
            .map_err(|error| RpcError::new(format!("tsover: the helper declarations: {error}")))?;
        let index = tree
            .nodes
            .iter()
            .position(|node| node.kind == encoded::KIND_BINARY_EXPRESSION)
            .ok_or_else(|| {
                RpcError::new("tsover: the helper declarations have no binary expression")
            })?;
        let handle = format!("{index}.#{}", tree.node_id);
        lock(&snap.stand_ins).insert(key, handle.clone());
        Ok(handle)
    }

    /// Drops what an answer to `method` says about the helper file: its name
    /// in a list of files, handles of its nodes, and diagnostics in it.
    pub(super) fn hide_helper_file(&self, method: &str, value: &mut Value) {
        if LISTS_FILES.contains(&method) {
            if let Value::Array(names) = value {
                names.retain(|name| !name.as_str().is_some_and(|name| self.is_helper_file(name)));
            }
            return;
        }
        if !self.mentions_helper_file(value) {
            return;
        }
        let keys = HandleKeys::response(method);
        edit_handles(value, keys, &mut |text| {
            let path = parse_handle(text)?.path?;
            self.is_helper_file(path).then_some(None)
        });
        self.drop_helper_diagnostics(value);
    }

    /// Whether the JSON of an answer may name the helper file: its name
    /// without the directory, which every spelling of its path ends in.
    fn mentions_helper_file(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => text.contains(NAME),
            Value::Array(items) => items.iter().any(|item| self.mentions_helper_file(item)),
            Value::Object(object) => object.values().any(|item| self.mentions_helper_file(item)),
            _ => false,
        }
    }

    /// Diagnostics in the helper file, and what others say about it (their
    /// related information in it), wherever lists of them are. A
    /// declaration of the user's that conflicts with one of the helper file
    /// keeps its diagnostic: the program types the name as the helper file
    /// does, which the user must learn of.
    fn drop_helper_diagnostics(&self, value: &mut Value) {
        let in_helpers = |item: &Value| {
            item.get("fileName")
                .and_then(Value::as_str)
                .is_some_and(|name| self.is_helper_file(name))
        };
        match value {
            Value::Array(items) => {
                items.retain(|item| !in_helpers(item));
                for item in items.iter_mut() {
                    if let Some(related) = item
                        .get_mut("relatedInformation")
                        .and_then(Value::as_array_mut)
                    {
                        related.retain(|item| !in_helpers(item));
                    }
                    self.drop_helper_diagnostics(item);
                }
            }
            Value::Object(object) => object
                .values_mut()
                .for_each(|item| self.drop_helper_diagnostics(item)),
            _ => {}
        }
    }
}

/// Rewrites the handles under handle keys: `edit` answers `None` to leave a
/// handle, `Some(Some(new))` to replace it, and `Some(None)` to drop it (a
/// single handle becomes null, one in a list leaves it).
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

    #[test]
    fn directives_go_after_a_hashbang_line() {
        assert_eq!(directives_start("'use tsover';"), 0);
        assert_eq!(directives_start("#!/usr/bin/env node\nx"), 20);
        assert_eq!(directives_start("#!node\r\nx"), 8);
        assert_eq!(directives_start("#!node\u{2028}x"), 9);
        assert_eq!(directives_start("#!node"), 6);
    }

    #[test]
    fn configs_list_the_roots_where_they_end() {
        let helpers = HelperFile::new("/t");
        let roots = ["/p/a.ts".to_string()];
        let listed = |text: &str| helpers.config_listing(text, &roots);
        let members = r#""files":["/p/a.ts","/t/tsover-helpers.d.ts"], "include": [] "#;
        assert_eq!(listed("{}").unwrap(), format!("{{ {members}}}"));
        assert_eq!(
            listed("{ \"a\": { \"b\": \"}\" } }\n").unwrap(),
            format!("{{ \"a\": {{ \"b\": \"}}\" }} , {members}}}\n")
        );
        // A trailing comma, and braces in comments and escaped quotes.
        assert_eq!(
            listed("{ \"a\": [1], /* } */ }// }").unwrap(),
            format!("{{ \"a\": [1], /* }} */  {members}}}// }}")
        );
        assert_eq!(
            listed("{ \"a\\\"}\": 1 // }\n}").unwrap(),
            format!("{{ \"a\\\"}}\": 1 // }}\n, {members}}}")
        );
        assert_eq!(listed("[]"), None);
        assert_eq!(listed("{ \"a\": 1"), None);
    }

    #[test]
    fn the_reference_shifts_the_rewrite() {
        let text = "#!node\n'use tsover'; const x = 1; const y = x + 2;\n";
        let transformed = transform::transform(text, "a.ts", Mode::Check).unwrap();
        let helpers = HelperFile::new("/t/");
        let referenced = helpers.referenced_by(text, transformed.clone());
        let len = helpers.reference.len() as u32;
        assert_eq!(
            referenced.text,
            format!("#!node\n{}{}", helpers.reference, &transformed.text[7..])
        );
        assert_eq!(
            referenced.rewrites[0].helper.start,
            transformed.rewrites[0].helper.start + len
        );
        let plus = text.find('+').unwrap() as u32;
        assert_eq!(
            referenced.map.to_virtual(plus),
            transformed.map.to_virtual(plus) + len
        );
        assert_eq!(referenced.map.to_original(3), 3);
    }
}
