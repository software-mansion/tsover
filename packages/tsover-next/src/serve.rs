//! `tsover transform --stdio`: the runtime rewrite as a long-lived process,
//! for bundler plugins.
//!
//! One JSON object per line in each direction. A request:
//!
//! ```json
//! {"id": 1, "file": "/src/main.ts", "code": "...", "mode": "runtime", "runtime": "tsover-runtime", "moduleKind": "esm"}
//! ```
//!
//! and its answer, which carries the same `id`:
//!
//! ```json
//! {"id": 1, "code": "...", "map": { "version": 3, ... }, "helpers": ["__tsover_add"]}
//! {"id": 1}                                // nothing to rewrite
//! {"id": 1, "warning": "..."}             // left alone, and why
//! {"id": 1, "error": "..."}               // a bad request, or a failure
//! ```
//!
//! `mode` is optional and `runtime` is the only one so far: every overloadable
//! operator inside a `'use tsover'` scope becomes a `tsover-runtime` call, and
//! `'use gpu'` scopes are left to TypeGPU. A typed mode, which would leave
//! arithmetic on plain numbers alone, would be another value here; a client
//! learns that a server does not know it from the `error` answer.
//!
//! `runtime`, also optional, names the module the helpers the rewritten code
//! calls are imported from (`tsover-runtime`). A rewritten file then binds
//! the ones it calls itself, with an `import` or a `require` (see
//! [`crate::bind`]). `moduleKind`, `"esm"` or `"commonjs"`, says how the
//! bundler loads a file whose extension and syntax do not tell: Rollup and
//! Vite load every file as an ES module, webpack knows from its rules.
//! `bindAs`, with the same values, decides it whatever the file says, for
//! code that is written out as it is, as esbuild does without bundling.
//!
//! `keepTargets`, also optional, is `true` for code whose compiler tells
//! what changed by the assignments it sees, as Svelte's does: a compound
//! assignment's target stays an assignment's target, written as it was (see
//! [`transform::Options::keep_targets`]).
//!
//! `typeOnlyEsm`, also optional, is `true` when the bundler's TypeScript
//! transform keeps a file whose `import` and `export` declarations are all
//! type-only an ES module, as Rolldown's does: then those declarations make
//! the file an ES module, where by default they say nothing about it.
//!
//! `lang`, also optional, is the language of a module whose name does not
//! end in its extension: `ts`, `tsx`, `mts`, `cts`, `js`, `jsx`, `mjs` or
//! `cjs`, as for the `<script lang="ts">` block of a Vue component
//! (`Widget.vue?vue&type=script&lang.ts`). `file` stays the module's name,
//! and the source map's. Such a block is compiled before tsover sees it,
//! and the compiler may put statements of its own in front of a directive
//! the block had: `<script setup>` becomes a `setup()` function that starts
//! with `__expose()`, and with `let __temp, __restore` for a top-level
//! `await`. A `'use tsover'` that only those keep from the start of its
//! function, with or without the rest of the block's directives
//! (`'use strict'`), is taken for that function's directive.
//!
//! `block`, `[start, end]` in UTF-16 code units, says that only that part
//! of `code` is the script, when `code` is a whole component whose compiler
//! takes its scripts from its source (a Svelte component, say); the rest is
//! left as it is. `bound` lists helpers (`__tsover_add`) that the module
//! the code ends up in imports already, as a component's earlier script
//! does for its later ones: the code then gets no import of them. A
//! rewrite's answer lists the helpers it calls as `helpers`, which, once
//! it is in place, the module binds.
//!
//! An answer carries a `warning` too when a `'use tsover'` cannot take
//! effect, so that the operators it was meant for are not left alone
//! silently: one that is not at the start of its file or function, and so
//! not a directive; a file that starts with a byte order mark and then a
//! hashbang, which tsover does not parse; or a module that is not a script
//! at all, such as a whole Vue component.
//!
//! A request that fails, even by a bug in the rewrite, gets an `error` answer
//! and the server carries on with the next one.

use std::io::{self, BufRead, Write};
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};

use oxc_allocator::Allocator;
use oxc_ast::ast::{BindingPattern, Expression, ExpressionStatement, FunctionBody, Statement};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde_json::{json, Map, Value};

use crate::bind::{self, ModuleKind, Stripping};
use crate::mapping::{LineIndex, SpanMap};
use crate::transform::{self, Mode, Outcome, Transformed};

pub fn run() -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = io::BufWriter::new(stdout.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(error) => {
                eprintln!("tsover: cannot read a request: {error}");
                return 1;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let answer = answer(&line);
        let written = serde_json::to_writer(&mut output, &answer)
            .map_err(io::Error::from)
            .and_then(|()| output.write_all(b"\n"))
            .and_then(|()| output.flush());
        if written.is_err() {
            // The client went away.
            return 0;
        }
    }
}

/// Answers one line of input.
fn answer(line: &str) -> Value {
    let request = match serde_json::from_str::<Value>(line) {
        Ok(request) => request,
        Err(error) => {
            return json!({ "id": request_id(line), "error": format!("not a valid request: {error}") })
        }
    };
    match panic::catch_unwind(AssertUnwindSafe(|| handle(&request))) {
        Ok(answer) => answer,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| text.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown cause".to_string());
            json!({
                "id": request.get("id").cloned().unwrap_or(Value::Null),
                "error": format!("tsover failed on this file ({message}). Please report it with the file's code."),
            })
        }
    }
}

