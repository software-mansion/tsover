//! `@ts-expect-error` and `@ts-ignore` where the user wrote them.
//!
//! The checker applies a directive by the line a diagnostic starts on, in
//! the text it checks. A rewrite can report what is about an operator on
//! another line than the operator's, so in rewritten text a directive can
//! hide what it would not hide in the original, and miss what it would.
//! So a rewritten file with directives is checked once more with every
//! directive turned into a plain comment ([`neutralized`]), and the
//! original text's directives are applied to what that check reports,
//! mapped back ([`Directives`]), the way the checker applies them: a
//! diagnostic is hidden by the nearest directive above the line it starts
//! on, across blank and `//` comment lines only, and a `@ts-expect-error`
//! that hides nothing is reported (TS2578).
//!
//! The rules are the compiler's own (`processCommentDirective` in its
//! scanner and `getDiagnosticsWithPrecedingDirectives` in its program), as
//! is when they apply ([`Directives::apply_in`]).

use std::collections::BTreeMap;
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::{SourceType, Span};

/// The code of "Unused '@ts-expect-error' directive."
pub const UNUSED: i64 = 2578;
pub const UNUSED_MESSAGE: &str = "Unused '@ts-expect-error' directive.";

/// The directives of one text, by the line each is on.
pub struct Directives {
    by_line: BTreeMap<usize, Directive>,
    line_starts: Vec<u32>,
    text: String,
    /// The last `// @ts-check` or `// @ts-nocheck` in the comments the
    /// file starts with: whether it asks for checking.
    check_pragma: Option<bool>,
}

struct Directive {
    /// What TS2578 underlines: the comment, or a block comment's last line.
    range: Range<u32>,
    expects_error: bool,
    used: bool,
}

/// A directive where it is in its text ([`Directives::placed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// What TS2578 underlines.
    pub range: Range<u32>,
    pub expects_error: bool,
    /// Where its `@` is.
    pub at: u32,
    /// The line it is on.
    pub line: usize,
    /// The lines what starts on is hidden by it: those after its own, down
    /// to the first that holds code or another directive.
    pub covers: Range<usize>,
}

/// What decides whether the checker applies directives in a file.
#[derive(Clone, Copy, Default)]
pub struct Checking {
    /// `checkJs`, where it is set.
    pub check_js: Option<bool>,
    /// `noCheck`.
    pub no_check: bool,
}

impl Directives {
    /// The directives of `text`, a file named `path`; `None` when it has
    /// none.
    pub fn of(text: &str, path: &str) -> Option<Self> {
        if !mentions_directive(text) {
            return None;
        }
        let comments = comments_of(text, path)?;
        let mut by_line = BTreeMap::new();
        let line_starts = line_starts(text);
        for comment in &comments {
            if let Some((range, expects_error)) = directive_in(text, comment) {
                let line = line_of(&line_starts, range.start);
                // A later directive on the same line takes its place.
                by_line.insert(
                    line,
                    Directive {
                        range,
                        expects_error,
                        used: false,
                    },
                );
            }
        }
        if by_line.is_empty() {
            return None;
        }
        Some(Self {
            by_line,
            line_starts,
            check_pragma: check_pragma(text, &comments),
            text: text.to_string(),
        })
    }

    /// Whether the checker applies directives in this file, `path`: a
    /// TypeScript file, or JavaScript it checks, unless `@ts-nocheck` or
    /// `noCheck` leave it unchecked. In JavaScript nothing asked to check,
    /// directives do nothing.
    pub fn apply_in(&self, path: &str, checking: Checking) -> bool {
        if checking.no_check || self.check_pragma == Some(false) {
            return false;
        }
        !is_javascript(path) || self.check_pragma == Some(true) || checking.check_js == Some(true)
    }

    /// Whether a diagnostic that starts at `start` is hidden, marking the
    /// directive that hides it used.
    pub fn hides(&mut self, start: u32) -> bool {
        let Some(line) = self.hiding(start) else {
            return false;
        };
        if let Some(directive) = self.by_line.get_mut(&line) {
            directive.used = true;
        }
        true
    }

    /// The line of the directive that hides a diagnostic that starts at
    /// `start`, if one does: the nearest above it, across blank and `//`
    /// comment lines only.
    pub fn hiding(&self, start: u32) -> Option<usize> {
        let mut line = line_of(&self.line_starts, start);
        while line > 0 {
            line -= 1;
            if self.by_line.contains_key(&line) {
                return Some(line);
            }
            if !self.is_comment_or_blank(line) {
                return None;
            }
        }
        None
    }

    /// The text the directives are in.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The line `offset` is on, by the compiler's line breaks.
    pub fn line_of(&self, offset: u32) -> usize {
        line_of(&self.line_starts, offset)
    }

