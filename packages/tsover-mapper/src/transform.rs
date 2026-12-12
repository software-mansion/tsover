use std::hash::{DefaultHasher, Hash, Hasher};

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{ArrowFunctionBody, AssignmentExpression, BinaryExpression, Directive},
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{Parser, Token, config::TokensParserConfig};
use oxc_span::{GetSpan, SourceType, Span};
use serde_json::{Value, json};

fn enabled(node: AstKind<'_>) -> bool {
    let directives: &[Directive] = match node {
        AstKind::Program(program) => &program.directives,
        AstKind::Function(function) => match &function.body {
            Some(body) => &body.directives,
            None => return false,
        },
        AstKind::ArrowFunctionExpression(arrow) => match &arrow.body {
            ArrowFunctionBody::FunctionBody(body) => &body.directives,
            _ => return false,
        },
        _ => return false,
    };
    directives
        .iter()
        .any(|d| matches!(d.expression.value.as_str(), "use tsover" | "use gpu"))
}

// The TypeScript host requests UTF-8, so Oxc byte offsets can be used directly.
// Tuples are [virtual start, virtual length, original start, original length, kind].
// Unmapped gaps are synthesized text, e.g. closing parentheses and the helper.
struct Writer<'a> {
    source: &'a str,
    tokens: &'a [Token],
    helper: String,
    depth: usize,
    cursor: usize,
    text: String,
    mappings: Vec<[usize; 5]>,
}

impl Writer<'_> {
    fn copy_to(&mut self, end: usize) {
        if end > self.cursor {
            let len = end - self.cursor;
            self.mappings
                .push([self.text.len(), len, self.cursor, len, 0]);
            self.text.push_str(&self.source[self.cursor..end]);
            self.cursor = end;
        }
    }

    fn call(&mut self, op: &str, token: Span) {
        // e.g. `return(a)+b` must not become an identifier starting with "return".
        if self.text.ends_with(|ch: char| ch.is_ascii_alphabetic()) {
            self.text.push(' ');
        }
        let start = self.text.len();
        self.text.push_str(&self.helper);
        self.text.push_str("('");
        self.text.push_str(op);
        self.text.push_str("', ");
        // Anchor errors on the synthetic callee to the original operator (atom).
        self.mappings.push([
            start,
            self.text.len() - start,
            token.start as usize,
            token.size() as usize,
            1,
        ]);
    }

    fn operator(&self, right: Span) -> (Span, usize) {
        // Comments between the operands can themselves contain operator tokens.
        // AssignmentTarget strips parentheses, so work backwards from the RHS.
        let i = self.tokens.partition_point(|t| t.start() < right.start) - 1;
        (self.tokens[i].span(), self.tokens[i - 1].end() as usize)
    }
}

impl<'a> Visit<'a> for Writer<'_> {
    fn enter_node(&mut self, node: AstKind<'a>) {
        self.depth += usize::from(enabled(node));
    }

    fn leave_node(&mut self, node: AstKind<'a>) {
        self.depth -= usize::from(enabled(node));
    }

    fn visit_binary_expression(&mut self, node: &BinaryExpression<'a>) {
        if self.depth == 0 || !node.operator.is_arithmetic() {
            return walk::walk_binary_expression(self, node);
        }
        let (token, _) = self.operator(node.right.span());
        self.copy_to(node.span.start as usize);
        self.call(node.operator.as_str(), token);
        self.visit_expression(&node.left);
        self.copy_to(token.start as usize);
        self.text.push(',');
        self.cursor = token.end as usize;
        self.visit_expression(&node.right);
        self.copy_to(node.span.end as usize);
        self.text.push(')');
    }

    fn visit_assignment_expression(&mut self, node: &AssignmentExpression<'a>) {
        if self.depth == 0 || !node.operator.is_arithmetic() {
            return walk::walk_assignment_expression(self, node);
        }
        let (token, left_end) = self.operator(node.right.span());
        self.copy_to(node.span.start as usize);
        let start = self.text.len();
        self.visit_assignment_target(&node.left);
        self.copy_to(left_end);
        let end = self.text.len();
        self.copy_to(token.start as usize);
        self.text.push_str("= ");
        self.call(node.operator.as_str().trim_end_matches('='), token);
        // Keep only one editable occurrence of the target. This is checker input,
        // never runtime code: executing it could evaluate a computed key twice.
        self.text.extend_from_within(start..end);
        self.text.push(',');
        self.cursor = token.end as usize;
        self.visit_expression(&node.right);
        self.copy_to(node.span.end as usize);
        self.text.push(')');
    }
}

