//! Source maps for output emitted from rewritten text.
//!
//! The compiler maps generated code to the text it was given. When that text
//! is a rewrite (`.d.ts` files always come from the checked text, JavaScript
//! does with `--rewriteOperators`), the source positions are translated back
//! to the file as the user wrote it through the transform's span map, and
//! `sourcesContent` is replaced with the original source.

use serde_json::Value;

use crate::mapping::{Position, SpanMap};
use crate::report::TsLines;

/// How one source file's rewritten text relates to its original.
pub struct TextMapping<'a> {
    original: &'a str,
    original_lines: TsLines,
    rewritten: &'a str,
    rewritten_lines: TsLines,
    map: &'a SpanMap,
}

impl<'a> TextMapping<'a> {
    pub fn new(original: &'a str, rewritten: &'a str, map: &'a SpanMap) -> Self {
        Self {
            original,
            original_lines: TsLines::new(original),
            rewritten,
            rewritten_lines: TsLines::new(rewritten),
            map,
        }
    }

    /// Maps a zero-based (line, UTF-16 column) in the rewritten text to the
    /// original text.
    pub fn to_original(&self, line: u32, column: u32) -> (u32, u32) {
        let offset = self.rewritten_lines.offset(
            self.rewritten,
            Position {
                line,
                character: column,
            },
        );
        let original = self.map.to_original(offset);
        let position = self.original_lines.position(self.original, original);
        (position.line, position.character)
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_digit(byte: u8) -> Option<u32> {
    BASE64
        .iter()
        .position(|&digit| digit == byte)
        .map(|index| index as u32)
}

/// One mapping segment with absolute values: generated column, then
/// optionally source index, source line, source column and name index.
type Segment = Vec<i64>;

fn decode_vlq(text: &str) -> Option<Vec<i64>> {
    let mut values = Vec::new();
    let mut value: i64 = 0;
    let mut shift = 0;
    for byte in text.bytes() {
        let digit = i64::from(base64_digit(byte)?);
        value += (digit & 31) << shift;
        if digit & 32 != 0 {
            shift += 5;
            if shift > 60 {
                return None;
            }
        } else {
            let negative = value & 1 == 1;
            let magnitude = value >> 1;
            values.push(if negative { -magnitude } else { magnitude });
            value = 0;
            shift = 0;
        }
    }
    (shift == 0).then_some(values)
}

fn encode_vlq(value: i64, out: &mut String) {
    let mut rest = if value < 0 {
        ((-value) << 1) | 1
    } else {
        value << 1
    };
    loop {
        let mut digit = rest & 31;
        rest >>= 5;
        if rest > 0 {
            digit |= 32;
        }
        out.push(BASE64[digit as usize] as char);
        if rest == 0 {
            break;
        }
    }
}

/// Decodes `mappings` into absolute segments per generated line.
fn decode_mappings(mappings: &str) -> Option<Vec<Vec<Segment>>> {
    let mut lines = Vec::new();
    // Source index, source line, source column and name index carry over
    // from line to line; the generated column restarts on every line.
    let mut state = [0i64; 4];
    for line in mappings.split(';') {
        let mut segments = Vec::new();
        let mut column = 0i64;
        for field in line.split(',').filter(|field| !field.is_empty()) {
            let values = decode_vlq(field)?;
            if !matches!(values.len(), 1 | 4 | 5) {
                return None;
            }
            column += values[0];
            let mut segment = vec![column];
            for (index, delta) in values[1..].iter().enumerate() {
                state[index] += delta;
                segment.push(state[index]);
            }
            segments.push(segment);
        }
        lines.push(segments);
    }
    Some(lines)
}

fn encode_mappings(lines: &[Vec<Segment>]) -> String {
    let mut out = String::new();
    let mut state = [0i64; 4];
    for (line_index, segments) in lines.iter().enumerate() {
        if line_index > 0 {
            out.push(';');
        }
        let mut column = 0i64;
        for (index, segment) in segments.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            encode_vlq(segment[0] - column, &mut out);
            column = segment[0];
            for (field, value) in segment[1..].iter().enumerate() {
                encode_vlq(value - state[field], &mut out);
                state[field] = *value;
            }
        }
    }
    out
}

/// Rewrites a source map in place. `mapping_for` gets each entry of
/// `sources` (with how many entries there are) and returns how that source
/// was rewritten, or `None` when it was not. Returns whether anything
/// changed.
pub fn remap<'m>(
    map: &mut Value,
    mut mapping_for: impl FnMut(usize, &str) -> Option<&'m TextMapping<'m>>,
) -> bool {
    let Some(sources) = map.get("sources").and_then(Value::as_array) else {
        return false;
    };
    let count = sources.len();
    let mappings_per_source: Vec<Option<&TextMapping>> = sources
        .iter()
        .map(|source| source.as_str().and_then(|name| mapping_for(count, name)))
        .collect();
    if mappings_per_source.iter().all(Option::is_none) {
        return false;
    }

    if let Some(mappings) = map.get("mappings").and_then(Value::as_str) {
        if let Some(mut lines) = decode_mappings(mappings) {
            for segment in lines.iter_mut().flatten() {
                if segment.len() < 4 {
                    continue;
                }
                let Some(Some(mapping)) = usize::try_from(segment[1])
                    .ok()
                    .and_then(|index| mappings_per_source.get(index))
                else {
                    continue;
                };
                let (line, column) = mapping.to_original(segment[2] as u32, segment[3] as u32);
                segment[2] = i64::from(line);
                segment[3] = i64::from(column);
            }
            map["mappings"] = Value::String(encode_mappings(&lines));
        }
    }

    if let Some(contents) = map.get_mut("sourcesContent").and_then(Value::as_array_mut) {
        for (index, content) in contents.iter_mut().enumerate() {
            if let (Some(Some(mapping)), true) =
                (mappings_per_source.get(index), content.is_string())
            {
                *content = Value::String(mapping.original.to_string());
            }
        }
    }
    true
}

