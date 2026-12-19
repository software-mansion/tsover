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

Vue script blocks with `lang="ts"` are rewritten in a Vite build, where plugin-vue makes modules of them. Put `'use tsover'` at the start of `<script setup>` or of a function: Vue puts its imports in front of what `<script>` starts with, and the plugin warns about a directive there. Code that a framework compiles inside its own plugin is not rewritten, and the plugin warns about it: Vue script blocks under the Vite dev server, Svelte scripts and Astro frontmatter. The esbuild plugin loads only the modules it rewrites; another plugin that loads a module before it takes it over.

Requires Node 18.12 or newer.

To make `tsc` and the editor use tsover as well, alias `typescript` to `@tsover/typescript`. See [tsover.swmansion.com](https://tsover.swmansion.com).
