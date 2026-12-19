//! Operator expressions the checker types in some particular way, each
//! checked against what the stock compiler says about it or, where an
//! operand has an overload, against what the patched checker (the fork) says.
//!
//! The fork's output is recorded here. Set `TSOVER_FORK_TSC` to the fork's
//! `lib/tsc.js` to check the recording against the fork itself.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{options_with, project, run, same_as_stock_for, scratch, tree, tsover, write_files};

/// A source file, checked with `'use tsover';` on top unless it says
/// otherwise.
struct Case {
    name: &'static str,
    source: &'static str,
}

fn files(cases: &[Case]) -> Vec<(String, String)> {
    cases
        .iter()
        .map(|case| {
            let text = if case.source.contains("'use tsover'") {
                format!("{}\n", case.source)
            } else {
                format!("'use tsover';\n{}\n", case.source)
            };
            (format!("{}.ts", case.name), text)
        })
        .collect()
}

/// Checks `cases` with tsover and with the stock compiler, and expects the
/// same diagnostics and declarations.
fn same_as_stock(project_name: &str, options: &str, cases: &[Case]) {
    let files = files(cases);
    let mut all: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    all.push(("tsconfig.json", options));
    let (stock, ours) = same_as_stock_for(project_name, &all, &["-p", ".", "--pretty", "false"]);
    let declarations = |directory: &Path| tree(&directory.join("out"));
    let (expected, actual) = (declarations(&stock), declarations(&ours));
    assert!(!expected.is_empty(), "no declarations");
    for (path, contents) in &expected {
        assert_eq!(
            String::from_utf8_lossy(&actual[path]),
            String::from_utf8_lossy(contents),
            "{path}"
        );
    }
}

fn declaring(extra: &str) -> String {
    options_with(&format!(
        r#", "declaration": true, "emitDeclarationOnly": true{extra}"#
    ))
}

#[test]
fn compound_assignments_type_like_the_stock_checker() {
    same_as_stock(
        "parity-compound",
        &declaring(""),
        &[
            // A compound assignment reads its target first, and leaves it
            // unassigned.
            Case {
                name: "unassigned",
                source: "export function f() { let x: number; x += 1; return x; }",
            },
            // The value is compared with the target as narrowed, and the
            // target takes the value's type afterwards.
            Case {
                name: "narrowed",
                source: "export function f(x: number | string) { x += ''; return x; }\n\
                         export function g() { let y: number | string = 1; y += ''; return y; }\n\
                         export function h(z: number | string) { if (typeof z === 'number') { z *= 2; } return z; }",
            },
            Case {
                name: "literal",
                source: "declare let obj: { p: 1 };\nobj.p = 2 + 3;\nobj.p += 1;\n\
                         let z: 1 | 2 = 1;\nz += 1;\nlet s = 'a';\nexport const r = (s += 1);\n\
                         declare let o: { p: string };\no.p -= 1;",
            },
            // Parenthesized and asserted targets are targets too.
            Case {
                name: "targets",
                source: "export function f(v: number, w: { p?: number }) { (v) += v; v! -= 1; (w.p)! *= 2; return v; }",
            },
            // Targets the value does not fit, printed like the checker.
            Case {
                name: "unfitting",
                source: "export function f(a: never, b: number) { a -= b; return a -= b; }\n\
                         export function g(a: { p?: number }, b: string) { a.p += b; }\n\
                         export function h(a: { p: number | null }, b: string) { a.p += b; }\n\
                         export function i(a: void, b: string) { a += b; }\n\
                         export function j(a: number & { brand: 'b' }, b: number) { a = a + b; }",
            },
            // A target whose operands the operator does not take.
            Case {
                name: "invalid",
                source: "export function f(a: string, b: symbol) { a -= 1; a += b; return a; }",
            },
            // Reads after the expression see the assigned type.
            Case {
                name: "after",
                source: "export function f(n: number | undefined) { let m = n ?? 0; m += 1; const k = m; return k; }",
            },
            // A literal type widens afterwards, whatever the value.
            Case {
                name: "widened",
                source: "export function f(x: 1 | 2) { x += 1; return x; }\n\
                         export function g(x: 1 | 2) { x += 1; const k: 1 | 2 = x; return k; }\n\
                         export function h(x: 1 | 2) { x = x + 1; return x; }",
            },
            // Only the whole value of an assignment makes it compound-like.
            Case {
                name: "conditional",
                source: "export function f(n: number) { let x: 1; x = n + 1 ? 2 : 3; return x; }",
            },
            // The value has the operator's type; the target keeps its own.
            Case {
                name: "value",
                source: "export function f(n: number | string) { const r = n += ''; return [n, r] as const; }\n\
                         export function g(n: number | string) { void (n += ''); return n; }",
            },
            // A setter takes the value, whatever the getter returns.
            Case {
                name: "setter",
                source: "export function f(o: { get v(): number; set v(x: string) }) { o.v += 1; }\n\
                         export function g(o: { get v(): number; set v(x: string) }) { o.v += 's'; }\n\
                         export function h(o: { get v(): number; set v(x: string) }) { o['v'] += 's'; }",
            },
            // A target that yields is checked without a copy of it.
            Case {
                name: "yielded",
                source: "export function* f(): Generator<number, void, { n: number }> { (yield 1).n += 's'; }\n\
                         export function* g(a: number[]): Generator<number, void, number> { a[yield 1] += 's'; }",
            },
            // A target that cannot be written takes no value.
            Case {
                name: "unwritable",
                source: "export function f() { const x = 1; x += 's'; }\n\
                         export function g(o: { readonly r: number }) { o.r -= 1; o.r += 's'; }",
            },
            // A key that writes is evaluated once: no copy replays the write.
            Case {
                name: "replayed",
                source: "export function f(x: string | number, a: number[]) { a[x = 1] + (x = 'a'); return x.toFixed(); }\n\
                         export function g(x: string | number, a: number[]) { a[x = 1] + (x = 'a'); return x; }\n\
                         export function h(x: string | number, a: number[]) { a[x = 1] += (x = 'a', 1); return x; }",
            },
            // A parameter named `undefined` is no literal.
            Case {
                name: "shadowed",
                source: "export function f(undefined: any) { return undefined + 1; }",
            },
            // An optional chain names its operand.
            Case {
                name: "chained",
                source: "export function f(x?: { v: number }) { return x?.v + 1; }",
            },
        ],
    );
}

