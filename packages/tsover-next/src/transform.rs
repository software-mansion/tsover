//! Rewrites overloadable operators inside `'use tsover'` / `'use gpu'` scopes
//! into calls the stock TypeScript checker can resolve.
//!
//! The rewrite is purely syntactic. It never adds or removes a line break, and
//! every edit is recorded in a [`SpanMap`] so positions can be translated in
//! both directions.

use std::collections::HashMap;
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, BinaryExpression, CallExpression, Directive,
    Expression, FunctionBody, Program, TSEnumMember, TSSatisfiesExpression, TSType,
};
use oxc_ast::AstKind;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator};
use oxc_syntax::precedence::{GetPrecedence, Precedence};

use crate::mapping::{shift_offset, EditKind, Inverse, Segment, SpanMap};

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

// --- Turning rewritten text back into operators -------------------------------

/// What [`try_transform`] made of a source file.
pub enum Outcome {
    Rewritten(Transformed),
    /// Nothing to rewrite.
    Unchanged,
    /// The file does not parse, so it is not known what to rewrite.
    Unparseable,
}

/// Like [`transform`], but tells a file without operator scopes apart from a
/// file that cannot be parsed.
pub fn try_transform(source: &str, file_name: &str, mode: Mode) -> Outcome {
    if !may_contain_scope(source) || !is_supported_file(file_name) {
        return Outcome::Unchanged;
    }
    match collect(source, file_name, Some(mode)) {
        None => Outcome::Unparseable,
        Some(collected) if collected.edits.is_empty() => Outcome::Unchanged,
        Some(collected) => Outcome::Rewritten(apply(source, collected)),
    }
}

impl Transformed {
    /// The rewrite of an edited original, derived from this one without
    /// parsing: the edit replaced `original` with `text`, and must map to a
    /// [clean](SpanMap::is_clean) virtual range. Keeps the rewritten operators
    /// in place while the file does not parse.
    pub fn edited(&self, original: Range<u32>, text: &str) -> Option<Transformed> {
        let virtual_start = self.map.to_virtual(original.start);
        let virtual_end = self.map.to_virtual(original.end).max(virtual_start);
        // The virtual range must stand for exactly the original one. An edit
        // that takes away part of a replaced token, say, maps to an empty
        // virtual range and would leave the map describing text that is gone.
        if !self.map.is_clean(virtual_start, virtual_end)
            || self.map.to_original_range(virtual_start, virtual_end)
                != (original.start, original.end)
            || !self.text.is_char_boundary(virtual_start as usize)
            || !self.text.is_char_boundary(virtual_end as usize)
        {
            return None;
        }
        let virtual_range = virtual_start..virtual_end;
        let new_len = text.len() as u32;
        let mut virtual_text = self.text.clone();
        virtual_text.replace_range(virtual_start as usize..virtual_end as usize, text);
        let shift = |range: &Range<u32>, edit: &Range<u32>| {
            let start = shift_offset(range.start, edit, new_len);
            start..shift_offset(range.end, edit, new_len).max(start)
        };
        let rewrites = self
            .rewrites
            .iter()
            .map(|rewrite| Rewrite {
                site: OperatorSite {
                    operator: rewrite.site.operator,
                    compound: rewrite.site.compound,
                    expression: shift(&rewrite.site.expression, &original),
                    left: shift(&rewrite.site.left, &original),
                    token: shift(&rewrite.site.token, &original),
                    right: shift(&rewrite.site.right, &original),
                },
                helper: shift(&rewrite.helper, &virtual_range),
                callee: shift(&rewrite.callee, &virtual_range),
            })
            .collect();
        Some(Transformed {
            text: virtual_text,
            map: self.map.shifted(original, virtual_range, new_len),
            rewrites,
        })
    }
}

