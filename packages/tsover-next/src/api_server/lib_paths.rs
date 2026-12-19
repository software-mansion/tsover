//! The compiler tsover runs reads its libraries from tsover's overlay (a copy
//! of the stock library directory with the helpers added to `lib.es5.d.ts`),
//! so the file names it reports for them point there. Clients see the stock
//! directory instead, as with the stock server: messages are mapped as JSON
//! text, on their way between client and server.
//!
//! A path is mapped where a JSON string starts with it (file names, `path`
//! keys, descriptors) and where it follows the `.` of a node handle
//! (`index.kind.#file.path`). Both the name and its lowercase form (the
//! server's path key on case-insensitive systems) are mapped. Callbacks to
//! the client keep the overlay's paths: a client that reads files itself must
//! read the overlay's `lib.es5.d.ts`.

use std::borrow::Cow;

/// One direction of the mapping: directory prefixes, as they appear inside
/// JSON strings, and what replaces them.
struct Direction {
    pairs: Vec<(String, String)>,
}

pub struct LibPaths {
    to_client: Direction,
    to_server: Direction,
}

/// A directory as it appears inside a JSON string.
fn json_text(dir: &str) -> String {
    let quoted = serde_json::to_string(dir).expect("strings serialize");
    quoted[1..quoted.len() - 1].to_string()
}

impl Direction {
    fn new(from: &str, to: &str) -> Self {
        let mut pairs = vec![(json_text(from), json_text(to))];
        let (lower_from, lower_to) = (from.to_lowercase(), to.to_lowercase());
        if lower_from != from {
            pairs.push((json_text(&lower_from), json_text(&lower_to)));
        }
        Self { pairs }
    }

    fn apply<'a>(&self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return Cow::Borrowed(bytes);
        };
        let mut text = Cow::Borrowed(text);
        for (from, to) in &self.pairs {
            if let Some(mapped) = replace_prefixes(&text, from, to) {
                text = Cow::Owned(mapped);
            }
        }
        match text {
            Cow::Borrowed(_) => Cow::Borrowed(bytes),
            Cow::Owned(text) => Cow::Owned(text.into_bytes()),
        }
    }
}

/// `text` with every occurrence of the directory `from` that starts a path
/// replaced by `to`, or `None` when there is none.
fn replace_prefixes(text: &str, from: &str, to: &str) -> Option<String> {
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find(from) {
        let start = search + found;
        let end = start + from.len();
        search = end;
        let before = text[..start].bytes().next_back();
        let after = text[end..].bytes().next();
        if matches!(before, Some(b'"' | b'.')) && matches!(after, Some(b'/' | b'"')) {
            let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
            out.push_str(&text[copied..start]);
            out.push_str(to);
            copied = end;
        }
    }
    let mut out = out?;
    out.push_str(&text[copied..]);
    Some(out)
}

impl LibPaths {
    /// The mapping between the overlay and the stock library directory, or
    /// `None` when they are the same.
    pub fn new(overlay: &str, stock: &str) -> Option<Self> {
        let (overlay, stock) = (overlay.trim_end_matches('/'), stock.trim_end_matches('/'));
        if overlay.is_empty() || stock.is_empty() || overlay == stock {
            return None;
        }
        Some(Self {
            to_client: Direction::new(overlay, stock),
            to_server: Direction::new(stock, overlay),
        })
    }

    /// An answer of the server, as the client sees it.
    pub fn to_client<'a>(&self, json: &'a [u8]) -> Cow<'a, [u8]> {
        self.to_client.apply(json)
    }

    /// A request of the client, as the server sees it.
    pub fn to_server<'a>(&self, json: &'a [u8]) -> Cow<'a, [u8]> {
        self.to_server.apply(json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_client(paths: &LibPaths, text: &str) -> String {
        String::from_utf8(paths.to_client(text.as_bytes()).into_owned()).unwrap()
    }

    #[test]
    fn library_paths_are_mapped_where_paths_start() {
        let paths = LibPaths::new("/Cache/tsover/k", "/Stock/lib").unwrap();
        assert_eq!(
            to_client(
                &paths,
                r#"{"fileName":"/Cache/tsover/k/lib.es5.d.ts","path":"/cache/tsover/k/lib.es5.d.ts","h":"1.2.#3./cache/tsover/k/lib.d.ts"}"#
            ),
            r#"{"fileName":"/Stock/lib/lib.es5.d.ts","path":"/stock/lib/lib.es5.d.ts","h":"1.2.#3./stock/lib/lib.d.ts"}"#
        );
        // Text that only mentions the directory, and longer names, stay.
        for text in [
            r#"{"text":"see /Cache/tsover/k/lib.d.ts"}"#,
            r#"{"fileName":"/Cache/tsover/kk/a.ts"}"#,
        ] {
            assert!(matches!(paths.to_client(text.as_bytes()), Cow::Borrowed(_)));
        }
        assert_eq!(
            String::from_utf8(
                paths
                    .to_server(br#"{"file":"/Stock/lib/lib.dom.d.ts"}"#)
                    .into_owned()
            )
            .unwrap(),
            r#"{"file":"/Cache/tsover/k/lib.dom.d.ts"}"#
        );
    }

    #[test]
    fn windows_directories_are_mapped_with_forward_slashes() {
        let paths = LibPaths::new("C:/Users/A/AppData/tsover/k", "C:/p/lib").unwrap();
        assert_eq!(
            to_client(
                &paths,
                r#"["C:/Users/A/AppData/tsover/k/lib.d.ts","c:/users/a/appdata/tsover/k/lib.d.ts"]"#
            ),
            r#"["C:/p/lib/lib.d.ts","c:/p/lib/lib.d.ts"]"#
        );
    }
}
