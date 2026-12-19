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
    ArrowFunctionExpression, AwaitExpression, BindingIdentifier, Comment, CommentContent,
    ExportDefaultDeclarationKind, Expression, ForOfStatement, Function, IdentifierReference,
    ImportDeclaration, ImportDeclarationSpecifier, ImportMeta, MemberExpression, ModuleDeclaration,
    ModuleExportName, Program, Statement, TSModuleReference, TryStatement, UnaryExpression,
    VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::operator::UnaryOperator;
use oxc_syntax::scope::ScopeFlags;
use oxc_syntax::symbol::{SymbolFlags, SymbolId};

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

/// What the tool that strips a file's types makes of a file whose `import`
/// and `export` declarations are all type-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stripping {
    /// Takes it for one that never had them, as esbuild does.
    Erases,
    /// Keeps it an ES module, as Rolldown's TypeScript transform does by
    /// adding `export {}`. Then any such declaration makes an ES module.
    KeepsModule,
}

/// Adds to `transformed`, the runtime-mode rewrite of `original` (the file
/// `file`), the binding of every helper it calls, imported from `module`
/// (normally `"tsover-runtime"`). Returns it with its text, span map and
/// rewrites updated, so it can be used exactly like the rewrite was: handed
/// to the compiler or a bundler, and used to map positions and source maps
/// back to `original`.
///
/// The binding is an `import` or a `require` by the file's module kind,
/// decided the way bundlers and Node decide it: a `.mts`/`.mjs` or
/// `.cts`/`.cjs` extension first; then the file's own syntax as it is once
/// its types are stripped the way `stripping` says (see [`syntax_kind`]);
/// then `assumed`, what the caller knows about how the file will be loaded
/// (a bundler that treats every file as an ES module says so here); then,
/// for a caller that knows nothing, any use of `module` or `exports`, by
/// which webpack and esbuild take a file for CommonJS, even one that only
/// tests for them; then the `"type"` of the nearest `package.json`; and
/// otherwise an ES module.
///
/// Fails, with a message for the user, when the file declares a name of a
/// helper it calls: the rewritten call would reach the file's own binding,
/// or the two bindings would clash. A file that already imports a helper
/// from `module` under its own name keeps that import, and is not given a
/// second one; nor is a helper named in `bound`, which the module the code
/// ends up in binds elsewhere (an earlier script of the same component).
pub fn bind_runtime(
    original: &str,
    file: &str,
    transformed: Transformed,
    module: &str,
    assumed: Option<ModuleKind>,
    stripping: Stripping,
    bound: &[&str],
) -> Result<Transformed, String> {
    bind_with(
        original,
        file,
        transformed,
        module,
        bound,
        |program, scan, scoping| {
            extension_kind(file)
                .or_else(|| syntax_kind(program, scan, scoping, stripping))
                .or(assumed)
                .or_else(|| scan.module_objects.then_some(ModuleKind::CommonJs))
                .or_else(|| package_type(Path::new(file)))
                .unwrap_or(ModuleKind::Esm)
        },
    )
}

/// [`bind_runtime`] for a file whose module kind the caller decided, as the
/// compiler decides it for the file it emits.
pub fn bind_runtime_as(
    original: &str,
    file: &str,
    transformed: Transformed,
    module: &str,
    kind: ModuleKind,
) -> Result<Transformed, String> {
    bind_runtime_decided(original, file, transformed, module, kind, &[])
}

/// [`bind_runtime_as`] for code that ends up in a module which binds the
/// helpers in `bound` elsewhere, as [`bind_runtime`] takes them.
pub fn bind_runtime_decided(
    original: &str,
    file: &str,
    transformed: Transformed,
    module: &str,
    kind: ModuleKind,
    bound: &[&str],
) -> Result<Transformed, String> {
    bind_with(original, file, transformed, module, bound, |_, _, _| kind)
}

fn bind_with(
    original: &str,
    file: &str,
    transformed: Transformed,
    module: &str,
    bound: &[&str],
    kind: impl FnOnce(&Program, &Scan, &Scoping) -> ModuleKind,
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
    let semantic = SemanticBuilder::new().build(program).semantic;
    let scoping = semantic.scoping();
    let imported = imported_helpers(program, module);
    let mut scan = Scan::new(scoping, source_type.is_typescript());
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
        let imports = imported
            .iter()
            .any(|start| scan.helper_bindings.contains(&(name.to_string(), *start)));
        if !imports && !bound.contains(&name) {
            missing.push(name);
        }
    }
    if missing.is_empty() {
        return Ok(transformed);
    }

    let kind = kind(program, &scan, scoping);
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