    /// Each directive, in order, with where it is and the lines it covers.
    pub fn placed(&self) -> Vec<Placed> {
        let lines = self.line_starts.len();
        self.by_line
            .iter()
            .map(|(&line, directive)| {
                // Down to the first line of code or with another directive.
                let mut last = line + 1;
                while last < lines
                    && self.is_comment_or_blank(last)
                    && !self.by_line.contains_key(&last)
                {
                    last += 1;
                }
                Placed {
                    range: directive.range.clone(),
                    expects_error: directive.expects_error,
                    at: self.at_sign(&directive.range),
                    line,
                    covers: line + 1..(last + 1).min(lines),
                }
            })
            .collect()
    }

    /// Keeps only the directives whose range `keep` holds for: the others
    /// hide nothing and are not reported.
    pub fn retain(&mut self, mut keep: impl FnMut(&Range<u32>) -> bool) {
        self.by_line.retain(|_, directive| keep(&directive.range));
    }

    /// Where the `@` of the directive on `range` is: past the slashes,
    /// stars and blanks in front of it.
    fn at_sign(&self, range: &Range<u32>) -> u32 {
        let skipped = self.text[range.start as usize..range.end as usize]
            .trim_start_matches([' ', '\t', '/', '*']);
        range.end - skipped.len() as u32
    }

    /// Where each `@ts-expect-error` that hid nothing is, in order.
    pub fn unused(&self) -> impl Iterator<Item = Range<u32>> + '_ {
        self.by_line
            .values()
            .filter(|directive| directive.expects_error && !directive.used)
            .map(|directive| directive.range.clone())
    }

    /// The compiler's test for a line a directive reaches across: spaces
    /// and tabs, then the end of the text, a line break or `//`.
    fn is_comment_or_blank(&self, line: usize) -> bool {
        let start = self.line_starts[line] as usize;
        let rest = self.text[start..].trim_start_matches([' ', '\t']);
        rest.is_empty() || rest.starts_with(['\r', '\n']) || rest.starts_with("//")
    }
}

/// `text`, a file named `path`, with every directive made a plain comment
/// of the same length; `None` when it has none.
pub fn neutralized(text: &str, path: &str) -> Option<String> {
    if !mentions_directive(text) {
        return None;
    }
    let comments = comments_of(text, path)?;
    let mut bytes = text.as_bytes().to_vec();
    let mut changed = false;
    for comment in &comments {
        if let Some(at) = directive_at(text, comment) {
            // `@ts-ignore` becomes `@ts_ignore`, which is no directive.
            bytes[at + 3] = b'_';
            changed = true;
        }
    }
    // Only an ASCII byte was replaced by another.
    changed.then(|| String::from_utf8(bytes).expect("still UTF-8"))
}

/// `text` with the directives whose `@` is at one of `at` made plain
/// comments of the same length, spelled as nobody writes them
/// ([`DISARMED`]), so that where the comment's text is shown, as a
/// declaration's documentation, it can be given back ([`rearmed`]).
pub fn disarmed(text: &str, at: &[u32]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for &at in at {
        let at = at as usize;
        bytes[at..at + DISARMED.len()].copy_from_slice(DISARMED.as_bytes());
    }
    // Only ASCII bytes were replaced by others.
    String::from_utf8(bytes).expect("still UTF-8")
}

/// What a directive [`disarmed`] starts with in place of `@ts-`: still a
/// documentation tag, of the same length.
pub const DISARMED: &str = "@xq_";

/// `text` with the directives [`disarmed`] spelled as they were again, if
/// it has any.
pub fn rearmed(text: &str) -> Option<String> {
    text.contains(DISARMED).then(|| {
        ["expect-error", "ignore"]
            .iter()
            .fold(text.to_string(), |text, name| {
                text.replace(&format!("{DISARMED}{name}"), &format!("@ts-{name}"))
            })
    })
}

/// Whether the checker reports semantic errors in `text`, a file named
/// `path`: what decides whether directives apply ([`Directives::apply_in`])
/// decides this too.
pub fn is_checked(text: &str, path: &str, checking: Checking) -> bool {
    let pragma = match text.contains("@ts-") {
        true => comments_of(text, path).and_then(|comments| check_pragma(text, &comments)),
        false => None,
    };
    if checking.no_check || pragma == Some(false) {
        return false;
    }
    !is_javascript(path) || pragma == Some(true) || checking.check_js == Some(true)
}

fn mentions_directive(text: &str) -> bool {
    text.contains("@ts-expect-error") || text.contains("@ts-ignore")
}

fn is_javascript(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// The comments of `text`, parsed as the file `path`.
fn comments_of(text: &str, path: &str) -> Option<Vec<Span>> {
    let source_type = SourceType::from_path(path).ok()?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type).parse();
    Some(
        parsed
            .program
            .comments
            .iter()
            .map(|comment| comment.span)
            .collect(),
    )
}

