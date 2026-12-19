//! Binds the runtime helpers a rewritten file calls.
//!
//! In runtime mode `a + b` becomes `__tsover_add(a , b)`. The helpers are
//! exported by name from `tsover-runtime`, and a rewritten file binds the ones
//! it calls itself:
//!
//! ```js
//! import { __tsover_add, __tsover_mul } from "tsover-runtime";      // ES module
//! const { __tsover_add, __tsover_mul } = require("tsover-runtime"); // CommonJS
//! ```
//!
//! A binding, unlike the globals the runtime also installs, survives
//! tree-shaking and does not depend on what else the program imports.
//!
//! The statement goes where it changes nothing else about the file: after a
//! byte order mark, a hashbang, the header comments (compiler and bundler
//! pragmas such as `// @ts-nocheck` or `/** @jsx h */`, licences) and the
//! directive prologue (`'use client'` must stay first), but in front of the
//! comments that belong to the first statement (its JSDoc, a `#__PURE__`
//! annotation). It is inserted into a line, never as a line of its own, so
//! every original line keeps its number, and it is recorded in the span map
//! like any other edit.

use std::fs;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::ImportOrExportKind;
use oxc_ast::ast::{
    BindingIdentifier, CallExpression, Comment, CommentContent, Expression,
    ImportDeclarationSpecifier, ModuleDeclaration, ModuleExportName, Program, Statement,
    StaticMemberExpression, TSModuleReference,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use crate::transform::{Operator, Rewrite, Transformed};

/// How a file loads other modules, which decides how it binds the helpers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleKind {
    /// `import` declarations.
    Esm,
    /// `require` calls.
    CommonJs,
}

impl ModuleKind {
    /// Reads the names the transform server's `moduleKind` field uses:
    /// `esm` and `commonjs`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "esm" => Some(ModuleKind::Esm),
            "commonjs" => Some(ModuleKind::CommonJs),
            _ => None,
        }
    }
}

/// The helpers in the order a binding lists them.
const OPERATORS: [Operator; 6] = [
    Operator::Add,
    Operator::Sub,
    Operator::Mul,
    Operator::Div,
    Operator::Pow,
    Operator::Mod,
];

/// Adds to `transformed`, the runtime-mode rewrite of `original` (the file
/// `file`), the binding of every helper it calls, imported from `module`
/// (normally `"tsover-runtime"`). Returns it with its text, span map and
/// rewrites updated, so it can be used exactly like the rewrite was: handed
/// to the compiler or a bundler, and used to map positions and source maps
/// back to `original`.
///
/// The binding is an `import` or a `require` by the file's module kind,
/// decided the way bundlers and Node decide it: a `.mts`/`.mjs` or
/// `.cts`/`.cjs` extension first; then the file's own syntax (`import` and
/// `export` declarations, or `module.exports`, `exports.x`, `require(...)`,
/// `export =` and `import x = require(...)`); then `assumed`, what the caller
/// knows about how the file will be loaded (a bundler that treats every file
/// as an ES module says so here); then the `"type"` of the nearest
/// `package.json`; and otherwise an ES module.
///
/// Fails, with a message for the user, when the file declares a name of a
/// helper it calls: the rewritten call would reach the file's own binding,
/// or the two bindings would clash. A file that already imports a helper
/// from `module` under its own name keeps that import, and is not given a
/// second one.
pub fn bind_runtime(
    original: &str,
    file: &str,
    transformed: Transformed,
    module: &str,
    assumed: Option<ModuleKind>,
) -> Result<Transformed, String> {
    let used: Vec<Operator> = OPERATORS
        .into_iter()
        .filter(|operator| {
            transformed
                .rewrites
                .iter()
                .any(|rewrite| rewrite.site.operator == *operator)
        })
        .collect();
    if used.is_empty() {
        return Ok(transformed);
    }

    let allocator = Allocator::default();
    let source_type = SourceType::from_path(file).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, original, source_type).parse();
    if parsed.fatal_error {
        return Err("the file does not parse, so the runtime helpers cannot be bound".into());
    }
    let program = &parsed.program;
    let imported = imported_helpers(program, module);
    let mut scan = Scan::default();
    scan.visit_program(program);

    let mut missing = Vec::new();
    for operator in used {
        let name = operator.helper();
        let declared = scan
            .helper_bindings
            .iter()
            .any(|(binding, start)| binding == name && !imported.contains(start));
        if declared {
            return Err(format!(
                "this file declares `{name}`, the name of the tsover-runtime helper its \
                 `{}` operators are rewritten into. Rename it.",
                operator.token()
            ));
        }
        if !imported
            .iter()
            .any(|start| scan.helper_bindings.contains(&(name.to_string(), *start)))
        {
            missing.push(name);
        }
    }
    if missing.is_empty() {
        return Ok(transformed);
    }

    let kind = extension_kind(file)
        .or_else(|| syntax_kind(program, &scan))
        .or(assumed)
        .or_else(|| package_type(Path::new(file)))
        .unwrap_or(ModuleKind::Esm);
    let specifier = serde_json::to_string(module).unwrap_or_default();
    let names = missing.join(", ");
    let statement = match kind {
        ModuleKind::Esm => format!("import {{ {names} }} from {specifier};"),
        ModuleKind::CommonJs => format!("const {{ {names} }} = require({specifier});"),
    };
    let (at, separate) = binding_offset(original, program);
    let inserted = if separate {
        format!(";{statement}")
    } else {
        statement
    };
    Ok(insert(transformed, at, &inserted))
}

