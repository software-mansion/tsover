//! Position bookkeeping between a source file as the user wrote it ("original")
//! and the text handed to the TypeScript compiler ("virtual").
//!
//! All offsets are UTF-8 byte offsets. [`LineIndex`] converts them to and from
//! the `(line, UTF-16 column)` pairs that both the language server protocol and
//! the compiler's API speak.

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
}

impl SpanMap {
    pub fn new(segments: Vec<Segment>) -> Self {
        debug_assert!(segments
            .windows(2)
            .all(|pair| pair[0].virtual_end() <= pair[1].virtual_start));
        Self { segments }
    }

    /// Maps an original offset into the virtual text.
    ///
    /// An offset is a boundary between two characters. When virtual text was
    /// inserted at that boundary, trailing insertions stay behind the mapped
    /// offset and leading insertions stay ahead of it, so the result always
    /// touches the same original characters the input did.
    pub fn to_virtual(&self, original: u32) -> u32 {
        let mut delta: i64 = 0;
        for segment in &self.segments {
            if segment.original_start > original {
                break;
            }
            if segment.original_start == original {
                match segment.kind {
                    // Stop in front of everything inserted here.
                    EditKind::Suffix | EditKind::Replace => break,
                    EditKind::Prefix => {}
                }
            } else if original < segment.original_end() {
                // Inside replaced text: clamp to the start of the replacement.
                return segment.virtual_start;
            }
            delta += i64::from(segment.virtual_len) - i64::from(segment.original_len);
        }
        (i64::from(original) + delta) as u32
    }

    /// Maps a virtual offset back to the original text. Offsets that fall
    /// inside inserted text collapse onto the original offset it was inserted
    /// at.
    pub fn to_original(&self, virtual_offset: u32) -> u32 {
        let mut delta: i64 = 0;
        for segment in &self.segments {
            if segment.virtual_start > virtual_offset {
                break;
            }
            if virtual_offset < segment.virtual_end() {
                return segment.original_start;
            }
            delta += i64::from(segment.virtual_len) - i64::from(segment.original_len);
        }
        (i64::from(virtual_offset) - delta) as u32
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
        let mut delta: i64 = 0;
        for segment in &self.segments {
            if segment.virtual_start >= virtual_end {
                break;
            }
            if virtual_end <= segment.virtual_end() {
                // Ends inside (or exactly at the end of) this edit.
                return if virtual_end == segment.virtual_end() {
                    segment.original_end()
                } else {
                    segment.original_start
                };
            }
            delta += i64::from(segment.virtual_len) - i64::from(segment.original_len);
        }
        (i64::from(virtual_end) - delta) as u32
    }

    /// Whether a virtual range lies entirely inside text that has no original
    /// counterpart. Results pointing there (a rename location in a duplicated
    /// operand, say) should be dropped rather than mapped.
    pub fn is_synthesized(&self, virtual_start: u32, virtual_end: u32) -> bool {
        self.segments.iter().any(|segment| {
            segment.original_len == 0
                && segment.virtual_start <= virtual_start
                && virtual_end <= segment.virtual_end()
                && virtual_start < virtual_end
        })
    }
}

/// Converts between byte offsets and `(line, UTF-16 column)` positions.
#[derive(Clone, Debug)]
pub struct LineIndex {
    line_starts: Vec<u32>,
    len: u32,
}

/// A zero-based line and UTF-16 column, as used by LSP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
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
        }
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
        let offset = offset.min(self.len);
        let line = match self.line_starts.binary_search(&offset) {
            Ok(line) => line,
            Err(next) => next - 1,
        };
        let start = self.line_starts[line] as usize;
        let mut end = offset as usize;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let character = text[start..end].encode_utf16().count() as u32;
        Position {
            line: line as u32,
            character,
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
            units += ch.len_utf16() as u32;
        }
        (start + line.len()) as u32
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
