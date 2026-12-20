//! Position bookkeeping between a source file as the user wrote it ("original")
//! and the text handed to the TypeScript compiler ("virtual").
//!
//! All offsets are UTF-8 byte offsets. [`LineIndex`] converts them to and from
//! the `(line, column)` pairs that both the language server protocol and the
//! compiler's API speak. Columns count UTF-16 code units unless the language
//! server negotiated UTF-8.
//!
//! [`map_edits`] carries text edits made to the virtual text back to the
//! original one, which is how anything the compiler *writes* (code fixes,
//! renames, completions) reaches the user's file.

use std::collections::HashMap;
use std::ops::Range;

/// How an inserted piece of virtual text relates to the original offset it was
/// inserted at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EditKind {
    /// Text that trails the original text ending at this offset, like the `)`
    /// closing a rewritten operand. The offset itself maps to before it.
    Suffix,
    /// Original text replaced by virtual text, like `+` becoming `,`.
    Replace,
    /// Text that leads the original text starting at this offset, like
    /// `__tsover_add(`. The offset itself maps to after it.
    Prefix,
}

/// One edit, expressed in both coordinate spaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub kind: EditKind,
    pub original_start: u32,
    pub original_len: u32,
    pub virtual_start: u32,
    pub virtual_len: u32,
}

impl Segment {
    fn original_end(&self) -> u32 {
        self.original_start + self.original_len
    }

    fn virtual_end(&self) -> u32 {
        self.virtual_start + self.virtual_len
    }
}

/// The ordered list of edits that turns the original text into the virtual one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpanMap {
    segments: Vec<Segment>,
    /// How much longer the virtual text is than the original one before
    /// each segment, and after the last: lookups by virtual offset are a
    /// binary search rather than a pass over every segment before.
    deltas: Vec<i64>,
    /// For each segment, the one up to it that replaces original text
    /// furthest along: the only one before an original offset that can
    /// contain it, replaced text never overlapping.
    furthest: Vec<usize>,
}

impl SpanMap {
    pub fn new(segments: Vec<Segment>) -> Self {
        debug_assert!(segments.windows(2).all(|pair| {
            pair[0].virtual_end() <= pair[1].virtual_start
                && pair[0].original_start <= pair[1].original_start
        }));
        let mut deltas = Vec::with_capacity(segments.len() + 1);
        let mut furthest = Vec::with_capacity(segments.len());
        let mut delta = 0;
        deltas.push(delta);
        for (index, segment) in segments.iter().enumerate() {
            delta += i64::from(segment.virtual_len) - i64::from(segment.original_len);
            deltas.push(delta);
            let before = furthest.last().copied().filter(|&before: &usize| {
                segments[before].original_end() >= segment.original_end()
            });
            furthest.push(before.unwrap_or(index));
        }
        Self {
            segments,
            deltas,
            furthest,
        }
    }

    /// Maps an original offset into the virtual text, past the segments
    /// that start at it for which `passes` holds, up to the first that does
    /// not. Inside replaced text, the replacement's start.
    fn to_virtual_passing(&self, original: u32, passes: impl Fn(&Segment) -> bool) -> u32 {
        let before = self
            .segments
            .partition_point(|segment| segment.original_start < original);
        if let Some(&containing) = before
            .checked_sub(1)
            .and_then(|last| self.furthest.get(last))
        {
            let segment = &self.segments[containing];
            if original < segment.original_end() {
                return segment.virtual_start;
            }
        }
        let passed = self.segments[before..]
            .iter()
            .take_while(|segment| segment.original_start == original && passes(segment))
            .count();
        (i64::from(original) + self.delta_before(before + passed)) as u32
    }

    /// How much longer the virtual text is than the original one before
    /// the segment at `index`.
    fn delta_before(&self, index: usize) -> i64 {
        self.deltas.get(index).copied().unwrap_or(0)
    }

    /// The segment that starts last at or before a virtual offset: the only
    /// one that can contain it, the segments being disjoint and in order.
    fn last_starting_by(&self, virtual_offset: u32) -> Option<(usize, &Segment)> {
        let index = self
            .segments
            .partition_point(|segment| segment.virtual_start <= virtual_offset)
            .checked_sub(1)?;
        Some((index, &self.segments[index]))
    }

    /// The first segment that ends after a virtual offset, by index.
    fn first_ending_after(&self, virtual_offset: u32) -> usize {
        self.segments
            .partition_point(|segment| segment.virtual_end() <= virtual_offset)
    }

    /// Maps an original offset into the virtual text.
    ///
    /// An offset is a boundary between two characters. When virtual text was
    /// inserted at that boundary, trailing insertions stay behind the mapped
    /// offset and leading insertions stay ahead of it, so the result always
    /// touches the same original characters the input did.
    pub fn to_virtual(&self, original: u32) -> u32 {
        // Stop in front of everything inserted here but what leads it.
        self.to_virtual_passing(original, |segment| segment.kind == EditKind::Prefix)
    }

    /// Maps an original offset to where the token that starts there starts in
    /// the virtual text: past anything inserted at the offset, on either
    /// side. A replaced token is not passed.
    pub fn to_virtual_token(&self, original: u32) -> u32 {
        self.to_virtual_passing(original, |segment| segment.original_len == 0)
    }

    /// Maps an original offset that bounds a range into the virtual text. Text
    /// that closes an expression ending here is included in the range, text
    /// that opens one starting here is not, so a range covering an operator
    /// expression covers the whole call it was rewritten into.
    pub fn to_virtual_boundary(&self, original: u32) -> u32 {
        self.to_virtual_passing(original, |segment| segment.kind == EditKind::Suffix)
    }

