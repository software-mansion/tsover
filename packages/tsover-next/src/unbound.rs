//! Names only tsover declares, written by the user.
//!
//! The compiler behind the editor has the helpers, the `__tsover` namespace
//! and `__tsover__enabled` among its globals, which no program has without
//! tsover. What the stock compiler reports on a mention of one, this one
//! cannot, so it is found here and added.

use std::ops::Range;

use std::collections::HashSet;

use oxc_ast::ast::{
    ClassElement, ComputedMemberExpression, Expression, IdentifierReference, ObjectProperty,
    StaticMemberExpression, TSClassImplements, TSEnumMember, TSMethodSignature,
    TSPropertySignature, TSQualifiedName, TSTypeName, TSTypeReference,
};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType};

use crate::directives::{Directives, Moved};
use crate::transform::{Operator, SCAFFOLDING_PREFIX};

/// A diagnostic the stock compiler reports on such a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unbound {
    pub range: Range<u32>,
    pub code: i64,
    pub message: String,
    /// The name is a type's: the compiler reports another error on it
    /// instead, which goes.
    pub replaces: bool,
}

/// What a document adds to what the compiler reports for such names.
#[derive(Clone, Debug, Default)]
#[allow(
    dead_code,
    reason = "the command line reports these; the editor has the server report them on the names respelled"
)]
pub struct Names {
    pub unbound: Vec<Unbound>,
    /// The `@ts-expect-error` directives the server applies that hide one:
    /// the server finds them unused.
    pub expected: Vec<Range<u32>>,
}

#[allow(
    dead_code,
    reason = "the command line reports these; the editor has the server report them on the names respelled"
)]
impl Names {
    /// The names of `text` only tsover declares, less those a directive the
    /// server applies hides. Those a directive applied by the lines written
    /// hides (see [`Moved`]) are left to it.
    pub fn find(
        text: &str,
        file_name: &str,
        directives: Option<&Directives>,
        moved: Option<&Moved>,
    ) -> Self {
        let mut names = Self::default();
        for unbound in find(text, file_name) {
            let covering =
                directives.and_then(|directives| directives.covering(unbound.range.start));
            match covering {
                Some(directive) if !moved.is_some_and(|moved| moved.moves(directive)) => {
                    if directive.expects_error && !names.expected.contains(&directive.range) {
                        names.expected.push(directive.range.clone());
                    }
                }
                _ => names.unbound.push(unbound),
            }
        }
        names
    }
}

#[allow(
    dead_code,
    reason = "the command line reports these; the editor has the server report them on the names respelled"
)]
impl Names {
    /// Whether the server reports this, with code `code` on `range`, on
    /// one of the names instead of what the stock compiler does: it calls a
    /// helper a value used as a type, or `__tsover` a namespace, or finds an
    /// `@ts-expect-error` unused that hides one.
    pub fn replace(&self, code: i64, range: &Range<u32>) -> bool {
        const VALUE_USED_AS_TYPE: i64 = 2749;
        const NAMESPACE_USED_AS_TYPE: i64 = 2709;
        const UNUSED_EXPECT_ERROR: i64 = 2578;
        match code {
            VALUE_USED_AS_TYPE | NAMESPACE_USED_AS_TYPE => self
                .unbound
                .iter()
                .any(|unbound| unbound.replaces && unbound.range == *range),
            UNUSED_EXPECT_ERROR => self.expected.contains(range),
            _ => false,
        }
    }
}

/// Whether the compiler behind the editor declares a global of this name
/// and the stock one does not.
pub fn is_declared_by_tsover(name: &str) -> bool {
    name == SCAFFOLDING_PREFIX
        || name == "__tsover__enabled"
        || Operator::from_helper(name).is_some()
}

/// What the stock compiler reports on the mentions of such names in `text`
/// that no declaration of the file binds, in the order they are written.
fn find(text: &str, file_name: &str) -> Vec<Unbound> {
    if !text.contains(SCAFFOLDING_PREFIX) {
        return Vec::new();
    }
    let Ok(source_type) = SourceType::from_path(file_name) else {
        return Vec::new();
    };
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
    if parsed.fatal_error {
        return Vec::new();
    }
    let scoping = SemanticBuilder::new()
        .build(&parsed.program)
        .semantic
        .into_scoping();
    let mut finder = Finder {
        scoping: &scoping,
        found: Vec::new(),
    };
    finder.visit_program(&parsed.program);
    finder.found.sort_by_key(|unbound| unbound.range.start);
    finder.found
}

struct Finder<'s> {
    scoping: &'s Scoping,
    found: Vec<Unbound>,
}

