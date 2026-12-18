//! Turns what the stock compiler says about rewritten code back into what a
//! user of operator overloading expects to read.
//!
//! The compiler sees `__tsover_add(a, b).__tsover_add()`. The types in
//! `globals.d.ts` work out what the stock checker would report on `a + b` and
//! put it in the `this` type of that trailing method, `Report<[...]>`, so the
//! call is a complaint about the receiver not matching it. This module
//! recognises those reports and produces the familiar operator diagnostics,
//! positioned on the code the user actually wrote.

use std::cell::OnceCell;
use std::ops::Range;

use crate::transform::{operators_outside_scopes, Operator, OperatorSite, Rewrite, Transformed};

/// `Operator '{0}' cannot be applied to types '{1}' and '{2}'.`
pub const OPERATOR_NOT_APPLICABLE: i64 = 2365;
const LEFT_SIDE_NOT_ARITHMETIC: i64 = 2362;
const RIGHT_SIDE_NOT_ARITHMETIC: i64 = 2363;
/// `The '{0}' operator cannot be applied to type 'symbol'.`
const SYMBOL_OPERAND: i64 = 2469;
/// `Type '{0}' is not assignable to type '{1}'.`
const NOT_ASSIGNABLE: i64 = 2322;
/// Codes the checker patch assigned to its two warnings.
pub const WARNING_OUT_OF_SCOPE: i64 = 95198;
pub const WARNING_EXPLICITLY_DISABLED: i64 = 95199;

/// `Argument for '--lib' option must be: ...`
const INVALID_LIB: i64 = 6046;

/// The fork shipped its declarations as an extra `"tsover"` entry for the
/// `lib` compiler option. The stock compiler does not know that name and
/// complains, while still honouring the rest of the list. With the lib overlay
/// the entry is redundant, so existing configs keep working if that one
/// complaint is not shown.
pub fn is_legacy_lib_complaint(code: i64, flagged_text: &str) -> bool {
    code == INVALID_LIB
        && flagged_text
            .trim_matches(['"', '\''])
            .eq_ignore_ascii_case("tsover")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A diagnostic produced by the middleware rather than the compiler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synthetic {
    /// Byte range in the original text.
    pub range: Range<u32>,
    pub severity: Severity,
    pub code: i64,
    pub message: String,
}

/// What to do with one compiler diagnostic.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Outcome {
    /// Where the compiler's own diagnostic belongs in the original text, or
    /// `None` when it should not be shown.
    pub keep: Option<Range<u32>>,
    /// Diagnostics to show in addition to (or instead of) it.
    pub added: Vec<Synthetic>,
}

/// One source file, as the user wrote it and as the compiler saw it.
pub struct FileContext<'a> {
    pub file_name: &'a str,
    pub original: &'a str,
    pub transformed: Option<&'a Transformed>,
    /// `tsover-runtime/disable` is known to be part of the program.
    pub disabled: bool,
    outside: OnceCell<Vec<OperatorSite>>,
}

impl<'a> FileContext<'a> {
    pub fn new(
        file_name: &'a str,
        original: &'a str,
        transformed: Option<&'a Transformed>,
        disabled: bool,
    ) -> Self {
        Self {
            file_name,
            original,
            transformed,
            disabled,
            outside: OnceCell::new(),
        }
    }

    fn outside(&self) -> &[OperatorSite] {
        self.outside
            .get_or_init(|| operators_outside_scopes(self.original, self.file_name))
    }
}

fn out_of_scope_message(operator: &str) -> String {
    format!("Operator overloading for '{operator}' is disabled outside of a 'use tsover' or 'use gpu' scope.")
}

fn disabled_message(operator: &str) -> String {
    format!(
        "Operator overloading for '{operator}' is disabled because \"tsover-runtime/disable\" has been imported in the program."
    )
}

fn not_applicable_message(operator: &str, operands: Option<(&str, &str)>) -> String {
    match operands {
        Some((left, right)) => {
            format!("Operator '{operator}' cannot be applied to types '{left}' and '{right}'.")
        }
        None => format!("Operator '{operator}' cannot be applied to these operand types."),
    }
}

/// The compiler reports operand types widened (`number`, not `2`), also inside
/// a union (`1 | 2 | Vec2f` reads `number | Vec2f`).
pub fn widen_literal(type_text: &str) -> String {
    let members = split_top_level(type_text, b'|');
    if members.len() < 2 {
        return widen_literal_member(type_text).to_string();
    }
    let mut widened: Vec<&str> = Vec::with_capacity(members.len());
    for member in members {
        let member = widen_literal_member(member);
        if !widened.contains(&member) {
            widened.push(member);
        }
    }
    widened.join(" | ")
}

