//! File names as the compiler identifies them: the root a path starts with,
//! how `..` stops there, how names are folded where case does not matter,
//! and what a `file:` URI names.

/// The length of the root `path` starts with, the way the compiler's
/// `GetRootLength` measures it, for a path with forward slashes: `/`, `c:/`
/// or `c:` alone, `//server/`, or a URL's `scheme://authority/`. Zero for a
/// relative path, which includes a drive-relative one such as `c:foo`.
pub(super) fn root_length(path: &str) -> usize {
    let bytes = path.as_bytes();
    if bytes.first() == Some(&b'/') {
        if bytes.get(1) != Some(&b'/') {
            return 1;
        }
        // A UNC path: the server is the root, the share is not.
        return path[2..].find('/').map_or(path.len(), |slash| slash + 3);
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        match bytes.get(2) {
            None => return 2,
            Some(b'/') => return 3,
            Some(_) => {}
        }
    }
    if let Some(scheme_end) = path.find("://") {
        let authority = scheme_end + 3;
        return path[authority..]
            .find('/')
            .map_or(path.len(), |slash| authority + slash + 1);
    }
    0
}

/// `path` with `.` and `..` resolved below its root and empty segments
/// dropped. `path` has forward slashes and a root.
pub(super) fn normalize(path: &str) -> String {
    let root = root_length(path);
    let mut parts: Vec<&str> = Vec::new();
    for part in path[root..].split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut normalized = String::with_capacity(path.len());
    normalized.push_str(&path[..root]);
    if !parts.is_empty() && !normalized.is_empty() && !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized.push_str(&parts.join("/"));
    normalized
}

/// The compiler's `ToFileNameLowerCase`: every code point to its simple lower
/// case, except `İ`, whose lower case is two code points, so file names
/// keep their length in UTF-16 units.
pub(super) fn fold_case(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    let mut folded = String::with_capacity(name.len());
    for character in name.chars() {
        // `char::to_lowercase` is the simple mapping for everything but `İ`.
        match character {
            '\u{130}' => folded.push(character),
            _ => folded.extend(character.to_lowercase()),
        }
    }
    folded
}

/// The file a `file:` URI names, the way the server reads a document URI:
/// the scheme in any case, the query and fragment dropped, the path
/// percent-decoded, a host kept as a UNC server, and `/c:/` read as `c:/`.
/// `None` for other schemes and for URIs without a path.
pub(super) fn file_uri_path(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or_default();
    let rest = rest.split('?').next().unwrap_or_default();
    let (authority, path) = match rest.strip_prefix("//") {
        Some(rest) => rest.split_at(rest.find('/').unwrap_or(rest.len())),
        None => ("", rest),
    };
    if !path.starts_with('/') {
        return None;
    }
    let path = percent_decode(path);
    if !authority.is_empty() {
        return Some(format!("//{}{path}", percent_decode(authority)));
    }
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3 && bytes[1].is_ascii_alphabetic() && bytes[2] == b':';
    Some(if drive { path[1..].to_string() } else { path })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escape {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// A path `std::fs::canonicalize` returned, without the verbatim prefix it
/// adds on Windows (`\\?\C:\...`, `\\?\UNC\server\...`), which neither the
/// compiler nor its clients write.
pub(super) fn without_verbatim_prefix(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_are_measured_like_the_compiler() {
        assert_eq!(root_length("/a/b"), 1);
        assert_eq!(root_length("c:/a"), 3);
        assert_eq!(root_length("c:"), 2);
        // Drive-relative: relative to the current directory.
        assert_eq!(root_length("c:a"), 0);
        assert_eq!(root_length("//server/share/a"), 9);
        assert_eq!(root_length("//server"), 8);
        assert_eq!(root_length("bundled:///libs/lib.d.ts"), 11);
        assert_eq!(root_length("a/b"), 0);
    }

    #[test]
    fn dot_dot_stops_at_the_root() {
        assert_eq!(normalize("/a/../../b"), "/b");
        assert_eq!(normalize("//server/share/../../x.ts"), "//server/x.ts");
        assert_eq!(normalize("c:/a/./b/../c"), "c:/a/c");
        assert_eq!(normalize("/"), "/");
    }

    #[test]
    fn case_folds_per_code_point() {
        assert_eq!(fold_case("/A/B.ts"), "/a/b.ts");
        // Final sigma is not special, and İ keeps its length.
        assert_eq!(fold_case("ΟΣ.ts"), "οσ.ts");
        assert_eq!(fold_case("İ.ts"), "İ.ts");
        assert_ne!(fold_case("İ.ts"), fold_case("i\u{307}.ts"));
    }

    #[test]
    fn file_uris_name_paths() {
        for (uri, path) in [
            ("file:///w/a.ts", "/w/a.ts"),
            ("FILE:///w/a.ts", "/w/a.ts"),
            ("file:/w/a.ts", "/w/a.ts"),
            ("file:///w/a.ts?v=1", "/w/a.ts"),
            ("file:///w/a.ts#ref", "/w/a.ts"),
            ("file:///w/my%20dir/a.ts", "/w/my dir/a.ts"),
            ("file:///C:/w/a.ts", "C:/w/a.ts"),
            ("file:///c%3A/w/a.ts", "c:/w/a.ts"),
            ("file://server/share/a.ts", "//server/share/a.ts"),
        ] {
            assert_eq!(file_uri_path(uri).as_deref(), Some(path), "{uri}");
        }
        assert_eq!(file_uri_path("untitled:Untitled-1"), None);
        assert_eq!(file_uri_path("file:a.ts"), None);
    }

    #[test]
    fn verbatim_prefixes_are_dropped() {
        assert_eq!(without_verbatim_prefix(r"\\?\D:\a\lib"), r"D:\a\lib");
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\server\share\lib"),
            r"\\server\share\lib"
        );
        assert_eq!(without_verbatim_prefix("/a/lib"), "/a/lib");
    }
}
