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
    AwaitExpression, BinaryExpression, BindingIdentifier, BindingPattern, CallExpression,
    ChainElement, Directive, Expression, ExpressionStatement, ForStatement, ForStatementInit,
    FormalParameter, Function, IdentifierReference, LogicalExpression, MemberExpression, Program,
    SequenceExpression, Statement, TSEnumDeclaration, TSEnumMember, TSEnumMemberName, TSType,
    UnaryExpression, UpdateExpression, VariableDeclaration, VariableDeclarationKind,
    VariableDeclarator, YieldExpression,
};
use oxc_ast::AstKind;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator};
use oxc_syntax::precedence::{GetPrecedence, Precedence};
use oxc_syntax::scope::ScopeFlags;
use oxc_syntax::symbol::{SymbolFlags, SymbolId};

use crate::mapping::{shift_offset, Copied, EditKind, Inverse, Segment, SpanMap};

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
    /// Where the copy of a compound assignment's target that reads it in
    /// check mode ended up in the virtual text. It is the source text of the
    /// target, from the start of the expression, with line breaks and
    /// comments blanked out, unless the target holds an operator, which the
    /// copy has as rewritten, or in JavaScript has a JSDoc cast in front,
    /// which the copy starts with. It then differs in length.
    pub read: Option<Range<u32>>,
    /// Where the copy of a compound assignment's target that the value is
    /// assigned to in a function that never runs, `t = __tsover_w`, ended up.
    pub check: Option<Range<u32>>,
    /// Where the receiver that reports what is about the right operand
    /// apart, `__tsover_r.__tsover_right()`, ended up: in check mode, for a
    /// right operand on a line of its own in a file with directives.
    pub right_report: Option<Range<u32>>,
    /// `entityNameToString` of the left and right operand, where they are
    /// entity names.
    pub names: [Option<String>; 2],
    /// The operator expression is the value of a plain assignment to a
    /// variable, `x = a + b`, which the checker calls compound-like: it
    /// compares the value with the base type of the variable's type.
    pub assigned: bool,
    /// The variable of such an assignment, and its copy where check mode
    /// writes it once more after the statement, `x += __tsover.any`: an
    /// edit of it has to change that copy too.
    pub target: Option<Copied>,
    /// What the stock checker reports on the syntax of the operator
    /// expression, which the rewritten call does not have.
    pub syntactic: Vec<Syntactic>,
    /// The operator is outside any scope and stays as it is: the rewrite
    /// only probes it (see [`Options::outside`]). `callee` is then where
    /// `__tsover` of `__tsover.outside(...)` ended up, and `helper` where
    /// the `__tsover_outside` the operator expression is passed to did.
    pub outside: bool,
    /// Where the second views of the left and the right operand ended up in
    /// the virtual text, for an operand that has one that copies it:
    /// `a satisfies unknown`, or `/** @satisfies {unknown} */ (a)`. For a
    /// probe, where the copy of the operand in its view did, `a` of either.
    pub views: [Option<Range<u32>>; 2],
    /// Where the text the rewrite wrote for the operator expression ends in
    /// the virtual text: after the result read's arguments, or the closing
    /// parenthesis of the call or the probe.
    pub end: u32,
}

/// What a rewrite does besides the operators inside scopes.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Check mode: probe the operators outside scopes, which stay as they
    /// are, for whether an operand has an overload of the operator. The
    /// patched checker warned about those (TS95198, or TS95199 where
    /// `tsover-runtime/disable` is imported). `a + b` becomes
    /// `__tsover.outside('+', <view of a>, <view of b>).__tsover_outside(a +
    /// b)`. Off by default: it costs a call per operator in every file.
    pub outside: bool,
    /// Runtime mode: the operators inside scopes to leave as they are, by
    /// the start of their token in the original text. See
    /// [`crate::builtins`] for how to find the ones the builtin operator
    /// applies to.
    pub native: HashSet<u32>,
    /// Runtime mode: keep a compound assignment's target an assignment's
    /// target, written as it was, where it is a chain of members of a
    /// variable or of `this`. A compiler that follows assignments to tell
    /// what changed, as Svelte's does, then still sees which variable
    /// changed. `data.stats.count += 2` becomes `data.stats.count =
    /// __tsover_add(data.stats.count, 2)`, which reads the objects on the
    /// way twice; a key that may not read the same twice (`data[next()]`)
    /// is evaluated once and passed in, and the target is written with it.
    pub keep_targets: bool,
}

#[derive(Clone, Debug)]
pub struct Transformed {
    pub text: String,
    pub map: SpanMap,
    pub rewrites: Vec<Rewrite>,
}

impl Transformed {
    /// The rewrite whose operator token covers `original` offset, if any.
    /// Probes of operators outside scopes are no rewrites of them.
    pub fn rewrite_at_token(&self, original: u32) -> Option<&Rewrite> {
        self.rewrites.iter().find(|rewrite| {
            !rewrite.outside
                && rewrite.site.token.start <= original
                && original < rewrite.site.token.end
        })
    }

    /// Every copy the rewrites made of the user's text: the targets of
    /// compound assignments read and written again, the operands passed
    /// again as second views or taken by probes, and the variables plain
    /// assignment statements write once more.
    pub fn copies(&self) -> Vec<Copied> {
        let mut copies = Vec::new();
        for rewrite in &self.rewrites {
            let site = &rewrite.site;
            // A compound assignment's target is copied from the start of the
            // expression, so with any parentheses around it.
            let left = if site.compound {
                site.expression.start
            } else {
                site.left.start
            };
            // A copy in JavaScript may start with the JSDoc cast in front of
            // what it copies, which is not part of that. A copy that holds
            // an operator has it rewritten, and is not the text it copies.
            let copied = |start: u32, copy: Range<u32>| -> Option<Copied> {
                let text = self.text.get(copy.start as usize..copy.end as usize)?;
                if text.contains(SCAFFOLDING_PREFIX) {
                    return None;
                }
                let skipped = match text.strip_prefix("/**").and_then(|rest| rest.find("*/")) {
                    Some(end) => {
                        let rest = &text[3 + end + 2..];
                        text.len() - rest.trim_start().len()
                    }
                    None => 0,
                };
                let copy = copy.start + skipped as u32..copy.end;
                Some(Copied {
                    original: start..start + (copy.end - copy.start),
                    copy,
                })
            };
            for copy in [&rewrite.read, &rewrite.check].into_iter().flatten() {
                copies.extend(copied(left, copy.clone()));
            }
            for (start, view) in [left, site.right.start].into_iter().zip(&rewrite.views) {
                let Some(view) = view else { continue };
                let copy = match self.text.get(view.start as usize..view.end as usize) {
                    _ if rewrite.outside => view.clone(),
                    Some(text) if text.starts_with(JS_OPERAND_ANNOTATION) => {
                        // `/** @satisfies {unknown} */ (a)`
                        view.start + JS_OPERAND_ANNOTATION.len() as u32 + 2..view.end - 1
                    }
                    // `a satisfies unknown`
                    _ => view.start..view.end - OPERAND_ANNOTATION.len() as u32 - 1,
                };
                copies.extend(copied(start, copy));
            }
            copies.extend(rewrite.target.clone());
        }
        copies
    }

    /// The innermost rewrite whose right operand starts at `original`.
    pub fn rewrite_with_right_operand_at(&self, original: u32) -> Option<&Rewrite> {
        self.rewrites
            .iter()
            .filter(|rewrite| !rewrite.outside && rewrite.site.right.start == original)
            .min_by_key(|rewrite| rewrite.site.expression.end - rewrite.site.expression.start)
    }
}

/// Cheap test for whether a file can contain an operator scope at all, so the
/// vast majority of files never reach the parser.
pub fn may_contain_scope(source: &str) -> bool {
    source.contains("use tsover") || source.contains("use gpu")
}

/// File kinds the rewrite applies to: all but declaration files, which have
/// no expressions. In JavaScript, check mode writes its annotations as JSDoc.
pub fn is_supported_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts") {
        return false;
    }
    [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .chain(JAVASCRIPT)
        .any(|extension| lower.ends_with(extension))
}

const JAVASCRIPT: &[&str] = &[".js", ".jsx", ".mjs", ".cjs"];

fn is_javascript(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    JAVASCRIPT
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Rewrites `source`, or returns `None` when there is nothing to rewrite.
pub fn transform(source: &str, file_name: &str, mode: Mode) -> Option<Transformed> {
    transform_with(source, file_name, mode, &Options::default())
}

/// [`transform`] with [`Options`].
pub fn transform_with(
    source: &str,
    file_name: &str,
    mode: Mode,
    options: &Options,
) -> Option<Transformed> {
    let probes = options.outside && mode == Mode::Check;
    if !(probes || may_contain_scope(source)) || !is_supported_file(file_name) {
        return None;
    }
    let collected = collect(source, file_name, Some(mode), options)?;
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
    collect(source, file_name, None, &Options::default())
        .map(|collected| collected.outside)
        .unwrap_or_default()
}

/// The operators outside scopes an operand of which may have an overload,
/// which the patched checker may have warned about: the others are on
/// operands that cannot have one by their syntax alone, such as literals,
/// results of builtin operators and names declared with a primitive type.
pub fn overloadable_operators_outside_scopes(source: &str, file_name: &str) -> Vec<OperatorSite> {
    if !is_supported_file(file_name) {
        return Vec::new();
    }
    let Some(collected) = collect(source, file_name, None, &Options::default()) else {
        return Vec::new();
    };
    let quiet = collected.quiet;
    collected
        .outside
        .into_iter()
        .filter(|site| !quiet.contains(&site.token.start))
        .collect()
}

struct Edit {
    position: u32,
    delete: u32,
    kind: EditKind,
    /// The inserted text, in pieces that inserted names can be located in.
    pieces: Vec<String>,
    sequence: u32,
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

/// What a probe of an operator outside scopes takes for an operand, in
/// pieces: what goes in front of the copy of the operand, the copy or what
/// stands in for the operand, and what goes after it.
struct ProbeView {
    pieces: [String; 3],
    /// The middle piece copies the operand.
    copies: bool,
}

/// Where [`Collector::close_call`] put what the rewrite records.
struct Closed {
    views: [Option<Inserted>; 2],
    end: Inserted,
}

struct PendingRewrite {
    site: OperatorSite,
    callee: Inserted,
    /// The trailing member read in check mode.
    member: Option<Inserted>,
    /// The copies of a compound assignment's target that read it, and that
    /// check the value.
    read: Option<Inserted>,
    check: Option<Inserted>,
    /// The receiver that reports on the right operand apart.
    right_report: Option<Inserted>,
    /// The second views that copy an operand.
    views: [Option<Inserted>; 2],
    /// The last piece the rewrite wrote after the operator expression.
    end: Option<Inserted>,
    names: [Option<String>; 2],
    syntactic: Vec<Syntactic>,
    assigned: bool,
    /// The variable, and its copy.
    target: Option<(Range<u32>, Inserted)>,
    outside: bool,
}

struct Collected {
    edits: Vec<Edit>,
    rewrites: Vec<PendingRewrite>,
    outside: Vec<OperatorSite>,
    /// Where the operator tokens are of the operators outside scopes no
    /// operand of which can have an overload (see [`Collector::cannot_overload`]).
    quiet: HashSet<u32>,
}

fn collect(
    source: &str,
    file_name: &str,
    mode: Option<Mode>,
    options: &Options,
) -> Option<Collected> {
    let source_type = SourceType::from_path(file_name).ok()?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error {
        // Leave broken files alone; the compiler reports the syntax error on
        // the text the user actually wrote.
        return None;
    }
    // Check mode asks what names refer to: the rewrite reads globals that a
    // binding of the file may shadow. So does finding the operators outside
    // scopes: a name declared with a primitive type has no overload.
    let scoping = (mode != Some(Mode::Runtime)).then(|| {
        SemanticBuilder::new()
            .build(&parsed.program)
            .semantic
            .into_scoping()
    });
    let declares = |name: &str| {
        scoping
            .as_ref()
            .is_some_and(|scoping| scoping.symbol_names().any(|declared| declared == name))
    };
    let enum_constants = scoping
        .as_ref()
        .map(|scoping| EnumConstants::of(&parsed.program, scoping))
        .unwrap_or_default();
    // Without scopes a constant is known by its name alone, which only
    // holds for a name the file binds once.
    let rebound = if scoping.is_none() {
        let mut bindings = Bindings::default();
        bindings.visit_program(&parsed.program);
        bindings.rebound()
    } else {
        HashSet::new()
    };
    let mut collector = Collector {
        source,
        mode,
        // A local binding may shadow a helper. User code has no business
        // naming anything like them, so any mention is reason enough. At
        // run time the helpers are bound by name (see `bind`), which refuses
        // a file that declares one.
        qualify: mode == Some(Mode::Check)
            && source.contains(SCAFFOLDING_PREFIX)
            && !declares("globalThis"),
        javascript: is_javascript(file_name),
        probes: options.outside && mode == Some(Mode::Check),
        native: options.native.clone(),
        keep_targets: options.keep_targets && mode == Some(Mode::Runtime),
        sentinels: if !declares(SCAFFOLDING_PREFIX) {
            Sentinels::Namespace
        } else if !declares("globalThis") {
            Sentinels::Global
        } else {
            Sentinels::Asserted
        },
        comments: parsed
            .program
            .comments
            .iter()
            .map(|comment| comment.span)
            .collect(),
        directives: mode == Some(Mode::Check)
            && parsed.program.comments.iter().any(|comment| {
                let text = comment.span.source_text(source);
                text.contains("@ts-expect-error") || text.contains("@ts-ignore")
            }),
        scoping,
        tsover_depth: 0,
        gpu_depth: 0,
        constant_depth: 0,
        typed_generator: false,
        sequence: 0,
        unused: HashSet::new(),
        statements: HashSet::new(),
        syntactic: HashMap::new(),
        constants: HashSet::new(),
        rebound,
        constant_symbols: HashSet::new(),
        enum_constants,
        enums: HashSet::new(),
        collected: Collected {
            edits: Vec::new(),
            rewrites: Vec::new(),
            outside: Vec::new(),
            quiet: HashSet::new(),
        },
        primitives: HashSet::new(),
        literal_typed: HashSet::new(),
    };
    collector.visit_program(&parsed.program);
    Some(collector.collected)
}

/// How often each name is bound in a file.
#[derive(Default)]
struct Bindings<'a>(HashMap<&'a str, u32>);

impl Bindings<'_> {
    /// The names bound more than once.
    fn rebound(self) -> HashSet<String> {
        self.0
            .into_iter()
            .filter(|&(_, count)| count > 1)
            .map(|(name, _)| name.to_string())
            .collect()
    }
}

impl<'a> Visit<'a> for Bindings<'a> {
    fn visit_binding_identifier(&mut self, identifier: &BindingIdentifier<'a>) {
        *self.0.entry(identifier.name.as_str()).or_default() += 1;
    }
}

/// The constants enum members refer to, directly or through the
/// initializers of other constants.
struct EnumConstants<'s> {
    scoping: &'s Scoping,
    in_enum: u32,
    constant: Option<SymbolId>,
    roots: Vec<SymbolId>,
    uses: HashMap<SymbolId, Vec<SymbolId>>,
}

impl<'s> EnumConstants<'s> {
    fn of(program: &Program<'_>, scoping: &'s Scoping) -> HashSet<SymbolId> {
        let mut found = Self {
            scoping,
            in_enum: 0,
            constant: None,
            roots: Vec::new(),
            uses: HashMap::new(),
        };
        found.visit_program(program);
        let mut reached = HashSet::new();
        let mut pending = found.roots;
        while let Some(symbol) = pending.pop() {
            if reached.insert(symbol) {
                pending.extend(found.uses.get(&symbol).into_iter().flatten());
            }
        }
        reached
    }
}

impl<'a> Visit<'a> for EnumConstants<'_> {
    fn visit_ts_enum_member(&mut self, member: &TSEnumMember<'a>) {
        self.in_enum += 1;
        walk::walk_ts_enum_member(self, member);
        self.in_enum -= 1;
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        let constant = match &declarator.id {
            BindingPattern::BindingIdentifier(id) => id.symbol_id.get().filter(|symbol| {
                self.scoping
                    .symbol_flags(*symbol)
                    .contains(SymbolFlags::ConstVariable)
            }),
            _ => None,
        };
        let inner = constant.or(self.constant);
        let outer = std::mem::replace(&mut self.constant, inner);
        walk::walk_variable_declarator(self, declarator);
        self.constant = outer;
    }

    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        let Some(symbol) = identifier
            .reference_id
            .get()
            .and_then(|reference| self.scoping.get_reference(reference).symbol_id())
        else {
            return;
        };
        if self.in_enum > 0 {
            self.roots.push(symbol);
        }
        if let Some(constant) = self.constant {
            self.uses.entry(constant).or_default().push(symbol);
        }
    }
}

struct Collector<'s> {
    source: &'s str,
    /// `None` collects operators outside scopes instead of rewriting.
    mode: Option<Mode>,
    /// Call the helpers as `globalThis.__tsover_add`.
    qualify: bool,
    /// How the values in the `__tsover` namespace are referred to.
    sentinels: Sentinels,
    /// Annotations are written as JSDoc.
    javascript: bool,
    /// Probe the operators outside scopes (see [`Options::outside`]).
    probes: bool,
    /// Operators to leave as they are (see [`Options::native`]).
    native: HashSet<u32>,
    /// See [`Options::keep_targets`].
    keep_targets: bool,
    /// Where the comments are.
    comments: Vec<Span>,
    /// Some comment may be a `@ts-expect-error` or `@ts-ignore` directive.
    directives: bool,
    /// What the names in the file refer to, in check mode.
    scoping: Option<Scoping>,
    tsover_depth: u32,
    gpu_depth: u32,
    /// Inside an expression that must stay a compile-time constant.
    constant_depth: u32,
    /// In a generator whose return type is declared (see
    /// [`Self::probe_view`]).
    typed_generator: bool,
    sequence: u32,
    /// Expressions whose value is not used, by span.
    unused: HashSet<(u32, u32)>,
    /// Expressions that start an expression statement, by start.
    statements: HashSet<u32>,
    /// What the stock checker says about the syntax of an operator
    /// expression, by span.
    syntactic: HashMap<(u32, u32), Vec<Syntactic>>,
    /// Names of constants initialized with literals only, where names are
    /// not resolved, and their symbols where they are (check mode).
    constants: HashSet<&'s str>,
    /// Names the file binds more than once, where names are not resolved:
    /// none of them is known to be a constant wherever it is read.
    rebound: HashSet<String>,
    constant_symbols: HashSet<SymbolId>,
    /// Constants enum members refer to, directly or through other
    /// constants (check mode).
    enum_constants: HashSet<SymbolId>,
    /// Names of the enums declared so far, where names are not resolved.
    enums: HashSet<&'s str>,
    collected: Collected,
    /// Variables and parameters declared so far whose declared type is a
    /// primitive's (see [`Self::cannot_overload`]).
    primitives: HashSet<SymbolId>,
    /// Variables and parameters declared so far with literal types (see
    /// [`Self::compound_like`]).
    literal_typed: HashSet<SymbolId>,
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

