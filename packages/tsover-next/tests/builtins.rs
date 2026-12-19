//! Differential tests of the builtin operator path: inside a `'use tsover'`
//! scope, an operator expression that no overload applies to must behave
//! exactly as it does under the stock compiler without the directive. Same
//! result type, same diagnostics (code, message, range, count).
//!
//! The corpus is generated: every pair from a broad set of operand types, all
//! six operators, plain and compound, under `strict: true` and `false`. The
//! same text is checked twice, once with a file-level `'use tsover'` through
//! tsover and once without it through the stock compiler, and the
//! diagnostics and the emitted declarations are compared case by case.

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use common::{fixture, lines, scratch, tsc, Editor, BINARY};

/// An operand of the generated expressions.
struct Operand {
    id: &'static str,
    /// The operand is typed by a type parameter with this constraint
    /// (`""` for none).
    generic: Option<&'static str>,
    /// The operand is a parameter of this type.
    ty: Option<&'static str>,
    /// The operand expression; `$` stands for the parameter.
    expr: &'static str,
}

const fn param(id: &'static str, ty: &'static str) -> Operand {
    Operand {
        id,
        generic: None,
        ty: Some(ty),
        expr: "$",
    }
}

const fn generic(id: &'static str, constraint: &'static str) -> Operand {
    Operand {
        id,
        generic: Some(constraint),
        ty: None,
        expr: "$",
    }
}

const fn literal(id: &'static str, expr: &'static str) -> Operand {
    Operand {
        id,
        generic: None,
        ty: None,
        expr,
    }
}

const OPERANDS: &[Operand] = &[
    param("number", "number"),
    param("1", "1"),
    literal("expr:2", "2"),
    param("NumE", "NumE"),
    param("NumE.A", "NumE.A"),
    param("StrE", "StrE"),
    param("bigint", "bigint"),
    param("1n", "1n"),
    literal("expr:2n", "2n"),
    param("string", "string"),
    param("'s'", "'s'"),
    literal("expr:'t'", "'t'"),
    param("template", "`a${number}`"),
    param("boolean", "boolean"),
    param("true", "true"),
    literal("expr:false", "false"),
    param("symbol", "symbol"),
    param("unique symbol", "typeof uniq"),
    param("null", "null"),
    literal("expr:null", "null"),
    param("undefined", "undefined"),
    literal("expr:undefined", "undefined"),
    param("void", "void"),
    literal("expr:void 0", "(void 0)"),
    Operand {
        id: "optional",
        generic: None,
        ty: Some("{ p?: number }"),
        expr: "$.p",
    },
    param("number | undefined", "number | undefined"),
    param("number | null", "number | null"),
    param("any", "any"),
    param("unknown", "unknown"),
    param("never", "never"),
    param("object", "{ x: number }"),
    param("class", "Plain"),
    param("function", "() => void"),
    param("array", "number[]"),
    param("branded", "number & { __brand: 'b' }"),
    param("number | string", "number | string"),
    param("number | bigint", "number | bigint"),
    param("string | boolean", "string | boolean"),
    param("number | Plain", "number | Plain"),
    param("1 | 2", "1 | 2"),
    Operand {
        id: "call",
        generic: None,
        ty: Some("() => number"),
        expr: "$()",
    },
    generic("T", ""),
    generic("T extends number", "number"),
    generic("T extends string", "string"),
    generic("T extends bigint", "bigint"),
    generic("T extends number | bigint", "number | bigint"),
    generic("T extends number | undefined", "number | undefined"),
    generic("T extends Plain", "Plain"),
    generic("T extends 1 | 2", "1 | 2"),
    literal("this", "this"),
];

const PRELUDE: &str = "\
declare const uniq: unique symbol;
export enum NumE { A, B }
export enum StrE { A = 'a', B = 'b' }
export class Plain { x = 1; }
";

const OPERATORS: [&str; 6] = ["+", "-", "*", "/", "**", "%"];

