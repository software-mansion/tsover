# tsover-next

A proof of concept of tsover as **middleware around the unmodified TypeScript 7 compiler**, written in Rust.

Today tsover is a fork: `scripts/patch.ts` clones `microsoft/TypeScript`, injects code into `checker.ts` and rebuilds the compiler. That worked for the JavaScript codebase, but TypeScript 7 is a native binary, and patching and rebuilding a Go compiler for every platform and every upstream release is a much heavier commitment.

This package gets the same result without touching the compiler:

- `tsc` type-checks operator overloads, reports the same kind of errors, and emits.
- The language server gives the same answers in the editor.
- The stock compiler binary runs unmodified, straight from `typescript@7.1` on npm.

```ts
function lerp(a: Vec2f, b: Vec2f, t: number) {
  'use tsover';
  return a * (1 - t) + b * t; // Vec2f
}
```

## Trying it

```sh
pnpm install --ignore-scripts
pnpm --filter tsover-runtime build
cd packages/tsover-next
pnpm run build:native

# Type-check a project
./target/release/tsover tsc -p tests/fixtures/errors
# or through the Node launcher, the way an installed package would be invoked
node bin/tsc.js -p tests/fixtures/errors

# Everything, including end-to-end tests against the real compiler and language server
pnpm run test:native
```

Requires Rust 1.97 or newer. The scripts are deliberately not called `build` and `test`, so the repository's CI does not pick them up yet.

To use it as a language server, point any LSP client at `tsover lsp` (same as `tsover tsc --lsp --stdio`).

## How it works

```
              ┌──────────────────────── tsover (Rust) ────────────────────────┐
 tsc args ───▶│ rewrite 'use tsover' / 'use gpu' scopes   map positions back  │───▶ diagnostics
 editor  ◀──▶ │ a + b  ──▶  __tsover_add(a, b)            rewrite diagnostics │◀──▶ files, edits
              └───────────────┬───────────────────────────────▲───────────────┘
                              │ JSON-RPC                      │
                              ▼                               │
                 stock `tsc --api` / `tsc --lsp`, with tsover's declarations in its libs
```

There are three ingredients.

### 1. A syntactic rewrite

