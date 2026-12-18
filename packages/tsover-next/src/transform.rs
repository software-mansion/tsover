//! Rewrites overloadable operators inside `'use tsover'` / `'use gpu'` scopes
//! into calls the stock TypeScript checker can resolve.
//!
//! The rewrite is purely syntactic. It never adds or removes a line break, and
//! every edit is recorded in a [`SpanMap`] so positions can be translated in
//! both directions.

use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, BinaryExpression, Directive, Expression, FunctionBody,
    Program, TSEnumMember,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator};

use crate::mapping::{EditKind, Segment, SpanMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Text for the type checker. Rewrites both `'use tsover'` and `'use gpu'`
    /// scopes and adds erasable type annotations that steer inference.
    Check,
    /// Text to run. Rewrites `'use tsover'` scopes only, since `'use gpu'`
    /// functions are compiled by TypeGPU's own tooling, and adds nothing else.
    Runtime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operator {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Mod,
}

impl Operator {
    /// The global function `tsover-runtime` installs for this operator.
    pub fn helper(self) -> &'static str {
        match self {
            Operator::Add => "__tsover_add",
            Operator::Sub => "__tsover_sub",
            Operator::Mul => "__tsover_mul",
            Operator::Div => "__tsover_div",
            Operator::Pow => "__tsover_pow",
            Operator::Mod => "__tsover_mod",
        }
    }

    pub fn token(self) -> &'static str {
        match self {
            Operator::Add => "+",
            Operator::Sub => "-",
            Operator::Mul => "*",
            Operator::Div => "/",
            Operator::Pow => "**",
            Operator::Mod => "%",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        Some(match token.trim_end_matches('=') {
            "+" => Operator::Add,
            "-" => Operator::Sub,
            "*" => Operator::Mul,
            "/" => Operator::Div,
            "**" => Operator::Pow,
            "%" => Operator::Mod,
            _ => return None,
        })
    }

    fn from_binary(operator: BinaryOperator) -> Option<Self> {
        Some(match operator {
            BinaryOperator::Addition => Operator::Add,
            BinaryOperator::Subtraction => Operator::Sub,
            BinaryOperator::Multiplication => Operator::Mul,
            BinaryOperator::Division => Operator::Div,
            BinaryOperator::Exponential => Operator::Pow,
            BinaryOperator::Remainder => Operator::Mod,
            _ => return None,
        })
    }

    fn from_assignment(operator: AssignmentOperator) -> Option<Self> {
        Some(match operator {
            AssignmentOperator::Addition => Operator::Add,
            AssignmentOperator::Subtraction => Operator::Sub,
            AssignmentOperator::Multiplication => Operator::Mul,
            AssignmentOperator::Division => Operator::Div,
            AssignmentOperator::Exponential => Operator::Pow,
            AssignmentOperator::Remainder => Operator::Mod,
            _ => return None,
        })
    }
}

/// An operator expression, located in the original text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorSite {
    pub operator: Operator,
    /// `a += b` rather than `a + b`.
    pub compound: bool,
    pub expression: Range<u32>,
    pub left: Range<u32>,
    /// The operator token itself, e.g. `+` or `**=`.
    pub token: Range<u32>,
    pub right: Range<u32>,
}

/// An operator the transform rewrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rewrite {
    pub site: OperatorSite,
    /// Where the name the result is read from ended up in the virtual text.
    /// In check mode that is the trailing `.__tsover_add()`, otherwise the
    /// helper call itself. Hovering the operator is answered from here.
    pub helper: Range<u32>,
    /// Where the name of the called helper ended up in the virtual text.
    pub callee: Range<u32>,
}

#[derive(Clone, Debug)]
pub struct Transformed {
    pub text: String,
    pub map: SpanMap,
    pub rewrites: Vec<Rewrite>,
}

impl Transformed {
    /// The rewrite whose operator token covers `original` offset, if any.
    pub fn rewrite_at_token(&self, original: u32) -> Option<&Rewrite> {
        self.rewrites.iter().find(|rewrite| {
            rewrite.site.token.start <= original && original < rewrite.site.token.end
        })
    }

