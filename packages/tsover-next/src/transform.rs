//! Rewrites overloadable operators inside `'use tsover'` / `'use gpu'` scopes
//! into calls the stock TypeScript checker can resolve.
//!
//! The rewrite is purely syntactic. It never adds or removes a line break, and
//! every edit is recorded in a [`SpanMap`] so positions can be translated in
//! both directions.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, AssignmentExpression, AssignmentTarget,
    BinaryExpression, BindingPattern, CallExpression, Directive, Expression, ExpressionStatement,
    ForStatement, ForStatementInit, Function, LogicalExpression, Program, SequenceExpression,
    TSEnumDeclaration, TSEnumMemberName, VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast::AstKind;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator};
use oxc_syntax::precedence::{GetPrecedence, Precedence};
use oxc_syntax::scope::ScopeFlags;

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
    /// Where the copy of a compound assignment's target that reads it ended
    /// up in the virtual text.
    pub read: Option<Range<u32>>,
    /// `entityNameToString` of the left and right operand, where they are
    /// entity names.
    pub names: [Option<String>; 2],
    /// What the stock checker reports on the syntax of the operator
    /// expression, which the rewritten call does not have.
    pub syntactic: Vec<Syntactic>,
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
    /// Text, and copies of marked ranges of the output written before it.
    Pieces(Vec<Piece>),
    /// Marks where a copied range begins in the output.
    Mark(u32),
    /// Marks where a copied range ends in the output.
    MarkEnd(u32),
}

impl EditText {
    fn text(text: impl Into<String>) -> Self {
        EditText::Pieces(vec![Piece::Text(text.into())])
    }
}

enum Piece {
    Text(String),
    /// The output between `Mark(id)` and `MarkEnd(id)`, or up to this edit
    /// when the end is not marked.
    Copy(u32),
}

/// A name inserted by an edit: its offset inside one piece of the edit's
/// text, and the edit's sequence number.
#[derive(Clone, Copy, Default)]
struct Inserted {
    sequence: u32,
    piece: usize,
    offset: u32,
}

/// A diagnostic the stock checker reports on an operator expression because
/// of its syntax, which the rewritten call no longer has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Syntactic {
    pub code: i64,
    /// Where it belongs in the original text.
    pub range: Range<u32>,
    pub message: &'static str,
}