/// `entityNameToString` of an operand, if it is an entity name expression:
/// an identifier, or a property access chain on one, optional or not.
fn entity_name(expression: &Expression<'_>) -> Option<String> {
    match expression {
        Expression::Identifier(identifier) => Some(identifier.name.to_string()),
        Expression::StaticMemberExpression(member) => Some(format!(
            "{}.{}",
            entity_name(&member.object)?,
            member.property.name
        )),
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::StaticMemberExpression(member) => Some(format!(
                "{}.{}",
                entity_name(&member.object)?,
                member.property.name
            )),
            _ => None,
        },
        _ => None,
    }
}

/// A type annotation that names primitives only, which have no overloads.
/// `unknown`, `any` and `object` may narrow to a type that has one, and a
/// type reference may be any type.
fn is_primitive_type(annotation: &TSType<'_>) -> bool {
    match annotation {
        TSType::TSNumberKeyword(_)
        | TSType::TSStringKeyword(_)
        | TSType::TSBooleanKeyword(_)
        | TSType::TSBigIntKeyword(_)
        | TSType::TSSymbolKeyword(_)
        | TSType::TSNullKeyword(_)
        | TSType::TSUndefinedKeyword(_)
        | TSType::TSLiteralType(_)
        | TSType::TSTemplateLiteralType(_) => true,
        TSType::TSUnionType(union) => union.types.iter().all(is_primitive_type),
        TSType::TSParenthesizedType(inner) => is_primitive_type(&inner.type_annotation),
        _ => false,
    }
}

/// A type annotation that names literal types, whose base types are not
/// themselves: `1 | 2`, or `'a' | V`.
fn names_literal_types(annotation: &TSType<'_>) -> bool {
    match annotation {
        TSType::TSLiteralType(_) | TSType::TSTemplateLiteralType(_) => true,
        TSType::TSUnionType(union) => union.types.iter().any(names_literal_types),
        TSType::TSParenthesizedType(inner) => names_literal_types(&inner.type_annotation),
        _ => false,
    }
}

/// An initializer that declares the variable without a type annotation
/// with literal types: `1 as 1 | 2`, `<1 | 2>1`, or `1 as const`.
fn asserts_literal_types(init: &Expression<'_>) -> bool {
    let annotation = match strip_parentheses(init) {
        Expression::TSAsExpression(it) => &it.type_annotation,
        Expression::TSTypeAssertion(it) => &it.type_annotation,
        _ => return false,
    };
    let is_const = matches!(annotation, TSType::TSTypeReference(reference)
        if matches!(&reference.type_name, oxc_ast::ast::TSTypeName::IdentifierReference(name) if name.name == "const"));
    is_const || names_literal_types(annotation)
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

fn key(span: Span) -> (u32, u32) {
    (span.start, span.end)
}

/// How check mode refers to the values of the `__tsover` namespace, which a
/// binding of the file may shadow.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sentinels {
    /// `__tsover.skip`.
    Namespace,
    /// `globalThis.__tsover.skip`, where the file declares `__tsover`.
    Global,
    /// `(0 as any as __tsover.Skip)`, where the file declares `globalThis`
    /// too. A type is not shadowed by a value.
    Asserted,
}

/// What a compound assignment's target holds that its copies must mind.
#[derive(Default)]
struct TargetContents {
    /// An assignment or increment, which a copy would replay.
    writes: bool,
    /// `await`, which only an async function may hold.
    awaits: bool,
    /// `yield`, which no arrow function may hold.
    yields: bool,
    /// What no copy may hold: a `super()` call, which may run once only, a
    /// `delete`, or an operator scope, whose operators a copy would leave
    /// as they are.
    unique: bool,
}

impl<'a> Visit<'a> for TargetContents {
    fn visit_call_expression(&mut self, expression: &CallExpression<'a>) {
        self.unique |= matches!(expression.callee, Expression::Super(_));
        walk::walk_call_expression(self, expression);
    }

    fn visit_unary_expression(&mut self, expression: &UnaryExpression<'a>) {
        self.unique |= expression.operator == UnaryOperator::Delete;
        walk::walk_unary_expression(self, expression);
    }

    fn visit_directive(&mut self, directive: &Directive<'a>) {
        self.unique |= matches!(directive.directive.as_str(), "use tsover" | "use gpu");
    }

    fn visit_assignment_expression(&mut self, expression: &AssignmentExpression<'a>) {
        self.writes = true;
        walk::walk_assignment_expression(self, expression);
    }

    fn visit_update_expression(&mut self, expression: &UpdateExpression<'a>) {
        self.writes = true;
        walk::walk_update_expression(self, expression);
    }

    fn visit_await_expression(&mut self, expression: &AwaitExpression<'a>) {
        self.awaits = true;
        walk::walk_await_expression(self, expression);
    }

    fn visit_yield_expression(&mut self, expression: &YieldExpression<'a>) {
        self.yields = true;
        walk::walk_yield_expression(self, expression);
    }
}

/// A write in an operand a probe copies: what it gives, if a read can.
struct Write {
    span: Span,
    gives: Option<Span>,
    parenthesize: bool,
}

/// The writes in an expression, in source order.
#[derive(Default)]
struct Writes {
    found: Vec<Write>,
}

impl<'a> Visit<'a> for Writes {
    fn visit_assignment_expression(&mut self, expression: &AssignmentExpression<'a>) {
        let plain = expression.operator == AssignmentOperator::Assign;
        self.found.push(Write {
            span: expression.span,
            gives: plain.then(|| expression.right.span()),
            parenthesize: true,
        });
        walk::walk_assignment_expression(self, expression);
    }

    fn visit_update_expression(&mut self, expression: &UpdateExpression<'a>) {
        self.found.push(Write {
            span: expression.span,
            gives: Some(expression.argument.span()),
            parenthesize: false,
        });
        walk::walk_update_expression(self, expression);
    }
}

/// Bindings that the checker lets a compound assignment write: variables
/// declared with `var` or `let`, parameters and catch clause variables.
fn is_writable(flags: SymbolFlags) -> bool {
    flags.intersects(SymbolFlags::Variable | SymbolFlags::CatchVariable)
        && !flags.contains(SymbolFlags::ConstVariable)
}

/// How a compound assignment's target is evaluated once at runtime.
enum TargetShape {
    /// A variable, or a member of a variable, `this` or `super` by a key
    /// that reads the same twice: the target is written out again.
    Repeatable,
    /// `o.p` / `o.#p` of any other object: where the object is, and `.p`.
    Property {
        object: Range<u32>,
        property: String,
    },
    /// `o[k]` with any other object or key, or `super[k]` (no object).
    Element {
        object: Option<Range<u32>>,
        key: Range<u32>,
    },
    /// A chain of members of a variable or `this` whose `keys` may not read
    /// the same twice (see [`Options::keep_targets`]): `target` is the
    /// chain with each of them named `__tsover_k0`, `__tsover_k1`, ...
    Kept {
        target: String,
        keys: Vec<Range<u32>>,
    },
}

/// A key that reads the same however often it is evaluated: a name, a
/// literal, or operators of those that no overload or rewrite stands for.
/// The target is written out again as it is in the source, so a key with an
/// operator the scope rewrites would read differently in the copy.
fn is_repeatable_key(key: &Expression<'_>) -> bool {
    match strip_outer(key) {
        Expression::Identifier(_)
        | Expression::ThisExpression(_)
        | Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::TemplateLiteral(template) => template.expressions.is_empty(),
        Expression::UnaryExpression(unary) => {
            unary.operator != UnaryOperator::Delete && is_repeatable_key(&unary.argument)
        }
        Expression::BinaryExpression(binary) => {
            Operator::from_binary(binary.operator).is_none()
                && is_repeatable_key(&binary.left)
                && is_repeatable_key(&binary.right)
        }
        Expression::ConditionalExpression(conditional) => {
            is_repeatable_key(&conditional.test)
                && is_repeatable_key(&conditional.consequent)
                && is_repeatable_key(&conditional.alternate)
        }
        _ => false,
    }
}

/// The member a compound assignment's target names under parentheses and
/// type assertions, if it names one.
fn target_member<'e, 'a>(target: &'e AssignmentTarget<'a>) -> Option<&'e MemberExpression<'a>> {
    let inner = match target {
        AssignmentTarget::TSAsExpression(it) => &it.expression,
        AssignmentTarget::TSSatisfiesExpression(it) => &it.expression,
        AssignmentTarget::TSNonNullExpression(it) => &it.expression,
        AssignmentTarget::TSTypeAssertion(it) => &it.expression,
        _ => return target.as_member_expression(),
    };
    strip_outer(inner).as_member_expression()
}

fn span_range(expression: &Expression<'_>) -> Range<u32> {
    let span = expression.span();
    span.start..span.end
}

const SIDE_EFFECT_FREE_COMMA: &str =
    "Left side of comma operator is unused and has no side effects.";
const NEVER_NULLISH_LEFT: &str =
    "Right operand of ?? is unreachable because the left operand is never nullish.";

impl<'s> Collector<'s> {
    fn in_scope(&self) -> bool {
        match self.mode {
            Some(Mode::Check) | None => self.tsover_depth > 0 || self.gpu_depth > 0,
            Some(Mode::Runtime) => self.tsover_depth > 0 && self.gpu_depth == 0,
        }
    }

    /// Records an edit and returns its sequence number.
    fn push(&mut self, position: u32, delete: u32, kind: EditKind, pieces: Vec<String>) -> u32 {
        self.sequence += 1;
        self.collected.edits.push(Edit {
            position,
            delete,
            kind,
            pieces,
            sequence: self.sequence,
        });
        self.sequence
    }

    fn replace(&mut self, range: Range<u32>, text: &str) {
        self.push(
            range.start,
            range.end - range.start,
            EditKind::Replace,
            vec![text.to_string()],
        );
    }

    /// A value of the `__tsover` namespace, by name, or `any`.
    fn sentinel(&self, name: &str) -> String {
        match self.sentinels {
            Sentinels::Namespace => format!("{SCAFFOLDING_PREFIX}.{name}"),
            Sentinels::Global => format!("globalThis.{SCAFFOLDING_PREFIX}.{name}"),
            Sentinels::Asserted => {
                let target = match name {
                    "skip" => format!("{SCAFFOLDING_PREFIX}.Skip"),
                    "nul" => "null".to_string(),
                    "undef" => "undefined".to_string(),
                    _ => return self.cast("0", "any"),
                };
                self.cast(&self.cast("0", "any"), &target)
            }
        }
    }

    /// `(value as target)`, in JavaScript `/** @type {target} */ (value)`.
    fn cast(&self, value: &str, target: &str) -> String {
        if self.javascript {
            format!("/** @type {{{target}}} */ ({value})")
        } else if let Some(inner) = value.strip_prefix('(').and_then(|v| v.strip_suffix(')')) {
            format!("({inner} as {target})")
        } else {
            format!("({value} as {target})")
        }
    }

    /// The second view of an operand, `copy satisfies unknown`: in
    /// JavaScript `/** @satisfies {unknown} */ (copy)`.
    fn view(&self, copy: &str) -> String {
        if self.javascript {
            format!("{JS_OPERAND_ANNOTATION} ({copy})")
        } else {
            format!("{copy} {OPERAND_ANNOTATION}")
        }
    }