    /// What was inserted at an original offset that stands for no original
    /// text, in order: what closes the expressions that end there, then
    /// what opens those that start there.
    pub fn inserted_at(&self, original: u32) -> impl Iterator<Item = EditKind> + '_ {
        let first = self
            .segments
            .partition_point(|segment| segment.original_start < original);
        self.segments[first..]
            .iter()
            .take_while(move |segment| segment.original_start == original)
            .filter(|segment| segment.original_len == 0)
            .map(|segment| segment.kind)
    }

    /// Maps a virtual offset back to the original text. Offsets that fall
    /// inside inserted text collapse onto the original offset it was inserted
    /// at.
    pub fn to_original(&self, virtual_offset: u32) -> u32 {
        let after = match self.last_starting_by(virtual_offset) {
            Some((_, segment)) if virtual_offset < segment.virtual_end() => {
                return segment.original_start;
            }
            Some((index, _)) => index + 1,
            None => 0,
        };
        (i64::from(virtual_offset) - self.delta_before(after)) as u32
    }

    /// A [`to_original`](Self::to_original) for offsets in increasing order,
    /// in one pass over the edits instead of one per offset.
    pub fn original_cursor(&self) -> OriginalCursor<'_> {
        OriginalCursor {
            segments: &self.segments,
            next: 0,
            delta: 0,
        }
    }

    /// The map after `len` bytes of virtual text were inserted at
    /// `virtual_offset`, standing for the original offset `original`, in
    /// front of any text already inserted there.
    pub fn with_insertion(&self, original: u32, virtual_offset: u32, len: u32) -> Self {
        let mut segments = Vec::with_capacity(self.segments.len() + 1);
        let mut inserted = false;
        for segment in &self.segments {
            if !inserted && segment.virtual_start >= virtual_offset {
                segments.push(Segment {
                    kind: EditKind::Prefix,
                    original_start: original,
                    original_len: 0,
                    virtual_start: virtual_offset,
                    virtual_len: len,
                });
                inserted = true;
            }
            let mut segment = segment.clone();
            if inserted {
                segment.virtual_start += len;
            }
            segments.push(segment);
        }
        if !inserted {
            segments.push(Segment {
                kind: EditKind::Prefix,
                original_start: original,
                original_len: 0,
                virtual_start: virtual_offset,
                virtual_len: len,
            });
        }
        Self::new(segments)
    }

    /// Maps a virtual range back to the original text.
    ///
    /// The end is mapped as "the end of the last covered character", which
    /// keeps a range that ends inside trailing inserted text (the `)` of a
    /// rewritten call) from spilling onto whatever follows it.
    pub fn to_original_range(&self, virtual_start: u32, virtual_end: u32) -> (u32, u32) {
        let start = self.to_original(virtual_start);
        let end = if virtual_end <= virtual_start {
            start
        } else {
            self.to_original_end(virtual_end)
        };
        (start, end.max(start))
    }

    fn to_original_end(&self, virtual_end: u32) -> u32 {
        // The segments before end before the offset.
        let index = self
            .segments
            .partition_point(|segment| segment.virtual_end() < virtual_end);
        if let Some(segment) = self.segments.get(index) {
            if segment.virtual_start < virtual_end {
                // Ends inside (or exactly at the end of) this edit.
                return if virtual_end == segment.virtual_end() {
                    segment.original_end()
                } else {
                    segment.original_start
                };
            }
        }
        (i64::from(virtual_end) - self.delta_before(index)) as u32
    }

    /// Whether a virtual range lies entirely inside text that has no original
    /// counterpart. Results pointing there (a rename location in a duplicated
    /// operand, say) should be dropped rather than mapped.
    pub fn is_synthesized(&self, virtual_start: u32, virtual_end: u32) -> bool {
        virtual_start < virtual_end
            && self
                .last_starting_by(virtual_start)
                .is_some_and(|(_, segment)| {
                    segment.original_len == 0 && virtual_end <= segment.virtual_end()
                })
    }

    /// Whether a virtual range can be mapped without losing anything: it
    /// neither overlaps virtual text that stands in for something else nor
    /// starts or ends inside it. Touching an edit at its boundary is fine.
    pub fn is_clean(&self, virtual_start: u32, virtual_end: u32) -> bool {
        // The one segment that could contain or overlap the range first.
        let Some(segment) = self.segments.get(self.first_ending_after(virtual_start)) else {
            return true;
        };
        if virtual_start == virtual_end {
            segment.virtual_start >= virtual_start
        } else {
            virtual_end <= segment.virtual_start
        }
    }

    /// Whether a virtual range touches an edit from outside: it ends where a
    /// helper call (or any other edit) begins, or starts where one ends. Text
    /// there joins the rewritten expression as a whole, `f(a, b).x`, while in
    /// the original it would join an operand, `a + b.x`.
    pub fn touches_from_outside(&self, virtual_start: u32, virtual_end: u32) -> bool {
        let ending = self
            .segments
            .partition_point(|segment| segment.virtual_end() < virtual_start);
        let outer_end = self.segments[ending..]
            .iter()
            .take_while(|segment| segment.virtual_end() == virtual_start)
            .any(|segment| matches!(segment.kind, EditKind::Suffix | EditKind::Replace));
        let starting = self
            .segments
            .partition_point(|segment| segment.virtual_start < virtual_end);
        let outer_start = self.segments[starting..]
            .iter()
            .take_while(|segment| segment.virtual_start == virtual_end)
            .any(|segment| matches!(segment.kind, EditKind::Prefix | EditKind::Replace));
        outer_end || outer_start
    }

    /// The virtual text each edit put in place, in order.
    pub fn inserted_ranges(&self) -> Vec<Range<u32>> {
        self.segments
            .iter()
            .filter(|segment| segment.virtual_len > 0)
            .map(|segment| segment.virtual_start..segment.virtual_end())
            .collect()
    }

    /// Whether the map describes the way from `original` to `virtual_text`:
    /// everything outside its segments is the same on both sides, and every
    /// boundary falls between characters.
    #[cfg(test)]
    pub fn describes(&self, original: &str, virtual_text: &str) -> bool {
        let (mut original_cursor, mut virtual_cursor) = (0usize, 0usize);
        for segment in &self.segments {
            let (original_start, virtual_start) = (
                segment.original_start as usize,
                segment.virtual_start as usize,
            );
            if original_start < original_cursor || virtual_start < virtual_cursor {
                return false;
            }
            let same = original.get(original_cursor..original_start)
                == virtual_text.get(virtual_cursor..virtual_start);
            if !same || original_start - original_cursor != virtual_start - virtual_cursor {
                return false;
            }
            original_cursor = segment.original_end() as usize;
            virtual_cursor = segment.virtual_end() as usize;
            if original.get(original_start..original_cursor).is_none()
                || virtual_text.get(virtual_start..virtual_cursor).is_none()
            {
                return false;
            }
        }
        original.get(original_cursor..).is_some()
            && original.get(original_cursor..) == virtual_text.get(virtual_cursor..)
    }

    /// Whether a virtual offset lies strictly inside inserted text, as opposed
    /// to on one of its edges.
    pub fn is_inside_insertion(&self, virtual_offset: u32) -> bool {
        let index = self
            .segments
            .partition_point(|segment| segment.virtual_start < virtual_offset);
        index.checked_sub(1).is_some_and(|index| {
            let segment = &self.segments[index];
            segment.original_len == 0 && virtual_offset < segment.virtual_end()
        })
    }

    /// The map after an edit of the original text that replaced
    /// `original` with `new_len` bytes, and the matching `virtual_range` of
    /// the virtual text with the same new text. The virtual range must be
    /// [clean](Self::is_clean).
    pub fn shifted(&self, original: Range<u32>, virtual_range: Range<u32>, new_len: u32) -> Self {
        let original_delta = i64::from(new_len) - i64::from(original.end - original.start);
        let virtual_delta = i64::from(new_len) - i64::from(virtual_range.end - virtual_range.start);
        let segments = self
            .segments
            .iter()
            .map(|segment| {
                if segment.virtual_end() <= virtual_range.start
                    && !(segment.virtual_start == virtual_range.start
                        && virtual_range.start == virtual_range.end)
                {
                    segment.clone()
                } else {
                    Segment {
                        original_start: (i64::from(segment.original_start) + original_delta) as u32,
                        virtual_start: (i64::from(segment.virtual_start) + virtual_delta) as u32,
                        ..segment.clone()
                    }
                }
            })
            .collect();
        Self::new(segments)
    }
}