impl Finder<'_> {
    /// Whether a name only tsover declares is mentioned and nothing in the
    /// file declares it.
    fn unbound(&self, identifier: &IdentifierReference<'_>) -> bool {
        is_declared_by_tsover(&identifier.name) && self.is_global(identifier)
    }

    fn is_global(&self, identifier: &IdentifierReference<'_>) -> bool {
        identifier
            .reference_id
            .get()
            .is_none_or(|reference| self.scoping.get_reference(reference).symbol_id().is_none())
    }

    fn is_global_this(&self, expression: &Expression<'_>) -> bool {
        match expression.without_parentheses() {
            Expression::Identifier(identifier) => {
                identifier.name == "globalThis" && self.is_global(identifier)
            }
            _ => false,
        }
    }

    fn report(&mut self, range: Range<u32>, code: i64, message: String, replaces: bool) {
        self.found.push(Unbound {
            range,
            code,
            message,
            replaces,
        });
    }

    /// A qualified type name whose first name is the `__tsover` namespace.
    fn qualified(&mut self, name: &TSQualifiedName<'_>) {
        let mut left = &name.left;
        while let TSTypeName::QualifiedName(name) = left {
            left = &name.left;
        }
        if let TSTypeName::IdentifierReference(identifier) = left {
            if self.unbound(identifier) {
                let span = identifier.span;
                let message = format!("Cannot find namespace '{}'.", identifier.name);
                self.report(span.start..span.end, 2503, message, false);
            }
        }
    }

    /// A type named by a type reference or a class's `implements`.
    fn type_name(&mut self, name: &TSTypeName<'_>) {
        match name {
            TSTypeName::IdentifierReference(identifier) if self.unbound(identifier) => {
                let span = identifier.span;
                let message = format!("Cannot find name '{}'.", identifier.name);
                self.report(span.start..span.end, 2304, message, true);
            }
            TSTypeName::QualifiedName(name) => self.qualified(name),
            _ => {}
        }
    }
}

impl<'a> Visit<'a> for Finder<'_> {
    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        if self.unbound(identifier) {
            let span = identifier.span;
            let message = format!("Cannot find name '{}'.", identifier.name);
            self.report(span.start..span.end, 2304, message, false);
        }
    }

    fn visit_ts_type_reference(&mut self, reference: &TSTypeReference<'a>) {
        self.type_name(&reference.type_name);
        if let Some(arguments) = &reference.type_arguments {
            self.visit_ts_type_parameter_instantiation(arguments);
        }
    }

    fn visit_ts_class_implements(&mut self, implements: &TSClassImplements<'a>) {
        self.type_name(&implements.expression);
        if let Some(arguments) = &implements.type_arguments {
            self.visit_ts_type_parameter_instantiation(arguments);
        }
    }

    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        if self.is_global_this(&member.object) && is_declared_by_tsover(&member.property.name) {
            let span = member.property.span;
            let message = "Element implicitly has an 'any' type because type 'typeof globalThis' has no index signature.";
            self.report(span.start..span.end, 7017, message.to_string(), false);
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_computed_member_expression(&mut self, member: &ComputedMemberExpression<'a>) {
        let key = match &member.expression {
            Expression::StringLiteral(key) => key.value.as_str(),
            _ => None,
        };
        if let Some(key) = key {
            if self.is_global_this(&member.object) && is_declared_by_tsover(key) {
                let span = member.span();
                let message = format!(
                    "Element implicitly has an 'any' type because expression of type '\"{0}\"' can't be used to index type 'typeof globalThis'.\n  Property '{0}' does not exist on type 'typeof globalThis'.",
                    key
                );
                self.report(span.start..span.end, 7053, message, false);
            }
        }
        walk::walk_computed_member_expression(self, member);
    }
}

