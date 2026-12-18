//! Turns what the stock compiler says about rewritten code back into what a
//! user of operator overloading expects to read.
//!
//! The compiler sees `__tsover_add(a, b).__tsover_add()`, so a bad operand
//! pair comes back as "Property '__tsover_add' does not exist on type
//! `OperatorNotApplicable<"+", A, B>`". This module recognises those marker
//! types and produces the familiar operator diagnostics, positioned on the
//! code the user actually wrote.

use std::cell::OnceCell;
use std::ops::Range;

use crate::transform::{operators_outside_scopes, Operator, OperatorSite, Rewrite, Transformed};

/// `Operator '{0}' cannot be applied to types '{1}' and '{2}'.`
pub const OPERATOR_NOT_APPLICABLE: i64 = 2365;
const LEFT_SIDE_NOT_ARITHMETIC: i64 = 2362;
const RIGHT_SIDE_NOT_ARITHMETIC: i64 = 2363;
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
        Some((left, right)) => format!(
            "Operator '{operator}' cannot be applied to types '{}' and '{}'.",
            widen_literal(left),
            widen_literal(right)
        ),
        None => format!("Operator '{operator}' cannot be applied to these operand types."),
    }
}

/// The compiler reports operand types widened (`number`, not `2`), also inside
/// a union (`1 | 2 | Vec2f` reads `number | Vec2f`).
fn widen_literal(type_text: &str) -> String {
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
fn split_top_level(text: &str, separator: u8) -> Vec<&str> {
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
    disabled: bool,
    operator: Operator,
    operands: Option<(&'m str, &'m str)>,
}

/// Splits `"+", Left, Right>...` into its three type arguments.
fn parse_type_arguments(text: &str) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut arguments = Vec::new();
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
            // The `>` of an arrow in a function type closes nothing.
            b'>' if index > 0 && bytes[index - 1] == b'=' => {}
            b'>' | b')' | b']' | b'}' => {
                if depth == 0 {
                    arguments.push(text[start..index].trim());
                    return (bytes[index] == b'>').then_some(arguments);
                }
                depth -= 1;
            }
            b',' if depth == 0 => {
                arguments.push(text[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Types in `globals.d.ts` that name an operator and the operand types as
/// written, in that order, as their first three type arguments.
const MARKERS: [(&str, bool); 5] = [
    // A pair with no applicable operator.
    ("OperatorNotApplicable<", false),
    // A pair with an overload while `tsover-runtime/disable` is in effect.
    ("OverloadingDisabled<", true),
    // What a rewritten call returns. It only shows up in a complaint while it
    // is deferred, i.e. an operand is a type parameter, and then only when
    // even its constraint offers no operator.
    ("Apply<", false),
    ("ApplyRight<", false),
    ("SameApply<", false),
];

/// Every marker occurrence in `message`, in order.
fn marker_occurrences(message: &str) -> impl Iterator<Item = Marker<'_>> {
    let mut found = Vec::new();
    for (name, disabled) in MARKERS {
        let mut from = 0;
        while let Some(at) = message[from..].find(name).map(|at| at + from) {
            from = at + name.len();
            // A whole name, possibly qualified: not `MyApply<`.
            let preceding = message[..at].bytes().next_back();
            if preceding
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$')
            {
                continue;
            }
            let rest = &message[from..];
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
            found.push((
                at,
                Marker {
                    disabled,
                    operator,
                    operands,
                },
            ));
        }
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, marker)| marker)
}

/// The operator a complaint is about, and the operand types if the compiler
/// printed them in full somewhere in the message. A long message may elide
/// parts of a type in one place and print it whole in another.
fn find_marker(message: &str) -> Option<Marker<'_>> {
    let mut result: Option<Marker<'_>> = None;
    for marker in marker_occurrences(message) {
        match &mut result {
            None => result = Some(marker),
            Some(found) => {
                found.disabled |= marker.disabled;
                if found.operands.is_none() && marker.operator == found.operator {
                    found.operands = marker.operands;
                }
            }
        }
    }
    result
}

fn token_text(site: &OperatorSite) -> String {
    if site.compound {
        format!("{}=", site.operator.token())
    } else {
        site.operator.token().to_string()
    }
}

fn rewrite_for_marker(
    transformed: &Transformed,
    virtual_start: u32,
    original_start: u32,
    operator: Operator,
) -> Option<&Rewrite> {
    // The complaint is about reading the result, from the member the rewrite
    // appended.
    if let Some(rewrite) = transformed
        .rewrites
        .iter()
        .find(|rewrite| rewrite.helper.start <= virtual_start && virtual_start < rewrite.helper.end)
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
        let disabled = marker.as_ref().is_some_and(|marker| marker.disabled);
        let operands = marker.and_then(|marker| marker.operands);
        let site = &rewrite.site;
        let operator = token_text(site);
        let mut added = vec![Synthetic {
            range: site.expression.clone(),
            severity: Severity::Error,
            code: OPERATOR_NOT_APPLICABLE,
            message: not_applicable_message(&operator, operands),
        }];
        if disabled {
            added.push(Synthetic {
                range: site.token.clone(),
                severity: Severity::Warning,
                code: WARNING_EXPLICITLY_DISABLED,
                message: disabled_message(&operator),
            });
        }
        return Outcome { keep: None, added };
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

    let mut outcome = Outcome {
        keep: Some(start..end),
        added: Vec::new(),
    };
    add_out_of_scope_hint(context, &(start..end), code, &mut outcome);
    outcome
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
    fn parses_markers() {
        let marker = find_marker(
            "Argument of type 'Vec3f' is not assignable to parameter of type 'Vec3f & NoInfer<OperatorNotApplicable<\"+\", Vec2f, Vec3f>>'.",
        )
        .unwrap();
        assert_eq!(marker.operator, Operator::Add);
        assert!(!marker.disabled);
        assert_eq!(marker.operands, Some(("Vec2f", "Vec3f")));

        let marker = find_marker(
            "... '__tsover.OverloadingDisabled<\"**\", Map<string, (a: number) => void>, { x: 1, y: [2, 3] }>'",
        )
        .unwrap();
        assert_eq!(marker.operator, Operator::Pow);
        assert!(marker.disabled);
        assert_eq!(
            marker.operands,
            Some(("Map<string, (a: number) => void>", "{ x: 1, y: [2, 3] }"))
        );

        // Truncated types still identify the operator.
        let marker = find_marker(
            "OperatorNotApplicable<\"-\", { a: string; ... 12 more ...; z: number; }, ...>",
        )
        .unwrap();
        assert_eq!(marker.operator, Operator::Sub);
        assert_eq!(marker.operands, None);

        assert!(find_marker("Type 'string' is not assignable to type 'number'.").is_none());
        // Only whole names count.
        assert!(find_marker("Type 'MyApply<\"+\", A, B>' is not assignable.").is_none());
        let marker = find_marker("'__tsover.Apply<\"%\", T, number, T, number>'").unwrap();
        assert_eq!(marker.operator, Operator::Mod);
        assert_eq!(marker.operands, Some(("T", "number")));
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
    fn rewrites_a_marker_into_an_operator_error() {
        let source = "'use tsover';\nconst c = a + b;";
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        let b = transformed.text.find("b satisfies").unwrap() as u32;
        let outcome = rewrite(
            &context,
            b..b + 19,
            2345,
            "Argument of type 'B' is not assignable to parameter of type 'B & NoInfer<OperatorNotApplicable<\"+\", A, 2>>'.",
        );
        assert_eq!(outcome.keep, None);
        assert_eq!(outcome.added.len(), 1);
        let error = &outcome.added[0];
        assert_eq!(
            &source[error.range.start as usize..error.range.end as usize],
            "a + b"
        );
        assert_eq!(error.code, OPERATOR_NOT_APPLICABLE);
        assert_eq!(
            error.message,
            "Operator '+' cannot be applied to types 'A' and 'number'."
        );
    }

    #[test]
    fn explains_explicitly_disabled_overloading() {
        let source = "'use tsover';\nv *= w;";
        let transformed = transform(source, "file.ts", Mode::Check).unwrap();
        let context = FileContext::new("file.ts", source, Some(&transformed), false);
        let w = transformed.text.find("w satisfies").unwrap() as u32;
        let outcome = rewrite(
            &context,
            w..w + 1,
            2345,
            "... 'W & NoInfer<OverloadingDisabled<\"*\", V, W>>'.",
        );
        assert_eq!(outcome.keep, None);
        assert_eq!(outcome.added.len(), 2);
        assert_eq!(
            outcome.added[0].message,
            "Operator '*=' cannot be applied to types 'V' and 'W'."
        );
        let warning = &outcome.added[1];
        assert_eq!(warning.severity, Severity::Warning);
        assert_eq!(warning.code, WARNING_EXPLICITLY_DISABLED);
        assert_eq!(
            &source[warning.range.start as usize..warning.range.end as usize],
            "*="
        );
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
            "Property '__tsover_mul' does not exist on type 'OperatorNotApplicable<\"*\", Vec2f, 2>'.",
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
            "Operator '*' cannot be applied to types 'Vec2f' and 'number'."
        );
    }

    #[test]
    fn reports_operands_typed_by_type_parameters() {
        // The deferred result type itself names the operator and operands.
        let outcome = complain_about_member(
            "'use tsover';\nconst c = a + b;",
            "Property '__tsover_add' does not exist on type 'Apply<\"+\", T, Vec3f, T, Vec3f>'.",
        );
        assert_eq!(
            outcome.added[0].message,
            "Operator '+' cannot be applied to types 'T' and 'Vec3f'."
        );
        let outcome = complain_about_member(
            "'use tsover';\nconst c = v * v;",
            "Property '__tsover_mul' does not exist on type 'SameApply<\"*\", T, T>'.",
        );
        assert_eq!(
            outcome.added[0].message,
            "Operator '*' cannot be applied to types 'T' and 'T'."
        );
    }

    #[test]
    fn reports_union_operands_as_written() {
        let outcome = complain_about_member(
            "'use tsover';\nconst c = a + b;",
            "Property '__tsover_add' does not exist on type 'Add<Vec2f | Vec3f, Vec2f, Vec2f> | OperatorNotApplicable<\"+\", Vec2f | Vec3f, Vec2f>'.\n  Property '__tsover_add' does not exist on type 'OperatorNotApplicable<\"+\", Vec2f | Vec3f, Vec2f>'.",
        );
        assert_eq!(
            outcome.added[0].message,
            "Operator '+' cannot be applied to types 'Vec2f | Vec3f' and 'Vec2f'."
        );
        // An elided occurrence does not hide a complete one further on.
        let outcome = complain_about_member(
            "'use tsover';\nconst c = a + b;",
            "Property '__tsover_add' does not exist on type 'Add<...> | OperatorNotApplicable<\"+\", ..., Vec2f>'.\n  Property '__tsover_add' does not exist on type 'OperatorNotApplicable<\"+\", 1 | 2 | Vec3f, Vec2f>'.",
        );
        assert_eq!(
            outcome.added[0].message,
            "Operator '+' cannot be applied to types 'number | Vec3f' and 'Vec2f'."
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
