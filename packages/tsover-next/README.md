# tsover-next

A proof of concept of tsover as **middleware around the unmodified TypeScript 7 compiler**, written in Rust.

Today tsover is a fork: `scripts/patch.ts` clones `microsoft/TypeScript`, injects code into `checker.ts` and rebuilds the compiler. That worked for the JavaScript codebase, but TypeScript 7 is a native binary, and patching and rebuilding a Go compiler for every platform and every upstream release is a much heavier commitment.

This package gets the same result without touching the compiler:

- `tsc` type-checks operator overloads, reports the fork's errors and warnings, and emits. `-p`, `-b`, `--watch` and incremental builds work.
- The language server answers in the editor as the stock one does, with working operators.
- The programmatic API (`tsc --api`, what the `typescript` package's API clients talk to) sees the files as written.
- The stock compiler binary runs unmodified, straight from `typescript@7.1` on npm.

```ts
function lerp(a: Vec2f, b: Vec2f, t: number) {
  'use tsover';
  return a * (1 - t) + b * t; // Vec2f
}
```

## Using it

Nothing changes for a user of the fork: replace the `typescript` package.

```jsonc
{
  "devDependencies": {
    "typescript": "npm:@tsover/typescript@<version>",
    "tsover-runtime": "^0.0.8",
  },
}
```

`npx tsc`, `tsc -b`, the editor and tools that import `typescript` then run tsover. This is tested from packed tarballs with npm, pnpm and yarn (`scripts/e2e.mjs`). The alias has to name `@tsover/typescript`, a scoped name: VS Code's TypeScript (Native Preview) extension derives where the native executable lives from the `name` in the tsdk's `package.json`, and with a scoped name it finds `@tsover/typescript-<platform>-<arch>/lib/tsc` with no setting and no extension of ours. Under Yarn Plug'n'Play the editor needs the Yarn SDK, as stock TypeScript does.

The packages (`npm/`, built by `scripts/pack.mjs`):

| Package                                | What it is                                                                                            |
| -------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| `@tsover/typescript`                   | The JavaScript files of `typescript@7.1.2` unchanged, with `tsc` pointing at tsover                   |
| `@tsover/typescript-<platform>-<arch>` | The `tsover` binary, installed under the name `tsc`. Depends on the stock compiler's platform package |
| `tsover`                               | The `tsover` command and the bundler plugins, for use next to a stock `typescript`                    |

Installed, the compiler is about 4 MB larger than stock `typescript@7.1.2` (38.6 MB against 34.5 MB).

### From this checkout

```sh
pnpm install --ignore-scripts
pnpm --filter tsover-runtime build
cd packages/tsover-next
pnpm run build:native

./target/release/tsover tsc -p tests/fixtures/errors   # type-check a project
./target/release/tsover tsc -b tests/fixtures/build     # a build with references
./target/release/tsover transform src.ts                # print the runtime rewrite
./target/release/tsover where                           # the compiler and lib overlay in use

pnpm run test:native   # everything, against the real compiler and language server
pnpm run test:e2e      # pack, install with npm, pnpm and yarn, run
```

Requires Rust 1.97 or newer. `tsover --help` lists the commands and environment variables.

## How it works

```
              ┌──────────────────────── tsover (Rust) ────────────────────────┐
 tsc args ───▶│ rewrite 'use tsover' / 'use gpu' scopes   map positions back  │───▶ diagnostics
 editor  ◀──▶ │ a + b  ──▶  __tsover_add(a , b , …)       rewrite diagnostics │◀──▶ files, edits
 API     ◀──▶ │                                           hide the rewrite    │◀──▶ trees, types
              └───────────────┬───────────────────────────────▲───────────────┘
                              │ JSON-RPC, MessagePack          │
                              ▼                               │
        stock `tsc --api` / `tsc --lsp`, with tsover's declarations in its libs
```

### 1. A syntactic rewrite

Inside a `'use tsover'` or `'use gpu'` scope, the six overloadable operators and their compound assignments become calls (`src/transform.rs`, built on [oxc](https://oxc.rs)). There are two rewrites of the same file.

**For the checker**, where everything added is erasable or never runs:

| Written     | What the compiler checks                                                                                                                      |
| ----------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `a + b`     | `__tsover_add(a , b , a satisfies unknown , b satisfies unknown).__tsover_add()`                                                              |
| `x = a * t` | `x = __tsover_mul(a , t , …).__tsover_mul(), x += __tsover.any` where `x` is read later; a longer form for an `x` declared with literal types |
| `o.v += b`  | `__tsover_add((o.v += __tsover.any, o.v) , b , …).__tsover_add(9, (__tsover_w) => o.v = __tsover_w)`                                          |
| `1 + 2`     | `1 + 2`: operators on literals, and constant contexts such as enum initialisers, stay as they are                                             |

The first call captures the operand types and returns an object with a single method; the second call, of that method, returns the result. The method's `this` parameter carries a report of what the stock checker would have said about the operator, so when there is something to say the receiver does not match, the compiler complains, and the middleware turns the complaint back into the stock diagnostics. The last two arguments are second views of the operands: `x satisfies unknown` gives a reference a non-generic contextual type, which makes the checker substitute a type parameter's constraint and apply narrowing, as the patch did by hand. The pieces around an assignment reproduce what the checker does for assignments: definite assignment, narrowing by assignment, the write check against a setter's type, `const` and `readonly` errors, unused-variable reports. A message that would name one of these pieces never reaches the user: what cannot be turned back into a stock diagnostic is dropped.

**For run time**, where the helpers come from `tsover-runtime`:

| Written       | What runs                                         |
| ------------- | ------------------------------------------------- |
| `a + b`       | `__tsover_add(a , b)`                             |
| `o.v += b`    | `o.v = __tsover_add(o.v , b)`                     |
| `m[i++] -= c` | a small closure that evaluates `m` and `i++` once |

The rewrite needs no type information, never adds or removes a line break, runs in linear time (64,000 lines in 0.3 s for run time, 0.7 s for the checker) and records every edit in a span map (`src/mapping.rs`) so positions translate both ways. JavaScript files are rewritten too, with JSDoc in place of `satisfies`.

Operators outside a scope are left alone. In a program that includes `tsover-runtime`, the ones whose operands could have an overload are wrapped in a probe, `__tsover.outside('+', a, b).__tsover_outside(a + b)`, which is how the fork's warning about overloads used outside a scope is reproduced.

### 2. Overload resolution in the type system

`__tsover_add` and friends are plain declarations (`src/globals.d.ts`, about 1,500 lines of conditional types). They follow the same steps as the checker patch: expand unions into the operand pairs that can occur, try the left operand's `[Symbol.operatorPlus]` signatures in order, fall back to the right operand's if there are none or the match returns `Symbol.deferOperation`, and otherwise type the operator exactly as the stock checker types the builtin one. `typeof globalThis extends { __tsover__disabled: true }` turns it all off, so `tsover-runtime/disable` keeps working.

For `tsc` and the language server the declarations are appended to `lib.es5.d.ts`. The native compiler looks for its lib files next to its own executable, so tsover keeps a private directory with a link to the stock executable and the patched lib (`src/upstream.rs`), built on first use in the user's cache directory. That makes the declarations part of every program with no `"lib": ["tsover"]` in the tsconfig; an existing entry is tolerated. The API middleware runs the stock compiler with its libs untouched instead, and keeps the declarations in a virtual file of their own that each rewritten file references.

### 3. Speaking the compiler's protocols

**`tsc`** (`src/cli.rs`, `src/build.rs`, `src/report.rs`). tsover first decides whether a program needs it at all: it does if one of its files is a `tsover-runtime` declaration or a source with a scope, or the config has the legacy lib entry. A program that does not is handed to the real stock compiler, untouched, so plain projects get stock's output, build info and speed; it is remembered as plain together with every look the compiler and tsover took at the disk to make it (files read, names resolved, directories listed, links followed, configs looked for and not found), and decided again when one of them sees something else, also after a wait for another tsover writing the same project. One that does is compiled through `tsc --api`, the interface TypeScript 7 exposes, whose snapshots accept a virtual file system layer:

1. A snapshot of the program as it is on disk says which files it has.
2. A second snapshot, with a layer that holds the rewritten text of every file with a scope, gives diagnostics and declarations.
3. JavaScript comes from the first snapshot, so it is byte for byte what stock `tsc` writes. With `--rewriteOperators` it comes from the runtime rewrite, bound to `tsover-runtime`, and runs without a bundler plugin; operators the checker resolved to the builtin one on primitives stay native.

`-b` uses the API's build orchestrator with the same layers, and writes build info marked as tsover's so a later stock or tsover run knows whose outputs it is looking at. Every watcher is tsover's own, because the stock watcher writes a change's outputs before tsover could decide whether the change needs it. It waits on the system's file events (the `notify` crate) and polls once a second as a safety net, every 200 ms where events cannot be had. It watches what the compiler looked at, lookups that failed included, and decides again on every build. After the first compilation an edit to files the program already has updates the programs the watcher holds instead of making new ones, and only the outputs whose text changed are written, as the stock watcher does. Nothing is written to a temp directory in the project, tsover never deletes a file in the user's tree, and the compiler is never told that it is looking at different text.

`@ts-expect-error` and `@ts-ignore` apply to the text as written (`src/diagnostics/directives.rs`): a file with directives and a rewrite is checked once more with its directives made plain comments, and the directives are applied to what that check reports, mapped back.

**The language server** (`src/lsp.rs`) has no virtual file system, so the middleware is a proxy in front of `tsc --lsp --stdio`. It sends rewritten documents, translates positions in every request and answer, turns edits the server makes to rewritten text back into operators or refuses them, hides the helpers, respells a helper's name the user wrote so that the server reports it as the unknown name it is without tsover (`src/unbound.rs`), and applies the directives a rewrite moved to another line itself (`src/directives.rs`), with the scanner and line rules the command line uses. A file the proxy's own poller finds changed on disk is reported to the server as an editor's watcher would. Files with a scope that are not open in the editor are opened on the server by the proxy ("shadow documents"), because otherwise the server would read them from disk and infer the wrong types for what they export.

**The API** (`src/api_server/`) is a middleware in front of `tsc --api` for programmatic clients, on both transports. A client gets the tree, text, positions, symbols and types of the file as written; nodes and names of the rewrite never show. The stock compiler behind it runs with its libs untouched; the helper declarations are a virtual file that the middleware adds to each program with a scope, answers the compiler's questions about itself, and leaves out of every list and error a client sees. `createBuildOrchestrator` refuses a build in which a project has a scope or the `tsover-runtime` declarations and points at `tsover tsc --build`, because the orchestrator writes outputs without asking anyone.

**Diagnostics** (`src/diagnostics.rs`) are the last step. A bad operand pair comes back from the compiler as a complaint about a `Report<…>` type; the middleware reports what the fork would have:

```
errors.ts(5,10): error TS2365: Operator '+' cannot be applied to types 'Vec2f' and 'Vec3f'.
```

### 4. Bundlers

`tsover transform --stdio` serves the runtime rewrite to bundler plugins (`plugin/`, built on unplugin: Vite, Rollup, Rolldown, webpack, Rspack, esbuild). The rewrite is syntactic, so it runs per file with no program, which fits esbuild-style pipelines and `isolatedModules`. A rewritten file binds the helpers it calls itself (`src/bind.rs`): an `import` in a module, a `require` in CommonJS, chosen from the file's own syntax after type stripping, then the bundler's hint, then the nearest `package.json`. The binding goes on an existing line, so no line moves. Components are rewritten in their own source, before their compiler reads it: Vue's script blocks under plugin-vue and vue-loader, found with the project's `vue/compiler-sfc`, and Svelte's under vite-plugin-svelte, found with the project's `svelte/compiler`. In a Svelte component a compound assignment stays an assignment to the user's own variable, which is what Svelte's reactivity looks for. `npm/tsover/README.md` has the details.

### A dead end worth knowing about

TypeScript 7.1 also ships _content mappers_: a tsconfig entry names an external program that turns a custom file type into TypeScript and returns a span map. That would have made tsover a plugin with nothing to swap. It cannot be used here, because the compiler refuses to register a mapper for an extension that ends in a built-in one such as `.ts`.

## Parity with the fork

The tests run against the real compiler, language server and API on Linux, macOS and Windows (`.github/workflows/native.yml`), and against the fork's own compiler where `TSOVER_FORK_TSC` points at it (`tests/parity.rs`).

| Behaviour                                                                                                           | Status                                                                 |
| ------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- |
| `+ - * / ** %` and their compound assignments                                                                       | ✅                                                                     |
| `'use tsover'` and `'use gpu'` scopes, file level and function level                                                | ✅                                                                     |
| Left operand first, then right, `Symbol.deferOperation`                                                             | ✅                                                                     |
| Union operands, narrowing, type parameters with union and non-union constraints                                     | ✅                                                                     |
| Branded numerics (`F32Class & number`)                                                                              | ✅                                                                     |
| Builtin semantics for operands without overloads, with stock's own diagnostics                                      | ✅                                                                     |
| Operator errors at the operator (`TS2365`), every failing pair of a union reported                                  | ✅                                                                     |
| `tsover-runtime/disable`, with its warning                                                                          | ✅                                                                     |
| Warning for overloaded operands outside a scope (`TS95198`, `TS95199`)                                              | ✅ in `tsc`; in the editor behind `TSOVER_PROBE_OUTSIDE=1` (see below) |
| Declarations (`.d.ts`) typed through overloads                                                                      | ✅                                                                     |
| JavaScript files with `checkJs`                                                                                     | ✅                                                                     |
| `tsc -p`, `tsc -b` with references, `--watch`, `--incremental`                                                      | ✅                                                                     |
| Source maps with `--rewriteOperators`, columns included                                                             | ✅                                                                     |
| Editor: diagnostics, hover, definitions, references, rename, completions, code actions, formatting, semantic tokens | ✅                                                                     |
| Programmatic API                                                                                                    | ✅                                                                     |

A generated corpus checks the builtin path against the stock compiler (`tests/builtins.rs`): every pair from a broad set of operand types, all six operators, plain and compound, strict and not, 55,608 cases. 556 differ, all in four known kinds: an enum member printed as the member where stock prints the enum (202), a union operand accepted pair by pair as the fork does where stock rejects the union as a whole (168), union-constrained type parameters (162), and operand types that print identically (24).

## Where it differs

- **A plain program is found out through the compiler.** On its first run, and on the first run after any change to what the compiler looked at, tsover loads the program once to see that it needs nothing and then hands it to stock, which loads it again: about twice stock's time (80 ms against 36 ms for 300 files). Unchanged, it is remembered and costs about 10 ms more than stock.
- **Cost in the checker.** A scoped file of 2,000 lines of mixed operators checks in about 80 ms against 20 ms for the same file through stock, roughly 4×. About half of that is process and API overhead, the rest is two generic calls per operator. An operand typed by a type parameter costs about 440 type instantiations per operator. A chain of 1,000 operators checks in quadratic time in the compiler (85 ms against 3 ms).
- **The out-of-scope warning in the editor is off by default.** A probe costs the server about 15 µs per probed operator whatever its types are. Operators whose operands cannot have an overload by their syntax are skipped, which keeps a file of plain numbers at its unprobed cost, but a 5,000-operator file whose operand types cannot be told from syntax goes from about 20–90 ms per diagnostics pull to 75–320 ms. `TSOVER_PROBE_OUTSIDE=1` turns it on. The syntax rule takes an annotated primitive for a primitive, so an operand narrowed to a branded primitive by a type predicate is not probed, in `tsc` either.
- **The out-of-scope warning fails a run.** As in the fork, `TS95198` and `TS95199` are warnings that count: with `noEmitOnError` nothing is emitted and the exit code is 1, otherwise it is 2. `tsc -b` exits 2 where the fork exits 1, which is what TypeScript 7's `-b` does with errors.
- **A watcher checks the whole program on every edit.** The API has no way to check or emit only the files an edit affects, as the stock watcher's builder does. From an edit to the report, on files of one line each, `tsc -p -w` takes about 30 ms against stock's 20 ms at 300 files and about 90 ms (115 ms with scopes) against 27–40 ms at 3,000. With `incremental`, and under `--build --watch`, a watcher goes through the build orchestrator, which cannot be told what changed and is renewed on every build: about 105 ms against 22 ms at 300 files and 515 ms against 52 ms at 3,000 with `incremental`, 115 ms against 57 ms and 680 ms against 400 ms under `-b -w`. A change to an imported file outside a project's root files rebuilds that project in full.
- **What a watcher publishes.** A compilation whose sources changed while it ran is neither written nor reported, and the watcher compiles again; a save that lands in the middle therefore costs the discarded compilation as well. In build mode the orchestrator writes outputs as it goes, so such a build's outputs can be on disk until the rebuild replaces them; each still comes from one version of its source, and the build is neither reported nor trusted by later ones. A `-p -w` watcher with `emitBOM` writes as it compiles and is not checked against later saves. A file written within 50 ms before a compilation starts may cost one extra compilation. The configs a build used (its own, those it extends, those of its references) are judged the same way, and a watcher reads a config only once it has held still for 30 ms, or for 250 ms while it is empty, waiting at most a second, so that one saved in place is not read before its text is back (an editor that leaves it empty for longer than that still gets a build with no options, whose outputs land beside the sources); a config save therefore reaches the report some 15–30 ms later than a source edit (about 92 ms against stock's 43 ms under `-p -w`). Started without a config, `tsc -p . -w` reports `TS5081` and keeps watching for one, where the stock watcher exits. On Windows a file replaced by an older one while the first compilation is still running, or edited with a future modification time put back, can be missed.
- **Directives in a build.** `@ts-expect-error` and `@ts-ignore` apply to the text as written, and an error a directive hid from the compiler only stops the emit as it should. In the other direction, where the directives explain away every error the compiler saw in the rewritten text, `tsc -b` and an incremental `tsc -p` print nothing, as they should, but still exit 1 and emit nothing.
- **`tsc -b` is stricter about what is up to date.** A project whose source was replaced by a file with an older modification time, or whose outputs another writer replaced, is built again, where stock goes by the times and skips it. `tsc -b --verbose` on a hundred projects takes about three times as long as the fork's (1.1 s against 0.37 s cold), because tsover builds project by project to print the status lines between them.
- **Build info.** An incremental `tsc -p` with options on the command line that `tsc -b` refuses (`--strict`, `--target`) gets no build info, because only build mode writes it and the API does not.
- **Type-level limits.** More than 24 generic signatures of one operator in front of a concrete one are not followed. A write in the right operand does not change the overload chosen for the left one (`x + (x = y, 1)`). A boxed primitive that carries an overload is treated as its primitive, as in the fork. A compound assignment whose target contains another compound assignment (`(v + (i += 2)).n += 1`) is checked on the target as written, without the overload inside it. On a receiver that is a `yield`, a property with a getter and a setter of different types is checked against the getter's. A union operand of which some pair fails gets stock's one message about the union, not the fork's message per pair. A variable declared `1 | V` that is assigned an overloaded result is `number | V` afterwards.
- **`--rewriteOperators`** leaves an operator native only where the checker resolved it to the builtin one and each operand's declared type is primitive. Operands narrowed to a primitive by control flow, and element accesses, go through the runtime, which gives the same value.
- **The helpers are globals.** Their names (`__tsover_add` …, the `__tsover` namespace) are declared in every program with a scope. Types computed from the keys of `typeof globalThis` include them. A global of the user's with one of these names is reported as a conflict (`TS2403`) where stock has no error. A helper name the user wrote by hand is reported as stock would report it (`TS2304` and its kin) by `tsc`, the editor and the API. The editor misses one destructured from the global object (`const { __tsover_add } = globalThis`), reports one the project declares itself in another file as missing (a property of that spelling too, `TS2339`), and while a file does not parse takes one used right after `(`, `,`, `[`, `{` or `<` for tsover's own. Through the API a value derived from such a name keeps the helper's type, so a declaration emitted in spite of the error names `__tsover.Helper<…>` where stock writes `any`. Editors do not offer to import the runtime's functions of the same names.
- **The API's build orchestrator** is refused for projects with scopes (use `tsover tsc --build`). Deciding that opens each project once before the build, so a client's `readFile` callback is asked once more for its files.
- **Scripts.** With `--rewriteOperators`, a file that is a script (no `import` or `export`) stays a script and calls the helpers as globals: load `tsover-runtime` first (`node --import tsover-runtime`), or make the file a module.
- **Refused by name for programs with scopes**: `--generateTrace`, `--traceResolution`, `--extendedDiagnostics`, a non-English `--locale`, `--pprofDir` while watching. The API cannot provide them. Plain programs get them from stock. `--diagnostics` prints the counts and total time the API has, without the phase timings, and is refused on the `tsc -b` command line; a config's `diagnostics` is honoured there the same way.
- **The editor.** A file with a scope that is renamed on disk while the machine is very busy can keep the types of its old text until it is opened. Text typed exactly where an operator's rewrite starts or ends that tsover cannot place (an unclosed `[`, `(` or template, a bare `?.`, a comma) has the file checked as written until it parses again, so the editor may show operator errors meanwhile. To learn whether the compiler checks a file, the proxy ends the server's text with a directive of its own; where the end of the file leaves a template, a string or JSX text open it goes by the compiler's last answer or the file's own pragmas, so an unused `@ts-expect-error` beside a rewrite can be reported differently from stock in projects that set `noCheck` or `checkJs` until the end is closed. Directives the proxy applies itself reach the server as `@xq_ignore` and `@xq_expect-error`, so a comment of the user's spelled that way is shown as the directive. References to a string literal that is also an operand's text miss the literals unless the file holds the same string in a variable without a type annotation. The proxy holds about 50 MiB for a 5,000-line file, and about 20 MiB more while it builds the answer to a references request.
- **Bundlers.** Astro frontmatter is warned about, not rewritten. Svelte is tested under Vite only, and in a Svelte component `f().x += 1` still goes through a function, which Svelte does not track. Under vue-loader, source-map columns on a rewritten line can be off. Importing `tsover-runtime` keeps all six helpers (about 1.9 KB minified), because the runtime installs its globals when it loads.
- **Windows** is tested by CI alone. A file edited in place with its size kept and its modification time put back is not seen there as changed (elsewhere the change time gives it away). On some CI machines the stock API server crashes in its own runtime during the asynchronous comparison sweep, which is then left out. The guard process that stops the compiler when tsover goes, and the esbuild plugin's path to the runtime for a project on another drive than its `node_modules`, have not been exercised beyond that.

## Speed

Measured on an M-series Mac under load from parallel builds, median of 7 runs, so compare within a row.

| Case                                                                          |                Stock |                tsover |
| ----------------------------------------------------------------------------- | -------------------: | --------------------: |
| 300 plain files, `tsc -p`, first run / unchanged                              |           36 / 22 ms |            80 / 32 ms |
| 300 plain files, `tsc -b`, first run / unchanged                              |           39 / 11 ms |            84 / 19 ms |
| 300 files with scopes, `tsc -p`, first run / unchanged                        |           38 / 22 ms |           128 / 50 ms |
| 300 files with scopes, `tsc -b`, first run / unchanged                        |           37 / 11 ms |            95 / 28 ms |
| 100 projects, one with a scope, `tsc -b`, first run / unchanged               |           68 / 21 ms |           534 / 71 ms |
| The same with `--verbose` (the fork: 363 / 131 ms)                            |           66 / 21 ms |         1087 / 205 ms |
| Watcher, `tsc -p -w`, edit to report, 300 / 3,000 plain files                 |           20 / 27 ms |            32 / 87 ms |
| API, one request                                                              |             20–50 µs |             +14–52 µs |
| Editor, 5,000 operators in a scope: diagnostics / hover / completion / rename | 3 / 0.05 / 4 / 18 ms | 28 / 0.1 / 37 / 49 ms |
| Editor, rename in a 16,000-line file                                          |                47 ms |                134 ms |

## What this could mean for adoption

The user story this POC was built to preserve works as it does today: replace the `typescript` package and keep using `tsc` and the editor. The middleware opens a few more doors.

### Keep the swap, change what is behind it

A release is the Rust binary per platform plus a pinned dependency on the stock `@typescript/typescript-<platform>-<arch>` packages. Supporting a new TypeScript version becomes bumping a version and running the tests, not rebasing a patch against a moving checker and recompiling a Go toolchain for six targets.

### Install tsover next to TypeScript instead of in place of it

Because the compiler is untouched, tsover no longer has to _be_ the `typescript` package. The `tsover` package finds the stock compiler in `node_modules` and wraps it:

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

No alias, no `overrides` / `resolutions` block that differs per package manager, no peer dependency warnings from tools that insist on a real `typescript`, and the TypeScript version is the user's choice. The editor is pointed at tsover with one setting, or by a small extension that contributes the binary. Editors configured by command (Neovim, Helix, Zed) run `tsover lsp`; `editors/neovim` has a config.

### A bundler plugin that does not need a type checker

The current unplugin builds a TypeScript program with the patched checker to decide what to rewrite. The plugins here ask a long-lived `tsover transform --stdio` for a syntactic rewrite per file. The trade-off is that every operator inside a `'use tsover'` scope goes through `tsover-runtime`, including plain number arithmetic; `tsc --rewriteOperators`, which has the types, leaves primitives native.

### No bundler plugin at all

`tsc --rewriteOperators` emits JavaScript that already calls `tsover-runtime`. Libraries can publish it, scripts and tests can run it, and nothing in the toolchain after `tsc` needs to know about tsover.

### Typed fallbacks for people who cannot switch at all

The overload resolution is now ordinary TypeScript. If `tsover-runtime` exported functions typed with it, `add(a, b)` would resolve to the right overload under the stock compiler with no tooling. Teams that cannot change their compiler get a typed escape hatch, and can move to operators later.

### Worth raising upstream

- Content mappers are the extension point TypeScript 7 offers for this kind of tool, and they are one check away from being usable: the restriction on built-in extensions. If mappers were allowed for `.ts` behind an explicit opt-in, tsover would be a line in `tsconfig.json` that works with the stock CLI and the stock editor extension, and nothing would need swapping or proxying.
- The API's build orchestrator cannot write build info or compile a root without its references, which is what keeps a scoped `tsc -p` on a project with references from being incremental.
- A way to add declarations to every program without editing a lib file would remove the lib overlay.