/// See [`SpanMap::original_cursor`].
pub struct OriginalCursor<'a> {
    segments: &'a [Segment],
    /// The first edit not entirely behind the last offset.
    next: usize,
    /// How much longer the virtual text is than the original up to `next`.
    delta: i64,
}

impl OriginalCursor<'_> {
    /// Same as [`SpanMap::to_original`]. Offsets must not decrease.
    pub fn next_original(&mut self, virtual_offset: u32) -> u32 {
        while let Some(segment) = self.segments.get(self.next) {
            if segment.virtual_start > virtual_offset {
                break;
            }
            if virtual_offset < segment.virtual_end() {
                return segment.original_start;
            }
            self.delta += i64::from(segment.virtual_len) - i64::from(segment.original_len);
            self.next += 1;
        }
        (i64::from(virtual_offset) - self.delta) as u32
    }

    /// [`SpanMap::to_original_range`] of a virtual range, and whether it is
    /// [synthesized](SpanMap::is_synthesized). Ranges must come in order and
    /// not overlap, like semantic tokens do; then every edit is looked at a
    /// bounded number of times.
    pub fn next_range(&mut self, start: u32, end: u32) -> (u32, u32, bool) {
        let original_start = self.next_original(start);
        let containing = self
            .segments
            .get(self.next)
            .filter(|segment| segment.virtual_start <= start && start < segment.virtual_end());
        let synthesized = start < end
            && containing
                .is_some_and(|segment| segment.original_len == 0 && end <= segment.virtual_end());
        if end <= start {
            return (original_start, original_start, synthesized);
        }
        // `to_original_end`, from where the start left off, without moving.
        let mut delta = self.delta;
        for segment in &self.segments[self.next..] {
            if segment.virtual_start >= end {
                break;
            }
            if end <= segment.virtual_end() {
                let original_end = if end == segment.virtual_end() {
                    segment.original_end()
                } else {
                    segment.original_start
                };
                return (
                    original_start,
                    original_end.max(original_start),
                    synthesized,
                );
            }
            delta += i64::from(segment.virtual_len) - i64::from(segment.original_len);
        }
        let original_end = (i64::from(end) - delta) as u32;
        (
            original_start,
            original_end.max(original_start),
            synthesized,
        )
    }
}

/// Moves an offset across an edit that replaced `edit` with `new_len` bytes.
/// Offsets inside the replaced text collapse onto its start.
pub fn shift_offset(offset: u32, edit: &Range<u32>, new_len: u32) -> u32 {
    if offset < edit.start || (offset == edit.start && edit.start != edit.end) {
        offset
    } else if offset >= edit.end {
        (i64::from(offset) + i64::from(new_len) - i64::from(edit.end - edit.start)) as u32
    } else {
        edit.start
    }
}