struct Case {
    description: String,
    /// The generated code, on a single line.
    line: String,
    left: &'static str,
    /// `None` for two reads of the very same operand.
    right: Option<&'static str>,
    compound: bool,
}

impl Case {
    fn involves(&self, ids: &[&str]) -> bool {
        ids.contains(&self.left) || self.right.is_some_and(|right| ids.contains(&right))
    }
}

fn side(operand: &Operand, name: &str, type_parameter: &str) -> (Vec<String>, Vec<String>, String) {
    let mut type_parameters = Vec::new();
    let mut parameters = Vec::new();
    if let Some(constraint) = operand.generic {
        type_parameters.push(if constraint.is_empty() {
            type_parameter.to_string()
        } else {
            format!("{type_parameter} extends {constraint}")
        });
        parameters.push(format!("{name}: {type_parameter}"));
    } else if let Some(ty) = operand.ty {
        parameters.push(format!("{name}: {ty}"));
    }
    (type_parameters, parameters, operand.expr.replace('$', name))
}

fn is_assignable(operand: &Operand) -> bool {
    operand.expr == "$" || operand.expr == "$.p"
}

fn case(
    index: usize,
    left: &Operand,
    right: Option<&Operand>,
    operator: &str,
    compound: bool,
) -> Case {
    let (mut type_parameters, mut parameters, left_text) = side(left, "a", "L");
    let right_text = match right {
        Some(right) => {
            let (tps, ps, text) = side(right, "b", "R");
            type_parameters.extend(tps);
            parameters.extend(ps);
            text
        }
        // Two reads of the very same operand.
        None => left_text.clone(),
    };
    let expression = if compound {
        format!("{left_text} {operator}= {right_text}")
    } else {
        format!("{left_text} {operator} {right_text}")
    };
    let this = left.expr == "this" || right.is_some_and(|right| right.expr == "this");
    let type_parameters = if type_parameters.is_empty() {
        String::new()
    } else {
        format!("<{}>", type_parameters.join(", "))
    };
    let parameters = parameters.join(", ");
    let line = if this {
        format!("export class E{index} {{ m{type_parameters}({parameters}) {{ return {expression}; }} }}")
    } else {
        format!(
            "export function e{index}{type_parameters}({parameters}) {{ return {expression}; }}"
        )
    };
    let description = format!(
        "({}) {}{} ({})",
        left.id,
        operator,
        if compound { "=" } else { "" },
        right.map_or("same reference", |right| right.id)
    );
    Case {
        description,
        line,
        left: left.id,
        right: right.map(|right| right.id),
        compound,
    }
}

fn corpus() -> Vec<Case> {
    let mut cases = Vec::new();
    for left in OPERANDS {
        for operator in OPERATORS {
            for compound in [false, true] {
                if compound && !is_assignable(left) {
                    continue;
                }
                for right in OPERANDS {
                    cases.push(case(cases.len(), left, Some(right), operator, compound));
                }
                if left.expr.contains('$') || left.expr == "this" {
                    cases.push(case(cases.len(), left, None, operator, compound));
                }
            }
        }
    }
    cases
}