/// Splits `text` at `separator` where it is not nested in brackets or quotes.
pub fn split_top_level(text: &str, separator: u8) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'"' | b'\'' | b'`') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            b'>' if index > 0 && bytes[index - 1] == b'=' => {}
            b'>' | b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            byte if byte == separator && depth == 0 => {
                parts.push(text[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    parts.push(text[start..].trim());
    parts
}

fn widen_literal_member(type_text: &str) -> &str {
    let text = type_text.trim();
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return text;
    };
    if text == "true" || text == "false" {
        return "boolean";
    }
    if matches!(first, b'"' | b'\'' | b'`') && bytes.last() == Some(&first) && bytes.len() >= 2 {
        return "string";
    }
    let numeric = text.strip_prefix('-').unwrap_or(text);
    if numeric.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return if numeric.ends_with('n') {
            "bigint"
        } else {
            "number"
        };
    }
    text
}

#[derive(Debug, PartialEq, Eq)]
struct Marker<'m> {
    operator: Operator,
    operands: Option<(&'m str, &'m str)>,
}

/// The text inside the brackets that open at `text[0]`, if they close.
fn bracketed(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'"' | b'\'' | b'`') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            // The `>` of an arrow in a function type closes nothing.
            b'>' if index > 0 && bytes[index - 1] == b'=' => {}
            b'>' | b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&text[1..index]);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Splits `"+", Left, Right>...` into its type arguments.
fn parse_type_arguments(text: &str) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'"' | b'\'' | b'`') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'<' | b'(' | b'[' | b'{' => depth += 1,
            b'>' if index > 0 && bytes[index - 1] == b'=' => {}
            b'>' | b')' | b']' | b'}' => {
                if depth == 0 {
                    return (bytes[index] == b'>').then(|| split_top_level(&text[..index], b','));
                }
                depth -= 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Starts of `name` in `message` where it is a whole, possibly qualified,
/// name: not `MyApply<` for `Apply<`.
fn occurrences<'m>(message: &'m str, name: &'m str) -> impl Iterator<Item = usize> + 'm {
    message.match_indices(name).filter_map(move |(at, _)| {
        let preceding = message[..at].bytes().next_back();
        (!preceding
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'))
        .then_some(at)
    })
}

/// Deferred types from `globals.d.ts` that name an operator and the operand
/// types as written as their first three type arguments. One only shows up
/// in a complaint while it is still deferred, i.e. an operand is a type
/// parameter, and then only when even its constraint does not resolve it.
const MARKERS: [&str; 5] = [
    "GenericLeft<",
    "GenericRight<",
    "GenericBoth<",
    "GenericBothRight<",
    "SameGeneric<",
];

/// The operator a complaint is about, and the operand types if the compiler
/// printed them in full somewhere in the message. A long message may elide
/// parts of a type in one place and print it whole in another.
fn find_marker(message: &str) -> Option<Marker<'_>> {
    let mut found: Vec<(usize, Marker<'_>)> = Vec::new();
    for name in MARKERS {
        for at in occurrences(message, name) {
            let rest = &message[at + name.len()..];
            // The operator is always printed first, as a string literal type.
            let Some(after_quote) = rest.strip_prefix('"') else {
                continue;
            };
            let Some(operator) = after_quote
                .find('"')
                .and_then(|end| Operator::from_token(&after_quote[..end]))
            else {
                continue;
            };
            let operands = parse_type_arguments(rest)
                .filter(|arguments| arguments.len() >= 3)
                .filter(|arguments| !arguments[1].contains("...") && !arguments[2].contains("..."))
                .map(|arguments| (arguments[1], arguments[2]));
            found.push((at, Marker { operator, operands }));
        }
    }
    found.sort_by_key(|(at, _)| *at);
    let mut result: Option<Marker<'_>> = None;
    for (_, marker) in found {
        match &mut result {
            None => result = Some(marker),
            Some(first) => {
                if first.operands.is_none() && marker.operator == first.operator {
                    first.operands = marker.operands;
                }
            }
        }
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

/// One entry of a `Report<[...]>`, the `this` type through which
/// `globals.d.ts` says what the stock checker reports on an operator.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry<'m> {
    /// The operand may be `null` and/or `undefined`.
    Nullish {
        side: Side,
        null: bool,
        undefined: bool,
    },
    Unknown(Side),
    /// Not a number, bigint or enum.
    Arithmetic(Side),
    /// `+` on a symbol.
    Symbol(Side),
    /// The operator does not apply to the two types. `widen` asks for their
    /// literal types to be printed as the base types.
    Operands {
        types: Option<(&'m str, &'m str)>,
        widen: bool,
    },
    /// Overloading turned off by `tsover-runtime/disable`.
    Disabled,
}

fn unquote(text: &str) -> &str {
    text.trim().trim_matches('"')
}

fn parse_side(text: &str) -> Option<Side> {
    match unquote(text) {
        "left" => Some(Side::Left),
        "right" => Some(Side::Right),
        _ => None,
    }
}

fn parse_entry(text: &str) -> Option<Entry<'_>> {
    let text = text.trim();
    if !text.starts_with('[') {
        return None;
    }
    let items = split_top_level(bracketed(text)?, b',');
    let side = || items.get(1).copied().and_then(parse_side);
    Some(match unquote(items.first()?) {
        "nullish" => {
            let facts = items.get(2)?;
            Entry::Nullish {
                side: side()?,
                null: facts.contains("\"null\""),
                undefined: facts.contains("\"undefined\""),
            }
        }
        "unknown" => Entry::Unknown(side()?),
        "arithmetic" => Entry::Arithmetic(side()?),
        "symbol" => Entry::Symbol(side()?),
        "operands" => {
            let (left, right) = (items.get(1)?.trim(), items.get(2)?.trim());
            let complete = !left.contains("...") && !right.contains("...");
            Entry::Operands {
                types: complete.then_some((left, right)),
                widen: unquote(items.get(3)?) == "base",
            }
        }
        "disabled" => Entry::Disabled,
        _ => return None,
    })
}

/// The entries of the first `Report<[...]>` in `message`, preferring one the
/// compiler printed in full.
fn find_report(message: &str) -> Option<Vec<Entry<'_>>> {
    let mut best: Option<Vec<Entry<'_>>> = None;
    for at in occurrences(message, "Report<") {
        let rest = &message[at + "Report<".len()..];
        let Some(list) = bracketed(rest).filter(|_| rest.starts_with('[')) else {
            continue;
        };
        let entries: Vec<Entry<'_>> = split_top_level(list, b',')
            .into_iter()
            .filter_map(parse_entry)
            .collect();
        let complete = !list.contains("...");
        if complete {
            return Some(entries);
        }
        if best.is_none() {
            best = Some(entries);
        }
    }
    best
}

/// `text` holds a `Report` saying the operator does not apply to its operands,
/// as opposed to only warning about them being possibly null.
pub fn reports_inapplicable_operator(text: &str) -> bool {
    find_report(text).is_some_and(|entries| {
        entries.iter().any(|entry| {
            matches!(
                entry,
                Entry::Unknown(_)
                    | Entry::Arithmetic(_)
                    | Entry::Symbol(_)
                    | Entry::Operands { .. }
            )
        })
    })
}

fn token_text(site: &OperatorSite) -> String {
    if site.compound {
        format!("{}=", site.operator.token())
    } else {
        site.operator.token().to_string()
    }
}

/// `entityNameToString` of an operand, if it is an entity name expression:
/// an identifier, or a property access chain on one.
fn entity_name(text: &str) -> Option<String> {
    let mut name = String::new();
    for (index, segment) in text.split('.').enumerate() {
        let segment = segment.trim();
        let segment = segment.strip_suffix('?').map_or(segment, str::trim_end);
        let mut chars = segment.chars();
        let first = chars.next()?;
        if !(first.is_alphabetic() || first == '_' || first == '$')
            || !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            return None;
        }
        if index == 0 && matches!(segment, "this" | "super" | "null" | "true" | "false") {
            return None;
        }
        if index > 0 {
            name.push('.');
        }
        name.push_str(segment);
    }
    Some(name)
}

