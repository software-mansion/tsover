//! The compiler tsover runs reads its libraries from tsover's overlay (a copy
//! of the stock library directory with the helpers added to `lib.es5.d.ts`),
//! so the file names it reports for them point there. Clients see the stock
//! directory instead, as with the stock server.
//!
//! Only the protocol's path fields are mapped: the fields [`PATH_KEYS`] names
//! in messages about programs, the paths in node handles, and the paths of
//! file system callbacks. Everything else, such as source text, emitted text,
//! names and messages, is the user's and stays as it is, even where it
//! spells a library's path.

use serde_json::{Map, Value};

use super::paths;

/// Which way a message travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// From the client to the server: stock paths become the overlay's.
    ToServer,
    /// From the server to the client: overlay paths become stock ones.
    ToClient,
}

/// Keys under which the protocol carries paths: one path, a list of them,
/// or document identifiers (a path or `{ uri }`). Under `files`, an object
/// is a file system layer, whose keys are paths and whose values are texts.
const PATH_KEYS: &[&str] = &[
    "file",
    "files",
    "fileName",
    "fileNames",
    "sourceFileName",
    "path",
    "resolvedFileName",
    "originalPath",
    "containingFile",
    "containingDirectory",
    "configFileName",
    "emittedFiles",
    "rootFiles",
    "openProjects",
    "closeProjects",
    "openFiles",
    "closeFiles",
    "changed",
    "created",
    "deleted",
    "changedFiles",
    "deletedFiles",
    "filesDeleted",
    "prepareAutoImports",
    "sourceFile",
    "removedPaths",
];

/// Methods whose messages name no file of a program: names the client
/// chooses itself (`createSourceFile`), files it asks to read as they are,
/// and configuration. Their paths mean what the client wrote.
const UNMAPPED: &[&str] = &[
    "createSourceFile",
    "createSourceFileFromFile",
    "transpileModule",
    "transpileModuleFromFile",
    "transpileDeclaration",
    "transpileDeclarationFromFile",
    "parseCommandLine",
    "readConfigFile",
    "parseConfigFileTextToJson",
    "parseJsonConfigFileContent",
    "parseConfigFile",
    "getEffectiveTypeRoots",
    "getTsBuildInfoEmitOutputFilePath",
    "printNode",
];

/// Methods whose whole result is a list of paths.
const PATH_RESULTS: &[&str] = &["getSourceFileNames"];

/// The overlay and stock library directories, and how to tell their paths.
pub struct LibPaths {
    /// With forward slashes and without a trailing one.
    overlay: String,
    stock: String,
    case_sensitive: bool,
}

/// Where node handles are in a message, as [`super::HandleKeys`] says.
pub trait HandleFields {
    fn is_handle_key(&self, key: &str) -> bool;
    /// The message itself is a handle or a list of them.
    fn whole(&self) -> bool;
}

impl LibPaths {
    /// The mapping between the overlay and the stock library directory, or
    /// `None` when they are the same.
    pub fn new(overlay: &str, stock: &str, case_sensitive: bool) -> Option<Self> {
        let clean = |dir: &str| dir.replace('\\', "/").trim_end_matches('/').to_string();
        let (overlay, stock) = (clean(overlay), clean(stock));
        if overlay.is_empty() || stock.is_empty() || overlay == stock {
            return None;
        }
        Some(Self {
            overlay,
            stock,
            case_sensitive,
        })
    }

    /// The directory `way` maps from, and the one it maps to.
    fn dirs(&self, way: Way) -> (&str, &str) {
        match way {
            Way::ToServer => (&self.stock, &self.overlay),
            Way::ToClient => (&self.overlay, &self.stock),
        }
    }

    /// The overlay's name for a file in the stock directory, or the other
    /// way round; `None` for a path in neither.
    pub fn map(&self, path: &str, way: Way) -> Option<String> {
        let (from, to) = self.dirs(way);
        let (matched, rest) = self.strip(path, from)?;
        // A path key, folded to lower case, keeps its folding.
        let folded = paths::fold_case(from);
        let to = if folded != from && matched == folded {
            paths::fold_case(to)
        } else {
            to.to_string()
        };
        Some(format!("{to}{}", rest.replace('\\', "/")))
    }

    /// Whether a path is in the directory `way` maps from.
    pub fn contains(&self, path: &str, way: Way) -> bool {
        self.strip(path, self.dirs(way).0).is_some()
    }