// --- Edits ------------------------------------------------------------------

/// A replacement of a byte range, in whichever text the range refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range<u32>,
    pub text: String,
}

/// Applies a set of edits the way LSP does: ranges refer to the text before
/// any of them, must not overlap, and insertions at one offset keep their
/// order. `None` if the set is not well formed.
pub fn apply_edits(text: &str, edits: &[TextEdit]) -> Option<String> {
    let mut order: Vec<&TextEdit> = edits.iter().collect();
    order.sort_by_key(|edit| (edit.range.start, edit.range.end));
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for edit in order {
        let (start, end) = (edit.range.start as usize, edit.range.end as usize);
        if start < cursor
            || end < start
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            return None;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(&edit.text);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Some(out)
}

/// The smallest single edit that turns `from` into `to`. It never splits a
/// character or a CRLF pair.
pub fn diff(from: &str, to: &str) -> Option<TextEdit> {
    if from == to {
        return None;
    }
    let (a, b) = (from.as_bytes(), to.as_bytes());
    let mut prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    while !from.is_char_boundary(prefix)
        || (prefix > 0 && a[prefix - 1] == b'\r' && a.get(prefix) == Some(&b'\n'))
    {
        prefix -= 1;
    }
    let mut suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    while !from.is_char_boundary(a.len() - suffix)
        || !to.is_char_boundary(b.len() - suffix)
        || (suffix > 0
            && suffix < a.len()
            && a[a.len() - suffix] == b'\n'
            && a[a.len() - suffix - 1] == b'\r')
    {
        suffix -= 1;
    }
    Some(TextEdit {
        range: prefix as u32..(a.len() - suffix) as u32,
        text: to[prefix..b.len() - suffix].to_string(),
    })
}

/// Text the virtual side copied from the original one: `copy` in the
/// virtual text holds `original` of the original text, with comments and
/// line breaks blanked, so each offset in it is that of the original.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Copied {
    pub original: Range<u32>,
    pub copy: Range<u32>,
}

/// The original text recovered from an edited virtual text, with the map
/// between the two (original side: the recovered text).
pub struct Inverse {
    pub text: String,
    pub map: SpanMap,
    /// Where the operators that were helper calls are in `text`, in order.
    pub operators: Vec<u32>,
}

/// Knows what the virtual text adds to the original one, and how to take it
/// out again.
pub trait Inverter {
    /// How much scaffolding a text contains. Edits must never add to it.
    fn scaffolding(&self, text: &str) -> usize;
    /// Turns virtual text back into original text. `fresh` marks text the
    /// edits wrote, which may be tidied up more freely than text the user
    /// wrote. `scaffold` marks what is left of the text the rewrite inserted;
    /// anything else that looks like scaffolding is the user's own.
    fn invert(
        &self,
        virtual_text: &str,
        fresh: &[Range<u32>],
        scaffold: &[Range<u32>],
    ) -> Option<Inverse>;
    /// Whether inverting the unedited virtual text gives back the original
    /// exactly. Edits are only judged against originals that do.
    fn round_trips(&self, original: &str, virtual_text: &str, scaffold: &[Range<u32>]) -> bool {
        self.invert(virtual_text, &[], scaffold)
            .is_some_and(|inverse| inverse.text == original)
    }
    /// Whether the operators at `operators` in an inverted `text` mean what
    /// the helper calls they were did: they are not outside the scopes that
    /// overload them, where code moved to another place can end up.
    fn overloads(&self, text: &str, operators: &[u32]) -> bool;
    /// The copies the virtual text holds of the original one, by where the
    /// copy is.
    fn copies(&self) -> Vec<Copied> {
        Vec::new()
    }
}

/// Where `ranges` of a text end up after `edits` (sorted, not overlapping):
/// the parts no edit replaced, moved along. The ranges are in order too, so
/// each edit is looked at for the ranges it cuts, and found by a binary
/// search for the rest.
fn carry_ranges(ranges: &[Range<u32>], edits: &[&TextEdit]) -> Vec<Range<u32>> {
    // How much longer the text is before each edit, and after the last.
    let mut deltas = Vec::with_capacity(edits.len() + 1);
    let mut delta: i64 = 0;
    deltas.push(delta);
    for edit in edits {
        delta += edit.text.len() as i64 - i64::from(edit.range.end - edit.range.start);
        deltas.push(delta);
    }
    // `before`: whether text inserted exactly at `offset` comes before it.
    // The edits that apply to an offset come first.
    let shift = |offset: u32, before: bool| {
        let applied = edits.partition_point(|edit| {
            if edit.range.start == edit.range.end {
                edit.range.start < offset || (before && edit.range.start == offset)
            } else {
                edit.range.end <= offset
            }
        });
        (i64::from(offset) + deltas[applied]) as u32
    };
    let mut carried = Vec::new();
    for range in ranges {
        let mut cursor = range.start;
        let mut pieces = Vec::new();
        let first = edits.partition_point(|edit| edit.range.end <= range.start);
        for edit in edits[first..]
            .iter()
            .take_while(|edit| edit.range.start < range.end)
        {
            let (start, end) = (edit.range.start, edit.range.end);
            let cuts = if start == end {
                range.start < start
            } else {
                end > range.start
            };
            if cuts {
                if start > cursor {
                    pieces.push(cursor..start);
                }
                cursor = cursor.max(end);
            }
        }
        if cursor < range.end {
            pieces.push(cursor..range.end);
        }
        carried.extend(
            pieces
                .into_iter()
                .map(|piece| shift(piece.start, true)..shift(piece.end, false)),
        );
    }
    carried
}