/// Every name the rewrite introduces starts with this.
pub const SCAFFOLDING_PREFIX: &str = "__tsover";
/// The annotation check mode puts on operands.
const OPERAND_ANNOTATION: &str = "satisfies unknown";

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// Whether a name is one the rewrite introduces: a helper, or the
/// `__tsover` namespace. `__tsover_test` is the user's own.
pub fn is_scaffolding_name(name: &str) -> bool {
    name == SCAFFOLDING_PREFIX || Operator::from_helper(name).is_some()
}

/// How much of the rewrite's scaffolding a text contains: names the rewrite
/// introduces and operand annotations, as whole words.
pub fn scaffolding(text: &str) -> usize {
    let bounded = |at: usize, length: usize| {
        !text[..at]
            .chars()
            .next_back()
            .is_some_and(is_identifier_char)
            && !text[at + length..]
                .chars()
                .next()
                .is_some_and(is_identifier_char)
    };
    let mut count = 0;
    for (at, _) in text.match_indices(SCAFFOLDING_PREFIX) {
        if text[..at]
            .chars()
            .next_back()
            .is_some_and(is_identifier_char)
        {
            continue;
        }
        let length = text[at..]
            .find(|ch: char| !is_identifier_char(ch))
            .unwrap_or(text.len() - at);
        if is_scaffolding_name(&text[at..at + length]) {
            count += 1;
        }
    }
    count
        + text
            .match_indices(OPERAND_ANNOTATION)
            .filter(|(at, _)| bounded(*at, OPERAND_ANNOTATION.len()))
            .count()
}

impl Operator {
    pub fn from_helper(name: &str) -> Option<Self> {
        [
            Operator::Add,
            Operator::Sub,
            Operator::Mul,
            Operator::Div,
            Operator::Pow,
            Operator::Mod,
        ]
        .into_iter()
        .find(|operator| operator.helper() == name)
    }

    fn precedence(self) -> Precedence {
        match self {
            Operator::Add | Operator::Sub => Precedence::Add,
            Operator::Mul | Operator::Div | Operator::Mod => Precedence::Multiply,
            Operator::Pow => Precedence::Exponentiation,
        }
    }
}

/// Turns rewritten text back into operator syntax: helper calls become
/// operators again, compound assignments are folded back up, and operand
/// annotations go away. The map relates the result (original side) to
/// `virtual_text` (virtual side).
///
/// `fresh` marks text the compiler wrote rather than the user. There, spacing
/// around a recovered operator is normalised and stray operand annotations
/// are removed. Everywhere else the result is exactly what the user wrote, so
/// `untransform(transform(x)) == x`.
///
/// `scaffold`, when known, marks the text the rewrite inserted. Only helper
/// calls, annotations and expanded compound assignments that start there (or
/// in fresh text) are turned back: `x = x + y` and a `satisfies unknown` the
/// user wrote stay as they are. Without it, every one of them is taken for
/// the rewrite's.
pub fn untransform(
    virtual_text: &str,
    file_name: &str,
    fresh: &[Range<u32>],
    scaffold: Option<&[Range<u32>]>,
) -> Option<Inverse> {
    let source_type = SourceType::from_path(file_name)
        .unwrap_or_else(|_| SourceType::ts())
        .with_typescript(true);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, virtual_text, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return None;
    }
    let mut inverter = Untransformer {
        source: virtual_text,
        fresh,
        scaffold,
        context: HashMap::new(),
        edits: Vec::new(),
    };
    inverter.visit_program(&parsed.program);
    let mut edits = inverter.edits;
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));

    let mut text = String::with_capacity(virtual_text.len());
    let mut segments = Vec::with_capacity(edits.len());
    let mut cursor = 0usize;
    for edit in edits {
        let (start, end) = (edit.range.start as usize, edit.range.end as usize);
        if start < cursor {
            return None;
        }
        text.push_str(&virtual_text[cursor..start]);
        segments.push(Segment {
            kind: edit.kind,
            original_start: text.len() as u32,
            original_len: edit.text.len() as u32,
            virtual_start: edit.range.start,
            virtual_len: edit.range.end - edit.range.start,
        });
        text.push_str(&edit.text);
        cursor = end;
    }
    text.push_str(&virtual_text[cursor..]);
    Some(Inverse {
        text,
        map: SpanMap::new(segments),
    })
}