pub fn map(file: &str, source: &str) -> Value {
    // Skip parsing files that cannot have a directive. Allow escaped strings
    // through so the parser can check their cooked value.
    if !source.contains("use tsover") && !source.contains("use gpu") && !source.contains('\\') {
        return json!({"extension": ".ts", "text": source, "mappings": [[0, source.len(), 0, source.len(), 0]]});
    }

    // Avoid collisions even when multiple mapped inputs are global scripts.
    let mut hash = DefaultHasher::new();
    file.hash(&mut hash);
    let mut helper = format!("__tsover_{:x}", hash.finish());
    while source.contains(&helper) {
        helper.push('_');
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts())
        .with_config(TokensParserConfig)
        .parse();
    let mut writer = Writer {
        source,
        tokens: &parsed.tokens,
        helper,
        depth: 0,
        cursor: 0,
        text: String::with_capacity(source.len()),
        mappings: Vec::new(),
    };
    // Hand incomplete syntax back to TypeScript to get its native diagnostics.
    if parsed.diagnostics.is_empty() {
        writer.visit_program(&parsed.program);
    }
    let transformed = writer.cursor != 0;
    writer.copy_to(source.len());
    if transformed {
        // Share one operator model across files. A type query keeps scripts
        // as scripts and adds no runtime import.
        writer.text.push_str("\n;\ndeclare const ");
        writer.text.push_str(&writer.helper);
        writer
            .text
            .push_str(": typeof import('tsover-mapper').binary;\n");
    }
    json!({"extension": ".ts", "text": writer.text, "mappings": writer.mappings})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(source: &str) -> String {
        let mapped = map("test.custom", source);
        let text = mapped["text"].as_str().unwrap();
        let mut last = 0;
        for segment in mapped["mappings"].as_array().unwrap() {
            let [v, len, o, size, kind]: [usize; 5] =
                serde_json::from_value(segment.clone()).unwrap();
            assert!(last <= v);
            let original = &source[o..o + size];
            let virtual_text = &text[v..v + len];
            if kind == 0 {
                assert_eq!(original, virtual_text);
            } else {
                assert!(
                    virtual_text.contains(original.trim_end_matches('=')),
                    "{original} in {text}"
                );
            }
            last = v + len;
        }
        let body = text.split("\n;\n").next().unwrap();
        // Normalize the file-specific identifier in expectations.
        let Some((_, tail)) = body.split_once("__tsover_") else {
            return body.into();
        };
        let suffix = tail.split_once('(').unwrap().0;
        body.replace(&format!("__tsover_{suffix}"), "op")
    }

    #[test]
    fn unchanged() {
        for source in [
            "",
            "// 'use gpu'\nconst v = a + b;",
            "const s = 'use tsover'; a * b;",
            "function f() { foo(); 'use gpu'; return a + b; }",
            "{ 'use gpu'; a + b; }",
            "'use tsover'; x == y || ++x & -y; x >>= 2;",
            "'use gpu'; const x = a + ;",
        ] {
            assert_eq!(map("test", source)["text"], source);
        }
    }

    #[test]
    fn scoped() {
        assert_eq!(
            rewrite(r#""use\x20gpu"; a+b;"#),
            r#""use\x20gpu"; op('+', a,b);"#
        );
        let source = "a+b; function f(x=a+b){ 'use strict'; 'use gpu'; return () => a+b; } a+b;";
        assert_eq!(
            rewrite(source),
            "a+b; function f(x=op('+', a,b)){ 'use strict'; 'use gpu'; return () => op('+', a,b); } a+b;"
        );
        let source =
            "class C { f(){'use tsover'; return a*b;} } const g = () => {'use gpu'; return a/b;};";
        assert_eq!(
            rewrite(source),
            "class C { f(){'use tsover'; return op('*', a,b);} } const g = () => {'use gpu'; return op('/', a,b);};"
        );
    }

    #[test]
    fn nested_and_multibyte() {
        assert_eq!(
            rewrite("'use gpu'; /* 🦀 */ α/*+*/+β*γ**δ**ε-ζ;"),
            "'use gpu'; /* 🦀 */ op('-', op('+', α/*+*/,op('*', β,op('**', γ,op('**', δ,ε)))),ζ);"
        );
        assert_eq!(
            rewrite("'use tsover'; a / /* / */ (b % c);"),
            "'use tsover'; op('/', a , /* / */ (op('%', b , c)));"
        );
    }

    #[test]
    fn keyword_boundary() {
        assert_eq!(
            rewrite("'use gpu'; function f(){return(a)+b}"),
            "'use gpu'; function f(){return op('+', (a),b)}"
        );
    }

    #[test]
    fn assignments() {
        for op in ["+", "-", "/", "*", "**", "%"] {
            assert_eq!(
                rewrite(&format!("'use gpu'; a {op}= b;")),
                format!("'use gpu'; a = op('{op}', a, b);")
            );
        }
        assert_eq!(
            rewrite("'use gpu'; a[i+1] += b *= c;"),
            "'use gpu'; a[op('+', i,1)] = op('+', a[op('+', i,1)], b = op('*', b, c));"
        );
        assert_eq!(
            rewrite("'use gpu'; (a) += b;"),
            "'use gpu'; (a) = op('+', (a), b);"
        );
    }
}
