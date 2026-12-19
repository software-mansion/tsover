//! `@ts-expect-error` and `@ts-ignore` by the lines the user wrote.
//!
//! The compiler applies a directive to what it reports on the lines after
//! it, down to the first line of code. A rewrite reports some of what it
//! checks elsewhere than where the user wrote it: what is about a property
//! assigned to, for one, on the right operand's line. So near rewrites the
//! directives are disarmed in the text the compiler is given, and applied
//! here to what it reports, once that is back where the user wrote it.

use std::collections::BTreeMap;
use std::ops::Range;

use oxc_span::SourceType;

use crate::transform::{Rewrite, Transformed};

/// A directive as the compiler finds it in a comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directive {
    /// From the start of the comment's last line to its end: what the
    /// compiler reports an unused `@ts-expect-error` on.
    pub range: Range<u32>,
    /// `@ts-expect-error`, rather than `@ts-ignore`.
    pub expects_error: bool,
    /// Where its `@` is.
    at: u32,
    /// The lines it covers what starts on: those after its own, down to the
    /// first that holds code or another directive.
    covers: Range<u32>,
}

/// The directives of a text, the last on a line standing for it.
#[derive(Clone, Debug)]
pub struct Directives {
    /// Where the lines of the text start.
    lines: Vec<u32>,
    list: Vec<Directive>,
}

impl Directives {
    /// The directives of `text`, if it mentions any.
    pub fn of(text: &str, file_name: &str) -> Option<Self> {
        if !text.contains("@ts-expect-error") && !text.contains("@ts-ignore") {
            return None;
        }
        let source_type = SourceType::from_path(file_name).ok()?;
        let lines = line_starts(text);
        let list = directives_in(text, &lines, source_type);
        Some(Self { lines, list })
    }

    /// The directive that covers what starts at `offset`, if any.
    pub fn covering(&self, offset: u32) -> Option<&Directive> {
        let line = line_of(&self.lines, offset);
        self.list
            .iter()
            .find(|directive| directive.covers.contains(&line))
    }
}

/// The directives of one document that are applied here rather than by the
/// compiler.
#[derive(Clone, Debug)]
pub struct Moved {
    /// The text the compiler is given, with its copies of them disarmed.
    pub server_text: String,
    directives: Directives,
}

impl Moved {
    /// Those of the directives of `original` whose lines a rewrite in
    /// `output` takes part in, if there are any.
    pub fn find(original: &Directives, output: &Transformed, file_name: &str) -> Option<Self> {
        let source_type = SourceType::from_path(file_name).ok()?;
        let virtual_lines = line_starts(&output.text);
        let copies = directives_in(&output.text, &virtual_lines, source_type);
        let extents: Vec<[Range<u32>; 2]> = output
            .rewrites
            .iter()
            .map(|rewrite| extents(output, rewrite))
            .collect();
        let near = |directive: &Directive, extent: &Range<u32>, lines: &[u32]| {
            let spanned = line_of(lines, extent.start)..line_of(lines, extent.end) + 1;
            directive.range.start < extent.end && extent.start < directive.range.end
                || directive.covers.start < spanned.end && spanned.start < directive.covers.end
        };
        let mut moved: Vec<bool> = original
            .list
            .iter()
            .map(|directive| {
                extents
                    .iter()
                    .any(|[extent, _]| near(directive, extent, &original.lines))
            })
            .collect();
        let mut disarmed: Vec<bool> = copies
            .iter()
            .map(|copy| {
                extents
                    .iter()
                    .any(|[_, extent]| near(copy, extent, &virtual_lines))
            })
            .collect();
        // A directive moved on either side is moved on both.
        let original_of = |copy: &Directive| {
            let start = output.map.to_original(copy.range.start);
            original
                .list
                .iter()
                .position(|directive| directive.range.contains(&start))
        };
        for (copy, _) in copies.iter().zip(&disarmed).filter(|(_, it)| **it) {
            if let Some(index) = original_of(copy) {
                moved[index] = true;
            }
        }
        for (copy, disarmed) in copies.iter().zip(disarmed.iter_mut()) {
            *disarmed |= original_of(copy).is_some_and(|index| moved[index]);
        }
        if !disarmed.contains(&true) && !moved.contains(&true) {
            return None;
        }

        let mut server_text = output.text.clone();
        for (copy, _) in copies.iter().zip(&disarmed).filter(|(_, it)| **it) {
            // `@ts_ignore` is no directive, and keeps every offset.
            let hyphen = copy.at as usize + "@ts".len();
            server_text.replace_range(hyphen..hyphen + 1, "_");
        }
        let mut moved = moved.into_iter();
        let mut directives = original.clone();
        directives.list.retain(|_| moved.next().unwrap_or(false));
        Some(Self {
            server_text,
            directives,
        })
    }