    /// The innermost rewrite whose right operand starts at `original`.
    pub fn rewrite_with_right_operand_at(&self, original: u32) -> Option<&Rewrite> {
        self.rewrites
            .iter()
            .filter(|rewrite| rewrite.site.right.start == original)
            .min_by_key(|rewrite| rewrite.site.expression.end - rewrite.site.expression.start)
    }
}

/// Cheap test for whether a file can contain an operator scope at all, so the
/// vast majority of files never reach the parser.
pub fn may_contain_scope(source: &str) -> bool {
    source.contains("use tsover") || source.contains("use gpu")
}

/// File kinds the rewrite applies to. Declaration files have no expressions,
/// and JavaScript files cannot carry the erasable annotations check mode adds.
pub fn is_supported_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts") {
        return false;
    }
    [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Rewrites `source`, or returns `None` when there is nothing to rewrite.
pub fn transform(source: &str, file_name: &str, mode: Mode) -> Option<Transformed> {
    if !may_contain_scope(source) || !is_supported_file(file_name) {
        return None;
    }
    let collected = collect(source, file_name, Some(mode))?;
    if collected.edits.is_empty() {
        return None;
    }
    Some(apply(source, collected))
}

/// Finds the overloadable operators that are *not* inside an operator scope.
/// These are left untouched; the list only exists so diagnostics the compiler
/// reports on them can be explained.
pub fn operators_outside_scopes(source: &str, file_name: &str) -> Vec<OperatorSite> {
    if !is_supported_file(file_name) {
        return Vec::new();
    }
    collect(source, file_name, None)
        .map(|collected| collected.outside)
        .unwrap_or_default()
}

struct Edit {
    position: u32,
    delete: u32,
    kind: EditKind,
    text: EditText,
    sequence: u32,
}

enum EditText {
    Text(String),
    /// `prefix`, then a copy of the already-rewritten assignment target,
    /// then `suffix`.
    Duplicate {
        prefix: String,
        target: u32,
        suffix: String,
    },
    /// Marks where an assignment target begins in the output.
    Mark(u32),
}

/// A name inserted by an edit: its offset inside the edit's text, and the
/// edit's sequence number.
#[derive(Clone, Copy, Default)]
struct Inserted {
    offset: u32,
    sequence: u32,
}

struct PendingRewrite {
    site: OperatorSite,
    callee: Inserted,
    /// The trailing member read in check mode.
    member: Option<Inserted>,
}

struct Collected {
    edits: Vec<Edit>,
    rewrites: Vec<PendingRewrite>,
    outside: Vec<OperatorSite>,
}

fn collect(source: &str, file_name: &str, mode: Option<Mode>) -> Option<Collected> {
    let source_type = SourceType::from_path(file_name).ok()?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error {
        // Leave broken files alone; the compiler reports the syntax error on
        // the text the user actually wrote.
        return None;
    }
    let mut collector = Collector {
        source,
        mode,
        tsover_depth: 0,
        gpu_depth: 0,
        constant_depth: 0,
        sequence: 0,
        targets: 0,
        collected: Collected {
            edits: Vec::new(),
            rewrites: Vec::new(),
            outside: Vec::new(),
        },
    };
    collector.visit_program(&parsed.program);
    Some(collector.collected)
}

struct Collector<'s> {
    source: &'s str,
    /// `None` collects operators outside scopes instead of rewriting.
    mode: Option<Mode>,
    tsover_depth: u32,
    gpu_depth: u32,
    /// Inside an expression that must stay a compile-time constant.
    constant_depth: u32,
    sequence: u32,
    targets: u32,
    collected: Collected,
}

