//! Which rewritten operators the builtin operator applies to, so that the
//! runtime rewrite can leave them as they are (see
//! [`Options::native`](crate::transform::Options::native)).
//!
//! The check-mode rewrite reads each operator's result from a method whose
//! type says how the operator was resolved, `__tsover_mul<Lhs = number, Rhs =
//! number, Resolution = "builtin", ...>(...) => number`. This module asks a
//! program that holds the check-mode text for those types. An operator is
//! left native when every way it can resolve is the builtin one and both
//! operands are primitives: a value of any other type may still carry an
//! overload at run time. What the checker reports about it does not count:
//! the stock compiler reports the same and emits the builtin operator. A
//! union of an overloaded type and a plain one resolves through the overload
//! (`"overload"`), so it keeps the helper; so do operands typed by a type
//! parameter, whose type is printed as its name, and `any`.
//!
//! Not wired into the command line yet. `tsc --rewriteOperators` would call
//! [`native_sites`] for each file of its check program (the program it
//! creates with the check-mode layer, see `cli.rs`), and pass the sites to
//! [`transform_with`](crate::transform::transform_with) where it rewrites the
//! file for run time.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::api::{self, Api};
use crate::diagnostics::split_top_level;
use crate::transform::Transformed;

/// `TypeFormatFlags.NoTruncation`.
const NO_TRUNCATION: u64 = 1;

/// The rewritten operators of `file` the builtin operator applies to, by the
/// start of their token in the original text. `transformed` is the
/// check-mode rewrite of the file, and the program (`snapshot`, `project`)
/// holds its text.
pub fn native_sites(
    api: &mut Api,
    snapshot: &Value,
    project: &Value,
    file: &str,
    transformed: &Transformed,
) -> Result<HashSet<u32>, String> {
    let rewrites: Vec<_> = transformed
        .rewrites
        .iter()
        .filter(|rewrite| !rewrite.outside && rewrite.helper != rewrite.callee)
        .collect();
    if rewrites.is_empty() {
        return Ok(HashSet::new());
    }
    let positions: Vec<u32> = rewrites
        .iter()
        .map(|rewrite| utf16_offset(&transformed.text, rewrite.helper.start))
        .collect();
    let method = "getTypesAtPositions";
    let types = api::list(
        method,
        api.request(
            method,
            json!({ "snapshot": snapshot, "project": project, "file": file, "positions": positions }),
        )?,
    )?;
    if types.len() != rewrites.len() {
        return Err(api::malformed(method));
    }
    // Instantiations are cached, so operators of the same types share one.
    let mut printed: HashMap<u64, bool> = HashMap::new();
    let mut native = HashSet::new();
    for (rewrite, ty) in rewrites.iter().zip(&types) {
        let Some(id) = ty.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let builtin = match printed.get(&id) {
            Some(&builtin) => builtin,
            None => {
                let text = api.request(
                    "typeToString",
                    json!({ "snapshot": snapshot, "project": project, "type": id, "flags": NO_TRUNCATION }),
                )?;
                let builtin = text.as_str().is_some_and(resolves_to_builtin);
                printed.insert(id, builtin);
                builtin
            }
        };
        if builtin {
            native.insert(rewrite.site.token.start);
        }
    }
    Ok(native)
}

/// The UTF-16 offset of a byte offset into `text`: positions on the wire.
fn utf16_offset(text: &str, offset: u32) -> u32 {
    text[..offset as usize].encode_utf16().count() as u32
}

/// `type` prints the methods an operator's result is read from, and each
/// says the operator is the builtin one, applies, and takes primitives.
fn resolves_to_builtin(text: &str) -> bool {
    let methods = split_top_level(text, b'|');
    !methods.is_empty()
        && methods.iter().all(|method| {
            let method = method
                .strip_prefix('(')
                .and_then(|inner| inner.strip_suffix(')'))
                .unwrap_or(method);
            builtin_method(method)
        })
}

/// `<Lhs = A, Rhs = B, Resolution = "builtin", ...>(...) => R`, with `A` and
/// `B` primitive. What is reported about it does not matter: the stock
/// compiler would report it on the builtin operator, which it emits as it is.
fn builtin_method(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let Some(close) = closing_angle(rest) else {
        return false;
    };
    let arguments = split_top_level(&rest[..close], b',');
    let default = |index: usize, name: &str| {
        arguments
            .get(index)
            .and_then(|argument| argument.strip_prefix(name))
            .and_then(|argument| argument.strip_prefix(" = "))
    };
    let (Some(lhs), Some(rhs), Some(resolution)) = (
        default(0, "Lhs"),
        default(1, "Rhs"),
        default(2, "Resolution"),
    ) else {
        return false;
    };
    resolution == "\"builtin\"" && is_primitive(lhs) && is_primitive(rhs)
}

/// Where the `>` that closes the type parameters starts, in `text` after the
/// `<`.
fn closing_angle(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'"' | b'\'' | b'`') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    index += usize::from(bytes[index] == b'\\') + 1;
                }
            }
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            b'>' if index > 0 && bytes[index - 1] == b'=' => {}
            b'>' if depth == 0 => return Some(index),
            b'>' | b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    None
}