/// What the stock checker reports for one `Report` entry about `site`.
fn report_entry(original: &str, site: &OperatorSite, entry: &Entry<'_>) -> Synthetic {
    let operand = |side: Side| match side {
        Side::Left => site.left.clone(),
        Side::Right => site.right.clone(),
    };
    let text_of = |side: Side| {
        let range = operand(side);
        original
            .get(range.start as usize..range.end as usize)
            .unwrap_or("")
            .trim()
    };
    let error = |range: Range<u32>, code: i64, message: String| Synthetic {
        range,
        severity: Severity::Error,
        code,
        message,
    };
    match *entry {
        Entry::Nullish {
            side,
            null,
            undefined,
        } => {
            let text = text_of(side);
            let name = entity_name(text).filter(|name| name.len() < 100);
            let (code, message) = if text == "null" {
                (18050, "The value 'null' cannot be used here.".to_string())
            } else if name.as_deref() == Some("undefined") {
                (
                    18050,
                    "The value 'undefined' cannot be used here.".to_string(),
                )
            } else {
                let what = match (null, undefined) {
                    (true, true) => "'null' or 'undefined'",
                    (true, false) => "'null'",
                    _ => "'undefined'",
                };
                match name {
                    Some(name) => (
                        match (null, undefined) {
                            (true, true) => 18049,
                            (true, false) => 18047,
                            _ => 18048,
                        },
                        format!("'{name}' is possibly {what}."),
                    ),
                    None => (
                        match (null, undefined) {
                            (true, true) => 2533,
                            (true, false) => 2531,
                            _ => 2532,
                        },
                        format!("Object is possibly {what}."),
                    ),
                }
            };
            error(operand(side), code, message)
        }
        Entry::Unknown(side) => match entity_name(text_of(side)).filter(|name| name.len() < 100) {
            Some(name) => error(
                operand(side),
                18046,
                format!("'{name}' is of type 'unknown'."),
            ),
            None => error(
                operand(side),
                2571,
                "Object is of type 'unknown'.".to_string(),
            ),
        },
        Entry::Arithmetic(side) => {
            let (code, which) = match side {
                Side::Left => (LEFT_SIDE_NOT_ARITHMETIC, "left"),
                Side::Right => (RIGHT_SIDE_NOT_ARITHMETIC, "right"),
            };
            error(
                operand(side),
                code,
                format!("The {which}-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type."),
            )
        }
        Entry::Symbol(side) => error(
            operand(side),
            SYMBOL_OPERAND,
            format!(
                "The '{}' operator cannot be applied to type 'symbol'.",
                token_text(site)
            ),
        ),
        Entry::Operands { types, widen } => {
            // The target of a compound assignment is read as the base type
            // of its literal type: `a += b` for `a: 1` is about `number`.
            let types = types.map(|(left, right)| {
                if widen {
                    (widen_literal(left), widen_literal(right))
                } else if site.compound {
                    (widen_literal(left), right.to_string())
                } else {
                    (left.to_string(), right.to_string())
                }
            });
            error(
                site.expression.clone(),
                OPERATOR_NOT_APPLICABLE,
                not_applicable_message(
                    &token_text(site),
                    types.as_ref().map(|(l, r)| (l.as_str(), r.as_str())),
                ),
            )
        }
        Entry::Disabled => Synthetic {
            range: site.token.clone(),
            severity: Severity::Warning,
            code: WARNING_EXPLICITLY_DISABLED,
            message: disabled_message(&token_text(site)),
        },
    }
}