/// Where `text` spells the names only tsover declares that the compiler
/// behind the editor would take for its own declarations, in order: names
/// nothing in the file declares, and properties so named, of the global
/// object or of anything else where the file declares no property or name
/// of its own so spelled: `globalThis.__tsover_add`, `g.__tsover_add`,
/// `typeof globalThis.__tsover_add` or `window['__tsover_add']`, a key's
/// text without its quotes. Spelled otherwise in what that compiler is
/// given, they are reported, or not, as the stock compiler reports them,
/// in whatever the project's options say. A shorthand `{ __tsover_add }`
/// is spelled otherwise as a whole, and so are the accesses to it. A text
/// that does not parse is read by its tokens ([`spelled_tokens`]).
pub fn spellings(text: &str, file_name: &str) -> Vec<Range<u32>> {
    if !text.contains(SCAFFOLDING_PREFIX) {
        return Vec::new();
    }
    let Ok(source_type) = SourceType::from_path(file_name) else {
        return Vec::new();
    };
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
    if parsed.fatal_error {
        return spelled_tokens(text);
    }
    let scoping = SemanticBuilder::new()
        .build(&parsed.program)
        .semantic
        .into_scoping();
    let finder = Finder {
        scoping: &scoping,
        found: Vec::new(),
    };
    let mut declared = Declared {
        finder: &finder,
        names: scoping
            .symbol_names()
            .filter(|name| is_declared_by_tsover(name))
            .map(str::to_string)
            .collect(),
    };
    declared.visit_program(&parsed.program);
    let mut spelled = Spelled {
        declared: declared.names,
        finder,
        found: Vec::new(),
    };
    spelled.visit_program(&parsed.program);
    spelled.found.sort_by_key(|range| range.start);
    spelled.found
}

/// The names only tsover declares that a file declares too, as a name or
/// as a property: then its properties so named are the file's.
struct Declared<'f, 's> {
    finder: &'f Finder<'s>,
    names: HashSet<String>,
}

impl Declared<'_, '_> {
    fn declares(&mut self, name: Option<&str>) {
        if let Some(name) = name.filter(|name| is_declared_by_tsover(name)) {
            self.names.insert(name.to_string());
        }
    }
}

impl<'a> Visit<'a> for Declared<'_, '_> {
    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        // A shorthand for a name nothing declares is spelled otherwise whole.
        let spelled = match &property.value {
            Expression::Identifier(value) if property.shorthand => self.finder.unbound(value),
            _ => false,
        };
        if !spelled {
            let name = property.key.static_name();
            self.declares(name.as_ref().and_then(|name| name.as_str()));
        }
        walk::walk_object_property(self, property);
    }

    fn visit_class_element(&mut self, element: &ClassElement<'a>) {
        let name = element.static_name();
        self.declares(name.as_ref().and_then(|name| name.as_str()));
        walk::walk_class_element(self, element);
    }

    fn visit_ts_property_signature(&mut self, signature: &TSPropertySignature<'a>) {
        let name = signature.key.static_name();
        self.declares(name.as_ref().and_then(|name| name.as_str()));
        walk::walk_ts_property_signature(self, signature);
    }

    fn visit_ts_method_signature(&mut self, signature: &TSMethodSignature<'a>) {
        let name = signature.key.static_name();
        self.declares(name.as_ref().and_then(|name| name.as_str()));
        walk::walk_ts_method_signature(self, signature);
    }

    fn visit_ts_enum_member(&mut self, member: &TSEnumMember<'a>) {
        self.declares(member.id.static_name().as_str());
        walk::walk_ts_enum_member(self, member);
    }
}

/// What [`spellings`] finds.
struct Spelled<'s> {
    finder: Finder<'s>,
    /// The names the file declares as its own ([`Declared`]).
    declared: HashSet<String>,
    found: Vec<Range<u32>>,
}

impl Spelled<'_> {
    /// Whether an expression is the global object by a global's name.
    fn is_global_object(&self, expression: &Expression<'_>) -> bool {
        match expression.without_parentheses() {
            Expression::Identifier(identifier) => {
                matches!(identifier.name.as_str(), "globalThis" | "window" | "self")
                    && self.finder.is_global(identifier)
            }
            _ => false,
        }
    }

    /// Whether a property `name` of `object` is tsover's: of the global
    /// object, or of anything where the file declares no such name.
    fn is_tsovers(&self, object: Option<&Expression<'_>>, name: &str) -> bool {
        is_declared_by_tsover(name)
            && (object.is_some_and(|object| self.is_global_object(object))
                || !self.declared.contains(name))
    }
}

impl<'a> Visit<'a> for Spelled<'_> {
    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        if self.finder.unbound(identifier) {
            self.found.push(identifier.span.start..identifier.span.end);
        }
    }

    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        if self.is_tsovers(Some(&member.object), &member.property.name) {
            self.found
                .push(member.property.span.start..member.property.span.end);
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_computed_member_expression(&mut self, member: &ComputedMemberExpression<'a>) {
        // A key's text, without its quotes or backticks.
        let key = match &member.expression {
            Expression::StringLiteral(key) => key
                .value
                .as_str()
                .map(|value| (value, key.span.start + 1..key.span.end - 1)),
            Expression::TemplateLiteral(key) if key.expressions.is_empty() => key
                .quasis
                .first()
                .map(|quasi| (quasi.value.raw.as_str(), quasi.span.start..quasi.span.end)),
            _ => None,
        };
        if let Some((name, range)) = key {
            let whole = range.end - range.start == name.len() as u32;
            if whole && self.is_tsovers(Some(&member.object), name) {
                self.found.push(range);
            }
        }
        walk::walk_computed_member_expression(self, member);
    }

    fn visit_ts_qualified_name(&mut self, name: &TSQualifiedName<'a>) {
        let global = match &name.left {
            TSTypeName::IdentifierReference(left) => {
                matches!(left.name.as_str(), "globalThis" | "window" | "self")
                    && self.finder.is_global(left)
            }
            _ => false,
        };
        if is_declared_by_tsover(&name.right.name)
            && (global || !self.declared.contains(name.right.name.as_str()))
        {
            self.found.push(name.right.span.start..name.right.span.end);
        }
        walk::walk_ts_qualified_name(self, name);
    }
}