/// A union of primitive types and literals, as printed: what no overload
/// can be found on at run time.
fn is_primitive(text: &str) -> bool {
    split_top_level(text, b'|').iter().all(|member| {
        let member = member.trim();
        let quoted =
            |quote: char| member.len() >= 2 && member.starts_with(quote) && member.ends_with(quote);
        let numeric = member.strip_prefix('-').unwrap_or(member);
        matches!(
            member,
            "number" | "bigint" | "string" | "boolean" | "true" | "false" | "null" | "undefined"
        ) || quoted('"')
            || quoted('\'')
            || quoted('`')
            || numeric.starts_with(|c: char| c.is_ascii_digit())
                && numeric
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::{transform, transform_with, Mode, Options};
    use crate::upstream;

    #[test]
    fn reads_how_methods_resolve() {
        let builtin = "<Lhs = number, Rhs = 2, Resolution = \"builtin\", Mode extends number = 0>(this: unknown, mode?: Mode | undefined, check?: ((value: never, right: Right<never>) => unknown) | undefined) => number";
        assert!(resolves_to_builtin(builtin));
        assert!(resolves_to_builtin(
            "<Lhs = \"a\" | `b${number}`, Rhs = 1n | -2.5e3, Resolution = \"builtin\">(this: unknown) => string"
        ));
        assert!(!resolves_to_builtin(
            &builtin.replace("builtin", "overload")
        ));
        // Operands that may hold an overload at run time.
        for operand in ["any", "T", "V", "number | V", "{ x: number; }", "E.A"] {
            assert!(
                !resolves_to_builtin(&builtin.replace("Lhs = number", &format!("Lhs = {operand}"))),
                "{operand}"
            );
        }
        // A union of methods: each must be builtin.
        let both = format!("({builtin}) | ({})", builtin.replace("builtin", "overload"));
        assert!(!resolves_to_builtin(&both));
        assert!(resolves_to_builtin(&format!("({builtin}) | ({builtin})")));
    }

    #[test]
    fn leaves_builtin_operators_native() {
        // Needs the compiler: `upstream::locate` finds it as the binary does.
        let Ok(upstream) = upstream::locate() else {
            eprintln!("no compiler found; skipped");
            return;
        };
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("unit")
            .join("builtins");
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let directory = std::fs::canonicalize(directory).unwrap();
        // On Windows that is a verbatim path, which the compiler does not read.
        let directory = std::path::PathBuf::from(
            directory
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string(),
        );
        let source = "'use tsover';
import 'tsover-runtime';
interface V { x: number; [Symbol.operatorStar](a: V, b: number): V }
declare const v: V;
declare const n: number;
declare const m: number | V;
declare const s: string;
declare const a: any;
export const x1 = n * 2 + n;
export const x2 = v * n;
export const x3 = m * 2;
export const x4 = s + n;
export const x5 = a * 2;
export function f<T extends number>(t: T) { return t * 2; }
export let x6 = 1;
x6 += n;
";
        let file = directory.join("x.ts");
        std::fs::write(&file, source).unwrap();
        let file = file.to_string_lossy().replace('\\', "/");
        let checked = transform(source, &file, Mode::Check).unwrap();

        let config = directory.join("tsconfig.json");
        std::fs::write(
            &config,
            r#"{ "compilerOptions": { "strict": true, "target": "ES2022", "lib": ["ES2022"], "noEmit": true, "types": [] }, "files": ["x.ts"] }"#,
        )
        .unwrap();
        let mut api = Api::spawn(&upstream, &directory, &[], api::never).unwrap();
        api.request("initialize", Value::Null).unwrap();
        let parsed = api
            .request(
                "parseConfigFile",
                json!({ "file": config.to_string_lossy().replace('\\', "/") }),
            )
            .unwrap();
        let definition = json!({ "rootFiles": [file], "compilerOptions": parsed["options"] });
        let response = api
            .request(
                "createSnapshot",
                json!({
                    "createPrograms": [definition],
                    "fileSystem": { "kind": "layer", "files": { file.clone(): checked.text.clone() } },
                }),
            )
            .unwrap();
        let snapshot = response["snapshot"].clone();
        let project = response["projects"][0]["handle"].clone();
        let native = native_sites(&mut api, &snapshot, &project, &file, &checked).unwrap();

        let mut tokens: Vec<&str> = native
            .iter()
            .map(|&start| &source[start as usize - 2..start as usize + 4])
            .collect();
        tokens.sort_unstable();
        // Diagnostics of the check program, for a failure.
        let diagnostics = api.request(
            "getSemanticDiagnostics",
            json!({ "snapshot": snapshot, "project": project }),
        );
        let at = |needle: &str| source.find(needle).unwrap() as u32 + 2;
        let expected: HashSet<u32> = [
            at("n * 2"),
            at("2 + n"),
            at("s + n"),
            source.find("+= n").unwrap() as u32,
        ]
        .into_iter()
        .collect();
        assert_eq!(native, expected, "{tokens:?} {diagnostics:?}");

        let runtime = transform_with(
            source,
            &file,
            Mode::Runtime,
            &Options {
                native,
                ..Options::default()
            },
        )
        .unwrap();
        assert!(
            runtime.text.contains("export const x1 = n * 2 + n;"),
            "{}",
            runtime.text
        );
        assert!(
            runtime
                .text
                .contains("export const x2 = __tsover_mul(v , n);"),
            "{}",
            runtime.text
        );
        assert!(
            runtime
                .text
                .contains("export const x3 = __tsover_mul(m , 2);"),
            "{}",
            runtime.text
        );
        assert!(
            runtime
                .text
                .contains("export const x5 = __tsover_mul(a , 2);"),
            "{}",
            runtime.text
        );
        assert!(
            runtime.text.contains("return __tsover_mul(t , 2);"),
            "{}",
            runtime.text
        );
        assert!(runtime.text.contains("\nx6 += n;"), "{}", runtime.text);
    }
}