/// The stock compiler, with its own unmodified libs.
fn stock_compiler() -> PathBuf {
    if let Some(path) = std::env::var_os("TSOVER_TSC") {
        return PathBuf::from(path);
    }
    let package = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("node_modules")
        .join("typescript-native");
    let package = fs::canonicalize(package).expect("typescript-native is installed");
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let exe = if cfg!(windows) { "tsc.exe" } else { "tsc" };
    package
        .parent()
        .unwrap()
        .join("@typescript")
        .join(format!("typescript-{platform}-{arch}"))
        .join("lib")
        .join(exe)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Reported {
    column: u32,
    width: u32,
    category: String,
    code: u32,
    message: String,
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses `--pretty` output into diagnostics per line of `corpus.ts`.
fn parse_pretty(output: &str) -> BTreeMap<u32, Vec<Reported>> {
    let text = strip_ansi(output);
    let lines: Vec<&str> = text.lines().collect();
    let mut result: BTreeMap<u32, Vec<Reported>> = BTreeMap::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        let Some(rest) = line.strip_prefix("corpus.ts:") else {
            continue;
        };
        let mut parts = rest.splitn(3, ':');
        let line_number: u32 = parts.next().unwrap().parse().unwrap();
        let rest = parts.next().unwrap().to_string() + ":" + parts.next().unwrap();
        let (column, rest) = rest.split_once(" - ").unwrap();
        let column: u32 = column.parse().unwrap();
        let (category, rest) = rest.split_once(" TS").unwrap();
        let (code, message) = rest.split_once(": ").unwrap();
        let mut message = message.to_string();
        // The chain, up to the blank line before the code frame.
        while index < lines.len() && !lines[index].is_empty() {
            message.push('\n');
            message.push_str(lines[index]);
            index += 1;
        }
        // Blank, the source line, then the squiggle.
        let squiggle = lines.get(index + 2).copied().unwrap_or_default();
        let width = squiggle.matches('~').count() as u32;
        result.entry(line_number).or_default().push(Reported {
            column,
            width,
            category: category.to_string(),
            code: code.parse().unwrap(),
            message,
        });
    }
    for reported in result.values_mut() {
        reported.sort();
    }
    result
}

/// Declarations per generated item (`e12` / `E12`).
fn parse_declarations(text: &str) -> BTreeMap<String, String> {
    let mut items: BTreeMap<String, String> = BTreeMap::new();
    let mut current = String::new();
    for line in text.lines() {
        for prefix in ["export declare function ", "export declare class "] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                current = rest[..end].to_string();
            }
        }
        let entry = items.entry(current.clone()).or_default();
        entry.push_str(line.trim());
        entry.push('\n');
    }
    items
}

struct Run {
    diagnostics: BTreeMap<u32, Vec<Reported>>,
    declarations: BTreeMap<String, String>,
}

