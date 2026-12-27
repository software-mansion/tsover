# Native tsover for TypeScript 7

This private workspace builds `tsover` and the matching
`@tsover/tsover-<platform>-<arch>` package. Both 7.0.2 and 7.1.2 use the same
[Go checker](patch/checker/tsover.go). The compiler checks overloaded operators
and infers their declaration types. JavaScript emit keeps the operators as
written. The launcher includes the [same bundler plugin](../tsover-plugin/README.md)
as 5.x and 6.x. Use it with the matching workspace runtime for runtime dispatch.
TypeGPU handles its own `use gpu` scopes.

## Build and test

With Git, Bun, Node, npm, pnpm, tar and Go installed, run
`pnpm install --frozen-lockfile --filter tsover-mono --filter tsover...` from the
repository root. Run the commands below from `packages/tsover-go`.
The upstream modules require Go 1.26 and 1.27 respectively. Go can fetch the
appropriate toolchain when automatic toolchain selection is enabled. CI builds
each release with the Go minor used upstream. A newer local Go also works, but
set `GOTOOLCHAIN` (for example `go1.26.4` for 7.0.2) to match upstream.

```sh
bun run build:native                # 7.1.2 by default
bun scripts/patch.ts 7.0.2           # also accepts typescript/v7.0.2
bun scripts/patch.ts v7.1.2 --patch-only
bun scripts/patch.ts 7.1.2 --targets linux-x64,win32-arm64
bun scripts/patch.ts 7.0.2 --targets all
bun run test:native                 # build, pack, install and test both releases
bun run test:harness                # test timeouts and artifact cleanup, no compiler needed
```

From the repository root, `pnpm test` runs the JavaScript packages. Run
`pnpm --filter tsover-go test:native` separately to test the native compilers.

The first build fetches the pinned checkout, Go dependencies and matching
published TypeScript JS package. Each checkout lives under
`typescript-go/<version>/`. Rebuilding reads the original files from Git and
overwrites the patch targets. Unrelated Git changes in a cached checkout
stop the build so local edits cannot silently enter the compiler. To patch a
disposable clean source tree in place, set `TSOVER_GO_SOURCE_DIR` to its
repository root for a single-version invocation. Older caches upgrade in place
when their marker edits match the generated patch exactly.

Each build writes one launcher tarball and one binary tarball per selected
target to `typescript-go/<version>/built/npm/`. The default target is the host.
Use npm platform names for `--targets`. The launcher keeps the complete upstream
optional dependency list, so use `--targets all` for a complete set. Each build
first removes this version's earlier tarballs for every platform, so archives
from different builds never mix. The build verifies the npm tarball against
its pinned SHA-512 digest before extraction,
checks the npm revision against the source pin and verifies the Go target in
each executable. The native version includes
`+tsover` so switching between stock and patched compilers invalidates incremental
builds. The build compiles the shared plugin and copies its
CommonJS adapters, declarations, exports and runtime dependencies into the
launcher. It does not build the 5.x or 6.x checker. These scripts never publish.

Native CI builds Linux, macOS and Windows packages for x64 and arm64 on
Linux. The manual workflow can cross-compile every upstream target. The
installation jobs download those archives and run both releases on Linux
and macOS (x64 and arm64) and Windows (x64). To repeat locally, put the
launcher and host archives for both versions in one directory and run
`bun scripts/test.ts --packed <directory>`. This also tests installation
under the `typescript` alias and checks declarations with stock TypeScript.
Both installs load the six bundled adapters and type-check a Vite config.

The integration tests use the runtime declarations from this workspace. They
cover the six binary operators, compound assignments, union and generic operands,
right-hand and deferred dispatch, directives, disabling, declaration and JS emit,
incremental builds, CLI flags, API diagnostics and language-server hover.

## Migrating from tsover 5 or 6