/// `transformed` with `text` inserted at the original offset `at`, ahead of
/// any rewrite that starts there.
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
            ..rewrite
        })
        .collect();
    Transformed {
        text: virtual_text,
        map: transformed.map.with_insertion(at, virtual_at, len),
        rewrites,
    }
}

/// The module kind an extension settles.
fn extension_kind(file: &str) -> Option<ModuleKind> {
    let lower = file.to_ascii_lowercase();
    if lower.ends_with(".mts") || lower.ends_with(".mjs") {
        Some(ModuleKind::Esm)
    } else if lower.ends_with(".cts") || lower.ends_with(".cjs") {
        Some(ModuleKind::CommonJs)
    } else {
        None
    }
}

/// The module kind a file's own syntax shows. A file with `import` or
/// `export` declarations is an ES module whatever else it does.
fn syntax_kind(program: &Program, scan: &Scan) -> Option<ModuleKind> {
    let mut commonjs = scan.commonjs;
    for statement in &program.body {
        match statement.as_module_declaration() {
            Some(ModuleDeclaration::TSExportAssignment(_)) => commonjs = true,
            Some(ModuleDeclaration::TSNamespaceExportDeclaration(_)) | None => {}
            Some(_) => return Some(ModuleKind::Esm),
        }
        if let Statement::TSImportEqualsDeclaration(declaration) = statement {
            if matches!(
                declaration.module_reference,
                TSModuleReference::ExternalModuleReference(_)
            ) {
                commonjs = true;
            }
        }
    }
    commonjs.then_some(ModuleKind::CommonJs)
}

/// The `"type"` of the `package.json` nearest to `file`, the way Node reads
/// it: `"module"` or `"commonjs"`. Nothing when the nearest one says neither.
pub fn package_type(file: &Path) -> Option<ModuleKind> {
    for dir in file.parent()?.ancestors() {
        let Ok(text) = fs::read_to_string(dir.join("package.json")) else {
            continue;
        };
        let manifest: serde_json::Value = serde_json::from_str(&text).ok()?;
        return match manifest.get("type").and_then(serde_json::Value::as_str) {
            Some("module") => Some(ModuleKind::Esm),
            Some("commonjs") => Some(ModuleKind::CommonJs),
            _ => None,
        };
    }
    None
}

