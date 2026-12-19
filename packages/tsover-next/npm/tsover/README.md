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

Vue components are rewritten with @vitejs/plugin-vue in Vite builds and under its dev server, and with vue-loader in webpack and Rspack. Every script block with a `'use tsover'` is rewritten in the component's source before the compiler reads it, using the project's `vue/compiler-sfc`. That is where the arguments of `<script setup>`'s macros (prop defaults, `withDefaults`, `defineModel`, `defineEmits`) are still in the directive's scope: the compiler moves them out of `setup()` into the component's options. A block that plugin-vue makes a module of (`lang="ts"` in a build, `lang="tsx"`) is rewritten again as that module, which only takes in what the first rewrite left. Source maps lead back to the component as written, through the compiler's own map. For a prop default in a build, plugin-vue's map points at the start of the block, with or without tsover. Put `'use tsover'` at the start of `<script setup>` or of a function, after any other directives such as `'use strict'`. At the top of `<script>` it is a directive only in a component without `<script setup>`, and the plugin warns otherwise. Where plugin-vue compiles the template into `<script setup>` (a build of a TypeScript component), the directive takes in the template's expressions too; elsewhere it does not, so do not rely on operators in templates. A component imported with a query of the project's own (`./View.vue?page`, or `import.meta.glob` with a `query`) is rewritten as well; the frameworks' requests for one block of it, and `raw`, `url` and `inline` imports, are not.

Svelte scripts are rewritten in the component's source too, each as a module of its own, including one with a `generics` attribute (tested with vite-plugin-svelte). The scripts are found with the project's `svelte/compiler`, so a `<script>` written as text in the markup is not taken for one. Where it cannot be loaded, or cannot parse the component, the plugin reads the markup itself, skipping comments, strings and `{…}` expressions, and warns if it could not read to the end. A compound assignment such as `data.stats.count += 2` or `$store.a.b -= 1` stays an assignment to the same target, so Svelte sees it and updates the page. A computed key that may not give the same value twice, as in `rows[next()].v *= 2`, is evaluated once, and the assignment is made to the target with that key in its place. A target that does not start at a variable or `this` (`f().x += 1`) is assigned through a function, which Svelte does not see. Astro frontmatter is not rewritten, and the plugin warns about it: Astro compiles it inside its own plugin.

The esbuild plugin loads only the modules it rewrites; another plugin that loads a module before it takes it over. When esbuild bundles into an ES module, every rewritten module, CommonJS ones too, gets the helpers through a module shipped in `tsover` that imports them, because esbuild's ES output cannot `require` a package left external. It is imported by a path relative to the module, so this holds when another plugin before tsover's leaves bare imports external. Without bundling, a module binds them the way the output `format` says, if it is set.

`tsover tsc --rewriteOperators` binds the helpers with an `import` or `require` only in a module. A script, a file with no `import` or `export` (with `module: "ESNext"`, or `"NodeNext"` and `moduleDetection: "auto"`), gets calls to helpers it does not bind, and throws `ReferenceError: __tsover_add is not defined`. Run it with `node --import tsover-runtime`, which installs the helpers as globals, or make it a module with `export {};`. The bundler plugins always bind the helpers.

Requires Node 18.12 or newer.

To make `tsc` and the editor use tsover as well, alias `typescript` to `@tsover/typescript`. See [tsover.swmansion.com](https://tsover.swmansion.com).