    /// The source text of `start..end` on one line: comments and line
    /// breaks become spaces, so a copy adds no line, and each offset in it
    /// is that of the source text.
    fn copy(&self, start: u32, end: u32) -> String {
        let mut text = self.source[start as usize..end as usize].to_string();
        let blank = |text: &mut String, from: usize, to: usize| {
            let spaces = " ".repeat(to - from);
            text.replace_range(from..to, &spaces);
        };
        for comment in &self.comments {
            if comment.start < end && start < comment.end {
                let from = comment.start.max(start) - start;
                let to = comment.end.min(end) - start;
                blank(&mut text, from as usize, to as usize);
            }
        }
        let breaks: Vec<(usize, usize)> = text
            .char_indices()
            .filter(|&(_, ch)| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
            .map(|(at, ch)| (at, at + ch.len_utf8()))
            .collect();
        for (from, to) in breaks {
            blank(&mut text, from, to);
        }
        text
    }

    /// [`Self::copy`] of `start..end`, after the JSDoc cast in front of it
    /// if there is one: in JavaScript, `/** @type {T} */ (x).n` casts `(x)`.
    fn copy_cast(&self, start: u32, end: u32) -> String {
        let copy = self.copy(start, end);
        match self.cast_before(start) {
            Some(cast) => {
                let front = self.copy(cast.end, start);
                let comment = self.source[cast.start as usize..cast.end as usize]
                    .replace(['\n', '\r', '\u{2028}', '\u{2029}'], " ");
                format!("{comment}{front}{copy}")
            }
            None => copy,
        }
    }

    /// `start..end` as rewritten so far, on one line like [`Self::copy`],
    /// after the JSDoc cast in front of it: what an operator in it has
    /// become, where a copy of the text would type it as the stock checker
    /// does.
    fn rewritten_copy(&self, start: u32, end: u32) -> String {
        let mut inside: Vec<&Edit> = self
            .collected
            .edits
            .iter()
            .filter(|edit| {
                start <= edit.position
                    && edit.position + edit.delete <= end
                    && !(edit.kind == EditKind::Prefix && edit.position == end)
                    && !(edit.kind == EditKind::Suffix && edit.position == start)
            })
            .collect();
        if inside.is_empty() {
            return self.copy_cast(start, end);
        }
        inside.sort_by(|a, b| edit_order(a, b));
        let front = self.copy_cast(start, start);
        let mut text = front;
        let mut cursor = start;
        for edit in inside {
            text.push_str(&self.copy(cursor, edit.position));
            for piece in &edit.pieces {
                text.push_str(&piece.replace(['\n', '\r', '\u{2028}', '\u{2029}'], " "));
            }
            cursor = edit.position + edit.delete;
        }
        text.push_str(&self.copy(cursor, end));
        text
    }

    /// [`Self::rewritten_copy`] of `start..end` with the writes in it
    /// replaced by what they give, as [`Self::read_only_copy`] does them:
    /// what a copy of a target that writes can be typed as without writing
    /// again. None if one of them gives what nothing that only reads does,
    /// or if an operator was rewritten inside an assignment in it, whose
    /// edits at its ends cannot be told from those of what holds it.
    /// `whole` is the target itself; otherwise `start..end` is what an
    /// increment or decrement in it writes, whose edits at its ends are of
    /// what holds it.
    fn rewritten_read_only_copy(
        &self,
        start: u32,
        end: u32,
        writes: &[Write],
        whole: bool,
    ) -> Option<String> {
        // The outermost writes in the range, in source order.
        let mut outer: Vec<&Write> = Vec::new();
        for write in writes {
            let within = start <= write.span.start && write.span.end <= end;
            if within
                && outer
                    .last()
                    .is_none_or(|last| last.span.end <= write.span.start)
            {
                outer.push(write);
            }
        }
        let mut inside: Vec<&Edit> = Vec::new();
        for edit in &self.collected.edits {
            let (position, last) = (edit.position, edit.position + edit.delete);
            let insertion = edit.kind != EditKind::Replace;
            let at_ends = insertion && (position == start || position == end);
            if position < start
                || end < last
                || at_ends && !whole
                || whole && edit.kind == EditKind::Prefix && position == end
                || whole && edit.kind == EditKind::Suffix && position == start
            {
                continue;
            }
            let write = outer
                .iter()
                .find(|write| write.span.start <= position && last <= write.span.end);
            if let Some(write) = write {
                // An assignment is parenthesized where it is copied; an
                // increment holds nothing rewritten at its ends.
                let assignment = write.parenthesize;
                let before = position == write.span.start
                    && (edit.kind == EditKind::Suffix
                        || edit.kind == EditKind::Prefix && !assignment);
                let after =
                    position == write.span.end && (edit.kind != EditKind::Suffix || !assignment);
                if !before && !after {
                    if assignment {
                        return None;
                    }
                    continue;
                }
            }
            inside.push(edit);
        }
        inside.sort_by(|a, b| edit_order(a, b));
        let mut text = if whole {
            self.copy_cast(start, start)
        } else {
            String::new()
        };
        let mut cursor = start;
        let mut pending = outer.into_iter().peekable();
        let given = |text: &mut String, cursor: &mut u32, write: &Write| -> Option<()> {
            text.push_str(&self.copy(*cursor, write.span.start));
            let gives = write.gives?;
            let inner = self.rewritten_read_only_copy(gives.start, gives.end, writes, false)?;
            if write.parenthesize {
                text.push('(');
                text.push_str(&inner);
                text.push(')');
            } else {
                text.push_str(&inner);
            }
            *cursor = write.span.end;
            Some(())
        };
        for edit in inside {
            while let Some(write) = pending.next_if(|write| write.span.start < edit.position) {
                given(&mut text, &mut cursor, write)?;
            }
            text.push_str(&self.copy(cursor, edit.position));
            for piece in &edit.pieces {
                text.push_str(&piece.replace(['\n', '\r', '\u{2028}', '\u{2029}'], " "));
            }
            cursor = edit.position + edit.delete;
        }
        for write in pending {
            given(&mut text, &mut cursor, write)?;
        }
        text.push_str(&self.copy(cursor, end));
        Some(text)
    }

    /// The symbol an identifier refers to, if check mode resolved it.
    fn symbol_flags(&self, identifier: &IdentifierReference<'_>) -> Option<SymbolFlags> {
        let scoping = self.scoping.as_ref()?;
        let symbol = scoping
            .get_reference(identifier.reference_id.get()?)
            .symbol_id()?;
        Some(scoping.symbol_flags(symbol))
    }

    /// `expression` names a constant initialized with literals only: its
    /// type is a literal's, which no overload is declared on, and it may
    /// stand in a constant expression.
    fn is_constant(&self, expression: &Expression<'_>) -> bool {
        let Expression::Identifier(identifier) = expression else {
            return false;
        };
        match &self.scoping {
            Some(scoping) => identifier
                .reference_id
                .get()
                .and_then(|reference| scoping.get_reference(reference).symbol_id())
                .is_some_and(|symbol| self.constant_symbols.contains(&symbol)),
            None => self.constants.contains(identifier.name.as_str()),
        }
    }

    /// `expression` is a constant ([`Self::is_constant`]) or a member of an
    /// enum, `E.A`, which a constant expression may count on too.
    fn is_constant_operand(&self, expression: &Expression<'_>) -> bool {
        match expression {
            Expression::StaticMemberExpression(member) => self.may_name_enum(&member.object),
            _ => self.is_constant(expression) || self.is_imported(expression),
        }
    }

    /// `expression` names an enum, or may, which only the checker knows: an
    /// import, or a member of an import or a namespace, `X.E`. A constant
    /// expression may count on a member of it as on one of a local enum.
    fn may_name_enum(&self, expression: &Expression<'_>) -> bool {
        match expression {
            Expression::StaticMemberExpression(member) => {
                let mut object = &member.object;
                while let Expression::StaticMemberExpression(inner) = object {
                    object = &inner.object;
                }
                self.is_imported(object) || self.is_namespace(object)
            }
            _ => self.is_enum(expression) || self.is_imported(expression),
        }
    }

    /// `expression` names an import, which may be a constant or an enum of
    /// the module it is imported from.
    fn is_imported(&self, expression: &Expression<'_>) -> bool {
        let Expression::Identifier(identifier) = expression else {
            return false;
        };
        self.symbol_flags(identifier)
            .is_some_and(|flags| flags.intersects(SymbolFlags::Import))
    }

    /// `expression` names a namespace.
    fn is_namespace(&self, expression: &Expression<'_>) -> bool {
        let Expression::Identifier(identifier) = expression else {
            return false;
        };
        self.symbol_flags(identifier)
            .is_some_and(|flags| flags.intersects(SymbolFlags::ValueModule))
    }

    /// `expression` names an enum.
    fn is_enum(&self, expression: &Expression<'_>) -> bool {
        let Expression::Identifier(identifier) = expression else {
            return false;
        };
        match &self.scoping {
            Some(_) => self
                .symbol_flags(identifier)
                .is_some_and(|flags| flags.intersects(SymbolFlags::Enum)),
            None => self.enums.contains(identifier.name.as_str()),
        }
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
    /// widened when inferred from. A copy of a reference that writes would
    /// replay the write after the operands, so such a reference has none.
    fn twin(&self, operand: &Expression<'_>) -> Option<String> {
        match strip_parentheses(operand) {
            Expression::NullLiteral(_) => Some(self.sentinel("nul")),
            Expression::Identifier(identifier)
                if identifier.name == "undefined" && self.symbol_flags(identifier).is_none() =>
            {
                Some(self.sentinel("undef"))
            }
            Expression::UnaryExpression(unary) if unary.operator == UnaryOperator::Void => {
                Some(self.sentinel("undef"))
            }
            inner if is_reference(inner) => {
                let mut contents = TargetContents::default();
                contents.visit_expression(inner);
                let span = operand.span();
                (!contents.writes).then(|| self.view(&self.copy_cast(span.start, span.end)))
            }
            _ => None,
        }
    }

    /// `operand` can have no overload, by its syntax alone: it is a
    /// literal, the result of an operator no overload applies to, or a name
    /// declared with a primitive type, which no narrowing gives one. The
    /// patched checker warns about an operator outside scopes only where an
    /// operand has an overload, so an operator on two such operands needs
    /// neither a probe nor an explanation. Like the probes' `skip`, this
    /// counts on no overload being declared on the primitives themselves.
    fn cannot_overload(&self, operand: &Expression<'_>) -> bool {
        match strip_parentheses(operand) {
            Expression::NumericLiteral(_)
            | Expression::StringLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::TemplateLiteral(_)
            | Expression::UnaryExpression(_)
            | Expression::UpdateExpression(_)
            | Expression::PrivateInExpression(_) => true,
            Expression::Identifier(identifier) => self.names_primitive(identifier),
            // Inside a scope the arithmetic operators may be overloaded.
            Expression::BinaryExpression(binary) => {
                Operator::from_binary(binary.operator).is_none() || !self.in_scope()
            }
            Expression::AssignmentExpression(assignment) => match assignment.operator {
                AssignmentOperator::Assign => self.cannot_overload(&assignment.right),
                // `a ||= b` gives `a` or `b`.
                AssignmentOperator::LogicalAnd
                | AssignmentOperator::LogicalOr
                | AssignmentOperator::LogicalNullish => false,
                operator => Operator::from_assignment(operator).is_none() || !self.in_scope(),
            },
            Expression::ConditionalExpression(conditional) => {
                self.cannot_overload(&conditional.consequent)
                    && self.cannot_overload(&conditional.alternate)
            }
            Expression::LogicalExpression(logical) => {
                self.cannot_overload(&logical.left) && self.cannot_overload(&logical.right)
            }
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .last()
                .is_some_and(|last| self.cannot_overload(last)),
            _ => false,
        }
    }

    /// The variable `identifier` names is declared with literal types.
    fn names_literal_typed(&self, identifier: &IdentifierReference<'_>) -> bool {
        let Some(scoping) = &self.scoping else {
            return false;
        };
        identifier
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
            .is_some_and(|symbol| self.literal_typed.contains(&symbol))
    }

    /// The variable `identifier` names is read somewhere, or named in a type,
    /// or is not declared in the file.
    fn is_read(&self, identifier: &IdentifierReference<'_>) -> bool {
        let Some(scoping) = &self.scoping else {
            return true;
        };
        let Some(symbol) = identifier
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
        else {
            return true;
        };
        scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .any(|reference| {
                let reference = scoping.get_reference(*reference);
                reference.is_read() || reference.is_type()
            })
    }

    /// `expression` is `null` or `undefined` by its syntax: a variable it
    /// initializes takes the type of what it is assigned later.
    fn is_nullish(&self, expression: &Expression<'_>) -> bool {
        match strip_parentheses(expression) {
            Expression::NullLiteral(_) => true,
            Expression::Identifier(identifier) => {
                identifier.name == "undefined" && self.names_primitive(identifier)
            }
            Expression::UnaryExpression(unary) => unary.operator == UnaryOperator::Void,
            Expression::ConditionalExpression(conditional) => {
                self.is_nullish(&conditional.consequent) && self.is_nullish(&conditional.alternate)
            }
            Expression::LogicalExpression(logical) => {
                self.is_nullish(&logical.left) && self.is_nullish(&logical.right)
            }
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .last()
                .is_some_and(|last| self.is_nullish(last)),
            Expression::AssignmentExpression(assignment) => {
                assignment.operator == AssignmentOperator::Assign
                    && self.is_nullish(&assignment.right)
            }
            _ => false,
        }
    }

    /// `symbol` is written somewhere besides its declaration, or check
    /// mode did not resolve its references.
    fn is_written(&self, symbol: SymbolId) -> bool {
        let Some(scoping) = &self.scoping else {
            return true;
        };
        scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .any(|reference| scoping.get_reference(*reference).is_write())
    }

    /// `identifier` names a variable or parameter declared with a primitive
    /// type, or `undefined`.
    fn names_primitive(&self, identifier: &IdentifierReference<'_>) -> bool {
        let Some(scoping) = &self.scoping else {
            return false;
        };
        match identifier
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
        {
            Some(symbol) => self.primitives.contains(&symbol),
            None => identifier.name == "undefined",
        }
    }

    /// Records a variable or parameter whose declared type is a
    /// primitive's: its type annotation names primitives only, or, without
    /// one, its initializer is an operand that cannot overload, and not
    /// `null` or `undefined` if anything assigns to it again. JavaScript
    /// may declare any type in a JSDoc comment, so is left out.
    fn declare(
        &mut self,
        id: &BindingPattern<'_>,
        annotation: Option<&TSType<'_>>,
        init: Option<&Expression<'_>>,
    ) {
        let BindingPattern::BindingIdentifier(id) = id else {
            return;
        };
        if self.javascript {
            return;
        }
        if let Some(symbol) = id.symbol_id.get().filter(|_| match annotation {
            Some(annotation) => names_literal_types(annotation),
            None => init.is_some_and(asserts_literal_types),
        }) {
            self.literal_typed.insert(symbol);
        }
        // Without an annotation, what is assigned later narrows a variable
        // to the members of the type of its initializer, which are all
        // primitives, unless that is `null` or `undefined`: `let x = null`
        // takes the type of whatever it is assigned.
        let primitive = match annotation {
            Some(annotation) => is_primitive_type(annotation),
            None => init.is_some_and(|init| {
                self.cannot_overload(init)
                    && !(self.is_nullish(init)
                        && id
                            .symbol_id
                            .get()
                            .is_none_or(|symbol| self.is_written(symbol)))
            }),
        };
        // A declaration again may declare another type, which the checker
        // takes from the first.
        let redeclared = |symbol: SymbolId| {
            self.scoping
                .as_ref()
                .is_none_or(|scoping| !scoping.symbol_redeclarations(symbol).is_empty())
        };
        if let Some(symbol) = id
            .symbol_id
            .get()
            .filter(|&symbol| primitive && !redeclared(symbol))
        {
            self.primitives.insert(symbol);
        }
    }

    /// What a probe of an operator outside scopes takes for an operand: its
    /// second view where it has one, else a copy of it, which types the same
    /// where every operator in it is the builtin one, or `skip` for an
    /// operand no copy may stand for, and one that is the result of an
    /// operator. The builtin operators give primitives, which have no
    /// overloads, and `skip` stands for one.
    ///
    /// The copy only reads: the checker would type what follows a write in
    /// it as after the write, and see it written in the function the copy is
    /// in. A write is copied as what it gives, `n++` as `n` and `v = w` as
    /// `(w)`. A `yield` may be copied in a generator whose type is declared
    /// only: elsewhere what the generator is sent is inferred from it.
    fn probe_view(&self, operand: &Expression<'_>) -> ProbeView {
        let skip = || self.probe_twin(self.sentinel("skip"));
        if let Some(twin) = self.twin(operand) {
            return self.probe_twin(twin);
        }
        let inner = match strip_parentheses(operand) {
            Expression::AssignmentExpression(assignment)
                if assignment.operator == AssignmentOperator::Assign =>
            {
                &assignment.right
            }
            Expression::BinaryExpression(_)
            | Expression::UnaryExpression(_)
            | Expression::UpdateExpression(_)
            | Expression::AssignmentExpression(_)
            | Expression::PrivateInExpression(_) => return skip(),
            _ => operand,
        };
        let mut contents = TargetContents::default();
        contents.visit_expression(inner);
        if contents.unique || contents.yields && !self.typed_generator {
            return skip();
        }
        let span = inner.span();
        let (copy, verbatim) = if contents.writes {
            let mut writes = Writes::default();
            writes.visit_expression(inner);
            match self.read_only_copy(span.start, span.end, &writes.found) {
                Some(copy) => (copy, false),
                None => return skip(),
            }
        } else {
            (self.copy(span.start, span.end), true)
        };
        let front = match self.cast_before(span.start) {
            Some(cast) => self.source[cast.start as usize..span.start as usize]
                .replace(['\n', '\r', '\u{2028}', '\u{2029}'], " "),
            None => String::new(),
        };
        let whole = std::ptr::eq(inner, operand);
        ProbeView {
            pieces: if whole {
                [front, copy, String::new()]
            } else {
                [format!("({front}"), copy, ")".to_string()]
            },
            // Only a copy of the operand itself, as it is, is one.
            copies: whole && verbatim,
        }
    }

    /// A second view, or what stands in for an operand, as a probe takes
    /// it: a view is taken apart around the copy of its operand.
    fn probe_twin(&self, twin: String) -> ProbeView {
        let copy = if !self.is_view(&twin) {
            None
        } else if self.javascript {
            twin.strip_prefix(JS_OPERAND_ANNOTATION)
                .and_then(|rest| rest.strip_prefix(" ("))
                .and_then(|rest| rest.strip_suffix(')'))
                .map(|copy| {
                    [
                        format!("{JS_OPERAND_ANNOTATION} ("),
                        copy.to_string(),
                        ")".to_string(),
                    ]
                })
        } else {
            twin.strip_suffix(OPERAND_ANNOTATION)
                .and_then(|rest| rest.strip_suffix(' '))
                .map(|copy| {
                    [
                        String::new(),
                        copy.to_string(),
                        format!(" {OPERAND_ANNOTATION}"),
                    ]
                })
        };
        match copy {
            Some(pieces) => ProbeView {
                pieces,
                copies: true,
            },
            None => ProbeView {
                pieces: [String::new(), twin, String::new()],
                copies: false,
            },
        }
    }

    /// [`Self::copy`] of `start..end` with the writes in it replaced by what
    /// they give (see [`Self::probe_view`]), or none if one of them gives
    /// what nothing that only reads does.
    fn read_only_copy(&self, start: u32, end: u32, writes: &[Write]) -> Option<String> {
        let mut text = String::new();
        let mut cursor = start;
        for write in writes {
            if write.span.start < cursor || end < write.span.end {
                // Inside one replaced already, or outside this range.
                continue;
            }
            text.push_str(&self.copy(cursor, write.span.start));
            let given = write.gives?;
            let inner = self.read_only_copy(given.start, given.end, writes)?;
            if write.parenthesize {
                text.push('(');
                text.push_str(&inner);
                text.push(')');
            } else {
                text.push_str(&inner);
            }
            cursor = write.span.end;
        }
        text.push_str(&self.copy(cursor, end));
        Some(text)
    }

    /// In JavaScript, the JSDoc comment right in front of `start`: a cast of
    /// the parenthesized expression there, `/** @type {T} */ (x)`.
    fn cast_before(&self, start: u32) -> Option<Span> {
        if !self.javascript {
            return None;
        }
        let before = self
            .comments
            .partition_point(|comment| comment.end <= start)
            .checked_sub(1)?;
        let comment = self.comments[before];
        let between = &self.source[comment.end as usize..start as usize];
        (between.trim().is_empty() && comment.source_text(self.source).starts_with("/**"))
            .then_some(comment)
    }

    /// Where text in front of an operator expression goes: in front of a
    /// JSDoc cast of its left operand, which applies to what follows it.
    fn front(&self, start: u32) -> u32 {
        self.cast_before(start).map_or(start, |cast| cast.start)
    }

    /// Wraps an operator expression outside scopes in a probe of it (see
    /// [`Options::outside`]), which takes the views of its operands.
    fn probe(
        &mut self,
        site: OperatorSite,
        span: Span,
        views: [ProbeView; 2],
        names: [Option<String>; 2],
    ) {
        if self.sentinels == Sentinels::Asserted || self.constant_depth > 0 {
            return;
        }
        let syntactic = self.syntactic.remove(&key(span)).unwrap_or_default();
        let namespace = self.sentinel("outside");
        let namespace = namespace.strip_suffix(".outside").unwrap_or(&namespace);
        let offset = namespace.len() - SCAFFOLDING_PREFIX.len();
        let mut pieces = vec![format!("{namespace}.outside('{}', ", site.operator.token())];
        // Where the copy of each operand is, if its view has one.
        let mut copies = [None, None];
        for (side, view) in views.into_iter().enumerate() {
            if side == 1 {
                pieces.push(", ".to_string());
            }
            copies[side] = view.copies.then_some(pieces.len() + 1);
            pieces.extend(view.pieces);
        }
        pieces.push(").".to_string());
        let member = pieces.len();
        pieces.push(PROBE_METHOD.to_string());
        pieces.push("(".to_string());
        let sequence = self.push(self.front(span.start), 0, EditKind::Prefix, pieces);
        let at = |piece: usize| Inserted {
            sequence,
            piece,
            offset: 0,
        };
        let close = if syntactic.is_empty() { ")" } else { ", 4)" };
        let end = self.push(span.end, 0, EditKind::Suffix, vec![close.to_string()]);
        self.collected.rewrites.push(PendingRewrite {
            site,
            callee: Inserted {
                sequence,
                piece: 0,
                offset: offset as u32,
            },
            member: Some(at(member)),
            read: None,
            check: None,
            right_report: None,
            views: copies.map(|copy| copy.map(at)),
            end: Some(Inserted {
                sequence: end,
                piece: 0,
                offset: 0,
            }),
            names,
            syntactic,
            assigned: false,
            target: None,
            outside: true,
        });
    }

    /// Closes the helper call after the right operand. In check mode the
    /// call also takes the operands' second views, and the result is then
    /// read from a member named like the helper: reading a member is what
    /// makes the checker resolve operands typed by a type parameter through
    /// their constraint (see `globals.d.ts`). Its first argument says what
    /// kind of operator expression this is; `tail` holds the pieces of any
    /// further ones. Returns where the member's name is, the sequence
    /// number of the edit with the index of the first piece of `tail`, and
    /// where the views that copy an operand and the last piece are.
    fn close_call(
        &mut self,
        right_end: u32,
        operator: Operator,
        twins: [Option<String>; 2],
        mode: u8,
        tail: Vec<String>,
    ) -> (Inserted, usize, Closed) {
        let mut pieces = Vec::new();
        let mut views = [None, None];
        if twins.iter().any(Option::is_some) {
            for (side, twin) in twins.into_iter().enumerate() {
                pieces.push(" , ".to_string());
                let copies = twin.as_deref().is_some_and(|twin| self.is_view(twin));
                views[side] = copies.then_some(pieces.len());
                pieces.push(twin.unwrap_or_else(|| self.sentinel("skip")));
            }
        }
        pieces.push(").".to_string());
        let piece = pieces.len();
        pieces.push(operator.helper().to_string());
        // A plain binary expression needs no mode.
        pieces.push(match (mode, tail.is_empty()) {
            (0, true) => "()".to_string(),
            (_, true) => format!("({mode})"),
            (_, false) => format!("({mode}, "),
        });
        let first = pieces.len();
        if !tail.is_empty() {
            pieces.extend(tail);
            pieces.push(")".to_string());
        }
        let last = pieces.len() - 1;
        let sequence = self.push(right_end, 0, EditKind::Suffix, pieces);
        let at = |piece: usize| Inserted {
            sequence,
            piece,
            offset: 0,
        };
        let closed = Closed {
            views: views.map(|view| view.map(at)),
            end: at(last),
        };
        (at(piece), first, closed)
    }

    /// Whether a second view copies its operand, rather than standing in
    /// for it.
    fn is_view(&self, twin: &str) -> bool {
        if self.javascript {
            twin.starts_with(JS_OPERAND_ANNOTATION)
        } else {
            twin.ends_with(OPERAND_ANNOTATION)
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
            let quiet =
                self.cannot_overload(&expression.left) && self.cannot_overload(&expression.right);
            if quiet {
                self.collected.quiet.insert(token.start);
            }
            // What the stock checker says about the syntax is asked for all
            // the same.
            if self.probes && (!quiet || self.syntactic.contains_key(&key(expression.span))) {
                let views = [
                    self.probe_view(&expression.left),
                    self.probe_view(&expression.right),
                ];
                let names = [
                    entity_name(&expression.left),
                    entity_name(&expression.right),
                ];
                self.probe(site.clone(), expression.span, views, names);
            }
            self.collected.outside.push(site);
            return;
        }
        let Some(mode) = self.mode else { return };
        if mode == Mode::Runtime && self.native.contains(&token.start) {
            return;
        }

        let (helper, callee_offset) = self.helper_name(operator);
        let sequence = self.push(
            self.front(expression.span.start),
            0,
            EditKind::Prefix,
            vec![format!("{helper}(")],
        );
        let syntactic = self
            .syntactic
            .remove(&key(expression.span))
            .unwrap_or_default();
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
            check: None,
            right_report: None,
            views: [None, None],
            end: None,
            names: [
                entity_name(&expression.left),
                entity_name(&expression.right),
            ],
            syntactic,
            assigned: false,
            target: None,
            outside: false,
        });

        self.replace(token, ",");
        if mode == Mode::Check {
            let twins = [self.twin(&expression.left), self.twin(&expression.right)];
            let apart = self.reports_apart(left.start, right.start);
            let tail = if apart {
                vec![
                    "(__tsover_w, __tsover_r) => ".to_string(),
                    "__tsover_r".to_string(),
                    ".__tsover_right()".to_string(),
                ]
            } else {
                Vec::new()
            };
            let mode = if forced { 4 } else { 0 } + if apart { 16 } else { 0 };
            let (member, first, closed) = self.close_call(right.end, operator, twins, mode, tail);
            let pending = &mut self.collected.rewrites[rewrite];
            pending.member = Some(member);
            pending.views = closed.views;
            pending.end = Some(closed.end);
            pending.right_report = apart.then_some(Inserted {
                sequence: member.sequence,
                piece: first + 1,
                offset: 0,
            });
        } else {
            self.collected.rewrites[rewrite].end = Some(self.close_runtime(right.end));
        }
    }