fn directive_scopes(directives: &[Directive<'_>]) -> (u32, u32) {
    let mut tsover = 0;
    let mut gpu = 0;
    for directive in directives {
        match directive.directive.as_str() {
            "use tsover" => tsover = 1,
            "use gpu" => gpu = 1,
            _ => {}
        }
    }
    (tsover, gpu)
}

fn strip_parentheses<'e, 'a>(mut expression: &'e Expression<'a>) -> &'e Expression<'a> {
    while let Expression::ParenthesizedExpression(inner) = expression {
        expression = &inner.expression;
    }
    expression
}

/// References the checker narrows by control flow. Annotating them with
/// `satisfies unknown` gives them a non-generic contextual type, which makes
/// the checker substitute a type parameter's union constraint and apply the
/// current narrowing, just like the patched checker did for operands.
fn is_reference(expression: &Expression<'_>) -> bool {
    matches!(
        strip_parentheses(expression),
        Expression::Identifier(_)
            | Expression::StaticMemberExpression(_)
            | Expression::ComputedMemberExpression(_)
            | Expression::PrivateFieldExpression(_)
    )
}

/// Reads that yield the same value when evaluated twice in a row.
fn is_stable_reference(expression: &Expression<'_>) -> bool {
    match strip_parentheses(expression) {
        Expression::Identifier(_) | Expression::ThisExpression(_) => true,
        Expression::StaticMemberExpression(member) => {
            !member.optional && is_stable_reference(&member.object)
        }
        _ => false,
    }
}

impl<'s> Collector<'s> {
    fn in_scope(&self) -> bool {
        match self.mode {
            Some(Mode::Check) | None => self.tsover_depth > 0 || self.gpu_depth > 0,
            Some(Mode::Runtime) => self.tsover_depth > 0 && self.gpu_depth == 0,
        }
    }

    fn text(&self, span: Span) -> &'s str {
        &self.source[span.start as usize..span.end as usize]
    }

    fn push(&mut self, position: u32, delete: u32, kind: EditKind, text: EditText) {
        self.sequence += 1;
        self.collected.edits.push(Edit {
            position,
            delete,
            kind,
            text,
            sequence: self.sequence,
        });
    }

    /// Locates the operator token between two operands, skipping comments.
    fn find_token(&self, from: u32, to: u32, token: &str) -> Option<Range<u32>> {
        let bytes = self.source.as_bytes();
        let mut index = from as usize;
        let end = to as usize;
        while index < end {
            let byte = bytes[index];
            if byte.is_ascii_whitespace() {
                index += 1;
            } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
                while index < end && bytes[index] != b'\n' {
                    index += 1;
                }
            } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                index += 2;
                while index + 1 < end && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                    index += 1;
                }
                index += 2;
            } else if self.source[index..end].starts_with(token) {
                return Some(index as u32..(index + token.len()) as u32);
            } else if !byte.is_ascii() {
                // Unicode whitespace between operands.
                index += 1;
            } else {
                return None;
            }
        }
        None
    }

    fn operand_suffix(&self, operand: &Expression<'_>, close: bool) -> String {
        let mut suffix = String::new();
        if self.mode == Some(Mode::Check) && is_reference(operand) {
            suffix.push_str(" satisfies unknown");
        }
        if close {
            suffix.push(')');
        }
        suffix
    }

    /// Closes the helper call after the right operand. In check mode the
    /// result is then read from a member named like the helper: reading a
    /// member is what makes the checker resolve operands typed by a type
    /// parameter through their constraint (see `globals.d.ts`).
    fn close_call(&mut self, right: &Expression<'_>, operator: Operator, rewrite: usize) {
        let mut suffix = self.operand_suffix(right, true);
        if self.mode == Some(Mode::Check) {
            let offset = suffix.len() as u32 + 1;
            suffix.push('.');
            suffix.push_str(operator.helper());
            suffix.push_str("()");
            self.push(
                right.span().end,
                0,
                EditKind::Suffix,
                EditText::Text(suffix),
            );
            self.collected.rewrites[rewrite].member = Some(Inserted {
                offset,
                sequence: self.sequence,
            });
        } else {
            self.push(
                right.span().end,
                0,
                EditKind::Suffix,
                EditText::Text(suffix),
            );
        }
    }

    fn binary(&mut self, expression: &BinaryExpression<'_>, operator: Operator) {
        let left = expression.left.span();
        let right = expression.right.span();
        let Some(token) = self.find_token(left.end, right.start, operator.token()) else {
            return;
        };
        let site = OperatorSite {
            operator,
            compound: false,
            expression: expression.span.start..expression.span.end,
            left: left.start..left.end,
            token: token.clone(),
            right: right.start..right.end,
        };
        if self.constant_depth > 0 {
            return;
        }
        if !self.in_scope() {
            self.collected.outside.push(site);
            return;
        }
        let Some(mode) = self.mode else { return };

        // `v * v` reads one value twice, so only matching pairs can occur.
        let same = mode == Mode::Check
            && is_stable_reference(&expression.left)
            && is_stable_reference(&expression.right)
            && self.text(strip_parentheses(&expression.left).span())
                == self.text(strip_parentheses(&expression.right).span());
        let (prefix, helper_offset) = if same {
            (
                format!(
                    "({} as __tsover.Same<\"{}\">)(",
                    operator.helper(),
                    operator.token()
                ),
                1,
            )
        } else {
            (format!("{}(", operator.helper()), 0)
        };

        let rewrite_index = self.collected.rewrites.len();
        self.push(
            expression.span.start,
            0,
            EditKind::Prefix,
            EditText::Text(prefix),
        );
        self.collected.rewrites.push(PendingRewrite {
            site,
            callee: Inserted {
                offset: helper_offset,
                sequence: self.sequence,
            },
            member: None,
        });

        let left_suffix = self.operand_suffix(&expression.left, false);
        if !left_suffix.is_empty() {
            self.push(left.end, 0, EditKind::Suffix, EditText::Text(left_suffix));
        }
        self.push(
            token.start,
            token.end - token.start,
            EditKind::Replace,
            EditText::Text(",".to_string()),
        );
        self.close_call(&expression.right, operator, rewrite_index);
    }

    fn assignment(&mut self, expression: &AssignmentExpression<'_>, operator: Operator) {
        // Only plain references are duplicated; anything fancier is left to
        // the compiler's builtin handling.
        if !matches!(
            expression.left,
            AssignmentTarget::AssignmentTargetIdentifier(_)
                | AssignmentTarget::StaticMemberExpression(_)
                | AssignmentTarget::ComputedMemberExpression(_)
                | AssignmentTarget::PrivateFieldExpression(_)
        ) {
            return;
        }
        let left = expression.left.span();
        let right = expression.right.span();
        let token_text = format!("{}=", operator.token());
        let Some(token) = self.find_token(left.end, right.start, &token_text) else {
            return;
        };
        let site = OperatorSite {
            operator,
            compound: true,
            expression: expression.span.start..expression.span.end,
            left: left.start..left.end,
            token: token.clone(),
            right: right.start..right.end,
        };
        if self.constant_depth > 0 {
            return;
        }
        if !self.in_scope() {
            self.collected.outside.push(site);
            return;
        }
        let Some(mode) = self.mode else { return };

        // `a += b` becomes `a = __tsover_add(a, b)`.
        self.targets += 1;
        let target = self.targets;
        self.push(left.start, 0, EditKind::Prefix, EditText::Mark(target));

        let prefix = format!(" = {}(", operator.helper());
        let helper_offset = 3;
        let suffix = if mode == Mode::Check {
            " satisfies unknown".to_string()
        } else {
            String::new()
        };
        let rewrite_index = self.collected.rewrites.len();
        self.push(
            left.end,
            0,
            EditKind::Suffix,
            EditText::Duplicate {
                prefix,
                target,
                suffix,
            },
        );
        self.collected.rewrites.push(PendingRewrite {
            site,
            callee: Inserted {
                offset: helper_offset,
                sequence: self.sequence,
            },
            member: None,
        });
        self.push(
            token.start,
            token.end - token.start,
            EditKind::Replace,
            EditText::Text(",".to_string()),
        );
        self.close_call(&expression.right, operator, rewrite_index);
    }
}