/// The module kind a file's own syntax shows, judged on what is left once
/// its types are stripped, since that is what the bundler loads.
///
/// `export =` and `import x = require(...)` compile to CommonJS whatever else
/// the file holds. Otherwise `import` and `export` declarations that survive
/// stripping, `import.meta` and a top-level `await` (or `await using`) make
/// an ES module; and what [`Scan::commonjs`] finds, CommonJS. Type-only imports and exports
/// (`import type`, an import used only in types, `export interface`) are
/// erased, and say nothing, unless the stripping keeps their module an ES
/// module: then they decide first.
fn syntax_kind(
    program: &Program,
    scan: &Scan,
    scoping: &Scoping,
    stripping: Stripping,
) -> Option<ModuleKind> {
    let declares = |statement: &Statement| {
        statement
            .as_module_declaration()
            .is_some_and(|declaration| {
                !matches!(
                    declaration,
                    ModuleDeclaration::TSExportAssignment(_)
                        | ModuleDeclaration::TSNamespaceExportDeclaration(_)
                )
            })
    };
    if stripping == Stripping::KeepsModule && program.body.iter().any(declares) {
        return Some(ModuleKind::Esm);
    }
    if program.body.iter().any(is_commonjs_declaration) {
        return Some(ModuleKind::CommonJs);
    }
    let esm = scan.esm
        || program
            .body
            .iter()
            .any(|statement| survives_stripping(statement, scoping, scan.typescript));
    if esm {
        Some(ModuleKind::Esm)
    } else {
        scan.commonjs().then_some(ModuleKind::CommonJs)
    }
}

/// `export = ...`, or `import x = require(...)` that is not type-only.
fn is_commonjs_declaration(statement: &Statement) -> bool {
    match statement {
        Statement::TSExportAssignment(_) => true,
        Statement::TSImportEqualsDeclaration(declaration) => {
            declaration.import_kind == ImportOrExportKind::Value
                && matches!(
                    declaration.module_reference,
                    TSModuleReference::ExternalModuleReference(_)
                )
        }
        _ => false,
    }
}

/// Whether a statement is an `import` or `export` declaration that is still
/// there once types are stripped. Only TypeScript has types to strip.
fn survives_stripping(statement: &Statement, scoping: &Scoping, typescript: bool) -> bool {
    let Some(declaration) = statement.as_module_declaration() else {
        return false;
    };
    match declaration {
        ModuleDeclaration::ImportDeclaration(import) => {
            !typescript || import_survives(import, scoping)
        }
        ModuleDeclaration::ExportDeclaration(export) => {
            export.export_kind() == ImportOrExportKind::Value
        }
        ModuleDeclaration::ExportDefaultDeclaration(export) => !matches!(
            export.declaration,
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
        ),
        ModuleDeclaration::ExportNamedDeclaration(export) => {
            // `export {}` marks a module.
            export.export_kind == ImportOrExportKind::Value
                && (export.specifiers.is_empty()
                    || export.specifiers.iter().any(|specifier| {
                        specifier.export_kind == ImportOrExportKind::Value
                            && !names_a_type(&specifier.local, scoping)
                    }))
        }
        ModuleDeclaration::ExportFromDeclaration(export) => {
            export.export_kind == ImportOrExportKind::Value
                && (export.specifiers.is_empty()
                    || export
                        .specifiers
                        .iter()
                        .any(|specifier| specifier.export_kind == ImportOrExportKind::Value))
        }
        ModuleDeclaration::ExportAllDeclaration(export) => {
            export.export_kind == ImportOrExportKind::Value
        }
        ModuleDeclaration::TSExportAssignment(_)
        | ModuleDeclaration::TSNamespaceExportDeclaration(_) => false,
    }
}