    /// Closes a call in runtime mode after the right operand.
    fn close_runtime(&mut self, right_end: u32) -> Inserted {
        Inserted {
            sequence: self.push(right_end, 0, EditKind::Suffix, vec![")".to_string()]),
            piece: 0,
            offset: 0,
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
            let quiet = matches!(&expression.left,
                AssignmentTarget::AssignmentTargetIdentifier(identifier)
                    if self.names_primitive(identifier))
                && self.cannot_overload(&expression.right);
            if quiet {
                self.collected.quiet.insert(token.start);
            }
            if self.probes && (!quiet || self.syntactic.contains_key(&key(expression.span))) {
                let mut contents = TargetContents::default();
                contents.visit_assignment_target(&expression.left);
                let target_end = self.after_parentheses(left.end, token.start);
                let target = (!contents.writes)
                    .then(|| self.view(&self.copy(expression.span.start, target_end)));
                let views = [
                    self.probe_twin(target.unwrap_or_else(|| self.sentinel("skip"))),
                    self.probe_view(&expression.right),
                ];
                let names = [name, entity_name(&expression.right)];
                self.probe(site.clone(), expression.span, views, names);
            }
            self.collected.outside.push(site);
            return;
        }
        let Some(mode) = self.mode else { return };
        if mode == Mode::Runtime && self.native.contains(&token.start) {
            return;
        }
        let syntactic = self
            .syntactic
            .remove(&key(expression.span))
            .unwrap_or_default();
        let (helper, callee_offset) = self.helper_name(operator);
        let mut pending = PendingRewrite {
            site,
            callee: Inserted::default(),
            member: None,
            read: None,
            check: None,
            right_report: None,
            views: [None, None],
            end: None,
            names: [name, entity_name(&expression.right)],
            syntactic,
            assigned: false,
            target: None,
            outside: false,
        };
        if mode == Mode::Check {
            pending.callee.offset = callee_offset;
            self.check_compound(expression, operator, token, &helper, pending);
            return;
        }
        // A call in place of a statement that starts with the target would
        // start with a parenthesis, which may continue the line before. A
        // `void` in front cannot, and keeps the statement one statement.
        let guard = if self.statements.contains(&expression.span.start) {
            "void "
        } else {
            ""
        };
        let shape = self
            .keep_targets
            .then(|| self.kept_target(&expression.left))
            .flatten()
            .unwrap_or_else(|| self.target_shape(&expression.left));
        match shape {
            TargetShape::Repeatable => {
                // `a += b` becomes `a = __tsover_add(a, b)`.
                let target_end = self.after_parentheses(left.end, token.start);
                let target =
                    self.source[expression.span.start as usize..target_end as usize].to_string();
                let sequence = self.push(
                    target_end,
                    0,
                    EditKind::Suffix,
                    vec![" = ".to_string(), format!("{helper}("), target],
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 1,
                    offset: callee_offset,
                };
                self.replace(token, ",");
                pending.end = Some(self.close_runtime(right.end));
                self.collected.rewrites.push(pending);
            }
            TargetShape::Property { object, property } => {
                // `o.p += v` becomes a call that evaluates `o`, reads the
                // property, then evaluates `v`, like the operator does.
                // Parentheses and assertions around the target go away.
                let head = format!(
                    "{guard}((__tsover_o, __tsover_r = __tsover_o{property}) => (__tsover_v) => __tsover_o{property} = "
                );
                let start = expression.span.start;
                let sequence = self.push(
                    start,
                    object.start - start,
                    EditKind::Prefix,
                    vec![format!("{head}{helper}(__tsover_r, __tsover_v))(")],
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 0,
                    offset: head.len() as u32 + callee_offset,
                };
                self.replace(object.end..token.end, ")(");
                pending.end = Some(self.close_runtime(right.end));
                self.collected.rewrites.push(pending);
            }
            TargetShape::Element { object, key } => {
                // The key is passed in parentheses of its own: it may be a
                // comma expression.
                let (params, object_name, first) = match &object {
                    Some(object) => ("__tsover_o, __tsover_k", "__tsover_o", object.start),
                    // `super` itself is no value to pass: the call replaces it.
                    None => ("__tsover_k", "super", key.start),
                };
                let head = format!(
                    "{guard}(({params}, __tsover_r = {object_name}[__tsover_k]) => (__tsover_v) => {object_name}[__tsover_k] = "
                );
                let start = expression.span.start;
                let open = if object.is_some() { "" } else { "(" };
                let sequence = self.push(
                    start,
                    first - start,
                    EditKind::Prefix,
                    vec![format!("{head}{helper}(__tsover_r, __tsover_v))({open}")],
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 0,
                    offset: head.len() as u32 + callee_offset,
                };
                if let Some(object) = object {
                    self.replace(object.end..key.start, ", (");
                }
                self.replace(key.end..token.end, "))(");
                pending.end = Some(self.close_runtime(right.end));
                self.collected.rewrites.push(pending);
            }
            TargetShape::Kept { target, keys } => {
                // `o[f()].p += v` becomes `((__tsover_k0, __tsover_r =
                // o[__tsover_k0].p) => (__tsover_v) => o[__tsover_k0].p =
                // __tsover_add(__tsover_r, __tsover_v))((f()))(v)`: the keys
                // are evaluated once, each in parentheses of its own, as it
                // may be a comma expression.
                let params: Vec<String> =
                    (0..keys.len()).map(|n| format!("__tsover_k{n}")).collect();
                let head = format!(
                    "{guard}(({}, __tsover_r = {target}) => (__tsover_v) => {target} = ",
                    params.join(", ")
                );
                let start = expression.span.start;
                let sequence = self.push(
                    start,
                    keys[0].start - start,
                    EditKind::Prefix,
                    vec![format!("{head}{helper}(__tsover_r, __tsover_v))((")],
                );
                pending.callee = Inserted {
                    sequence,
                    piece: 0,
                    offset: head.len() as u32 + callee_offset,
                };
                for pair in keys.windows(2) {
                    self.replace(pair[0].end..pair[1].start, "), (");
                }
                self.replace(keys[keys.len() - 1].end..token.end, "))(");
                pending.end = Some(self.close_runtime(right.end));
                self.collected.rewrites.push(pending);
            }
        }
    }

    /// The shape of a compound assignment's target under
    /// [`Options::keep_targets`]: `None` for one that is no chain of
    /// members of a variable or `this`, which no compiler follows anyway.
    fn kept_target(&self, target: &AssignmentTarget<'_>) -> Option<TargetShape> {
        let mut member = target_member(target)?;
        let mut keys = Vec::new();
        loop {
            if let MemberExpression::ComputedMemberExpression(computed) = member {
                if !is_repeatable_key(&computed.expression) {
                    keys.push(span_range(&computed.expression));
                }
            }
            match strip_outer(member.object()) {
                Expression::Identifier(_) | Expression::ThisExpression(_) => break,
                object => member = object.as_member_expression()?,
            }
        }
        if keys.is_empty() {
            return Some(TargetShape::Repeatable);
        }
        keys.reverse();
        let span = target_member(target)?.span();
        let mut text = String::new();
        let mut at = span.start;
        for (n, key) in keys.iter().enumerate() {
            text.push_str(&self.source[at as usize..key.start as usize]);
            text.push_str(&format!("__tsover_k{n}"));
            at = key.end;
        }
        text.push_str(&self.source[at as usize..span.end as usize]);
        Some(TargetShape::Kept { target: text, keys })
    }

    /// `t += v` in check mode: `__tsover_add((t += __tsover.any, t) , v ,
    /// <views>).__tsover_add(<mode>, (__tsover_w) => t = __tsover_w)`, or
    /// `(__tsover_w, __tsover_r) => (t = __tsover_w,
    /// __tsover_r.__tsover_right())` with mode flag 16.
    ///
    /// The target stays where it is and is written there. That is where the
    /// checker reports what is wrong with reading and writing it, and it
    /// types the target afterwards as after any compound assignment, the base
    /// type of what it was. Adding `any` has it report nothing else of use. A
    /// copy then reads the target: as the checker reads a compound
    /// assignment's target, as that base type. A second copy, in a function
    /// that never runs, takes the value where the checker compares it with
    /// what the target accepts itself (see `globals.d.ts`). The copies are
    /// written out from the source text, so no operator in them is rewritten
    /// once more.
    fn check_compound(
        &mut self,
        expression: &AssignmentExpression<'_>,
        operator: Operator,
        token: Range<u32>,
        helper: &str,
        mut pending: PendingRewrite,
    ) {
        let start = expression.span.start;
        let target_end = self.after_parentheses(expression.left.span().end, token.start);
        let mut contents = TargetContents::default();
        contents.visit_assignment_target(&expression.left);
        // The copies type an operator in the target as it was rewritten. A
        // write in the target is copied as what it gives: a copy that writes
        // again would be typed after the write. One that gives nothing a
        // read can is copied as written.
        let read_only = if contents.writes {
            let mut writes = Writes::default();
            writes.visit_assignment_target(&expression.left);
            self.rewritten_read_only_copy(start, target_end, &writes.found, true)
        } else {
            Some(self.rewritten_copy(start, target_end))
        };
        let copied = read_only.is_some();
        let target = read_only.unwrap_or_else(|| self.copy_cast(start, target_end));
        pending.callee.sequence = self.push(
            self.front(start),
            0,
            EditKind::Prefix,
            vec![format!("{helper}((")],
        );
        let forced = !pending.syntactic.is_empty();
        let rewrite = self.collected.rewrites.len();
        self.collected.rewrites.push(pending);

        // Whatever the operator, `+=` with `any` checks nothing more. The
        // rest is inserted on its own: no use in it is one of the source.
        self.replace(token.clone(), "+=");
        let read = self.push(
            token.end,
            0,
            EditKind::Suffix,
            vec![
                format!(" {}, ", self.sentinel("any")),
                target.clone(),
                ") ,".to_string(),
            ],
        );
        let twins = [
            copied.then(|| self.view(&target)),
            self.twin(&expression.right),
        ];
        let mode = if self.unused.contains(&key(expression.span)) {
            1
        } else {
            2
        } + if forced { 4 } else { 0 }
            // Without the write of the copy, the value is checked here.
            + if !contents.yields && self.checked_by_target(expression) {
                8
            } else {
                0
            };
        // No arrow function may hold `yield`: the value goes unchecked then.
        let apart = !contents.yields && self.reports_apart(start, expression.right.span().start);
        let mode = mode + if apart { 16 } else { 0 };
        let asynchronous = if contents.awaits { "async " } else { "" };
        let tail = if contents.yields {
            Vec::new()
        } else if apart {
            vec![
                format!("{asynchronous}(__tsover_w, __tsover_r) => ("),
                target,
                " = __tsover_w, ".to_string(),
                "__tsover_r".to_string(),
                ".__tsover_right())".to_string(),
            ]
        } else {
            vec![
                format!("{asynchronous}(__tsover_w) => "),
                target,
                " = __tsover_w".to_string(),
            ]
        };
        let checked = !tail.is_empty();
        let right_end = expression.right.span().end;
        let (member, first, closed) = self.close_call(right_end, operator, twins, mode, tail);
        let pending = &mut self.collected.rewrites[rewrite];
        pending.member = Some(member);
        pending.views = closed.views;
        pending.end = Some(closed.end);
        pending.read = Some(Inserted {
            sequence: read,
            piece: 1,
            offset: 0,
        });
        pending.check = checked.then_some(Inserted {
            sequence: member.sequence,
            piece: first + 1,
            offset: 0,
        });
        pending.right_report = apart.then_some(Inserted {
            sequence: member.sequence,
            piece: first + 3,
            offset: 0,
        });
    }

    /// Directives apply by the line a diagnostic starts on: what is about a
    /// right operand on a line of its own is reported apart, on its line.
    fn reports_apart(&self, start: u32, right: u32) -> bool {
        self.directives
            && self.source[start as usize..right as usize]
                .contains(['\n', '\r', '\u{2028}', '\u{2029}'])
    }

    /// The checker compares a compound assignment's value with what its
    /// target accepts, rather than with the type it reads as: the target is
    /// a property access, whose setter may take another type, or a binding
    /// that cannot be assigned, which it compares with nothing.
    fn checked_by_target(&self, expression: &AssignmentExpression<'_>) -> bool {
        let parenthesized = expression.span.start < expression.left.span().start;
        match &expression.left {
            AssignmentTarget::StaticMemberExpression(_)
            | AssignmentTarget::ComputedMemberExpression(_)
            | AssignmentTarget::PrivateFieldExpression(_) => !parenthesized,
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => self
                .symbol_flags(identifier)
                .is_some_and(|flags| !is_writable(flags)),
            _ => false,
        }
    }

    /// How a compound assignment's target can be evaluated once at runtime.
    /// Reading a variable has no effects, but reading any member may run a
    /// getter, and calls or increments in a key must not run twice.
    fn target_shape(&self, target: &AssignmentTarget<'_>) -> TargetShape {
        let Some(member) = target_member(target) else {
            return TargetShape::Repeatable;
        };
        let object = member.object();
        let is_super = matches!(object, Expression::Super(_));
        let stable = is_super
            || matches!(
                strip_outer(object),
                Expression::Identifier(_) | Expression::ThisExpression(_)
            );
        let text = |span: Span| self.source[span.start as usize..span.end as usize].to_string();
        match member {
            MemberExpression::ComputedMemberExpression(member) => {
                let key = &member.expression;
                let simple_key = match strip_parentheses(key) {
                    Expression::Identifier(_)
                    | Expression::NumericLiteral(_)
                    | Expression::StringLiteral(_)
                    | Expression::BigIntLiteral(_) => true,
                    Expression::TemplateLiteral(template) => template.expressions.is_empty(),
                    _ => false,
                };
                if stable && simple_key {
                    TargetShape::Repeatable
                } else {
                    TargetShape::Element {
                        object: (!is_super).then(|| span_range(object)),
                        key: span_range(key),
                    }
                }
            }
            _ if stable => TargetShape::Repeatable,
            MemberExpression::StaticMemberExpression(member) => TargetShape::Property {
                object: span_range(object),
                property: format!(".{}", text(member.property.span)),
            },
            MemberExpression::PrivateFieldExpression(member) => TargetShape::Property {
                object: span_range(object),
                property: format!(".{}", text(member.field.span)),
            },
        }
    }

