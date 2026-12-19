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

Vue components are rewritten with @vitejs/plugin-vue in Vite builds and under its dev server, and with vue-loader in webpack and Rspack. A script block that plugin-vue makes a module of (`lang="ts"` in a build, `lang="tsx"`) is rewritten as that module. One it compiles into the component (no `lang`, and `lang="ts"` under the dev server), and every block under vue-loader, is rewritten in the component's source, which takes the project's `vue/compiler-sfc`. vue-loader does not compose source maps, so under it a rewritten block's map points into the rewritten component: lines are right, but columns on a line with a rewritten operator are not. Put `'use tsover'` at the start of `<script setup>` or of a function. At the top of `<script>` it is a directive only in a component without `<script setup>`, and the plugin warns otherwise. Where plugin-vue compiles the template into `<script setup>` (a build of a TypeScript component), the directive takes in the template's expressions too; elsewhere it does not, so do not rely on operators in templates. Svelte scripts are rewritten in the component's source too, each as a module of its own (tested with vite-plugin-svelte). Astro frontmatter is not rewritten, and the plugin warns about it: Astro compiles it inside its own plugin. The esbuild plugin loads only the modules it rewrites; another plugin that loads a module before it takes it over.

Requires Node 18.12 or newer.

To make `tsc` and the editor use tsover as well, alias `typescript` to `@tsover/typescript`. See [tsover.swmansion.com](https://tsover.swmansion.com).