Version 7 is a breaking change for anything beyond the `tsc` command. Like
TypeScript 7, it has no `tsserver` command and no classic compiler API. Editors
use `tsc --lsp --stdio`. Keep importing the plugin from `tsover/plugin/vite`
or `typescript/plugin/vite` if you installed only the alias. To keep both names,
pin `tsover` and `typescript` to the same release as shown in the
[installation guide](../../apps/tsover-docs/content/docs/index.mdx#installation).
The plugin now ignores `tsconfigPath`. Run `tsc --noEmit` separately.

## Before a release

- Run the Native compiler workflow manually with `all-platforms` enabled.
  Regular CI builds six targets and never compiles the others.
- Run the packages CI cannot execute, including Windows arm64, or decide to
  ship them untested.
- Confirm that Software Mansion controls the `@tsover` npm scope. The launcher
  runs executables from it.
- Publish every platform package before the launcher.

## Updating TypeScript

1. Add the source tag, npm `gitHead` and `dist.integrity`, module directory,
   command and library layout in [releases.ts](scripts/releases.ts). Set the
   workspace version to the desired default. Update the TypeScript and Go versions
   in `.github/workflows/native.yml` to match.
2. Run `bun run test:native`. Inspect the checkout diff and new files. The patcher checks
   anchor counts, and Go compilation catches changed checker signatures. Review
   the binary expression path even when those checks pass. An upstream change in
   evaluation order or narrowing can compile cleanly.
3. Run the affected upstream tests from the Go module directory. On 7.0.2, run
   `git submodule update --init --depth 1 _submodules/TypeScript` in the checkout
   first so the parser baseline tests run.

```sh
# typescript-go/7.0.2 or typescript-go/7.1.2/tsc
GOWORK=off go test -count=1 ./internal/bundled ./internal/checker ./internal/compiler ./internal/diagnostics ./internal/tsoptions ./internal/execute/tsctests
```

### What changed from 7.0.2 to 7.1.2

The source moved from `microsoft/typescript-go` to `microsoft/TypeScript` under
`tsc/`. The Go import prefix, binary name, library map, embedded file table,
default-library metadata and npm launcher changed. The build uses the released
launcher and API to avoid patching either repository's release tasks.

One checker access broke. The old patch indexed `globalThisSymbol.Exports`
directly. Both versions support `getGlobalSymbol`, so the checker now uses that
method. The patch caches scope and disable flags and runs after TypeScript checks
both operands. A diagnostic hook catches builtin errors during union probes so
the checker can explain the first incompatible pair without reporting every
combination. Incremental builds look up tsover diagnostics by the message keys
stored in `.tsbuildinfo`. The patch changes six existing production files and
updates the upstream snapshots that list valid libraries. The checker, diagnostic
messages and optional marker library are separate added files. No CLI, watch,
build, API or language-server code is patched.

The checker provides the `__tsover__enabled: true` global that the runtime's
`TsoverEnabled` type detects, unless `--noLib` is set. This keeps the default
file list and incremental build inputs unchanged. Existing configs that explicitly
list `tsover` in `lib` still load `lib.tsover.d.ts` once. The declaration in that
file takes precedence over the built-in marker.

### Comparison with the Rust middleware

On macOS arm64, the Go builds matched their respective stock compilers byte for
byte on CLI diagnostics and declarations for 55,608 builtin expressions per
version. To repeat the comparison, generate the two projects with
`cargo test --release --test builtins builtin_operators_match_the_stock_compiler`
in `packages/tsover-next` on `rust-ts-middleware-poc` at `ab9b1e9`. In each
`target/e2e/builtins-{strict,loose}/tsover` project, run each compiler with
`--pretty false` and distinct `--outDir` values. Compare stdout and
`corpus.d.ts`. Many expressions intentionally produce diagnostics.

On 7.1.2, Rust matched the declarations and differed from stock on 378 expressions
after sorting diagnostics within each case. The Go patch originally distributed
ordinary unions over operand pairs. It now leaves unions without an overloaded
property to the native checker. This preserves stock errors for expressions like
`1 + (value as string | number)` inside an enabled scope.

The Go approach inherits TypeScript's execution modes. Both implementations
accepted 7.1's `--disableDynamicImportExtensionRewriting`. Go also handled
`--extendedDiagnostics` on a scoped project where Rust rejected it. The tradeoff
is maintaining the source patch and distributing a compiler per platform.
Rust can use a stock binary and also implements runtime rewriting.

## Operator checking

As on 5.9 and 6.0, signatures must accept the receiver and both arguments.
Type parameters on the container are supported. Method-local generics are
skipped because their type parameters would escape into declarations. Only
a missing method or an explicit `typeof Symbol.deferOperation` return allows
dispatch to continue. A union of the sentinel and a value is ambiguous.

Independent operands of the same generic type can hold different union
members. Only repeated identifier reads such as `v + v` are correlated.
Outside a directive or with `tsover-runtime/disable`, only stock diagnostics
apply.
