//! TypeScript can only infer the last call signature. To look past generic
//! signatures, match a call type with N signatures and infer the first one.
use std::{env, fmt::Write, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=src/globals.d.ts");
    const LIMIT: usize = 24;
    let mut types = format!("type GenericLimit = {LIMIT};\ntype FromEnd<X, N> =\n");
    // Signatures reads past G generic signatures. Stalled looks one further.
    for n in 1..=LIMIT + 1 {
        let rest = "(...args: never): unknown;".repeat(n - 1);
        writeln!(
            types,
            "N extends {n} ? X extends {{ (...args: infer P): infer Result; {rest} }} ? Found<P, Result> : never :"
        ).unwrap();
    }
    types.push_str("never;");
    let template = fs::read_to_string("src/globals.d.ts").unwrap();
    let (before, after) = template
        .split_once("// Generated signature patterns")
        .unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("globals.d.ts"), format!("{before}{types}{after}")).unwrap();
}