/// The range TS2578 would underline for a directive in `comment`, and
/// whether it is `@ts-expect-error`.
fn directive_in(text: &str, comment: &Span) -> Option<(Range<u32>, bool)> {
    let at = directive_at(text, comment)?;
    let start = directive_start(text, comment);
    let expects_error = text[at + 1..].starts_with("ts-expect-error");
    Some((start..comment.end, expects_error))
}

/// Where the `@` of the directive in `comment` is, as the compiler's
/// scanner finds it: right after `//` (and any more slashes), or at the
/// start of a block comment's last line after any slashes and asterisks,
/// spaces and tabs aside.
fn directive_at(text: &str, comment: &Span) -> Option<usize> {
    let (start, end) = (comment.start as usize, comment.end as usize);
    let body = &text[start..end];
    let skip_blanks = |from: usize| {
        from + body[from..].len() - body[from..].trim_start_matches([' ', '\t']).len()
    };
    let at = if let Some(rest) = body.strip_prefix("//") {
        let slashes = rest.len() - rest.trim_start_matches('/').len();
        skip_blanks(2 + slashes)
    } else if body.starts_with("/*") {
        let line = directive_start(text, comment) - comment.start;
        let from = skip_blanks(line as usize);
        let marks = body[from..].len() - body[from..].trim_start_matches(['/', '*']).len();
        skip_blanks(from + marks)
    } else {
        return None;
    };
    let rest = body[at..].strip_prefix('@')?;
    (rest.starts_with("ts-expect-error") || rest.starts_with("ts-ignore")).then_some(start + at)
}

/// Where a directive in `comment` starts for the compiler: a block
/// comment's directive is on its last line.
fn directive_start(text: &str, span: &Span) -> u32 {
    let body = &text[span.start as usize..span.end as usize];
    if !body.starts_with("/*") {
        return span.start;
    }
    body.char_indices()
        .rev()
        .find(|(_, ch)| is_line_break(*ch))
        .map_or(span.start, |(index, ch)| {
            span.start + (index + ch.len_utf8()) as u32
        })
}

/// The last `@ts-check` or `@ts-nocheck` pragma in the `//` comments that
/// `text` starts with, as the compiler reads them: whether it asks for
/// checking.
fn check_pragma(text: &str, comments: &[Span]) -> Option<bool> {
    let mut end = text.strip_prefix("#!").map_or(0, |rest| {
        text.len() - rest.len() + rest.find(['\r', '\n']).unwrap_or(rest.len())
    });
    let mut pragma = None;
    for comment in comments {
        let (start, stop) = (comment.start as usize, comment.end as usize);
        if !text[end..start].chars().all(char::is_whitespace) {
            break;
        }
        end = stop;
        if let Some(rest) = text[start..stop].strip_prefix("//") {
            let rest = rest.strip_prefix('/').unwrap_or(rest);
            let rest = rest.trim_start_matches([' ', '\t']);
            if let Some(name) = rest.strip_prefix('@') {
                let name: String = name
                    .chars()
                    .take_while(|ch| ch.is_ascii_alphabetic() || *ch == '-')
                    .collect::<String>()
                    .to_ascii_lowercase();
                match name.as_str() {
                    "ts-check" => pragma = Some(true),
                    "ts-nocheck" => pragma = Some(false),
                    _ => {}
                }
            }
        }
    }
    pragma
}

fn is_line_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Where each line of `text` starts, with the compiler's line breaks.
fn line_starts(text: &str) -> Vec<u32> {
    let mut starts = vec![0];
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            continue;
        }
        if is_line_break(ch) {
            starts.push((index + ch.len_utf8()) as u32);
        }
    }
    starts
}