impl<'a> Visit<'a> for Collector<'_> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let (tsover, gpu) = directive_scopes(&program.directives);
        self.tsover_depth += tsover;
        self.gpu_depth += gpu;
        walk::walk_program(self, program);
        self.tsover_depth -= tsover;
        self.gpu_depth -= gpu;
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let (tsover, gpu) = directive_scopes(&body.directives);
        self.tsover_depth += tsover;
        self.gpu_depth += gpu;
        walk::walk_function_body(self, body);
        self.tsover_depth -= tsover;
        self.gpu_depth -= gpu;
    }

    fn visit_ts_enum_member(&mut self, member: &TSEnumMember<'a>) {
        // Enum initializers must remain constant expressions.
        self.constant_depth += 1;
        walk::walk_ts_enum_member(self, member);
        self.constant_depth -= 1;
    }

    fn visit_binary_expression(&mut self, expression: &BinaryExpression<'a>) {
        // Children first: edits of nested operators must precede their parent's.
        walk::walk_binary_expression(self, expression);
        if let Some(operator) = Operator::from_binary(expression.operator) {
            self.binary(expression, operator);
        }
    }

    fn visit_assignment_expression(&mut self, expression: &AssignmentExpression<'a>) {
        walk::walk_assignment_expression(self, expression);
        if let Some(operator) = Operator::from_assignment(expression.operator) {
            self.assignment(expression, operator);
        }
    }
}

