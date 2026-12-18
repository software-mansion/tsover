# tsover

Operator overloading for TypeScript: the `tsover` command and bundler plugins.

```sh
tsover tsc -p .            # type-check and emit, like tsc
tsover lsp                 # language server, for editors configured by command
tsover transform file.ts   # print the file with operators rewritten
```

```ts
// vite.config.ts
import tsover from 'tsover/plugin/vite';

export default { plugins: [tsover()] };
```

Plugins: `tsover/plugin/vite`, `/rollup`, `/rolldown`, `/esbuild`, `/webpack`, `/rspack`.

A rewritten file imports the functions its operators become from `tsover-runtime` (0.0.8 or newer), with `import` or, in CommonJS, `require`, so the project needs it as a dependency. Relative `include` and `exclude` patterns are resolved against the working directory. The options type is `TsOverPluginOptions`:

```ts
import type { TsOverPluginOptions } from 'tsover/plugin/options';
```

Requires Node 18.12 or newer.

To make `tsc` and the editor use tsover as well, alias `typescript` to `@tsover/typescript`. See [tsover.swmansion.com](https://tsover.swmansion.com).
