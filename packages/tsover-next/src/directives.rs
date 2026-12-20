//! `@ts-expect-error` and `@ts-ignore` by the lines the user wrote, for the
//! editor.
//!
//! The compiler applies a directive to what it reports on the lines after
//! it, down to the first line of code. A rewrite that spans lines reports
//! some of what it checks elsewhere than where the user wrote it: what is
//! about a property assigned to, for one, on the right operand's line. So
//! near such rewrites the directives are disarmed in the text the compiler
//! is given, and applied here to what it reports, once that is back where
//! the user wrote it. What a directive is, and what it covers, is the
//! command line's ([`crate::diagnostics::directives`]), which applies all
//! of a file's directives after a check of its own.

use std::ops::Range;

use crate::diagnostics::directives::{self as shared, Placed};
use crate::transform::{Rewrite, Transformed};

/// A directive as the compiler finds it in a comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directive {
    /// From the start of the comment's last line to its end: what the
    /// compiler reports an unused `@ts-expect-error` on.
    pub range: Range<u32>,
    /// `@ts-expect-error`, rather than `@ts-ignore`.
    pub expects_error: bool,
    line: usize,
}

/// The directives of a text, the last on a line standing for it.
pub struct Directives {
    all: shared::Directives,
    placed: Vec<Placed>,
    #[allow(
        dead_code,
        reason = "for `unbound::Names`, which the command line calls"
    )]
    list: Vec<Directive>,
}

impl Directives {
    /// The directives of `text`, if it has any.
    pub fn of(text: &str, file_name: &str) -> Option<Self> {
        let all = shared::Directives::of(text, file_name)?;
        let placed = all.placed();
        let list = placed
            .iter()
            .map(|directive| Directive {
                range: directive.range.clone(),
                expects_error: directive.expects_error,
                line: directive.line,
            })
            .collect();
        Some(Self { all, placed, list })
    }

    /// The directive that covers what starts at `offset`, if any.
    #[allow(
        dead_code,
        reason = "for `unbound::Names`, which the command line calls"
    )]
    pub fn covering(&self, offset: u32) -> Option<&Directive> {
        let line = self.all.hiding(offset)?;
        self.list.iter().find(|directive| directive.line == line)
    }
}

/// Where the `@` of each directive of `text` is that is at one of `at`
/// or on a line with one: the compiler keeps the last of a line's, and
/// with that disarmed, takes the one before it for the line's.
fn with_those_beside(mut at: Vec<u32>, text: &str, file_name: &str) -> Vec<u32> {
    loop {
        let Some(left) = shared::Directives::of(&shared::disarmed(text, &at), file_name) else {
            return at;
        };
        let lines: Vec<usize> = at.iter().map(|at| left.line_of(*at)).collect();
        let beside: Vec<u32> = left
            .placed()
            .into_iter()
            .filter(|directive| lines.contains(&directive.line))
            .map(|directive| directive.at)
            .collect();
        if beside.is_empty() {
            return at;
        }
        at.extend(beside);
    }
}

/// The directives of one document that are applied here rather than by the
/// compiler.
pub struct Moved {
    /// Those of the original text that are, the others taken out.
    applied: shared::Directives,
    /// Their ranges in the original text.
    #[allow(
        dead_code,
        reason = "for `unbound::Names`, which the command line calls"
    )]
    ranges: Vec<Range<u32>>,
    /// Where the `@` of each of their copies in the virtual text is.
    disarmed: Vec<u32>,
}

impl Moved {
    /// Those of the directives of `original` whose lines a rewrite in
    /// `output` moves what is reported on, if there are any.
    pub fn find(original: Directives, output: &Transformed, file_name: &str) -> Option<Self> {
        let copies = shared::Directives::of(&output.text, file_name);
        let copied = copies
            .as_ref()
            .map_or_else(Vec::new, shared::Directives::placed);
        // What the rewrites that put text on another line than where it was
        // written span. On one line on both sides, a rewrite is reported on
        // the line the user wrote it on, which the compiler gets right.
        let breaks = |text: &str, range: &Range<u32>| {
            text[range.start as usize..range.end as usize]
                .contains(['\n', '\r', '\u{2028}', '\u{2029}'])
        };
        let extents: Vec<[Range<u32>; 2]> = output
            .rewrites
            .iter()
            .map(|rewrite| extents(output, rewrite))
            .filter(|[written, rewritten]| {
                breaks(original.all.text(), written) || breaks(&output.text, rewritten)
            })
            .collect();
        let near = |directive: &Placed, extent: &Range<u32>, lines: &shared::Directives| {
            let spanned = lines.line_of(extent.start)..lines.line_of(extent.end) + 1;
            directive.range.start < extent.end && extent.start < directive.range.end
                || directive.covers.start < spanned.end && spanned.start < directive.covers.end
        };
        let mut moved: Vec<bool> = original
            .placed
            .iter()
            .map(|directive| {
                extents
                    .iter()
                    .any(|[extent, _]| near(directive, extent, &original.all))
            })
            .collect();
        let mut disarmed: Vec<bool> = match &copies {
            Some(lines) => copied
                .iter()
                .map(|copy| extents.iter().any(|[_, extent]| near(copy, extent, lines)))
                .collect(),
            None => Vec::new(),
        };
        let original_of = |copy: &Placed| {
            let start = output.map.to_original(copy.range.start);
            original
                .placed
                .iter()
                .position(|directive| directive.range.contains(&start))
        };
        // A directive moved on either side is moved on both, and so is every
        // other the compiler would reach past it once it is taken away.
        loop {
            let before = (moved.clone(), disarmed.clone());
            for (copy, disarmed) in copied.iter().zip(disarmed.iter_mut()) {
                if let Some(index) = original_of(copy) {
                    moved[index] |= *disarmed;
                    *disarmed |= moved[index];
                }
            }
            stack(&original.placed, &mut moved);
            stack(&copied, &mut disarmed);
            if (moved.clone(), disarmed.clone()) == before {
                break;
            }
        }
        if !moved.contains(&true) && !disarmed.contains(&true) {
            return None;
        }
        let ranges: Vec<Range<u32>> = original
            .placed
            .iter()
            .zip(&moved)
            .filter(|(_, moved)| **moved)
            .map(|(directive, _)| directive.range.clone())
            .collect();
        let mut applied = original.all;
        applied.retain(|range| ranges.contains(range));
        let disarmed = copied
            .iter()
            .zip(&disarmed)
            .filter(|(_, disarmed)| **disarmed)
            .map(|(copy, _)| copy.at)
            .collect();
        Some(Self {
            applied,
            ranges,
            disarmed: with_those_beside(disarmed, &output.text, file_name),
        })
    }