/// [`spellings`] of a text that does not parse, by its tokens: the names
/// only tsover declares where they can only be a value or a type, after an
/// operator, `return` and the like, unless the file may declare them
/// somewhere: after what declares a name, or where a parameter or a
/// destructured name could be, as after `(` or `,`, which only parsing
/// could tell from a value.
fn spelled_tokens(text: &str) -> Vec<Range<u32>> {
    const DECLARING: [&str; 15] = [
        "let",
        "const",
        "var",
        "using",
        "function",
        "class",
        "interface",
        "type",
        "enum",
        "namespace",
        "module",
        "import",
        "as",
        "infer",
        "declare",
    ];
    const BEFORE_A_VALUE: [&str; 13] = [
        "=",
        "return",
        "typeof",
        "void",
        "await",
        "yield",
        "new",
        "throw",
        "case",
        "delete",
        "in",
        "of",
        "instanceof",
    ];
    let tokens = tokens(text);
    let mut declared = HashSet::new();
    let mut found = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let name = &text[token.clone()];
        if !is_declared_by_tsover(name) {
            continue;
        }
        let before = index
            .checked_sub(1)
            .map_or("", |before| &text[tokens[before].clone()]);
        let after = tokens
            .get(index + 1)
            .map_or("", |after| &text[after.clone()]);
        let may_declare = matches!(before, "(" | "," | "{" | "[" | "<" | "...");
        if DECLARING.contains(&before) || may_declare || after == "=>" {
            declared.insert(name);
        }
        let operator = !before.is_empty()
            && before.chars().all(|ch| "=+-*/%!~&|^?:<>".contains(ch))
            && before != "?."
            && !before.ends_with("=>");
        if operator || BEFORE_A_VALUE.contains(&before) {
            found.push(token.clone());
        }
    }
    found.retain(|token| !declared.contains(&text[token.clone()]));
    found
        .into_iter()
        .map(|token| token.start as u32..token.end as u32)
        .collect()
}