/// The `id` of a request that is not valid JSON as a whole, if it can be
/// told: a string with an unpaired surrogate escape, which JavaScript allows
/// and Rust strings cannot hold, still has a readable `id`.
fn request_id(line: &str) -> Value {
    use serde_json::value::RawValue;
    serde_json::from_str::<std::collections::HashMap<String, Box<RawValue>>>(line)
        .ok()
        .and_then(|fields| serde_json::from_str(fields.get("id")?.get()).ok())
        .unwrap_or(Value::Null)
}

/// Answers one request.
pub fn handle(request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let mut answer = Map::new();
    answer.insert("id".to_string(), id);
    let fields = (
        request.get("file").and_then(Value::as_str),
        request.get("code").and_then(Value::as_str),
    );
    let (Some(file), Some(code)) = fields else {
        answer.insert("error".into(), "expected `file` and `code`".into());
        return Value::Object(answer);
    };
    match request.get("mode").and_then(Value::as_str) {
        None | Some("runtime") => {}
        Some(other) => {
            answer.insert("error".into(), format!("unsupported mode `{other}`").into());
            return Value::Object(answer);
        }
    }
    let runtime = request.get("runtime").and_then(Value::as_str);
    let assumed = match request.get("moduleKind").and_then(Value::as_str) {
        None => None,
        Some(name) => match ModuleKind::from_name(name) {
            Some(kind) => Some(kind),
            None => {
                answer.insert(
                    "error".into(),
                    format!("unsupported moduleKind `{name}`: expected `esm` or `commonjs`").into(),
                );
                return Value::Object(answer);
            }
        },
    };
    let decided = match request.get("bindAs").and_then(Value::as_str) {
        None => None,
        Some(name) => match ModuleKind::from_name(name) {
            Some(kind) => Some(kind),
            None => {
                answer.insert(
                    "error".into(),
                    format!("unsupported bindAs `{name}`: expected `esm` or `commonjs`").into(),
                );
                return Value::Object(answer);
            }
        },
    };
    let stripping = match request.get("typeOnlyEsm").and_then(Value::as_bool) {
        Some(true) => Stripping::KeepsModule,
        _ => Stripping::Erases,
    };
    // The name that says what the code is: its extension or its `lang`.
    let name = match request.get("lang").and_then(Value::as_str) {
        None => file.to_string(),
        Some(lang) if LANGS.contains(&lang) => format!("{file}.{lang}"),
        Some(other) => {
            answer.insert(
                "error".into(),
                format!(
                    "unsupported lang `{other}`: expected one of {}",
                    LANGS.join(", ")
                )
                .into(),
            );
            return Value::Object(answer);
        }
    };
    let block = match request.get("block") {
        None => 0..code.len(),
        Some(value) => match utf16_range(code, value) {
            Some(range) => range,
            None => {
                answer.insert(
                    "error".into(),
                    "`block` must be `[start, end]`, UTF-16 offsets into `code`".into(),
                );
                return Value::Object(answer);
            }
        },
    };
    let script = &code[block.clone()];
    let bound: Vec<&str> = match request.get("bound") {
        None => Vec::new(),
        Some(value) => match value
            .as_array()
            .and_then(|names| names.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        {
            Some(names) => names,
            None => {
                answer.insert(
                    "error".into(),
                    "`bound` must be an array of helper names".into(),
                );
                return Value::Object(answer);
            }
        },
    };
    let first_line = LineIndex::new(code).position(code, block.start as u32).line;
    let displaced = request
        .get("lang")
        .is_some()
        .then(|| displaced_directive(script, &name))
        .flatten();
    let compiled = displaced.as_ref().map_or_else(
        || script.to_string(),
        |displaced| displaced.restored(script),
    );
    if let Some(warning) = ineffective_scope(&compiled, &name, first_line) {
        answer.insert("warning".into(), warning.into());
    }
    let options = transform::Options {
        keep_targets: request.get("keepTargets").and_then(Value::as_bool) == Some(true),
        ..transform::Options::default()
    };
    match transform::try_transform_with(&compiled, &name, Mode::Runtime, &options) {
        Outcome::Unchanged => {}
        Outcome::Unparseable => {
            answer.insert(
                "warning".into(),
                "the file does not parse, so its operators were not rewritten".into(),
            );
        }
        Outcome::Rewritten(rewritten) => {
            let rewritten = match &displaced {
                Some(displaced) => displaced.unrestored(rewritten),
                None => rewritten,
            };
            answer.insert("helpers".into(), helpers(&rewritten).into());
            let rewritten = match runtime {
                Some(module) => {
                    let binding = match decided {
                        Some(kind) => bind::bind_runtime_decided(
                            script, &name, rewritten, module, kind, &bound,
                        ),
                        None => bind::bind_runtime(
                            script, &name, rewritten, module, assumed, stripping, &bound,
                        ),
                    };
                    match binding {
                        Ok(bound) => bound,
                        Err(error) => {
                            answer.insert("error".into(), error.into());
                            return Value::Object(answer);
                        }
                    }
                }
                None => rewritten,
            };
            let rewritten = in_place(code, &block, rewritten);
            let map = source_map(file, code, &rewritten.text, &rewritten.map);
            answer.insert("code".into(), rewritten.text.into());
            answer.insert("map".into(), map);
        }
    }
    Value::Object(answer)
}

/// The helpers the rewrite calls, each once.
fn helpers(transformed: &Transformed) -> Vec<&'static str> {
    let mut names = Vec::new();
    for rewrite in &transformed.rewrites {
        let name = rewrite.site.operator.helper();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The byte range of `code` that `value`, `[start, end]` in UTF-16 code
/// units as JavaScript counts them, stands for.
fn utf16_range(code: &str, value: &Value) -> Option<Range<usize>> {
    let [start, end] = value.as_array()?.as_slice() else {
        return None;
    };
    // `None` for an offset inside a character or past the end.
    let byte = |wanted: u64| {
        let mut units = 0u64;
        for (index, ch) in code.char_indices() {
            if units >= wanted {
                return (units == wanted).then_some(index);
            }
            units += ch.len_utf16() as u64;
        }
        (units == wanted).then_some(code.len())
    };
    let (start, end) = (byte(start.as_u64()?)?, byte(end.as_u64()?)?);
    (start <= end).then_some(start..end)
}

/// `transformed`, the rewrite of the `block` of `code`, as the rewrite of
/// the whole of `code`, the rest of which it leaves as it is.
fn in_place(code: &str, block: &Range<usize>, transformed: Transformed) -> Transformed {
    let start = block.start as u32;
    Transformed {
        text: format!(
            "{}{}{}",
            &code[..block.start],
            transformed.text,
            &code[block.end..]
        ),
        map: transformed.map.shifted(0..0, 0..0, start),
        ..transformed
    }
}

/// A `'use tsover'` statement that a component's compiler put statements of
/// its own in front of, at the start of a function.
struct Displaced {
    /// Where the first of those statements starts.
    at: u32,
    /// The `'use tsover'` string of the statement. What ends the statement
    /// stays, so that the strings around it stay statements of their own.
    string: Range<u32>,
}

impl Displaced {
    /// The directive put back: `code` with it at `at`, and blanked where it
    /// was, which keeps every other offset after `at` as it was plus the
    /// length of the directive.
    fn restored(&self, code: &str) -> String {
        let (at, start, end) = (
            self.at as usize,
            self.string.start as usize,
            self.string.end as usize,
        );
        format!(
            "{}{DIRECTIVE}{}{}{}",
            &code[..at],
            &code[at..start],
            " ".repeat(end - start),
            &code[end..]
        )
    }

    /// `transformed`, the rewrite of [`Self::restored`], mapped to the code
    /// as it was given: the directive put back is text the rewrite inserted.
    fn unrestored(&self, transformed: Transformed) -> Transformed {
        let len = DIRECTIVE.len() as u32;
        let virtual_at = transformed.map.to_virtual(self.at);
        let map = transformed
            .map
            .shifted(self.at..self.at + len, virtual_at..virtual_at + len, 0)
            .with_insertion(self.at, virtual_at, len);
        Transformed { map, ..transformed }
    }
}

const DIRECTIVE: &str = "'use tsover';";

/// The displaced `'use tsover'` in `code`, if there is one.
fn displaced_directive(code: &str, file: &str) -> Option<Displaced> {
    let source_type = SourceType::from_path(file).ok()?;
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type).parse();
    let mut finder = DisplacedDirective::default();
    finder.visit_program(&parsed.program);
    finder.found
}

#[derive(Default)]
struct DisplacedDirective {
    found: Option<Displaced>,
}

impl<'a> Visit<'a> for DisplacedDirective {
    fn visit_function_body(&mut self, it: &FunctionBody<'a>) {
        let preamble = it
            .statements
            .iter()
            .take_while(|statement| is_compiler_preamble(statement))
            .count();
        // The prologue the block had, `'use strict'` in front, say: string
        // statements now.
        let directive = it.statements[preamble..]
            .iter()
            .take_while(|statement| string_statement(statement).is_some())
            .find(|statement| string_statement(statement) == Some("use tsover"))
            .filter(|_| preamble > 0 && it.directives.is_empty());
        if let (Some(Statement::ExpressionStatement(statement)), None) = (directive, &self.found) {
            self.found = Some(Displaced {
                at: it.statements[0].span().start,
                string: statement.expression.span().start..statement.expression.span().end,
            });
        }
        walk::walk_function_body(self, it);
    }
}

/// What Vue's compiler puts at the start of `setup()`: `__expose()`, and
/// `let __temp, __restore` where the code awaits.
fn is_compiler_preamble(statement: &Statement) -> bool {
    match statement {
        Statement::ExpressionStatement(statement) => matches!(
            &statement.expression,
            Expression::CallExpression(call)
                if call.arguments.is_empty()
                    && matches!(&call.callee, Expression::Identifier(callee) if callee.name == "__expose")
        ),
        Statement::VariableDeclaration(declaration) => {
            declaration.declarations.iter().all(|declarator| {
                declarator.init.is_none()
                    && matches!(
                        &declarator.id,
                        BindingPattern::BindingIdentifier(name)
                            if name.name == "__temp" || name.name == "__restore"
                    )
            })
        }
        _ => false,
    }
}

/// The text of a statement that is a string alone, as a directive is
/// once it is a statement rather than a directive.
fn string_statement<'a>(statement: &Statement<'a>) -> Option<&'a str> {
    match statement {
        Statement::ExpressionStatement(statement) => match &statement.expression {
            Expression::StringLiteral(literal) => literal.value.as_str(),
            _ => None,
        },
        _ => None,
    }
}