    /// Splits `path` into the spelling of `dir` it starts with and the rest
    /// (empty, or starting with a separator). Separators match either way,
    /// drive letters in any case, and the rest in any case where file names
    /// have none.
    fn strip<'a>(&self, path: &'a str, dir: &str) -> Option<(&'a str, &'a str)> {
        let mut in_path = path.char_indices();
        let mut position = 0;
        for (index, expected) in dir.chars().enumerate() {
            let (at, found) = in_path.next()?;
            position = at + found.len_utf8();
            let separator = |c: char| c == '/' || c == '\\';
            let drive = index == 0 && dir.as_bytes().get(1) == Some(&b':');
            let same = found == expected
                || (separator(found) && separator(expected))
                || ((drive || !self.case_sensitive)
                    && paths::fold_case(found.encode_utf8(&mut [0; 4]))
                        == paths::fold_case(expected.encode_utf8(&mut [0; 4])));
            if !same {
                return None;
            }
        }
        let rest = &path[position..];
        (rest.is_empty() || rest.starts_with(['/', '\\'])).then(|| (&path[..position], rest))
    }

    /// A node handle (`index.kind.#file.path`) with its path mapped.
    pub fn map_handle(&self, handle: &str, way: Way) -> Option<String> {
        let hash = handle.find(".#")?;
        let dot = handle[hash + 2..].find('.')? + hash + 2;
        let mapped = self.map(&handle[dot + 1..], way)?;
        Some(format!("{}{mapped}", &handle[..=dot]))
    }

    /// Whether raw JSON might name a path in the directory `way` maps from,
    /// so that messages that do not are passed on without being parsed. The
    /// test is the directory's last component, in any case.
    pub fn may_mention(&self, json: &[u8], way: Way) -> bool {
        let from = self.dirs(way).0;
        let last = from.rsplit('/').next().unwrap_or(from).as_bytes();
        !last.is_empty()
            && json
                .windows(last.len())
                .any(|window| window.eq_ignore_ascii_case(last))
    }

    /// Maps the path fields of a message of `method` (its params or its
    /// result). A path in the stock directory that `keep` says a program has
    /// under that name (a library listed as a root) stays. Returns whether
    /// anything changed.
    pub fn map_message(
        &self,
        method: &str,
        message: &mut Value,
        way: Way,
        handles: &dyn HandleFields,
        keep: &dyn Fn(&str) -> bool,
    ) -> bool {
        if UNMAPPED.contains(&method) {
            return false;
        }
        let mapper = Mapper {
            paths: self,
            way,
            keep,
        };
        let mut changed = false;
        if PATH_RESULTS.contains(&method) {
            changed |= mapper.paths(message);
        }
        if handles.whole() {
            changed |= mapper.handles(message);
        }
        changed | mapper.walk(message, handles)
    }
}

struct Mapper<'a> {
    paths: &'a LibPaths,
    way: Way,
    keep: &'a dyn Fn(&str) -> bool,
}