struct PendingRewrite {
    site: OperatorSite,
    callee: Inserted,
    /// The trailing member read in check mode.
    member: Option<Inserted>,
    /// The copy of a compound assignment's target that reads it.
    read: Option<Inserted>,
    names: [Option<String>; 2],
    syntactic: Vec<Syntactic>,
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
        // A local binding may shadow a helper. User code has no business
        // naming anything like them, so any mention is reason enough. At
        // run time the helpers are bound by name (see `bind`), which refuses
        // a file that declares one.
        qualify: mode == Some(Mode::Check) && source.contains(SCAFFOLDING_PREFIX),
        tsover_depth: 0,
        gpu_depth: 0,
        constant_depth: 0,
        sequence: 0,
        marks: 0,
        unused: HashSet::new(),
        statements: HashSet::new(),
        syntactic: HashMap::new(),
        constants: HashSet::new(),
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
    /// Call the helpers as `globalThis.__tsover_add`.
    qualify: bool,
    tsover_depth: u32,
    gpu_depth: u32,
    /// Inside an expression that must stay a compile-time constant.
    constant_depth: u32,
    sequence: u32,
    marks: u32,
    /// Expressions whose value is not used, by span.
    unused: HashSet<(u32, u32)>,
    /// Expressions that start an expression statement, by start.
    statements: HashSet<u32>,
    /// What the stock checker says about the syntax of an operator
    /// expression, by span.
    syntactic: HashMap<(u32, u32), Syntactic>,
    /// Names of constants initialized with literals only.
    constants: HashSet<&'s str>,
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

/// `skipOuterExpressions`: parentheses, type assertions and the like.
fn strip_outer<'e, 'a>(mut expression: &'e Expression<'a>) -> &'e Expression<'a> {
    loop {
        expression = match expression {
            Expression::ParenthesizedExpression(inner) => &inner.expression,
            Expression::TSAsExpression(inner) => &inner.expression,
            Expression::TSSatisfiesExpression(inner) => &inner.expression,
            Expression::TSNonNullExpression(inner) => &inner.expression,
            Expression::TSTypeAssertion(inner) => &inner.expression,
            Expression::TSInstantiationExpression(inner) => &inner.expression,
            _ => return expression,
        }
    }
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

/// `entityNameToString` of an operand, if it is an entity name expression:
/// an identifier, or a property access chain on one.
fn entity_name(expression: &Expression<'_>) -> Option<String> {
    match expression {
        Expression::Identifier(identifier) => Some(identifier.name.to_string()),
        Expression::StaticMemberExpression(member) => Some(format!(
            "{}.{}",
            entity_name(&member.object)?,
            member.property.name
        )),
        _ => None,
    }
}

/// An operator expression of literals only. It types the same with or
/// without overloading, and must stay a constant expression where one is
/// expected.
fn is_literal_only(
    expression: &Expression<'_>,
    constant: &dyn Fn(&Expression<'_>) -> bool,
) -> bool {
    match strip_parentheses(expression) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BigIntLiteral(_) => true,
        Expression::TemplateLiteral(template) => template.expressions.is_empty(),
        Expression::UnaryExpression(unary) => {
            matches!(
                unary.operator,
                UnaryOperator::UnaryPlus | UnaryOperator::UnaryNegation | UnaryOperator::BitwiseNot
            ) && is_literal_only(&unary.argument, constant)
        }
        Expression::BinaryExpression(binary) => {
            is_literal_only(&binary.left, constant) && is_literal_only(&binary.right, constant)
        }
        other => constant(other),
    }
}

/// `isSideEffectFree` of the stock checker, on the text as written.
fn is_side_effect_free(expression: &Expression<'_>) -> bool {
    match strip_parentheses(expression) {
        Expression::Identifier(_)
        | Expression::StringLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::TaggedTemplateExpression(_)
        | Expression::TemplateLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ClassExpression(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::ArrayExpression(_)
        | Expression::ObjectExpression(_)
        | Expression::TSNonNullExpression(_)
        | Expression::JSXElement(_)
        | Expression::JSXFragment(_) => true,
        Expression::UnaryExpression(unary) => matches!(
            unary.operator,
            UnaryOperator::LogicalNot
                | UnaryOperator::UnaryPlus
                | UnaryOperator::UnaryNegation
                | UnaryOperator::BitwiseNot
                | UnaryOperator::Typeof
        ),
        Expression::ConditionalExpression(conditional) => {
            is_side_effect_free(&conditional.consequent)
                && is_side_effect_free(&conditional.alternate)
        }
        Expression::BinaryExpression(binary) => {
            is_side_effect_free(&binary.left) && is_side_effect_free(&binary.right)
        }
        Expression::LogicalExpression(logical) => {
            is_side_effect_free(&logical.left) && is_side_effect_free(&logical.right)
        }
        Expression::SequenceExpression(sequence) => {
            sequence.expressions.iter().all(is_side_effect_free)
        }
        _ => false,
    }
}

/// `getSyntacticNullishnessSemantics` says "never" of the expression, and it
/// is an operator the rewrite turns into a call, which it says "sometimes" of.
fn rewritten_never_nullish<'e, 'a>(expression: &'e Expression<'a>) -> Option<&'e Expression<'a>> {
    let inner = strip_outer(expression);
    match inner {
        Expression::BinaryExpression(binary)
            if Operator::from_binary(binary.operator).is_some() =>
        {
            Some(inner)
        }
        Expression::AssignmentExpression(assignment)
            if Operator::from_assignment(assignment.operator).is_some() =>
        {
            Some(inner)
        }
        Expression::SequenceExpression(sequence) => sequence
            .expressions
            .last()
            .and_then(rewritten_never_nullish),
        _ => None,
    }
}

fn key(span: Span) -> (u32, u32) {
    (span.start, span.end)
}

/// The text a check-mode helper call passes as an operand's second view.
enum Twin {
    /// A copy of the operand, annotated.
    Copy(u32),
    Text(&'static str),
}

/// How a compound assignment's target is evaluated once at runtime.
enum TargetShape<'e, 'a> {
    /// A variable, or a member of a value that can be read twice.
    Repeatable,
    /// `o.p` / `o.#p`: the `.` and the property name.
    Property { dot: Range<u32>, name: Range<u32> },
    /// `o[k]`, or `super[k]` without an object.
    Element {
        object: Option<&'e Expression<'a>>,
        open: Range<u32>,
        close: Range<u32>,
    },
}

const SIDE_EFFECT_FREE_COMMA: &str =
    "Left side of comma operator is unused and has no side effects.";
const NEVER_NULLISH_LEFT: &str =
    "Right operand of ?? is unreachable because the left operand is never nullish.";
const NEVER_NULLISH: &str = "This expression is never nullish.";

impl<'s> Collector<'s> {
    fn in_scope(&self) -> bool {
        match self.mode {
            Some(Mode::Check) | None => self.tsover_depth > 0 || self.gpu_depth > 0,
            Some(Mode::Runtime) => self.tsover_depth > 0 && self.gpu_depth == 0,
        }
    }

    /// Records an edit and returns its sequence number.
    fn push(&mut self, position: u32, delete: u32, kind: EditKind, text: EditText) -> u32 {
        self.sequence += 1;
        self.collected.edits.push(Edit {
            position,
            delete,
            kind,
            text,
            sequence: self.sequence,
        });
        self.sequence
    }

    fn replace(&mut self, range: Range<u32>, text: &str) {
        self.push(
            range.start,
            range.end - range.start,
            EditKind::Replace,
            EditText::text(text),
        );
    }

    /// Marks `start..end` of the output so that later edits can copy it.
    fn mark(&mut self, start: u32, end: u32) -> u32 {
        self.marks += 1;
        let id = self.marks;
        self.push(start, 0, EditKind::Prefix, EditText::Mark(id));
        self.push(end, 0, EditKind::Suffix, EditText::MarkEnd(id));
        id
    }

    /// The name a helper is called by, and where the helper's own name
    /// starts in it.
    fn helper_name(&self, operator: Operator) -> (String, u32) {
        if self.qualify {
            (
                format!("globalThis.{}", operator.helper()),
                "globalThis.".len() as u32,
            )
        } else {
            (operator.helper().to_string(), 0)
        }
    }

    /// Skips whitespace and comments from `index`, up to `end`.
    fn skip_trivia(&self, mut index: usize, end: usize) -> usize {
        let bytes = self.source.as_bytes();
        while index < end {
            if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'/') {
                while index < end && bytes[index] != b'\n' {
                    index += 1;
                }
            } else if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                index += 2;
                while index + 1 < end && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                    index += 1;
                }
                index = (index + 2).min(end);
            } else {
                match self.source[index..end].chars().next() {
                    Some(c) if c.is_whitespace() || c == '\u{feff}' => index += c.len_utf8(),
                    _ => break,
                }
            }
        }
        index
    }

    /// Locates `token` between `from` and `to`, skipping comments, and the
    /// closing parentheses of a parenthesized operand before it.
    fn find_token(&self, from: u32, to: u32, token: &str) -> Option<Range<u32>> {
        let end = to as usize;
        let mut index = from as usize;
        loop {
            index = self.skip_trivia(index, end);
            if index >= end {
                return None;
            }
            if self.source[index..end].starts_with(token) {
                return Some(index as u32..(index + token.len()) as u32);
            }
            if self.source.as_bytes()[index] != b')' {
                return None;
            }
            index += 1;
        }
    }

    /// Where an operand written as `(x)` ends: after the last closing
    /// parenthesis between `from` and the operator token at `token`.
    fn after_parentheses(&self, from: u32, token: u32) -> u32 {
        let mut index = from as usize;
        let mut end = from;
        loop {
            index = self.skip_trivia(index, token as usize);
            if index < token as usize && self.source.as_bytes()[index] == b')' {
                index += 1;
                end = index as u32;
            } else {
                return end;
            }
        }
    }

    /// The second view of an operand the check-mode helpers take: a
    /// reference annotated, or a stand-in where the operand's own type is
    /// widened when inferred from.
    fn twin(&mut self, operand: &Expression<'_>) -> Option<Twin> {
        match strip_parentheses(operand) {
            Expression::NullLiteral(_) => Some(Twin::Text("__tsover.nul")),
            Expression::Identifier(identifier) if identifier.name == "undefined" => {
                Some(Twin::Text("__tsover.undef"))
            }
            Expression::UnaryExpression(unary) if unary.operator == UnaryOperator::Void => {
                Some(Twin::Text("__tsover.undef"))
            }
            inner if is_reference(inner) => {
                let span = operand.span();
                Some(Twin::Copy(self.mark(span.start, span.end)))
            }
            _ => None,
        }
    }

    /// Closes the helper call after the right operand. In check mode the
    /// call also takes the operands' second views, and the result is then
    /// read from a member named like the helper: reading a member is what
    /// makes the checker resolve operands typed by a type parameter through
    /// their constraint (see `globals.d.ts`). Its argument says what kind of
    /// operator expression this is.
    fn close_call(
        &mut self,
        right_end: u32,
        operator: Operator,
        twins: [Option<Twin>; 2],
        mode: u8,
    ) -> Inserted {
        let mut pieces = Vec::new();
        if twins.iter().any(Option::is_some) {
            for twin in twins {
                pieces.push(Piece::Text(" , ".to_string()));
                match twin {
                    Some(Twin::Copy(id)) => {
                        pieces.push(Piece::Copy(id));
                        pieces.push(Piece::Text(format!(" {OPERAND_ANNOTATION}")));
                    }
                    Some(Twin::Text(text)) => pieces.push(Piece::Text(text.to_string())),
                    None => pieces.push(Piece::Text("__tsover.skip".to_string())),
                }
            }
        }
        pieces.push(Piece::Text(").".to_string()));
        let piece = pieces.len();
        pieces.push(Piece::Text(operator.helper().to_string()));
        // A plain binary expression needs no mode.
        pieces.push(Piece::Text(if mode == 0 {
            "()".to_string()
        } else {
            format!("({mode})")
        }));
        let sequence = self.push(right_end, 0, EditKind::Suffix, EditText::Pieces(pieces));
        Inserted {
            sequence,
            piece,
            offset: 0,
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
        let literal = |_: &Expression<'_>| false;
        if self.constant_depth > 0
            || is_literal_only(&expression.left, &literal)
                && is_literal_only(&expression.right, &literal)
        {
            return;
        }
        // `-a ** b` is a syntax error the stock compiler reports on the
        // operator; a call would hide it.
        if operator == Operator::Pow
            && matches!(
                expression.left,
                Expression::UnaryExpression(_)
                    | Expression::AwaitExpression(_)
                    | Expression::TSTypeAssertion(_)
            )
        {
            return;
        }
        if !self.in_scope() {
            self.collected.outside.push(site);
            return;
        }
        let Some(mode) = self.mode else { return };

        let (helper, callee_offset) = self.helper_name(operator);
        let sequence = self.push(
            expression.span.start,
            0,
            EditKind::Prefix,
            EditText::text(format!("{helper}(")),
        );
        let syntactic = self
            .syntactic
            .remove(&key(expression.span))
            .into_iter()
            .collect::<Vec<_>>();
        let forced = !syntactic.is_empty();
        let rewrite = self.collected.rewrites.len();
        self.collected.rewrites.push(PendingRewrite {
            site,
            callee: Inserted {
                sequence,
                piece: 0,
                offset: callee_offset,
            },
            member: None,
            read: None,
            names: [
                entity_name(&expression.left),
                entity_name(&expression.right),
            ],
            syntactic,
        });

        let check = mode == Mode::Check;
        let left_twin = if check {
            self.twin(&expression.left)
        } else {
            None
        };
        self.replace(token, ",");
        if check {
            let right_twin = self.twin(&expression.right);
            let member = self.close_call(
                right.end,
                operator,
                [left_twin, right_twin],
                if forced { 4 } else { 0 },
            );
            self.collected.rewrites[rewrite].member = Some(member);
        } else {
            self.push(right.end, 0, EditKind::Suffix, EditText::text(")"));
        }
    }

    fn assignment(&mut self, expression: &AssignmentExpression<'_>, operator: Operator) {
        // Only references are rewritten; patterns are left to the
        // compiler's builtin handling.
        let name = match &expression.left {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                Some(identifier.name.to_string())
            }
            AssignmentTarget::StaticMemberExpression(member) => entity_name(&member.object)
                .map(|object| format!("{object}.{}", member.property.name)),
            AssignmentTarget::ComputedMemberExpression(_)
            | AssignmentTarget::PrivateFieldExpression(_) => None,
            AssignmentTarget::TSAsExpression(it) if is_reference(strip_outer(&it.expression)) => {
                None
            }
            AssignmentTarget::TSSatisfiesExpression(it)
                if is_reference(strip_outer(&it.expression)) =>
            {
                None
            }
            AssignmentTarget::TSNonNullExpression(it)
                if is_reference(strip_outer(&it.expression)) =>
            {
                None
            }
            AssignmentTarget::TSTypeAssertion(it) if is_reference(strip_outer(&it.expression)) => {
                None
            }
            _ => return,
        };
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
        let syntactic = self
            .syntactic
            .remove(&key(expression.span))
            .into_iter()
            .collect::<Vec<_>>();
        let rewrite = self.collected.rewrites.len();
        let shape = if mode == Mode::Runtime {
            self.target_shape(&expression.left)
        } else {
            TargetShape::Repeatable
        };
        let (helper, callee_offset) = self.helper_name(operator);
        let mut pending = PendingRewrite {
            site,
            callee: Inserted::default(),
            member: None,
            read: None,
            names: [name, entity_name(&expression.right)],
            syntactic,
        };
        let guard = if self.statements.contains(&expression.span.start) {
            ";"
        } else {
            ""
        };
        match shape {
            TargetShape::Repeatable => {
                // `a += b` becomes `a = __tsover_add(a, b)`.
                let target_end = self.after_parentheses(left.end, token.start);
                let target = self.mark(expression.span.start, target_end);
                let sequence = self.push(
                    target_end,
                    0,
                    EditKind::Suffix,
                    EditText::Pieces(vec![
                        Piece::Text(" = ".to_string()),
                        Piece::Text(format!("{helper}(")),
                        Piece::Copy(target),
                    ]),
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 1,
                    offset: callee_offset,
                };
                pending.read = Some(Inserted {
                    sequence,
                    piece: 2,
                    offset: 0,
                });
                self.collected.rewrites.push(pending);
                self.replace(token, ",");
                if mode == Mode::Check {
                    let right_twin = self.twin(&expression.right);
                    let kind = if self.unused.contains(&key(expression.span)) {
                        1
                    } else {
                        2
                    };
                    let forced = !self.collected.rewrites[rewrite].syntactic.is_empty();
                    let member = self.close_call(
                        right.end,
                        operator,
                        [Some(Twin::Copy(target)), right_twin],
                        kind + if forced { 4 } else { 0 },
                    );
                    self.collected.rewrites[rewrite].member = Some(member);
                } else {
                    self.push(right.end, 0, EditKind::Suffix, EditText::text(")"));
                }
            }
            TargetShape::Property { dot, name } => {
                // `o.p += v` becomes a call that evaluates `o`, reads the
                // property, then evaluates `v`, like the operator does.
                let property = format!(".{}", &self.source[name.start as usize..name.end as usize]);
                let head = format!(
                    "{guard}((__tsover_o, __tsover_r = __tsover_o{property}) => (__tsover_v) => __tsover_o{property} = "
                );
                let sequence = self.push(
                    expression.span.start,
                    0,
                    EditKind::Prefix,
                    EditText::text(format!("{head}{helper}(__tsover_r, __tsover_v))(")),
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 0,
                    offset: head.len() as u32 + callee_offset,
                };
                self.collected.rewrites.push(pending);
                self.replace(dot, "");
                self.replace(name, "");
                self.replace(token, ")(");
                self.push(right.end, 0, EditKind::Suffix, EditText::text(")"));
            }
            TargetShape::Element {
                object,
                open,
                close,
            } => {
                let (params, object_name) = if object.is_some() {
                    ("__tsover_o, __tsover_k", "__tsover_o")
                } else {
                    ("__tsover_k", "super")
                };
                let head = format!(
                    "{guard}(({params}, __tsover_r = {object_name}[__tsover_k]) => (__tsover_v) => {object_name}[__tsover_k] = "
                );
                let start = expression.span.start;
                // `super` itself is no value to pass: the call replaces it.
                let replaced = if object.is_some() {
                    0
                } else {
                    open.start - start
                };
                let sequence = self.push(
                    start,
                    replaced,
                    EditKind::Prefix,
                    EditText::text(format!("{head}{helper}(__tsover_r, __tsover_v))(")),
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 0,
                    offset: head.len() as u32 + callee_offset,
                };
                self.collected.rewrites.push(pending);
                self.replace(open, if object.is_some() { ", " } else { "" });
                self.replace(close, "");
                self.replace(token, ")(");
                self.push(right.end, 0, EditKind::Suffix, EditText::text(")"));
            }
        }
    }

    /// How a compound assignment's target can be evaluated once at runtime.
    fn target_shape<'e, 'a>(&self, target: &'e AssignmentTarget<'a>) -> TargetShape<'e, 'a> {
        match target {
            AssignmentTarget::StaticMemberExpression(member)
                if !is_stable_reference(&member.object)
                    && !matches!(member.object, Expression::Super(_)) =>
            {
                let property = member.property.span;
                match self.find_token(member.object.span().end, property.start, ".") {
                    Some(dot) => TargetShape::Property {
                        dot,
                        name: property.start..property.end,
                    },
                    None => TargetShape::Repeatable,
                }
            }
            AssignmentTarget::PrivateFieldExpression(member)
                if !is_stable_reference(&member.object) =>
            {
                let field = member.field.span;
                match self.find_token(member.object.span().end, field.start, ".") {
                    Some(dot) => TargetShape::Property {
                        dot,
                        name: field.start..field.end,
                    },
                    None => TargetShape::Repeatable,
                }
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                let key = &member.expression;
                let simple_key = matches!(
                    strip_parentheses(key),
                    Expression::Identifier(_)
                        | Expression::NumericLiteral(_)
                        | Expression::StringLiteral(_)
                );
                let is_super = matches!(member.object, Expression::Super(_));
                if !is_super && simple_key && is_stable_reference(&member.object) {
                    return TargetShape::Repeatable;
                }
                let open = self.find_token(member.object.span().end, key.span().start, "[");
                let close = self.find_token(key.span().end, member.span.end, "]");
                match (open, close) {
                    (Some(open), Some(close)) => TargetShape::Element {
                        object: (!is_super).then_some(&member.object),
                        open,
                        close,
                    },
                    _ => TargetShape::Repeatable,
                }
            }
            _ => TargetShape::Repeatable,
        }
    }

    /// Notes that the value of `expression` is not used.
    fn mark_unused(&mut self, expression: &Expression<'_>) {
        let inner = strip_parentheses(expression);
        self.unused.insert(key(inner.span()));
        if let Expression::SequenceExpression(sequence) = inner {
            for element in &sequence.expressions {
                self.mark_unused(element);
            }
        }
    }

    /// The operator the rewrite turns into a call at the top of `expression`.
    fn rewritten_operator(&self, expression: &Expression<'_>) -> Option<Span> {
        let literal = |_: &Expression<'_>| false;
        match strip_parentheses(expression) {
            Expression::BinaryExpression(binary)
                if Operator::from_binary(binary.operator).is_some()
                    && !(is_literal_only(&binary.left, &literal)
                        && is_literal_only(&binary.right, &literal)) =>
            {
                Some(binary.span)
            }
            Expression::AssignmentExpression(assignment)
                if Operator::from_assignment(assignment.operator).is_some() =>
            {
                Some(assignment.span)
            }
            _ => None,
        }
    }

    fn note_syntactic(&mut self, operator: Span, code: i64, range: Span, message: &'static str) {
        self.syntactic.entry(key(operator)).or_insert(Syntactic {
            code,
            range: range.start..range.end,
            message,
        });
    }
}

impl<'a> Visit<'a> for Collector<'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let (tsover, gpu) = directive_scopes(&program.directives);
        self.tsover_depth += tsover;
        self.gpu_depth += gpu;
        walk::walk_program(self, program);
        self.tsover_depth -= tsover;
        self.gpu_depth -= gpu;
    }

    // A function's directive covers its parameters too, defaults included.
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        let (tsover, gpu) = function
            .body
            .as_ref()
            .map_or((0, 0), |body| directive_scopes(&body.directives));
        self.tsover_depth += tsover;
        self.gpu_depth += gpu;
        walk::walk_function(self, function, flags);
        self.tsover_depth -= tsover;
        self.gpu_depth -= gpu;
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        let (tsover, gpu) = match &arrow.body {
            ArrowFunctionBody::FunctionBody(body) => directive_scopes(&body.directives),
            _ => (0, 0),
        };
        self.tsover_depth += tsover;
        self.gpu_depth += gpu;
        walk::walk_arrow_function_expression(self, arrow);
        self.tsover_depth -= tsover;
        self.gpu_depth -= gpu;
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if declaration.kind == VariableDeclarationKind::Const {
            for declarator in &declaration.declarations {
                if let (BindingPattern::BindingIdentifier(id), Some(init)) =
                    (&declarator.id, &declarator.init)
                {
                    let constants = &self.constants;
                    let constant = |expression: &Expression<'_>| matches!(expression, Expression::Identifier(it) if constants.contains(it.name.as_str()));
                    if is_literal_only(init, &constant) {
                        self.constants.insert(id.name.as_str());
                    }
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_ts_enum_declaration(&mut self, declaration: &TSEnumDeclaration<'a>) {
        // A const enum's members must all be constant expressions. In a
        // regular enum, a member whose operands are all constants is one,
        // and later members may count on it; any other may be computed.
        let enum_name = declaration.id.name.as_str();
        let members: Vec<&str> = declaration
            .body
            .members
            .iter()
            .filter_map(|member| match &member.id {
                TSEnumMemberName::Identifier(name) => Some(name.name.as_str()),
                _ => None,
            })
            .collect();
        let constants = &self.constants;
        let constant = |expression: &Expression<'_>| match expression {
            Expression::Identifier(it) => {
                constants.contains(it.name.as_str()) || members.contains(&it.name.as_str())
            }
            Expression::StaticMemberExpression(member) => {
                matches!(&member.object, Expression::Identifier(object) if object.name == enum_name)
            }
            _ => false,
        };
        let fixed: Vec<bool> = declaration
            .body
            .members
            .iter()
            .map(|member| {
                declaration.r#const
                    || member
                        .initializer
                        .as_ref()
                        .is_none_or(|init| is_literal_only(init, &constant))
            })
            .collect();
        self.visit_binding_identifier(&declaration.id);
        for (member, fixed) in declaration.body.members.iter().zip(fixed) {
            self.constant_depth += u32::from(fixed);
            self.visit_ts_enum_member(member);
            self.constant_depth -= u32::from(fixed);
        }
    }

    fn visit_expression_statement(&mut self, statement: &ExpressionStatement<'a>) {
        self.statements.insert(statement.span.start);
        self.mark_unused(&statement.expression);
        walk::walk_expression_statement(self, statement);
    }

    fn visit_for_statement(&mut self, statement: &ForStatement<'a>) {
        if let Some(init) = statement
            .init
            .as_ref()
            .and_then(ForStatementInit::as_expression)
        {
            self.mark_unused(init);
        }
        if let Some(update) = &statement.update {
            self.mark_unused(update);
        }
        walk::walk_for_statement(self, statement);
    }

    fn visit_sequence_expression(&mut self, sequence: &SequenceExpression<'a>) {
        // `a, b, c` is `(a, b), c` to the checker: each comma's left side is
        // reported if it has no side effects.
        let elements = &sequence.expressions;
        let first = elements.first().map(GetSpan::span);
        for (index, element) in elements
            .iter()
            .enumerate()
            .take(elements.len().saturating_sub(1))
        {
            if !elements[..=index].iter().all(is_side_effect_free) {
                break;
            }
            let operator = elements[..=index]
                .iter()
                .find_map(|element| self.rewritten_operator(element));
            if let (Some(operator), Some(first)) = (operator, first) {
                let range = Span::new(first.start, element.span().end);
                self.note_syntactic(operator, 2695, range, SIDE_EFFECT_FREE_COMMA);
            }
        }
        walk::walk_sequence_expression(self, sequence);
    }

    fn visit_logical_expression(&mut self, expression: &LogicalExpression<'a>) {
        if expression.operator == LogicalOperator::Coalesce {
            if let Some(left) = rewritten_never_nullish(&expression.left) {
                if let Some(operator) = self.rewritten_operator(left).or_else(|| match left {
                    Expression::SequenceExpression(sequence) => sequence
                        .expressions
                        .last()
                        .and_then(|last| self.rewritten_operator(last)),
                    _ => None,
                }) {
                    let range = strip_outer(&expression.left).span();
                    self.note_syntactic(operator, 2869, range, NEVER_NULLISH_LEFT);
                }
            }
            if let Expression::LogicalExpression(inner) = &expression.left {
                if inner.operator == LogicalOperator::Coalesce {
                    if let Some(operator) = rewritten_never_nullish(&inner.right)
                        .and_then(|right| self.rewritten_operator(right))
                    {
                        let range = strip_outer(&inner.right).span();
                        self.note_syntactic(operator, 2881, range, NEVER_NULLISH);
                    }
                }
            }
        }
        walk::walk_logical_expression(self, expression);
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
    let mut marks: HashMap<u32, (usize, Option<usize>)> = HashMap::new();
    let mut pieces_at: HashMap<u32, Vec<Range<u32>>> = HashMap::with_capacity(edits.len());
    let mut cursor = 0usize;

    for edit in &edits {
        let position = edit.position as usize;
        text.push_str(&source[cursor..position]);
        cursor = position + edit.delete as usize;
        let virtual_start = text.len();
        match &edit.text {
            EditText::Mark(id) => {
                marks.insert(*id, (virtual_start, None));
                continue;
            }
            EditText::MarkEnd(id) => {
                if let Some(mark) = marks.get_mut(id) {
                    mark.1 = Some(virtual_start);
                }
                continue;
            }
            EditText::Pieces(pieces) => {
                let mut ranges = Vec::with_capacity(pieces.len());
                for piece in pieces {
                    let start = text.len();
                    match piece {
                        Piece::Text(inserted) => text.push_str(inserted),
                        Piece::Copy(id) => {
                            let (from, to) = marks
                                .get(id)
                                .map_or((start, start), |&(from, to)| (from, to.unwrap_or(start)));
                            let copy = text[from..to].to_string();
                            text.push_str(&copy);
                        }
                    }
                    ranges.push(start as u32..text.len() as u32);
                }
                pieces_at.insert(edit.sequence, ranges);
            }
        }
        segments.push(Segment {
            kind: edit.kind,
            original_start: edit.position,
            original_len: edit.delete,
            virtual_start: virtual_start as u32,
            virtual_len: (text.len() - virtual_start) as u32,
        });
    }
    text.push_str(&source[cursor..]);

    let piece = |inserted: Inserted| {
        pieces_at
            .get(&inserted.sequence)
            .and_then(|ranges| ranges.get(inserted.piece))
            .cloned()
            .unwrap_or(0..0)
    };
    let locate = |inserted: Inserted, len: u32| {
        let start = piece(inserted).start + inserted.offset;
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
                read: pending.read.map(piece),
                names: pending.names,
                syntactic: pending.syntactic,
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
///
/// Runtime mode adds no type annotations, so it rewrites JavaScript files too.
pub fn try_transform(source: &str, file_name: &str, mode: Mode) -> Outcome {
    let javascript = [".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .any(|extension| file_name.to_ascii_lowercase().ends_with(extension));
    if !may_contain_scope(source)
        || !(is_supported_file(file_name) || mode == Mode::Runtime && javascript)
    {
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
                read: rewrite
                    .read
                    .as_ref()
                    .map(|read| shift(read, &virtual_range)),
                names: rewrite.names.clone(),
                syntactic: rewrite
                    .syntactic
                    .iter()
                    .map(|syntactic| Syntactic {
                        range: shift(&syntactic.range, &original),
                        ..syntactic.clone()
                    })
                    .collect(),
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
/// operators again and compound assignments are folded back up, while their
/// second views go away with them. The map relates the result (original
/// side) to `virtual_text` (virtual side).
///
/// What is the rewrite's is decided by where text came from, never by how
/// it looks. `scaffold`, when known, marks the text the rewrite inserted:
/// a helper call is the rewrite's when its callee and result read are
/// there, a compound assignment when its ` = ` is. `fresh` marks text the
/// compiler wrote, copied from rewritten code or not: there a helper call is
/// the rewrite's when its result is read the way the rewrite reads it, and
/// the read's argument says whether it stood for a compound assignment.
/// Spacing around a recovered operator is normalised in fresh text only.
/// Everything else stays exactly as written, `x = x + y` or a `satisfies
/// unknown` of the user's included, so `untransform(transform(x)) == x`.
/// Without `scaffold`, any text may be the rewrite's.
///
/// `None` when the text does not parse, or when a compound assignment's
/// two copies of its target no longer agree, so it cannot be folded back.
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
        operators: Vec::new(),
        failed: false,
    };
    inverter.visit_program(&parsed.program);
    if inverter.failed {
        return None;
    }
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
    let map = SpanMap::new(segments);
    // The operator token replaces the comma, which maps onto its start.
    let mut operators: Vec<u32> = inverter
        .operators
        .iter()
        .map(|&(comma, space)| map.to_original(comma) + space)
        .collect();
    operators.sort_unstable();
    Some(Inverse {
        text,
        map,
        operators,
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

/// A helper call the rewrite made, read apart.
struct HelperCall<'c, 'a> {
    operator: Operator,
    left: &'c Expression<'a>,
    right: &'c Expression<'a>,
    /// The argument of the result read: what kind of operator expression the
    /// call stands for.
    mode: u32,
}

impl HelperCall<'_, '_> {
    /// Whether the call stands for a compound assignment, see `close_call`.
    fn is_compound(&self) -> bool {
        self.mode & 3 != 0
    }
}

struct Untransformer<'s> {
    source: &'s str,
    fresh: &'s [Range<u32>],
    scaffold: Option<&'s [Range<u32>]>,
    /// Requirements of parents, by the span of the child.
    context: HashMap<(u32, u32), Slot>,
    edits: Vec<UntransformEdit>,
    /// The commas that became operators, and how much space was put in
    /// front of each.
    operators: Vec<(u32, u32)>,
    /// A rewrite was found that cannot be turned back.
    failed: bool,
}

/// The helper a call invokes, if it is one: `__tsover_add(...)`, or
/// `globalThis.__tsover_add(...)` where a local name could shadow it; and
/// where the callee starts.
fn helper_of(call: &CallExpression<'_>) -> Option<(Operator, u32)> {
    match &call.callee {
        Expression::Identifier(identifier) => Operator::from_helper(identifier.name.as_str())
            .map(|operator| (operator, identifier.span.start)),
        Expression::StaticMemberExpression(member) if matches!(&member.object, Expression::Identifier(object) if object.name == "globalThis") => {
            Operator::from_helper(member.property.name.as_str())
                .map(|operator| (operator, member.span.start))
        }
        _ => None,
    }
}

/// The kind number a result read takes: none, or a small integer literal.
fn read_mode(read: &CallExpression<'_>) -> Option<u32> {
    match read.arguments.as_slice() {
        [] => Some(0),
        [argument] => match argument.as_expression()? {
            Expression::NumericLiteral(number)
                if number.value.fract() == 0.0 && (0.0..8.0).contains(&number.value) =>
            {
                Some(number.value as u32)
            }
            _ => None,
        },
        _ => None,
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

impl Untransformer<'_> {
    fn is_fresh(&self, offset: u32) -> bool {
        self.fresh
            .iter()
            .any(|range| range.start <= offset && offset < range.end)
    }

    /// Whether text starting at `offset` was inserted by the rewrite, as far
    /// as is known.
    fn is_inserted(&self, offset: u32) -> bool {
        self.scaffold.is_none_or(|scaffold| {
            scaffold
                .iter()
                .any(|range| range.start <= offset && offset < range.end)
        })
    }

    /// The helper call of the shape check mode writes,
    /// `__tsover_add(a, b[, a', b']).__tsover_add(mode?)`, if `call` is one
    /// the rewrite made: its callee and the name it is read through are the
    /// rewrite's own text, or were written by the compiler.
    fn helper_call_of<'c, 'a>(&self, call: &'c CallExpression<'a>) -> Option<HelperCall<'c, 'a>> {
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        let Expression::CallExpression(inner) = &member.object else {
            return None;
        };
        let (operator, callee) = helper_of(inner)?;
        let name = member.property.span.start;
        let ours = |offset: u32| self.is_fresh(offset) || self.is_inserted(offset);
        if member.property.name.as_str() != operator.helper()
            || member.optional
            || inner.optional
            || !ours(callee)
            || !ours(name)
        {
            return None;
        }
        let mode = read_mode(call)?;
        if inner.arguments.len() != 2 && inner.arguments.len() != 4 {
            return None;
        }
        Some(HelperCall {
            operator,
            left: inner.arguments[0].as_expression()?,
            right: inner.arguments[1].as_expression()?,
            mode,
        })
    }

    /// How tightly an expression binds, as an operand on the given side.
    fn binding(&self, expression: &Expression<'_>, left: bool) -> Precedence {
        match expression {
            Expression::CallExpression(call) => match self.helper_call_of(call) {
                Some(helper) => helper.operator.precedence(),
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

    /// Puts the operator token in place of the comma.
    fn operator(&mut self, comma: u32, token: &str) {
        let (text, space) = if self.is_fresh(comma) {
            let bytes = self.source.as_bytes();
            let before = comma > 0 && bytes[comma as usize - 1].is_ascii_whitespace();
            let after = bytes
                .get(comma as usize + 1)
                .is_some_and(u8::is_ascii_whitespace);
            let text = format!(
                "{}{token}{}",
                if before { "" } else { " " },
                if after { "" } else { " " }
            );
            (text, u32::from(!before))
        } else {
            (token.to_string(), 0)
        };
        self.push(comma..comma + 1, text, EditKind::Replace);
        self.operators.push((comma, space));
    }

    /// Handles an operand: parenthesises it if the operator would otherwise
    /// bind differently, and visits it.
    fn operand(&mut self, operand: &Expression<'_>, slot: Option<Slot>, left: bool) {
        let wrap = match operand {
            Expression::CallExpression(call) if self.helper_call_of(call).is_some() => {
                // A nested helper call parenthesises itself.
                if let Some(slot) = slot {
                    self.context.insert(key(operand.span()), slot);
                }
                false
            }
            _ => needs_parentheses(self.binding(operand, left), is_prefix_like(operand), slot),
        };
        let (start, end) = (operand.span().start, operand.span().end);
        if wrap {
            self.push(start..start, "(", EditKind::Prefix);
            self.push(end..end, ")", EditKind::Suffix);
        }
        self.visit_expression(operand);
    }

    fn helper_call(&mut self, call: &CallExpression<'_>) -> bool {
        let Some(helper) = self.helper_call_of(call) else {
            return false;
        };
        let (left, right) = (helper.left, helper.right);
        let Some(comma) = self.comma(left.span().end, right.span().start) else {
            return false;
        };
        let slot = self.context.get(&key(call.span)).copied();
        let precedence = helper.operator.precedence();
        let wrap = needs_parentheses(precedence, false, slot);
        let (open, close) = if wrap { ("(", ")") } else { ("", "") };
        let kind = |text: &str| {
            if text.is_empty() {
                EditKind::Prefix
            } else {
                EditKind::Replace
            }
        };
        self.push(call.span.start..left.span().start, open, kind(open));
        self.operand(
            left,
            Some(Slot::Operand {
                precedence,
                left: true,
            }),
            true,
        );
        self.operator(comma, helper.operator.token());
        self.operand(
            right,
            Some(Slot::Operand {
                precedence,
                left: false,
            }),
            false,
        );
        // The second views and the result read.
        self.push(right.span().end..call.span.end, close, EditKind::Suffix);
        true
    }

    /// `t = __tsover_add(t, x, ...).__tsover_add(1)` is how `t += x` was
    /// rewritten.
    fn compound(&mut self, assignment: &AssignmentExpression<'_>) -> bool {
        if assignment.operator != AssignmentOperator::Assign {
            return false;
        }
        let Expression::CallExpression(call) = &assignment.right else {
            return false;
        };
        let Some(helper) = self.helper_call_of(call) else {
            return false;
        };
        let target = assignment.left.span();
        // The expansion starts right after the target; an assignment the
        // user wrote out has their own ` = ` there.
        if !helper.is_compound() || !(self.is_fresh(target.end) || self.is_inserted(target.end)) {
            return false;
        }
        let (copy, right) = (helper.left.span(), helper.right);
        if self.source[target.start as usize..target.end as usize]
            != self.source[copy.start as usize..copy.end as usize]
        {
            // Folding up would lose one of them, and keeping both would
            // evaluate the target twice.
            self.failed = true;
            return false;
        }
        let Some(comma) = self.comma(copy.end, right.span().start) else {
            return false;
        };
        self.visit_assignment_target(&assignment.left);
        self.push(target.end..copy.end, "", EditKind::Suffix);
        self.operator(comma, &format!("{}=", helper.operator.token()));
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
            "const x = a + b;\nfunction f() { 'use tsover'; return __tsover_add(a , b , a satisfies unknown , b satisfies unknown).__tsover_add(); }\nconst y = () => { 'use gpu'; return () => __tsover_mul(a , 2 , a satisfies unknown , __tsover.skip).__tsover_mul(); };"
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
            "'use tsover';\nthis.p.v = __tsover_pow(this.p.v , 2 , this.p.v satisfies unknown , __tsover.skip).__tsover_pow(1);"
        );
    }

    #[test]
    fn check_mode_passes_second_views_and_modes() {
        for (source, expected) in [
            // References are read twice; literal `null` and `undefined` have
            // views of their own; anything else has none.
            (
                "x = a + null;",
                "x = __tsover_add(a , null , a satisfies unknown , __tsover.nul).__tsover_add();",
            ),
            (
                "x = f() * undefined;",
                "x = __tsover_mul(f() , undefined , __tsover.skip , __tsover.undef).__tsover_mul();",
            ),
            (
                "x = void 0 - a.b;",
                "x = __tsover_sub(void 0 , a.b , __tsover.undef , a.b satisfies unknown).__tsover_sub();",
            ),
            ("x = f() % g();", "x = __tsover_mod(f() , g()).__tsover_mod();"),
            // A compound assignment, its value unused and used.
            (
                "a += b;",
                "a = __tsover_add(a , b , a satisfies unknown , b satisfies unknown).__tsover_add(1);",
            ),
            (
                "y = (a -= b);",
                "y = (a = __tsover_sub(a , b , a satisfies unknown , b satisfies unknown).__tsover_sub(2));",
            ),
            // The checker reports on the syntax around the operator.
            (
                "x = (a + 1, 0);",
                "x = (__tsover_add(a , 1 , a satisfies unknown , __tsover.skip).__tsover_add(4), 0);",
            ),
            // The syntax error stays the checker's.
            ("x = -a ** 2;", "x = -a ** 2;"),
            // A local of the helper's name does not hide the helper.
            (
                "function g(__tsover_add: number) { return a + 1; }",
                "function g(__tsover_add: number) { return globalThis.__tsover_add(a , 1 , a satisfies unknown , __tsover.skip).__tsover_add(); }",
            ),
        ] {
            assert_eq!(
                check(&format!("'use tsover';\n{source}")),
                format!("'use tsover';\n{expected}")
            );
        }
    }

    #[test]
    fn super_element_targets_pass_only_the_key() {
        // A statement that starts with a parenthesis gets a semicolon in
        // front, which a statement without one before it would need.
        assert_eq!(
            runtime("'use tsover';\nclass D extends B { m() { super[k()] -= 1; } }"),
            "'use tsover';\nclass D extends B { m() { ;((__tsover_k, __tsover_r = super[__tsover_k]) => (__tsover_v) => super[__tsover_k] = __tsover_sub(__tsover_r, __tsover_v))(k() )( 1); } }"
        );
    }

    #[test]
    fn tolerates_unicode_whitespace_around_operators() {
        assert_eq!(
            runtime("'use tsover';\nx = a\u{a0}+\u{feff}b;"),
            "'use tsover';\nx = __tsover_add(a\u{a0},\u{feff}b);"
        );
    }

    #[test]
    fn computed_targets_are_evaluated_once() {
        assert_eq!(
            runtime("'use tsover';\nm[(a + b).x] -= (c);"),
            "'use tsover';\n;((__tsover_o, __tsover_k, __tsover_r = __tsover_o[__tsover_k]) => (__tsover_v) => __tsover_o[__tsover_k] = __tsover_sub(__tsover_r, __tsover_v))(m, (__tsover_add(a , b)).x )( (c));"
        );
    }

    #[test]
    fn marks_two_reads_of_one_reference() {
        assert_eq!(
            check("'use tsover';\nx = v * v;"),
            "'use tsover';\nx = __tsover_mul(v , v , v satisfies unknown , v satisfies unknown).__tsover_mul();"
        );
        assert_eq!(
            check("'use tsover';\nx = a.b + (a.b);"),
            "'use tsover';\nx = __tsover_add(a.b , (a.b) , a.b satisfies unknown , (a.b) satisfies unknown).__tsover_add();"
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
        assert!(output.text[rewrite.callee.end as usize..].starts_with("(a , b , a satisfies"));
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
            "'use tsover';\nm[(a + b).x] -= (c);\nthis.p.v **= 2;\nv+=w;\nxs[i] += 1;".to_string(),
            "'use tsover';\nx = v * v; y = a.b + (a.b); z = f() * f();".to_string(),
            "'use tsover';\nx = x as T + y; y = -(a + b); z = `${a % b}` + await c;".to_string(),
            "'use tsover';\nconst f = (a: V) => a / 2 + g(a - 1, (b) => b ** 2);".to_string(),
            "'use tsover';\nx = a + null; y = undefined * b; z = void 0 - c; w = f() + g();".to_string(),
            "'use tsover';\nconst r = (x += y) + (z -= 1); for (i += 1; i < n; i *= 2) {}".to_string(),
            // What looks like the rewrite's but is the user's own.
            "'use tsover';\nx = x + y; const y = x satisfies unknown; z = (a satisfies unknown) + b;"
                .to_string(),
            "'use tsover';\nconst w = __tsover_add(a, b); v = a + b;".to_string(),
            "'use tsover';\nconst __tsover_local = 1; v = a + b; v += w;".to_string(),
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
            let output = transform(&source, "file.ts", Mode::Check)
                .unwrap_or_else(|| panic!("nothing rewritten: {source}"));
            let scaffold = output.map.inserted_ranges();
            let inverse = untransform(&output.text, "file.ts", &[], Some(&scaffold))
                .unwrap_or_else(|| panic!("{source}\n{}", output.text));
            assert_eq!(inverse.text, source);
            // Without knowing what the rewrite inserted, the result reads
            // still tell its calls from the user's.
            assert_eq!(
                untransform(&output.text, "file.ts", &[], None)
                    .unwrap()
                    .text,
                source
            );
            // The map points every original character at its virtual twin.
            for rewrite in &output.rewrites {
                let operand = rewrite.site.right.start;
                let virtual_operand = output.map.to_virtual(operand);
                assert_eq!(inverse.map.to_original(virtual_operand), operand);
            }
            // Every operator the rewrite made is found where it was.
            let mut tokens: Vec<u32> = output
                .rewrites
                .iter()
                .map(|rewrite| rewrite.site.token.start)
                .collect();
            tokens.sort_unstable();
            assert_eq!(inverse.operators, tokens, "{source}");
        }
    }

    /// A helper call of the shape check mode writes.
    fn call(operator: &str, left: &str, right: &str) -> String {
        format!("__tsover_{operator}({left}, {right}).__tsover_{operator}()")
    }

    #[test]
    fn untransform_tidies_fresh_text() {
        assert_eq!(
            untransformed(
                "const f = () => __tsover_add(a, b, a satisfies unknown, b satisfies unknown).__tsover_add();"
            ),
            "const f = () => a + b;"
        );
        assert_eq!(
            untransformed(
                "x = __tsover_mul(v,v,v satisfies unknown,v satisfies unknown).__tsover_mul(4);"
            ),
            "x = v * v;"
        );
        assert_eq!(
            untransformed(
                "x = globalThis.__tsover_sub(a, null, a satisfies unknown, __tsover.nul).__tsover_sub();"
            ),
            "x = a - null;"
        );
    }

    #[test]
    fn untransform_folds_only_what_was_a_compound_assignment() {
        // The result read says so.
        assert_eq!(
            untransformed(
                "p = __tsover_add(p,q,p satisfies unknown,__tsover.skip).__tsover_add(1);"
            ),
            "p += q;"
        );
        assert_eq!(
            untransformed("const r = this.p.v = __tsover_pow(this.p.v, 2).__tsover_pow(6);"),
            "const r = this.p.v **= 2;"
        );
        // An assignment of an operator expression to what it reads stays one,
        // even where folding it up would read the same.
        for (text, expected) in [
            ("x = __tsover_add(x, y).__tsover_add();", "x = x + y;"),
            (
                "arr[i++] = __tsover_add(arr[i++], b, __tsover.skip, b satisfies unknown).__tsover_add();",
                "arr[i++] = arr[i++] + b;",
            ),
            (
                "const d = get().x = __tsover_add(get().x, b).__tsover_add(4);",
                "const d = get().x = get().x + b;",
            ),
        ] {
            assert_eq!(untransformed(text), expected);
        }
        // Copies of a target that no longer agree cannot be folded up.
        let text = "x = __tsover_add(y, 1).__tsover_add(1);";
        let everything = 0..text.len() as u32;
        assert!(untransform(text, "file.ts", std::slice::from_ref(&everything), None).is_none());
    }

    #[test]
    fn untransform_keeps_what_the_rewrite_did_not_write() {
        // A helper call that is not read like the rewrite reads it.
        for text in [
            "x = __tsover_add(a, b);",
            "x = __tsover_add(a, b).__tsover_sub();",
            "x = __tsover_add(a, b).__tsover_add(c);",
            "x = __tsover_add(a, b)?.__tsover_add();",
        ] {
            assert_eq!(untransformed(text), text);
        }
        // `satisfies unknown` the user wrote, around an operator or not.
        assert_eq!(
            untransformed("const y = x satisfies unknown;"),
            "const y = x satisfies unknown;"
        );
        assert_eq!(
            untransformed(
                "const z = __tsover_add((a satisfies unknown), b).__tsover_add() satisfies unknown;"
            ),
            "const z = (a satisfies unknown) + b satisfies unknown;"
        );
        // Outside fresh text, only what the rewrite inserted is taken back.
        let text = format!("x = {};", call("add", "a", "b"));
        let inverse = untransform(&text, "file.ts", &[], Some(&[])).unwrap();
        assert_eq!(inverse.text, text);
        assert!(inverse.operators.is_empty());
    }

    #[test]
    fn untransform_keeps_the_meaning_of_moved_calls() {
        let add = |a: &str, b: &str| call("add", a, b);
        let mul = |a: &str, b: &str| call("mul", a, b);
        let sub = |a: &str, b: &str| call("sub", a, b);
        let pow = |a: &str, b: &str| call("pow", a, b);
        let cases = [
            (format!("x * {}", add("a", "b")), "x * (a + b)"),
            (mul(&add("a", "b"), "c"), "(a + b) * c"),
            (add(&mul("a", "b"), "c"), "a * b + c"),
            (format!("{}.x", add("a", "b")), "(a + b).x"),
            (format!("-{}", add("a", "b")), "-(a + b)"),
            (sub("a", &sub("b", "c")), "a - (b - c)"),
            (sub(&sub("a", "b"), "c"), "a - b - c"),
            (pow(&pow("a", "b"), "c"), "(a ** b) ** c"),
            (pow("a", &pow("b", "c")), "a ** b ** c"),
            (pow("-a", "b"), "(-a) ** b"),
            (add("a", "c ? d : e"), "a + (c ? d : e)"),
            (add("c ? d : e", "a"), "(c ? d : e) + a"),
            (add("a", "(c, d)"), "a + (c, d)"),
            (add("a", "x as T"), "a + (x as T)"),
            (add("x as T", "a"), "x as T + a"),
            (format!("f({}, c)", add("a", "b")), "f(a + b, c)"),
            (format!("await {}", add("a", "b")), "await (a + b)"),
            (
                format!("const v = {} satisfies T;", add("a", "b")),
                "const v = a + b satisfies T;",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(untransformed(&text), expected, "{text}");
        }
    }

    #[test]
    fn untransform_leaves_text_it_cannot_parse() {
        assert!(untransform("__tsover_add(a, ", "file.ts", &[], None).is_none());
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
        fn overloads(&self, text: &str, operators: &[u32]) -> bool {
            let outside = operators_outside_scopes(text, "file.ts");
            !outside
                .iter()
                .any(|site| operators.contains(&site.token.start))
        }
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
        let edits = map_edits(source, &output.text, &output.map, &edits, &[], &Untransform)?;
        let edits: Vec<TextEdit> = edits.into_iter().map(|mapped| mapped.edit).collect();
        apply_edits(source, &edits)
    }

    #[test]
    fn server_edits_reach_the_original_text() {
        // A rename touches the copies of the assignment target too.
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
        // New text that holds rewritten code comes back as operators, the
        // same code twice as well.
        assert_eq!(
            mapped(
                source,
                (
                    "const c = ",
                    &format!(
                        "const d = {};\nconst e = {0};\nconst c = ",
                        call_text("mul", "a", "2")
                    ),
                )
            )
            .as_deref(),
            Some("'use tsover';\nconst d = a * 2;\nconst e = a * 2;\nconst c = a + b;")
        );
        // An edit that would leave scaffolding behind is refused as a whole.
        assert_eq!(mapped(source, ("__tsover_add(", "__tsover_sub(a, ")), None);
        assert_eq!(mapped(source, ("const c", "const __tsover_add")), None);
        // Names that only start like scaffolding are the user's own.
        assert_eq!(
            mapped(source, ("const c", "const __tsover_c")).as_deref(),
            Some("'use tsover';\nconst __tsover_c = a + b;")
        );
        // Code moved out of its scope would no longer be overloaded.
        let scoped = "function f() {\n  'use tsover';\n  return a + b;\n}\nconst z = 0;";
        assert_eq!(
            mapped(
                scoped,
                (
                    "const z = 0",
                    &format!("const z = {}", call_text("add", "a", "b"))
                )
            ),
            None
        );
        assert_eq!(
            mapped(
                scoped,
                ("return ", &format!("const y = {};\n  return ", call_text("add", "a", "c")))
            )
            .as_deref(),
            Some("function f() {\n  'use tsover';\n  const y = a + c;\n  return a + b;\n}\nconst z = 0;")
        );
    }

    fn call_text(operator: &str, left: &str, right: &str) -> String {
        call(operator, left, right)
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
