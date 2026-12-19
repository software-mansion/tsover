//! Reads the compiler's binary source-file encoding (TypeScript 7.1,
//! `internal/api/encoder`, protocol version 10) far enough to pair the nodes of
//! a file as the user wrote it with the nodes of its rewritten counterpart.
//!
//! Only the header, the file text and the flat node table are decoded. A node
//! handle (`index.#fileId`) is an index into that table, so translating a
//! handle from one file to the other is a table lookup once the two tables are
//! paired.

use std::collections::HashMap;

use crate::mapping::SpanMap;

const PROTOCOL_VERSION: u8 = 10;
const HEADER_SIZE: usize = 64;
const NODE_SIZE: usize = 28;
const NODE_LIST: u32 = u32::MAX;

/// SyntaxKind values of TypeScript 7.1 (`typescript/enums/syntaxKind`).
pub const KIND_CALL_EXPRESSION: u32 = 214;
pub const KIND_BINARY_EXPRESSION: u32 = 227;
pub const KIND_COMMA_TOKEN: u32 = 27;
pub const KIND_AMPERSAND_AMPERSAND_TOKEN: u32 = 55;
pub const KIND_BAR_BAR_TOKEN: u32 = 56;
pub const KIND_QUESTION_QUESTION_TOKEN: u32 = 60;
pub const KIND_INSTANCEOF_KEYWORD: u32 = 103;
pub const KIND_ARRAY_LITERAL_EXPRESSION: u32 = 210;
pub const KIND_OBJECT_LITERAL_EXPRESSION: u32 = 211;
pub const KIND_PARENTHESIZED_EXPRESSION: u32 = 218;
pub const KIND_FUNCTION_EXPRESSION: u32 = 219;
pub const KIND_ARROW_FUNCTION: u32 = 220;
pub const KIND_RETURN_STATEMENT: u32 = 254;
pub const KIND_FUNCTION_DECLARATION: u32 = 263;
/// `MethodDeclaration`, `Constructor`, `GetAccessor`, `SetAccessor`.
pub const KINDS_METHOD_LIKE: std::ops::RangeInclusive<u32> = 175..=179;
/// `FirstTypeNode` to `LastTypeNode`.
pub const TYPE_NODES: std::ops::RangeInclusive<u32> = 183..=206;
/// Keywords that are types: `void`, `any`, `boolean`, `intrinsic`, `never`,
/// `number`, `object`, `string`, `symbol`, `undefined`, `unknown`, `bigint`.
pub const TYPE_KEYWORDS: &[u32] = &[115, 132, 135, 140, 145, 149, 150, 153, 154, 156, 158, 162];
pub const KIND_AWAIT_EXPRESSION: u32 = 224;
pub const KIND_CONDITIONAL_EXPRESSION: u32 = 228;
pub const KIND_SPREAD_ELEMENT: u32 = 231;
pub const KIND_NON_NULL_EXPRESSION: u32 = 236;
pub const KIND_PROPERTY_ASSIGNMENT: u32 = 303;
pub const KIND_SHORTHAND_PROPERTY_ASSIGNMENT: u32 = 304;
pub const KIND_SPREAD_ASSIGNMENT: u32 = 305;
pub const KIND_NUMERIC_LITERAL: u32 = 8;
pub const KIND_STRING_LITERAL: u32 = 10;
pub const KIND_NO_SUBSTITUTION_TEMPLATE_LITERAL: u32 = 14;
pub const KIND_IDENTIFIER: u32 = 79;
pub const KIND_PRIVATE_IDENTIFIER: u32 = 80;
/// `FirstKeyword` to `LastKeyword`.
pub const KEYWORDS: std::ops::RangeInclusive<u32> = 82..=166;
const KIND_END_OF_FILE: u32 = 1;
const KIND_JSX_TEXT: u32 = 11;
/// `FirstPunctuation` to `LastPunctuation`: `{` to `^=`, the operators among them.
const PUNCTUATION: std::ops::RangeInclusive<u32> = 18..=78;
const FIRST_JSDOC_NODE: u32 = 308;
const LAST_JSDOC_NODE: u32 = 343;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: u32,
    /// UTF-16 offsets, as encoded. `pos` includes leading trivia.
    pub pos: u32,
    pub end: u32,
    pub parent: u32,
}