/// What a parent requires of a child expression, so an operator put in the
/// place of a call keeps its meaning.
#[derive(Clone, Copy)]
enum Slot {
    /// Only a primary expression fits, like the object of `x.y`.
    Primary,
    /// An operand of a binary operator with this precedence.
    Operand { precedence: Precedence, left: bool },
}

struct UntransformEdit {
    range: Range<u32>,
    text: String,
    kind: EditKind,
}

struct Untransformer<'s> {
    source: &'s str,
    fresh: &'s [Range<u32>],
    scaffold: Option<&'s [Range<u32>]>,
    /// Requirements of parents, by the span of the child.
    context: HashMap<(u32, u32), Slot>,
    edits: Vec<UntransformEdit>,
}

/// The helper a call invokes, if it is one: `__tsover_add(...)` or
/// `(__tsover_add as __tsover.Same<"+">)(...)`, and where its name starts.
fn helper_of(call: &CallExpression<'_>) -> Option<(Operator, u32)> {
    let mut callee = &call.callee;
    loop {
        match callee {
            Expression::ParenthesizedExpression(inner) => callee = &inner.expression,
            Expression::TSAsExpression(inner) => callee = &inner.expression,
            Expression::Identifier(identifier) => {
                return Operator::from_helper(identifier.name.as_str())
                    .map(|operator| (operator, identifier.span.start))
            }
            _ => return None,
        }
    }
}

/// An operand without the annotation check mode added to it.
fn unannotated<'e, 'a>(operand: &'e Expression<'a>) -> &'e Expression<'a> {
    match operand {
        Expression::TSSatisfiesExpression(satisfies)
            if matches!(satisfies.type_annotation, TSType::TSUnknownKeyword(_)) =>
        {
            &satisfies.expression
        }
        other => other,
    }
}

fn needs_parentheses(child: Precedence, prefix_like: bool, slot: Option<Slot>) -> bool {
    match slot {
        None => false,
        Some(Slot::Primary) => child < Precedence::Postfix,
        Some(Slot::Operand { precedence, left }) => {
            let exponent = precedence == Precedence::Exponentiation;
            child < precedence
                || (child == precedence && (left == exponent))
                // `-a ** b` is a syntax error.
                || (exponent && left && prefix_like)
        }
    }
}

fn is_prefix_like(expression: &Expression<'_>) -> bool {
    matches!(
        expression,
        Expression::UnaryExpression(_)
            | Expression::AwaitExpression(_)
            | Expression::TSTypeAssertion(_)
    )
}

fn key(span: Span) -> (u32, u32) {
    (span.start, span.end)
}