/// The rewrite whose helper call starts at `virtual_start`: the receiver of
/// the member the rewritten code calls, which is where the compiler reports
/// a `Report`.
fn rewrite_for_call(transformed: &Transformed, virtual_start: u32) -> Option<&Rewrite> {
    let rewrites = &transformed.rewrites;
    rewrites
        .iter()
        .find(|rewrite| rewrite.callee.start == virtual_start)
        // `(__tsover_mul as __tsover.Same<"*">)(v, v)` starts at the parenthesis.
        .or_else(|| {
            rewrites
                .iter()
                .find(|rewrite| rewrite.callee.start == virtual_start + 1)
        })
}

fn rewrite_for_marker(
    transformed: &Transformed,
    virtual_start: u32,
    original_start: u32,
    operator: Operator,
) -> Option<&Rewrite> {
    // The complaint is about the member the rewrite appended, or the call
    // in front of it.
    if let Some(rewrite) = transformed
        .rewrites
        .iter()
        .find(|rewrite| rewrite.helper.start <= virtual_start && virtual_start < rewrite.helper.end)
        .or_else(|| rewrite_for_call(transformed, virtual_start))
    {
        return Some(rewrite);
    }
    // Complaints about the right operand, the way earlier helper
    // declarations reported them.
    transformed
        .rewrite_with_right_operand_at(original_start)
        .filter(|rewrite| rewrite.site.operator == operator)
        .or_else(|| {
            transformed
                .rewrites
                .iter()
                .filter(|rewrite| {
                    rewrite.site.operator == operator
                        && rewrite.site.expression.start <= original_start
                        && original_start < rewrite.site.expression.end
                })
                .min_by_key(|rewrite| rewrite.site.expression.end - rewrite.site.expression.start)
        })
}