impl Node {
    pub fn is_list(&self) -> bool {
        self.kind == NODE_LIST
    }
}

/// Whether nodes of a kind are JSDoc, which lives in comments.
pub fn is_jsdoc(kind: u32) -> bool {
    (FIRST_JSDOC_NODE..=LAST_JSDOC_NODE).contains(&kind)
}

/// Whether nodes of a kind are punctuation tokens, such as an operator.
pub fn is_token(kind: u32) -> bool {
    PUNCTUATION.contains(&kind)
}

/// The parts of an encoded source file tsover needs.
#[derive(Clone, Debug)]
pub struct Decoded {
    /// The source file's node ID, as used in node handles and descriptors.
    pub node_id: u64,
    /// `contentHash` as the API spells it in source-file descriptors.
    pub content_hash: String,
    pub text: String,
    /// Index 0 is the nil sentinel, index 1 the source file.
    pub nodes: Vec<Node>,
}

impl Decoded {
    /// The source file's end-of-file token.
    pub fn end_of_file(&self) -> Option<u32> {
        self.nodes
            .iter()
            .rposition(|node| node.kind == KIND_END_OF_FILE && node.parent == 1)
            .map(|index| index as u32)
    }

    /// The node a node belongs to, past the node list that holds it.
    pub fn parent_of(&self, index: u32) -> Option<u32> {
        let mut parent = self.nodes.get(index as usize)?.parent;
        while self.nodes.get(parent as usize)?.is_list() {
            parent = self.nodes[parent as usize].parent;
        }
        (parent != 0 && parent != index).then_some(parent)
    }

    /// The children of a node in order, those in its node lists among them.
    /// Nodes are in preorder, so a node's subtree follows it, and ends at
    /// the first node whose parent comes before it.
    pub fn children(&self, index: u32) -> Vec<u32> {
        let mut children = Vec::new();
        for (at, node) in self.nodes.iter().enumerate().skip(index as usize + 1) {
            if node.parent < index {
                break;
            }
            let parent = node.parent as usize;
            let child = parent == index as usize
                || (self.nodes[parent].is_list() && self.nodes[parent].parent == index);
            if child && !node.is_list() {
                children.push(at as u32);
            }
        }
        children
    }
}

fn le32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn le64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// The source file node ID stamped into an encoded file's header.
pub fn node_id(data: &[u8]) -> Option<u64> {
    le64(data, 44).filter(|id| *id != 0)
}

pub fn decode(data: &[u8]) -> Result<Decoded, String> {
    let malformed = || "malformed source file encoding".to_string();
    if data.len() < HEADER_SIZE {
        return Err(malformed());
    }
    if data[3] != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported source file encoding version {} (tsover reads version {PROTOCOL_VERSION})",
            data[3]
        ));
    }
    let hash_lo = le64(data, 4).ok_or_else(malformed)?;
    let hash_hi = le64(data, 12).ok_or_else(malformed)?;
    let strings = le32(data, 24).ok_or_else(malformed)? as usize;
    let string_data = le32(data, 28).ok_or_else(malformed)? as usize;
    let extended = le32(data, 32).ok_or_else(malformed)? as usize;
    let nodes_at = le32(data, 40).ok_or_else(malformed)? as usize;
    if !(strings <= string_data && string_data <= extended && nodes_at <= data.len()) {
        return Err(malformed());
    }
    let count = (data.len() - nodes_at) / NODE_SIZE;
    let mut nodes = Vec::with_capacity(count);
    for index in 0..count {
        let at = nodes_at + index * NODE_SIZE;
        nodes.push(Node {
            kind: le32(data, at).ok_or_else(malformed)?,
            pos: le32(data, at + 4).ok_or_else(malformed)?,
            end: le32(data, at + 8).ok_or_else(malformed)?,
            parent: le32(data, at + 16).ok_or_else(malformed)?,
        });
    }
    // The source file's extended data starts with the string index of its text.
    let root_data = le32(data, nodes_at + NODE_SIZE + 20).ok_or_else(malformed)?;
    if root_data & 0xc000_0000 != 0x8000_0000 {
        return Err(malformed());
    }
    let text_index =
        le32(data, extended + (root_data & 0x00ff_ffff) as usize).ok_or_else(malformed)?;
    let offsets = strings + text_index as usize * 4;
    let start = le32(data, offsets).ok_or_else(malformed)? as usize;
    let end = le32(data, offsets + 4).ok_or_else(malformed)? as usize;
    let text = data
        .get(string_data + start..string_data + end)
        .ok_or_else(malformed)?;
    Ok(Decoded {
        node_id: node_id(data).unwrap_or(0),
        content_hash: format!("{hash_hi:016x}{hash_lo:016x}"),
        text: String::from_utf8_lossy(text).into_owned(),
        nodes,
    })
}