fn line_of(starts: &[u32], position: u32) -> usize {
    starts.partition_point(|start| *start <= position) - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the directives of `text` hide of diagnostics starting where
    /// `^` marks, and the ranges of those that hid nothing.
    fn applied(text: &str, starts: &[u32]) -> (Vec<bool>, Vec<Range<u32>>) {
        let mut directives = Directives::of(text, "a.ts").unwrap();
        let hidden = starts
            .iter()
            .map(|start| directives.hides(*start))
            .collect();
        (hidden, directives.unused().collect())
    }

    #[test]
    fn a_directive_hides_the_line_after_it_across_comments_and_blank_lines() {
        let text = "// @ts-expect-error\n\n  // note\nx;\ny;\n";
        let x = text.find("x;").unwrap() as u32;
        let y = text.find("y;").unwrap() as u32;
        assert_eq!(applied(text, &[x, y]), (vec![true, false], vec![]));
        let block = "// @ts-ignore\n/* note */\nx;\n";
        let x = block.find("x;").unwrap() as u32;
        assert!(!Directives::of(block, "a.ts").unwrap().hides(x));
    }

    #[test]
    fn an_expectation_that_hides_nothing_is_reported_where_the_compiler_puts_it() {
        let text = "const a = 1; // @ts-expect-error\n/*\n * @ts-expect-error */\n\nx;\n";
        let x = text.find("x;").unwrap() as u32;
        let (hidden, unused) = applied(text, &[x]);
        assert_eq!(hidden, vec![true]);
        let comment = text.find("// @ts").unwrap() as u32;
        assert_eq!(unused, vec![comment..comment + 19]);
        // A block comment's directive is its last line, from the line's start.
        let block = Directives::of("/*\n * @ts-expect-error */\n", "a.ts").unwrap();
        assert_eq!(block.unused().collect::<Vec<_>>(), vec![3..25]);
    }

    #[test]
    fn only_comments_that_start_with_the_directive_are_directives() {
        for text in [
            "// note @ts-ignore\nx;\n",
            "const s = '// @ts-ignore';\nx;\n",
            "/** @see @ts-ignore */\nx;\n",
        ] {
            assert!(Directives::of(text, "a.ts").is_none(), "{text}");
        }
        for text in [
            "///   @ts-ignore\nx;\n",
            "/** @ts-ignore */\nx;\n",
            "//\t@ts-ignored\nx;\n",
        ] {
            assert!(Directives::of(text, "a.ts").is_some(), "{text}");
        }
    }

    #[test]
    fn directives_apply_where_the_compiler_checks() {
        let directives = |text: &str| Directives::of(text, "a.js").unwrap();
        let plain = Checking::default();
        let checked = Checking {
            check_js: Some(true),
            ..Checking::default()
        };
        let ignore = "// @ts-ignore\nx;\n";
        assert!(!directives(ignore).apply_in("a.js", plain));
        assert!(directives(ignore).apply_in("a.js", checked));
        assert!(directives(ignore).apply_in("a.ts", plain));
        let pragma = "#!/usr/bin/env node\n// @ts-check\n// @ts-ignore\nx;\n";
        assert!(directives(pragma).apply_in("a.js", plain));
        let nocheck = "// @ts-nocheck\n// @ts-ignore\nx;\n";
        assert!(!directives(nocheck).apply_in("a.ts", plain));
        let late = "x;\n// @ts-nocheck\n// @ts-ignore\nx;\n";
        assert!(directives(late).apply_in("a.ts", plain));
        let no_check = Checking {
            no_check: true,
            ..Checking::default()
        };
        assert!(!directives(ignore).apply_in("a.ts", no_check));
    }

    #[test]
    fn neutralizing_keeps_everything_but_the_directives() {
        let text = "// @ts-check\nconst s = '// @ts-ignore';\n/* @ts-expect-error */ x;\n";
        let neutral = neutralized(text, "a.ts").unwrap();
        assert_eq!(
            neutral,
            "// @ts-check\nconst s = '// @ts-ignore';\n/* @ts_expect-error */ x;\n"
        );
        assert!(Directives::of(&neutral, "a.ts").is_none());
        assert!(neutralized("const s = '@ts-ignore';", "a.ts").is_none());
    }

    #[test]
    fn directives_are_placed_with_the_lines_they_cover_and_can_be_left_out() {
        let text = "// @ts-ignore\n// why\n/** @ts-expect-error */\nx;\n\ny;\n";
        let mut directives = Directives::of(text, "a.ts").unwrap();
        let placed = directives.placed();
        let at: Vec<_> = placed.iter().map(|placed| placed.at).collect();
        assert_eq!(at, [3, 25]);
        let covers: Vec<_> = placed.iter().map(|placed| placed.covers.clone()).collect();
        assert_eq!(covers, [1..3, 3..4]);
        let x = text.find("x;").unwrap() as u32;
        assert_eq!(directives.hiding(x), Some(2));
        directives.retain(|range| range.start == 0);
        // Past the directive taken out, to the one above.
        assert_eq!(directives.hiding(x), None);
        assert_eq!(
            directives.hiding(text.find("// why").unwrap() as u32),
            Some(0)
        );
        let disarmed = disarmed(text, &at);
        assert!(Directives::of(&disarmed, "a.ts").is_none(), "{disarmed}");
        assert_eq!(disarmed.len(), text.len());
        assert_eq!(rearmed(&disarmed).as_deref(), Some(text));
        assert_eq!(rearmed("'@ts_ignore'"), None);
    }

    #[test]
    fn lines_break_where_the_compilers_do() {
        assert_eq!(line_starts("a\r\nb\rc\u{2028}d\n"), vec![0, 3, 5, 9, 11]);
    }
}