    /// Whether `directive` is one of these.
    pub fn moves(&self, directive: &Directive) -> bool {
        self.directives.list.contains(directive)
    }

    /// Applies the directives to diagnostics, given where each starts in the
    /// original text, or `None` for one no directive hides. Says which stay,
    /// and where the `@ts-expect-error` directives that hid nothing are.
    pub fn apply(&self, starts: &[Option<u32>]) -> (Vec<bool>, Vec<Range<u32>>) {
        let list = &self.directives.list;
        let mut used = vec![false; list.len()];
        let keep = starts
            .iter()
            .map(|start| {
                let Some(start) = start else { return true };
                let line = line_of(&self.directives.lines, *start);
                match list
                    .iter()
                    .position(|directive| directive.covers.contains(&line))
                {
                    Some(index) => {
                        used[index] = true;
                        false
                    }
                    None => true,
                }
            })
            .collect();
        let unused = list
            .iter()
            .zip(used)
            .filter(|(directive, used)| directive.expects_error && !used)
            .map(|(directive, _)| directive.range.clone())
            .collect();
        (keep, unused)
    }
}

/// What a rewrite spans in the original text and in the virtual one: the
/// operator expression, and the variable an assignment writes once more.
fn extents(output: &Transformed, rewrite: &Rewrite) -> [Range<u32>; 2] {
    let expression = &rewrite.site.expression;
    let mut original = expression.clone();
    let mut copy = output.map.to_virtual_boundary(expression.start)
        ..output.map.to_virtual_boundary(expression.end);
    let pieces = [
        Some(&rewrite.helper),
        Some(&rewrite.callee),
        rewrite.read.as_ref(),
        rewrite.check.as_ref(),
        rewrite.right_report.as_ref(),
        rewrite.target.as_ref().map(|target| &target.copy),
    ];
    for piece in pieces.into_iter().flatten() {
        copy = copy.start.min(piece.start)..copy.end.max(piece.end);
    }
    if let Some(target) = &rewrite.target {
        original = original.start.min(target.original.start)..original.end.max(target.original.end);
    }
    [original, copy]
}

/// The directives in the comments of `text`, the last on a line standing
/// for it, as the compiler's scanner finds them.
fn directives_in(text: &str, lines: &[u32], source_type: SourceType) -> Vec<Directive> {
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
    let mut by_line = BTreeMap::new();
    for comment in &parsed.program.comments {
        let span = comment.span;
        // A block comment counts from the start of its last line.
        let start = if comment.is_block() {
            let inside = &text[span.start as usize..span.end as usize];
            inside
                .rfind(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or(span.start, |at| {
                    span.start
                        + at as u32
                        + inside[at..].chars().next().map_or(1, char::len_utf8) as u32
                })
        } else {
            span.start
        };
        let Some((at, expects_error)) = keyword(text, start, span.end, comment.is_block()) else {
            continue;
        };
        by_line.insert(
            line_of(lines, start),
            Directive {
                range: start..span.end,
                at,
                expects_error,
                covers: 0..0,
            },
        );
    }
    let directive_lines: Vec<u32> = by_line.keys().copied().collect();
    by_line
        .into_iter()
        .map(|(line, mut directive)| {
            let mut last = line + 1;
            while (last as usize) < lines.len()
                && is_comment_or_blank(text, lines[last as usize])
                && directive_lines.binary_search(&last).is_err()
            {
                last += 1;
            }
            directive.covers = line + 1..(last + 1).min(lines.len() as u32);
            directive
        })
        .collect()
}

/// Where the `@` of a directive is in the comment `start..end`, and whether
/// it is `@ts-expect-error`: past the comment's opening, or for a block
/// comment any slashes and stars, and spaces.
fn keyword(text: &str, start: u32, end: u32, block: bool) -> Option<(u32, bool)> {
    let bytes = &text.as_bytes()[..end as usize];
    let mut at = start as usize;
    let skip = |at: &mut usize, matches: &dyn Fn(u8) -> bool| {
        while *at < bytes.len() && matches(bytes[*at]) {
            *at += 1;
        }
    };
    let space = |byte: u8| byte == b' ' || byte == b'\t';
    if block {
        skip(&mut at, &space);
        skip(&mut at, &|byte| byte == b'/' || byte == b'*');
    } else {
        at += 2;
        skip(&mut at, &|byte| byte == b'/');
    }
    skip(&mut at, &space);
    let rest = text.get(at..)?.strip_prefix('@')?;
    if rest.starts_with("ts-expect-error") {
        Some((at as u32, true))
    } else if rest.starts_with("ts-ignore") {
        Some((at as u32, false))
    } else {
        None
    }
}

/// Whether a line holds nothing but spaces and perhaps a `//` comment.
fn is_comment_or_blank(text: &str, line_start: u32) -> bool {
    let rest = text[line_start as usize..].trim_start_matches([' ', '\t']);
    rest.is_empty() || rest.starts_with(['\r', '\n']) || rest.starts_with("//")
}

/// Where each line starts, by the line breaks of the language.
fn line_starts(text: &str) -> Vec<u32> {
    let mut starts = vec![0];
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let next = match ch {
            '\r' if chars.peek().is_some_and(|(_, next)| *next == '\n') => continue,
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => at + ch.len_utf8(),
            _ => continue,
        };
        starts.push(next as u32);
    }
    starts
}