// --- The stock library's tree ---------------------------------------------------

/// Where the stock part of a library tree ends: the overlay's tree (the stock
/// text with tsover's declarations appended) as the stock tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cut {
    /// The first node of the appended declarations, which is the stock
    /// tree's end-of-file token.
    pub first_appended: u32,
    /// The overlay tree's end-of-file token.
    pub end_of_file: u32,
}

impl Cut {
    /// A node of the overlay tree as the stock tree has it: the same index
    /// below the cut, its own index for the end-of-file token, and `None`
    /// for the appended declarations.
    pub fn to_stock(self, index: u32) -> Option<u32> {
        if index < self.first_appended {
            Some(index)
        } else if index == self.end_of_file {
            Some(self.first_appended)
        } else {
            None
        }
    }

    /// A node of the stock tree as the overlay tree has it.
    pub fn to_overlay(self, index: u32) -> u32 {
        if index == self.first_appended {
            self.end_of_file
        } else {
            index
        }
    }
}

const NO_DATA: u32 = u32::MAX;
const NODE_NEXT: usize = 12;
const NODE_DATA: usize = 20;
/// `SourceFile` extended data: string indices of its text, file name, path
/// and original text, and the node indices of its module indicators.
const SOURCE_TEXT: usize = 0;
const SOURCE_FILE_NAME: usize = 4;
const SOURCE_PATH: usize = 8;
const SOURCE_STRUCTURED: [usize; 2] = [32, 36];
const SOURCE_INDICATORS: [usize; 2] = [44, 48];
const SOURCE_ORIGINAL_TEXT: usize = 52;
const HEADER_BINDER_DATA: usize = 60;

