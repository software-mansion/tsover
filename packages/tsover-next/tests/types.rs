//! End-to-end tests of the type-level side: operands typed by type
//! parameters, operator methods with many overloads, and what errors say
//! about union operands. Like `e2e.rs`, they run the built binary against the
//! real TypeScript 7 compiler.

mod common;

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use common::{fixture, lines, scratch, tsc, Editor, BINARY};

#[test]
fn generic_operands_resolve_through_their_constraint() {
    // `generics/*.ts` asserts exact types with `expectType`, including the
    // overload-count cases in `overloads.ts`.
    let output = tsc("generics", &[]);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0);
}

#[test]
fn declarations_name_the_resolved_type() {
    let out = scratch("generics-declarations");
    let output = tsc(
        "generics",
        &[
            "--noEmit",
            "false",
            "--emitDeclarationOnly",
            "--outDir",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0);

    let generics = fs::read_to_string(out.join("generics").join("generics.d.ts")).unwrap();
    for expected in [
        "export declare function scale<T extends Vec2f>(v: T): Vec2f;",
        "export declare function scaleFromTheLeft<T extends Vec2f>(v: T): Vec2f;",
        "export declare function double<T extends Vec2f>(v: T): Vec2f;",
        "export declare function sum<T extends Vec2f>(v: T, w: Vec2f): Vec2f;",
        "export declare function sumOfTwoParameters<T extends Vec2f, U extends Vec2f>(v: T, w: U): Vec2f;",
        "export declare function inferred<T extends Vec2f>(v: T): Vec2f;",
        "export declare function chainOfConstraints<T extends Vec2f, U extends T>(v: U, w: T): Vec2f;",
        "export declare function numericParameter<N extends number>(n: N, m: N): number;",
        "export declare function unionWithNumber<T extends Vec2f | number>(value: T): number | Vec2f;",
        "export declare const halves: <T extends Vec2f>(v: T) => Vec2f;",
    ] {
        assert!(generics.contains(expected), "{expected}\n{generics}");
    }

    let this = fs::read_to_string(out.join("generics").join("this.d.ts")).unwrap();
    for expected in [
        "doubled(): Vec4;",
        "plus(other: Vec4): Vec4;",
        "twice(): Vec2f;",
        "moved(by: Vec2f): Vec2f;",
    ] {
        assert!(this.contains(expected), "{expected}\n{this}");
    }

    let overloads = fs::read_to_string(out.join("generics").join("overloads.d.ts")).unwrap();
    assert!(
        overloads.contains(
            "export declare function throughAConstraint<M extends Many>(many: M, tag: Tag<23>): Out<23>;"
        ),
        "{overloads}"
    );

    for (name, text) in [
        ("generics", &generics),
        ("this", &this),
        ("overloads", &overloads),
    ] {
        assert!(!text.contains("__tsover"), "{name}.d.ts: {text}");
    }
}

#[test]
fn errors_name_the_operands_as_written() {
    let output = tsc("generic-errors", &[]);
    assert_eq!(
        lines(&output),
        [
            "errors.ts(6,10): error TS2365: Operator '+' cannot be applied to types 'T' and 'Vec3f'.",
            // No overload applies: the builtin operator, as the stock checker types it.
            "errors.ts(11,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            "errors.ts(11,14): error TS2363: The right-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            "errors.ts(16,10): error TS2365: Operator '+' cannot be applied to types 'Vec2f' and 'T'.",
            "errors.ts(21,10): error TS2365: Operator '+' cannot be applied to types 'T' and 'number'.",
            "errors.ts(33,12): error TS2365: Operator '+' cannot be applied to types 'this' and 'Vec2f'.",
            // Report the original operands once even when several pairs fail.
            "errors.ts(39,10): error TS2365: Cannot apply '+' to 'Vec2f | Vec3f' and 'Vec2f'.",
            "errors.ts(44,10): error TS2365: Cannot apply '+' to 'Vec2f | Vec3f' and 'Vec2f | Vec3f'.",
            "errors.ts(49,10): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            "errors.ts(54,3): error TS2365: Cannot apply '+=' to 'Vec2f | Vec3f' and 'Vec2f'.",
        ]
    );
    assert_eq!(output.code, 2);
}

/// The zero-based line and character of the `nth` occurrence of `needle` in
/// `text`, plus `offset` characters.
fn position_of(text: &str, needle: &str, nth: usize, offset: usize) -> (u32, u32) {
    let at = text
        .match_indices(needle)
        .nth(nth)
        .unwrap_or_else(|| panic!("{needle} #{nth} is not in the file"))
        .0
        + offset;
    let line = text[..at].matches('\n').count();
    let column = at - text[..at].rfind('\n').map_or(0, |newline| newline + 1);
    (line as u32, column as u32)
}

#[test]
fn hovers_show_the_resolved_type() {
    let workspace = fixture("generics");
    let generics = workspace.join("generics.ts");
    let this = workspace.join("this.ts");
    let mut editor = Editor::start(&workspace);
    let generics_text = editor.open(&generics);
    let this_text = editor.open(&this);

    let mut hover = |path: &Path, text: &str, needle: &str, nth: usize, offset: usize| {
        let (line, character) = position_of(text, needle, nth, offset);
        editor.hover(path, line, character)
    };

    // `return v * 2;` in `scale`.
    let operator = hover(&generics, &generics_text, "return v * 2;", 0, 9);
    assert!(
        operator.contains("(operator) *<T, number>: Vec2f"),
        "{operator}"
    );
    let operator = hover(&generics, &generics_text, "return 2 * v;", 0, 9);
    assert!(
        operator.contains("(operator) *<number, T>: Vec2f"),
        "{operator}"
    );
    let variable = hover(&generics, &generics_text, "const scaled", 0, 6);
    assert!(variable.contains("const scaled: Vec2f"), "{variable}");
    let function = hover(&generics, &generics_text, "function scale<", 0, 9);
    assert!(
        function.contains("function scale<T extends Vec2f>(v: T): Vec2f"),
        "{function}"
    );
    // Two operands of one type parameter with a union constraint.
    let operator = hover(&generics, &generics_text, "(vec * vec)", 0, 5);
    assert!(
        operator.contains("(operator) *<T, T>: Vec2f | Vec3f"),
        "{operator}"
    );

    let operator = hover(&this, &this_text, "return this * 2;", 0, 12);
    assert!(
        operator.contains("(operator) *<this, number>: Vec4"),
        "{operator}"
    );
    let method = hover(&this, &this_text, "doubled()", 0, 0);
    assert!(method.contains("doubled(): Vec4"), "{method}");
}

#[test]
fn the_editor_reports_generic_operand_errors() {
    let workspace = fixture("generic-errors");
    let path = workspace.join("errors.ts");
    let mut editor = Editor::start(&workspace);
    editor.open(&path);
    let diagnostics = editor.diagnostics(&path);
    let messages: Vec<&str> = diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic["message"].as_str())
        .collect();
    assert_eq!(messages.len(), 10, "{messages:?}");
    assert_eq!(
        messages[7],
        "Cannot apply '+' to 'Vec2f | Vec3f' and 'Vec2f | Vec3f'."
    );
    assert_eq!(
        diagnostics[7]["range"]["start"],
        serde_json::json!({"line":43, "character":9})
    );
    assert_eq!(
        messages[0],
        "Operator '+' cannot be applied to types 'T' and 'Vec3f'."
    );
    assert_eq!(diagnostics[0]["code"], 2365);
    assert_eq!(
        diagnostics[0]["range"],
        common::range((5, 9), (5, 14)),
        "{diagnostics:?}"
    );
}

