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

To make `tsc` and the editor use tsover as well, alias `typescript` to `@tsover/typescript`. See [tsover.swmansion.com](https://tsover.swmansion.com).