    /// Whether `directive` is one of these.
    #[allow(
        dead_code,
        reason = "for `unbound::Names`, which the command line calls"
    )]
    pub fn moves(&self, directive: &Directive) -> bool {
        self.ranges.contains(&directive.range)
    }

    /// Whether one of these is a `@ts-expect-error`, which is reported when
    /// it hides nothing.
    pub fn expects_errors(&self) -> bool {
        self.applied
            .placed()
            .iter()
            .any(|directive| directive.expects_error)
    }

    /// `virtual_text`, the rewrite's, with the copies of these made plain
    /// comments of the same length.
    pub fn disarm(&self, virtual_text: &str) -> String {
        shared::disarmed(virtual_text, &self.disarmed)
    }

    /// Applies the directives to diagnostics, given where each starts in the
    /// original text, or `None` for one no directive hides. Says which stay,
    /// and where the `@ts-expect-error` directives that hid nothing are.
    pub fn apply(&self, starts: &[Option<u32>]) -> (Vec<bool>, Vec<Range<u32>>) {
        let mut used = Vec::new();
        let keep = starts
            .iter()
            .map(
                |start| match start.and_then(|start| self.applied.hiding(start)) {
                    Some(line) => {
                        used.push(line);
                        false
                    }
                    None => true,
                },
            )
            .collect();
        let unused = self
            .applied
            .placed()
            .into_iter()
            .filter(|directive| directive.expects_error && !used.contains(&directive.line))
            .map(|directive| directive.range)
            .collect();
        (keep, unused)
    }
}

/// Marks moved every directive that covers the line of one marked moved,
/// or whose line that one covers: the compiler goes past a directive taken
/// away to the next one up, so they go together.
fn stack(directives: &[Placed], moved: &mut [bool]) {
    for (index, directive) in directives.iter().enumerate() {
        for (other, next) in directives.iter().enumerate() {
            let together =
                directive.covers.contains(&next.line) || next.covers.contains(&directive.line);
            if together && (moved[index] || moved[other]) {
                moved[index] = true;
                moved[other] = true;
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::{self, Mode};

    fn slice<'a>(text: &'a str, range: &Range<u32>) -> &'a str {
        &text[range.start as usize..range.end as usize]
    }

    fn moved(text: &str) -> Option<(Moved, String)> {
        let output = transform::transform(text, "test.ts", Mode::Check).unwrap();
        let moved = Moved::find(Directives::of(text, "test.ts")?, &output, "test.ts")?;
        let server_text = moved.disarm(&output.text);
        Some((moved, server_text))
    }

    #[test]
    fn only_directives_by_rewrites_across_lines_are_moved_and_those_stacked_with_them() {
        let text = "'use tsover';\nlet a = 1;\n// @ts-ignore\nlet s: string = a + a;\n// @ts-ignore\n// @ts-expect-error\na +=\n  // @ts-ignore\n  2;\n";
        let (moved, server_text) = moved(text).unwrap();
        assert_eq!(
            server_text.matches(shared::DISARMED).count(),
            3,
            "{server_text}"
        );
        assert!(server_text.contains("// @ts-ignore\nlet s"));
        let ranges: Vec<_> = moved
            .ranges
            .iter()
            .map(|range| slice(text, range))
            .collect();
        assert_eq!(
            ranges,
            ["// @ts-ignore", "// @ts-expect-error", "// @ts-ignore"]
        );
        assert!(moved.expects_errors());
    }

    #[test]
    fn what_a_moved_directive_covers_is_hidden_and_an_unused_one_reported() {
        let text =
            "'use tsover';\nlet a = 1;\n// @ts-expect-error\na +=\n  // @ts-expect-error\n  2;\n";
        let (moved, _) = moved(text).unwrap();
        let target = text.find("a +=").unwrap() as u32;
        let (keep, unused) = moved.apply(&[Some(target), None, Some(0)]);
        assert_eq!(keep, [false, true, true]);
        let unused: Vec<_> = unused.iter().map(|range| slice(text, range)).collect();
        assert_eq!(unused, ["// @ts-expect-error"]);
        assert_eq!(
            &text[..moved.ranges[1].start as usize],
            "'use tsover';\nlet a = 1;\n// @ts-expect-error\na +=\n  "
        );
    }

    #[test]
    fn files_without_directives_by_rewrites_across_lines_are_left_alone() {
        assert!(moved("'use tsover';\nlet a = 1;\na += 2;\n").is_none());
        let far = "'use tsover';\n// @ts-ignore\nlet s: string = 1;\nlet a = s +\n  s;\n";
        assert!(moved(far).is_none());
        let one_line = "'use tsover';\nlet a = 1;\n// @ts-expect-error\na += missing;\n";
        assert!(moved(one_line).is_none());
    }
}