fn kind_rank(edit: &Edit) -> u8 {
    match (&edit.kind, &edit.text) {
        (EditKind::Suffix, _) => 0,
        (EditKind::Replace, _) => 1,
        (EditKind::Prefix, EditText::Mark(_)) => 3,
        (EditKind::Prefix, _) => 2,
    }
}

fn apply(source: &str, collected: Collected) -> Transformed {
    let Collected {
        mut edits,
        rewrites,
        ..
    } = collected;

    // At one offset: trailing text of inner expressions first, then leading
    // text of outer expressions first.
    edits.sort_by(|a, b| {
        a.position
            .cmp(&b.position)
            .then(kind_rank(a).cmp(&kind_rank(b)))
            .then_with(|| match a.kind {
                EditKind::Prefix => b.sequence.cmp(&a.sequence),
                _ => a.sequence.cmp(&b.sequence),
            })
    });

    let mut text = String::with_capacity(source.len() + edits.len() * 16);
    let mut segments = Vec::with_capacity(edits.len());
    let mut marks: Vec<(u32, usize)> = Vec::new();
    let mut inserted_at: Vec<(u32, u32)> = Vec::with_capacity(edits.len());
    let mut cursor = 0usize;

    for edit in &edits {
        let position = edit.position as usize;
        text.push_str(&source[cursor..position]);
        cursor = position + edit.delete as usize;
        let virtual_start = text.len();
        match &edit.text {
            EditText::Text(inserted) => text.push_str(inserted),
            EditText::Duplicate {
                prefix,
                target,
                suffix,
            } => {
                let start = marks
                    .iter()
                    .rev()
                    .find(|(id, _)| id == target)
                    .map(|(_, start)| *start)
                    .unwrap_or(virtual_start);
                let copy = text[start..virtual_start].to_string();
                text.push_str(prefix);
                text.push_str(&copy);
                text.push_str(suffix);
            }
            EditText::Mark(target) => {
                marks.push((*target, virtual_start));
                continue;
            }
        }
        inserted_at.push((edit.sequence, virtual_start as u32));
        segments.push(Segment {
            kind: edit.kind,
            original_start: edit.position,
            original_len: edit.delete,
            virtual_start: virtual_start as u32,
            virtual_len: (text.len() - virtual_start) as u32,
        });
    }
    text.push_str(&source[cursor..]);

    let locate = |inserted: Inserted, len: u32| {
        let start = inserted_at
            .iter()
            .find(|(edit, _)| *edit == inserted.sequence)
            .map(|(_, start)| start + inserted.offset)
            .unwrap_or(0);
        start..start + len
    };
    let rewrites = rewrites
        .into_iter()
        .map(|pending| {
            let len = pending.site.operator.helper().len() as u32;
            let callee = locate(pending.callee, len);
            Rewrite {
                helper: pending
                    .member
                    .map_or_else(|| callee.clone(), |member| locate(member, len)),
                callee,
                site: pending.site,
            }
        })
        .collect();

    Transformed {
        text,
        map: SpanMap::new(segments),
        rewrites,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(source: &str) -> String {
        transform(source, "file.ts", Mode::Check)
            .map(|output| output.text)
            .unwrap_or_else(|| source.to_string())
    }

    fn runtime(source: &str) -> String {
        transform(source, "file.ts", Mode::Runtime)
            .map(|output| output.text)
            .unwrap_or_else(|| source.to_string())
    }

    #[test]
    fn leaves_files_without_a_scope_alone() {
        assert!(transform("const c = a + b;", "file.ts", Mode::Check).is_none());
        assert!(transform("'use tsover'; const c = 1;", "file.ts", Mode::Check).is_none());
    }

    #[test]
    fn rewrites_inside_a_file_level_scope() {
        assert_eq!(
            check("'use tsover';\nconst c = f() + g();"),
            "'use tsover';\nconst c = __tsover_add(f() , g()).__tsover_add();"
        );
    }

    #[test]
    fn rewrites_inside_function_scopes_only() {
        let source = "const x = a + b;\nfunction f() { 'use tsover'; return a + b; }\nconst y = () => { 'use gpu'; return () => a * 2; };";
        assert_eq!(
            check(source),
            "const x = a + b;\nfunction f() { 'use tsover'; return __tsover_add(a satisfies unknown , b satisfies unknown).__tsover_add(); }\nconst y = () => { 'use gpu'; return () => __tsover_mul(a satisfies unknown , 2).__tsover_mul(); };"
        );
    }

    #[test]
    fn runtime_mode_skips_gpu_scopes_and_annotations() {
        let source = "function f() { 'use tsover'; return a + b; }\nfunction g() { 'use gpu'; return a + b; }";
        assert_eq!(
            runtime(source),
            "function f() { 'use tsover'; return __tsover_add(a , b); }\nfunction g() { 'use gpu'; return a + b; }"
        );
        assert_eq!(
            runtime("'use tsover';\nfunction g() { 'use gpu'; return a + b; }"),
            "'use tsover';\nfunction g() { 'use gpu'; return a + b; }"
        );
    }

    #[test]
    fn nests_in_evaluation_order() {
        assert_eq!(
            runtime("'use tsover';\nx = a + b * c - d;"),
            "'use tsover';\nx = __tsover_sub(__tsover_add(a , __tsover_mul(b , c)) , d);"
        );
        assert_eq!(
            runtime("'use tsover';\nx = (a + b) * c ** d;"),
            "'use tsover';\nx = __tsover_mul((__tsover_add(a , b)) , __tsover_pow(c , d));"
        );
    }

    #[test]
    fn keeps_comments_and_line_structure() {
        let source = "'use tsover';\nconst c = a /* plus */ +\n  // the other one\n  b;";
        let output = runtime(source);
        assert_eq!(
            output,
            "'use tsover';\nconst c = __tsover_add(a /* plus */ ,\n  // the other one\n  b);"
        );
        assert_eq!(source.lines().count(), output.lines().count());
    }

    #[test]
    fn does_not_mistake_a_comment_for_division() {
        assert_eq!(
            runtime("'use tsover';\nx = a /* / */ / b;"),
            "'use tsover';\nx = __tsover_div(a /* / */ , b);"
        );
    }

    #[test]
    fn expands_compound_assignment() {
        assert_eq!(
            runtime("'use tsover';\nv += w;"),
            "'use tsover';\nv = __tsover_add(v , w);"
        );
        assert_eq!(
            check("'use tsover';\nthis.p.v **= 2;"),
            "'use tsover';\nthis.p.v = __tsover_pow(this.p.v satisfies unknown , 2).__tsover_pow();"
        );
    }

    #[test]
    fn duplicated_assignment_targets_are_rewritten_too() {
        assert_eq!(
            runtime("'use tsover';\nm[(a + b).x] -= (c);"),
            "'use tsover';\nm[(__tsover_add(a , b)).x] = __tsover_sub(m[(__tsover_add(a , b)).x] , (c));"
        );
    }

    #[test]
    fn marks_two_reads_of_one_reference() {
        assert_eq!(
            check("'use tsover';\nx = v * v;"),
            "'use tsover';\nx = (__tsover_mul as __tsover.Same<\"*\">)(v satisfies unknown , v satisfies unknown).__tsover_mul();"
        );
        assert_eq!(
            check("'use tsover';\nx = a.b + (a.b);"),
            "'use tsover';\nx = (__tsover_add as __tsover.Same<\"+\">)(a.b satisfies unknown , (a.b) satisfies unknown).__tsover_add();"
        );
        // Calls may return something different each time.
        assert_eq!(
            check("'use tsover';\nx = f() * f();"),
            "'use tsover';\nx = __tsover_mul(f() , f()).__tsover_mul();"
        );
    }

    #[test]
    fn leaves_other_operators_and_constant_contexts_alone() {
        let source = "'use tsover';\nenum E { A = 1 + 2 }\nx = a << b | -c; i++; y = +d;";
        assert_eq!(check(source), source);
    }

    #[test]
    fn skips_declaration_and_javascript_files() {
        let source = "'use tsover';\nconst c = a + b;";
        assert!(transform(source, "file.d.ts", Mode::Check).is_none());
        assert!(transform(source, "file.js", Mode::Check).is_none());
        assert!(transform(source, "file.tsx", Mode::Check).is_some());
    }

    #[test]
    fn leaves_unparseable_files_alone() {
        assert!(transform("'use tsover';\nconst = ;;; a + (", "file.ts", Mode::Check).is_none());
    }

    #[test]
    fn records_where_things_went() {
        let source = "'use tsover';\nconst c = a + b;";
        let output = transform(source, "file.ts", Mode::Check).unwrap();
        let rewrite = &output.rewrites[0];
        assert_eq!(
            &source[rewrite.site.token.start as usize..rewrite.site.token.end as usize],
            "+"
        );
        // The operator is answered from the member the result is read from.
        assert_eq!(
            &output.text[rewrite.helper.start as usize..rewrite.helper.end as usize],
            "__tsover_add"
        );
        assert_eq!(&output.text[rewrite.helper.end as usize..], "();");
        assert_eq!(
            &output.text[rewrite.callee.start as usize..rewrite.callee.end as usize],
            "__tsover_add"
        );
        assert!(output.text[rewrite.callee.end as usize..].starts_with("(a satisfies"));
        // Runtime text has no member read.
        let runtime = transform(source, "file.ts", Mode::Runtime).unwrap();
        assert_eq!(runtime.rewrites[0].helper, runtime.rewrites[0].callee);
        let a = source.find("a +").unwrap() as u32;
        let virtual_a = output.map.to_virtual(a);
        assert_eq!(
            &output.text[virtual_a as usize..virtual_a as usize + 1],
            "a"
        );
        let b = source.rfind('b').unwrap() as u32;
        let virtual_b = output.map.to_virtual(b);
        assert_eq!(
            &output.text[virtual_b as usize..virtual_b as usize + 1],
            "b"
        );
        assert_eq!(output.map.to_original(virtual_b), b);
        // The end of the statement maps back to itself.
        let semicolon = source.rfind(';').unwrap() as u32;
        assert_eq!(
            output.map.to_original(output.map.to_virtual(semicolon)),
            semicolon
        );
        assert_eq!(
            output.rewrite_at_token(rewrite.site.token.start),
            Some(rewrite)
        );
    }

    #[test]
    fn finds_operators_outside_scopes() {
        let source = "const x = a + b;\nfunction f() { 'use tsover'; return a - b; }\nv *= 2;";
        let outside = operators_outside_scopes(source, "file.ts");
        let tokens: Vec<&str> = outside
            .iter()
            .map(|site| &source[site.token.start as usize..site.token.end as usize])
            .collect();
        assert_eq!(tokens, ["+", "*="]);
    }
}