/// Remaps the text of a `.map` file. Returns `None` when nothing changed.
pub fn remap_text<'m>(
    text: &str,
    mapping_for: impl FnMut(usize, &str) -> Option<&'m TextMapping<'m>>,
) -> Option<String> {
    let mut map: Value = serde_json::from_str(text).ok()?;
    remap(&mut map, mapping_for).then(|| serde_json::to_string(&map).ok())?
}

const INLINE_PREFIX: &str = "//# sourceMappingURL=data:application/json;base64,";

/// Where the base64 data of a map inlined into JavaScript starts and ends.
fn inline_data(javascript: &str) -> Option<(usize, usize)> {
    let start = javascript.rfind(INLINE_PREFIX)? + INLINE_PREFIX.len();
    let end = javascript[start..]
        .find(['\r', '\n'])
        .map_or(javascript.len(), |end| start + end);
    Some((start, end))
}

/// The source map inlined into JavaScript, if any.
pub fn inline_map(javascript: &str) -> Option<Value> {
    let (start, end) = inline_data(javascript)?;
    serde_json::from_slice(&base64_decode(&javascript[start..end])?).ok()
}

/// Remaps the source map inlined into an emitted JavaScript file, if any.
pub fn remap_inline<'m>(
    javascript: &str,
    mapping_for: impl FnMut(usize, &str) -> Option<&'m TextMapping<'m>>,
) -> Option<String> {
    let (data_start, data_end) = inline_data(javascript)?;
    let decoded = base64_decode(&javascript[data_start..data_end])?;
    let text = String::from_utf8(decoded).ok()?;
    let remapped = remap_text(&text, mapping_for)?;
    Some(format!(
        "{}{}{}",
        &javascript[..data_start],
        base64_encode(remapped.as_bytes()),
        &javascript[data_end..]
    ))
}

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(BASE64[(value >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u32> = text
        .bytes()
        .filter(|byte| *byte != b'=')
        .map(base64_digit)
        .collect::<Option<_>>()?;
    let mut out = Vec::with_capacity(digits.len() * 3 / 4);
    for chunk in digits.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut value = 0u32;
        for (index, digit) in chunk.iter().enumerate() {
            value |= digit << (18 - 6 * index);
        }
        for index in 0..chunk.len() - 1 {
            out.push((value >> (16 - 8 * index)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform::{transform, Mode};

    #[test]
    fn vlq_round_trips() {
        for value in [0, 1, -1, 15, 16, -16, 1000, -123_456] {
            let mut text = String::new();
            encode_vlq(value, &mut text);
            assert_eq!(decode_vlq(&text), Some(vec![value]), "{value} as {text}");
        }
        let mappings = "AAAA,MAAM,CAAC;;AACA,eAAO,MAAM";
        let lines = decode_mappings(mappings).unwrap();
        assert_eq!(encode_mappings(&lines), mappings);
    }

    #[test]
    fn base64_round_trips() {
        for text in ["", "a", "ab", "abc", "abcd", "{\"version\":3}"] {
            let encoded = base64_encode(text.as_bytes());
            assert_eq!(
                base64_decode(&encoded).unwrap(),
                text.as_bytes(),
                "{encoded}"
            );
        }
        assert_eq!(base64_encode(b"ab"), "YWI=");
    }

    #[test]
    fn positions_after_a_rewritten_operator_map_to_the_original() {
        let original = "'use tsover';\nconst x = a + b * c;\n";
        let output = transform(original, "x.ts", Mode::Runtime).unwrap();
        let mapping = TextMapping::new(original, &output.text, &output.map);
        let line = output.text.lines().nth(1).unwrap();
        let rewritten_column = line.find('c').unwrap() as u32;
        let original_column = original.lines().nth(1).unwrap().find('c').unwrap() as u32;
        assert_eq!(
            mapping.to_original(1, rewritten_column),
            (1, original_column)
        );
    }

    #[test]
    fn remaps_mappings_and_contents() {
        let original = "'use tsover';\nconst x = a + b;\n";
        let output = transform(original, "x.ts", Mode::Runtime).unwrap();
        let mapping = TextMapping::new(original, &output.text, &output.map);
        let column_of_b = output.text.lines().nth(1).unwrap().find('b').unwrap() as i64;
        let lines = vec![vec![], vec![vec![0, 0, 1, 0], vec![4, 0, 1, column_of_b]]];
        let map = serde_json::json!({
            "version": 3,
            "sources": ["x.ts"],
            "mappings": encode_mappings(&lines),
            "sourcesContent": [output.text],
        });
        let remapped = remap_text(&map.to_string(), |_, _| Some(&mapping)).unwrap();
        let remapped: Value = serde_json::from_str(&remapped).unwrap();
        let decoded = decode_mappings(remapped["mappings"].as_str().unwrap()).unwrap();
        assert_eq!(decoded[1][1], vec![4, 0, 1, 14]);
        assert_eq!(remapped["sourcesContent"][0], original);
    }
}