/// Overloaded operator expressions over vectors, numbers, unions and type
/// parameters, `functions * 23` of them.
fn stress_source(functions: usize) -> String {
    let mut source =
        String::from("import { Vec2f, Vec3f } from '../../../tests/fixtures/shared/vec';\n\n");
    for index in 0..functions {
        writeln!(
            source,
            "export function f{index}<T extends Vec2f, U extends Vec2f | Vec3f>(
  a: Vec2f, b: Vec2f, u: Vec2f | Vec3f, n: number, g: T, h: Vec3f, k: U, m: Vec2f | number,
) {{
  'use tsover';
  const s1: Vec2f = a * (1 - n) + b * n;
  const s2: Vec2f = (a + b) * 0.5 + a;
  const s3: Vec2f | Vec3f = u * 2;
  const s4: Vec2f | Vec3f = k * k;
  const s5: number = n * n + {index} / n;
  const s6: Vec2f = g * 2 + a;
  const s7: Vec3f = h * n + h * 2;
  const s8: Vec2f | Vec3f = k * 3;
  const s9: Vec2f | number = m * 2;
  const s10: Vec2f = a % b ** 2;
  let acc = a;
  acc += b;
  acc *= n;
  return [s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, acc];
}}
"
        )
        .unwrap();
    }
    source
}

/// Type-checks a generated project with a few thousand overloaded operators
/// and reports how long it took. Run with `--nocapture` to see the time.
#[test]
fn a_few_thousand_operators_check_in_reasonable_time() {
    let directory = scratch("stress");
    fs::write(
        directory.join("tsconfig.json"),
        r#"{
  "extends": "../../../tests/fixtures/tsconfig.base.json",
  "include": ["*.ts", "../../../tests/fixtures/shared/*.ts"]
}
"#,
    )
    .unwrap();
    let functions = 250;
    fs::write(directory.join("stress.ts"), stress_source(functions)).unwrap();

    let started = Instant::now();
    let output = Command::new(BINARY)
        .args(["tsc", "-p", ".", "--pretty", "false"])
        .current_dir(&directory)
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "");
    assert_eq!(output.status.code(), Some(0));
    println!(
        "stress: {} operator expressions checked in {:.2?}",
        functions * 23,
        elapsed
    );
}