/// The languages a request's `lang` may name.
const LANGS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

/// Why a `'use tsover'` in `code` has no effect, if one has none. `code`
/// starts on line `first_line` of its file, counted from 0.
fn ineffective_scope(code: &str, file: &str, first_line: u32) -> Option<String> {
    if !code.contains("use tsover") {
        return None;
    }
    if code.starts_with("\u{feff}#!") {
        return Some(
            "the file starts with a byte order mark and then a hashbang, which tsover does not \
             parse, so its operators were not rewritten. Remove the byte order mark."
                .into(),
        );
    }
    let Ok(source_type) = SourceType::from_path(file) else {
        return Some(
            "the module is not TypeScript or JavaScript, so tsover does not rewrite it. A \
             framework's script blocks are rewritten as the modules its plugin makes of them \
             (`Widget.vue?vue&type=script&lang.ts`), which the default `include` takes in: \
             leave component files (`.vue`, `.svelte`, `.astro`) out of it."
                .into(),
        );
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type).parse();
    let mut stray = StrayDirective::default();
    stray.visit_program(&parsed.program);
    let offset = stray.offset?;
    let line = first_line + LineIndex::new(code).position(code, offset).line + 1;
    Some(format!(
        "`'use tsover'` on line {line} is not at the start of its file or function, so it is \
         not a directive and the operators it was meant for were not rewritten. (A Vue \
         component's compiler puts imports in front of `<script>`: put it at the start of \
         `<script setup>` or of a function instead.)"
    ))
}