#[test]
fn plain_assignments_of_operators_type_like_the_stock_checker() {
    // `x = a + b` widens a literal target to its base type, compares the
    // value with that, and neither reads nor counts as a read of `x`.
    same_as_stock(
        "parity-compound-like",
        &declaring(r#", "noUnusedLocals": true"#),
        &[
            Case {
                name: "used",
                source: "export function f(x: 1 | 2) { const r = x = x + 1; return [x, r] as const; }\n\
                         export function g(x: 1 | 2) { const r = x = x + 1; const k: 1 | 2 = x; return [k, r]; }\n\
                         export function h(x: 'a' | 'b', y: 1n | 2n) { return [(x = x + 'c'), x, (y = y * 2n), y] as const; }\n\
                         export function i(x: 1 | 2) { return ((x = x - 1)); }\n\
                         export function j(x: number | string) { const r = (x = x + '!'); return [x, r] as const; }",
            },
            Case {
                name: "unused",
                source: "export function f(n: number) { let x: number; x = n + 1; }\n\
                         export function g(n: number) { let x: 1 | 2 = 1; x = n + 1; x; }\n\
                         export function h(n: number) { let x: 1; for (x = n + 1; ; ) break; }\n\
                         export function i(x: number | string) { x = x + '!'; return x; }\n\
                         export function j(x: number | bigint, y: number) { x = y * 2; return x; }\n\
                         export function k(x: 1 | 'a', a: any) { x = a + a; return x; }\n\
                         export function l(x: 1 | 2 | string, y: number) { x = y * 2; return x; }",
            },
        ],
    );
}

#[test]
fn compound_targets_keep_their_reads_apart() {
    // An assertion on the target goes for the read in the expression only.
    same_as_stock(
        "parity-compound-reads",
        &declaring(r#", "exactOptionalPropertyTypes": true, "noUncheckedIndexedAccess": true"#),
        &[Case {
            name: "asserted",
            source: "export function f(o: { v?: number }) { o.v! += 1; return o.v.toFixed(); }\n\
                     export function g(a: number[]) { a[0]! += 1; return a[0].toFixed(); }",
        }],
    );
}

#[test]
fn bindings_the_rewrite_reads_through_may_be_shadowed() {
    // `__tsover` and `globalThis` of the user's own, both unused.
    same_as_stock(
        "parity-shadowed",
        &declaring(r#", "noUnusedLocals": true, "noUnusedParameters": true"#),
        &[Case {
            name: "both",
            source: "const __tsover = {};\nexport function f(globalThis: {}, n: number) { return n + 1; }",
        }],
    );
}

#[test]
fn constant_expressions_stay_constant() {
    same_as_stock(
        "parity-constants",
        &declaring(""),
        &[
            Case {
                name: "const_enum",
                source: "const k = 1 + 2;\nexport const enum E { A = k, B = A * 2, C = 'a' + 'b' }",
            },
            Case {
                name: "enum",
                source: "const k = 2 ** 3;\nexport enum E { A = k - 1, B = E.A + 1, C = A % 3 }",
            },
            // Constants of constants, and members of another enum.
            Case {
                name: "named",
                source: "const base = 1, scale = base + 1;\nexport const enum Kind { One = scale }\n\
                         export enum A { First = 1 }\nexport enum B { First = A.First + 1, Second }\n\
                         export enum C { X = Math.random(), Y = C.X + 1, Z = base << 2 }",
            },
            Case {
                name: "literals",
                source: "export const x = 1 + 2 * 3;\nexport const y = `${1 + 1}` + 'a';",
            },
            // A constant of an enum member.
            Case {
                name: "via_constant",
                source: "enum E { A = 1 }\nconst a = E.A + 1;\nexport enum F { A = a, B }",
            },
        ],
    );
}

// A grammar error skips the semantic checks of the whole project: these get
// one of their own.
#[test]
fn syntax_errors_survive_the_rewrite() {
    same_as_stock(
        "parity-syntax",
        &declaring(""),
        &[Case {
            name: "exponent",
            source: "export function f(n: number) { return -n ** 2; }\nexport const x = -2 ** 2;",
        }],
    );
}

/// The checker reports commas and `??` from the syntax as written, where a
/// rewritten operator is free of side effects and never nullish.
#[test]
fn commas_and_nullish_operands_are_judged_as_written() {
    same_as_stock(
        "parity-syntactic",
        &declaring(""),
        &[
            Case {
                name: "side_effects",
                source: "export function f(n: number) { return (n + 1, 0); }\n\
                         export function g(n: number) { return n + 1 ?? 0; }\n\
                         export function h(n: number, m?: number) { return m ?? n + 1 ?? 0; }",
            },
            Case {
                name: "comma",
                source: "export function f(n: number) { return (n + 1, n + 2, 0); }\n\
                         export function g(n: number) { return (n + 1 && 1, 0); }\n\
                         export function h(n: number) { return ((n + 1)!, 0); }\n\
                         export function k(n: number, c: boolean) { return (c ? n + 1 : n, 0); }\n\
                         export function m(n: number) { return (n, n - 1) ?? 0; }\n\
                         export function p(n: number) { return (n - 1, n) ?? 0; }",
            },
            Case {
                name: "nullish",
                source: "export function a(n: number) { return n ?? (n - 1) ?? 0; }\n\
                         export function b(n: number) { return (n - 1) ?? n ?? 0; }\n\
                         export function c(n: number, m: number) { return n ?? (m || 1) ?? 0; }\n\
                         export function d(n: number, m: number) { return m ?? (n - 1); }\n\
                         export function e(n: number) { return (n ?? 1) ?? 0; }\n\
                         export function f(n: number, m: number) { return n ?? m ?? (n - 1) ?? 0; }\n\
                         export function g(n: number) { return ((n - 1) ?? 1) ?? 0; }\n\
                         export function h(n: number, m: number) { return (n ? n - 1 : m + 1) ?? 0; }\n\
                         export function k(n: number, c: boolean) { return (c ? n + 1 : 2) ?? 0; }\n\
                         export function l(n: number, c: boolean) { return (c ? n + 1 : n) ?? 0; }",
            },
        ],
    );
}

#[test]
fn directives_survive_the_rewrite() {
    same_as_stock(
        "parity-directives",
        &declaring(""),
        &[
            // A directive in front of an operand on a line of its own.
            Case {
                name: "expect_error",
                source: "export const x = 1 *\n  // @ts-expect-error\n  's';\n\
                         export function f(n: number) {\n  return n *\n    // @ts-expect-error\n    'm';\n}",
            },
            // Each side is reported on its own line, where a directive may
            // or may not cover it.
            Case {
                name: "sides",
                source: "export function f(n?: number) {\n  // @ts-expect-error\n  return n *\n  's';\n}\n\
                         export function g(n?: number) {\n  return n *\n  // @ts-ignore\n  's';\n}\n\
                         export function h(n: number) {\n  // @ts-expect-error\n  return n *\n  1;\n}\n\
                         export function k(n?: number) {\n  return n *\n  's'; // @ts-expect-error\n}\n\
                         export function m(n?: number) {\n  // @ts-expect-error\n  return n\n  * 2;\n}",
            },
            Case {
                name: "compound",
                source: "export function f() {\n  let x = 1;\n  x *=\n  // @ts-expect-error\n  's';\n  return x;\n}\n\
                         export function g(o: { v?: number }) {\n  // @ts-expect-error\n  o.v *=\n  's';\n}",
            },
            // No semicolons: the rewrite must not join statements.
            Case {
                name: "asi",
                source: "export function f(n: number) {\n  const x = 1\n  n + n\n  ;[n][0] -= 1\n  return x\n}",
            },
            // A default parameter is in the function's scope.
            Case {
                name: "parameters",
                source: "export function f(n: number, m = n * 2) { 'use tsover'; return m; }",
            },
            Case {
                name: "whitespace",
                source: "export function f(y: number) { return y\u{a0}+\u{a0}'a'; }",
            },
        ],
    );
}

#[test]
fn messages_name_what_the_user_wrote() {
    same_as_stock(
        "parity-messages",
        &declaring(""),
        &[
            // A type of the user's may be called `Report`.
            Case {
                name: "report",
                source: "type Report<T> = { id: T };\ndeclare function f(x: Report<[1]>): number;\nexport const n = f(0) + 1;",
            },
            // `...` in a type is no truncation.
            Case {
                name: "rest",
                source: "declare const f: (...xs: number[]) => void;\nexport const x = f + 1;",
            },
            // A comment inside an operand is no part of its name.
            Case {
                name: "comments",
                source: "declare const v: { x?: number };\nexport const x = v /* c */.x + 1;",
            },
            // A parameter may be called like a helper.
            Case {
                name: "shadow",
                source: "export function f(__tsover_add: number, y: number) { return y + 2 + __tsover_add; }",
            },
            Case {
                name: "generic",
                source: "export function f<T extends number | bigint>(x: T) { return x * 2; }",
            },
        ],
    );
}

#[test]
fn null_and_undefined_without_strict_null_checks() {
    same_as_stock(
        "parity-loose",
        &declaring(r#", "strict": false"#),
        &[Case {
            name: "nullish",
            source: "undefined + undefined;\nundefined * undefined;\nnull - 1;\nexport const x = void 0 + 1;",
        }],
    );
}

/// `expectType`, which the fixtures assert types with, takes `any` only
/// for `any`.
#[test]
fn expect_type_rejects_any() {
    let expect = fs::read_to_string(common::fixture("shared").join("expect.ts")).unwrap();
    let directory = project(
        "parity-expect",
        &[
            ("expect.ts", &expect),
            (
                "main.ts",
                "import { expectType } from './expect';\ndeclare const a: any;\nexpectType<number>()(a);\nexpectType<any>()(a);\n",
            ),
            ("tsconfig.json", &options_with(r#", "noEmit": true"#)),
        ],
    );
    let output = tsover(&["-p", ".", "--pretty", "false"], &directory);
    assert_eq!(
        output.stdout,
        "main.ts(3,22): error TS2345: Argument of type 'any' is not assignable to parameter of type 'never'.\n"
    );
}

// --- Overloads ------------------------------------------------------------------

const PLUS_V: &str =
    "import 'tsover-runtime';\ninterface V { [Symbol.operatorPlus](a: V, b: V): V }\n";
const PLUS_NUMBER: &str =
    "import 'tsover-runtime';\ninterface V { [Symbol.operatorPlus](a: V, b: number): V }\n";

const DEEP: &str = "interface W { [Symbol.operatorPlus](a: W, b: W): W }\ndeclare const w: W;\nexport const deep = w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w + w;";

const UNION: &str = "interface C0 { k: 0; [Symbol.operatorPlus](a: C0, b: U): C0 }
interface C1 { k: 1; [Symbol.operatorPlus](a: C1, b: U): C1 }
interface C2 { k: 2; [Symbol.operatorPlus](a: C2, b: U): C2 }
interface C3 { k: 3; [Symbol.operatorPlus](a: C3, b: U): C3 }
interface C4 { k: 4; [Symbol.operatorPlus](a: C4, b: U): C4 }
interface C5 { k: 5; [Symbol.operatorPlus](a: C5, b: U): C5 }
interface C6 { k: 6; [Symbol.operatorPlus](a: C6, b: U): C6 }
interface C7 { k: 7; [Symbol.operatorPlus](a: C7, b: U): C7 }
interface C8 { k: 8; [Symbol.operatorPlus](a: C8, b: U): C8 }
interface C9 { k: 9; [Symbol.operatorPlus](a: C9, b: U): C9 }
type U = C0 | C1 | C2 | C3 | C4 | C5 | C6 | C7 | C8 | C9;
export function f(u: U) { return u + u; }";

/// Twelve generic signatures after a concrete one, which is found behind
/// them. (A literal reaches an operator as its base type: no generic
/// signature takes `w + 3`.)
const GENERIC_SIGNATURES: &str = "interface W {
  [Symbol.operatorPlus](a: W, b: 0): 'zero';
  [Symbol.operatorPlus]<T extends 1>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 2>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 3>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 4>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 5>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 6>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 7>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 8>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 9>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 10>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 11>(a: W, b: T): T;
  [Symbol.operatorPlus]<T extends 12>(a: W, b: T): T;
}
declare const w: W;
export const x = w + 3;
export const y = w + 0;";

/// What the fork says about each case: its diagnostics, without the
/// directory, and its declarations.
struct Recorded {
    case: Case,
    diagnostics: &'static [&'static str],
    declarations: &'static [&'static str],
}

fn forked(project_name: &str, options: &str, recorded: &[Recorded], sources: &[String]) {
    let files: Vec<(String, String)> = recorded
        .iter()
        .zip(sources)
        .map(|(recorded, source)| (format!("{}.ts", recorded.case.name), source.clone()))
        .collect();
    let mut all: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    all.push(("tsconfig.json", options));
    let ours = project(&format!("ours/{project_name}"), &all);
    let output = tsover(&["-p", ".", "--pretty", "false"], &ours);
    let actual = by_file(&output.stdout);
    let expected: BTreeMap<String, Vec<String>> = recorded
        .iter()
        .filter(|recorded| !recorded.diagnostics.is_empty())
        .map(|recorded| {
            let file = format!("{}.ts", recorded.case.name);
            let lines = recorded
                .diagnostics
                .iter()
                .map(|line| format!("{file}{line}"))
                .collect();
            (file, lines)
        })
        .collect();
    assert_eq!(actual, expected, "{}", output.stdout);
    for recorded in recorded {
        let declarations = fs::read_to_string(
            ours.join("out")
                .join(format!("{}.d.ts", recorded.case.name)),
        )
        .unwrap();
        for line in recorded.declarations {
            assert!(declarations.contains(line), "{line}\n{declarations}");
        }
    }

    if let Some(fork) = std::env::var_os("TSOVER_FORK_TSC") {
        let directory = scratch(&format!("fork/{project_name}"));
        write_files(&directory, &all);
        let run = run(
            Path::new("node"),
            &[
                PathBuf::from(fork).to_str().unwrap(),
                "-p",
                ".",
                "--pretty",
                "false",
            ],
            &directory,
        );
        let stdout: String = run
            .stdout
            .lines()
            .filter(|line| !line.starts_with("[tsover-debug]"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(by_file(&stdout), actual, "the fork says:\n{stdout}");
    }
}

/// Diagnostics by file, with their elaboration lines.
fn by_file(stdout: &str) -> BTreeMap<String, Vec<String>> {
    let mut files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut last = String::new();
    for line in stdout.lines() {
        if let Some((file, _)) = line.split_once('(').filter(|_| !line.starts_with(' ')) {
            last = file.to_string();
        }
        files
            .entry(last.clone())
            .or_default()
            .push(line.to_string());
    }
    files
}

#[test]
fn overloads_resolve_like_the_fork() {
    let recorded = [
        // A pair of the same type parameter, or two reads of one union value.
        Recorded {
            case: Case {
                name: "same",
                source: "export function f<T extends V | number>(a: T, b: T) { return a + b; }\nexport function g(a: V | number) { return a + a; }",
            },
            diagnostics: &[
                "(5,43): error TS2365: Operator '+' cannot be applied to types 'V' and 'number'.",
                "(5,43): error TS2365: Operator '+' cannot be applied to types 'number' and 'V'.",
            ],
            declarations: &[
                "export declare function f<T extends V | number>(a: T, b: T): number | V;",
                "export declare function g(a: V | number): any;",
            ],
        },
        // A generic signature takes no operand of its constraint's types, even
        // where its result is no type parameter.
        Recorded {
            case: Case {
                name: "generic_only",
                source: "interface W { [Symbol.operatorPlus]<T extends number>(a: W, b: T): W }\nexport function f(x: W) { return x + 1; }",
            },
            diagnostics: &[
                "(4,34): error TS2365: Operator '+' cannot be applied to types 'W' and 'number'.",
            ],
            declarations: &["export declare function f(x: W): any;"],
        },
        // An asserted operand of the same type parameter pairs up all the same.
        Recorded {
            case: Case {
                name: "asserted",
                source: "export function f<T extends V | number>(x: T) { return x! + x; }\nexport function g<T extends V | number>(x: T) { return (x as T) + x; }\nexport function h<T extends V | number>(x: T) { return x + x!; }",
            },
            diagnostics: &[],
            declarations: &[
                "export declare function f<T extends V | number>(x: T): number | V;",
                "export declare function g<T extends V | number>(x: T): number | V;",
                "export declare function h<T extends V | number>(x: T): number | V;",
            ],
        },
        // An overload whose result is `unknown` still resolves the pair.
        Recorded {
            case: Case {
                name: "failed",
                source: "export function f(a: V, b: number | boolean) { return a + b; }",
            },
            diagnostics: &[
                "(4,55): error TS2365: Operator '+' cannot be applied to types 'V' and 'boolean'.",
            ],
            declarations: &["export declare function f(a: V, b: number | boolean): any;"],
        },
        Recorded {
            case: Case {
                name: "never",
                source: "export function f(a: V, b: never) { return a + b; }",
            },
            diagnostics: &[],
            declarations: &["export declare function f(a: V, b: never): V;"],
        },
        Recorded {
            case: Case {
                name: "optional",
                source: "export function f(a: V, b?: number) { return a + b; }",
            },
            diagnostics: &["(4,50): error TS18048: 'b' is possibly 'undefined'."],
            declarations: &["export declare function f(a: V, b?: number): any;"],
        },
        // A generic signature takes only `any` and `never`.
        Recorded {
            case: Case {
                name: "signature",
                source: "interface W { [Symbol.operatorPlus]<T extends number>(a: W, b: T): T }\ndeclare const w: W;\nexport const x = w + 1;",
            },
            diagnostics: &[
                "(5,18): error TS2365: Operator '+' cannot be applied to types 'W' and 'number'.",
            ],
            declarations: &["export declare const x: any;"],
        },
        // A concrete signature after the generic ones is still found.
        Recorded {
            case: Case {
                name: "limit",
                source: "interface W {\n  [Symbol.operatorPlus](a: W, b: 0): 'zero';\n  [Symbol.operatorPlus]<T extends 1>(a: W, b: T): T;\n  [Symbol.operatorPlus]<T extends 2>(a: W, b: T): T;\n  [Symbol.operatorPlus]<T extends 3>(a: W, b: T): T;\n  [Symbol.operatorPlus]<T extends 4>(a: W, b: T): T;\n  [Symbol.operatorPlus]<T extends 5>(a: W, b: T): T;\n}\ndeclare const w: W;\nexport const x = w + 0;",
            },
            diagnostics: &[],
            declarations: &["export declare const x: \"zero\";"],
        },
        Recorded {
            case: Case {
                name: "targets",
                source: "declare let v: V;\n(v) += v;\nv! += v;\nexport {};",
            },
            diagnostics: &[],
            declarations: &[],
        },
        // A default parameter value is in the function's scope.
        Recorded {
            case: Case {
                name: "defaults",
                source: "declare const v: V;\nexport function f(x = v + v) { 'use tsover'; return x; }",
            },
            diagnostics: &[],
            declarations: &["export declare function f(x?: V): V;"],
        },
        // More failing pairs than the compiler prints of a union.
        Recorded {
            case: Case {
                name: "pairs",
                source: "export function f(y: number | boolean | bigint | symbol | undefined | null, x: V) { return y + x; }",
            },
            diagnostics: &[
                "(4,92): error TS18047: 'y' is possibly 'null'.",
                "(4,92): error TS18048: 'y' is possibly 'undefined'.",
                "(4,92): error TS2365: Operator '+' cannot be applied to types 'bigint' and 'V'.",
                "(4,92): error TS2365: Operator '+' cannot be applied to types 'boolean' and 'V'.",
                "(4,92): error TS2365: Operator '+' cannot be applied to types 'number' and 'V'.",
                "(4,92): error TS2365: Operator '+' cannot be applied to types 'symbol' and 'V'.",
            ],
            declarations: &["x: V): any;"],
        },
        // A parameter may shadow a constant.
        Recorded {
            case: Case {
                name: "shadowed_constant",
                source: "const base = 1;\nexport function f(base: V) { const s = base + 1; return s; }\nexport const g = base * 3;",
            },
            diagnostics: &[],
            declarations: &[
                "export declare function f(base: V): V;",
                "export declare const g: number;",
            ],
        },
        // An overloaded operator is no constant expression.
        Recorded {
            case: Case {
                name: "computed",
                source: "interface W { [Symbol.operatorPlus](a: W, b: number): number }\ndeclare const w: W;\nexport enum E { A = w + 1 }",
            },
            diagnostics: &[],
            declarations: &["A"],
        },
        // Limits: deep nesting, many pairs, a type parameter in a union,
        // more generic signatures than are followed.
        Recorded {
            case: Case {
                name: "deep",
                source: DEEP,
            },
            diagnostics: &[],
            declarations: &["export declare const deep: W;"],
        },
        Recorded {
            case: Case {
                name: "union",
                source: UNION,
            },
            diagnostics: &[],
            declarations: &["export declare function f(u: U): C0 | C1 | C2 | C3 | C4 | C5 | C6 | C7 | C8 | C9;"],
        },
        Recorded {
            case: Case {
                name: "mixed",
                source: "interface W { [Symbol.operatorStar](a: W, b: W | number): W }\nexport function f<T extends W>(g: T, m: T | number) { return g * m; }",
            },
            diagnostics: &[],
            declarations: &["export declare function f<T extends W>(g: T, m: T | number): W;"],
        },
        // An operator in a compound assignment's target: the target is read
        // and written as its result.
        Recorded {
            case: Case {
                name: "receivers",
                source: "interface W { [Symbol.operatorPlus](a: W, b: number): { n: number } }\n\
                         interface K { [Symbol.operatorPlus](a: K, b: number): 'count' }\n\
                         export function read(v: W) { return (v + 1).n += 1; }\n\
                         export function bad(v: W) { (v + 1).n += 's'; }\n\
                         export function key(k: K, o: { count: number }) { return o[k + 1] += 1; }\n\
                         export function badKey(k: K, o: { count: number }) { o[k + 1] += 's'; }",
            },
            diagnostics: &[
                "(6,29): error TS2322: Type 'string' is not assignable to type 'number'.",
                "(8,54): error TS2322: Type 'string' is not assignable to type 'number'.",
            ],
            declarations: &[
                "export declare function read(v: W): number;",
                "export declare function key(k: K, o: {\n    count: number;\n}): number;",
            ],
        },
        Recorded {
            case: Case {
                name: "generic_signatures",
                source: GENERIC_SIGNATURES,
            },
            diagnostics: &[
                "(19,18): error TS2365: Operator '+' cannot be applied to types 'W' and 'number'.",
            ],
            declarations: &[
                "export declare const x: any;",
                "export declare const y: \"zero\";",
            ],
        },
    ];
    let sources: Vec<String> = recorded
        .iter()
        .map(|recorded| {
            let prelude = if matches!(
                recorded.case.name,
                "same" | "asserted" | "defaults" | "targets" | "pairs"
            ) {
                PLUS_V
            } else if recorded.case.source.contains("interface W")
                || recorded.case.source.contains("interface C0")
            {
                "import 'tsover-runtime';\n"
            } else {
                PLUS_NUMBER
            };
            let directive = if recorded.case.name == "defaults" {
                ""
            } else {
                "'use tsover';\n"
            };
            format!("{directive}{prelude}{}\n", recorded.case.source)
        })
        .collect();
    forked("parity-overloads", &declaring(""), &recorded, &sources);
}

#[test]
fn overloads_without_strict_null_checks_resolve_like_the_fork() {
    let recorded = [Recorded {
        case: Case {
            name: "null_result",
            source: "export function f(a: V) { return a + 1; }",
        },
        diagnostics: &[],
        declarations: &["export declare function f(a: V): null;"],
    }];
    let sources = vec![format!(
        "'use tsover';\n{}{}\n",
        PLUS_NUMBER.replace("number): V", "number): null"),
        recorded[0].case.source
    )];
    forked(
        "parity-overloads-loose",
        &declaring(r#", "strict": false"#),
        &recorded,
        &sources,
    );
}

// --- Runtime ------------------------------------------------------------------

/// The runtime rewrite of a compound assignment evaluates its target's parts
/// once, in order, like the operator does.
#[test]
fn compound_targets_are_evaluated_once() {
    let source = "'use tsover';
export const log: string[] = [];
const xs: any[] = [1, 2, 3];
let i = 0;
const o = {
  get p(): any { log.push('get'); return 1; },
  set p(value: number) { log.push(`set ${value}`); },
};
function object() { log.push('object'); return o; }
function key() { log.push('key'); return 'p' as const; }
xs[i++] += 10;
object().p += 1;
object()[key()] *= 3;
class Base { get q(): any { log.push('super get'); return 2; } set q(value: number) { log.push(`super set ${value}`); } }
class Derived extends Base { bump() { super[key() === 'p' ? 'q' : 'q'] -= 1; } }
new Derived().bump();
export const result = { xs, i };
";
    let directory = project(
        "runtime-order",
        &[
            ("main.ts", source),
            ("tsconfig.json", &options_with("")),
            ("package.json", "{ \"type\": \"module\" }"),
        ],
    );
    let output = tsover(&["-p", ".", "--rewriteOperators"], &directory);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0, "{}", output.stderr);
    let javascript = fs::read_to_string(directory.join("out").join("main.js")).unwrap();
    assert!(javascript.contains("__tsover_mul"), "{javascript}");
    let script = "import 'tsover-runtime'; const { log, result } = await import('./out/main.js'); console.log(JSON.stringify({ log, result }));";
    let run = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .current_dir(&directory)
        .output()
        .expect("node is available");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        r#"{"log":["object","get","set 2","object","key","get","set 3","key","super get","super set 1"],"result":{"xs":[11,2,3],"i":1}}"#,
        "{}\n{javascript}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// An enum member counted on by another enum's member keeps its value when
/// operators are rewritten for running: the operator on it stays as it is,
/// so the members after it are numbered.
#[test]
fn enums_of_other_modules_number_their_members_at_run_time() {
    let source = "'use tsover';
import { E } from './e.js';
namespace X { export enum N { A = 1 } }
const a = E.A + 1;
export enum F { A = a, B }
export enum G { A = X.N.A + 1, B }
export const values = [F.A, F.B, G.A, G.B];
";
    let directory = project(
        "runtime-enums",
        &[
            ("e.ts", "export enum E { A = 1 }\n"),
            ("main.ts", source),
            ("tsconfig.json", &options_with("")),
            ("package.json", "{ \"type\": \"module\" }"),
        ],
    );
    let output = tsover(&["-p", ".", "--rewriteOperators"], &directory);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0, "{}", output.stderr);
    let javascript = fs::read_to_string(directory.join("out").join("main.js")).unwrap();
    let script = "import 'tsover-runtime'; const { values } = await import('./out/main.js'); console.log(JSON.stringify(values));";
    let run = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .current_dir(&directory)
        .output()
        .expect("node is available");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "[2,3,2,3]",
        "{}\n{javascript}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// Every kind of compound assignment target, with receivers and keys that
/// log their evaluation, in every kind of statement position. Their values
/// are `any`: the runtime rewrite leaves operators of primitives to the
/// builtin operator.
const TARGETS: &str = "'use tsover';
export const log: string[] = [];
function note<T>(what: string, value: T): T { log.push(what); return value; }
class Box {
  #p: any = 1;
  n: any = 1;
  get g() { log.push('get g'); return this.n; }
  set g(value: any) { log.push(`set g ${value}`); this.n = value; }
  bump(other: () => Box) { other().#p += 2; this.#p *= 3; (other().#p) -= 1; other().#p! **= 2; return this.#p; }
}
const box = new Box();
const boxes = { inner: box, get current() { log.push('current'); return box; } };
const xs: any[] = [1, 2, 3];
let i = 0;
let n: any = 1;
n += 1; (n) += 1; n! += 1; (n as any) += 1; (<any>n) += 1;
box.n += 1; box.g += 1; (box).n -= 1; box['n'] += 1;
boxes.current.n += 1; boxes.current.g *= 2;
note('o', box).n += 1; note('o', box)['n'] -= 1; note('o', xs)[note('k', 0)] **= 2;
(note('o', box).n) += 3; (note('o', box)['n']) += 3; (note('o', box)[note('k', 'n')]) += 3;
((note('o', box)).n) += 1;
note('o', box).n! += 2; (note('o', box).g as any) += 2; (note('o', box)['g'] satisfies any) %= 5; (<any>note('o', box).n) /= 2;
note('o', boxes).current.g -= 1; note('o', { a: { b: box } }).a.b.n += 1;
xs[i++] += 10; xs[(i++, 0)] += 1; xs[note('k', 1)] += 1; xs[i++, 2] += 7;
class Base { get q(): any { log.push('super get'); return 2; } set q(value: number) { log.push(`super set ${value}`); } }
class Derived extends Base { bump() { super.q += 1; super['q'] -= 1; super[note('k', 'q')] *= 3; } }
new Derived().bump();
if (n < 0) xs[i++] += 2; else xs[note('k', 2)] += 1;
if (n < 0) note('o', box).n += 2;
for (let j = 0; j < 1; j++) note('o', xs)[j] += 5;
while (n < 0) xs[i++] += 1;
do note('o', box).n -= 1; while (n < 0);
label: xs[i++] += 0;
xs[i] += 1
;(note('o', box)).n += 1
const used = (note('o', box).n += 100);
const chained = note('o', box).n += note('o', box).n *= 2;
export const result = { n, xs, i, box: box.n, used, chained, private: box.bump(() => note('o', box)) };
";

/// The runtime rewrite of a compound assignment evaluates each part of any
/// target once, and inserts no statement, so that it runs like stock's emit.
#[test]
fn every_kind_of_compound_target_runs_like_stock() {
    let options = options_with("");
    let files = [
        ("main.ts", TARGETS),
        ("tsconfig.json", options.as_str()),
        ("package.json", "{ \"type\": \"module\" }"),
    ];
    let ours = project("runtime-targets/ours", &files);
    let stock = project("runtime-targets/stock", &files);
    let output = tsover(&["-p", ".", "--rewriteOperators"], &ours);
    assert_eq!(output.stdout, "");
    assert_eq!(output.code, 0, "{}", output.stderr);
    let stock_output = run(&common::stock_tsc(), &["-p", "."], &stock);
    assert_eq!(stock_output.stdout, "");
    let javascript = fs::read_to_string(ours.join("out").join("main.js")).unwrap();
    assert!(javascript.contains("__tsover_add"), "{javascript}");
    let script = "import 'tsover-runtime'; const { log, result } = await import('./out/main.js'); console.log(JSON.stringify({ log, result }));";
    let outcome = |directory: &Path| {
        let run = Command::new("node")
            .args(["--input-type=module", "-e", script])
            .current_dir(directory)
            .output()
            .expect("node is available");
        format!(
            "{}{}",
            String::from_utf8_lossy(&run.stdout).trim(),
            String::from_utf8_lossy(&run.stderr)
        )
    };
    let expected = outcome(&stock);
    assert!(expected.starts_with("{\"log\""), "{expected}");
    assert_eq!(outcome(&ours), expected, "{javascript}");
}

/// JavaScript checked with `checkJs`: the rewrite annotates it with JSDoc,
/// and adds no line. The fork's diagnostics are recorded; its declarations
/// for JavaScript are laid out by an older emitter, so only their types are.
#[test]
fn javascript_checks_like_the_fork() {
    let types = "import 'tsover-runtime';\nexport interface V { [Symbol.operatorPlus](a: V, b: V | number): V; [Symbol.operatorStar](a: V, b: number): V }\nexport declare const v: V;\n";
    let source = "'use tsover';\nimport { v } from './v';\n\nexport const a = v + v;\n\
                  /** @param {number} n */\nexport function f(n) { return v * n; }\n\
                  /** @param {number | undefined} n */\nexport function g(n) { return v + n; }\n\
                  /** @param {string} s */\nexport function h(s) { return v * s; }\n\
                  export function k() { let x = v; x += 1; x *= 's'; return x; }\n\
                  /** @template {import('./v').V} T @param {T} t */\nexport function m(t) { return t * 2; }\n\
                  /** @param {number} n */\nexport function p(n) { return n * 2 + (n ?? 1); }\n\
                  /** @type {unknown} */\nconst z = v;\n\
                  export const q = /** @type {import('./v').V} */ (z) * 2 * 3;\n\
                  /** @param {any} x */\nexport function bad(x) { /** @type {{ n: number }} */ (x).n += 's'; }\n\
                  /** @param {unknown} x */\nexport function good(x) { return /** @type {{ n: number }} */ (x).n += 1; }\n";
    let options = options_with(
        r#", "allowJs": true, "checkJs": true, "declaration": true, "emitDeclarationOnly": true"#,
    );
    let files = [
        ("v.ts", types),
        ("x.js", source),
        ("tsconfig.json", options.as_str()),
    ];
    let expected = [
        "x.js(8,35): error TS18048: 'n' is possibly 'undefined'.",
        "x.js(10,31): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
        "x.js(10,35): error TS2363: The right-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
        "x.js(11,42): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
        "x.js(11,47): error TS2363: The right-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
        "x.js(20,55): error TS2322: Type 'string' is not assignable to type 'number'.",
    ];
    let ours = project("ours/parity-javascript", &files);
    let output = tsover(&["-p", ".", "--pretty", "false"], &ours);
    assert_eq!(output.stdout.lines().collect::<Vec<_>>(), expected);
    let declarations = fs::read_to_string(ours.join("out/x.d.ts")).unwrap();
    for line in [
        "export declare const a: import(\"./v\").V;",
        "export declare function f(n: number): import(\"./v\").V;",
        "export declare function g(n: number | undefined): any;",
        "export declare function h(s: string): number;",
        "export declare function k(): import(\"./v\").V;",
        "export declare function m<T extends import('./v').V>(t: T): import(\"./v\").V;",
        "export declare function p(n: number): number;",
        // A JSDoc cast stays in front of the operand it applies to.
        "export declare const q: import(\"./v\").V;",
        // A JSDoc cast in a compound assignment's target stays in front of
        // what it applies to.
        "export declare function good(x: unknown): number;",
    ] {
        assert!(declarations.contains(line), "{line}\n{declarations}");
    }

    if let Some(fork) = std::env::var_os("TSOVER_FORK_TSC") {
        let directory = scratch("fork/parity-javascript");
        write_files(&directory, &files);
        let run = run(
            Path::new("node"),
            &[
                PathBuf::from(fork).to_str().unwrap(),
                "-p",
                ".",
                "--pretty",
                "false",
            ],
            &directory,
        );
        let fork: Vec<&str> = run
            .stdout
            .lines()
            .filter(|line| !line.starts_with("[tsover-debug]"))
            .collect();
        assert_eq!(fork, expected);
    }
}

const OUTSIDE: &str = "import 'tsover-runtime';
interface V { x: number; [Symbol.operatorPlus](a: V, b: V): V; [Symbol.operatorStar](a: V | number, b: V | number): V }
declare const v: V;
declare const w: V;
declare function mk(): V;
declare const n: number;
let u = v;
export const a = v + w;
export const b = v + 'x';
u += w;
export const c = v * 2;
export const d = n * 2;
export const e = ({}) * 2;
export const f = mk() * 2;
export const g = v * w * 2;
export const h = 2 * mk();
export function k<T extends V>(t: T) { return t * 2; }
export function m<T extends V | number>(t: T) { return t * 2; }
export const p = (v + w, 1);
export const q = (v + w) ?? 1;
export const r = 'a' + 1;
export const s = n + n;
export function t() { 'use tsover'; return v * 2; }
export const y = v *
  w;
export const z = [v].map((x) => x * x);
declare let i: number, ar: V[], held: V;
export const elem = ar[i++] * 2;
export const assigned = (held = w) * 2;
export const right = 2 * ar[i++];
export function* gen(): Generator<number, number, V> { return (yield 1) * 2; }
type Meters = number & { [Symbol.operatorStar](a: Meters, b: Meters | string): Meters };
declare const mt: Meters, st: string;
export const branded = mt * st;
export const unbranded = mt * 2;
";

const OUTSIDE_DISABLED: &str = "import 'tsover-runtime';
import 'tsover-runtime/disable';
interface V { x: number; [Symbol.operatorPlus](a: V, b: V): V }
declare const v: V;
export const a = v + v;
export const b = v + 1;
export const c = 1 + 1;
";

/// `(line, code)` of each diagnostic in `--pretty false` output.
fn lines_and_codes(stdout: &str) -> Vec<(u32, String, &str)> {
    stdout
        .lines()
        .filter_map(|line| {
            let (position, rest) = line.strip_prefix("x.ts(")?.split_once("): ")?;
            let line_number = position.split(',').next()?.parse().ok()?;
            let code = rest.split(':').next()?.split(' ').nth(1)?.to_string();
            Some((line_number, code, rest))
        })
        .collect()
}

/// A diagnostic's line and code.
type Diagnosed = (u32, &'static str);

#[test]
fn outside_probes_warn_like_the_fork() {
    // `tsover transform --check --outside` probes the operators outside
    // scopes. The compiler then complains about the probe where the fork
    // warned (TS95198, TS95199), and says what the stock checker says about
    // the operators themselves, which stay as they are. The middleware turns
    // the complaints into the warnings (see the unit tests of
    // `diagnostics.rs`); here the complaints are compared by line.
    let recorded: [(&str, &str, &[Diagnosed]); 2] = [
        (
            "outside",
            OUTSIDE,
            &[
                (8, "TS2365"),
                (8, "TS95198"),
                (9, "TS95198"),
                (10, "TS2365"),
                (10, "TS95198"),
                (11, "TS2362"),
                (11, "TS95198"),
                (13, "TS2362"),
                (14, "TS2362"),
                (14, "TS95198"),
                (15, "TS2362"),
                (15, "TS95198"),
                (15, "TS2363"),
                (16, "TS95198"),
                (16, "TS2363"),
                (17, "TS2362"),
                (17, "TS95198"),
                (18, "TS2362"),
                (18, "TS95198"),
                (19, "TS2365"),
                (19, "TS2695"),
                (19, "TS95198"),
                (20, "TS2365"),
                (20, "TS2869"),
                (20, "TS95198"),
                (24, "TS2362"),
                (24, "TS95198"),
                (25, "TS2363"),
                (26, "TS2362"),
                (26, "TS95198"),
                (26, "TS2363"),
                // Operands that write or yield.
                (28, "TS2362"),
                (28, "TS95198"),
                (29, "TS2362"),
                (29, "TS95198"),
                (30, "TS2363"),
                (30, "TS95198"),
                (31, "TS2362"),
                (31, "TS95198"),
                // A primitive may have an overload too.
                (34, "TS2363"),
                (34, "TS95198"),
            ],
        ),
        (
            "outside-disabled",
            OUTSIDE_DISABLED,
            &[(5, "TS2365"), (5, "TS95199"), (6, "TS2365"), (6, "TS95199")],
        ),
    ];
    let compiler = common::overlay_tsc();
    for (name, source, expected) in recorded {
        let options = options_with("");
        let original = project(
            &format!("ours/parity-{name}"),
            &[("x.ts", source), ("tsconfig.json", options.as_str())],
        );
        let probed = run(
            Path::new(common::BINARY),
            &["transform", "--check", "--outside", "x.ts"],
            &original,
        );
        assert_eq!(probed.code, 0, "{}", probed.stderr);
        let directory = project(
            &format!("ours/parity-{name}-probed"),
            &[
                ("x.ts", probed.stdout.as_str()),
                ("tsconfig.json", options.as_str()),
            ],
        );
        let output = run(&compiler, &["-p", ".", "--pretty", "false"], &directory);
        let mut ours: Vec<(u32, String)> = Vec::new();
        for (line, code, message) in lines_and_codes(&output.stdout) {
            if !message.contains("'Report<[") {
                ours.push((line, code));
                continue;
            }
            for (entry, code) in [("[\"outside\"]", "TS95198"), ("[\"disabled\"]", "TS95199")] {
                if message.contains(&format!("'Report<{entry}"))
                    || message.contains(&format!("| {entry}>'"))
                {
                    ours.push((line, code.to_string()));
                }
            }
            if message.contains("[\"forced\"]") {
                ours.push((line, "forced".to_string()));
            }
        }
        let mut recorded: Vec<(u32, String)> = expected
            .iter()
            .map(|&(line, code)| (line, code.to_string()))
            .collect();
        recorded.sort();
        let mut expected: Vec<(u32, String)> = expected
            .iter()
            .map(|&(line, code)| match code {
                // What the stock checker says about the syntax, as asked for.
                "TS2695" | "TS2869" => (line, "forced".to_string()),
                _ => (line, code.to_string()),
            })
            .collect();
        expected.sort();
        ours.sort();
        assert_eq!(ours, expected, "{name}:\n{}", output.stdout);

        if let Some(fork) = std::env::var_os("TSOVER_FORK_TSC") {
            let directory = scratch(&format!("fork/parity-{name}"));
            write_files(
                &directory,
                &[("x.ts", source), ("tsconfig.json", options.as_str())],
            );
            let run = run(
                Path::new("node"),
                &[
                    PathBuf::from(fork).to_str().unwrap(),
                    "-p",
                    ".",
                    "--pretty",
                    "false",
                ],
                &directory,
            );
            let mut fork: Vec<(u32, String)> = lines_and_codes(&run.stdout)
                .into_iter()
                .map(|(line, code, _)| (line, code))
                .collect();
            fork.sort();
            assert_eq!(fork, recorded, "{name}:\n{}", run.stdout);
        }
    }
}

#[test]
fn probes_keep_what_the_stock_checker_says() {
    // Where no operand has an overload, the probed text says what the
    // original says: the same diagnostics and the same declarations.
    // `T` keeps the probe of `x + 1`: an operand declared `1 | 2` cannot
    // have an overload, and its operator is not probed.
    let source = "import 'tsover-runtime';
export function f(x: T) { const r = x = x + 1; return [x, r] as const; }
export function g(n: number) { let x: number; x = n + 1; }
export function h(x: number | string) { x = x + '!'; return x; }
export function k(n: never) { return n * 2; }
export function m(a: never, b: number) { return [b + a, a ** b] as const; }
declare let i: number;
export const e = [1][i++] * 2;
type T = 1 | 2;
";
    let options = declaring(r#", "noUnusedLocals": true"#);
    let original = project(
        "ours/parity-probe-stock",
        &[("x.ts", source), ("tsconfig.json", options.as_str())],
    );
    let probed = run(
        Path::new(common::BINARY),
        &["transform", "--check", "--outside", "x.ts"],
        &original,
    );
    assert_eq!(probed.code, 0, "{}", probed.stderr);
    let directory = project(
        "ours/parity-probe-stock-probed",
        &[
            ("x.ts", probed.stdout.as_str()),
            ("tsconfig.json", options.as_str()),
        ],
    );
    let ours = run(
        &common::overlay_tsc(),
        &["-p", ".", "--pretty", "false"],
        &directory,
    );
    let stock = run(
        &common::stock_tsc(),
        &["-p", ".", "--pretty", "false"],
        &original,
    );
    let lines = |stdout: &str| -> Vec<(u32, String)> {
        lines_and_codes(stdout)
            .into_iter()
            .map(|(line, code, _)| (line, code))
            .collect()
    };
    // The first write of `x = x + 1` is compared with `1 | 2`, where the
    // checker compares the value with `number`: the middleware compares it
    // so (see `compared_with_base_type`), and drops this.
    let mut expected = lines(&stock.stdout);
    expected.push((2, "TS2322".to_string()));
    expected.sort();
    assert_eq!(lines(&ours.stdout), expected, "{}", ours.stdout);
    assert_eq!(
        fs::read_to_string(directory.join("out/x.d.ts")).unwrap(),
        fs::read_to_string(original.join("out/x.d.ts")).unwrap()
    );
}

#[test]
fn operands_that_cannot_overload_are_not_warned_about() {
    // The fork warns about an operator outside scopes only where an operand
    // has an overload. Literals, results of the builtin operators and names
    // declared with a primitive type have none, whatever else the stock
    // checker says about the operator, so neither the explanation of an
    // operator error nor a probe warns about them. A name the checker can
    // narrow to anything, `unknown` here, may have one.
    let source = "import 'tsover-runtime';
interface V { x: number; [Symbol.operatorPlus](a: V, b: V): V; [Symbol.operatorStar](a: V | number, b: V | number): V }
declare const v: V;
declare const VC: { new (): V };
declare let sx: string, un: unknown, bo: boolean;
export const q1 = sx * 2;
export const q2 = bo + 1;
export const q3 = (sx < 'a') * 2;
export function q4(x: number, y: number = 2) { return x * y; }
export function q5() { if (un instanceof VC) return un * 2; }
let k = 0;
k *= sx;
export const q6 = typeof v * 2;
export const q7 = `${v}` * 2;
";
    let recorded: &[Diagnosed] = &[
        (6, "TS2362"),
        (7, "TS2365"),
        (8, "TS2362"),
        (10, "TS2362"),
        (10, "TS95198"),
        (12, "TS2363"),
        (13, "TS2362"),
        (14, "TS2362"),
    ];
    let mut expected: Vec<(u32, String)> = recorded
        .iter()
        .map(|&(line, code)| (line, code.to_string()))
        .collect();
    expected.sort();
    let lines = |stdout: &str| -> Vec<(u32, String)> {
        let mut lines: Vec<(u32, String)> = lines_and_codes(stdout)
            .into_iter()
            .map(|(line, code, _)| (line, code))
            .collect();
        lines.sort();
        lines
    };
    let options = options_with("");
    let directory = project(
        "ours/parity-cannot-overload",
        &[("x.ts", source), ("tsconfig.json", options.as_str())],
    );
    let ours = tsover(&["-p", ".", "--pretty", "false"], &directory);
    assert_eq!(lines(&ours.stdout), expected, "{}", ours.stdout);

    // Probed, only the operator on the narrowed name is.
    let probed = run(
        Path::new(common::BINARY),
        &["transform", "--check", "--outside", "x.ts"],
        &directory,
    );
    assert_eq!(probed.code, 0, "{}", probed.stderr);
    assert_eq!(
        probed.stdout.matches("__tsover.outside(").count(),
        1,
        "{}",
        probed.stdout
    );

    if let Some(fork) = std::env::var_os("TSOVER_FORK_TSC") {
        let directory = scratch("fork/parity-cannot-overload");
        write_files(
            &directory,
            &[("x.ts", source), ("tsconfig.json", options.as_str())],
        );
        let run = run(
            Path::new("node"),
            &[
                PathBuf::from(fork).to_str().unwrap(),
                "-p",
                ".",
                "--pretty",
                "false",
            ],
            &directory,
        );
        assert_eq!(lines(&run.stdout), expected, "{}", run.stdout);
    }
}

/// Each case is a whole file, recorded as the fork checks it.
fn forked_files(project_name: &str, options: &str, recorded: &[Recorded]) {
    let sources: Vec<String> = recorded
        .iter()
        .map(|recorded| recorded.case.source.to_string())
        .collect();
    forked(project_name, options, recorded, &sources);
}

#[test]
fn assignments_of_operators_narrow_like_the_fork() {
    // `x = a + b` narrows `x` to the base type of its declared type, then
    // to the value: an object result where the variable was declared
    // without a type, optional, or with a union.
    forked_files(
        "parity-assigned-narrowing",
        &declaring(""),
        &[
            Recorded {
                case: Case {
                    name: "widen",
                    source: "'use tsover';
import 'tsover-runtime';
interface V { [Symbol.operatorPlus](a:V,b:number):V; length:number }
export function shift(v:V){let x; x=v+1; return x;}
export function bad(v:V){let x; x=v+1; return x.missing;}
export function size(v:V,x?:V){x=v+1;return x.length;}
",
                },
                diagnostics: &[
                    "(5,49): error TS2339: Property 'missing' does not exist on type 'V'.",
                ],
                declarations: &[
                    "export declare function shift(v: V): V;",
                    "export declare function size(v: V, x?: V): number;",
                ],
            },
            Recorded {
                case: Case {
                    name: "matrix",
                    source: "'use tsover';
import 'tsover-runtime';
interface V { x:number; [Symbol.operatorStar](a:V,b:number):V }
interface P { [Symbol.operatorStar](a:P,b:number):number }
export function a(x?:number,n=2){x=n*2; return x;}
export function b(x:number|bigint,n=2){x=n*2;return x;}
export function c(v:V,x?:V){x=v*2; return x.x;}
export function d(v:V,x?:V){const y=x=v*2;return [x,y] as const;}
export function e(v:V,x?:V){if (x=v*2) return x.x;}
export function f(v:V,x?:V){if (!x) x=v*2;return x.x;}
export function g(v:V,x?:V){x=v*2;return x*2;}
export function h(v:V,x?:V){x=v*2;return x;}
export function i(v:V,x?:V){if (x) return x;x=v*2;return x;}
export function j(v:V,x:V|null){x=v*2;return x;}
export function k(v:V,x:V|number){x=v*2;return x;}
export function l(v:V,x:V|number){let n=x=v*2;return [x,n] as const;}
export function m(v:V,x:V|number){x=v*2;return x*2;}
export function n(v:V){let x:V|null=null;x=v*2;return x.x;}
export function o(v:V){let x:V|null=null;x=v*2;return x;}
export function p(v:V){let x=null;x=v*2;return x;}
export function q(v:V){let x;x=v*2;return x;}
export function r(n:number){let x;x=n*2;return x;}
export function s(n:number){let x=null;x=n*2;return x;}
export function t(n:number){let x;const y=x=n*2;return [x,y] as const;}
export function u(n:number){let x; x=n*2; return x.toFixed();}
export function w(n:number){let x; x=n*2; return x.foo;}
export function y(v:V){let x; x=v*2; return x.foo;}
",
                },
                diagnostics: &[
                    "(26,52): error TS2339: Property 'foo' does not exist on type 'number'.",
                    "(27,47): error TS2339: Property 'foo' does not exist on type 'V'.",
                ],
                declarations: &[
                    "export declare function a(x?: number, n?: number): number;",
                    "export declare function b(x: number | bigint, n?: number): number;",
                    "export declare function d(v: V, x?: V): readonly [V, V];",
                    "export declare function e(v: V, x?: V): number | undefined;",
                    "export declare function g(v: V, x?: V): V;",
                    "export declare function h(v: V, x?: V): V;",
                    "export declare function i(v: V, x?: V): V;",
                    "export declare function j(v: V, x: V | null): V;",
                    "export declare function k(v: V, x: V | number): V;",
                    "export declare function l(v: V, x: V | number): readonly [V, V];",
                    "export declare function m(v: V, x: V | number): V;",
                    "export declare function o(v: V): V;",
                    "export declare function p(v: V): V;",
                    "export declare function q(v: V): V;",
                    "export declare function s(n: number): number;",
                    "export declare function t(n: number): readonly [number, number];",
                ],
            },
        ],
    );
}

#[test]
fn targets_written_in_loops_check_like_the_fork() {
    // The value is assigned to a copy of the target in a function, where a
    // variable assigned in the loop is no longer narrowed: an operator in
    // the copy says nothing about its operands, and only whether the value
    // fits counts.
    forked_files(
        "parity-loop-targets",
        &declaring(""),
        &[Recorded {
            case: Case {
                name: "loops",
                source: "'use tsover';
import 'tsover-runtime';
interface V { next?:V; [Symbol.operatorPlus](a:V,b:number):{n:number} }
export function update(xs:number[], idx:number[]){
  let i: number|undefined;
  while((i=idx.pop())!==undefined) xs[i+1]+=1;
}
export function wrong(xs:number[], idx:number[]){
  let i: number|undefined;
  while((i=idx.pop())!==undefined) xs[i+1]+='s';
}
export function walk(v?:V){
  while(v){(v+1).n+=1; v=v.next;}
}
",
            },
            diagnostics: &[
                "(10,36): error TS2322: Type 'string' is not assignable to type 'number'.",
            ],
            declarations: &["export declare function update(xs: number[], idx: number[]): void;"],
        }],
    );
}

#[test]
fn targets_that_write_and_overload_check_like_the_fork() {
    // The copies of a target read what its writes give, `v + i` of
    // `v + i++`, with the operator rewritten: the value is compared with
    // what the operator gives, and the target is read as that.
    forked_files(
        "parity-writing-targets",
        &declaring(""),
        &[Recorded {
            case: Case {
                name: "writing",
                source: "'use tsover';
import 'tsover-runtime';

interface V { [Symbol.operatorPlus](a:V,b:number):{n:number} }
interface K { [Symbol.operatorPlus](a:K,b:number):'count' }
export function read(v:V[],i:number){return (v[i++]+1).n+=1;}
export function bad(v:V[],i:number){(v[i++]+1).n+='s';}
export function a(v:V,i:number){return (v+i++).n+=1;}
export function b(v:V,i:number){(v+i++).n+='s';}
export function c(v:K,i:number,o:{count:number}){o[v+i++]+='s';}
export function d(v:K,i:number,o:{count:number}[]){o[i++][v+1]+='s';}
export function e(v:V,i:number){(v+(i=2)).n+='s';}
export function g(v:V,i:number){(v+i).n+='s';}
",
            },
            diagnostics: &[
                "(7,37): error TS2322: Type 'string' is not assignable to type 'number'.",
                "(9,33): error TS2322: Type 'string' is not assignable to type 'number'.",
                "(10,50): error TS2322: Type 'string' is not assignable to type 'number'.",
                "(11,52): error TS2322: Type 'string' is not assignable to type 'number'.",
                "(12,33): error TS2322: Type 'string' is not assignable to type 'number'.",
                "(13,33): error TS2322: Type 'string' is not assignable to type 'number'.",
            ],
            declarations: &[
                "export declare function read(v: V[], i: number): number;",
                "export declare function a(v: V, i: number): number;",
            ],
        }],
    );
}

#[test]
fn variables_assigned_again_may_overload_like_the_fork() {
    // A variable declared without a type and initialized to a primitive
    // may still be assigned an overload: `null` and `undefined` give it the
    // type of what it is assigned. One declared again may have been declared
    // with an overload first. Both are probed. One initialized otherwise is
    // only ever narrowed to the primitives its initializer gives.
    forked_files(
        "parity-assigned-again",
        &declaring(""),
        &[Recorded {
            case: Case {
                name: "again",
                source: "import 'tsover-runtime';
interface V { [Symbol.operatorPlus](a:V,b:string):V }
declare function load():V;
export function label(v:V){let x=null; x=v; return x+'!';}
export function text(){let value=undefined; value=load(); return value+'!';}
export function opt(){var value=null;value=load();return value+'!';}
export function late(){var value; var value=1;value=load();return value+'!';}
declare var a:V;
declare var a:number;
export const s=a+'!';
export function kept(){let n=1; return n+'!';}
export function counted(){let n=1; n+=2; n=n*2; return n+'!';}
",
            },
            diagnostics: &[
                "(4,53): warning TS95198: Operator overloading for '+' is disabled outside of a 'use tsover' or 'use gpu' scope.",
                "(5,71): warning TS95198: Operator overloading for '+' is disabled outside of a 'use tsover' or 'use gpu' scope.",
                "(6,63): warning TS95198: Operator overloading for '+' is disabled outside of a 'use tsover' or 'use gpu' scope.",
                "(7,39): error TS2403: Subsequent variable declarations must have the same type.  Variable 'value' must be of type 'any', but here has type 'number'.",
                "(7,72): warning TS95198: Operator overloading for '+' is disabled outside of a 'use tsover' or 'use gpu' scope.",
                "(9,13): error TS2403: Subsequent variable declarations must have the same type.  Variable 'a' must be of type 'V', but here has type 'number'.",
                "(10,17): warning TS95198: Operator overloading for '+' is disabled outside of a 'use tsover' or 'use gpu' scope.",
            ],
            declarations: &["export declare function kept(): string;"],
        }],
    );
}

#[test]
fn enums_of_other_modules_stay_constant_like_the_fork() {
    // A member of an imported enum, or of an enum in a namespace, and an
    // imported constant may be counted on by an enum member as a local one:
    // the operator stays as it is, and the members after it need no
    // initializer.
    forked_files(
        "parity-imported-enums",
        &declaring(""),
        &[
            Recorded {
                case: Case {
                    name: "e",
                    source: "export enum E { A=1 }
export const enum C { A=1 }
export const k = 2;
",
                },
                diagnostics: &[],
                declarations: &[],
            },
            Recorded {
                case: Case {
                    name: "x",
                    source: "'use tsover';
import 'tsover-runtime';
import { E, C, k } from './e';
namespace X { export enum N { A=1 } }
const a=E.A+1;
export enum F {A=a, B}
export enum G { A=E.A+1, B }
export const enum H { A=C.A+1, B }
const n=X.N.A+1;
export enum I {A=n, B}
export enum J { A=k+1, B }
",
                },
                diagnostics: &[],
                declarations: &[
                    "export declare enum F {\n    A = 2,\n    B = 3\n}",
                    "export declare enum G {\n    A = 2,\n    B = 3\n}",
                    "export declare const enum H {\n    A = 2,\n    B = 3\n}",
                    "export declare enum I {\n    A = 2,\n    B = 3\n}",
                    "export declare enum J {\n    A = 3,\n    B = 4\n}",
                ],
            },
        ],
    );
}

#[test]
fn unions_every_pair_of_which_adds_add_like_the_fork() {
    // The stock checker rejects `(number | string) + 1`. In a scope the fork
    // tries each pair of members, and accepts the union where it accepts
    // every pair, as the union of their results.
    forked_files(
        "parity-union-pairs",
        &declaring(""),
        &[Recorded {
            case: Case {
                name: "pairs",
                source: "'use tsover';
import 'tsover-runtime';
export function f(x:number|string){return x+=1;}
export function g(x:number|string){return x+1;}
export function h(a:number,b:number|string){return a+b;}
export function k(a:1|'x',b:2){return a*b;}
enum NumE { A = 1, B = 2 }
export function m(a:NumE,b:number|string){return a+b;}
",
            },
            diagnostics: &[
                "(6,39): error TS2362: The left-hand side of an arithmetic operation must be of type 'any', 'number', 'bigint' or an enum type.",
            ],
            declarations: &[
                "export declare function f(x: number | string): string | number;",
                "export declare function g(x: number | string): string | number;",
                "export declare function h(a: number, b: number | string): string | number;",
                "export declare function m(a: NumE, b: number | string): string | number;",
            ],
        }],
    );
}

#[test]
fn grouped_values_of_literal_variables_check_like_the_fork() {
    // The value of `x = (x + y) * 2` starts at a parenthesis, after a
    // comment, or inside parentheses: wherever it does, it is compared with
    // the base type of a literal-typed variable.
    forked_files(
        "parity-grouped-values",
        &declaring(""),
        &[Recorded {
            case: Case {
                name: "grouped",
                source: "'use tsover';
import 'tsover-runtime';
export function next(slot:0|1){slot=(slot+1)%2;return slot;}
export function f(x:1|2,y:number){x=(x+y)*2;return x;}
export function g(x:1|2,y:number){x=((x+y)*2);return x;}
export function h(x:1|2,y:number){x=x*(y+1);return x;}
export function i(x:1|2,y:number){x=(x+y);return x;}
export function j(x:1|2,y:number){x=(x)+y;return x;}
export function k(x:1|2,y:number){x=/* round */ x+y;return x;}
export function l(x:1|2,y:number){x=(x*2)+y;return x;}
export function m(x:1|2,y:number){x=x*2+y;return x;}
export function n(x:1|2,y:number){x=(x*y)/2;return x;}
export function o(x:1|2,y:number){x=((x*y))/2;return x;}
export function p(x:1|2,y:number){x=(
  // round
  x*y)/2;return x;}
",
            },
            diagnostics: &[],
            declarations: &[
                "export declare function next(slot: 0 | 1): number;",
                "export declare function f(x: 1 | 2, y: number): number;",
                "export declare function k(x: 1 | 2, y: number): number;",
                "export declare function p(x: 1 | 2, y: number): number;",
            ],
        }],
    );
}
