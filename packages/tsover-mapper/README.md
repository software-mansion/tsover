# tsover content mapper

The mapper checks operator overloads with stock TypeScript 7.1 or tsrs.
A Rust executable parses custom files with Oxc and rewrites expressions in
memory. The compiler does the type checking. The existing fork, runtime and
bundler plugin are unchanged.

## Try it

Use Rust 1.97 or newer, Node 22 or newer and npm. From the repository root,
run these commands on macOS or Linux.

```sh
cd packages/tsover-mapper/demo
npm install --no-package-lock
npm run build
npm run check
npm test
```

The demo links the parent package and pins TypeScript 7.1.1-rc and tsrs
7.1.0-rc.3 locally. This keeps both compilers separate from the fork's build.
`npm run check` runs both compilers with `--runExternalCode`. Review the
configured packages before using that flag, since it lets the compiler run
their executables. `npm test` rebuilds the mapper and tests the Rust transform,
both compilers and both language servers. See the [VS Code walkthrough](EDITOR.md)
for the highlighting and diagnostics checks.

Try changing the first `a + b` to `a - b` in [example.tsover](demo/example.tsover).
The demo's [Vector](demo/vector.ts) declares addition and scalar multiplication.
Subtraction should fail on the minus sign. [check.ts](demo/check.ts) imports
the two custom files from ordinary TypeScript.

## Configure a project

Install the built package as `tsover-mapper` so its executable and declarations
are resolvable from the project. Set the top-level `contentMappers` field in
[tsconfig.json](demo/tsconfig.json).

```json
{
  "compilerOptions": { "strict": true, "noEmit": true },
  "contentMappers": [{ "package": "tsover-mapper", "extensions": [".tsover", ".gpu"] }]
}
```

Choose any custom extensions for TypeScript syntax. TypeScript handles
discovery through `include`, `files` and imports. Native extensions such as
`.ts` remain under the host's normal checker. To declare an overload,
bring in the operator symbols with `import { Operator } from 'tsover-runtime'`.
The demo imports that package's local source.

## What the compiler sees

Only a file or function directive prologue containing `'use tsover'` or
`'use gpu'` enables rewriting. Nested functions inherit it. Strings in ordinary
blocks and strings after other statements have no effect. The mapper visits
`+`, `-`, `*`, `/`, `%`, `**` and their six compound assignments.
For example, the virtual representation of [function.gpu](demo/function.gpu)
contains the following, with a unique helper name per file.

```ts
declare const op: typeof import('tsover-mapper').binary;
a = op('+', a, op('*', 2, b));
```

The [operator declarations](src/operators.d.ts) are shared across files. The
mapper adds the type query only when it rewrites an expression. There are no
operator calls elsewhere, even in a file containing an opted-in function.
The helper checks the left operand's operator method, tries the right when the
left has none or explicitly defers, and models primitive arithmetic and string
concatenation. The host sees verbatim UTF-8 spans for copied text and an atom
mapping from each generated callee to the original operator.

## Limits

- Use `noEmit`. The virtual calls have no
  runtime implementation. Running them would also risk evaluating a compound
  assignment target twice. A runtime transform for custom extensions would
  need to preserve evaluation order and handle computed targets.
- Helper-based errors can say “No overload matches this call” and show helper
  types. Outside directives you get the host's ordinary diagnostics. The
  fork's custom disabled warnings and global `TsoverEnabled` marker are absent.
- The helper inspects up to eight signatures per operator method. Generic
  constraints, correlated union operands and unusual primitive coercions
  can differ from the patched checker.
- Inputs use TypeScript syntax without JSX. On an Oxc parse error the whole
  file passes through unchanged for native syntax diagnostics. While typing,
  other overloads in that file may temporarily show ordinary TypeScript errors.
- The package points directly at a local Cargo release build. Distribution
  would require a binary for each target platform.
