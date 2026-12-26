# unplugin-tsover

The same bundler plugin handles `'use tsover'` on tsover 5.x, 6.x and 7.x.
Run the checker separately for diagnostics and declarations. Run the plugin
on the original TypeScript, before other tools erase types or lower operators
such as `**` to `Math.pow`.

## Trying the workspace build

The package is private pending release. Use the workspace build of
`tsover-runtime` in the application. Published `0.0.7` lacks the named
helpers the plugin imports.

```sh
pnpm --filter unplugin-tsover... run build
pnpm --filter unplugin-tsover test
```

For Vite, add the plugin to the main configuration. If you use module workers,
also register it in `worker.plugins` for production builds.

```ts
import { defineConfig } from 'vite';
import tsover from 'unplugin-tsover/vite';

export default defineConfig({
  plugins: [tsover()],
  worker: { plugins: () => [tsover()] },
});
```

Use the equivalent `/rollup`, `/rolldown`, `/esbuild`, `/webpack` or `/rspack`
entry point for other bundlers. Use `transform(source, filename)` from
`unplugin-tsover` for direct access to the code and source map. It returns
`null` for unchanged inputs.

- File and function directives enable `+`, `-`, `*`, `/`, `%`, `**` and their
  compound assignments. Nested scopes inherit the directive. `'use gpu'`
  scopes are left to TypeGPU. Enum initializers are skipped to
  preserve constant expressions. Move overloaded arithmetic outside the enum.
- The plugin reads the source supplied by the bundler. It has no project,
  compiler or tsconfig dependency. Omit the plugin when using
  `tsover-runtime/disable`.
- Numeric literals, unary `+`, arithmetic on known numbers and simple numeric
  loops stay native. Addition also accepts primitive strings. The plugin checks
  local initializers and writes, including closures. It falls back to runtime
  dispatch for uncertain operands, including parameters, property reads and
  values known only from annotations. Even fully optimized modules import
  the runtime for its symbol and global helper installation.
- `root` defaults to the current directory. `include` and `exclude` accept a
  glob or an array of globs. Defaults cover TS, TSX, MTS and CTS files outside
  `node_modules`. Declaration files, virtual IDs and query requests are skipped,
  except for Vite's `worker_file` requests. In Vite dev, workers need
  `{ type: 'module' }` because classic workers cannot import the runtime.

## Migrating from the compiler plugin

The 5.x and 6.x builds still expose `tsover/plugin/vite` and the other
adapters. If you installed the compiler under the `typescript` alias, use
`typescript/plugin/vite`. These paths bundle the same implementation.
Use just one plugin per build. For 7.x use `unplugin-tsover/vite` directly.

- `tsconfigPath` is ignored by compatibility adapters. Filter files with
  `root`, `include` and `exclude`. Run `tsc --noEmit` to check your project.
- A value typed as `unknown` or `any` can still have an operator at runtime.
  Use template literals such as `` `value = ${x}` `` for formatting.
  With `'value = ' + x`, an object's addition overload can run.
- In CommonJS on Node 24, use `require('unplugin-tsover/webpack').default`.
  The compatibility adapters still return a callable factory from `require`.

## Benchmarks

After building both packages, run `pnpm --filter unplugin-tsover bench` for
Node or `pnpm --filter unplugin-tsover exec bun scripts/bench.mjs` for Bun.
The benchmark bundles the transformed module with esbuild and reports median
time per iteration for scalars and vectors with one or eight distinct classes.
Compare several fresh processes on the same machine and engine version.
