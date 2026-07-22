# tsover (TypeScript 7+)

This directory builds the native Go implementation of `tsover`. Its generated
main package is named `tsover` and starts at version 7, while this private
workspace package is named `tsover-go` so it can coexist with the TypeScript
5/6 implementation in the monorepo.

The patcher clones the matching `microsoft/typescript-go` tag, ports tsover's
type-checker changes to Go, adds `lib.tsover.d.ts`, and uses the upstream native
release machinery to produce the npm packages in
`typescript-go/built/npm/`. The output consists of:

- `tsover`: the JavaScript launcher and native compiler API;
- `@tsover/tsover-<platform>-<arch>`: the platform-specific patched compiler.

Run:

```sh
pnpm --dir packages/tsover-go build
```

Pass `--patch-only` while developing the patch itself. This applies the source
changes without installing dependencies or compiling the toolchain.

The native compiler provides the same type-checking behavior as tsover 5/6.
The existing bundler plugins remain tied to the JavaScript compiler API; native
emission, like upstream `tsc`/`tsgo`, does not rewrite operators by itself.

## Patch map

The TypeScript implementation and its Go equivalent are:

| TypeScript 5/6 patch | TypeScript 7+ Go patch |
| --- | --- |
| `src/compiler/types.ts` `NodeLinks` flags | `internal/checker/types.go` `core.Tristate` fields |
| `createTypeChecker` helpers and `checkBinaryLikeExpressionWorker` | `internal/checker/checker.go` methods plus a worker split that accepts explicit operand types |
| `diagnosticMessages.json` | generated native `internal/diagnostics/diagnostics_generated.go` messages |
| `commandLineParser.ts` library map | `internal/tsoptions/enummaps.go` `LibMap` |
| `program.ts` default-lib loading | `internal/compiler/fileloader.go` root library tasks |
| `src/lib/libs.json` and `tsover.d.ts` | `internal/bundled/libs`, `libs_generated.go`, and `embed_generated.go` |

The overload search order, control-flow narrowing, union Cartesian product,
left/right dispatch, `Symbol.deferOperation`, compound assignment validation,
`use tsover`/`use gpu` scoping, and `tsover-runtime/disable` behavior match the
existing implementation.