/// Decides what becomes of a diagnostic the compiler reported for
/// `virtual_range` of the text it was given. `message` is the full text,
/// including any chained elaboration.
pub fn rewrite(
    context: &FileContext<'_>,
    virtual_range: Range<u32>,
    code: i64,
    message: &str,
) -> Outcome {
    let Some(transformed) = context.transformed else {
        let mut outcome = Outcome {
            keep: Some(virtual_range.clone()),
            added: Vec::new(),
        };
        add_out_of_scope_hint(context, &virtual_range, code, &mut outcome);
        return outcome;
    };

    let map = &transformed.map;
    let (start, end) = map.to_original_range(virtual_range.start, virtual_range.end);

    // What the stock checker would have reported on the operator.
    if let Some(entries) = find_report(message) {
        let rewrite = rewrite_for_call(transformed, virtual_range.start).or_else(|| {
            transformed
                .rewrites
                .iter()
                .filter(|rewrite| {
                    rewrite.site.expression.start <= start && start < rewrite.site.expression.end
                })
                .min_by_key(|rewrite| rewrite.site.expression.end - rewrite.site.expression.start)
        });
        if let Some(rewrite) = rewrite {
            let mut added: Vec<Synthetic> = entries
                .iter()
                .map(|entry| report_entry(context.original, &rewrite.site, entry))
                .collect();
            if added.is_empty() {
                added.push(Synthetic {
                    range: rewrite.site.expression.clone(),
                    severity: Severity::Error,
                    code: OPERATOR_NOT_APPLICABLE,
                    message: not_applicable_message(&token_text(&rewrite.site), None),
                });
            }
            return Outcome { keep: None, added };
        }
    }

    let marker = find_marker(message);
    let rewrite = match &marker {
        Some(marker) => {
            rewrite_for_marker(transformed, virtual_range.start, start, marker.operator)
        }
        // Whatever else the compiler says about the member a rewrite reads
        // the result from, it means the operator does not apply. Better
        // vague than silent.
        None => transformed.rewrites.iter().find(|rewrite| {
            rewrite.helper.start <= virtual_range.start
                && virtual_range.start < rewrite.helper.end
                && rewrite.helper != rewrite.callee
        }),
    };
    if let Some(rewrite) = rewrite {
        let operands = marker
            .and_then(|marker| marker.operands)
            .map(|(left, right)| (widen_literal(left), widen_literal(right)));
        let site = &rewrite.site;
        return Outcome {
            keep: None,
            added: vec![Synthetic {
                range: site.expression.clone(),
                severity: Severity::Error,
                code: OPERATOR_NOT_APPLICABLE,
                message: not_applicable_message(
                    &token_text(site),
                    operands.as_ref().map(|(l, r)| (l.as_str(), r.as_str())),
                ),
            }],
        };
    }

    if map.is_synthesized(virtual_range.start, virtual_range.end) {
        // Something about the helper call itself, e.g. the helper is missing
        // because the lib overlay is not in use. Point at the operator.
        let helper = transformed.rewrites.iter().find(|rewrite| {
            rewrite.callee.start <= virtual_range.start && virtual_range.end <= rewrite.callee.end
        });
        return Outcome {
            // Anything else in inserted text repeats a diagnostic that is
            // also reported on the text it was copied from.
            keep: helper.map(|rewrite| rewrite.site.token.clone()),
            added: Vec::new(),
        };
    }

    if code == NOT_ASSIGNABLE
        && assigns_rewritten_operator(context.original, transformed, start..end)
    {
        if let Some((source, target)) = not_assignable_types(message) {
            let base = widen_literal(target);
            if base != target {
                if fits(source, &base) {
                    return Outcome::default();
                }
                return Outcome {
                    keep: None,
                    added: vec![Synthetic {
                        range: start..end,
                        severity: Severity::Error,
                        code,
                        message: format!("Type '{source}' is not assignable to type '{base}'."),
                    }],
                };
            }
        }
    }

    let mut outcome = Outcome {
        keep: Some(start..end),
        added: Vec::new(),
    };
    add_out_of_scope_hint(context, &(start..end), code, &mut outcome);
    outcome
}

/// `target` is assigned the result of a rewritten operator: `a += b`, or
/// `a = a + b` and the like, which the checker calls compound-like.
fn assigns_rewritten_operator(
    original: &str,
    transformed: &Transformed,
    target: Range<u32>,
) -> bool {
    if transformed
        .rewrites
        .iter()
        .any(|rewrite| rewrite.site.compound && rewrite.site.left == target)
    {
        return true;
    }
    let rest = &original[target.end as usize..];
    let after_space = rest.trim_start();
    let Some(value) = after_space.strip_prefix('=') else {
        return false;
    };
    if value.starts_with(['=', '>']) {
        return false;
    }
    let value = value.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    let value_start = (original.len() - value.len()) as u32;
    transformed
        .rewrites
        .iter()
        .any(|rewrite| !rewrite.site.compound && rewrite.site.expression.start == value_start)
}

/// The two types of `Type '{0}' is not assignable to type '{1}'.`
///
/// In a compound or compound-like assignment the checker compares the value
/// with the base type of a literal-typed target: `let i: 0 | 1` takes `i += 1`,
/// and a complaint names `number`. The rewritten code is a plain assignment,
/// so the compiler compares with the literal type itself.
fn not_assignable_types(message: &str) -> Option<(&str, &str)> {
    let first_line = message.lines().next()?;
    let rest = first_line.strip_prefix("Type '")?;
    let (source, target) = rest.split_once("' is not assignable to type '")?;
    Some((source, target.strip_suffix("'.")?))
}

/// Every member of `source` is a member of `target`, or widens to one.
fn fits(source: &str, target: &str) -> bool {
    let targets = split_top_level(target, b'|');
    split_top_level(source, b'|')
        .iter()
        .all(|member| targets.contains(member) || targets.contains(&widen_literal_member(member)))
}