/// An edit of the original text, and which of the edits given to
/// [`map_edits`] it stands for (`None` when it stands for all of them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedEdit {
    pub source: Option<usize>,
    pub edit: TextEdit,
}

/// Carries edits of the virtual text over to the original text.
///
/// Edits that only touch text both sides share are mapped one by one. Anything
/// else is checked as a whole: the edited virtual text is turned back into
/// original text, and the result is only accepted if it contains no
/// scaffolding the original did not. Edits that only touched scaffolding
/// disappear. Returns `None` when the edits cannot be expressed in the
/// original text; callers must then drop the whole set.
///
/// Edits that touch or overlap a `guarded` virtual range are always checked
/// as a whole: a compound assignment's target, which the rewrite copies.
pub fn map_edits(
    original: &str,
    virtual_text: &str,
    map: &SpanMap,
    edits: &[TextEdit],
    guarded: &[Range<u32>],
    inverter: &dyn Inverter,
) -> Option<Vec<MappedEdit>> {
    let edited = apply_edits(virtual_text, edits)?;
    // The guarded ranges in order, and how far the ones up to each reach.
    let mut guarded = guarded.to_vec();
    guarded.sort_unstable_by_key(|range| range.start);
    let reach: Vec<u32> = guarded
        .iter()
        .scan(0, |reach, range| {
            *reach = range.end.max(*reach);
            Some(*reach)
        })
        .collect();
    let is_guarded = |start: u32, end: u32| {
        let starting = guarded.partition_point(|range| range.start <= end);
        starting
            .checked_sub(1)
            .is_some_and(|last| reach[last] >= start)
    };
    let simple = edits.iter().all(|edit| {
        let (start, end) = (edit.range.start, edit.range.end);
        map.is_clean(start, end)
            && !map.touches_from_outside(start, end)
            && !is_guarded(start, end)
            && inverter.scaffolding(&edit.text) == 0
    });
    if simple {
        return Some(
            edits
                .iter()
                .enumerate()
                .map(|(index, edit)| {
                    let (start, end) = map.to_original_range(edit.range.start, edit.range.end);
                    MappedEdit {
                        source: Some(index),
                        edit: TextEdit {
                            range: start..end,
                            text: edit.text.clone(),
                        },
                    }
                })
                .collect(),
        );
    }

    // Where each edit's new text ended up in the edited virtual text.
    let mut order: Vec<usize> = (0..edits.len()).collect();
    order.sort_by_key(|&index| (edits[index].range.start, edits[index].range.end));
    let mut fresh = vec![0..0; edits.len()];
    let mut delta: i64 = 0;
    for &index in &order {
        let edit = &edits[index];
        let start = (i64::from(edit.range.start) + delta) as u32;
        fresh[index] = start..start + edit.text.len() as u32;
        delta += edit.text.len() as i64 - i64::from(edit.range.end - edit.range.start);
    }

    // The user's text must survive a round trip untouched, or the comparison
    // below would attribute the difference to the edits. Turning text back
    // needs it to parse; while it does not, only names can be put in place
    // of names.
    let scaffold = map.inserted_ranges();
    if !inverter.round_trips(original, virtual_text, &scaffold) {
        return map_substitutions(original, virtual_text, map, edits, inverter);
    }
    let sorted: Vec<&TextEdit> = order.iter().map(|&index| &edits[index]).collect();
    let inverse = inverter.invert(&edited, &fresh, &carry_ranges(&scaffold, &sorted))?;
    if inverter.scaffolding(&inverse.text) > inverter.scaffolding(original)
        || !inverter.overloads(&inverse.text, &inverse.operators)
    {
        return None;
    }

    // Prefer edits that correspond one to one to the given ones.
    let mut granular = Vec::with_capacity(edits.len());
    for (index, (edit, fresh)) in edits.iter().zip(&fresh).enumerate() {
        let (start, end) = map.to_original_range(edit.range.start, edit.range.end);
        let (from, to) = if fresh.start == fresh.end {
            (0, 0)
        } else {
            inverse.map.to_original_range(fresh.start, fresh.end)
        };
        let Some(text) = inverse.text.get(from as usize..to as usize) else {
            granular.clear();
            break;
        };
        if start != end || !text.is_empty() {
            granular.push(MappedEdit {
                source: Some(index),
                edit: TextEdit {
                    range: start..end,
                    text: text.to_string(),
                },
            });
        }
    }
    let plain: Vec<TextEdit> = granular.iter().map(|mapped| mapped.edit.clone()).collect();
    if apply_edits(original, &plain).as_deref() == Some(inverse.text.as_str()) {
        return Some(granular);
    }
    Some(
        diff(original, &inverse.text)
            .map(|edit| MappedEdit { source: None, edit })
            .into_iter()
            .collect(),
    )
}