/// Where in `original` the binding goes, and whether it needs a `;` in front
/// to end a directive written without one.
fn binding_offset(original: &str, program: &Program) -> (u32, bool) {
    if let Some(directive) = program.directives.last() {
        let end = directive.span.end;
        return (end, !original[..end as usize].ends_with(';'));
    }
    let mut at = if original.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8() as u32
    } else {
        0
    };
    if let Some(hashbang) = &program.hashbang {
        at = at.max(after_line(original, hashbang.span.end));
    }
    let first = program
        .body
        .first()
        .map_or(original.len() as u32, |statement| statement.span().start);
    for comment in &program.comments {
        if comment.span.start >= at && comment.span.end <= first && is_header(comment, original) {
            at = if comment.is_line() {
                after_line(original, comment.span.end)
            } else {
                comment.span.end
            };
        }
    }
    (at, false)
}

/// The start of the line after the one `offset` is on.
fn after_line(text: &str, offset: u32) -> u32 {
    let rest = &text[offset as usize..];
    let Some(at) = rest.find(['\n', '\r', '\u{2028}', '\u{2029}']) else {
        return text.len() as u32;
    };
    let terminator = rest[at..].chars().next().map_or(1, char::len_utf8);
    let crlf = rest[at..].starts_with("\r\n");
    offset + (at + if crlf { 2 } else { terminator }) as u32
}

/// JSDoc tags that make a doc comment about the file rather than about the
/// statement after it.
const FILE_TAGS: [&str; 13] = [
    "@jsx",
    "@license",
    "@preserve",
    "@copyright",
    "@flow",
    "@noflow",
    "@ts-",
    "@file",
    "@module",
    "@format",
    "@jest-environment",
    "@vitest-environment",
    "@refresh",
];

/// Whether a comment before the first statement is about the file (a pragma,
/// a licence, a plain comment), which the binding goes after, rather than
/// about the first statement (its JSDoc, an annotation for the bundler),
/// which it must stay next to.
fn is_header(comment: &Comment, text: &str) -> bool {
    match comment.content {
        CommentContent::None
        | CommentContent::Legal
        | CommentContent::JsdocLegal
        | CommentContent::CoverageIgnoreFile => true,
        CommentContent::Jsdoc => {
            let body = &text[comment.span.start as usize..comment.span.end as usize];
            FILE_TAGS.iter().any(|tag| body.contains(tag))
        }
        _ => false,
    }
}

/// Where the file imports helpers from `module` under their own names: the
/// start of each such local binding.
fn imported_helpers(program: &Program, module: &str) -> Vec<u32> {
    let mut starts = Vec::new();
    for statement in &program.body {
        let Statement::ImportDeclaration(declaration) = statement else {
            continue;
        };
        if declaration.source.value != module
            || declaration.import_kind != ImportOrExportKind::Value
        {
            continue;
        }
        for specifier in declaration.specifiers.iter().flatten() {
            let ImportDeclarationSpecifier::ImportSpecifier(specifier) = specifier else {
                continue;
            };
            let imported = match &specifier.imported {
                ModuleExportName::IdentifierName(name) => name.name.as_str(),
                ModuleExportName::IdentifierReference(name) => name.name.as_str(),
                ModuleExportName::StringLiteral(name) => name.value.as_str().unwrap_or_default(),
            };
            if specifier.import_kind == ImportOrExportKind::Value
                && imported == specifier.local.name.as_str()
            {
                starts.push(specifier.local.span.start);
            }
        }
    }
    starts
}

/// What one pass over the file finds.
#[derive(Default)]
struct Scan {
    /// Declarations of names a helper has, with where they start.
    helper_bindings: Vec<(String, u32)>,
    /// `module.exports`, `exports.x` or a `require(...)` call.
    commonjs: bool,
}