fn put32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// The overlay's encoded tree of a library as the encoding of the stock
/// library: its text cut after `stock_text` (UTF-8 and UTF-16 lengths),
/// the appended statements gone, and the file named `file_name` at `path`.
/// The server's identity of the tree (node ID, content hash) stays, so
/// that handles into it keep resolving.
pub fn stock_tree(
    data: &[u8],
    stock_bytes: u32,
    stock_units: u32,
    file_name: &str,
    path: &str,
) -> Result<(Vec<u8>, Cut), String> {
    let malformed = |what: &str| format!("unexpected library tree: {what}");
    let tree = decode(data)?;
    let string_offsets = le32(data, 24).ok_or_else(|| malformed("header"))? as usize;
    let string_data = le32(data, 28).ok_or_else(|| malformed("header"))? as usize;
    let extended = le32(data, 32).ok_or_else(|| malformed("header"))? as usize;
    let nodes_at = le32(data, 40).ok_or_else(|| malformed("header"))? as usize;
    if le32(data, HEADER_BINDER_DATA) != Some(0) {
        return Err(malformed("binder data"));
    }
    let node = |index: u32| nodes_at + index as usize * NODE_SIZE;
    let field = |index: u32, offset: usize| le32(data, node(index) + offset).unwrap_or(0);
    let nodes = &tree.nodes;
    let list = (2..nodes.len() as u32)
        .find(|&index| nodes[index as usize].is_list() && nodes[index as usize].parent == 1)
        .ok_or_else(|| malformed("no statements"))?;
    let end_of_file = tree
        .end_of_file()
        .ok_or_else(|| malformed("no end of file"))?;
    // The statements, through their `next` links, up to the first appended one.
    let mut kept = Vec::new();
    let mut first_appended = end_of_file;
    let mut statement = if field(list, NODE_DATA) > 0 {
        list + 1
    } else {
        0
    };
    while statement != 0 {
        if nodes[statement as usize].end > stock_units {
            first_appended = statement;
            break;
        }
        kept.push(statement);
        statement = field(statement, NODE_NEXT);
    }
    let root_data = field(1, NODE_DATA);
    let root = extended + (root_data & 0x00ff_ffff) as usize;
    let source = |offset: usize| le32(data, root + offset).unwrap_or(NO_DATA);
    let indicators_cut = SOURCE_INDICATORS
        .iter()
        .any(|&offset| source(offset) >= first_appended);
    let structured = SOURCE_STRUCTURED
        .iter()
        .any(|&offset| source(offset) != NO_DATA);
    if indicators_cut || structured || first_appended > end_of_file {
        return Err(malformed("module structure"));
    }

    // Strings: the text cut short, new ones for the name and path.
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..extended]);
    let added = |out: &mut Vec<u8>, text: &str| {
        let start = (out.len() - string_data) as u32;
        out.extend_from_slice(text.as_bytes());
        (start, start + text.len() as u32)
    };
    let names = [
        (SOURCE_FILE_NAME, added(&mut out, file_name)),
        (SOURCE_PATH, added(&mut out, path)),
    ];
    // A string index points at its start offset; its end follows.
    let entry = |index: u32| string_offsets + index as usize * 4;
    for (offset, (start, end)) in names {
        let at = entry(source(offset));
        put32(&mut out, at, start);
        put32(&mut out, at + 4, end);
    }
    for offset in [SOURCE_TEXT, SOURCE_ORIGINAL_TEXT] {
        let index = source(offset);
        if index == NO_DATA {
            continue;
        }
        let at = entry(index);
        let start = le32(&out, at).ok_or_else(|| malformed("strings"))?;
        put32(&mut out, at + 4, start + stock_bytes);
    }
    let shift = (out.len() - extended) as u32;
    out.extend_from_slice(&data[extended..nodes_at]);
    for offset in [32, 36, 40] {
        let value = le32(&out, offset).ok_or_else(|| malformed("header"))?;
        put32(&mut out, offset, value + shift);
    }

    // Nodes: the stock ones, then the end-of-file token.
    let new_nodes = out.len();
    out.extend_from_slice(&data[nodes_at..node(first_appended)]);
    out.extend_from_slice(&data[node(end_of_file)..node(end_of_file) + NODE_SIZE]);
    let at = |index: u32| new_nodes + index as usize * NODE_SIZE;
    let last_end = kept.last().map_or(0, |&last| nodes[last as usize].end);
    put32(&mut out, at(1) + 8, stock_units);
    put32(&mut out, at(list) + 8, last_end);
    put32(&mut out, at(list) + NODE_NEXT, first_appended);
    put32(&mut out, at(list) + NODE_DATA, kept.len() as u32);
    if let Some(&last) = kept.last() {
        put32(&mut out, at(last) + NODE_NEXT, 0);
    }
    put32(&mut out, at(first_appended) + 4, last_end);
    put32(&mut out, at(first_appended) + 8, stock_units);
    put32(&mut out, at(first_appended) + NODE_NEXT, 0);
    Ok((
        out,
        Cut {
            first_appended,
            end_of_file,
        },
    ))
}

// --- UTF-16 offsets -----------------------------------------------------------

/// Converts between the UTF-16 offsets of the API and the UTF-8 offsets the
/// rest of tsover works in.
#[derive(Clone, Debug)]
pub struct Offsets {
    /// `None` for ASCII text, where both coincide.
    utf16_to_utf8: Option<Vec<u32>>,
    utf8_len: u32,
}

impl Offsets {
    pub fn new(text: &str) -> Self {
        if text.is_ascii() {
            return Self {
                utf16_to_utf8: None,
                utf8_len: text.len() as u32,
            };
        }
        let mut table = Vec::with_capacity(text.len() + 1);
        for (byte, character) in text.char_indices() {
            for _ in 0..character.len_utf16() {
                table.push(byte as u32);
            }
        }
        table.push(text.len() as u32);
        Self {
            utf16_to_utf8: Some(table),
            utf8_len: text.len() as u32,
        }
    }