/// Carries edits that each put a name in place of a name over, checking
/// every copy the virtual text holds against what it copies: an edit of a
/// copy must be the edit of the user's text there, and an edit of the
/// user's text inside something copied must be made in each copy too. A
/// rename is that, and needs no parse to be checked.
fn map_substitutions(
    original: &str,
    virtual_text: &str,
    map: &SpanMap,
    edits: &[TextEdit],
    inverter: &dyn Inverter,
) -> Option<Vec<MappedEdit>> {
    let mut copies = inverter.copies();
    copies.sort_unstable_by_key(|copied| copied.copy.start);
    // The user's own text, and the copies, as each edit changes them.
    let mut own: Vec<(Range<u32>, usize)> = Vec::new();
    let mut copied: Vec<(Range<u32>, &str)> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let (start, end) = (edit.range.start, edit.range.end);
        let old = virtual_text.get(start as usize..end as usize)?;
        if !is_name(old)
            || !is_name(&edit.text)
            || !is_whole_name(virtual_text, start, end)
            || inverter.scaffolding(&edit.text) > 0
        {
            return None;
        }
        if map.is_clean(start, end) && !map.touches_from_outside(start, end) {
            let (from, to) = map.to_original_range(start, end);
            own.push((from..to, index));
            continue;
        }
        let holder = copies.partition_point(|copied| copied.copy.start <= start);
        let copy = copies[..holder]
            .last()
            .filter(|copied| end <= copied.copy.end)?;
        let at = copy.original.start + (start - copy.copy.start);
        let range = at..at + (end - start);
        if original.get(range.start as usize..range.end as usize) != Some(old) {
            return None;
        }
        copied.push((range, &edit.text));
    }
    let by_original: HashMap<(u32, u32), &str> = own
        .iter()
        .map(|(range, index)| ((range.start, range.end), edits[*index].text.as_str()))
        .collect();
    if copied
        .iter()
        .any(|(range, text)| by_original.get(&(range.start, range.end)) != Some(text))
    {
        return None;
    }
    let by_virtual: HashMap<(u32, u32), &str> = edits
        .iter()
        .map(|edit| ((edit.range.start, edit.range.end), edit.text.as_str()))
        .collect();
    own.sort_unstable_by_key(|(range, _)| range.start);
    for copy in &copies {
        let first = own.partition_point(|(range, _)| range.end <= copy.original.start);
        for (range, index) in own[first..]
            .iter()
            .take_while(|(range, _)| range.start < copy.original.end)
        {
            if range.start < copy.original.start || copy.original.end < range.end {
                return None;
            }
            let at = copy.copy.start + (range.start - copy.original.start);
            let expected = by_virtual.get(&(at, at + (range.end - range.start)));
            if expected != Some(&edits[*index].text.as_str()) {
                return None;
            }
        }
    }
    Some(
        own.into_iter()
            .map(|(range, index)| MappedEdit {
                source: Some(index),
                edit: TextEdit {
                    range,
                    text: edits[index].text.clone(),
                },
            })
            .collect(),
    )
}

fn is_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn is_name(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(|ch: char| ch.is_ascii_digit())
        && text.chars().all(is_name_char)
}

/// Whether `start..end` of `text` is no part of a longer name.
fn is_whole_name(text: &str, start: u32, end: u32) -> bool {
    let before = text[..start as usize].chars().next_back();
    let after = text[end as usize..].chars().next();
    !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
}

/// How LSP positions count columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoding {
    #[default]
    Utf16,
    Utf8,
}

/// Converts between byte offsets and `(line, column)` positions.
#[derive(Clone, Debug)]
pub struct LineIndex {
    line_starts: Vec<u32>,
    len: u32,
    encoding: Encoding,
}

/// A zero-based line and column, as used by LSP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

impl LineIndex {
    /// An index with UTF-16 columns.
    pub fn new(text: &str) -> Self {
        Self::with_encoding(text, Encoding::Utf16)
    }

    pub fn with_encoding(text: &str, encoding: Encoding) -> Self {
        let mut line_starts = vec![0];
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'\n' => line_starts.push(index as u32 + 1),
                b'\r' => {
                    if bytes.get(index + 1) == Some(&b'\n') {
                        index += 1;
                    }
                    line_starts.push(index as u32 + 1);
                }
                _ => {}
            }
            index += 1;
        }
        Self {
            line_starts,
            len: text.len() as u32,
            encoding,
        }
    }

    /// How many lines the text has: one more than its line breaks.
    pub fn line_count(&self) -> u32 {
        self.line_starts.len() as u32
    }

    pub fn line_start(&self, line: u32) -> u32 {
        self.line_starts
            .get(line as usize)
            .copied()
            .unwrap_or(self.len)
    }

    /// The text of a line, without its line terminator.
    pub fn line_text<'a>(&self, text: &'a str, line: u32) -> &'a str {
        let start = self.line_start(line) as usize;
        let end = self.line_start(line + 1) as usize;
        text[start..end.max(start)].trim_end_matches(['\n', '\r'])
    }

    pub fn position(&self, text: &str, offset: u32) -> Position {
        let (line, start, end) = self.locate(text, offset);
        Position {
            line,
            character: self.units(&text[start..end]),
        }
    }

    /// Like [`position`](Self::position) for offsets that mostly increase:
    /// a column is counted from the previous offset when it is on the same
    /// line, not from the start of the line, so a long line costs its length
    /// once rather than once per offset.
    pub fn positions<'a>(&'a self, text: &'a str) -> Positions<'a> {
        Positions {
            index: self,
            text,
            last: None,
        }
    }

    /// Like [`offset`](Self::offset) for positions that mostly increase: a
    /// column is counted on from the previous position on the same line.
    pub fn offsets<'a>(&'a self, text: &'a str) -> Offsets<'a> {
        Offsets {
            index: self,
            text,
            last: None,
        }
    }

    /// The line of `offset`, where that line starts, and where its column
    /// ends: clamped to the line's text and to a character boundary, so it
    /// never points between the two halves of a CRLF or of a character.
    fn locate(&self, text: &str, offset: u32) -> (u32, usize, usize) {
        let offset = offset.min(self.len);
        let line = match self.line_starts.binary_search(&offset) {
            Ok(line) => line,
            Err(next) => next - 1,
        };
        let start = self.line_starts[line] as usize;
        let line_end = start + self.line_text(text, line as u32).len();
        let mut end = (offset as usize).min(line_end);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        (line as u32, start, end)
    }

    /// The length of `text` in this index's column units.
    fn units(&self, text: &str) -> u32 {
        match self.encoding {
            Encoding::Utf16 => text.encode_utf16().count() as u32,
            Encoding::Utf8 => text.len() as u32,
        }
    }

    pub fn offset(&self, text: &str, position: Position) -> u32 {
        if position.line as usize >= self.line_starts.len() {
            return self.len;
        }
        let start = self.line_starts[position.line as usize] as usize;
        let line = self.line_text(text, position.line);
        let mut units = 0;
        for (index, ch) in line.char_indices() {
            if units >= position.character {
                return (start + index) as u32;
            }
            units += match self.encoding {
                Encoding::Utf16 => ch.len_utf16() as u32,
                Encoding::Utf8 => ch.len_utf8() as u32,
            };
        }
        (start + line.len()) as u32
    }
}