impl Untransformer<'_> {
    fn is_fresh(&self, offset: u32) -> bool {
        self.fresh
            .iter()
            .any(|range| range.start <= offset && offset < range.end)
    }

    /// Whether text starting at `offset` may be the rewrite's rather than the
    /// user's.
    fn is_scaffold(&self, offset: u32) -> bool {
        self.is_fresh(offset)
            || self.scaffold.is_none_or(|scaffold| {
                scaffold
                    .iter()
                    .any(|range| range.start <= offset && offset < range.end)
            })
    }

    /// The helper call inside `__tsover_add(a, b).__tsover_add()`, the shape
    /// check mode writes: the result is read through a member named like the
    /// helper.
    fn result_read<'c, 'a>(&self, call: &'c CallExpression<'a>) -> Option<&'c CallExpression<'a>> {
        if !call.arguments.is_empty() {
            return None;
        }
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        let Expression::CallExpression(inner) = &member.object else {
            return None;
        };
        let (operator, _) = self.helper(inner)?;
        (member.property.name.as_str() == operator.helper()
            && self.is_scaffold(member.property.span.start))
        .then_some(&**inner)
    }

    /// The helper a call the rewrite made invokes.
    fn helper(&self, call: &CallExpression<'_>) -> Option<(Operator, u32)> {
        helper_of(call).filter(|&(_, name)| self.is_scaffold(name))
    }

    /// The two operands of a rewritten operator, with or without the trailing
    /// read of its result. Either way the operands sit at the start of `call`.
    fn helper_operands<'c, 'a>(
        &self,
        call: &'c CallExpression<'a>,
    ) -> Option<(Operator, &'c Expression<'a>, &'c Expression<'a>)> {
        let call = self.result_read(call).unwrap_or(call);
        let (operator, _) = self.helper(call)?;
        if call.arguments.len() != 2 {
            return None;
        }
        let left = call.arguments[0].as_expression()?;
        let right = call.arguments[1].as_expression()?;
        Some((operator, left, right))
    }

    /// An operand without the annotation the rewrite added to it.
    fn unannotated<'e, 'a>(&self, operand: &'e Expression<'a>) -> &'e Expression<'a> {
        let inner = unannotated(operand);
        if inner.span().end < operand.span().end && self.is_scaffold(inner.span().end) {
            inner
        } else {
            operand
        }
    }

    /// How tightly an expression binds, as an operand on the given side.
    fn binding(&self, expression: &Expression<'_>, left: bool) -> Precedence {
        match expression {
            Expression::CallExpression(call) => match self.helper_operands(call) {
                Some((operator, _, _)) => operator.precedence(),
                None => Precedence::Call,
            },
            Expression::BinaryExpression(binary) => binary.operator.precedence(),
            Expression::LogicalExpression(logical) => logical.operator.precedence(),
            Expression::ConditionalExpression(_) => Precedence::Conditional,
            Expression::AssignmentExpression(_) | Expression::ArrowFunctionExpression(_) => {
                Precedence::Assign
            }
            Expression::YieldExpression(_) => Precedence::Yield,
            Expression::SequenceExpression(_) => Precedence::Comma,
            Expression::UnaryExpression(_)
            | Expression::AwaitExpression(_)
            | Expression::TSTypeAssertion(_) => Precedence::Prefix,
            Expression::UpdateExpression(_) | Expression::TSNonNullExpression(_) => {
                Precedence::Postfix
            }
            // `x as T + y` reads as `(x as T) + y`, but `y + x as T` as `(y + x) as T`.
            Expression::TSAsExpression(_) | Expression::TSSatisfiesExpression(_) if !left => {
                Precedence::Compare
            }
            _ => Precedence::Member,
        }
    }

    fn push(&mut self, range: Range<u32>, text: impl Into<String>, kind: EditKind) {
        self.edits.push(UntransformEdit {
            range,
            text: text.into(),
            kind,
        });
    }

    /// The comma between two arguments, skipping comments.
    fn comma(&self, from: u32, to: u32) -> Option<u32> {
        let bytes = self.source.as_bytes();
        let mut index = from as usize;
        while index < to as usize {
            match bytes[index] {
                b',' => return Some(index as u32),
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    while index < to as usize && bytes[index] != b'\n' {
                        index += 1;
                    }
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    index += 2;
                    while index + 1 < to as usize
                        && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                    {
                        index += 1;
                    }
                    index += 2;
                }
                _ => index += 1,
            }
        }
        None
    }

    /// The operator token that replaces the comma.
    fn operator_text(&self, comma: u32, token: &str) -> String {
        if !self.is_fresh(comma) {
            return token.to_string();
        }
        let bytes = self.source.as_bytes();
        let before = comma > 0 && bytes[comma as usize - 1].is_ascii_whitespace();
        let after = bytes
            .get(comma as usize + 1)
            .is_some_and(u8::is_ascii_whitespace);
        format!(
            "{}{token}{}",
            if before { "" } else { " " },
            if after { "" } else { " " }
        )
    }

    /// Handles an operand: drops its annotation, parenthesises it if the
    /// operator would otherwise bind differently, and visits it.
    fn operand(&mut self, operand: &Expression<'_>, slot: Option<Slot>, left: bool) {
        let inner = self.unannotated(operand);
        let wrap = match inner {
            Expression::CallExpression(call) if self.helper_operands(call).is_some() => {
                // A nested helper call parenthesises itself.
                if let Some(slot) = slot {
                    self.context.insert(key(inner.span()), slot);
                }
                false
            }
            _ => needs_parentheses(self.binding(inner, left), is_prefix_like(inner), slot),
        };
        let (start, end) = (inner.span().start, inner.span().end);
        if wrap {
            self.push(start..start, "(", EditKind::Prefix);
        }
        if end < operand.span().end {
            let close = if wrap { ")" } else { "" };
            self.push(end..operand.span().end, close, EditKind::Suffix);
        } else if wrap {
            self.push(end..end, ")", EditKind::Suffix);
        }
        self.visit_expression(inner);
    }

    fn helper_call(&mut self, call: &CallExpression<'_>) -> bool {
        let Some((operator, left, right)) = self.helper_operands(call) else {
            return false;
        };
        let Some(comma) = self.comma(left.span().end, right.span().start) else {
            return false;
        };
        let slot = self.context.get(&key(call.span)).copied();
        let wrap = needs_parentheses(operator.precedence(), false, slot);
        let (open, close) = if wrap { ("(", ")") } else { ("", "") };
        let kind = |text: &str| {
            if text.is_empty() {
                EditKind::Prefix
            } else {
                EditKind::Replace
            }
        };
        self.push(call.span.start..left.span().start, open, kind(open));
        let precedence = operator.precedence();
        self.operand(
            left,
            Some(Slot::Operand {
                precedence,
                left: true,
            }),
            true,
        );
        let token = self.operator_text(comma, operator.token());
        self.push(comma..comma + 1, token, EditKind::Replace);
        self.operand(
            right,
            Some(Slot::Operand {
                precedence,
                left: false,
            }),
            false,
        );
        self.push(right.span().end..call.span.end, close, EditKind::Suffix);
        true
    }

    /// `t = __tsover_add(t, x)` is how `t += x` was rewritten.
    fn compound(&mut self, assignment: &AssignmentExpression<'_>) -> bool {
        if assignment.operator != AssignmentOperator::Assign {
            return false;
        }
        let Expression::CallExpression(call) = &assignment.right else {
            return false;
        };
        let Some((operator, left, right)) = self.helper_operands(call) else {
            return false;
        };
        let target = assignment.left.span();
        // The expansion starts right after the target; an assignment the
        // user wrote out has their own ` = ` there.
        if !self.is_scaffold(target.end) {
            return false;
        }
        let copy = unannotated(left).span();
        if self.source[target.start as usize..target.end as usize]
            != self.source[copy.start as usize..copy.end as usize]
        {
            return false;
        }
        let Some(comma) = self.comma(left.span().end, right.span().start) else {
            return false;
        };
        self.visit_assignment_target(&assignment.left);
        self.push(target.end..left.span().end, "", EditKind::Suffix);
        let token = self.operator_text(comma, &format!("{}=", operator.token()));
        self.push(comma..comma + 1, token, EditKind::Replace);
        self.operand(right, None, false);
        self.push(right.span().end..call.span.end, "", EditKind::Suffix);
        true
    }
}