    pub fn to_utf8(&self, utf16: u32) -> u32 {
        match &self.utf16_to_utf8 {
            None => utf16.min(self.utf8_len),
            Some(table) => table.get(utf16 as usize).copied().unwrap_or(self.utf8_len),
        }
    }

    pub fn to_utf16(&self, utf8: u32) -> u32 {
        match &self.utf16_to_utf8 {
            None => utf8.min(self.utf8_len),
            // The first UTF-16 offset at or after the byte offset.
            Some(table) => table.partition_point(|&byte| byte < utf8) as u32,
        }
    }
}

// --- Pairing ------------------------------------------------------------------

/// Skips whitespace and comments from `at`, like the scanner does before a
/// token.
pub fn skip_trivia(text: &str, mut at: usize) -> usize {
    let bytes = text.as_bytes();
    loop {
        let Some(rest) = text.get(at..) else {
            return at;
        };
        let Some(character) = rest.chars().next() else {
            return at;
        };
        if character.is_whitespace() || character == '\u{feff}' {
            at += character.len_utf8();
        } else if rest.starts_with("//") || (at == 0 && rest.starts_with("#!")) {
            at += rest
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .unwrap_or(rest.len());
        } else if let Some(comment) = rest.strip_prefix("/*") {
            at += comment.find("*/").map_or(rest.len(), |index| index + 4);
        } else {
            return at.min(bytes.len());
        }
    }
}

/// Where a node's text starts and ends, in UTF-8 offsets of `text`.
fn span(node: &Node, text: &str, offsets: &Offsets) -> (u32, u32) {
    let pos = offsets.to_utf8(node.pos);
    let end = offsets.to_utf8(node.end).max(pos);
    let raw = node.kind == KIND_JSX_TEXT || is_jsdoc(node.kind);
    let start = if raw {
        pos
    } else {
        (skip_trivia(text, pos as usize) as u32).min(end)
    };
    (start, end)
}

/// Node tables of the original file (`a`) and its rewrite (`b`), paired.
#[derive(Clone, Debug)]
pub struct Pairing {
    /// For each node of `b`, its counterpart in `a` (0 when there is none).
    pub b_to_a: Vec<u32>,
    /// For each node of `a`, its counterpart in `b` (0 when there is none).
    pub a_to_b: Vec<u32>,
    /// Where each node of `a` starts (past its leading trivia) and ends, in
    /// UTF-8 offsets of its text.
    pub a_spans: Vec<(u32, u32)>,
    /// The same for `b`.
    pub b_spans: Vec<(u32, u32)>,
}

impl Pairing {
    /// Pairs nodes that cover the same text: same kind, and a range in the
    /// rewrite that maps back onto the original range. The call a rewritten
    /// operator turned into stands in for the operator expression.
    pub fn new(a: &Decoded, b: &Decoded, map: &SpanMap) -> Self {
        let a_offsets = Offsets::new(&a.text);
        let b_offsets = Offsets::new(&b.text);
        let a_spans: Vec<(u32, u32)> = a
            .nodes
            .iter()
            .map(|node| span(node, &a.text, &a_offsets))
            .collect();
        let b_spans: Vec<(u32, u32)> = b
            .nodes
            .iter()
            .map(|node| span(node, &b.text, &b_offsets))
            .collect();
        let mut by_span: HashMap<(u32, u32, u32), Vec<u32>> = HashMap::new();
        for (index, node) in a.nodes.iter().enumerate().skip(1) {
            if node.is_list() {
                continue;
            }
            let (start, end) = a_spans[index];
            by_span
                .entry((node.kind, start, end))
                .or_default()
                .push(index as u32);
        }
        let mut b_to_a = vec![0u32; b.nodes.len()];
        let mut a_to_b = vec![0u32; a.nodes.len()];
        for (index, node) in b.nodes.iter().enumerate().skip(1) {
            if node.is_list() {
                continue;
            }
            let (start, end) = b_spans[index];
            if map.is_synthesized(start, end) || (start == end && map.is_inside_insertion(start)) {
                continue;
            }
            let (original_start, original_end) = if index == 1 {
                (0, a.text.len() as u32)
            } else {
                map.to_original_range(start, end)
            };
            let mut candidates = by_span.get(&(node.kind, original_start, original_end));
            if candidates.is_none() && node.kind == KIND_CALL_EXPRESSION {
                candidates = by_span.get(&(KIND_BINARY_EXPRESSION, original_start, original_end));
            }
            let Some(candidates) = candidates else {
                continue;
            };
            let chosen = candidates
                .iter()
                .copied()
                .find(|candidate| a_to_b[*candidate as usize] == 0)
                .unwrap_or(candidates[0]);
            b_to_a[index] = chosen;
            if a_to_b[chosen as usize] == 0 {
                a_to_b[chosen as usize] = index as u32;
            }
        }
        if a.nodes.len() > 1 && b.nodes.len() > 1 {
            b_to_a[1] = 1;
            a_to_b[1] = 1;
        }
        Self {
            b_to_a,
            a_to_b,
            a_spans,
            b_spans,
        }
    }