/// See [`LineIndex::positions`].
pub struct Positions<'a> {
    index: &'a LineIndex,
    text: &'a str,
    /// The previous position, and the byte offset its column ends at.
    last: Option<(Position, usize)>,
}

impl Positions<'_> {
    pub fn position(&mut self, offset: u32) -> Position {
        let (line, start, end) = self.index.locate(self.text, offset);
        let (from, before) = match self.last {
            Some((last, last_end)) if last.line == line && last_end <= end => {
                (last_end, last.character)
            }
            _ => (start, 0),
        };
        let position = Position {
            line,
            character: before + self.index.units(&self.text[from..end]),
        };
        self.last = Some((position, end));
        position
    }
}

/// See [`LineIndex::offsets`].
pub struct Offsets<'a> {
    index: &'a LineIndex,
    text: &'a str,
    /// The line of the previous position, and the column and offset it
    /// ended at.
    last: Option<(u32, u32, usize)>,
}

impl Offsets<'_> {
    /// Same as [`LineIndex::offset`].
    pub fn offset(&mut self, position: Position) -> u32 {
        let index = self.index;
        if position.line as usize >= index.line_starts.len() {
            return index.len;
        }
        let line_start = index.line_start(position.line) as usize;
        let line_end = line_start + index.line_text(self.text, position.line).len();
        let (mut units, from) = match self.last {
            Some((line, units, offset)) if line == position.line && units <= position.character => {
                (units, offset)
            }
            _ => (0, line_start),
        };
        let mut offset = line_end;
        for (at, ch) in self.text[from..line_end].char_indices() {
            if units >= position.character {
                offset = from + at;
                break;
            }
            units += match index.encoding {
                Encoding::Utf16 => ch.len_utf16() as u32,
                Encoding::Utf8 => ch.len_utf8() as u32,
            };
        }
        self.last = Some((position.line, units, offset));
        offset as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> SpanMap {
        // original: `a+b`
        // virtual:  `f(a satisfies unknown,b)`
        SpanMap::new(vec![
            Segment {
                kind: EditKind::Prefix,
                original_start: 0,
                original_len: 0,
                virtual_start: 0,
                virtual_len: 2,
            },
            Segment {
                kind: EditKind::Suffix,
                original_start: 1,
                original_len: 0,
                virtual_start: 3,
                virtual_len: 18,
            },
            Segment {
                kind: EditKind::Replace,
                original_start: 1,
                original_len: 1,
                virtual_start: 21,
                virtual_len: 1,
            },
            Segment {
                kind: EditKind::Suffix,
                original_start: 3,
                original_len: 0,
                virtual_start: 23,
                virtual_len: 1,
            },
        ])
    }

    #[test]
    fn original_offsets_land_on_the_same_characters() {
        let map = map();
        assert_eq!(map.to_virtual(0), 2, "start of `a` sits after the prefix");
        assert_eq!(map.to_virtual(1), 3, "end of `a` sits before its suffix");
        assert_eq!(map.to_virtual(2), 22, "start of `b` sits after the comma");
        assert_eq!(map.to_virtual(3), 23, "end of `b` sits before the `)`");
        assert_eq!(map.to_virtual_token(0), 2, "past the prefix");
        assert_eq!(
            map.to_virtual_token(1),
            21,
            "past the suffix, onto the comma"
        );
        assert_eq!(map.to_virtual_token(3), 24, "past the `)`");
    }

    #[test]
    fn virtual_offsets_collapse_onto_their_anchor() {
        let map = map();
        assert_eq!(map.to_original(0), 0);
        assert_eq!(map.to_original(1), 0);
        assert_eq!(map.to_original(2), 0);
        assert_eq!(map.to_original(3), 1);
        assert_eq!(map.to_original(10), 1, "inside ` satisfies unknown`");
        assert_eq!(map.to_original(21), 1, "the comma is the operator");
        assert_eq!(map.to_original(22), 2);
        assert_eq!(map.to_original(24), 3);
    }

    #[test]
    fn ranges_do_not_spill_over_trailing_insertions() {
        let map = map();
        assert_eq!(map.to_original_range(0, 24), (0, 3), "the whole call");
        assert_eq!(
            map.to_original_range(2, 21),
            (0, 1),
            "`a satisfies unknown`"
        );
        assert_eq!(map.to_original_range(21, 22), (1, 2), "the operator");
        assert_eq!(map.to_original_range(22, 23), (2, 3), "`b`");
    }

    #[test]
    fn synthesized_ranges_are_detected() {
        let map = map();
        assert!(map.is_synthesized(0, 1));
        assert!(map.is_synthesized(5, 9));
        assert!(!map.is_synthesized(2, 3));
        assert!(!map.is_synthesized(21, 22));
    }

    #[test]
    fn the_cursor_agrees_with_to_original() {
        let map = map();
        let mut cursor = map.original_cursor();
        for offset in 0..30 {
            assert_eq!(
                cursor.next_original(offset),
                map.to_original(offset),
                "{offset}"
            );
        }
    }

    #[test]
    fn the_range_cursor_agrees_with_to_original_range() {
        let map = map();
        // Ranges that follow each other, cut at the edges of the edits and
        // inside them, every which way.
        let points = [1, 2, 3, 5, 10, 21, 22, 23, 24, 27];
        for cuts in 0u32..(1 << points.len()) {
            let mut bounds = vec![0];
            bounds.extend(
                points
                    .iter()
                    .enumerate()
                    .filter(|(bit, _)| cuts & (1 << bit) != 0)
                    .map(|(_, &point)| point),
            );
            bounds.push(30);
            let mut cursor = map.original_cursor();
            for pair in bounds.windows(2) {
                let (start, end) = (pair[0], pair[1]);
                let (from, to) = map.to_original_range(start, end);
                assert_eq!(
                    cursor.next_range(start, end),
                    (from, to, map.is_synthesized(start, end)),
                    "{start}..{end}"
                );
            }
        }
        // Single ranges, including empty ones.
        for start in 0..30 {
            for end in start..30 {
                let (from, to) = map.to_original_range(start, end);
                let expected = (from, to, map.is_synthesized(start, end));
                assert_eq!(map.original_cursor().next_range(start, end), expected);
            }
        }
    }

    #[test]
    fn offsets_agree_with_offset() {
        let text = "let ż = '😀' + a;\r\nb\n\nconst c = 'é';";
        for encoding in [Encoding::Utf16, Encoding::Utf8] {
            let index = LineIndex::with_encoding(text, encoding);
            let mut offsets = index.offsets(text);
            let mut positions: Vec<Position> = (0..5)
                .flat_map(|line| (0..20).map(move |character| Position { line, character }))
                .collect();
            // Then jumping back, and within a line.
            positions.extend(
                [(0, 3), (0, 1), (0, 12), (0, 10), (3, 2), (1, 0)]
                    .map(|(line, character)| Position { line, character }),
            );
            for position in positions {
                assert_eq!(
                    offsets.offset(position),
                    index.offset(text, position),
                    "{position:?} {encoding:?}"
                );
            }
        }
    }

    #[test]
    fn an_insertion_shifts_what_follows() {
        // `a+b` with `;x;` inserted in front of everything.
        let map = map().with_insertion(0, 0, 3);
        assert_eq!(map.to_original(1), 0, "inside the insertion");
        assert_eq!(map.to_original(5), 0, "`a` after the prefix");
        assert_eq!(map.to_original(24), 1, "the comma");
        assert_eq!(map.to_original(27), 3, "the end");
        assert_eq!(map.to_virtual(0), 5, "start of `a`");
        // At the end of the text.
        let map = SpanMap::default().with_insertion(3, 3, 2);
        assert_eq!(map.to_original(4), 3);
        assert_eq!(map.to_virtual(1), 1);
    }

    #[test]
    fn positions_agree_with_position() {
        let text = "let ż = '😀' + a;\r\nb\n\nconst c = 'é';";
        for encoding in [Encoding::Utf16, Encoding::Utf8] {
            let index = LineIndex::with_encoding(text, encoding);
            let mut positions = index.positions(text);
            // Forwards, through the middle of characters and CRLFs, then
            // jumping back.
            let offsets = (0..=text.len() as u32 + 2).chain([3, 0, 20, 9]);
            for offset in offsets {
                assert_eq!(
                    positions.position(offset),
                    index.position(text, offset),
                    "{offset} {encoding:?}"
                );
            }
        }
    }

    #[test]
    fn edits_touching_a_rewritten_expression_from_outside_are_noticed() {
        let map = map();
        assert!(map.touches_from_outside(24, 24), "right after the call");
        assert!(map.touches_from_outside(0, 0), "right before it");
        assert!(!map.touches_from_outside(2, 3), "`a` itself");
        assert!(!map.touches_from_outside(23, 23), "the end of `b`");
        assert!(map.describes("a+b", "f(a satisfies unknown,b)"));
        assert!(!map.describes("x+b", "f(a satisfies unknown,b)"));
        assert!(!map.describes("a+bc", "f(a satisfies unknown,b)"));
    }

    #[test]
    fn ranges_are_carried_through_edits() {
        let edit = |start: u32, end: u32, text: &str| TextEdit {
            range: start..end,
            text: text.to_string(),
        };
        let edits = [edit(2, 4, "xyz"), edit(10, 10, "--"), edit(20, 22, "")];
        let sorted: Vec<&TextEdit> = edits.iter().collect();
        assert_eq!(
            carry_ranges(&[0..3, 5..9, 8..12, 21..30, 10..11], &sorted),
            [0..2, 6..10, 9..11, 13..15, 23..31, 13..14]
        );
    }

    #[test]
    fn line_index_speaks_utf16() {
        let text = "let ż = '😀';\r\nnext";
        let index = LineIndex::new(text);
        let after_emoji = text.find('\'').unwrap() as u32 + 1 + '😀'.len_utf8() as u32;
        let position = index.position(text, after_emoji);
        assert_eq!(
            position,
            Position {
                line: 0,
                character: 11
            }
        );
        assert_eq!(index.offset(text, position), after_emoji);
        assert_eq!(
            index.offset(
                text,
                Position {
                    line: 1,
                    character: 2
                }
            ),
            text.find("xt").unwrap() as u32
        );
        assert_eq!(index.line_text(text, 0), "let ż = '😀';");
    }
}