impl<'a> Visit<'a> for Scan {
    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        let name = it.name.as_str();
        if OPERATORS.iter().any(|operator| operator.helper() == name) {
            self.helper_bindings.push((name.to_string(), it.span.start));
        }
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if let Expression::Identifier(object) = &it.object {
            if object.name == "exports"
                || (object.name == "module" && it.property.name == "exports")
            {
                self.commonjs = true;
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(callee) = &it.callee {
            if callee.name == "require" {
                self.commonjs = true;
            }
        }
        walk::walk_call_expression(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::{transform, Mode};

    const RUNTIME_MODULE: &str = "tsover-runtime";

    /// The rewrite of `code`, bound.
    fn bound(file: &str, code: &str, assumed: Option<ModuleKind>) -> Result<String, String> {
        let transformed = transform(code, file, Mode::Runtime).expect("something to rewrite");
        let result = bind_runtime(code, file, transformed, RUNTIME_MODULE, assumed)?;
        assert!(result.map.describes(code, &result.text), "{}", result.text);
        Ok(result.text)
    }

    fn esm(file: &str, code: &str) -> String {
        bound(file, code, Some(ModuleKind::Esm)).unwrap()
    }

    const IMPORT_ADD: &str = "import { __tsover_add } from \"tsover-runtime\";";

    #[test]
    fn binds_the_helpers_it_calls_and_no_others() {
        assert_eq!(
            esm("/a.ts", "'use tsover';\nexport const c = a * b + c * d;\n"),
            "'use tsover';import { __tsover_add, __tsover_mul } from \"tsover-runtime\";\n\
             export const c = __tsover_add(__tsover_mul(a , b) , __tsover_mul(c , d));\n"
        );
    }

    #[test]
    fn never_lands_inside_the_first_rewrite() {
        // The directive ends where the rewritten call starts.
        assert_eq!(
            esm("/a.ts", "'use tsover';x+y;"),
            format!("'use tsover';{IMPORT_ADD}__tsover_add(x,y);")
        );
    }

    #[test]
    fn stays_after_what_must_come_first() {
        // A hashbang, header comments and a licence.
        let code = "#!/usr/bin/env node\r\n// @ts-nocheck\r\n/*! MIT */ /** @jsx h */\r\nfunction f() { 'use tsover'; return a + b; }\r\n";
        assert_eq!(
            esm("/bin/run.ts", code),
            format!(
                "#!/usr/bin/env node\r\n// @ts-nocheck\r\n/*! MIT */ /** @jsx h */{IMPORT_ADD}\r\n\
                 function f() {{ 'use tsover'; return __tsover_add(a , b); }}\r\n"
            )
        );
        // A byte order mark.
        assert_eq!(
            esm(
                "/a.ts",
                "\u{feff}function f() { 'use tsover'; return a + b; }"
            ),
            format!(
                "\u{feff}{IMPORT_ADD}function f() {{ 'use tsover'; return __tsover_add(a , b); }}"
            )
        );
        // Every directive, which need not end with a semicolon.
        assert_eq!(
            esm("/a.tsx", "// @ts-check\n'use client'\n'use tsover'\nexport const c = a + b;\n"),
            format!(
                "// @ts-check\n'use client'\n'use tsover';{IMPORT_ADD}\nexport const c = __tsover_add(a , b);\n"
            )
        );
    }

    #[test]
    fn stays_in_front_of_what_belongs_to_the_first_statement() {
        assert_eq!(
            esm(
                "/a.ts",
                "// header\n/** Adds. */\nexport function f() { 'use tsover'; return a + b; }\n"
            ),
            format!(
                "// header\n{IMPORT_ADD}/** Adds. */\nexport function f() {{ 'use tsover'; return __tsover_add(a , b); }}\n"
            )
        );
        assert_eq!(
            esm(
                "/a.ts",
                "/* @__PURE__ */ g(() => { 'use tsover'; return a + b; });\n"
            ),
            format!("{IMPORT_ADD}/* @__PURE__ */ g(() => {{ 'use tsover'; return __tsover_add(a , b); }});\n")
        );
    }

    #[test]
    fn the_module_kind_follows_the_file() {
        let require = "const { __tsover_add } = require(\"tsover-runtime\");";
        // The extension decides first...
        assert_eq!(
            bound(
                "/a.cts",
                "'use tsover';\nx = a + b;\n",
                Some(ModuleKind::Esm)
            )
            .unwrap(),
            format!("'use tsover';{require}\nx = __tsover_add(a , b);\n")
        );
        assert!(bound(
            "/a.mts",
            "'use tsover';\nx = a + b;\n",
            Some(ModuleKind::CommonJs)
        )
        .unwrap()
        .contains(IMPORT_ADD));
        // ...then the file's syntax...
        for code in [
            "'use tsover'; module.exports = a + b;",
            "'use tsover'; exports.val = a + b;",
            "'use tsover'; const fs = require('fs'); fs.x = a + b;",
            "'use tsover'; export = a + b;",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains(require),
                "{code}"
            );
        }
        assert!(bound(
            "/a.ts",
            "'use tsover'; export const v = a + b; module.exports = v;",
            None
        )
        .unwrap()
        .contains(IMPORT_ADD));
        // ...then what the caller assumes.
        assert!(bound(
            "/a.ts",
            "'use tsover'; x = a + b;",
            Some(ModuleKind::CommonJs)
        )
        .unwrap()
        .contains(require));
    }

    #[test]
    fn the_nearest_package_json_decides_what_nothing_else_does() {
        let dir = std::env::temp_dir().join(format!("tsover-bind-{}", std::process::id()));
        let nested = dir.join("cjs").join("src");
        fs::create_dir_all(&nested).unwrap();
        fs::write(dir.join("package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            dir.join("cjs").join("package.json"),
            r#"{"type":"commonjs"}"#,
        )
        .unwrap();
        let script = "'use tsover'; x = a + b;";
        let commonjs = nested.join("a.ts");
        let module = dir.join("a.ts");
        assert_eq!(package_type(&commonjs), Some(ModuleKind::CommonJs));
        assert_eq!(package_type(&module), Some(ModuleKind::Esm));
        assert!(bound(commonjs.to_str().unwrap(), script, None)
            .unwrap()
            .contains("require("));
        assert!(bound(module.to_str().unwrap(), script, None)
            .unwrap()
            .contains("import {"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_declared_helper_name_is_an_error() {
        let error = bound(
            "/a.ts",
            "'use tsover';\nfunction g(__tsover_add: number) { return a + b; }\n",
            None,
        )
        .unwrap_err();
        assert!(error.contains("`__tsover_add`"), "{error}");
        // A helper the file does not call may be declared.
        assert!(bound(
            "/a.ts",
            "'use tsover';\nconst __tsover_mul = 1;\nx = a + b;\n",
            None
        )
        .is_ok());
        // An import of the helper itself is kept, and not repeated.
        let code =
            "'use tsover';\nimport { __tsover_add } from 'tsover-runtime';\nx = a + b * c;\n";
        assert_eq!(
            bound("/a.ts", code, None).unwrap(),
            "'use tsover';import { __tsover_mul } from \"tsover-runtime\";\nimport { __tsover_add } from 'tsover-runtime';\n\
             x = __tsover_add(a , __tsover_mul(b , c));\n"
        );
        // Under another name, or from another module, it is a clash.
        for code in [
            "'use tsover';\nimport { __tsover_sub as __tsover_add } from 'tsover-runtime';\nx = a + b;\n",
            "'use tsover';\nimport { __tsover_add } from './mine';\nx = a + b;\n",
        ] {
            assert!(bound("/a.ts", code, None).is_err(), "{code}");
        }
    }

    #[test]
    fn rewrites_still_point_at_their_calls() {
        let code = "'use tsover';x+y;";
        let transformed = transform(code, "/a.ts", Mode::Runtime).unwrap();
        let result = bind_runtime(code, "/a.ts", transformed, RUNTIME_MODULE, None).unwrap();
        let callee = &result.rewrites[0].callee;
        assert_eq!(
            &result.text[callee.start as usize..callee.end as usize],
            "__tsover_add"
        );
        // The binding maps to where it was inserted, the code after it to itself.
        assert_eq!(result.map.to_original(14), 13);
        let one = result.text.find("(x").unwrap() as u32 + 1;
        assert_eq!(result.map.to_original(one), 13);
    }
}