/// Whether an import is kept when types are stripped: one for its side
/// effects alone (`import "./polyfill"`), or one of a name the file uses as
/// a value. TypeScript and esbuild remove the others, `import {} from` too.
fn import_survives(import: &ImportDeclaration, scoping: &Scoping) -> bool {
    if import.import_kind == ImportOrExportKind::Type {
        return false;
    }
    let Some(specifiers) = &import.specifiers else {
        return true;
    };
    specifiers.iter().any(|specifier| {
        let (local, kind) = match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(specifier) => {
                (&specifier.local, specifier.import_kind)
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier) => {
                (&specifier.local, ImportOrExportKind::Value)
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(specifier) => {
                (&specifier.local, ImportOrExportKind::Value)
            }
        };
        kind == ImportOrExportKind::Value
            && local.symbol_id.get().is_some_and(|symbol| {
                scoping
                    .get_resolved_reference_ids(symbol)
                    .iter()
                    .any(|&reference| scoping.get_reference(reference).is_value())
            })
    })
}

/// Whether an exported local name is a type alone (an interface, a type
/// alias, a type-only import), which stripping removes from the export.
fn names_a_type(name: &ModuleExportName, scoping: &Scoping) -> bool {
    let ModuleExportName::IdentifierReference(reference) = name else {
        return false;
    };
    symbol_of(reference, scoping).is_some_and(|symbol| {
        let flags = scoping.symbol_flags(symbol);
        !flags.intersects(SymbolFlags::Value | SymbolFlags::Import)
    })
}

/// The declaration a reference resolves to, if it is one of the file's own.
fn symbol_of(reference: &IdentifierReference, scoping: &Scoping) -> Option<SymbolId> {
    let id = reference.reference_id.get()?;
    scoping.get_reference(id).symbol_id()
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

/// The names the CommonJS module system provides a module with.
const MODULE_SYSTEM: [&str; 3] = ["require", "module", "exports"];

/// What one pass over the file finds.
struct Scan<'s> {
    scoping: &'s Scoping,
    /// Whether the file is TypeScript.
    typescript: bool,
    /// Declarations of names a helper has, with where they start.
    helper_bindings: Vec<(String, u32)>,
    /// A use of `require`, `module` or `exports`, as the module system
    /// provides them, that nothing guards.
    uses: bool,
    /// Code that works with or without the module system: `typeof require`
    /// (or `module`, or `exports`), or a use of one inside a `try` block.
    tests: bool,
    /// Any mention of `module` or `exports` as values, tested for or not.
    module_objects: bool,
    /// `import.meta`, or `await` outside every function.
    esm: bool,
    /// How many functions the pass is inside.
    depth: u32,
    /// How many `try` blocks the pass is inside.
    tried: u32,
}

impl<'s> Scan<'s> {
    fn new(scoping: &'s Scoping, typescript: bool) -> Self {
        Scan {
            scoping,
            typescript,
            helper_bindings: Vec::new(),
            uses: false,
            tests: false,
            module_objects: false,
            esm: false,
            depth: 0,
            tried: 0,
        }
    }

    /// Whether the file is CommonJS by what it uses: `require`, `module` or
    /// `exports` in any way (`module.exports`, `(module as any).exports`,
    /// `exports["x"]`, `Object.assign(module, ...)`), unless it tests for
    /// them, as code meant to run as an ES module too does (a UMD wrapper,
    /// `if (typeof require !== "undefined")`, a `require` that may throw).
    /// Such code is loaded the way the caller says.
    fn commonjs(&self) -> bool {
        self.uses && !self.tests
    }

    /// Whether `name` is the module system's own: `require` that no
    /// declaration of the file shadows, say, rather than a local variable.
    /// An ambient declaration (`declare const module: ...`) only types it.
    fn is_free(&self, reference: &IdentifierReference) -> bool {
        symbol_of(reference, self.scoping).is_none_or(|symbol| {
            self.scoping
                .symbol_flags(symbol)
                .contains(SymbolFlags::Ambient)
        })
    }

    /// Whether `reference` is one of the module system's names, as a value.
    fn is_module_system(&self, reference: &IdentifierReference) -> bool {
        let value = reference
            .reference_id
            .get()
            .is_some_and(|id| self.scoping.get_reference(id).is_value());
        value && MODULE_SYSTEM.contains(&reference.name.as_str()) && self.is_free(reference)
    }
}