Inside a `'use tsover'` or `'use gpu'` scope, the middleware rewrites the six overloadable operators and their compound assignments into calls (`src/transform.rs`, built on [oxc](https://oxc.rs)):

| Written    | What the compiler checks                                                         |
| ---------- | -------------------------------------------------------------------------------- |
| `a + b`    | `__tsover_add(a satisfies unknown, b satisfies unknown)`                         |
| `v * v`    | `(__tsover_mul as __tsover.Same<"*">)(v satisfies unknown, v satisfies unknown)` |
| `a.b += c` | `a.b = __tsover_add(a.b satisfies unknown, c satisfies unknown)`                 |
| `f() ** 2` | `__tsover_pow(f(), 2)`                                                           |

The rewrite needs no type information, never adds or removes a line break, and records every edit in a span map (`src/mapping.rs`) so positions can be translated both ways.

The two annotations are erased at emit and exist to reproduce details of the checker patch:

- `x satisfies unknown` gives a reference a non-generic contextual type. That makes the checker substitute a type parameter's union constraint and apply control flow narrowing, which is what the patch did for operands by hand.
- The `Same` cast is used when both operands are the same reference. Two reads of one value can only produce matching pairs, so `vec * vec` with `vec: Vec2f | Vec3f` is `Vec2f | Vec3f` and not an error about `Vec2f * Vec3f`.

### 2. Overload resolution in the type system

`__tsover_add` and friends are plain declarations (`src/globals.d.ts`):

```ts
declare function __tsover_add<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '+'>>,
): __tsover.Result<L, R, '+'>;
```

`Result` and `Check` are conditional types that follow the same steps as the checker patch: expand unions into operand pairs, try the left operand's `[Symbol.operatorPlus]` signatures in order, fall back to the right operand's if there are none or the match returns `Symbol.deferOperation`, and otherwise behave like the builtin operator. `typeof globalThis extends { __tsover__disabled: true }` turns it all off, so `tsover-runtime/disable` keeps working.

These declarations are appended to `lib.es5.d.ts`. The native compiler looks for its lib files next to its own executable, so tsover keeps a private directory with a hard link to the stock executable and patched lib files (`src/upstream.rs`), built on first use. This is what makes the declarations part of every program, including in the language server, with no `"lib": ["tsover"]` in the tsconfig. An existing `"tsover"` entry is tolerated.

### 3. Speaking the compiler's protocols

**`tsc`** (`src/cli.rs`) drives `tsc --api`, the JSON-RPC interface TypeScript 7 exposes. Its snapshots accept a virtual file system layer, which is the feature this design leans on:

1. Create a snapshot of the program as it is on disk, and ask which files it contains.
2. Create a second snapshot with a layer that holds the rewritten text of every file that has an operator scope. Diagnostics and `.d.ts` files come from this one.
3. Emit JavaScript from the first snapshot, so the output is byte for byte what stock `tsc` produces, like with the fork. With `--rewriteOperators` it comes from a third snapshot in which only `'use tsover'` scopes are rewritten, and the output runs without a bundler plugin.

Nothing is written to a temp directory and the compiler is never told that it is looking at different text.

**The language server** (`src/lsp.rs`) has no virtual file system, so the middleware is a proxy in front of `tsc --lsp --stdio`. It replaces document contents on `didOpen` and `didChange`, translates positions in every request and response, and remaps semantic tokens. Files with an operator scope that are not open in the editor are opened on the server by the proxy itself ("shadow documents"), because otherwise the server would read them from disk and infer the wrong types for everything they export.

**Diagnostics** (`src/diagnostics.rs`) are the last step. A bad operand pair comes back from the compiler as `Argument of type 'Vec3f' is not assignable to parameter of type 'Vec3f & NoInfer<OperatorNotApplicable<"+", Vec2f, Vec3f>>'`. The middleware recognises the marker type and reports what the fork would have:

```
errors.ts(5,10): error TS2365: Operator '+' cannot be applied to types 'Vec2f' and 'Vec3f'.
```

Hovering a rewritten operator shows the overload that was picked, `(operator) +<Vec2f, Vec2f>: Vec2f`.

### A dead end worth knowing about

TypeScript 7.1 also ships _content mappers_: a tsconfig entry names an external program that turns a custom file type into TypeScript and returns a span map. That would have made tsover a plugin with nothing to swap. It cannot be used here, because the compiler refuses to register a mapper for an extension that ends in a built-in one such as `.ts`.

## Parity with the fork

Tests ported from `packages/tsover/tests` live in `tests/fixtures` and run against the real compiler in `tests/e2e.rs`.

| Behaviour                                                                | Status                                                    |
| ------------------------------------------------------------------------ | --------------------------------------------------------- |
| `+ - * / ** %` and their compound assignments                            | ✅                                                        |
| `'use tsover'` and `'use gpu'` scopes, file level and function level     | ✅                                                        |
| Left operand first, then right, `Symbol.deferOperation`                  | ✅                                                        |
| Union operands, narrowing, union-constrained type parameters             | ✅                                                        |
| Branded numerics (`F32Class & number`)                                   | ✅                                                        |
| Builtin semantics for operands without overloads                         | ✅                                                        |
| Operator errors at the operator expression (`TS2365`)                    | ✅                                                        |
| `tsover-runtime/disable`, with its warning                               | ✅                                                        |
| Declarations (`.d.ts`) typed through overloads                           | ✅                                                        |
| Editor: diagnostics, hover, definitions, references, rename, completions | ✅                                                        |
| Warning for overloadable operands outside a scope                        | ⚠️ only when the compiler reports an operator error there |
| Type parameters with a non-union constraint (`T extends Vec2f`)          | ⚠️ usable as `Vec2f`, displayed as a deferred type        |
| `tsc --build`, `tsc --watch`                                             | ❌ not yet                                                |

Known gaps, in more detail:

- **Type parameters with a non-union constraint.** The patch resolved `vec * 2` for `vec: T extends Vec2f` through the constraint. A conditional type cannot do that while `T` is unknown, so the result is a deferred type. It is assignable to `Vec2f`, but hovers show `__tsover.ResultOf<...>`, and an _inferred_ return type of an exported generic function would leak that name into a `.d.ts` file. The helper declarations could take an extra non-generic overload to cover the common cases.
- **The out-of-scope warning** used to be precise because the checker knew whether an operand carries an overload. The middleware attaches it to operator errors the compiler reports on operators a directive would have changed. Asking the API for operand types would restore the original behaviour in `tsc`.
- **`--build` and `--watch`** are rejected with a message. The API has a build orchestrator and snapshot updates, so both are reachable.
- More than 12 overloads of one operator on one type are not seen. JavaScript files are not rewritten. A failing union reports its first failing pair.
- A formatter only ever sees `__tsover_add(a , b)`, so formatting skips overloaded expressions instead of mangling them.
- With `--rewriteOperators`, source map columns inside rewritten expressions are those of the rewritten text.
- The `--api` protocol is new in TypeScript 7 and may still change between releases. Only macOS has been tested.

## What this could mean for adoption

The user story this POC was built to preserve works as it does today: replace the `typescript` package and keep using `tsc` and the editor. The middleware opens a few more doors.

### Keep the swap, change what is behind it

`"typescript": "npm:tsover@..."` can stay. A release would consist of the Rust binary per platform plus a pinned dependency on the stock `@typescript/typescript-<platform>-<arch>` packages, or a copy of the executable with the lib overlay prebuilt. Supporting a new TypeScript version becomes bumping a version and running the tests, not rebasing a patch against a moving checker and recompiling a Go toolchain for six targets.

One detail matters for editors. VS Code's TypeScript extension finds the native executable from the `name` in the tsdk's `package.json`: for an unscoped name it looks in the `@typescript` scope, and it expects the binary to be called `tsc` only when the base name is `typescript`. A scoped name such as `@tsover/typescript`, with platform packages named `@tsover/typescript-<platform>-<arch>` that ship `lib/tsc`, is picked up by the stock extension with no custom extension at all. The install line stays one line: `"typescript": "npm:@tsover/typescript@^7.1"`.

### Install tsover next to TypeScript instead of in place of it

Because the compiler is untouched, tsover no longer has to _be_ the `typescript` package. This POC already works that way: it finds the stock compiler in `node_modules` and wraps it.

```jsonc
{
  "devDependencies": {
    "typescript": "^7.1.0",
    "tsover": "^1.0.0",
  },
  "scripts": {
    "typecheck": "tsover tsc --noEmit",
  },
}
```

No alias, no `overrides` / `resolutions` block that differs per package manager, no peer dependency warnings from tools that insist on a real `typescript`, and the TypeScript version is the user's choice. The editor is pointed at tsover with one setting, or by a small extension that contributes the binary. Editors configured by command (Neovim, Helix, Zed) just run `tsover lsp`.

### A bundler plugin that does not need a type checker

The current unplugin builds a TypeScript program with the patched checker to decide what to rewrite. The rewrite here is purely syntactic, so it can run per file, in parallel, with no program:

```sh
tsover transform src/math.ts
```

That fits esbuild, Rolldown, Bun, and SWC style pipelines, and `isolatedModules`. The same Rust code could be published as a native or WebAssembly plugin. The trade-off is that every overloadable operator inside a `'use tsover'` scope goes through `tsover-runtime`, including plain number arithmetic, where the typed plugin leaves primitives alone. A hybrid that asks the compiler API for operand types only when asked to optimise would give both.

A rewritten file binds the helpers it calls itself (`src/bind.rs`), so they survive tree-shaking and nothing depends on globals:

| The file                                                                                      | Gets                                                                                     |
| --------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------- |
| `.mts`, or `import`/`export` declarations, or no module syntax under Vite, Rollup or Rolldown | `import { __tsover_add } from "tsover-runtime";`                                         |
| `.cts`, or `module.exports`, `exports.x`, `require(...)`, `export =`, `import x = require()`  | `const { __tsover_add } = require("tsover-runtime");`                                    |
| No module syntax under webpack, Rspack or esbuild                                             | what webpack's module type says, else the nearest `package.json` `"type"`, else `import` |

The binding goes after a byte order mark, a hashbang, header comments (`// @ts-nocheck`, `/** @jsx h */`, licences) and the directive prologue, in front of the first statement's own JSDoc or `#__PURE__` annotation, and on an existing line, so no line moves. A file that declares a helper's name itself is reported instead of rewritten.

### No bundler plugin at all

`tsc --rewriteOperators` emits JavaScript that already calls `tsover-runtime`. Libraries can publish it, scripts and tests can run it, and nothing in the toolchain after `tsc` needs to know about tsover. `tests/e2e.rs` runs the emitted output under Node to prove the point.

### Typed fallbacks for people who cannot switch at all

The overload resolution is now ordinary TypeScript. If `tsover-runtime` exported functions typed with it, `add(a, b)` would resolve to the right overload under the stock compiler with no tooling. Teams that cannot change their compiler get a typed escape hatch, and can move to operators later.

### Worth raising upstream

Content mappers are the extension point TypeScript 7 offers for exactly this kind of tool, and they are one check away from being usable: the restriction on built-in extensions. If mappers were allowed for `.ts` behind an explicit opt-in, tsover would be a line in `tsconfig.json` that works with the stock CLI and the stock editor extension, and nothing would need swapping or proxying.