fn check(directory: &Path, compiler: &Path, args: &[&str]) -> Run {
    let out = directory.join("out");
    let _ = fs::remove_dir_all(&out);
    let output = Command::new(compiler)
        .args(args)
        .args(["-p", ".", "--pretty", "true"])
        .current_dir(directory)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let declarations = fs::read_to_string(out.join("corpus.d.ts")).unwrap_or_else(|_| {
        panic!(
            "no declarations from {}: {stdout}{}",
            compiler.display(),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    Run {
        diagnostics: parse_pretty(&stdout),
        declarations: parse_declarations(&declarations),
    }
}

fn write_project(directory: &Path, strict: bool, first_line: &str, cases: &[Case]) {
    fs::create_dir_all(directory).unwrap();
    fs::write(
        directory.join("tsconfig.json"),
        format!(
            r#"{{
  "compilerOptions": {{
    "target": "ES2022",
    "module": "esnext",
    "moduleResolution": "bundler",
    "lib": ["ES2022"],
    "strict": {strict},
    "skipLibCheck": true,
    "types": [],
    "declaration": true,
    "emitDeclarationOnly": true,
    "outDir": "out"
  }},
  "files": ["corpus.ts"]
}}
"#
        ),
    )
    .unwrap();
    let mut source = String::new();
    source.push_str(first_line);
    source.push('\n');
    source.push_str(PRELUDE);
    for case in cases {
        source.push_str(&case.line);
        source.push('\n');
    }
    fs::write(directory.join("corpus.ts"), source).unwrap();
}

struct Mismatch {
    description: String,
    detail: String,
    /// Why the case cannot match, when that is known. See `known_difference`.
    known: Option<&'static str>,
}

/// Differences the middleware cannot remove, each for a reason that is
/// outside what the types in `globals.d.ts` and the diagnostics rewriting can
/// see. `None` for anything else, which fails the test.
fn known_difference(
    case: &Case,
    stock: &[Reported],
    tsover: &[Reported],
    stock_type: &str,
    tsover_type: &str,
) -> Option<&'static str> {
    // The transform marks operands with `satisfies unknown`, which makes the
    // checker read a type parameter with a union constraint as that
    // constraint (`getNarrowableTypeForReference`). The stock checker sees
    // the type parameter itself: it prints its name, and `maybeTypeOfKind`
    // does not look at its constraint.
    if case.involves(&[
        "T extends number | bigint",
        "T extends number | undefined",
        "T extends 1 | 2",
    ]) {
        return Some("union-constrained type parameter");
    }
    // In a scope the patched checker applies the builtin operator to each
    // pair of members of a union operand, and accepts what the stock checker
    // rejects of the union as a whole where it accepts every pair. Only a
    // compound assignment's value may then not fit its target.
    let cannot_apply = |reported: &[Reported]| reported.iter().any(|r| r.code == 2365);
    if case.involves(&["number | string", "number | bigint"])
        && cannot_apply(stock)
        && tsover.iter().all(|r| r.code == 2322)
        && (case.compound || tsover.is_empty())
    {
        return Some("union accepted pair by pair");
    }
    let same_after = |normalize: &dyn Fn(&str) -> String| {
        let normalized = |reported: &[Reported]| -> Vec<Reported> {
            reported
                .iter()
                .map(|r| Reported {
                    message: normalize(&r.message),
                    ..r.clone()
                })
                .collect()
        };
        normalized(stock) == normalized(tsover) && normalize(stock_type) == normalize(tsover_type)
    };
    // The middleware reports that a compound assignment's value does not fit
    // its target, but not the elaboration the checker adds to the message.
    let first_line = |text: &str| text.lines().next().unwrap_or_default().to_string();
    if case.compound && same_after(&first_line) {
        return Some("compound assignment error without elaboration");
    }
    // The base type of an enum member's literal type is its enum. Only the
    // checker knows which enum that is.
    if case.involves(&["NumE.A"]) && same_after(&|text| text.replace("NumE.A", "NumE")) {
        return Some("enum member printed as such");
    }
    // When both operand types print the same, the checker prints them fully
    // qualified (`import("...").Plain`, `typeof uniq`), with the file path.
    let qualified = |text: &str| {
        let mut text = text.replace("typeof uniq", "unique symbol");
        while let Some(start) = text.find("import(\"") {
            let Some(end) = text[start..].find("\").") else {
                break;
            };
            text.replace_range(start..start + end + 3, "");
        }
        text
    };
    if same_after(&qualified) {
        return Some("identically printed operand types");
    }
    None
}