impl<'a> Visit<'a> for Scan<'_> {
    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        let name = it.name.as_str();
        if OPERATORS.iter().any(|operator| operator.helper() == name) {
            self.helper_bindings.push((name.to_string(), it.span.start));
        }
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if self.is_module_system(it) {
            self.module_objects |= it.name != "require";
            if self.tried > 0 {
                self.tests = true;
            } else {
                self.uses = true;
            }
        }
    }

    /// A member of `module` other than `exports`, named as it is written
    /// (`module.hot`, `module['id']`), is no use of the CommonJS module
    /// object: webpack and Vite give ES modules a `module.hot` too.
    fn visit_member_expression(&mut self, it: &MemberExpression<'a>) {
        if let Expression::Identifier(object) = it.object().get_inner_expression() {
            let other_member = it
                .static_property_name()
                .is_some_and(|name| name != "exports");
            if object.name == "module" && other_member && self.is_module_system(object) {
                return;
            }
        }
        walk::walk_member_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Typeof {
            // `typeof (require)` too, and `typeof (module as any)`.
            if let Expression::Identifier(name) = it.argument.get_inner_expression() {
                if self.is_module_system(name) {
                    self.tests = true;
                    self.module_objects |= name.name != "require";
                    return;
                }
            }
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
        self.tried += 1;
        self.visit_block_statement(&it.block);
        self.tried -= 1;
        if let Some(handler) = &it.handler {
            self.visit_catch_clause(handler);
        }
        if let Some(finalizer) = &it.finalizer {
            self.visit_block_statement(finalizer);
        }
    }

    fn visit_import_meta(&mut self, _: &ImportMeta) {
        self.esm = true;
    }

    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        self.esm |= self.depth == 0;
        walk::walk_await_expression(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.esm |= it.r#await && self.depth == 0;
        walk::walk_for_of_statement(self, it);
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        self.esm |= it.kind == VariableDeclarationKind::AwaitUsing && self.depth == 0;
        walk::walk_variable_declaration(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        self.depth += 1;
        walk::walk_function(self, it, flags);
        self.depth -= 1;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.depth += 1;
        walk::walk_arrow_function_expression(self, it);
        self.depth -= 1;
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
        let result = bind_runtime(
            code,
            file,
            transformed,
            RUNTIME_MODULE,
            assumed,
            Stripping::Erases,
            &[],
        )?;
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
    fn erased_imports_and_exports_say_nothing_about_the_module_kind() {
        // What a type-stripping bundler loads is CommonJS: `module.exports`
        // and no import or export left.
        for code in [
            "'use tsover'; import type { T } from './t'; module.exports = a + b;",
            "'use tsover'; import { type T } from './t'; module.exports = a + b;",
            "'use tsover'; import { T } from './t'; const c: T = a + b; module.exports = c;",
            "'use tsover'; import D, * as N from './t'; let c: D | N.T = a + b; module.exports = c;",
            "'use tsover'; export type { T } from './t'; module.exports = a + b;",
            "'use tsover'; export interface I {} module.exports = a + b;",
            "'use tsover'; export type A = number; module.exports = a + b;",
            "'use tsover'; export declare const d: number; module.exports = a + b;",
            "'use tsover'; export default interface I {} module.exports = a + b;",
            "'use tsover'; interface I {} type A = I; export { I, type A }; module.exports = a + b;",
            "'use tsover'; import type { T } from './t'; export { T }; module.exports = a + b;",
            "'use tsover'; import {} from './t'; module.exports = a + b;",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains("= require("),
                "{code}"
            );
        }
        // An import or export that stays is an ES module.
        for code in [
            "'use tsover'; import { f } from './t'; module.exports = a + f();",
            "'use tsover'; import './polyfill'; module.exports = a + b;",
            "'use tsover'; export {}; module.exports = a + b;",
            "'use tsover'; export enum E { A } module.exports = a + b;",
            "'use tsover'; const c = a + b; export { c }; module.exports = c;",
            "'use tsover'; export * from './t'; module.exports = a + b;",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::CommonJs))
                    .unwrap()
                    .contains("import {"),
                "{code}"
            );
        }
    }

    #[test]
    fn a_stripping_that_keeps_modules_makes_type_only_syntax_decide() {
        let bound = |code: &str, stripping| {
            let transformed = transform(code, "/a.ts", Mode::Runtime).unwrap();
            let assumed = Some(ModuleKind::Esm);
            bind_runtime(
                code,
                "/a.ts",
                transformed,
                RUNTIME_MODULE,
                assumed,
                stripping,
                &[],
            )
            .unwrap()
            .text
        };
        for code in [
            "'use tsover'; import type { T } from './t'; module.exports = a + b;",
            "'use tsover'; import type { T } from './t'; const c: T = a + b; export = c;",
            "'use tsover'; export interface I {} module.exports = a + b;",
        ] {
            assert!(
                bound(code, Stripping::KeepsModule).contains("import {"),
                "{code}"
            );
            assert!(
                bound(code, Stripping::Erases).contains("= require("),
                "{code}"
            );
        }
        // Without any, the file's syntax decides as before.
        assert!(
            bound("'use tsover'; export = a + b;", Stripping::KeepsModule).contains("= require(")
        );
    }

    #[test]
    fn export_assignment_and_import_require_make_commonjs_whatever_else() {
        for code in [
            "'use tsover'; import { f } from './t'; export = a + f();",
            "'use tsover'; import type { T } from './t'; const c: T = a + b; export = c;",
            "'use tsover'; import fs = require('fs'); export const c = a + fs.b;",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains("= require("),
                "{code}"
            );
        }
        // A type-only `import = require` is erased.
        assert!(bound(
            "/a.ts",
            "'use tsover'; import type T = require('./t'); let c: T = a + b;",
            Some(ModuleKind::Esm)
        )
        .unwrap()
        .contains("import {"));
    }

    #[test]
    fn only_the_module_systems_own_names_make_commonjs() {
        // Variables, parameters and functions of the file's own with those
        // names are not the module system's.
        for code in [
            "'use tsover'; const exports = { sep: '/' }; exports.x = a + b;",
            "'use tsover'; const module = { exports: 0 }; module.exports = a + b;",
            "'use tsover'; function require(name: string) { return name; } x = require('y') + b;",
            "'use tsover'; function f(exports: any, require: any) { exports.x = require('y') + b; }",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains("import {"),
                "{code}"
            );
        }
        // `import.meta` and a top-level `await` only work in an ES module,
        // so they decide over `require` and over what the caller assumes.
        for code in [
            "'use tsover'; const require = createRequire(import.meta.url); x = require('y') + b;",
            "'use tsover'; const exports = await import('node:path'); x = exports.sep + b;",
            "'use tsover'; for await (const v of vs) x = v + b;",
            "'use tsover'; x = a + b; console.log(import.meta.url);",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::CommonJs))
                    .unwrap()
                    .contains("import {"),
                "{code}"
            );
        }
        // A JavaScript import is never erased.
        assert!(bound(
            "/a.js",
            "'use tsover'; import {} from './t'; module.exports = a + b;",
            Some(ModuleKind::CommonJs)
        )
        .unwrap()
        .contains("import {"));
        // `await` inside a function says nothing.
        assert!(bound(
            "/a.ts",
            "'use tsover'; async function f() { await g(); } module.exports = a + b;",
            Some(ModuleKind::Esm)
        )
        .unwrap()
        .contains("= require("));
    }

    #[test]
    fn every_use_of_the_exports_object_makes_commonjs() {
        for code in [
            "'use tsover'; exports[\"answer\"] = a + b;",
            "'use tsover'; Object.assign(exports, { answer: a + b });",
            "'use tsover'; module[\"exports\"] = a + b;",
            // A cast, a key the file computes, the object itself.
            "'use tsover'; (module as any).exports = a + b;",
            "'use tsover'; module!.exports = a + b;",
            "'use tsover'; (module).exports = a + b;",
            "'use tsover'; module[`exports`] = a + b;",
            "'use tsover'; const key = 'exports'; module[key] = a + b;",
            "'use tsover'; Object.assign(module, { exports: a + b });",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains("= require("),
                "{code}"
            );
        }
        // `exports` as a type says nothing.
        assert!(bound(
            "/a.ts",
            "'use tsover'; let e: typeof exports; x = a + b;",
            Some(ModuleKind::Esm)
        )
        .unwrap()
        .contains("import {"));
    }

    #[test]
    fn an_ambient_declaration_does_not_hide_the_module_systems_names() {
        // `declare` only types the name; the module system still provides it.
        for code in [
            "'use tsover'; declare const module: { exports: number }; module.exports = a + b;",
            "'use tsover'; declare var exports: any; exports.x = a + b;",
            "'use tsover'; declare function require(name: string): any; x = require('y') + b;",
        ] {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains("= require("),
                "{code}"
            );
        }
    }

    #[test]
    fn a_file_that_tests_for_the_module_system_is_loaded_as_the_caller_says() {
        let tested = [
            "'use tsover'; if (typeof (require) !== 'undefined') require('node:path'); x = a + b;",
            "'use tsover'; console.log(typeof exports, a + b);",
            "'use tsover'; (function (factory) { if (typeof module === 'object' && module.exports) \
             module.exports = factory(); else globalThis.answer = factory(); })(() => a + b);",
            "'use tsover'; try { require('node:path'); } catch {} x = a + b;",
        ];
        for code in tested {
            assert!(
                bound("/a.ts", code, Some(ModuleKind::Esm))
                    .unwrap()
                    .contains("import {"),
                "{code}"
            );
        }
        // Knowing nothing, it is CommonJS where it mentions `module` or
        // `exports`, as webpack and esbuild take it to be.
        let commonjs = |code: &str| bound("/a.ts", code, None).unwrap().contains("= require(");
        assert!(!commonjs(tested[0]));
        assert!(commonjs(tested[1]));
        assert!(commonjs(tested[2]));
        assert!(!commonjs(tested[3]));
    }

    /// `module.hot` is webpack's and Vite's hot module API, which ES
    /// modules have too: reading it, or any member of `module` other than
    /// `exports`, says nothing of CommonJS.
    #[test]
    fn other_members_of_module_say_nothing() {
        let hot = [
            "'use tsover'; if (typeof window !== 'undefined' && module.hot) module.hot.accept(); x = a + b;",
            "'use tsover'; if (process.env.NODE_ENV !== 'production' && module['hot']) module['hot'].accept(); x = a + b;",
            "'use tsover'; (module as any).hot?.dispose(() => {}); console.log(module.id, a + b);",
        ];
        for code in hot {
            for assumed in [Some(ModuleKind::Esm), None] {
                assert!(
                    bound("/a.ts", code, assumed).unwrap().contains("import {"),
                    "{assumed:?}: {code}"
                );
            }
        }
        // Next to a use of the exports object, it is CommonJS all the same.
        let both = "'use tsover'; if (module.hot) module.hot.accept(); module.exports = a + b;";
        assert!(bound("/a.ts", both, Some(ModuleKind::Esm))
            .unwrap()
            .contains("= require("));
    }

    #[test]
    fn a_require_the_file_tests_for_says_nothing() {
        let code =
            "'use tsover'; if (typeof require !== 'undefined') require('node:path'); x = a + b;";
        for assumed in [Some(ModuleKind::Esm), None] {
            assert!(
                bound("/a.ts", code, assumed).unwrap().contains("import {"),
                "{assumed:?}"
            );
        }
        assert!(bound("/a.ts", code, Some(ModuleKind::CommonJs))
            .unwrap()
            .contains("= require("));
    }

    #[test]
    fn a_top_level_await_using_makes_an_es_module() {
        assert!(bound(
            "/a.ts",
            "'use tsover'; await using r = open(); x = a + b;",
            Some(ModuleKind::CommonJs)
        )
        .unwrap()
        .contains("import {"));
        assert!(bound(
            "/a.ts",
            "'use tsover'; async function f() { await using r = open(); } module.exports = a + b;",
            Some(ModuleKind::Esm)
        )
        .unwrap()
        .contains("= require("));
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
        let result = bind_runtime(
            code,
            "/a.ts",
            transformed,
            RUNTIME_MODULE,
            None,
            Stripping::Erases,
            &[],
        )
        .unwrap();
        let callee = &result.rewrites[0].callee;
        assert_eq!(
            &result.text[callee.start as usize..callee.end as usize],
            "__tsover_add"
        );
        // The call ends where it did before the binding went in front of it.
        let end = result.rewrites[0].end as usize;
        assert!(
            result.text[..end].ends_with("y)"),
            "{}",
            &result.text[..end]
        );
        // The binding maps to where it was inserted, the code after it to itself.
        assert_eq!(result.map.to_original(14), 13);
        let one = result.text.find("(x").unwrap() as u32 + 1;
        assert_eq!(result.map.to_original(one), 13);
    }
}