    /// The counterpart of a node of the rewrite. Nodes that only exist in the
    /// rewrite (the helper's name, `satisfies unknown`) are represented by
    /// their nearest ancestor that has one.
    pub fn original_of(&self, b: &Decoded, index: u32) -> Option<u32> {
        let mut current = index;
        for _ in 0..b.nodes.len() {
            let node = b.nodes.get(current as usize)?;
            if let Some(&found) = self.b_to_a.get(current as usize) {
                if found != 0 {
                    return Some(found);
                }
            }
            if current <= 1 || node.parent == current {
                return None;
            }
            current = node.parent;
        }
        None
    }

    /// The counterpart of a node of the original, if the rewrite has one.
    pub fn rewritten_of(&self, index: u32) -> Option<u32> {
        self.a_to_b
            .get(index as usize)
            .copied()
            .filter(|found| *found != 0)
    }

    /// Whether a node of the rewrite is the one its counterpart pairs with,
    /// rather than a copy the rewrite made of it.
    pub fn is_first_copy(&self, index: u32) -> bool {
        let original = self.b_to_a.get(index as usize).copied().unwrap_or(0);
        original != 0 && self.a_to_b.get(original as usize) == Some(&index)
    }

    /// Whether a node of the rewrite has a counterpart of its own, rather
    /// than standing in for an ancestor.
    pub fn has_own_counterpart(&self, index: u32) -> bool {
        self.b_to_a
            .get(index as usize)
            .is_some_and(|found| *found != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_are_found_through_node_lists() {
        let node = |kind, parent| Node {
            kind,
            pos: 0,
            end: 0,
            parent,
        };
        // A source file with two statements in a list, the first with a
        // child, and its end-of-file token.
        let tree = Decoded {
            node_id: 1,
            content_hash: String::new(),
            text: String::new(),
            nodes: vec![
                node(0, 0),
                node(307, 0),
                node(NODE_LIST, 1),
                node(245, 2),
                node(KIND_IDENTIFIER, 3),
                node(245, 2),
                node(KIND_END_OF_FILE, 1),
            ],
        };
        assert_eq!(tree.children(1), [3, 5, 6]);
        assert_eq!(tree.children(3), [4]);
        assert_eq!(tree.children(5), Vec::<u32>::new());
        assert_eq!(tree.parent_of(3), Some(1));
        assert_eq!(tree.parent_of(4), Some(3));
        assert_eq!(tree.parent_of(1), None);
    }

    #[test]
    fn utf16_offsets_round_trip() {
        let text = "a\u{1f600}é b";
        let offsets = Offsets::new(text);
        // a=0, emoji=1..3 (2 units), é=3, ' '=4, b=5
        assert_eq!(offsets.to_utf8(0), 0);
        assert_eq!(offsets.to_utf8(1), 1);
        assert_eq!(offsets.to_utf8(3), 5);
        assert_eq!(offsets.to_utf8(5), 8);
        assert_eq!(offsets.to_utf16(5), 3);
        assert_eq!(offsets.to_utf16(8), 5);
        assert_eq!(offsets.to_utf16(text.len() as u32), 6);
    }

    #[test]
    fn trivia_is_skipped() {
        let text = "  /* c */ // line\n  x";
        assert_eq!(skip_trivia(text, 0), text.len() - 1);
    }
}