/// The tokens of `text` that matter to [`spelled_tokens`], roughly: names
/// and runs of punctuation, with comments, strings and templates skipped.
fn tokens(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let is_name =
        |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80;
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let rest = &text[index..];
        if rest.starts_with("//") {
            index += rest.find(['\n', '\r']).unwrap_or(rest.len());
        } else if let Some(comment) = rest.strip_prefix("/*") {
            index += comment.find("*/").map_or(rest.len(), |end| end + 4);
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            // To the closing quote, past escapes; a template's substitutions
            // are skipped with it.
            let mut end = index + 1;
            while end < bytes.len() && bytes[end] != byte {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            index = (end + 1).min(bytes.len());
        } else if is_name(byte) {
            let start = index;
            while index < bytes.len() && is_name(bytes[index]) {
                index += 1;
            }
            tokens.push(start..index);
        } else if byte.is_ascii_whitespace() {
            index += 1;
        } else {
            let start = index;
            let single = matches!(byte, b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',' | b';');
            index += 1;
            while !single && index < bytes.len() && b"=+-*/%!~&|^?:<>.".contains(&bytes[index]) {
                index += 1;
            }
            tokens.push(start..index);
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<(&str, i64, bool)> {
        find(text, "test.ts")
            .into_iter()
            .map(|unbound| {
                let range = unbound.range.start as usize..unbound.range.end as usize;
                (&text[range], unbound.code, unbound.replaces)
            })
            .collect()
    }

    #[test]
    fn mentions_of_names_only_tsover_declares_are_reported_as_stock_reports_them() {
        let text = "\
            export const a = __tsover_add;\n\
            export const b = (globalThis)?.__tsover_sub;\n\
            export const c = globalThis['__tsover'];\n\
            export let d: __tsover.Skip<number>;\n\
            export let e: typeof __tsover.any;\n\
            export let f: __tsover_mul;\n\
            class T implements __tsover.Skip {}\n\
            export const g = typeof __tsover__enabled;\n";
        assert_eq!(
            found(text),
            [
                ("__tsover_add", 2304, false),
                ("__tsover_sub", 7017, false),
                ("globalThis['__tsover']", 7053, false),
                ("__tsover", 2503, false),
                ("__tsover", 2304, false),
                ("__tsover_mul", 2304, true),
                ("__tsover", 2503, false),
                ("__tsover__enabled", 2304, false),
            ]
        );
    }

    #[test]
    fn names_the_file_declares_or_that_are_not_tsovers_are_left() {
        let text = "\
            export function f(__tsover_add: number) { return __tsover_add; }\n\
            export const o = { __tsover_add: 1 }.__tsover_add;\n\
            export const t = __tsover_test + __tsover_w;\n\
            const globalThis = { __tsover_add: 1 };\n\
            export const g = globalThis.__tsover_add;\n";
        assert_eq!(found(text), []);
    }

    #[test]
    fn spellings_are_where_the_names_and_the_global_objects_properties_are() {
        let text = "\
            export const a = __tsover_add + (window).__tsover_sub;\n\
            export const b = self['__tsover'] ?? globalThis.__tsover__enabled;\n\
            class T implements __tsover.Skip {}\n\
            export let c: typeof __tsover_mul;\n\
            export const d = { __tsover_add: 1 }.__tsover_add;\n\
            export function f(window: { __tsover_div: 1 }) { return window.__tsover_div; }\n";
        let spelled: Vec<_> = spellings(text, "test.ts")
            .into_iter()
            .map(|range| &text[range.start as usize..range.end as usize])
            .collect();
        assert_eq!(
            spelled,
            [
                "__tsover_add",
                "__tsover_sub",
                "__tsover",
                "__tsover__enabled",
                "__tsover",
                "__tsover_mul"
            ]
        );
    }

    #[test]
    fn properties_so_named_are_spelled_where_the_file_declares_none() {
        let spelled = |text: &str| -> Vec<String> {
            spellings(text, "test.ts")
                .into_iter()
                .map(|range| text[range.start as usize..range.end as usize].to_string())
                .collect()
        };
        let text = "\
            const g = globalThis;\n\
            export const q = g?.__tsover_add;\n\
            export type A = typeof globalThis.__tsover_sub;\n\
            export const k = globalThis[`__tsover_mul`];\n\
            const o = { __tsover_div };\n\
            o.__tsover_div;\n";
        assert_eq!(
            spelled(text),
            [
                "__tsover_add",
                "__tsover_sub",
                "__tsover_mul",
                "__tsover_div",
                "__tsover_div"
            ]
        );
        // The file's own, as a property or a name.
        for text in [
            "class C { __tsover_add = 1 }\nnew C().__tsover_add;\n",
            "namespace N { export const __tsover_add = 1; }\nN.__tsover_add;\n",
            "const __tsover_add = 1;\nconst o = { __tsover_add };\no.__tsover_add;\n",
        ] {
            assert_eq!(spelled(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn names_in_a_text_that_does_not_parse_are_spelled_by_their_tokens() {
        let spelled = |text: &str| -> Vec<String> {
            spellings(text, "test.ts")
                .into_iter()
                .map(|range| text[range.start as usize..range.end as usize].to_string())
                .collect()
        };
        assert_eq!(
            spelled("export const q=__tsover_add;\nlet t: __tsover_sub;\nconst b ="),
            ["__tsover_add", "__tsover_sub"]
        );
        for text in [
            "function f(__tsover_add) { return __tsover_add; }\nconst b =",
            "const s = '= __tsover_add'; // = __tsover_add\nconst b =",
            "let __tsover_add = 1;\nexport const q = __tsover_add;\nconst b =",
        ] {
            assert_eq!(spelled(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn a_directive_the_server_applies_hides_a_name_and_counts_as_used() {
        let text = "// @ts-expect-error\nexport const a = __tsover_add;\n// @ts-ignore\nexport const b = __tsover_sub;\nexport const c = __tsover_mul;\n";
        let directives = Directives::of(text, "test.ts");
        let names = Names::find(text, "test.ts", directives.as_ref(), None);
        let unbound: Vec<_> = names
            .unbound
            .iter()
            .map(|unbound| &text[unbound.range.start as usize..unbound.range.end as usize])
            .collect();
        assert_eq!(unbound, ["__tsover_mul"]);
        assert_eq!(names.expected, vec![Range { start: 0, end: 19 }]);
    }
}