impl Mapper<'_> {
    fn path(&self, text: &mut String) -> bool {
        if self.way == Way::ToServer && (self.keep)(text) {
            return false;
        }
        match self.paths.map(text, self.way) {
            Some(mapped) => {
                *text = mapped;
                true
            }
            None => false,
        }
    }

    /// A value under a path key.
    fn paths(&self, value: &mut Value) -> bool {
        match value {
            Value::String(text) => self.path(text),
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| self.paths(item) | changed),
            Value::Object(object) => match object.get("uri").and_then(Value::as_str) {
                Some(uri) => self.uri(uri).is_some_and(|path| {
                    *value = Value::String(path);
                    true
                }),
                // A file system layer: paths to texts.
                None => self.keys(object),
            },
            _ => false,
        }
    }

    /// A document URI of a file in the directory mapped from, as the path
    /// the server knows the file by.
    fn uri(&self, uri: &str) -> Option<String> {
        let path = paths::file_uri_path(uri)?;
        if self.way == Way::ToServer && (self.keep)(&path) {
            return None;
        }
        self.paths.map(&path, self.way)
    }

    /// The keys of an object that maps paths to something else.
    fn keys(&self, object: &mut Map<String, Value>) -> bool {
        let renamed: Vec<(String, String)> = object
            .keys()
            .filter_map(|key| {
                let mut mapped = key.clone();
                self.path(&mut mapped).then(|| (key.clone(), mapped))
            })
            .collect();
        for (from, to) in &renamed {
            if let Some(value) = object.remove(from) {
                object.insert(to.clone(), value);
            }
        }
        !renamed.is_empty()
    }

    fn handles(&self, value: &mut Value) -> bool {
        let map = |text: &mut String| match self.paths.map_handle(text, self.way) {
            Some(mapped) => {
                *text = mapped;
                true
            }
            None => false,
        };
        match value {
            Value::String(text) => map(text),
            Value::Array(items) => items.iter_mut().fold(false, |changed, item| match item {
                Value::String(text) => map(text) | changed,
                _ => changed,
            }),
            _ => false,
        }
    }

    fn walk(&self, value: &mut Value, handles: &dyn HandleFields) -> bool {
        match value {
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| self.walk(item, handles) | changed),
            Value::Object(object) => {
                let mut changed = false;
                for (key, item) in object.iter_mut() {
                    if PATH_KEYS.contains(&key.as_str()) {
                        changed |= self.paths(item);
                    } else if key == "symlinks" {
                        changed |= self.symlinks(item);
                    } else if handles.is_handle_key(key) {
                        changed |= self.handles(item);
                    }
                    if item.is_object() || item.is_array() {
                        changed |= self.walk(item, handles);
                    }
                }
                changed
            }
            _ => false,
        }
    }

    /// The symbolic links of a file system request: their paths and targets.
    fn symlinks(&self, value: &mut Value) -> bool {
        let Value::Object(links) = value else {
            return false;
        };
        let mut changed = self.keys(links);
        for link in links.values_mut() {
            if let Some(target) = link.get_mut("target") {
                changed |= self.paths(target);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Keys(&'static [&'static str], bool);

    impl HandleFields for Keys {
        fn is_handle_key(&self, key: &str) -> bool {
            self.0.contains(&key)
        }
        fn whole(&self) -> bool {
            self.1
        }
    }

    const NONE: Keys = Keys(&[], false);

    fn mapped(paths: &LibPaths, method: &str, mut message: Value, way: Way) -> Value {
        paths.map_message(
            method,
            &mut message,
            way,
            &Keys(&["declarations"], false),
            &|_| false,
        );
        message
    }

    #[test]
    fn only_path_fields_are_mapped() {
        let paths = LibPaths::new("/Cache/tsover/k", "/Stock/lib", false).unwrap();
        let answer = json!({
            "fileName": "/Cache/tsover/k/lib.es5.d.ts",
            "path": "/cache/tsover/k/lib.es5.d.ts",
            "declarations": ["1.2.#3./cache/tsover/k/lib.d.ts"],
            "text": "/Cache/tsover/k/lib.es5.d.ts",
            "name": "/Cache/tsover/k/lib.es5.d.ts",
        });
        assert_eq!(
            mapped(&paths, "getSymbolAtPosition", answer, Way::ToClient),
            json!({
                "fileName": "/Stock/lib/lib.es5.d.ts",
                "path": "/stock/lib/lib.es5.d.ts",
                "declarations": ["1.2.#3./stock/lib/lib.d.ts"],
                "text": "/Cache/tsover/k/lib.es5.d.ts",
                "name": "/Cache/tsover/k/lib.es5.d.ts",
            })
        );
        // A layer's texts are the user's, even when they spell a library's path.
        let request = json!({ "fileSystem": { "kind": "layer", "files": {
            "/w/a.ts": "export const p = \"/Stock/lib/lib.es5.d.ts\";",
            "/Stock/lib/lib.dom.d.ts": "x",
        } } });
        assert_eq!(
            mapped(&paths, "createSnapshot", request, Way::ToServer),
            json!({ "fileSystem": { "kind": "layer", "files": {
                "/w/a.ts": "export const p = \"/Stock/lib/lib.es5.d.ts\";",
                "/Cache/tsover/k/lib.dom.d.ts": "x",
            } } })
        );
        // Longer names and other directories stay.
        for name in ["/Cache/tsover/kk/a.ts", "/w/Cache/tsover/k/a.ts"] {
            assert_eq!(paths.map(name, Way::ToClient), None, "{name}");
        }
        // Methods about files no program has keep the client's names.
        let request = json!({ "fileName": "/Stock/lib/lib.es5.d.ts" });
        assert_eq!(
            mapped(&paths, "createSourceFile", request.clone(), Way::ToServer),
            request
        );
    }

    #[test]
    fn uris_and_symbolic_links_are_paths() {
        let paths = LibPaths::new("/c/k", "/s/lib dir", true).unwrap();
        let request = json!({
            "file": { "uri": "file:///s/lib%20dir/lib.es5.d.ts?x#y" },
            "files": [{ "uri": "FILE:///s/lib dir/lib.d.ts" }, "/w/a.ts"],
            "fileSystem": { "kind": "full", "symlinks": {
                "/s/lib dir": { "target": "/s/lib dir", "host": true },
            } },
        });
        assert_eq!(
            mapped(&paths, "getSourceFile", request, Way::ToServer),
            json!({
                "file": "/c/k/lib.es5.d.ts",
                "files": ["/c/k/lib.d.ts", "/w/a.ts"],
                "fileSystem": { "kind": "full", "symlinks": {
                    "/c/k": { "target": "/c/k", "host": true },
                } },
            })
        );
        // Case matters where file names have it.
        assert_eq!(paths.map("/S/lib dir/lib.d.ts", Way::ToServer), None);
    }

    #[test]
    fn paths_a_program_has_by_the_stock_name_stay() {
        let paths = LibPaths::new("/c/k", "/s/lib", true).unwrap();
        let mut request = json!({ "file": "/s/lib/lib.es5.d.ts", "position": 3 });
        let changed = paths.map_message(
            "getTypeAtPosition",
            &mut request,
            Way::ToServer,
            &NONE,
            &|path| path == "/s/lib/lib.es5.d.ts",
        );
        assert!(!changed);
        assert_eq!(request["file"], "/s/lib/lib.es5.d.ts");
    }

    #[test]
    fn windows_paths_match_in_any_spelling() {
        let paths = LibPaths::new(r"C:\Users\A\AppData\tsover\k", "C:/p/lib", false).unwrap();
        for (name, expected) in [
            (
                r"C:\p\lib\lib.dom.d.ts",
                "C:/Users/A/AppData/tsover/k/lib.dom.d.ts",
            ),
            (
                r"c:\P\Lib\lib.dom.d.ts",
                "C:/Users/A/AppData/tsover/k/lib.dom.d.ts",
            ),
            (
                "c:/p/lib/lib.dom.d.ts",
                "c:/users/a/appdata/tsover/k/lib.dom.d.ts",
            ),
            ("C:/p/lib", "C:/Users/A/AppData/tsover/k"),
        ] {
            assert_eq!(
                paths.map(name, Way::ToServer).as_deref(),
                Some(expected),
                "{name}"
            );
        }
        assert_eq!(
            paths
                .map("c:/users/a/appdata/tsover/k/lib.es5.d.ts", Way::ToClient)
                .as_deref(),
            Some("c:/p/lib/lib.es5.d.ts")
        );
        assert_eq!(paths.map(r"D:\p\lib\lib.d.ts", Way::ToServer), None);
        assert!(paths.may_mention(br#"{"file":"C:\\P\\LIB\\lib.d.ts"}"#, Way::ToServer));

        let unc = LibPaths::new(
            r"\\server\share\tsover\k",
            r"\\server\share\node\lib",
            false,
        )
        .unwrap();
        assert_eq!(
            unc.map(r"\\Server\Share\node\lib\lib.d.ts", Way::ToServer)
                .as_deref(),
            Some("//server/share/tsover/k/lib.d.ts")
        );
        assert_eq!(
            unc.map("//server/share/tsover/k/lib.d.ts", Way::ToClient)
                .as_deref(),
            Some("//server/share/node/lib/lib.d.ts")
        );
    }

    #[test]
    fn handles_keep_everything_but_their_path() {
        let paths = LibPaths::new("/c/k", "/s/lib", true).unwrap();
        assert_eq!(
            paths
                .map_handle("12.79.#106./c/k/lib.es5.d.ts", Way::ToClient)
                .as_deref(),
            Some("12.79.#106./s/lib/lib.es5.d.ts")
        );
        assert_eq!(paths.map_handle("12.#106", Way::ToClient), None);
        assert_eq!(paths.map_handle("12.79.#106./w/a.ts", Way::ToClient), None);
    }
}
