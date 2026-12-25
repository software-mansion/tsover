# unplugin-tsover

A syntax-only bundler transform for `'use tsover'`. It runs before TypeScript
syntax is stripped. The native checker checks your source and emits types.
The plugin handles runtime dispatch. Running `tsc` alone leaves operators intact.

This package is private while the Go port is in development. Use the workspace
version of `tsover-runtime`, which provides named helper exports. Build and
test both packages from the workspace root.

```sh
pnpm --filter unplugin-tsover... run build
pnpm --filter unplugin-tsover test
```

For Vite, add the plugin once.

```ts
import { defineConfig } from 'vite';
import tsover from 'unplugin-tsover/vite';

export default defineConfig({ plugins: [tsover()] });
```

Use the equivalent `/rollup`, `/rolldown`, `/esbuild`, `/webpack` or `/rspack`
entry point for other bundlers. Use `transform(source, filename)` from
`unplugin-tsover` for direct access to the code and source map. It returns
`null` for unchanged inputs.

- File and function directives enable `+`, `-`, `*`, `/`, `%`, `**` and their
  compound assignments. Nested scopes inherit the directive. `'use gpu'`
  scopes are left to TypeGPU. Enum initializers stay constant expressions.
- The plugin reads the source supplied by the bundler. It has no project,
  compiler or tsconfig dependency. Omit the plugin when using
  `tsover-runtime/disable`. It rewrites ordinary arithmetic in enabled scopes
  too, so use narrow directives where runtime overhead matters.
- `root` defaults to the current directory. `include` and `exclude` accept a
  glob or an array of globs. Defaults cover TS, TSX, MTS and CTS files outside
  `node_modules`. Declaration files, virtual IDs and query requests are skipped.