    /// `x = a + b`, rewritten: the checker compares the value with the base
    /// type of the variable's type, and narrows that base type by the value.
    /// It does so for an assignment of an arithmetic operator expression
    /// only (`isCompoundLikeAssignment`), and the rewritten value is a call.
    /// The diagnostics compare the value with the base type (see
    /// `compared_with_base_type`), and in check mode the variable is then
    /// written once more by a compound assignment, which narrows it to the
    /// base type of what the first write narrowed it to: `x = __tsover_add(a
    /// , b), x += __tsover.any` for a statement, and the two writes are the
    /// arguments of `__tsover.widened` where the value is used. That is the
    /// operator's result where it is an object (`let x;` or `x?: V`, which
    /// a write of `any` would leave as they were declared), and its base type
    /// where it is a primitive of a literal-typed variable.
    ///
    /// A compound assignment reads the variable too, so a variable nothing
    /// else reads gets no second write: what it narrows to does not matter,
    /// and the checker still says that its value is never read.
    fn compound_like(&mut self, expression: &AssignmentExpression<'_>) {
        let AssignmentTarget::AssignmentTargetIdentifier(variable) = &expression.left else {
            return;
        };
        let value = strip_parentheses(&expression.right).span();
        let Some(rewrite) = self.collected.rewrites.last_mut().filter(|rewrite| {
            !rewrite.site.compound && rewrite.site.expression == (value.start..value.end)
        }) else {
            return;
        };
        rewrite.assigned = true;
        if self.mode != Some(Mode::Check) || !self.is_read(variable) {
            return;
        }
        let left = expression.left.span();
        let target = self.copy(left.start, left.end);
        let unused = self.unused.contains(&key(expression.span));
        // The second write: `, x = ...` after a statement, `, x = ...)` as
        // the second argument of `widened`.
        let literal = self.names_literal_typed(variable);
        let any = self.sentinel("any");
        let (prefix, write, suffix) = if self.sentinels == Sentinels::Asserted {
            if !unused {
                return;
            }
            let write = if literal {
                format!(" = {any} + {any}")
            } else {
                format!(" += {any}")
            };
            (", ", write, "")
        } else {
            let write = if literal {
                let slot = self.sentinel("value");
                self.push(
                    self.front(expression.right.span().start),
                    0,
                    EditKind::Prefix,
                    vec![format!("{slot} = ")],
                );
                let base = self.sentinel("base");
                format!(" = {base}({slot}) + {base}({slot})")
            } else {
                format!(" += {any}")
            };
            if unused {
                (", ", write, "")
            } else {
                let widened = self.sentinel("widened");
                self.push(
                    self.front(expression.span.start),
                    0,
                    EditKind::Prefix,
                    vec![format!("{widened}(")],
                );
                (", ", write, ")")
            }
        };
        let sequence = self.push(
            expression.span.end,
            0,
            EditKind::Suffix,
            vec![prefix.to_string(), target, format!("{write}{suffix}")],
        );
        let copy = Inserted {
            sequence,
            piece: 1,
            offset: 0,
        };
        let index = self.collected.rewrites.len() - 1;
        self.collected.rewrites[index].target = Some((left.start..left.end, copy));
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
        let noted = self.syntactic.entry(key(operator)).or_default();
        let syntactic = Syntactic {
            code,
            range: range.start..range.end,
            message,
        };
        if !noted.contains(&syntactic) {
            noted.push(syntactic);
        }
    }

    /// A rewritten operator that `isSideEffectFree` would reach in
    /// `expression`, which it takes for free of side effects as written: the
    /// call it becomes is not.
    fn effect_free_operator(&self, expression: &Expression<'_>) -> Option<Span> {
        let inner = strip_parentheses(expression);
        if let Some(operator) = self.rewritten_operator(inner) {
            return Some(operator);
        }
        match inner {
            Expression::BinaryExpression(binary) => self
                .effect_free_operator(&binary.left)
                .or_else(|| self.effect_free_operator(&binary.right)),
            Expression::LogicalExpression(logical) => self
                .effect_free_operator(&logical.left)
                .or_else(|| self.effect_free_operator(&logical.right)),
            Expression::ConditionalExpression(conditional) => self
                .effect_free_operator(&conditional.consequent)
                .or_else(|| self.effect_free_operator(&conditional.alternate)),
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .iter()
                .find_map(|element| self.effect_free_operator(element)),
            _ => None,
        }
    }

    /// A rewritten operator that makes `getSyntacticNullishnessSemantics`
    /// say "sometimes" of `expression`, where it says "never" of the text as
    /// written: the operator becomes a call.
    fn never_nullish_operator(&self, expression: &Expression<'_>) -> Option<Span> {
        let inner = strip_outer(expression);
        if let Some(operator) = self.rewritten_operator(inner) {
            return Some(operator);
        }
        match inner {
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .last()
                .and_then(|last| self.never_nullish_operator(last)),
            Expression::ConditionalExpression(conditional)
                if self.never_nullish(&conditional.consequent)
                    && self.never_nullish(&conditional.alternate) =>
            {
                self.never_nullish_operator(&conditional.consequent)
                    .or_else(|| self.never_nullish_operator(&conditional.alternate))
            }
            // `a ?? b` is "never" if either side is: every such side must lose it.
            Expression::LogicalExpression(logical)
                if logical.operator == LogicalOperator::Coalesce =>
            {
                let mut found = None;
                for side in [&logical.left, &logical.right] {
                    if self.never_nullish(side) {
                        found = found.or(Some(self.never_nullish_operator(side)?));
                    }
                }
                found
            }
            _ => None,
        }
    }

    /// `getSyntacticNullishnessSemantics` says "never" of `expression` as
    /// written.
    fn never_nullish(&self, expression: &Expression<'_>) -> bool {
        match strip_outer(expression) {
            Expression::AwaitExpression(_)
            | Expression::CallExpression(_)
            | Expression::TaggedTemplateExpression(_)
            | Expression::ComputedMemberExpression(_)
            | Expression::StaticMemberExpression(_)
            | Expression::PrivateFieldExpression(_)
            | Expression::ChainExpression(_)
            | Expression::ImportMeta(_)
            | Expression::NewTarget(_)
            | Expression::ImportExpression(_)
            | Expression::NewExpression(_)
            | Expression::YieldExpression(_)
            | Expression::ThisExpression(_)
            | Expression::NullLiteral(_)
            | Expression::Identifier(_) => false,
            Expression::AssignmentExpression(assignment) => {
                Operator::from_assignment(assignment.operator).is_some()
                    || !matches!(
                        assignment.operator,
                        AssignmentOperator::Assign
                            | AssignmentOperator::LogicalOr
                            | AssignmentOperator::LogicalAnd
                            | AssignmentOperator::LogicalNullish
                    )
            }
            Expression::LogicalExpression(logical) => {
                logical.operator == LogicalOperator::Coalesce
                    && (self.never_nullish(&logical.left) || self.never_nullish(&logical.right))
            }
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .last()
                .is_some_and(|last| self.never_nullish(last)),
            Expression::ConditionalExpression(conditional) => {
                self.never_nullish(&conditional.consequent)
                    && self.never_nullish(&conditional.alternate)
            }
            _ => true,
        }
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
        let typed = function.generator && function.return_type.is_some();
        let outer = std::mem::replace(&mut self.typed_generator, typed);
        walk::walk_function(self, function, flags);
        self.typed_generator = outer;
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
                    let constant = |operand: &Expression<'_>| self.is_constant_operand(operand);
                    if is_literal_only(init, &constant) {
                        match id.symbol_id.get().filter(|_| self.scoping.is_some()) {
                            Some(symbol) => self.constant_symbols.insert(symbol),
                            None => {
                                !self.rebound.contains(id.name.as_str())
                                    && self.constants.insert(id.name.as_str())
                            }
                        };
                    }
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        self.declare(
            &declarator.id,
            declarator
                .type_annotation
                .as_ref()
                .map(|annotation| &annotation.type_annotation),
            declarator.init.as_ref(),
        );
        // An enum member may count on a constant initialized with literals
        // and other such constants: its initializer stays as it is.
        let fixed = matches!(&declarator.id, BindingPattern::BindingIdentifier(id)
                if id.symbol_id.get().is_some_and(|symbol| self.enum_constants.contains(&symbol)))
            && declarator.init.as_ref().is_some_and(|init| {
                is_literal_only(init, &|operand: &Expression<'_>| {
                    self.is_constant_operand(operand)
                })
            });
        self.constant_depth += u32::from(fixed);
        walk::walk_variable_declarator(self, declarator);
        self.constant_depth -= u32::from(fixed);
    }

    fn visit_formal_parameter(&mut self, parameter: &FormalParameter<'a>) {
        // A parameter typed by its initializer alone is typed by the
        // signature the function is passed for instead, if any.
        if let Some(annotation) = &parameter.type_annotation {
            self.declare(&parameter.pattern, Some(&annotation.type_annotation), None);
        }
        walk::walk_formal_parameter(self, parameter);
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
        // A member of an enum is typed by its enum, which no overload is
        // declared on.
        let constant = |expression: &Expression<'_>| match expression {
            Expression::Identifier(it) => {
                self.is_constant(expression)
                    || self.is_imported(expression)
                    || members.contains(&it.name.as_str())
            }
            Expression::StaticMemberExpression(member) => {
                matches!(&member.object, Expression::Identifier(object) if object.name == enum_name)
                    || self.may_name_enum(&member.object)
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
        self.enums.insert(enum_name);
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
                .find_map(|element| self.effect_free_operator(element));
            if let (Some(operator), Some(first)) = (operator, first) {
                let range = Span::new(first.start, element.span().end);
                self.note_syntactic(operator, 2695, range, SIDE_EFFECT_FREE_COMMA);
            }
        }
        walk::walk_sequence_expression(self, sequence);
    }

    fn visit_logical_expression(&mut self, expression: &LogicalExpression<'a>) {
        if expression.operator == LogicalOperator::Coalesce {
            if let Some(operator) = self.never_nullish_operator(&expression.left) {
                let range = strip_outer(&expression.left).span();
                self.note_syntactic(operator, 2869, range, NEVER_NULLISH_LEFT);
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
        } else if expression.operator == AssignmentOperator::Assign {
            self.compound_like(expression);
        }
    }
}

fn kind_rank(edit: &Edit) -> u8 {
    match edit.kind {
        EditKind::Suffix => 0,
        EditKind::Replace => 1,
        EditKind::Prefix => 2,
    }
}

/// The order edits apply in. At one offset: trailing text of inner
/// expressions first, then leading text of outer expressions first.
fn edit_order(a: &Edit, b: &Edit) -> std::cmp::Ordering {
    a.position
        .cmp(&b.position)
        .then(kind_rank(a).cmp(&kind_rank(b)))
        .then_with(|| match a.kind {
            EditKind::Prefix => b.sequence.cmp(&a.sequence),
            _ => a.sequence.cmp(&b.sequence),
        })
}