/// The first `'use tsover'` statement that is not a directive. Directives
/// are not statements in the syntax tree, so every such statement is one.
#[derive(Default)]
struct StrayDirective {
    offset: Option<u32>,
}

impl<'a> Visit<'a> for StrayDirective {
    fn visit_expression_statement(&mut self, it: &ExpressionStatement<'a>) {
        if let Expression::StringLiteral(literal) = &it.expression {
            if literal.value.as_str() == Some("use tsover") && self.offset.is_none() {
                self.offset = Some(it.span.start);
            }
        }
        // The expression may hold functions: `xs.forEach((x) => { ... })`.
        walk::walk_expression_statement(self, it);
    }
}

/// Byte offsets at which lines start, splitting the way [`LineIndex`] does.
fn line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = vec![0];
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => starts.push(index + 1),
            b'\r' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                starts.push(index + 1);
            }
            _ => {}
        }
        index += 1;
    }
    starts
}

fn line_at<'a>(text: &'a str, starts: &[usize], line: usize) -> &'a str {
    let start = starts[line];
    let end = starts.get(line + 1).copied().unwrap_or(text.len());
    text[start..end].trim_end_matches(['\n', '\r'])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Space,
    Word,
    Punctuation,
}

fn class(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' || ch == '$' || !ch.is_ascii() {
        CharClass::Word
    } else {
        CharClass::Punctuation
    }
}

/// Byte offsets within `line` where a token starts, with their UTF-16
/// columns. Every punctuation character is a token of its own.
fn token_starts(line: &str) -> Vec<(usize, u32)> {
    let mut starts = Vec::new();
    let mut previous = CharClass::Space;
    let mut column = 0u32;
    for (index, ch) in line.char_indices() {
        let current = class(ch);
        if current != CharClass::Space && (current != previous || current == CharClass::Punctuation)
        {
            starts.push((index, column));
        }
        previous = current;
        column += ch.len_utf16() as u32;
    }
    starts
}