impl<'a> Visit<'a> for Untransformer<'_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        let primary = |expression: &Expression<'_>| (key(expression.span()), Slot::Primary);
        let entries: Vec<((u32, u32), Slot)> = match kind {
            AstKind::StaticMemberExpression(it) => vec![primary(&it.object)],
            AstKind::ComputedMemberExpression(it) => vec![primary(&it.object)],
            AstKind::PrivateFieldExpression(it) => vec![primary(&it.object)],
            AstKind::CallExpression(it) => vec![primary(&it.callee)],
            AstKind::NewExpression(it) => vec![primary(&it.callee)],
            AstKind::TaggedTemplateExpression(it) => vec![primary(&it.tag)],
            AstKind::TSNonNullExpression(it) => vec![primary(&it.expression)],
            AstKind::UnaryExpression(it) => vec![primary(&it.argument)],
            AstKind::AwaitExpression(it) => vec![primary(&it.argument)],
            AstKind::TSTypeAssertion(it) => vec![primary(&it.expression)],
            AstKind::TSInstantiationExpression(it) => vec![primary(&it.expression)],
            AstKind::BinaryExpression(it) => {
                let precedence = it.operator.precedence();
                vec![
                    (
                        key(it.left.span()),
                        Slot::Operand {
                            precedence,
                            left: true,
                        },
                    ),
                    (
                        key(it.right.span()),
                        Slot::Operand {
                            precedence,
                            left: false,
                        },
                    ),
                ]
            }
            _ => Vec::new(),
        };
        self.context.extend(entries);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !self.helper_call(call) {
            walk::walk_call_expression(self, call);
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if !self.compound(assignment) {
            walk::walk_assignment_expression(self, assignment);
        }
    }

    fn visit_ts_satisfies_expression(&mut self, satisfies: &TSSatisfiesExpression<'a>) {
        let inner = satisfies.expression.span();
        if matches!(satisfies.type_annotation, TSType::TSUnknownKeyword(_))
            && self.is_fresh(inner.end)
        {
            self.push(inner.end..satisfies.span.end, "", EditKind::Suffix);
            self.visit_expression(&satisfies.expression);
        } else {
            walk::walk_ts_satisfies_expression(self, satisfies);
        }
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

    fn untransformed(virtual_text: &str) -> String {
        let everything = 0..virtual_text.len() as u32;
        untransform(
            virtual_text,
            "file.ts",
            std::slice::from_ref(&everything),
            None,
        )
        .expect("parses")
        .text
    }

    #[test]
    fn untransform_inverts_the_rewrite_exactly() {
        let mut sources = vec![
            "'use tsover';\nconst c = a /* plus */ +\n  // the other one\n  b;".to_string(),
            "'use tsover';\nx = a+b * c-d;\ny = (a + b) * c ** d ** e;".to_string(),
            "'use tsover';\nm[(a + b).x] -= (c);\nthis.p.v **= 2;\nv+=w;".to_string(),
            "'use tsover';\nx = v * v; y = a.b + (a.b); z = f() * f();".to_string(),
            "'use tsover';\nx = x as T + y; y = -(a + b); z = `${a % b}` + await c;".to_string(),
            "'use tsover';\nconst f = (a: V) => a / 2 + g(a - 1, (b) => b ** 2);".to_string(),
        ];
        for directory in ["operators", "editor", "errors", "emit"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(directory);
            for entry in std::fs::read_dir(path).unwrap().flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "ts") {
                    sources.push(std::fs::read_to_string(entry.path()).unwrap());
                }
            }
        }
        for source in sources {
            let output = transform(&source, "file.ts", Mode::Check).unwrap();
            let scaffold = output.map.inserted_ranges();
            let inverse = untransform(&output.text, "file.ts", &[], Some(&scaffold)).unwrap();
            // Without knowing what the rewrite inserted, it is taken back too.
            assert_eq!(
                untransform(&output.text, "file.ts", &[], None)
                    .unwrap()
                    .text,
                source
            );
            assert_eq!(inverse.text, source);
            // The map points every original character at its virtual twin.
            let a = source.find("a").unwrap() as u32;
            let virtual_a = output.map.to_virtual(a);
            assert_eq!(inverse.map.to_original(virtual_a), a);
        }
    }

    #[test]
    fn untransform_tidies_fresh_text() {
        assert_eq!(
            untransformed(
                "const f = () => __tsover_add(a satisfies unknown, b satisfies unknown);"
            ),
            "const f = () => a + b;"
        );
        assert_eq!(
            untransformed("x = (__tsover_mul as __tsover.Same<\"*\">)(v satisfies unknown, v satisfies unknown);"),
            "x = v * v;"
        );
        assert_eq!(
            untransformed("p = __tsover_add(p satisfies unknown,q);"),
            "p += q;"
        );
        assert_eq!(
            untransformed("const y = x satisfies unknown;"),
            "const y = x;"
        );
    }

    #[test]
    fn untransform_keeps_the_meaning_of_moved_calls() {
        assert_eq!(untransformed("x * __tsover_add(a, b)"), "x * (a + b)");
        assert_eq!(
            untransformed("__tsover_mul(__tsover_add(a, b), c)"),
            "(a + b) * c"
        );
        assert_eq!(
            untransformed("__tsover_add(__tsover_mul(a, b), c)"),
            "a * b + c"
        );
        assert_eq!(untransformed("__tsover_add(a, b).x"), "(a + b).x");
        assert_eq!(untransformed("-__tsover_add(a, b)"), "-(a + b)");
        assert_eq!(
            untransformed("__tsover_sub(a, __tsover_sub(b, c))"),
            "a - (b - c)"
        );
        assert_eq!(
            untransformed("__tsover_sub(__tsover_sub(a, b), c)"),
            "a - b - c"
        );
        assert_eq!(
            untransformed("__tsover_pow(__tsover_pow(a, b), c)"),
            "(a ** b) ** c"
        );
        assert_eq!(
            untransformed("__tsover_pow(a, __tsover_pow(b, c))"),
            "a ** b ** c"
        );
        assert_eq!(untransformed("__tsover_pow(-a, b)"), "(-a) ** b");
        assert_eq!(
            untransformed("__tsover_add(a, c ? d : e)"),
            "a + (c ? d : e)"
        );
        assert_eq!(untransformed("__tsover_add(a, x as T)"), "a + (x as T)");
        assert_eq!(untransformed("__tsover_add(x as T, a)"), "x as T + a");
        assert_eq!(untransformed("f(__tsover_add(a, b), c)"), "f(a + b, c)");
    }

    #[test]
    fn untransform_leaves_text_it_cannot_parse() {
        assert!(untransform("__tsover_add(a, ", "file.ts", &[], None).is_none());
    }

    fn mapped(source: &str, edit: (&str, &str)) -> Option<String> {
        use crate::mapping::{apply_edits, map_edits, TextEdit};
        let output = transform(source, "file.ts", Mode::Check).unwrap();
        let mut edits = Vec::new();
        let mut from = 0;
        while let Some(at) = output.text[from..].find(edit.0) {
            let start = (from + at) as u32;
            edits.push(TextEdit {
                range: start..start + edit.0.len() as u32,
                text: edit.1.to_string(),
            });
            from += at + edit.0.len();
        }
        struct Untransform;
        impl crate::mapping::Inverter for Untransform {
            fn scaffolding(&self, text: &str) -> usize {
                scaffolding(text)
            }
            fn invert(
                &self,
                text: &str,
                fresh: &[Range<u32>],
                scaffold: &[Range<u32>],
            ) -> Option<Inverse> {
                untransform(text, "file.ts", fresh, Some(scaffold))
            }
        }
        let inverter = Untransform;
        let edits = map_edits(source, &output.text, &output.map, &edits, &[], &inverter)?;
        let edits: Vec<TextEdit> = edits.into_iter().map(|mapped| mapped.edit).collect();
        apply_edits(source, &edits)
    }

    #[test]
    fn server_edits_reach_the_original_text() {
        // A rename touches the copy of the assignment target too.
        assert_eq!(
            mapped("'use tsover';\nposition += velocity;", ("position", "p")).as_deref(),
            Some("'use tsover';\np += velocity;")
        );
        // Replacing a whole rewritten expression replaces the operator expression.
        let source = "'use tsover';\nconst c = a + b;";
        let output = transform(source, "file.ts", Mode::Check).unwrap();
        let call = output.text.find("__tsover_add").unwrap();
        let end = output.text.rfind(')').unwrap() + 1;
        let whole = &output.text[call..end];
        assert_eq!(
            mapped(source, (whole, "newLocal")).as_deref(),
            Some("'use tsover';\nconst c = newLocal;")
        );
        // New text that holds rewritten code comes back as operators.
        assert_eq!(
            mapped(
                source,
                (
                    "const c = ",
                    "const d = __tsover_mul(a satisfies unknown, 2);\nconst c = "
                )
            )
            .as_deref(),
            Some("'use tsover';\nconst d = a * 2;\nconst c = a + b;")
        );
        // An edit that would leave scaffolding behind is refused as a whole.
        assert_eq!(mapped(source, ("__tsover_add(", "__tsover_sub(a, ")), None);
        assert_eq!(mapped(source, ("const c", "const __tsover_add")), None);
        // Names that only start like scaffolding are the user's own.
        assert_eq!(
            mapped(source, ("const c", "const __tsover_c")).as_deref(),
            Some("'use tsover';\nconst __tsover_c = a + b;")
        );
    }

    /// The original text after replacing `range` with `text`.
    fn replaced(original: &str, range: Range<u32>, text: &str) -> String {
        let mut edited = original.to_string();
        edited.replace_range(range.start as usize..range.end as usize, text);
        edited
    }

    #[test]
    fn edits_carry_a_consistent_rewrite() {
        // The case that once panicked: cutting into an operator, then typing
        // after a two-byte character.
        let source = "'use tsover';\nx += é;";
        let output = transform(source, "file.ts", Mode::Check).unwrap();
        let first = 16..17;
        if let Some(carried) = output.edited(first.clone(), "") {
            let source = replaced(source, first, "");
            assert!(carried.map.describes(&source, &carried.text));
        }

        const PIECES: &[&str] = &[
            "x", "é", "😀", "ab", " ", "\n", "+", "-", "*", "**", "+=", "**=", "%", "(", ")", ";",
            "=", "1", "a.b", "/*", "*/", "'", "\u{a0}",
        ];
        let mut tested = 0;
        for seed in 0..4000 {
            let mut rng = crate::rpc::fuzz::Rng::new(seed);
            let mut source = "'use tsover';\n".to_string();
            for _ in 0..rng.below(4) + 1 {
                let (left, operator, right) = (
                    PIECES[rng.below(4)],
                    ["+", "-", "*", "**", "+=", "**=", "%", "-="][rng.below(8)],
                    PIECES[rng.below(4)],
                );
                let gap = if rng.below(2) == 0 { "" } else { " " };
                source.push_str(&format!("{left}{gap}{operator}{gap}{right};\n"));
            }
            let Some(mut output) = transform(&source, "file.ts", Mode::Check) else {
                continue;
            };
            for _ in 0..3 {
                let boundaries: Vec<u32> = (0..=source.len())
                    .filter(|&at| source.is_char_boundary(at))
                    .map(|at| at as u32)
                    .collect();
                let a = boundaries[rng.below(boundaries.len())];
                let b = boundaries[rng.below(boundaries.len())];
                let range = a.min(b)..a.max(b).min(a.min(b) + 4);
                let range = range.start..*boundaries.iter().find(|&&at| at >= range.end).unwrap();
                let text: String = (0..rng.below(3))
                    .map(|_| PIECES[rng.below(PIECES.len())])
                    .collect();
                let Some(carried) = output.edited(range.clone(), &text) else {
                    break;
                };
                source = replaced(&source, range, &text);
                assert!(
                    carried.map.describes(&source, &carried.text),
                    "seed {seed}: {source:?} -> {:?}",
                    carried.text
                );
                for rewrite in &carried.rewrites {
                    for range in [&rewrite.helper, &rewrite.callee] {
                        assert!(carried
                            .text
                            .get(range.start as usize..range.end as usize)
                            .is_some());
                    }
                }
                output = carried;
                tested += 1;
            }
        }
        assert!(tested > 1000, "{tested}");
    }
}