fn apply(source: &str, collected: Collected) -> Transformed {
    let Collected {
        mut edits,
        rewrites,
        ..
    } = collected;

    edits.sort_by(edit_order);

    let mut text = String::with_capacity(source.len() + edits.len() * 16);
    let mut segments = Vec::with_capacity(edits.len());
    let mut pieces_at: HashMap<u32, Vec<Range<u32>>> = HashMap::with_capacity(edits.len());
    let mut cursor = 0usize;

    for edit in &edits {
        let position = edit.position as usize;
        text.push_str(&source[cursor..position]);
        cursor = position + edit.delete as usize;
        let virtual_start = text.len();
        let mut ranges = Vec::with_capacity(edit.pieces.len());
        for piece in &edit.pieces {
            let start = text.len() as u32;
            text.push_str(piece);
            ranges.push(start..text.len() as u32);
        }
        pieces_at.insert(edit.sequence, ranges);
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
            let (callee_len, len) = if pending.outside {
                (SCAFFOLDING_PREFIX.len() as u32, PROBE_METHOD.len() as u32)
            } else {
                let len = pending.site.operator.helper().len() as u32;
                (len, len)
            };
            let callee = locate(pending.callee, callee_len);
            let end = pending.end.map_or(callee.end, |end| piece(end).end);
            Rewrite {
                helper: pending
                    .member
                    .map_or_else(|| callee.clone(), |member| locate(member, len)),
                callee,
                read: pending.read.map(piece),
                check: pending.check.map(piece),
                right_report: pending.right_report.map(piece),
                views: pending.views.map(|view| view.map(piece)),
                end,
                names: pending.names,
                syntactic: pending.syntactic,
                assigned: pending.assigned,
                target: pending.target.map(|(original, copy)| Copied {
                    original,
                    copy: piece(copy),
                }),
                outside: pending.outside,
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
    try_transform_with(source, file_name, mode, &Options::default())
}

/// [`try_transform`] with [`Options`].
pub fn try_transform_with(source: &str, file_name: &str, mode: Mode, options: &Options) -> Outcome {
    if !may_contain_scope(source) || !is_supported_file(file_name) {
        return Outcome::Unchanged;
    }
    match collect(source, file_name, Some(mode), options) {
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
        self.edited_placed(original, text, false)
    }

    /// [`edited`](Self::edited) for text inserted at `original` that is no
    /// part of an expression ending or starting there: it goes after the
    /// text the rewrite closed such an expression with, and in front of
    /// what it opened one with, a statement after `a += b` say.
    pub fn edited_apart(&self, original: u32, text: &str) -> Option<Transformed> {
        self.edited_placed(original..original, text, true)
    }

    fn edited_placed(&self, original: Range<u32>, text: &str, apart: bool) -> Option<Transformed> {
        let virtual_start = if apart {
            self.map.to_virtual_boundary(original.start)
        } else {
            self.map.to_virtual(original.start)
        };
        let virtual_end = if apart {
            virtual_start
        } else {
            self.map.to_virtual(original.end).max(virtual_start)
        };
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
            // What ends where text is inserted apart ends before it.
            let end = if apart && range.end == edit.start {
                range.end
            } else {
                shift_offset(range.end, edit, new_len)
            };
            start..end.max(start)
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
                check: rewrite
                    .check
                    .as_ref()
                    .map(|check| shift(check, &virtual_range)),
                right_report: rewrite
                    .right_report
                    .as_ref()
                    .map(|receiver| shift(receiver, &virtual_range)),
                views: rewrite
                    .views
                    .clone()
                    .map(|view| view.map(|view| shift(&view, &virtual_range))),
                end: if apart && rewrite.end == virtual_range.start {
                    rewrite.end
                } else {
                    shift_offset(rewrite.end, &virtual_range, new_len)
                },
                names: rewrite.names.clone(),
                assigned: rewrite.assigned,
                target: rewrite.target.as_ref().map(|target| Copied {
                    original: shift(&target.original, &original),
                    copy: shift(&target.copy, &virtual_range),
                }),
                outside: rewrite.outside,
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
/// The annotation check mode puts in front of operands in JavaScript.
const JS_OPERAND_ANNOTATION: &str = "/** @satisfies {unknown} */";
/// The method a probe of an operator outside scopes passes it to.
const PROBE_METHOD: &str = "__tsover_outside";

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// The names check mode writes besides the helpers and the namespace: the
/// parameters of the function a result read takes, the method that reports
/// on a right operand apart, and the method a probe passes its operator to.
const CHECK_NAMES: &[&str] = &["__tsover_w", "__tsover_r", "__tsover_right", PROBE_METHOD];

/// Whether a name is one the rewrite introduces: a helper, the `__tsover`
/// namespace, or another name check mode writes. `__tsover_test` is the
/// user's own.
pub fn is_scaffolding_name(name: &str) -> bool {
    name == SCAFFOLDING_PREFIX
        || Operator::from_helper(name).is_some()
        || CHECK_NAMES.contains(&name)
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
/// Without `scaffold`, any text may be the rewrite's. `fresh_calls` says
/// whether a helper call in fresh text may be a copy of the rewrite's: not
/// where the user writes helper calls of their own, which a copy could be
/// of as well. Such a call then stays as it is.
///
/// `None` when the text does not parse, when the copies the rewrite made of
/// an operand no longer agree with it, so the result would lose an edit, or
/// when the result does not read as the operators recovered.
pub fn untransform(
    virtual_text: &str,
    file_name: &str,
    fresh: &[Range<u32>],
    scaffold: Option<&[Range<u32>]>,
    fresh_calls: bool,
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
        fresh: Ranges::new(fresh),
        scaffold: scaffold.map(Ranges::new),
        fresh_calls,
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
    let mut recovered: Vec<(u32, Operator, bool)> = inverter
        .operators
        .iter()
        .map(|recovered| {
            (
                map.to_original(recovered.at) + recovered.space,
                recovered.operator,
                recovered.compound,
            )
        })
        .collect();
    recovered.sort_unstable_by_key(|&(at, ..)| at);
    if !recovered.is_empty() && !reads_as(&text, source_type, &recovered) {
        return None;
    }
    let operators = recovered.into_iter().map(|(at, ..)| at).collect();
    Some(Inverse {
        text,
        map,
        operators,
    })
}

/// Whether `text` parses with each recovered operator, at its offset, the
/// operator of an expression between its operands: no token ran into a
/// neighbour, as `+` into the `++` of `++c`, or `/` into a regular
/// expression.
fn reads_as(text: &str, source_type: SourceType, recovered: &[(u32, Operator, bool)]) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return false;
    }
    let mut found = OperatorGaps::default();
    found.visit_program(&parsed.program);
    // Gaps lie between the operands, so no two of them overlap.
    found.gaps.sort_unstable_by_key(|gap| gap.0);
    recovered.iter().all(|&(at, operator, compound)| {
        let len = operator.token().len() as u32 + u32::from(compound);
        let before = found.gaps.partition_point(|gap| gap.0 <= at);
        before.checked_sub(1).is_some_and(|index| {
            let (_, right_start, found_operator, found_compound) = found.gaps[index];
            at + len <= right_start && found_operator == operator && found_compound == compound
        })
    })
}

/// The gaps between the operands of the overloadable operator expressions
/// in a program, and their operators.
#[derive(Default)]
struct OperatorGaps {
    gaps: Vec<(u32, u32, Operator, bool)>,
}

impl<'a> Visit<'a> for OperatorGaps {
    fn visit_binary_expression(&mut self, expression: &BinaryExpression<'a>) {
        if let Some(operator) = Operator::from_binary(expression.operator) {
            let (left, right) = (expression.left.span(), expression.right.span());
            self.gaps.push((left.end, right.start, operator, false));
        }
        walk::walk_binary_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, expression: &AssignmentExpression<'a>) {
        if let Some(operator) = Operator::from_assignment(expression.operator) {
            let (left, right) = (expression.left.span(), expression.right.span());
            self.gaps.push((left.end, right.start, operator, true));
        }
        walk::walk_assignment_expression(self, expression);
    }
}

/// Whether two characters next to each other would read as one token, or
/// begin a comment: `+` before `+`, `-` before `-`, `/` before `/` or `*`.
fn glues(before: u8, after: u8) -> bool {
    matches!(
        (before, after),
        (b'+', b'+') | (b'-', b'-') | (b'/', b'/') | (b'/', b'*')
    )
}

/// An operator put back in place of a helper call.
struct Recovered {
    /// Where the token went in the virtual text: the comma it replaces, or
    /// the `+=` of the write of a compound assignment's target.
    at: u32,
    /// The space put in front of it.
    space: u32,
    operator: Operator,
    compound: bool,
}

/// A probe of an operator outside scopes the rewrite made, read apart.
struct Probe<'c, 'a> {
    operator: Operator,
    /// The name of the method the operator expression is passed to.
    method: Span,
    expression: &'c Expression<'a>,
    /// The copies of the left and the right operand the views hold.
    views: [Option<Span>; 2],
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
    /// For a compound assignment, the write of the target the left operand
    /// starts with, and the copy of the target after it.
    write: Option<(&'c AssignmentExpression<'a>, &'c Expression<'a>)>,
    /// The copies of the left and the right operand the second views hold.
    views: [Option<Span>; 2],
    /// The copy of a compound assignment's target the value is written to
    /// in the function after the mode, `(__tsover_w) => t = __tsover_w`.
    tail: Option<Span>,
}

impl HelperCall<'_, '_> {
    /// How tightly the operator the call stands for binds.
    fn precedence(&self) -> Precedence {
        if self.write.is_some() {
            Precedence::Assign
        } else {
            self.operator.precedence()
        }
    }
}

struct Untransformer<'s> {
    source: &'s str,
    /// Text the edits wrote, and what is left of the text the rewrite
    /// inserted (all of it, where nothing is known): [`Ranges`].
    fresh: Ranges,
    scaffold: Option<Ranges>,
    /// Requirements of parents, by the span of the child.
    context: HashMap<(u32, u32), Slot>,
    edits: Vec<UntransformEdit>,
    /// The operators put back.
    operators: Vec<Recovered>,
    /// Whether a helper call in fresh text may be a copy of the rewrite's.
    fresh_calls: bool,
    /// A rewrite was found that cannot be turned back.
    failed: bool,
}

/// Disjoint ranges of a text, the empty ones left out, in order: whether a
/// range touches one is a binary search.
struct Ranges(Vec<Range<u32>>);

impl Ranges {
    fn new(ranges: &[Range<u32>]) -> Self {
        let mut ranges: Vec<Range<u32>> = ranges
            .iter()
            .filter(|range| range.start < range.end)
            .cloned()
            .collect();
        ranges.sort_unstable_by_key(|range| range.start);
        Self(ranges)
    }

    /// Whether any of the ranges shares a character with `range`.
    fn touch(&self, range: Range<u32>) -> bool {
        let first = self.0.partition_point(|own| own.end <= range.start);
        self.0.get(first).is_some_and(|own| own.start < range.end)
    }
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

/// `__tsover`, or `globalThis.__tsover`: the namespace the rewrite reads
/// its stand-ins and probes from.
fn is_namespace(expression: &Expression<'_>) -> bool {
    match expression {
        Expression::Identifier(identifier) => identifier.name == SCAFFOLDING_PREFIX,
        Expression::StaticMemberExpression(member) => {
            member.property.name == SCAFFOLDING_PREFIX
                && matches!(&member.object, Expression::Identifier(object) if object.name == "globalThis")
        }
        _ => false,
    }
}

/// The kind number a result read takes: none, or a small integer literal,
/// which the functions that stand for the write of a target may follow.
fn read_mode(read: &CallExpression<'_>) -> Option<u32> {
    match read.arguments.as_slice() {
        [] => Some(0),
        [argument, ..] => match argument.as_expression()? {
            Expression::NumericLiteral(number)
                if number.value.fract() == 0.0 && (0.0..32.0).contains(&number.value) =>
            {
                Some(number.value as u32)
            }
            _ => None,
        },
    }
}

/// The target a result read's function writes the value to, `t` of
/// `(__tsover_w) => t = __tsover_w` or of `(__tsover_w, __tsover_r) => (t =
/// __tsover_w, ...)`.
fn tail_copy(read: &CallExpression<'_>) -> Option<Span> {
    let Expression::ArrowFunctionExpression(arrow) = read.arguments.get(1)?.as_expression()? else {
        return None;
    };
    let body = match &arrow.body {
        ArrowFunctionBody::FunctionBody(body) => match body.statements.first()? {
            Statement::ExpressionStatement(statement) => &statement.expression,
            _ => return None,
        },
        body => body.as_expression()?,
    };
    let write = match strip_parentheses(body) {
        Expression::SequenceExpression(sequence) => sequence.expressions.first()?,
        body => body,
    };
    match write {
        Expression::AssignmentExpression(write) => Some(write.left.span()),
        _ => None,
    }
}

/// `text` without comments and white space.
fn without_trivia(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        if rest.starts_with("//") {
            rest = rest.find('\n').map_or("", |at| &rest[at..]);
        } else if rest.starts_with("/*") {
            rest = rest[2..].find("*/").map_or("", |at| &rest[at + 4..]);
        } else {
            if !ch.is_whitespace() {
                out.push(ch);
            }
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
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
        self.fresh.touch(offset..offset + 1)
    }

    /// Whether text starting at `offset` was inserted by the rewrite, as far
    /// as is known.
    fn is_inserted(&self, offset: u32) -> bool {
        self.scaffold
            .as_ref()
            .is_none_or(|scaffold| scaffold.touch(offset..offset + 1))
    }

    /// Whether text starting at `offset` is the rewrite's own, or came with
    /// a change.
    fn is_ours(&self, offset: u32) -> bool {
        self.is_fresh(offset) || self.is_inserted(offset)
    }

    /// Whether the name of a helper call starting at `offset` may be the
    /// rewrite's: inserted by it, or written by a change where no helper
    /// call of the user's own could have been copied.
    fn is_ours_call(&self, offset: u32) -> bool {
        self.is_inserted(offset) || (self.fresh_calls && self.is_fresh(offset))
    }

    /// The helper call of the shape check mode writes,
    /// `__tsover_add(a, b[, a', b']).__tsover_add(mode?, ...)`, if `call` is
    /// one the rewrite made: its callee and the name it is read through are
    /// the rewrite's own text, or were written by the compiler.
    fn helper_call_of<'c, 'a>(&self, call: &'c CallExpression<'a>) -> Option<HelperCall<'c, 'a>> {
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        let Expression::CallExpression(inner) = &member.object else {
            return None;
        };
        let (operator, callee) = helper_of(inner)?;
        let name = member.property.span.start;
        if member.property.name.as_str() != operator.helper()
            || member.optional
            || inner.optional
            || !self.is_ours_call(callee)
            || !self.is_ours_call(name)
        {
            return None;
        }
        read_mode(call)?;
        if inner.arguments.len() != 2 && inner.arguments.len() != 4 {
            return None;
        }
        let left = inner.arguments[0].as_expression()?;
        let view = |index: usize| {
            inner
                .arguments
                .get(index)
                .and_then(|argument| self.view_copy(argument.as_expression()?))
        };
        Some(HelperCall {
            operator,
            left,
            right: inner.arguments[1].as_expression()?,
            write: self.compound_write(left),
            views: [view(2), view(3)],
            tail: tail_copy(call),
        })
    }

    /// The copy of its operand a second view holds: `x` of `x satisfies
    /// unknown`, or of `/** @satisfies {unknown} */ (x)`.
    fn view_copy(&self, view: &Expression<'_>) -> Option<Span> {
        match view {
            Expression::TSSatisfiesExpression(view)
                if matches!(view.type_annotation, TSType::TSUnknownKeyword(_)) =>
            {
                Some(view.expression.span())
            }
            Expression::ParenthesizedExpression(view)
                if self.source[..view.span.start as usize]
                    .trim_end()
                    .ends_with(JS_OPERAND_ANNOTATION) =>
            {
                Some(view.expression.span())
            }
            _ => None,
        }
    }

    /// Whether the copies the rewrite made of something still read like
    /// it, where a change touched any of them. Copies are on one line and
    /// without comments.
    fn agree(&self, spans: &[Span]) -> bool {
        if !spans.iter().any(|span| self.touches_fresh(*span)) {
            return true;
        }
        let text =
            |span: &Span| without_trivia(&self.source[span.start as usize..span.end as usize]);
        let first = text(&spans[0]);
        spans[1..].iter().all(|span| text(span) == first)
    }

    /// Whether the second views of a helper call still copy its operands,
    /// `left` standing for the left one. A view that no longer does would
    /// take a change with it when it goes, so the call is not turned back.
    fn operands_agree(&mut self, helper: &HelperCall<'_, '_>, left: Span) -> bool {
        let agree = [left, helper.right.span()]
            .into_iter()
            .zip(helper.views)
            .all(|(operand, view)| view.is_none_or(|view| self.agree(&[operand, view])));
        if !agree {
            self.failed = true;
        }
        agree
    }

    /// The write of the target and the copy of the target after it, if `left`
    /// is how check mode writes the left operand of a compound assignment:
    /// `(t += __tsover.any, t)`.
    fn compound_write<'c, 'a>(
        &self,
        left: &'c Expression<'a>,
    ) -> Option<(&'c AssignmentExpression<'a>, &'c Expression<'a>)> {
        let Expression::ParenthesizedExpression(left) = left else {
            return None;
        };
        let Expression::SequenceExpression(sequence) = &left.expression else {
            return None;
        };
        match sequence.expressions.as_slice() {
            [Expression::AssignmentExpression(write), copy] if self.adds_any(write) => {
                Some((write, copy))
            }
            _ => None,
        }
    }

    /// `t += __tsover.any`, the write of a target check mode adds, or the
    /// second write of a variable assigned an operator expression, `x =
    /// __tsover.base(__tsover.value) + __tsover.base(__tsover.value)` (or
    /// `x = __tsover.any + __tsover.any`).
    fn adds_any(&self, write: &AssignmentExpression<'_>) -> bool {
        let right = write.right.span();
        let text = &self.source[right.start as usize..right.end as usize];
        let any = text.ends_with(&format!("{SCAFFOLDING_PREFIX}.any"));
        let value = write.operator == AssignmentOperator::Assign
            && text.ends_with(&format!("{SCAFFOLDING_PREFIX}.value)"));
        matches!(
            write.operator,
            AssignmentOperator::Addition | AssignmentOperator::Assign
        ) && self.is_ours(right.start)
            && (any || value)
    }

    /// The value in `__tsover.value = <value>`, how check mode passes on
    /// what a variable is assigned (see `adds_any`), if the rewrite made it.
    fn slot_value<'c, 'a>(
        &self,
        write: &'c AssignmentExpression<'a>,
    ) -> Option<&'c Expression<'a>> {
        let left = write.left.span();
        let name = &self.source[left.start as usize..left.end as usize];
        (write.operator == AssignmentOperator::Assign
            && self.is_ours(left.start)
            && name.ends_with(&format!("{SCAFFOLDING_PREFIX}.value")))
        .then_some(&write.right)
    }

    /// The assignment inside `__tsover.widened(x = ..., x = __tsover.any +
    /// __tsover.any)`, if `call` is one the rewrite made.
    fn widened<'c, 'a>(&self, call: &'c CallExpression<'a>) -> Option<&'c Expression<'a>> {
        let callee = call.callee.span();
        let [oxc_ast::ast::Argument::AssignmentExpression(_), oxc_ast::ast::Argument::AssignmentExpression(write)] =
            call.arguments.as_slice()
        else {
            return None;
        };
        let name = &self.source[callee.start as usize..callee.end as usize];
        (self.is_ours(callee.start)
            && name.ends_with(&format!("{SCAFFOLDING_PREFIX}.widened"))
            && self.adds_any(write))
        .then(|| call.arguments[0].as_expression())
        .flatten()
    }

    /// Whether any of the text in `span` came with a change, rather than
    /// from the rewrite.
    fn touches_fresh(&self, span: Span) -> bool {
        self.fresh.touch(span.start..span.end)
    }

    /// How tightly an expression binds, as an operand on the given side.
    fn binding(&self, expression: &Expression<'_>, left: bool) -> Precedence {
        match expression {
            Expression::CallExpression(call) => match self.helper_call_of(call) {
                Some(helper) => helper.precedence(),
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

    /// Where the arguments of a call starting at `start` begin: after its
    /// opening parenthesis and the white space after it, at `limit` at the
    /// latest.
    fn after_open(&self, start: u32, limit: u32) -> u32 {
        let text = &self.source[start as usize..limit as usize];
        let Some(open) = text.find('(') else {
            return limit;
        };
        let rest = &text[open + 1..];
        let blank = rest.len() - rest.trim_start().len();
        start + (open + 1 + blank) as u32
    }

    /// Puts the operator token in place of the comma. In fresh text it is
    /// spaced like the rewrite spaces it; anywhere, it is kept apart from a
    /// neighbour it would run into, as `+` into `++c`.
    fn operator(&mut self, comma: u32, operator: Operator) {
        let token = operator.token();
        let bytes = self.source.as_bytes();
        let previous = comma.checked_sub(1).map(|at| bytes[at as usize]);
        let next = bytes.get(comma as usize + 1).copied();
        let fresh = self.is_fresh(comma);
        let spaced =
            |neighbour: Option<u8>| neighbour.is_some_and(|byte| byte.is_ascii_whitespace());
        let first = token.as_bytes()[0];
        let last = token.as_bytes()[token.len() - 1];
        let before =
            !spaced(previous) && (fresh || previous.is_some_and(|byte| glues(byte, first)));
        let after = !spaced(next) && (fresh || next.is_some_and(|byte| glues(last, byte)));
        let text = format!(
            "{}{token}{}",
            if before { " " } else { "" },
            if after { " " } else { "" }
        );
        self.push(comma..comma + 1, text, EditKind::Replace);
        self.operators.push(Recovered {
            at: comma,
            space: u32::from(before),
            operator,
            compound: false,
        });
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
        if let Some((write, copy)) = helper.write {
            return self.compound_call(call, &helper, write, copy);
        }
        let (left, right) = (helper.left, helper.right);
        if !self.operands_agree(&helper, left.span()) {
            return false;
        }
        let Some(comma) = self.comma(left.span().end, right.span().start) else {
            return false;
        };
        let slot = self.context.get(&key(call.span)).copied();
        let precedence = helper.precedence();
        let wrap = needs_parentheses(precedence, false, slot);
        let (open, close) = if wrap { ("(", ")") } else { ("", "") };
        let kind = |text: &str| {
            if text.is_empty() {
                EditKind::Prefix
            } else {
                EditKind::Replace
            }
        };
        // A comment in front of the left operand, as a JSDoc cast, stays.
        let opened = self.after_open(call.span.start, left.span().start);
        self.push(call.span.start..opened, open, kind(open));
        self.operand(
            left,
            Some(Slot::Operand {
                precedence,
                left: true,
            }),
            true,
        );
        self.operator(comma, helper.operator);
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

    /// `__tsover.outside('+', a', b').__tsover_outside(a + b)` is how check
    /// mode probes an operator outside scopes: the operator expression is
    /// where it was, and the probe around it goes with the views it takes.
    fn probe(&mut self, call: &CallExpression<'_>) -> bool {
        let Some(probe) = self.probe_of(call) else {
            return false;
        };
        let expression = probe.expression;
        let operands = match expression {
            Expression::BinaryExpression(binary) => Operator::from_binary(binary.operator)
                .map(|operator| (operator, binary.left.span(), binary.right.span())),
            // The view of a compound assignment's target copies it from the
            // start of the expression, with any parentheses around it.
            Expression::AssignmentExpression(write) => Operator::from_assignment(write.operator)
                .map(|operator| {
                    let right = write.right.span();
                    let token = self.source[..right.start as usize]
                        .rfind(&format!("{}=", operator.token()))
                        .map_or(right.start, |at| at as u32);
                    (operator, Span::new(expression.span().start, token), right)
                }),
            _ => None,
        };
        let Some((operator, left, right)) = operands else {
            return false;
        };
        if probe.operator != operator {
            return false;
        }
        let agree = [left, right]
            .into_iter()
            .zip(probe.views)
            .all(|(operand, view)| view.is_none_or(|view| self.agree(&[operand, view])));
        if !agree {
            // The probe would take a change to a copy with it.
            self.failed = true;
            return false;
        }
        let close = &self.source[expression.span().end as usize..call.span.end as usize];
        if close.contains('/') {
            // A comment there would go with the probe.
            return false;
        }
        let slot = self.context.get(&key(call.span)).copied();
        let wrap = needs_parentheses(self.binding(expression, false), false, slot);
        let (open, close) = if wrap { ("(", ")") } else { ("", "") };
        let opened = self.after_open(probe.method.end, expression.span().start);
        let kind = if wrap {
            EditKind::Replace
        } else {
            EditKind::Prefix
        };
        self.push(call.span.start..opened, open, kind);
        self.visit_expression(expression);
        self.push(
            expression.span().end..call.span.end,
            close,
            EditKind::Suffix,
        );
        true
    }

    /// The probe `call` is, if the rewrite made it: its namespace and the
    /// method it passes the operator expression to are the rewrite's own
    /// text, or were written by the compiler.
    fn probe_of<'c, 'a>(&self, call: &'c CallExpression<'a>) -> Option<Probe<'c, 'a>> {
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        let Expression::CallExpression(inner) = &member.object else {
            return None;
        };
        let Expression::StaticMemberExpression(outside) = &inner.callee else {
            return None;
        };
        if member.property.name.as_str() != PROBE_METHOD
            || outside.property.name.as_str() != "outside"
            || member.optional
            || inner.optional
            || !is_namespace(&outside.object)
            || !self.is_ours_call(outside.span.start)
            || !self.is_ours_call(member.property.span.start)
        {
            return None;
        }
        let expression = match call.arguments.as_slice() {
            [expression] => expression.as_expression()?,
            [expression, mode] => {
                let Some(Expression::NumericLiteral(_)) = mode.as_expression() else {
                    return None;
                };
                expression.as_expression()?
            }
            _ => return None,
        };
        let [operator, left, right] = inner.arguments.as_slice() else {
            return None;
        };
        let Some(Expression::StringLiteral(operator)) = operator.as_expression() else {
            return None;
        };
        let view = |view: &Expression<'_>| match view {
            Expression::StaticMemberExpression(stand_in) if is_namespace(&stand_in.object) => None,
            _ => Some(self.view_copy(view).unwrap_or(view.span())),
        };
        Some(Probe {
            operator: Operator::from_token(operator.value.as_str()?)?,
            method: member.property.span,
            expression,
            views: [view(left.as_expression()?), view(right.as_expression()?)],
        })
    }

    /// `__tsover_add((t += __tsover.any, t) , x, ...).__tsover_add(1, ...)` is
    /// how check mode writes `t += x`, and `t -= x` likewise: the target is
    /// where it was, and the operator token was replaced.
    fn compound_call(
        &mut self,
        call: &CallExpression<'_>,
        helper: &HelperCall<'_, '_>,
        write: &AssignmentExpression<'_>,
        copy: &Expression<'_>,
    ) -> bool {
        let (left, right) = (helper.left, helper.right);
        let (target, copy) = (write.left.span(), copy.span());
        // Folding up keeps the target alone: every copy of it must agree.
        let copies = [Some(target), Some(copy), helper.tail];
        let copies: Vec<Span> = copies.into_iter().flatten().collect();
        if !self.agree(&copies) {
            // Folding up would lose one of them, and keeping both would
            // evaluate the target twice.
            self.failed = true;
            return false;
        }
        if !self.operands_agree(helper, target) {
            return false;
        }
        let Some(comma) = self.comma(left.span().end, right.span().start) else {
            return false;
        };
        let Some(token) = self.source[target.end as usize..write.right.span().start as usize]
            .rfind("+=")
            .map(|at| target.end + at as u32)
        else {
            return false;
        };
        let slot = self.context.get(&key(call.span)).copied();
        let wrap = needs_parentheses(Precedence::Assign, false, slot);
        let (open, close) = if wrap { ("(", ")") } else { ("", "") };
        let kind = if wrap {
            EditKind::Replace
        } else {
            EditKind::Prefix
        };
        self.push(call.span.start..target.start, open, kind);
        self.visit_assignment_target(&write.left);
        // `+=` is the token the write of the target has; the rest of the
        // write, the copy and the comma go.
        let spaced = self
            .source
            .as_bytes()
            .get(comma as usize + 1)
            .is_some_and(u8::is_ascii_whitespace);
        let space = if self.is_fresh(comma) && !spaced {
            " "
        } else {
            ""
        };
        self.push(
            token..token + 2,
            format!("{}={space}", helper.operator.token()),
            EditKind::Replace,
        );
        self.push(token + 2..comma + 1, "", EditKind::Suffix);
        self.operators.push(Recovered {
            at: token,
            space: 0,
            operator: helper.operator,
            compound: true,
        });
        // An assignment takes anything but a comma expression on its right,
        // `yield` and another assignment included.
        self.operand(
            right,
            Some(Slot::Operand {
                precedence: Precedence::Spread,
                left: false,
            }),
            false,
        );
        // The second views and the result read.
        self.push(right.span().end..call.span.end, close, EditKind::Suffix);
        true
    }
}

impl<'a> Visit<'a> for Untransformer<'_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        let primary = |expression: &Expression<'_>| (key(expression.span()), Slot::Primary);
        let asserted = |expression: &Expression<'_>| {
            let slot = Slot::Operand {
                precedence: Precedence::Compare,
                left: true,
            };
            (key(expression.span()), slot)
        };
        let entries: Vec<((u32, u32), Slot)> = match kind {
            AstKind::StaticMemberExpression(it) => vec![primary(&it.object)],
            AstKind::ComputedMemberExpression(it) => vec![primary(&it.object)],
            AstKind::PrivateFieldExpression(it) => vec![primary(&it.object)],
            AstKind::CallExpression(it) => vec![primary(&it.callee)],
            AstKind::NewExpression(it) => vec![primary(&it.callee)],
            AstKind::TaggedTemplateExpression(it) => vec![primary(&it.tag)],
            AstKind::TSNonNullExpression(it) => vec![primary(&it.expression)],
            // `x as T` binds like a comparison, more loosely than any operator
            // put back but an assignment: `(t += x) as T`.
            AstKind::TSAsExpression(it) => vec![asserted(&it.expression)],
            AstKind::TSSatisfiesExpression(it) => vec![asserted(&it.expression)],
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

    fn visit_assignment_expression(&mut self, write: &AssignmentExpression<'a>) {
        // `x = __tsover.value = <value>`: the write of the value goes.
        if let Expression::AssignmentExpression(inner) = &write.right {
            if let Some(value) = self.slot_value(inner) {
                self.visit_assignment_target(&write.left);
                self.push(inner.span.start..value.span().start, "", EditKind::Prefix);
                self.visit_expression(value);
                return;
            }
        }
        walk::walk_assignment_expression(self, write);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(inner) = self.widened(call) {
            // `__tsover.widened(x = a + b, x = __tsover.any + __tsover.any)`
            // is how check mode writes a used `x = a + b`.
            self.push(call.span.start..inner.span().start, "", EditKind::Prefix);
            self.visit_expression(inner);
            self.push(inner.span().end..call.span.end, "", EditKind::Suffix);
        } else if !self.helper_call(call) && !self.probe(call) {
            walk::walk_call_expression(self, call);
        }
    }

    /// `x = __tsover_add(a , b).__tsover_add(), x = __tsover.any + __tsover.any` is how
    /// check mode writes the statement `x = a + b`: the write after it goes.
    fn visit_sequence_expression(&mut self, sequence: &SequenceExpression<'a>) {
        let mut previous: Option<&Expression<'a>> = None;
        for element in &sequence.expressions {
            match (previous, element) {
                (Some(previous), Expression::AssignmentExpression(write))
                    if self.is_ours(write.span.start) && self.adds_any(write) =>
                {
                    // The write goes, its copy of the target with it.
                    if let Expression::AssignmentExpression(assignment) = previous {
                        if !self.agree(&[assignment.left.span(), write.left.span()]) {
                            self.failed = true;
                        }
                    }
                    self.push(previous.span().end..write.span.end, "", EditKind::Suffix);
                }
                _ => self.visit_expression(element),
            }
            previous = Some(element);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`super::untransform`] where helper calls in fresh text may be the
    /// rewrite's.
    fn untransform(
        text: &str,
        file_name: &str,
        fresh: &[Range<u32>],
        scaffold: Option<&[Range<u32>]>,
    ) -> Option<Inverse> {
        super::untransform(text, file_name, fresh, scaffold, true)
    }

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
            "'use tsover';\n__tsover_pow((this.p.v += __tsover.any, this.p.v) , 2 , this.p.v satisfies unknown , __tsover.skip).__tsover_pow(9, (__tsover_w) => this.p.v = __tsover_w);"
        );
    }

    #[test]
    fn check_mode_passes_second_views_and_modes() {
        for (source, expected) in [
            // References are read twice; literal `null` and `undefined` have
            // views of their own; anything else has none.
            (
                "o.x = a + null;",
                "o.x = __tsover_add(a , null , a satisfies unknown , __tsover.nul).__tsover_add();",
            ),
            (
                "o.x = f() * undefined;",
                "o.x = __tsover_mul(f() , undefined , __tsover.skip , __tsover.undef).__tsover_mul();",
            ),
            (
                "o.x = void 0 - a.b;",
                "o.x = __tsover_sub(void 0 , a.b , __tsover.undef , a.b satisfies unknown).__tsover_sub();",
            ),
            ("o.x = f() % g();", "o.x = __tsover_mod(f() , g()).__tsover_mod();"),
            // A compound assignment, its value unused and used. The target
            // is written where it is, and copies read it and take the value.
            (
                "let a; a += b;",
                "let a; __tsover_add((a += __tsover.any, a) , b , a satisfies unknown , b satisfies unknown).__tsover_add(1, (__tsover_w) => a = __tsover_w);",
            ),
            (
                "y = (a -= b);",
                "y = (__tsover_sub((a += __tsover.any, a) , b , a satisfies unknown , b satisfies unknown).__tsover_sub(2, (__tsover_w) => a = __tsover_w));",
            ),
            // A binding that cannot be written, and a target that writes,
            // copied as what its writes give.
            (
                "const c = 1; c *= 2;",
                "const c = 1; __tsover_mul((c += __tsover.any, c) , 2 , c satisfies unknown , __tsover.skip).__tsover_mul(9, (__tsover_w) => c = __tsover_w);",
            ),
            (
                "a[i++] /* i */ += 2;",
                "__tsover_add((a[i++] /* i */ += __tsover.any, a[i]) , 2 , a[i] satisfies unknown , __tsover.skip).__tsover_add(9, (__tsover_w) => a[i] = __tsover_w);",
            ),
            (
                "(v + i++).n += 1;",
                "__tsover_add(((__tsover_add(v , i++ , v satisfies unknown , __tsover.skip).__tsover_add()).n += __tsover.any, (__tsover_add(v , i , v satisfies unknown , __tsover.skip).__tsover_add()).n) , 1 , (__tsover_add(v , i , v satisfies unknown , __tsover.skip).__tsover_add()).n satisfies unknown , __tsover.skip).__tsover_add(9, (__tsover_w) => (__tsover_add(v , i , v satisfies unknown , __tsover.skip).__tsover_add()).n = __tsover_w);",
            ),
            // An assignment rewritten inside is copied as written.
            (
                "o[(k = a * b)] += 1;",
                "__tsover_add((o[(__tsover.widened(k = __tsover_mul(a , b , a satisfies unknown , b satisfies unknown).__tsover_mul(), k += __tsover.any))] += __tsover.any, o[(k = a * b)]) , 1).__tsover_add(9, (__tsover_w) => o[(k = a * b)] = __tsover_w);",
            ),
            (
                "async function g() { (a[await k]\n) -= 1; }",
                "async function g() { __tsover_sub(((a[await k]\n) += __tsover.any, (a[await k] )) , 1 , (a[await k] ) satisfies unknown , __tsover.skip).__tsover_sub(1, async (__tsover_w) => (a[await k] ) = __tsover_w); }",
            ),
            // A shadowed `undefined` is no literal.
            (
                "function u(undefined: any) { return undefined + null; }",
                "function u(undefined: any) { return __tsover_add(undefined , null , undefined satisfies unknown , __tsover.nul).__tsover_add(); }",
            ),
            // The checker reports on the syntax around the operator.
            (
                "o.x = (a + 1, 0);",
                "o.x = (__tsover_add(a , 1 , a satisfies unknown , __tsover.skip).__tsover_add(4), 0);",
            ),
            // A variable assigned an operator's value is written once more.
            (
                "x = a * b;",
                "x = __tsover_mul(a , b , a satisfies unknown , b satisfies unknown).__tsover_mul(), x += __tsover.any;",
            ),
            // One declared with literal types, by an annotation or an
            // assertion, is written its base type.
            (
                "let y = 1 as 1 | 2; y = y + 1;",
                "let y = 1 as 1 | 2; y = __tsover.value = __tsover_add(y , 1 , y satisfies unknown , __tsover.skip).__tsover_add(), y = __tsover.base(__tsover.value) + __tsover.base(__tsover.value);",
            ),
            (
                "let z = <const>'a'; z = z + b;",
                "let z = <const>'a'; z = __tsover.value = __tsover_add(z , b , z satisfies unknown , b satisfies unknown).__tsover_add(), z = __tsover.base(__tsover.value) + __tsover.base(__tsover.value);",
            ),
            // The syntax error stays the checker's.
            ("o.x = -a ** 2;", "o.x = -a ** 2;"),
            // A local of the helper's name does not hide the helper.
            (
                "function g(__tsover_add: number) { return a + 1; }",
                "function g(__tsover_add: number) { return globalThis.__tsover_add(a , 1 , a satisfies unknown , __tsover.skip).__tsover_add(); }",
            ),
            // Nor do locals named `__tsover` and `globalThis` hide the namespace.
            (
                "const __tsover = {}; function g(globalThis: {}) { return a + 1; }",
                "const __tsover = {}; function g(globalThis: {}) { return __tsover_add(a , 1 , a satisfies unknown , (0 as any as __tsover.Skip)).__tsover_add(); }",
            ),
            (
                "const __tsover = {}; o.x = a + 1;",
                "const __tsover = {}; o.x = globalThis.__tsover_add(a , 1 , a satisfies unknown , globalThis.__tsover.skip).__tsover_add();",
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
        // A statement that would start with a parenthesis starts with `void`
        // instead, which no line before it can continue.
        assert_eq!(
            runtime("'use tsover';\nclass D extends B { m() { super[k()] -= 1; } }"),
            "'use tsover';\nclass D extends B { m() { void ((__tsover_k, __tsover_r = super[__tsover_k]) => (__tsover_v) => super[__tsover_k] = __tsover_sub(__tsover_r, __tsover_v))((k()))( 1); } }"
        );
        // An inserted semicolon would be the whole body of the `if`.
        assert_eq!(
            runtime("'use tsover';\nif (c) o()[k] += 1;"),
            "'use tsover';\nif (c) void ((__tsover_o, __tsover_k, __tsover_r = __tsover_o[__tsover_k]) => (__tsover_v) => __tsover_o[__tsover_k] = __tsover_add(__tsover_r, __tsover_v))(o(), (k))( 1);"
        );
    }

    #[test]
    fn tolerates_unicode_whitespace_around_operators() {
        assert_eq!(
            runtime("'use tsover';\nx = a\u{a0}+\u{feff}b;"),
            "'use tsover';\nx = __tsover_add(a\u{a0},\u{feff}b);"
        );
    }

    /// Svelte tells what changed by the assignments to each variable, so a
    /// target it can follow stays one: written out again where its keys
    /// read the same twice, and written with the keys passed in otherwise.
    #[test]
    fn kept_targets_stay_assignment_targets() {
        let options = Options {
            keep_targets: true,
            ..Options::default()
        };
        let kept = |source: &str| {
            transform_with(source, "file.ts", Mode::Runtime, &options)
                .unwrap()
                .text
        };
        let cases = [
            (
                "data.stats.count += 2;",
                "data.stats.count = __tsover_add(data.stats.count , 2);",
            ),
            (
                "$store.a.b -= 1;",
                "$store.a.b = __tsover_sub($store.a.b , 1);",
            ),
            (
                "this.list[0]['n'] *= k;",
                "this.list[0]['n'] = __tsover_mul(this.list[0]['n'] , k);",
            ),
            (
                "(data!.rows[i] as any).v += 2;",
                "(data!.rows[i] as any).v = __tsover_add((data!.rows[i] as any).v , 2);",
            ),
            (
                "data[data.length - 1] += 2;",
                "void ((__tsover_k0, __tsover_r = data[__tsover_k0]) => (__tsover_v) => data[__tsover_k0] = __tsover_add(__tsover_r, __tsover_v))((__tsover_sub(data.length , 1)))( 2);",
            ),
            (
                "rows[next()].cells[j++].v += x;",
                "void ((__tsover_k0, __tsover_k1, __tsover_r = rows[__tsover_k0].cells[__tsover_k1].v) => (__tsover_v) => rows[__tsover_k0].cells[__tsover_k1].v = __tsover_add(__tsover_r, __tsover_v))((next()), (j++))( x);",
            ),
            // A key with an operator the scope rewrites is evaluated once,
            // as rewritten.
            (
                "m[a + b].v += 1;",
                "void ((__tsover_k0, __tsover_r = m[__tsover_k0].v) => (__tsover_v) => m[__tsover_k0].v = __tsover_add(__tsover_r, __tsover_v))((__tsover_add(a , b)))( 1);",
            ),
            // No variable is written: as without the option.
            (
                "f().x += 1;",
                "void ((__tsover_o, __tsover_r = __tsover_o.x) => (__tsover_v) => __tsover_o.x = __tsover_add(__tsover_r, __tsover_v))(f())( 1);",
            ),
        ];
        for (source, expected) in cases {
            assert_eq!(
                kept(&format!("'use tsover';\n{source}")),
                format!("'use tsover';\n{expected}"),
                "{source}"
            );
        }
        // Without the option, a chain is evaluated once.
        assert!(runtime("'use tsover';\ndata.stats.count += 2;").contains("__tsover_o"));
    }

    #[test]
    fn computed_targets_are_evaluated_once() {
        assert_eq!(
            runtime("'use tsover';\nm[(a + b).x] -= (c);"),
            "'use tsover';\nvoid ((__tsover_o, __tsover_k, __tsover_r = __tsover_o[__tsover_k]) => (__tsover_v) => __tsover_o[__tsover_k] = __tsover_sub(__tsover_r, __tsover_v))(m, ((__tsover_add(a , b)).x))( (c));"
        );
        // A getter may return another object each time; parentheses and
        // assertions around the target are no part of either argument.
        assert_eq!(
            runtime("'use tsover';\nx = (o.p['n']!) += 3;"),
            "'use tsover';\nx = ((__tsover_o, __tsover_k, __tsover_r = __tsover_o[__tsover_k]) => (__tsover_v) => __tsover_o[__tsover_k] = __tsover_add(__tsover_r, __tsover_v))(o.p, ('n'))( 3);"
        );
    }

    #[test]
    fn marks_two_reads_of_one_reference() {
        assert_eq!(
            check("'use tsover';\no.x = v * v;"),
            "'use tsover';\no.x = __tsover_mul(v , v , v satisfies unknown , v satisfies unknown).__tsover_mul();"
        );
        assert_eq!(
            check("'use tsover';\no.x = a.b + (a.b);"),
            "'use tsover';\no.x = __tsover_add(a.b , (a.b) , a.b satisfies unknown , (a.b) satisfies unknown).__tsover_add();"
        );
        // Calls may return something different each time.
        assert_eq!(
            check("'use tsover';\no.x = f() * f();"),
            "'use tsover';\no.x = __tsover_mul(f() , f()).__tsover_mul();"
        );
    }

    #[test]
    fn leaves_other_operators_and_constant_contexts_alone() {
        let source = "'use tsover';\nenum E { A = 1 + 2 }\nx = a << b | -c; i++; y = +d;";
        assert_eq!(check(source), source);
    }

    #[test]
    fn skips_declaration_files() {
        let source = "'use tsover';\nconst c = a + b;";
        assert!(transform(source, "file.d.ts", Mode::Check).is_none());
        assert!(transform(source, "file.js", Mode::Check).is_some());
        assert!(transform(source, "file.tsx", Mode::Check).is_some());
    }

    #[test]
    fn annotates_javascript_with_jsdoc() {
        let check = |source: &str| transform(source, "file.js", Mode::Check).unwrap().text;
        assert_eq!(
            check("'use tsover';\nconst c = a +\n  b;\nx -= null;"),
            "'use tsover';\nconst c = __tsover_add(a ,\n  b , /** @satisfies {unknown} */ (a) , /** @satisfies {unknown} */ (b)).__tsover_add();\n\
             __tsover_sub((x += __tsover.any, x) , null , /** @satisfies {unknown} */ (x) , __tsover.nul).__tsover_sub(1, (__tsover_w) => x = __tsover_w);"
        );
        assert_eq!(
            check("'use tsover';\nconst __tsover = 1;\nfunction f(globalThis) { return a * null; }"),
            "'use tsover';\nconst __tsover = 1;\nfunction f(globalThis) { return __tsover_mul(a , null , /** @satisfies {unknown} */ (a) , /** @type {null} */ (/** @type {any} */ (0))).__tsover_mul(); }"
        );
    }

    #[test]
    fn keeps_jsdoc_casts_on_their_operands() {
        let source = "'use tsover';\nconst c = /** @type {V} */ (z) * 2;";
        assert_eq!(
            transform(source, "file.js", Mode::Check).unwrap().text,
            "'use tsover';\nconst c = __tsover_mul(/** @type {V} */ (z) , 2 , /** @satisfies {unknown} */ (/** @type {V} */ (z)) , __tsover.skip).__tsover_mul();"
        );
        // In a compound assignment's target too, and in each copy of it.
        let source = "'use tsover';\n/** @type {T} */ (z).n += 1;";
        assert_eq!(
            transform(source, "file.js", Mode::Check).unwrap().text,
            "'use tsover';\n__tsover_add((/** @type {T} */ (z).n += __tsover.any, /** @type {T} */ (z).n) , 1 , /** @satisfies {unknown} */ (/** @type {T} */ (z).n) , __tsover.skip).__tsover_add(9, (__tsover_w) => /** @type {T} */ (z).n = __tsover_w);"
        );
    }

    #[test]
    fn copies_targets_as_rewritten() {
        // An operator in a compound assignment's target is read and written
        // as what it was rewritten to.
        assert_eq!(
            check("'use tsover';\n(v + 1).n -= 2;"),
            "'use tsover';\n__tsover_sub(((__tsover_add(v , 1 , v satisfies unknown , __tsover.skip).__tsover_add()).n += __tsover.any, (__tsover_add(v , 1 , v satisfies unknown , __tsover.skip).__tsover_add()).n) , 2 , (__tsover_add(v , 1 , v satisfies unknown , __tsover.skip).__tsover_add()).n satisfies unknown , __tsover.skip).__tsover_sub(9, (__tsover_w) => (__tsover_add(v , 1 , v satisfies unknown , __tsover.skip).__tsover_add()).n = __tsover_w);"
        );
    }

    #[test]
    fn probes_operators_outside_scopes() {
        let options = Options {
            outside: true,
            ..Options::default()
        };
        let probe = |source: &str, file: &str| {
            transform_with(source, file, Mode::Check, &options).map(|output| output.text)
        };
        // Off by default: a file without scopes is left alone.
        assert!(transform("const c = a + b;", "file.ts", Mode::Check).is_none());
        assert!(transform_with("const c = a + b;", "file.ts", Mode::Runtime, &options).is_none());
        assert_eq!(
            probe("const c = a + f() * 2;\nx += 1;", "file.ts").unwrap(),
            "const c = __tsover.outside('+', a satisfies unknown, __tsover.skip).__tsover_outside(a + __tsover.outside('*', f(), 2).__tsover_outside(f() * 2));\n\
             __tsover.outside('+', x satisfies unknown, 1).__tsover_outside(x += 1);"
        );
        // What may not be copied is skipped; the syntax is asked about.
        assert_eq!(
            probe("o[i++] + g(j = 1);\nconst c = (a + b, 0);", "file.ts").unwrap(),
            "__tsover.outside('+', o[i], g((1))).__tsover_outside(o[i++] + g(j = 1));\n\
             const c = (__tsover.outside('+', a satisfies unknown, b satisfies unknown).__tsover_outside(a + b, 4), 0);"
        );
        // Literals and constant contexts stay as they are.
        assert_eq!(
            probe("const c = 1 + 2;\nenum E { B = 1, A = 1 + B }", "file.ts"),
            None
        );
        // In JavaScript a cast stays in front of its operand.
        assert_eq!(
            probe("const c = /** @type {V} */ (z) * 2;", "file.js").unwrap(),
            "const c = __tsover.outside('*', /** @satisfies {unknown} */ (/** @type {V} */ (z)), 2).__tsover_outside(/** @type {V} */ (z) * 2);"
        );
        // A local `__tsover` is reached through `globalThis`.
        let output = transform_with(
            "const __tsover = 1;\nconst c = v * 2;",
            "file.ts",
            Mode::Check,
            &options,
        )
        .unwrap();
        assert!(output.text.contains(
            "globalThis.__tsover.outside('*', v satisfies unknown, 2).__tsover_outside(v * 2)"
        ));
        let probe = output
            .rewrites
            .iter()
            .find(|rewrite| rewrite.outside)
            .unwrap();
        let text = |range: &Range<u32>| &output.text[range.start as usize..range.end as usize];
        assert_eq!(text(&probe.callee), "__tsover");
        assert_eq!(text(&probe.helper), "__tsover_outside");
        // Probes are no rewrites of the operators.
        let token = probe.site.token.start;
        assert!(output.rewrite_at_token(token).is_none());
    }

    #[test]
    fn leaves_native_operators_alone() {
        let source = "'use tsover';\nconst c = a + b * d;\nx -= 1;";
        let native = [
            source.find('*').unwrap() as u32,
            source.find("-=").unwrap() as u32,
        ];
        let options = Options {
            native: native.into_iter().collect(),
            ..Options::default()
        };
        assert_eq!(
            transform_with(source, "file.ts", Mode::Runtime, &options)
                .unwrap()
                .text,
            "'use tsover';\nconst c = __tsover_add(a , b * d);\nx -= 1;"
        );
        // Check mode rewrites them all.
        let check = transform_with(source, "file.ts", Mode::Check, &options).unwrap();
        assert_eq!(check.rewrites.len(), 3);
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

    #[test]
    fn probes_only_operators_an_operand_of_which_may_overload() {
        // Literals, results of builtin operators and names declared with a
        // primitive type have no overload: an operator on two of them is
        // neither probed nor explained.
        let source = "declare let n: number, s: string | 1, u: unknown, k: K;
type K = number;
const a = n * 2 + s;
const b = `${u}` + typeof u + -u + (n < 1) * n++;
function f(x: number, y: 1 | 2, z?: bigint) { let i = 0; i += x; return [x * y, z ** z, i * y]; }
const c = n ? 1 : 2;
const d = c * (n ? 'a' : n) + (n || 2) * 2;
const e = u * 2 + k * n + n * w;
function g() { 'use tsover'; const m = n * 2; return m * 2; }
let t = n * 2 + s;
t = t * 2;
";
        let options = Options {
            outside: true,
            ..Options::default()
        };
        let output = transform_with(source, "file.ts", Mode::Check, &options).unwrap();
        let probed: Vec<&str> = output
            .rewrites
            .iter()
            .filter(|rewrite| rewrite.outside)
            .map(|rewrite| {
                let site = &rewrite.site;
                &source[site.expression.start as usize..site.expression.end as usize]
            })
            .collect();
        // `u` may narrow to anything, `K` may be any type, and `w` is not
        // declared here.
        assert_eq!(probed, ["u * 2", "k * n", "n * w"]);
        let explained: Vec<&str> = overloadable_operators_outside_scopes(source, "file.ts")
            .iter()
            .map(|site| &source[site.expression.start as usize..site.expression.end as usize])
            .collect();
        assert_eq!(explained, ["u * 2", "k * n", "n * w"]);
        // JSDoc may declare any type in JavaScript.
        let output = transform_with(
            "/** @param {V} x */\nfunction f(x = 0) { let i = 0; return [x * 2, i * 2]; }",
            "file.js",
            Mode::Check,
            &options,
        )
        .unwrap();
        assert_eq!(
            output
                .rewrites
                .iter()
                .filter(|rewrite| rewrite.outside)
                .count(),
            2
        );
    }

    #[test]
    fn a_name_bound_twice_is_no_constant_at_run_time() {
        // Names are not resolved at run time: the parameter is no constant
        // because an unrelated constant is spelled like it.
        let rewritten = runtime(
            "'use tsover';\nconst x = 7;\nfunction score(x: Vec) {\n  enum Scores { total = x + x }\n  return Scores.total;\n}",
        );
        assert!(
            rewritten.contains("total = __tsover_add(x , x)"),
            "{rewritten}"
        );
        // Bound once, it is one, and the member stays constant.
        let rewritten = runtime("'use tsover';\nconst y = 2;\nenum E { a = y + y }");
        assert!(!rewritten.contains("__tsover_add"), "{rewritten}");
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
            "'use tsover';\nx = (a + 1); x = a - b, y = c * d;\nasync function g() { a[await k] -= 1; }".to_string(),
            "'use tsover';\nx = a *\n  // @ts-expect-error\n  b;\nx *=\n  // @ts-ignore\n  b;".to_string(),
            "'use tsover';\nfunction* g() { t += yield 1; t -= yield* h(); }\nasync function f() { t *= await p; }".to_string(),
            "'use tsover';\nt += u = v; t -= (a, b); t **= () => 1;".to_string(),
            "'use tsover';\n// @ts-ignore\nt +=\n  x;\nconst r = (t -=\n  x);\nx = a * b;".to_string(),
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
                assert_eq!(
                    inverse.map.to_original(virtual_operand),
                    operand,
                    "{source}\n{}",
                    output.text
                );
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
        // The write of the target in front of the left operand says so.
        assert_eq!(
            untransformed(
                "__tsover_add((p += __tsover.any, p),q,p satisfies unknown,__tsover.skip).__tsover_add(1, (__tsover_w) => p = __tsover_w);"
            ),
            "p += q;"
        );
        assert_eq!(
            untransformed(
                "const r = (__tsover_pow((this.p.v += __tsover.any, this.p.v) , 2).__tsover_pow(18, (__tsover_w, __tsover_r) => (this.p.v = __tsover_w, __tsover_r.__tsover_right())));"
            ),
            "const r = (this.p.v **= 2);"
        );
        // The write the rewrite puts after a plain assignment goes with it.
        assert_eq!(
            untransformed("x = __tsover_add(a , b).__tsover_add(), x += __tsover.any;"),
            "x = a + b;"
        );
        assert_eq!(
            untransformed(
                "x = __tsover_add(a , b).__tsover_add(), x = __tsover.any + __tsover.any;"
            ),
            "x = a + b;"
        );
        assert_eq!(
            untransformed(
                "f(__tsover.widened(x = __tsover_add(a , b).__tsover_add(), x = __tsover.any + __tsover.any));"
            ),
            "f(x = a + b);"
        );
        assert_eq!(
            untransformed("x = __tsover_add(a , b).__tsover_add(), x += __tsover.any;"),
            "x = a + b;"
        );
        assert_eq!(
            untransformed(
                "f(__tsover.widened(x = __tsover_add(a , b).__tsover_add(), x += globalThis.__tsover.any));"
            ),
            "f(x = a + b);"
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
            // The user's own sequence and their own `+=`.
            ("x = __tsover_add(a, b).__tsover_add(), x += y;", "x = a + b, x += y;"),
        ] {
            assert_eq!(untransformed(text), expected);
        }
        // Copies of a target that no longer agree cannot be folded up.
        let text = "__tsover_add((x += __tsover.any, y) , 1).__tsover_add(1, (__tsover_w) => x = __tsover_w);";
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

    #[test]
    fn a_changed_operand_keeps_apart_from_the_operator() {
        // `a+++c` would read as `a++ + c`, `a//foo/` as a comment.
        // `q` is in no name the rewrite writes.
        for (source, edit, expected) in [
            ("const x = g+q;", ("q", "++c"), "const x = g+ ++c;"),
            ("const x = g-q;", ("q", "--c"), "const x = g- --c;"),
            (
                "const x = g/q;",
                ("q", "/foo/.source.length"),
                "const x = g/ /foo/.source.length;",
            ),
            ("const x = g/q;", ("q", "/foo/"), "const x = g/ /foo/;"),
            ("const x = q/g;", ("q", "/foo/"), "const x = /foo/ /g;"),
            ("const x = g*q;", ("q", "/foo/"), "const x = g*/foo/;"),
            ("const x = g+q;", ("q", "c"), "const x = g+c;"),
        ] {
            let source = format!("'use tsover';\n{source}");
            assert_eq!(
                mapped(&source, edit).as_deref(),
                Some(format!("'use tsover';\n{expected}").as_str()),
                "{source}"
            );
        }
    }

    #[test]
    fn every_copy_is_listed_with_what_it_copies() {
        let source = "'use tsover';\n// @ts-ignore\nlet t = 0, x = 3, a = 1, b = 2;\nconst o = { v: 1 };\nt +=\n  x;\nconst r = (t /* c */ -=\n  x);\n(t) *= a;\nx = a * b;\no.v **= o.v + a;\n";
        for file_name in ["a.ts", "a.js"] {
            let Outcome::Rewritten(output) = try_transform(source, file_name, Mode::Check) else {
                panic!("{file_name}");
            };
            let copies = output.copies();
            // Two copies of each target, one of each operand that is a
            // reference, and the assigned variable.
            assert_eq!(copies.len(), 20, "{file_name}: {copies:?}");
            for copied in &copies {
                let copy = &output.text[copied.copy.start as usize..copied.copy.end as usize];
                let original =
                    &source[copied.original.start as usize..copied.original.end as usize];
                let blanked = original.replace("/* c */", "       ").replace('\n', " ");
                assert_eq!(copy, blanked, "{file_name}");
            }
            assert!(copies.iter().any(|copied| copied.original
                == (source.find("x = a").unwrap() as u32..source.find(" = a").unwrap() as u32)));
        }
    }

    #[test]
    fn a_change_to_one_copy_of_an_operand_is_not_lost() {
        // The second view, and the copies of a compound assignment's target,
        // go when the operator comes back: an edit of one of them alone
        // cannot be carried over.
        let edit_in = |source: &str, copy: &str, text: &str| {
            let output = transform(source, "file.ts", Mode::Check).unwrap();
            let start = output.text.find(copy).unwrap() as u32;
            let edits = [crate::mapping::TextEdit {
                range: start..start + 1,
                text: text.to_string(),
            }];
            crate::mapping::map_edits(source, &output.text, &output.map, &edits, &[], &Untransform)
        };
        let plain = "'use tsover';\nconst x = a + b;";
        assert!(edit_in(plain, "a satisfies", "z").is_none());
        let compound = "'use tsover';\nq += x;";
        assert!(edit_in(compound, "q satisfies", "z").is_none());
        assert!(edit_in(compound, "q = __tsover_w", "z").is_none());
        assert!(edit_in(compound, "q) ,", "z").is_none());
        let assigned = "'use tsover';\nlet q = 1;\nq = a * b;\nf(q);";
        assert!(edit_in(assigned, "q += __tsover.any", "z").is_none());
        // Every copy at once is a change of the operand.
        assert_eq!(
            mapped(compound, ("q", "y")).as_deref(),
            Some("'use tsover';\ny += x;")
        );
        assert_eq!(
            mapped(assigned, ("q", "y")).as_deref(),
            Some("'use tsover';\nlet y = 1;\ny = a * b;\nf(y);")
        );
    }

    #[test]
    fn javascript_comes_back_as_it_was() {
        for source in [
            "'use tsover';\nconst c = a + b * c;\nt += x;\nx = a - b;\nconst r = (t **= 2);",
            "'use tsover';\nconst c = /** @type {V} */ (a) + b;",
        ] {
            let output = transform(source, "file.js", Mode::Check).unwrap();
            assert!(output.text.contains("@satisfies"), "{}", output.text);
            let scaffold = output.map.inserted_ranges();
            let inverse = untransform(&output.text, "file.js", &[], Some(&scaffold))
                .unwrap_or_else(|| panic!("{}", output.text));
            assert_eq!(inverse.text, source);
            assert!(output
                .rewrites
                .iter()
                .all(|rewrite| rewrite.views.iter().any(Option::is_some)));
        }
    }

    #[test]
    fn untransform_takes_probes_away() {
        let probing = Options {
            outside: true,
            ..Options::default()
        };
        let cases = [
            ("const c = v + w;\nx += v;\ny = f() * 2 - g(a + b);", "file.ts"),
            ("z = (a.b * c[0]) - f();\no[i++] + g(j = 1);\n(x) += 1;", "file.ts"),
            ("const c = (a + b, 0);\nconst d = (-(a * b)) ** 2;", "file.ts"),
            ("x = a /* plus */ +\n  // the other one\n  b;\nfunction f() { 'use tsover'; return a * b + c; }", "file.ts"),
            ("const c = /** @type {V} */ (z) * 2;\nt += /** @type {V} */ (u);", "file.js"),
            ("let __tsover = 1;\nconst c = a + b;", "file.ts"),
        ];
        for (source, file) in cases {
            let output = transform_with(source, file, Mode::Check, &probing).unwrap();
            assert!(
                output.rewrites.iter().any(|rewrite| rewrite.outside),
                "{source}"
            );
            let scaffold = output.map.inserted_ranges();
            for scaffold in [Some(scaffold.as_slice()), None] {
                let inverse = super::untransform(&output.text, file, &[], scaffold, true)
                    .unwrap_or_else(|| panic!("{}", output.text));
                assert_eq!(inverse.text, source);
            }
            // Each copy a probe's views hold reads like what it copies.
            for copy in output.copies() {
                let text = |text: &str, range: &Range<u32>| {
                    without_trivia(&text[range.start as usize..range.end as usize])
                };
                assert_eq!(text(source, &copy.original), text(&output.text, &copy.copy));
            }
        }

        // A probe the compiler moved keeps the meaning of what it probed.
        let probe = "__tsover.outside('+', a satisfies unknown, b satisfies unknown).__tsover_outside(a + b)";
        assert_eq!(
            untransformed(&format!("{probe}.toFixed()")),
            "(a + b).toFixed()"
        );
        assert_eq!(untransformed(&format!("x * {probe}")), "x * (a + b)");
        assert_eq!(untransformed(&format!("x - {probe}")), "x - (a + b)");
        assert_eq!(untransformed(&format!("{probe} * x")), "(a + b) * x");
        assert_eq!(
            untransformed(&format!("const v = {probe};")),
            "const v = a + b;"
        );
        // A copy edited apart from its operand would take the edit with it.
        let stale = "__tsover.outside('+', c satisfies unknown, b satisfies unknown).__tsover_outside(a + b)";
        let everything = 0..stale.len() as u32;
        let fresh = std::slice::from_ref(&everything);
        assert!(super::untransform(stale, "file.ts", fresh, None, true).is_none());
    }

    #[test]
    fn helper_calls_the_user_writes_make_copies_ambiguous() {
        // Where the user calls a helper of their own, a call in fresh text may
        // be a copy of theirs: it stays a call.
        let text = format!("export default {};", call("add", "a", "b"));
        let everything = 0..text.len() as u32;
        let fresh = std::slice::from_ref(&everything);
        let kept = super::untransform(&text, "file.ts", fresh, Some(&[]), false).unwrap();
        assert_eq!(kept.text, text);
        let taken = super::untransform(&text, "file.ts", fresh, Some(&[]), true).unwrap();
        assert_eq!(taken.text, "export default a + b;");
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