/// A version 3 source map from the rewritten text back to `original`, with a
/// mapping at every token. Each token is mapped through the span map, so a
/// rewrite that copies text spanning lines (the target of a compound
/// assignment) does not shift the lines after it. Linear in the length of
/// the text: tokens are visited in order, and so are the edits.
pub fn source_map(file: &str, original: &str, rewritten: &str, map: &SpanMap) -> Value {
    let rewritten_starts = line_starts(rewritten);
    let original_index = LineIndex::new(original);
    let mut positions = original_index.positions(original);
    let mut cursor = map.original_cursor();
    let mut lines: Vec<Vec<[i64; 4]>> = Vec::with_capacity(rewritten_starts.len());
    for (line, &line_start) in rewritten_starts.iter().enumerate() {
        let text = line_at(rewritten, &rewritten_starts, line);
        let segments = token_starts(text)
            .into_iter()
            .map(|(offset, column)| {
                let original_offset = cursor.next_original((line_start + offset) as u32);
                let position = positions.position(original_offset);
                [
                    i64::from(column),
                    0,
                    i64::from(position.line),
                    i64::from(position.character),
                ]
            })
            .collect();
        lines.push(segments);
    }
    json!({
        "version": 3,
        "file": file,
        "sources": [file],
        "sourcesContent": [original],
        "names": [],
        "mappings": encode_mappings(&lines),
    })
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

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

fn encode_mappings(lines: &[Vec<[i64; 4]>]) -> String {
    let mut out = String::new();
    let mut state = [0i64; 3];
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
            for field in 0..3 {
                encode_vlq(segment[field + 1] - state[field], &mut out);
                state[field] = segment[field + 1];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_vlq(text: &str) -> Vec<i64> {
        let mut values = Vec::new();
        let (mut value, mut shift) = (0i64, 0);
        for byte in text.bytes() {
            let digit = BASE64.iter().position(|&b| b == byte).unwrap() as i64;
            value += (digit & 31) << shift;
            if digit & 32 != 0 {
                shift += 5;
            } else {
                values.push(if value & 1 == 1 {
                    -(value >> 1)
                } else {
                    value >> 1
                });
                value = 0;
                shift = 0;
            }
        }
        values
    }

    /// Decodes into absolute `(generated column, source line, source column)`
    /// per generated line.
    fn decode(mappings: &str) -> Vec<Vec<(i64, i64, i64)>> {
        let mut state = [0i64; 3];
        mappings
            .split(';')
            .map(|line| {
                let mut column = 0;
                line.split(',')
                    .filter(|field| !field.is_empty())
                    .map(|field| {
                        let values = decode_vlq(field);
                        column += values[0];
                        for index in 0..3 {
                            state[index] += values[index + 1];
                        }
                        (column, state[1], state[2])
                    })
                    .collect()
            })
            .collect()
    }

    /// Where the generated `needle` (its `nth` occurrence on `line`) maps to.
    fn lookup(answer: &Value, line: usize, needle: &str, nth: usize) -> (i64, i64) {
        let code = answer["code"].as_str().unwrap();
        let text = code.lines().nth(line).unwrap();
        let byte = text.match_indices(needle).nth(nth).unwrap().0;
        let column = text[..byte].encode_utf16().count() as i64;
        let lines = decode(answer["map"]["mappings"].as_str().unwrap());
        let segment = lines[line]
            .iter()
            .rev()
            .find(|segment| segment.0 <= column)
            .unwrap();
        (segment.1, segment.2)
    }

    fn request(code: &str) -> Value {
        handle(&json!({ "id": 7, "file": "/src/a.ts", "code": code }))
    }

    #[test]
    fn rewrites_with_a_source_map() {
        let source = "'use tsover';\nconst c = a + b;\nconst d = 1;\n";
        let answer = request(source);
        assert_eq!(answer["id"], 7);
        assert_eq!(
            answer["code"],
            "'use tsover';\nconst c = __tsover_add(a , b);\nconst d = 1;\n"
        );
        let map = &answer["map"];
        assert_eq!(map["version"], 3);
        assert_eq!(map["sources"][0], "/src/a.ts");
        assert_eq!(map["sourcesContent"][0], source);
        // The call maps to the expression, the operands to themselves.
        assert_eq!(lookup(&answer, 1, "__tsover_add", 0), (1, 10));
        assert_eq!(lookup(&answer, 1, "a", 1), (1, 10));
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));
        assert_eq!(lookup(&answer, 1, ";", 0), (1, 15));
        // Untouched lines map column for column.
        assert_eq!(lookup(&answer, 2, "1", 0), (2, 10));
    }

    #[test]
    fn columns_count_utf16_after_rewrites() {
        let source = "'use tsover';\nconst s = '😀' + a + b; f(x);\n";
        let answer = request(source);
        let code = answer["code"].as_str().unwrap();
        assert!(code.contains("__tsover_add(__tsover_add('😀' , a) , b); f(x);"));
        // `f` after the rewrite: '😀' is two UTF-16 units.
        let original_column = "const s = '😀' + a + b; ".encode_utf16().count() as i64;
        assert_eq!(lookup(&answer, 1, "f", 0), (1, original_column));
        assert_eq!(lookup(&answer, 1, "b", 0), (1, original_column - 3));
    }

    #[test]
    fn compound_assignment_and_multiline_expressions() {
        let source = "'use tsover';\nv += w;\nconst x = a *\n  b;\n";
        let answer = request(source);
        assert_eq!(
            answer["code"],
            "'use tsover';\nv = __tsover_add(v , w);\nconst x = __tsover_mul(a ,\n  b);\n"
        );
        assert_eq!(lookup(&answer, 1, "w", 0), (1, 5));
        assert_eq!(lookup(&answer, 3, "b", 0), (3, 2));
    }

    #[test]
    fn nothing_to_do() {
        assert_eq!(request("const c = a + b;"), json!({ "id": 7 }));
        assert_eq!(
            request("function f() { 'use gpu'; return a + b; }"),
            json!({ "id": 7 })
        );
        let broken = request("'use tsover';\nconst = a + ;");
        assert!(broken["warning"].is_string());
        assert!(broken.get("code").is_none());
    }

    #[test]
    fn bad_requests() {
        let unknown = handle(&json!({ "id": 1, "file": "a.ts", "code": "", "mode": "typed" }));
        assert_eq!(unknown["error"], "unsupported mode `typed`");
        let missing = handle(&json!({ "id": 2 }));
        assert!(missing["error"].is_string());
    }

    #[test]
    fn lines_after_a_multiline_compound_target_keep_their_place() {
        // The target is written twice, so the rewritten text has two more
        // lines than the original.
        let source = "'use tsover';\nx[\n  i\n] += 1;\nrun();\nrun();\nrun();\n";
        let answer = request(source);
        let code = answer["code"].as_str().unwrap();
        assert_eq!(code.lines().count(), source.lines().count() + 2, "{code}");
        let runs: Vec<usize> = code
            .lines()
            .enumerate()
            .filter(|(_, line)| line.starts_with("run()"))
            .map(|(line, _)| line)
            .collect();
        for (nth, line) in runs.into_iter().enumerate() {
            assert_eq!(lookup(&answer, line, "run", 0), (4 + nth as i64, 0));
        }
    }

    #[test]
    fn a_large_file_is_mapped_in_linear_time() {
        let mut source = String::from("'use tsover';\n");
        for _ in 0..10_000 {
            source.push_str("x = a + b; y = 'é' + c;\n");
        }
        let started = std::time::Instant::now();
        let answer = request(&source);
        let elapsed = started.elapsed();
        let last = source.lines().count() - 1;
        assert_eq!(lookup(&answer, last, "c", 0), (last as i64, 21));
        // Quadratic mapping took seconds here; linear takes milliseconds.
        assert!(elapsed.as_secs_f64() < 2.0, "{elapsed:?}");
    }

    fn runtime_request(file: &str, code: &str) -> Value {
        handle(&json!({ "id": 1, "file": file, "code": code, "runtime": "tsover-runtime" }))
    }

    const IMPORT_ADD: &str = "import { __tsover_add } from \"tsover-runtime\";";

    #[test]
    fn a_rewritten_file_binds_the_helpers_it_calls() {
        let answer = runtime_request("/src/a.ts", "'use tsover';\nconst c = a + b;\n");
        assert_eq!(
            answer["code"],
            format!("'use tsover';{IMPORT_ADD}\nconst c = __tsover_add(a , b);\n")
        );
        // Positions on the line of the import are unaffected.
        assert_eq!(lookup(&answer, 0, "'", 0), (0, 0));
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));

        // After a hashbang and the file's pragmas, with only function scopes.
        let answer = runtime_request(
            "/bin/run.ts",
            "#!/usr/bin/env node\r\n// @ts-nocheck\r\nfunction f() { 'use tsover'; return a + b; }\r\n",
        );
        assert_eq!(
            answer["code"],
            format!("#!/usr/bin/env node\r\n// @ts-nocheck\r\n{IMPORT_ADD}function f() {{ 'use tsover'; return __tsover_add(a , b); }}\r\n")
        );
        assert_eq!(lookup(&answer, 2, "function", 0), (2, 0));

        // CommonJS requires them.
        let answer = runtime_request("/src/a.cts", "'use tsover';\nx = a * b;\n");
        assert_eq!(
            answer["code"],
            "'use tsover';const { __tsover_mul } = require(\"tsover-runtime\");\nx = __tsover_mul(a , b);\n"
        );

        // Nothing to rewrite, nothing to import.
        assert_eq!(runtime_request("/src/a.ts", "a + b;"), json!({ "id": 1 }));
    }

    #[test]
    fn the_binding_goes_before_a_rewrite_where_the_directive_ends() {
        let answer = runtime_request("x.ts", "'use tsover';x+y;");
        assert_eq!(
            answer["code"],
            format!("'use tsover';{IMPORT_ADD}__tsover_add(x,y);")
        );
        assert_eq!(lookup(&answer, 0, "x", 0), (0, 13));
    }

    #[test]
    fn the_bundler_says_how_it_loads_a_file_without_module_syntax() {
        let request = |kind: &str| {
            handle(&json!({
                "id": 1, "file": "/nowhere/a.ts", "code": "'use tsover'; x = a + b;",
                "runtime": "tsover-runtime", "moduleKind": kind,
            }))
        };
        assert!(request("esm")["code"]
            .as_str()
            .unwrap()
            .contains(IMPORT_ADD));
        assert!(request("commonjs")["code"]
            .as_str()
            .unwrap()
            .contains("const { __tsover_add } = require(\"tsover-runtime\");"));
        assert!(request("amd")["error"]
            .as_str()
            .unwrap()
            .contains("moduleKind"));
        // Type-only syntax says nothing, unless the bundler keeps it a module.
        let typed = |keeps: bool| {
            handle(&json!({
                "id": 1, "file": "/nowhere/a.ts", "runtime": "tsover-runtime", "moduleKind": "esm",
                "code": "'use tsover'; import type { T } from './t'; module.exports = a + b;",
                "typeOnlyEsm": keeps,
            }))["code"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(typed(false).contains("= require("));
        assert!(typed(true).contains(IMPORT_ADD));
    }

    #[test]
    fn keep_targets_keeps_a_compound_assignments_target() {
        let code = "'use tsover';\ndata.stats.count += 2;\n";
        let ask = |keep: bool| {
            handle(&json!({ "id": 1, "file": "/src/a.ts", "code": code, "keepTargets": keep }))
                ["code"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(ask(true).contains("data.stats.count = __tsover_add(data.stats.count , 2)"));
        assert!(ask(false).contains("__tsover_o"));
    }

    #[test]
    fn bind_as_decides_over_what_the_file_says() {
        let bind_as = |file: &str, code: &str, kind: &str| {
            let answer = handle(&json!({
                "id": 1, "file": file, "code": code, "runtime": "tsover-runtime", "bindAs": kind,
            }));
            answer["code"].as_str().unwrap_or_default().to_string()
        };
        let commonjs = "'use tsover';\nmodule.exports = a + b;\n";
        assert!(bind_as("/a.cts", commonjs, "esm").contains("import {"));
        assert!(bind_as(
            "/a.mts",
            "'use tsover'; export const c = a * b;",
            "commonjs"
        )
        .contains("= require("));
        assert!(handle(&json!({
            "id": 1, "file": "/a.ts", "code": commonjs, "runtime": "tsover-runtime", "bindAs": "amd",
        }))["error"]
            .as_str()
            .unwrap()
            .contains("bindAs"));
    }

    #[test]
    fn a_helper_name_the_file_declares_is_reported() {
        let answer = runtime_request(
            "/src/a.ts",
            "'use tsover';\nconst __tsover_add = (a, b) => a - b;\nx = a + b;\n",
        );
        assert!(answer.get("code").is_none());
        assert!(
            answer["error"].as_str().unwrap().contains("`__tsover_add`"),
            "{answer}"
        );
    }

    #[test]
    fn every_request_gets_an_answer() {
        // An unpaired surrogate is fine in JavaScript and in JSON, but cannot
        // be read into a Rust string.
        let surrogate = answer(r#"{"id":3,"file":"a.ts","code":"'use tsover'; a + '\ud800'"}"#);
        assert_eq!(surrogate["id"], 3);
        assert!(surrogate["error"].is_string(), "{surrogate}");
        assert_eq!(answer("not json")["id"], Value::Null);
        // A file the rewrite fails on, even by panicking, fails alone.
        let line = json!({ "id": 4, "file": "a.ts", "code": "'use tsover'; a\u{a0}+ b" });
        let failed = answer(&line.to_string());
        assert_eq!(failed["id"], 4);
        assert!(failed["code"].is_string() || failed["error"].is_string());
    }

    #[test]
    fn lang_says_what_a_script_block_is_written_in() {
        // `<script setup lang="ts">` of a Vue component, as plugin-vue loads
        // it, which bundlers call `Widget.vue?vue&type=script&setup=true&lang.ts`.
        let code = "import { ref } from 'vue';\nexport default { setup() {\n'use tsover';\nconst n: number = a + b;\n} };\n";
        let answer = handle(&json!({
            "id": 1, "file": "/src/Widget.vue", "code": code, "lang": "ts", "runtime": "tsover-runtime",
        }));
        assert_eq!(
            answer["code"],
            format!("{IMPORT_ADD}import {{ ref }} from 'vue';\nexport default {{ setup() {{\n'use tsover';\nconst n: number = __tsover_add(a , b);\n}} }};\n")
        );
        // The map is still the module's.
        assert_eq!(answer["map"]["sources"][0], "/src/Widget.vue");
        assert_eq!(lookup(&answer, 3, "b)", 0), (3, 22));
        assert!(answer.get("warning").is_none(), "{answer}");
        // Without `lang` it is not code at all.
        let untyped = handle(&json!({ "id": 1, "file": "/src/Widget.vue", "code": code }));
        assert!(untyped.get("code").is_none());
        assert!(
            untyped["warning"]
                .as_str()
                .unwrap()
                .contains("not TypeScript or JavaScript"),
            "{untyped}"
        );
        let unknown =
            handle(&json!({ "id": 1, "file": "/src/a.vue", "code": "", "lang": "coffee" }));
        assert!(
            unknown["error"].as_str().unwrap().contains("lang"),
            "{unknown}"
        );
    }

    #[test]
    fn javascript_is_rewritten_too() {
        let answer = runtime_request("/src/a.js", "'use tsover';\nexport const c = a + b;\n");
        assert_eq!(
            answer["code"],
            format!("'use tsover';{IMPORT_ADD}\nexport const c = __tsover_add(a , b);\n")
        );
        let answer = handle(&json!({
            "id": 1, "file": "/src/Widget.vue", "code": "'use tsover'; module.exports = a * b;",
            "lang": "cjs", "runtime": "tsover-runtime",
        }));
        assert!(answer["code"]
            .as_str()
            .unwrap()
            .contains("const { __tsover_mul } = require(\"tsover-runtime\");"));
    }

    #[test]
    fn a_scope_that_cannot_take_effect_is_reported() {
        // A byte order mark in front of a hashbang.
        let answer = request("\u{feff}#!/usr/bin/env node\n'use tsover';\nx = a + b;\n");
        assert!(answer.get("code").is_none());
        assert!(
            answer["warning"]
                .as_str()
                .unwrap()
                .contains("byte order mark"),
            "{answer}"
        );
        // A `'use tsover'` that is not a directive, where it is the only one...
        let answer = request("import x from 'y';\n'use tsover';\nx = a + b;\n");
        assert!(answer.get("code").is_none());
        assert!(
            answer["warning"].as_str().unwrap().contains("on line 2"),
            "{answer}"
        );
        // ...and next to one that is.
        let answer = request(
            "import x from 'y';\n'use tsover';\nfunction f() { 'use tsover'; return a + b; }\n",
        );
        assert!(answer["code"].as_str().unwrap().contains("__tsover_add"));
        assert!(answer["warning"].is_string(), "{answer}");
        // In a function that is an argument.
        let answer =
            request("[7].forEach((n) => {\n  const k = 1;\n  'use tsover';\n  f(n + 2);\n});\n");
        assert!(
            answer["warning"].as_str().unwrap().contains("on line 3"),
            "{answer}"
        );
        // A string that only mentions it is fine.
        assert_eq!(
            request("const s = 'use tsover';\nx = a + b;\n"),
            json!({ "id": 7 })
        );
    }

    #[test]
    fn a_directive_the_component_compiler_displaced_is_one() {
        // What plugin-vue makes of `<script setup lang="ts">` that awaits.
        let code = "import { withAsyncContext as _w } from 'vue'\n\
                    export default {\n\
                    \x20 async setup(__props) {\n\
                    \n\
                    let __temp: any, __restore: any\n\
                    \n\
                    'use tsover';\n\
                    ;(([__temp,__restore] = _w(() => p)), await __temp, __restore());\n\
                    const total = x + y;\n\
                    }}\n";
        let block = |code: &str| {
            handle(&json!({
                "id": 7, "file": "/src/W.vue", "lang": "ts", "code": code,
                "runtime": "tsover-runtime",
            }))
        };
        let answer = block(code);
        assert!(answer.get("warning").is_none(), "{answer}");
        let rewritten = answer["code"].as_str().unwrap();
        assert!(rewritten.contains("__tsover_add(x , y)"), "{rewritten}");
        assert!(
            rewritten.contains("'use tsover';let __temp: any"),
            "{rewritten}"
        );
        assert_eq!(lookup(&answer, 8, "y", 0), (8, 18));
        assert_eq!(lookup(&answer, 8, "const", 0), (8, 0));
        // And with `__expose()` in front, as in a dev server.
        let code = "export default { setup(__props, { expose: __expose }) {\n\
                    __expose();\n\
                    'use tsover';\n\
                    const total = x + y;\n\
                    }}\n";
        assert!(block(code)["code"]
            .as_str()
            .unwrap()
            .contains("__tsover_add(x , y)"));
        // Behind another directive of the block's.
        let code = "export default { async setup(__props) {\n\
                    let __temp, __restore\n\
                    'use strict'\n\
                    'use tsover'\n\
                    ;(([__temp,__restore] = _w(() => p)), await __temp, __restore());\n\
                    const total = x + y;\n\
                    }}\n";
        let answer = block(code);
        assert!(answer.get("warning").is_none(), "{answer}");
        assert!(answer["code"]
            .as_str()
            .unwrap()
            .contains("__tsover_add(x , y)"));
        assert_eq!(lookup(&answer, 5, "y", 0), (5, 18));
        // `'use strict'` stays a statement of its own, not a callee.
        let lines: Vec<&str> = answer["code"].as_str().unwrap().lines().collect();
        assert_eq!(lines[2], "'use strict'");
        assert!(lines[4].starts_with(";(("), "{}", lines[4]);
        // Not after anything else, nor outside a component's block.
        let code = "function f() {\n  g();\n  'use tsover';\n  return x + y;\n}\n";
        assert!(block(code)["warning"].is_string());
        let code = "function f() {\n  __expose();\n  'use tsover';\n  return x + y;\n}\n";
        assert!(request(code)["warning"].is_string());
    }

    #[test]
    fn a_block_of_a_whole_component_is_rewritten_in_place() {
        let component = "<template><p>{{ a + b }} \u{1f600}</p></template>\n\
                         <script setup lang=\"ts\">\n\
                         'use tsover';\n\
                         const c = a + b;\n\
                         </script>\n";
        let utf16 = |text: &str| text.encode_utf16().count();
        let start = utf16(&component[..component.find("\n'use").unwrap()]);
        let end = utf16(&component[..component.find("</script>").unwrap()]);
        let block = |range: Value| {
            handle(&json!({
                "id": 7, "file": "/src/W.vue", "lang": "ts", "code": component,
                "runtime": "tsover-runtime", "block": range,
            }))
        };
        let answer = block(json!([start, end]));
        assert_eq!(
            answer["code"].as_str().unwrap(),
            "<template><p>{{ a + b }} \u{1f600}</p></template>\n\
             <script setup lang=\"ts\">\n\
             'use tsover';import { __tsover_add } from \"tsover-runtime\";\n\
             const c = __tsover_add(a , b);\n\
             </script>\n"
        );
        assert_eq!(lookup(&answer, 3, "b", 0), (3, 14));
        assert_eq!(lookup(&answer, 0, "b", 0), (0, 20));
        // What the module binds once the block is in it.
        assert_eq!(answer["helpers"], json!(["__tsover_add"]));
        // A helper an earlier script imports is not imported again.
        let answer = handle(&json!({
            "id": 7, "file": "/src/W.vue", "lang": "ts", "code": component,
            "runtime": "tsover-runtime", "block": [start, end], "bound": ["__tsover_add"],
        }));
        let code = answer["code"].as_str().unwrap();
        assert!(
            code.contains("__tsover_add(a , b)") && !code.contains("import"),
            "{code}"
        );
        assert_eq!(lookup(&answer, 4, "script", 0), (4, 2));
        // A warning gives the line in the component.
        let stray = component.replace("'use tsover';\nconst", "const k = 1;\n'use tsover';\nconst");
        let answer = handle(&json!({
            "id": 7, "file": "/src/W.vue", "lang": "ts", "code": stray,
            "block": [start, utf16(&stray[..stray.find("</script>").unwrap()])],
        }));
        assert!(
            answer["warning"].as_str().unwrap().contains("on line 4"),
            "{answer}"
        );
        // Offsets inside a character, or out of order, are refused.
        let emoji = utf16(&component[..component.find('\u{1f600}').unwrap()]);
        for range in [json!([emoji + 1, end]), json!([end, start]), json!([0])] {
            assert!(block(range)["error"].is_string());
        }
    }

    #[test]
    fn crlf_lines() {
        let source = "'use tsover';\r\nconst c = a + b;\r\nf();\r\n";
        let answer = request(source);
        assert_eq!(lookup(&answer, 1, "b", 0), (1, 14));
        assert_eq!(lookup(&answer, 2, "f", 0), (2, 0));
    }
}