fn compare(strict: bool, cases: &[Case]) -> (Vec<Mismatch>, String) {
    let root = scratch(if strict {
        "builtins-strict"
    } else {
        "builtins-loose"
    });
    let stock_dir = root.join("stock");
    let tsover_dir = root.join("tsover");
    // Same length, so that every column lines up.
    write_project(&stock_dir, strict, "'use stock!';", cases);
    write_project(&tsover_dir, strict, "'use tsover';", cases);

    let started = Instant::now();
    let stock = check(&stock_dir, &stock_compiler(), &[]);
    let stock_time = started.elapsed();
    let started = Instant::now();
    let tsover = check(&tsover_dir, Path::new(BINARY), &["tsc"]);
    let tsover_time = started.elapsed();
    let timing = format!(
        "strict: {strict}: {} cases, stock {stock_time:.2?}, tsover {tsover_time:.2?}",
        cases.len()
    );

    let first_case_line = 2 + PRELUDE.lines().count() as u32;
    let mut mismatches = Vec::new();
    let empty = Vec::new();
    // Nothing outside the cases themselves may differ.
    for line in 1..first_case_line {
        let expected = stock.diagnostics.get(&line).unwrap_or(&empty);
        let actual = tsover.diagnostics.get(&line).unwrap_or(&empty);
        if expected != actual {
            mismatches.push(Mismatch {
                description: format!("prelude line {line}"),
                detail: format!("stock: {expected:?}\ntsover: {actual:?}"),
                known: None,
            });
        }
    }
    let lines: Vec<u32> = stock
        .diagnostics
        .keys()
        .chain(tsover.diagnostics.keys())
        .copied()
        .filter(|line| *line >= first_case_line + cases.len() as u32)
        .collect();
    for line in lines {
        mismatches.push(Mismatch {
            description: format!("line {line} past the cases"),
            detail: String::new(),
            known: None,
        });
    }

    for (index, case) in cases.iter().enumerate() {
        let line = first_case_line + index as u32;
        let expected = stock.diagnostics.get(&line).unwrap_or(&empty);
        let actual = tsover.diagnostics.get(&line).unwrap_or(&empty);
        let names = [format!("e{index}"), format!("E{index}")];
        let declared = |run: &Run| {
            names
                .iter()
                .find_map(|name| run.declarations.get(name))
                .cloned()
                .unwrap_or_default()
        };
        let (expected_type, actual_type) = (declared(&stock), declared(&tsover));
        if expected != actual || expected_type != actual_type {
            let known = known_difference(case, expected, actual, &expected_type, &actual_type);
            let mut detail = String::new();
            if let Some(known) = known {
                writeln!(detail, "  known: {known}").unwrap();
            }
            writeln!(detail, "  {}", case.line).unwrap();
            if expected_type != actual_type {
                writeln!(
                    detail,
                    "  stock declares:  {}",
                    expected_type.trim().replace('\n', " ")
                )
                .unwrap();
                writeln!(
                    detail,
                    "  tsover declares: {}",
                    actual_type.trim().replace('\n', " ")
                )
                .unwrap();
            }
            if expected != actual {
                for (label, reported) in [("stock", expected), ("tsover", actual)] {
                    writeln!(detail, "  {label}:").unwrap();
                    for diagnostic in reported {
                        writeln!(
                            detail,
                            "    {}+{} {} TS{}: {}",
                            diagnostic.column,
                            diagnostic.width,
                            diagnostic.category,
                            diagnostic.code,
                            diagnostic.message.replace('\n', "\n      ")
                        )
                        .unwrap();
                    }
                }
            }
            mismatches.push(Mismatch {
                description: format!("strict: {strict}: {}", case.description),
                detail,
                known,
            });
        }
    }
    (mismatches, timing)
}

#[test]
fn builtin_operators_match_the_stock_compiler() {
    let cases = corpus();
    let mut report = String::new();
    let mut unexplained = String::new();
    let mut unexplained_count = 0;
    let mut known: BTreeMap<&str, usize> = BTreeMap::new();
    for strict in [true, false] {
        let (mismatches, timing) = compare(strict, &cases);
        println!("{timing}, {} mismatches", mismatches.len());
        for mismatch in &mismatches {
            let text = format!("{}\n{}", mismatch.description, mismatch.detail);
            match mismatch.known {
                Some(reason) => *known.entry(reason).or_default() += 1,
                None => {
                    unexplained_count += 1;
                    unexplained.push_str(&text);
                    unexplained.push('\n');
                }
            }
            writeln!(report, "{text}").unwrap();
        }
    }
    for (reason, count) in &known {
        println!("known difference: {reason}: {count}");
    }
    let report_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("e2e")
        .join("builtins-report.txt");
    fs::write(&report_path, &report).unwrap();
    assert!(
        unexplained_count == 0,
        "{unexplained_count} of {} cases differ from the stock compiler for no known reason, see {}:\n{}",
        cases.len() * 2,
        report_path.display(),
        unexplained.chars().take(6000).collect::<String>()
    );
}