/// The patched checker explained operator errors on overloadable operands
/// outside a scope. Without checker access the middleware cannot tell whether
/// the operands carry an overload, so it explains every operator error the
/// compiler reports on an operator that a directive would have changed.
fn add_out_of_scope_hint(
    context: &FileContext<'_>,
    original_range: &Range<u32>,
    code: i64,
    outcome: &mut Outcome,
) {
    if !matches!(
        code,
        OPERATOR_NOT_APPLICABLE | LEFT_SIDE_NOT_ARITHMETIC | RIGHT_SIDE_NOT_ARITHMETIC
    ) {
        return;
    }
    let site = context.outside().iter().find(|site| match code {
        OPERATOR_NOT_APPLICABLE => site.expression == *original_range,
        LEFT_SIDE_NOT_ARITHMETIC => site.left == *original_range,
        _ => site.right == *original_range,
    });
    let Some(site) = site else { return };
    let operator = token_text(site);
    outcome.added.push(if context.disabled {
        Synthetic {
            range: site.token.clone(),
            severity: Severity::Warning,
            code: WARNING_EXPLICITLY_DISABLED,
            message: disabled_message(&operator),
        }
    } else {
        Synthetic {
            range: site.token.clone(),
            severity: Severity::Warning,
            code: WARNING_OUT_OF_SCOPE,
            message: out_of_scope_message(&operator),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::{transform, Mode};

    #[test]
    fn parses_reports() {
        let entries = find_report(
            "Property '__tsover_report' is missing in type 'Sub<number | null, string[], number, Report<[[\"nullish\", \"left\", \"null\" | \"undefined\"], [\"arithmetic\", \"right\"]]>, \"builtin\">' but required in type 'Report<[[\"nullish\", \"left\", \"null\" | \"undefined\"], [\"arithmetic\", \"right\"]]>'.",
        )
        .unwrap();
        assert_eq!(
            entries,
            vec![
                Entry::Nullish {
                    side: Side::Left,
                    null: true,
                    undefined: true
                },
                Entry::Arithmetic(Side::Right),
            ]
        );

        let entries = find_report(
            "'Report<[[\"operands\", Map<string, (a: number) => void>, { x: 1; y: [2, 3]; }, \"as-is\"], [\"disabled\"]]>'",
        )
        .unwrap();
        assert_eq!(
            entries,
            vec![
                Entry::Operands {
                    types: Some(("Map<string, (a: number) => void>", "{ x: 1; y: [2, 3]; }")),
                    widen: false
                },
                Entry::Disabled,
            ]
        );

        // An elided occurrence does not hide a complete one further on.
        let entries = find_report(
            "'Add<..., Report<[[\"operands\", ..., Vec2f, \"base\"]]>>' ... 'Report<[[\"operands\", 1 | Vec3f, Vec2f, \"base\"]]>'",
        )
        .unwrap();
        assert_eq!(
            entries,
            vec![Entry::Operands {
                types: Some(("1 | Vec3f", "Vec2f")),
                widen: true
            }]
        );

        assert!(find_report("Type 'string' is not assignable to type 'number'.").is_none());
        // Only whole names count.
        assert!(find_report("'MyReport<[[\"disabled\"]]>'").is_none());
    }

    #[test]
    fn parses_markers() {
        let marker = find_marker(
            "The 'this' context of type 'GenericLeft<\"*\", T, number, T>' is not assignable to method's 'this' of type 'Report<[[\"arithmetic\", \"left\"]]>'.",
        )
        .unwrap();
        assert_eq!(marker.operator, Operator::Mul);
        assert_eq!(marker.operands, Some(("T", "number")));

        // Truncated types still identify the operator.
        let marker = find_marker(
            "__tsover.GenericBoth<\"-\", { a: string; ... 12 more ...; z: number; }, ...>",
        )
        .unwrap();
        assert_eq!(marker.operator, Operator::Sub);
        assert_eq!(marker.operands, None);

        assert!(find_marker("'MyGenericLeft<\"+\", A, B>'").is_none());
    }

    /// What becomes of `message`, reported by the compiler on the call of
    /// the helper `source`'s only operator was rewritten into.
    fn complain_about_call(source: &str, code: i64, message: &str) -> Vec<(String, i64, String)> {
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        let callee = transformed.rewrites[0].callee.clone();
        let outcome = rewrite(&context, callee, code, message);
        assert_eq!(outcome.keep, None);
        outcome
            .added
            .into_iter()
            .map(|added| {
                let text = source[added.range.start as usize..added.range.end as usize].to_string();
                (text, added.code, added.message)
            })
            .collect()
    }

    fn report(entries: &str) -> String {
        format!(
            "Property '__tsover_report' is missing in type 'Sub<A, B, number, Report<[{entries}]>, \"builtin\">' but required in type 'Report<[{entries}]>'."
        )
    }

    #[test]
    fn reports_what_the_stock_checker_would() {
        let added = complain_about_call(
            "'use tsover';\nconst c = a.b - text;",
            2741,
            &report("[\"nullish\", \"left\", \"null\"], [\"arithmetic\", \"right\"]"),
        );
        assert_eq!(
            added,
            vec![
                ("a.b".into(), 18047, "'a.b' is possibly 'null'.".into()),
                (
                    "text".into(),
                    2363,
                    "The right-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.".into()
                ),
            ]
        );

        let added = complain_about_call(
            "'use tsover';\nconst c = f() * undefined;",
            2741,
            &report("[\"nullish\", \"left\", \"null\" | \"undefined\"], [\"nullish\", \"right\", \"undefined\"]"),
        );
        assert_eq!(
            added,
            vec![
                (
                    "f()".into(),
                    2533,
                    "Object is possibly 'null' or 'undefined'.".into()
                ),
                (
                    "undefined".into(),
                    18050,
                    "The value 'undefined' cannot be used here.".into()
                ),
            ]
        );

        let added = complain_about_call(
            "'use tsover';\nconst c = u % 2;",
            2741,
            &report("[\"unknown\", \"left\"]"),
        );
        assert_eq!(
            added,
            vec![("u".into(), 18046, "'u' is of type 'unknown'.".into())]
        );

        let added = complain_about_call(
            "'use tsover';\nconst c = s + 's';",
            2741,
            &report("[\"symbol\", \"left\"]"),
        );
        assert_eq!(
            added,
            vec![(
                "s".into(),
                2469,
                "The '+' operator cannot be applied to type 'symbol'.".into()
            )]
        );
    }

    #[test]
    fn prints_operand_types_like_the_checker() {
        let added = complain_about_call(
            "'use tsover';\nconst c = a + 2n;",
            2741,
            &report("[\"operands\", number, 2n, \"as-is\"]"),
        );
        assert_eq!(
            added,
            vec![(
                "a + 2n".into(),
                2365,
                "Operator '+' cannot be applied to types 'number' and '2n'.".into()
            )]
        );

        let added = complain_about_call(
            "'use tsover';\nconst c = a - 2n;",
            2741,
            &report("[\"operands\", 1 | Vec2f, 2n, \"base\"]"),
        );
        assert_eq!(
            added[0].2,
            "Operator '-' cannot be applied to types 'number | Vec2f' and 'bigint'."
        );

        // The target of a compound assignment is read as its base type.
        let added = complain_about_call(
            "'use tsover';\na += 2n;",
            2741,
            &report("[\"operands\", 1, 2n, \"as-is\"]"),
        );
        assert_eq!(
            added[0],
            (
                "a += 2n".into(),
                2365,
                "Operator '+=' cannot be applied to types 'number' and '2n'.".into()
            )
        );
    }

    #[test]
    fn warns_when_overloading_is_disabled() {
        let added = complain_about_call(
            "'use tsover';\nv *= w;",
            2741,
            &report("[\"operands\", V, W, \"base\"], [\"disabled\"]"),
        );
        assert_eq!(added.len(), 2);
        assert_eq!(
            added[0].2,
            "Operator '*=' cannot be applied to types 'V' and 'W'."
        );
        assert_eq!(added[1].0, "*=");
        assert_eq!(added[1].1, WARNING_EXPLICITLY_DISABLED);
    }

    #[test]
    fn reports_operands_typed_by_type_parameters() {
        // The receiver is still deferred: its type names the operator and
        // the operand types as written.
        let added = complain_about_call(
            "'use tsover';\nconst c = a + b;",
            2684,
            "The 'this' context of type 'GenericBoth<\"+\", T, Vec3f, T, Vec3f>' is not assignable to method's 'this' of type 'Report<[[\"operands\", T, Vec3f, \"base\"]]>'.",
        );
        assert_eq!(
            added,
            vec![(
                "a + b".into(),
                2365,
                "Operator '+' cannot be applied to types 'T' and 'Vec3f'.".into()
            )]
        );
    }

    #[test]
    fn compares_compound_assignments_with_the_base_type_of_the_target() {
        let source = "'use tsover';\ni += 1;\nj = j * 2;\nk = 1;";
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        // The assignment target on line `line`.
        let at = |line: usize| {
            let start = transformed
                .text
                .match_indices('\n')
                .nth(line - 1)
                .unwrap()
                .0 as u32
                + 1;
            start..start + 1
        };
        // `let i: 0 | 1` takes `i += 1`.
        let outcome = rewrite(
            &context,
            at(1),
            2322,
            "Type 'number' is not assignable to type '0 | 1'.",
        );
        assert_eq!(outcome, Outcome::default());
        let outcome = rewrite(
            &context,
            at(2),
            2322,
            "Type 'number' is not assignable to type '0'.",
        );
        assert_eq!(outcome, Outcome::default());
        // ... and complains about the base type.
        let outcome = rewrite(
            &context,
            at(1),
            2322,
            "Type 'string' is not assignable to type '0 | 1'.",
        );
        assert_eq!(outcome.keep, None);
        assert_eq!(
            outcome.added[0].message,
            "Type 'string' is not assignable to type 'number'."
        );
        // Other assignments are what they are.
        let outcome = rewrite(
            &context,
            at(3),
            2322,
            "Type 'number' is not assignable to type '0'.",
        );
        assert!(outcome.keep.is_some());
        let outcome = rewrite(
            &context,
            at(1),
            2322,
            "Type 'number' is not assignable to type 'Vec2f'.",
        );
        assert!(outcome.keep.is_some());
    }

    /// What the compiler says when reading the result of `source`'s only
    /// rewrite fails with `message`.
    fn complain_about_member(source: &str, message: &str) -> Outcome {
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        let member = transformed.rewrites[0].helper.clone();
        assert_ne!(member, transformed.rewrites[0].callee);
        rewrite(&context, member, 2339, message)
    }

    #[test]
    fn reports_failed_reads_of_the_result_as_operator_errors() {
        let source = "'use tsover';\nconst c = a * 2;";
        let outcome = complain_about_member(
            source,
            "Property '__tsover_mul' does not exist on type 'GenericLeft<\"*\", T, 2>'.",
        );
        assert_eq!(outcome.keep, None);
        assert_eq!(outcome.added.len(), 1);
        let error = &outcome.added[0];
        assert_eq!(
            &source[error.range.start as usize..error.range.end as usize],
            "a * 2"
        );
        assert_eq!(
            error.message,
            "Operator '*' cannot be applied to types 'T' and 'number'."
        );
    }

    #[test]
    fn tolerates_the_forks_lib_entry() {
        assert!(is_legacy_lib_complaint(6046, "\"tsover\""));
        assert!(!is_legacy_lib_complaint(6046, "\"es2077\""));
        assert!(!is_legacy_lib_complaint(2322, "\"tsover\""));
    }

    #[test]
    fn widens_literals_like_the_compiler() {
        assert_eq!(widen_literal("2"), "number");
        assert_eq!(widen_literal("-1.5"), "number");
        assert_eq!(widen_literal("10n"), "bigint");
        assert_eq!(widen_literal("\"a\""), "string");
        assert_eq!(widen_literal("true"), "boolean");
        assert_eq!(widen_literal("Vec2f"), "Vec2f");
        assert_eq!(widen_literal("1 | 2"), "number");
        assert_eq!(
            widen_literal("Vec2f | 1 | \"a\" | 2n"),
            "Vec2f | number | string | bigint"
        );
        assert_eq!(
            widen_literal("Map<1 | 2, string> | (() => 3)"),
            "Map<1 | 2, string> | (() => 3)"
        );
    }

    #[test]
    fn never_drops_a_complaint_about_the_result() {
        let outcome = complain_about_member(
            "'use tsover';\nconst c = a - b;",
            "Something the middleware has never seen before.",
        );
        assert_eq!(outcome.keep, None);
        assert_eq!(
            outcome.added[0].message,
            "Operator '-' cannot be applied to these operand types."
        );
    }

    #[test]
    fn maps_ordinary_diagnostics_back() {
        let source = "'use tsover';\nconst c: string = a + missing;";
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        let start = transformed.text.find("missing").unwrap() as u32;
        let outcome = rewrite(
            &context,
            start..start + 7,
            2304,
            "Cannot find name 'missing'.",
        );
        let kept = outcome.keep.unwrap();
        assert_eq!(&source[kept.start as usize..kept.end as usize], "missing");
        assert!(outcome.added.is_empty());
    }

    #[test]
    fn points_helper_problems_at_the_operator() {
        let source = "'use tsover';\nconst c = a + b;";
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        let callee = transformed.rewrites[0].callee.clone();
        let outcome = rewrite(&context, callee, 2304, "Cannot find name '__tsover_add'.");
        let kept = outcome.keep.unwrap();
        assert_eq!(&source[kept.start as usize..kept.end as usize], "+");
    }

    #[test]
    fn explains_operator_errors_outside_a_scope() {
        let source = "const c = a + b;\nconst d = a - 1;\nn *= b;";
        let context = FileContext::new("file.ts", source, None, false);

        let outcome = rewrite(
            &context,
            10..15,
            2365,
            "Operator '+' cannot be applied to types 'V' and 'V'.",
        );
        assert_eq!(outcome.keep, Some(10..15));
        assert_eq!(outcome.added.len(), 1);
        assert_eq!(outcome.added[0].code, WARNING_OUT_OF_SCOPE);
        assert_eq!(outcome.added[0].range, 12..13);

        let a = source.find("a - 1").unwrap() as u32;
        let outcome = rewrite(&context, a..a + 1, 2362, "The left-hand side ...");
        assert_eq!(outcome.added.len(), 1);
        assert!(outcome.added[0].message.contains("'-'"));

        let b = source.rfind('b').unwrap() as u32;
        let outcome = rewrite(&context, b..b + 1, 2363, "The right-hand side ...");
        assert_eq!(outcome.added.len(), 1);
        assert!(outcome.added[0].message.contains("'*='"));

        // Unrelated errors stay as they are.
        let outcome = rewrite(
            &context,
            10..15,
            2322,
            "Type 'string' is not assignable to type 'number'.",
        );
        assert!(outcome.added.is_empty());
    }

    #[test]
    fn stays_quiet_about_operators_inside_a_scope() {
        let source = "function f() { 'use tsover'; return a + b; }";
        let context = FileContext::new("file.ts", source, None, false);
        let start = source.find("a + b").unwrap() as u32;
        let outcome = rewrite(
            &context,
            start..start + 5,
            2365,
            "Operator '+' cannot be applied ...",
        );
        assert!(outcome.added.is_empty());
    }
}