fn line_of(lines: &[u32], offset: u32) -> u32 {
    (lines.partition_point(|start| *start <= offset) - 1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::{self, Mode};

    fn slice<'a>(text: &'a str, range: &Range<u32>) -> &'a str {
        &text[range.start as usize..range.end as usize]
    }

    fn moved(text: &str) -> Option<Moved> {
        let output = transform::transform(text, "test.ts", Mode::Check).unwrap();
        Moved::find(&Directives::of(text, "test.ts")?, &output, "test.ts")
    }

    #[test]
    fn directives_are_found_as_the_compiler_finds_them() {
        let text = "// @ts-ignore\n/// @ts-expect-error why\n/* x\n * @ts-ignore */\nconst s = '// @ts-ignore';\n//@ts-ignored\n// x @ts-ignore\n";
        let lines = line_starts(text);
        let found: Vec<_> = directives_in(text, &lines, SourceType::ts())
            .into_iter()
            .map(|directive| {
                (
                    slice(text, &directive.range),
                    directive.expects_error,
                    directive.covers,
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("// @ts-ignore", false, 1..2),
                ("/// @ts-expect-error why", true, 2..3),
                (" * @ts-ignore */", false, 4..5),
                // Only the prefix is looked at.
                ("//@ts-ignored", false, 6..8),
            ]
        );
    }

    #[test]
    fn a_directive_covers_the_comments_and_blank_lines_down_to_code() {
        let text = "// @ts-ignore\n\n  // why\n\t\nx;\ny;\n";
        let lines = line_starts(text);
        let directives = directives_in(text, &lines, SourceType::ts());
        assert_eq!(directives[0].covers, 1..5);
    }

    #[test]
    fn only_directives_next_to_rewrites_are_moved() {
        let text = "'use tsover';\nlet a = 1;\n// @ts-ignore\nlet s: string = 1;\n// @ts-expect-error\na +=\n  // @ts-ignore\n  2;\n";
        let moved = moved(text).unwrap();
        let disarmed: Vec<_> = moved.server_text.match_indices("@ts_").collect();
        assert_eq!(disarmed.len(), 2, "{}", moved.server_text);
        assert!(moved.server_text.contains("// @ts-ignore\nlet s"));
        assert_eq!(
            moved.server_text.len(),
            transform::transform(text, "test.ts", Mode::Check)
                .unwrap()
                .text
                .len()
        );
        let ranges: Vec<_> = moved
            .directives
            .list
            .iter()
            .map(|directive| slice(text, &directive.range))
            .collect();
        assert_eq!(ranges, ["// @ts-expect-error", "// @ts-ignore"]);
    }

    #[test]
    fn what_a_moved_directive_covers_is_hidden_and_an_unused_one_reported() {
        let text =
            "'use tsover';\nlet a = 1;\n// @ts-expect-error\na +=\n  // @ts-expect-error\n  2;\n";
        let moved = moved(text).unwrap();
        let target = text.find("a +=").unwrap() as u32;
        let (keep, unused) = moved.apply(&[Some(target), None, Some(0)]);
        assert_eq!(keep, [false, true, true]);
        assert_eq!(
            unused
                .iter()
                .map(|range| slice(text, range))
                .collect::<Vec<_>>(),
            ["// @ts-expect-error"]
        );
    }

    #[test]
    fn files_without_directives_by_rewrites_are_left_alone() {
        assert!(moved("'use tsover';\nlet a = 1;\na += 2;\n").is_none());
        let far = "'use tsover';\n// @ts-ignore\nlet s: string = 1;\nlet a = s + s;\n";
        assert!(moved(far).is_none());
    }
}