#[test]
fn generic_signatures_apply_like_the_fork() {
    // What the patched checker reports, but for operand types that print
    // the same, which it qualifies with their file (see `known_difference`).
    let output = tsc("generic-signatures", &[]);
    let left = "The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.";
    let right = "The right-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.";
    let operands = |left: &str, right: &str| {
        format!("error TS2365: Operator '+' cannot be applied to types '{left}' and '{right}'.")
    };
    assert_eq!(
        lines(&output),
        [
            // `<T extends V2 | V3>(lhs: T, rhs: T): T` takes no `V2` and `V3`.
            format!("errors.ts(6,10): {}", operands("V2", "V3")),
            // No overload takes a string: the builtin `-`.
            format!("errors.ts(11,10): error TS2362: {left}"),
            format!("errors.ts(11,14): error TS2363: {right}"),
            // Generic signatures take no operands of a concrete type.
            format!("resolve.ts(11,11): {}", operands("V2", "V2")),
            format!("resolve.ts(11,18): {}", operands("V3", "V3")),
            format!("resolve.ts(16,11): error TS2362: {left}"),
            format!("resolve.ts(16,18): error TS2362: {left}"),
            format!("resolve.ts(25,11): error TS2362: {left}"),
            format!("resolve.ts(25,15): error TS2363: {right}"),
            format!("resolve.ts(25,18): error TS2362: {left}"),
            format!("resolve.ts(25,22): error TS2363: {right}"),
            // Each pair of members of a union, the same member twice too.
            format!("resolve.ts(31,10): {}", operands("V2", "V2")),
            format!("resolve.ts(31,10): {}", operands("V2", "V3")),
            format!("resolve.ts(31,10): {}", operands("V3", "V2")),
            format!("resolve.ts(31,10): {}", operands("V3", "V3")),
            format!("resolve.ts(36,10): {}", operands("T", "T")),
        ]
    );
}

#[test]
fn disabled_overloading_warns_about_generic_operands() {
    let output = tsc("disabled-generic", &[]);
    assert_eq!(
        lines(&output),
        [
            "generic.ts(7,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            "generic.ts(7,12): warning TS95199: Operator overloading for '*' is disabled because \"tsover-runtime/disable\" has been imported in the program.",
            "generic.ts(11,10): error TS2365: Operator '+' cannot be applied to types 'T' and 'T'.",
            "generic.ts(11,12): warning TS95199: Operator overloading for '+' is disabled because \"tsover-runtime/disable\" has been imported in the program.",
        ]
    );
}

#[test]
fn hovers_tell_how_an_operator_was_resolved() {
    let workspace = fixture("generic-signatures");
    let resolve = workspace.join("resolve.ts");
    let errors = workspace.join("errors.ts");
    let mut editor = Editor::start(&workspace);
    let resolve_text = editor.open(&resolve);
    let errors_text = editor.open(&errors);
    let mut hover = |path: &Path, text: &str, needle: &str, offset: usize| {
        let at = text.find(needle).unwrap_or_else(|| panic!("{needle}")) + offset;
        let line = text[..at].matches('\n').count() as u32;
        let character = (at - text[..at].rfind('\n').map_or(0, |newline| newline + 1)) as u32;
        editor.hover(path, line, character)
    };

    let overload = hover(&resolve, &resolve_text, "a * 2", 2);
    assert!(
        overload.contains("(operator) *<V2, number>: V2"),
        "{overload}"
    );
    assert!(overload.contains("Resolved by tsover."), "{overload}");

    let generic = hover(&resolve, &resolve_text, "a + b", 2);
    assert!(generic.contains("(operator) +<V2, V2>: any"), "{generic}");
    assert!(
        generic.contains("Operator '+' cannot be applied to types 'V2' and 'V2'."),
        "{generic}"
    );

    let builtin = hover(&resolve, &resolve_text, "(n * 2)", 3);
    assert!(
        builtin.contains("(operator) *<number, number>: number"),
        "{builtin}"
    );
    assert!(builtin.contains("The builtin '*' operator."), "{builtin}");

    let mismatch = hover(&errors, &errors_text, "a + c", 2);
    assert!(mismatch.contains("(operator) +<V2, V3>: any"), "{mismatch}");
    assert!(
        mismatch.contains("Operator '+' cannot be applied to types 'V2' and 'V3'."),
        "{mismatch}"
    );

    let not_arithmetic = hover(&errors, &errors_text, "a - 'one'", 2);
    assert!(
        not_arithmetic.contains("Operator '-' cannot be applied to types 'V2' and 'string'."),
        "{not_arithmetic}"
    );
}
