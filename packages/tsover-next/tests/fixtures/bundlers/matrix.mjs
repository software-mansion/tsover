// Builds small programs with every bundler tsover has a plugin for, as ES
// modules and as CommonJS where the bundler takes CommonJS, runs each output
// under Node, and prints one JSON report on its last line:
//
//   [{ "case": "operators: webpack cjs", "ok": true, "result": { ... }, ... }, ...]
//
// `ok` says whether the output printed what the program expects, tsover
// warned exactly where the program expects it to, and, for a program that
// checks its source map, the map led back to the right place. `error` stands
// for a build or run that failed. Production settings throughout, so the
// helpers have to survive tree-shaking.
//
// Then the cases of differential.mjs, beside it: Vue and Svelte components
// compiled with and without tsover.
//
// Run from a project that has `tsover` and `tsover-runtime` installed, with
// the bundlers, @vitejs/plugin-vue and vue next to them: tests/packaging.rs
// lays one out.

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire, SourceMap } from 'node:module';
import { basename, dirname, isAbsolute, join, relative } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { pathToFileURL } from 'node:url';

const root = process.cwd();
const require = createRequire(join(root, 'package.json'));
/** A bundler installed in the project. Windows needs a URL, not a path. */
const load = (name) => import(pathToFileURL(require.resolve(name)).href);

// `Symbol.operatorPlus` is only there once tsover-runtime has run, so an
// overload works only if the helpers the rewrite binds were bundled and
// loaded. Plain numbers go through the same helpers.
const vec = `class Vec {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
  [Symbol.operatorPlus](a, b) {
    return new Vec(a.x + b.x, a.y + b.y);
  }
  [Symbol.operatorMinus](a, b) {
    return new Vec(a.x - b.x, a.y - b.y);
  }
}`;

const print = 'console.log(JSON.stringify(result));';

const operators = (exportResult) => `'use tsover';
${vec}
const sum = new Vec(1, 2) + new Vec(3, 4);
const seven = 7;
const result = { plain: seven + 2, overloaded: [sum.x, sum.y] };
${exportResult}
${print}
`;

const expected = { plain: 9, overloaded: [4, 6] };
const esmExport = 'export { result };';
const cjsExport = 'module.exports = result;';

/** The line the compound assignment and its marker are on, counted from 0. */
const compoundLine = 15;
const compound = (exportResult) => `'use tsover';
${vec}
const m = [new Vec(9, 9)];
let i = 0;
m[i++] -= new Vec(5, 3); globalThis.mark = 'after-compound';
const seven = 7;
const result = { plain: seven + 2, overloaded: [m[0].x, m[0].y], index: i };
${exportResult}
${print}
`;

const typeOnly = (exportResult) => `'use tsover';
import type { Seven } from './types';
import { type Unit } from './types';
${vec}
const sum: Unit = new Vec(1, 2) + new Vec(3, 4);
const seven: Seven = 7;
const result = { plain: seven + 2, overloaded: [sum.x, sum.y] };
${exportResult}
${print}
`;

/** A module that only computes `result`, for `main.ts` to require. */
const library = (exportResult) => operators(exportResult).replace(print, '');
const requireLibrary = `const { result } = require('./lib');\n${print}\n`;
const cjsLibrary = 'module.exports = { result };';
const importLibrary = (path) =>
  `import library from '${path}';\nconst { result } = library;\n${print}\n`;

/** \`operators\` with JSX in it, built by esbuild. */
const withJsx = (head) => `'use tsover';
${head}
${vec}
const sum = new Vec(1, 2) + new Vec(3, 4);
const seven = 7;
const result = { plain: <p>{seven + 2}</p>, overloaded: [sum.x, sum.y] };
${print}
`;

const vueMain = `import { createSSRApp, h } from 'vue';
import { renderToString } from 'vue/server-renderer';
import Widget, { Vec, plain } from './Widget.vue';

const html = await renderToString(
  createSSRApp({ render: () => h(Widget, { a: new Vec(1, 2), b: new Vec(3, 4) }) }),
);
const [x, y] = html.replace(/<[^>]*>/g, '').split(',').map(Number);
const result = { plain: plain(7), overloaded: [x, y] };
${print}
`;

/** A Vue component in TypeScript or JavaScript, whose setup may await. */
const widget = (lang, awaits) => {
  const ts = lang === 'ts';
  const type = (text) => (ts ? text : '');
  return `<script${type(' lang="ts"')}>
'use tsover';
export class Vec {
${type('  x: number;\n  y: number;\n')}  constructor(x${type(': number')}, y${type(': number')}) {
    this.x = x;
    this.y = y;
  }
  [Symbol.operatorPlus](a${type(': Vec')}, b${type(': Vec')}) {
    return new Vec(a.x + b.x, a.y + b.y);
  }
}
export function plain(seven${type(': number')}) {
  'use tsover';
  return seven + 2;
}
</script>

<script setup${type(' lang="ts"')}>
'use tsover';
const props = ${ts ? 'defineProps<{ a: Vec; b: Vec }>()' : 'defineProps({ a: Object, b: Object })'};
${awaits ? 'await Promise.resolve();\n' : ''}const sum = props.a + props.b;
</script>

<template><p>{{ sum.x }},{{ sum.y }}</p></template>
`;
};

/**
 * A Svelte component in TypeScript or JavaScript, and what renders it; with
 * attributes of its instance script, and markup in front of it.
 */
function svelteFiles(lang, attributes = '', before = '') {
  const type = (text) => (lang === 'ts' ? text : '');
  return {
    'main.ts': `import { render } from 'svelte/server';
import Widget, { plain } from './Widget.svelte';
import { Vec } from './vec';

const { body } = render(Widget, { props: { a: new Vec(1, 2), b: new Vec(3, 4) } });
const [x, y] = body.replace(/<[^>]*>/g, '').split(',').map(Number);
const result = { plain: plain(7), overloaded: [x, y] };
${print}
`,
    'vec.ts': `import 'tsover-runtime';
${vec}
export { Vec };
`,
    'Widget.svelte': `<script module${type(' lang="ts"')}>
'use tsover';
export function plain(seven${type(': number')}) {
  return seven + 2;
}
</script>

${before}<script${type(' lang="ts"')}${attributes}>
'use tsover';
let { a, b } = $props();
const sum = $derived(a + b);
</script>

<p>{sum.x},{sum.y}</p>
`,
  };
}

/** Renders `Widget.vue`, which shows a sum as a `Vec`, with the given props. */
const vueRender = (props) => `import { createSSRApp, h } from 'vue';
import { renderToString } from 'vue/server-renderer';
import Widget from './Widget.vue';
${props ? "import { Vec } from './vec';\n" : ''}
const html = await renderToString(createSSRApp({ render: () => h(Widget${props}) }));
const result = { overloaded: html.replace(/<[^>]*>/g, '').split(',').map(Number) };
${print}
`;

const vecModule = `import 'tsover-runtime';\n${vec}\nexport { Vec };\n`;

/**
 * A component whose `<script setup>`, after its directive and an import of
 * `Vec`, says `code`, and which shows `shown`, a `Vec`.
 */
const vueSetup = ({
  lang = 'ts',
  before = '',
  prologue = "'use tsover';\n",
  code,
  shown = 'sum',
}) => ({
  'main.ts': vueRender(''),
  'vec.ts': vecModule,
  'Widget.vue': `${before}<script setup${lang === 'ts' ? ' lang="ts"' : ''}>
${prologue}import { Vec } from './vec';
${code}
</script>

<template><p>{{ ${shown}.x }},{{ ${shown}.y }}</p></template>
`,
});

const vecSum = 'new Vec(1, 2) + new Vec(3, 4)';

/** `files` with the line of `main.ts` that imports `Widget` replaced. */
const importedAs = (files, line) => ({
  ...files,
  'main.ts': files['main.ts'].replace(/^import Widget(?:, \{ \w+ \})? from .*$/m, line),
});

/** A sum of plain numbers, shown as a `Vec` would be. */
const numberSum = 'const one = 1;\nconst sum = { x: one + 3, y: one + 5 };\n';

/** A Vue component with `text` in front of it and `line` in its script. */
const helperNameVue = (lang, text, line) => ({
  'main.ts': vueRender(''),
  'Widget.vue': `${text}<script setup${lang === 'ts' ? ' lang="ts"' : ''}>
'use tsover';
${numberSum}${line}</script>

<template><p>{{ sum.x }},{{ sum.y }}</p></template>
`,
});

/** The same in Svelte. */
const helperNameSvelte = (text, line) => ({
  'main.ts': `import { render } from 'svelte/server';
import Widget from './Widget.svelte';

const { body } = render(Widget);
const result = { overloaded: body.replace(/<[^>]*>/g, '').split(',').map(Number) };
${print}
`,
  'Widget.svelte': `${text}<script lang="ts">
'use tsover';
${numberSum}${line}</script>

<p>{sum.x},{sum.y}</p>
`,
});

/** The line the marker is on in `Widget.vue` of `vue-map`, counted from 0. */
const vueMarkerLine = 7;
const vueMap = (lang) => ({
  'Widget.vue': `<script setup${lang === 'ts' ? ' lang="ts"' : ''}>
'use tsover';
import { Vec } from './vec';
const props = defineProps(${lang === 'ts' ? '{ a: Object, b: Object }' : "['a', 'b']"});
const state = { v: new Vec(9, 9) };
state
  .v -= new Vec(5, 3);
globalThis.mark = 'after-compound';
const sum = props.a + props.b;
</script>

<template><p>{{ sum.x }},{{ sum.y }}</p></template>
`,
  'main.ts': vueRender(', { a: new Vec(1, 2), b: new Vec(3, 4) }'),
  'vec.ts': vecModule,
});

/** `operators` with a line after its directive that tests for CommonJS. */
const guarded = (line) => operators('').replace("'use tsover';\n", `'use tsover';\n${line}\n`);

const legacy = (loadRuntime) => `${loadRuntime}
${vec}
const sum = __tsover_add(new Vec(1, 2), new Vec(3, 4));
const seven = 7;
const result = { plain: __tsover_add(seven, 2), overloaded: [sum.x, sum.y] };
${print}
`;

/** Two entries that share a CommonJS dependency, for esbuild to split. */
const splitFiles = {
  'main.ts': importLibrary('./lib.cts'),
  'other.ts': importLibrary('./lib.cts'),
  'lib.cts': library(cjsLibrary),
};

/**
 * An esbuild plugin that leaves every bare import out of the bundle. An entry
 * point on Windows starts with a drive letter, which is no bare import.
 */
function bareExternal() {
  return {
    name: 'bare-external',
    setup(build) {
      build.onResolve({ filter: /^[^./]/ }, (args) =>
        args.kind === 'entry-point' || isAbsolute(args.path)
          ? undefined
          : { path: args.path, external: true },
      );
    },
  };
}

/** Vue's plugins: plugin-vue, and vue-loader for webpack and Rspack. */
const vuePlugins = {
  vite: async () => [(await load('@vitejs/plugin-vue')).default()],
  // webpack's minifier breaks Vue's server renderer, tsover or not.
  webpack: () => ({
    rules: [{ test: /\.vue$/, loader: 'vue-loader' }],
    plugins: [new (require('vue-loader').VueLoaderPlugin)()],
    optimization: { minimize: false },
  }),
};

/** Kinds of the `vue-macros` program. */
const vueMacros = [
  'destructure-default',
  'with-defaults',
  'runtime-default',
  'model',
  'strict-await',
  'strict-await-semicolons',
  'js-strict-await',
];

/** Kinds of the `exports` program that write through `module`. */
const moduleWrites = ['cast', 'non-null', 'paren', 'template-key', 'key', 'assign-module'];

/**
 * Each program: its kinds (a directory in a package of the given module
 * type, its files, its entry, the output `format` if not the package's,
 * esbuild options of its own, esbuild plugins to run before tsover's, more
 * entries for esbuild, and options for tsover's esbuild plugin),
 * which bundlers build which kinds (`ssr` after a kind is Vite's SSR build
 * of it), Vite options of its own, plugins of its own, what it prints, where
 * its source map must lead, and the substrings tsover's warnings must have,
 * one each.
 */
const programs = {
  operators: {
    kinds: {
      esm: { type: 'module', files: { 'main.ts': operators(esmExport) } },
      cjs: { type: 'commonjs', files: { 'main.ts': operators(cjsExport) } },
      cts: { type: 'commonjs', files: { 'main.cts': operators(cjsExport) } },
      // The extension decides over the package.
      mts: { type: 'commonjs', files: { 'main.mts': operators(esmExport) } },
    },
    builds: {
      vite: ['esm', 'esm ssr', 'mts'],
      rollup: ['esm', 'mts'],
      rolldown: ['esm', 'cjs', 'cts', 'mts'],
      esbuild: ['esm', 'cjs', 'cts', 'mts'],
      webpack: ['esm', 'cjs', 'cts', 'mts'],
      rspack: ['esm', 'cjs', 'cts', 'mts'],
    },
    expected,
  },
  // A type-only import is erased: it does not make CommonJS an ES module.
  'type-only': {
    kinds: {
      cjs: { type: 'commonjs', files: { 'main.ts': typeOnly(cjsExport), 'types.ts': types() } },
      'export=': {
        type: 'commonjs',
        files: { 'main.ts': typeOnly('export = result;'), 'types.ts': types() },
      },
    },
    builds: {
      rolldown: ['cjs', 'export='],
      esbuild: ['cjs', 'export='],
      webpack: ['cjs', 'export='],
      rspack: ['cjs', 'export='],
    },
    expected,
  },
  // Variables of the file's own named like CommonJS's do not make it
  // CommonJS: its `require` is not the one to bind the helpers with.
  locals: {
    kinds: {
      esm: {
        type: 'module',
        files: {
          'main.ts': `'use tsover';
${vec}
function require(name) {
  return { name };
}
const exports = { sep: '/' };
const module = { exports: require('local') };
exports.name = module.exports.name;
const sum = new Vec(1, 2) + new Vec(3, 4);
const seven = 7;
const result = { plain: seven + 2, overloaded: [sum.x, sum.y], local: exports.name };
${print}
`,
        },
      },
    },
    builds: {
      vite: ['esm', 'esm ssr'],
      rollup: ['esm'],
      rolldown: ['esm'],
      esbuild: ['esm'],
      webpack: ['esm'],
      rspack: ['esm'],
    },
    expected: { ...expected, local: 'local' },
  },
  // Any use of the `exports` object makes CommonJS, and so does
  // `module.exports` behind an ambient declaration, which only types it, or
  // after an import that stripping erases. In a package that does not say
  // its module type, so only the file's syntax tells.
  exports: {
    kinds: {
      computed: {
        format: 'cjs',
        files: { 'main.ts': requireLibrary, 'lib.ts': library("exports['result'] = result;") },
      },
      assign: {
        format: 'cjs',
        files: {
          'main.ts': requireLibrary,
          'lib.ts': library('Object.assign(exports, { result });'),
        },
      },
      ambient: {
        format: 'cjs',
        files: {
          'main.ts': requireLibrary,
          'lib.ts': library(
            'declare const module: { exports: unknown };\nmodule.exports = { result };',
          ),
        },
      },
      'empty-import': {
        format: 'cjs',
        files: {
          'main.ts': requireLibrary,
          'lib.ts': library("import {} from './types';\nmodule.exports = { result };"),
          'types.ts': types(),
        },
      },
      // Writes through `module` however it is spelled.
      ...Object.fromEntries(
        Object.entries({
          cast: '(module as any).exports = { result };',
          'non-null': 'module!.exports = { result };',
          paren: '(module).exports = { result };',
          'template-key': 'module[`exports`] = { result };',
          key: "const key = 'exports';\nmodule[key] = { result };",
          'assign-module': 'Object.assign(module, { exports: { result } });',
        }).map(([kind, write]) => [
          kind,
          { format: 'cjs', files: { 'main.ts': requireLibrary, 'lib.ts': library(write) } },
        ]),
      ),
    },
    builds: {
      rolldown: ['computed', 'assign', 'ambient', 'empty-import'],
      esbuild: ['computed', 'assign', 'ambient', 'empty-import'],
      webpack: ['computed', 'assign', 'ambient', 'empty-import', ...moduleWrites],
      rspack: ['computed', 'assign', 'ambient', 'empty-import', ...moduleWrites],
    },
    expected,
  },
  // A file that tests for CommonJS, however it spells the test, or that
  // reads `module.hot`, is not CommonJS: the module runs as an ES module,
  // where there is no `require`.
  guard: {
    kinds: {
      esm: {
        type: 'module',
        files: { 'main.ts': guarded("if (typeof require !== 'undefined') require('node:path');") },
      },
      paren: {
        type: 'module',
        files: {
          'main.ts': guarded("if (typeof (require) !== 'undefined') require('node:path');"),
        },
      },
      exports: {
        type: 'module',
        files: { 'main.ts': guarded("if (typeof exports === 'object') exports.loaded = true;") },
      },
      umd: {
        type: 'module',
        files: {
          'main.ts': guarded(`(function (factory) {
  if (typeof module === 'object' && module.exports) module.exports = factory();
  else globalThis.umd = factory();
})(() => 1);`),
        },
      },
      try: {
        type: 'module',
        files: { 'main.ts': guarded("try {\n  require('node:path');\n} catch {}") },
      },
      // webpack's and Vite's hot module API, which ES modules have too.
      hot: {
        type: 'module',
        files: {
          'main.ts': guarded(
            "if (typeof window !== 'undefined' && module.hot) module.hot.accept();",
          ),
        },
      },
    },
    builds: {
      vite: ['esm ssr', 'paren ssr', 'exports ssr', 'umd ssr', 'try ssr', 'hot ssr'],
      rollup: ['esm', 'paren', 'exports', 'umd', 'try', 'hot'],
      webpack: ['esm', 'paren', 'exports', 'umd', 'try', 'hot'],
    },
    // As when it is installed from the registry rather than linked.
    vite: { ssr: { external: ['tsover-runtime'] } },
    expected,
  },
  // esbuild writing an ES module from a CommonJS package, with the runtime
  // left to be imported: a file without module syntax of its own takes the
  // output's module kind, or `require` would be esbuild's shim, which throws.
  'esm-output': {
    kinds: {
      plain: {
        type: 'commonjs',
        files: { 'main.ts': operators('') },
        format: 'esm',
        esbuild: { external: ['tsover-runtime'] },
      },
      'classic-jsx': {
        type: 'commonjs',
        files: {
          'main.tsx': withJsx("import { h } from './factory';"),
          'factory.ts':
            'export const h = (tag: string, props: unknown, child: unknown) => child;\n',
        },
        format: 'esm',
        esbuild: { external: ['tsover-runtime'], jsxFactory: 'h' },
      },
      'automatic-jsx': {
        type: 'commonjs',
        files: {
          'main.tsx': withJsx(''),
          'node_modules/jsx-demo/package.json': '{ "type": "module" }\n',
          'node_modules/jsx-demo/jsx-runtime.js':
            'export const jsx = (tag, props) => props.children;\n',
        },
        format: 'esm',
        esbuild: {
          external: ['tsover-runtime'],
          jsx: 'automatic',
          jsxImportSource: 'jsx-demo',
        },
      },
      'await-using': {
        type: 'commonjs',
        files: {
          'main.ts': operators('await using held = { async [Symbol.asyncDispose]() {} };'),
        },
        format: 'esm',
        esbuild: { external: ['tsover-runtime'] },
      },
      // A CommonJS dependency of an ES module, by its extension or its
      // package, and a file compiled on its own.
      cts: {
        type: 'module',
        files: { 'main.ts': importLibrary('./lib.cts'), 'lib.cts': library(cjsLibrary) },
        format: 'esm',
        esbuild: { external: ['tsover-runtime'] },
      },
      cjs: {
        type: 'module',
        files: { 'main.ts': importLibrary('./lib.cjs'), 'lib.cjs': library(cjsLibrary) },
        format: 'esm',
        esbuild: { external: ['tsover-runtime'] },
        tsover: { include: ['**/*.ts', '**/*.cjs'] },
      },
      'commonjs-package': {
        type: 'commonjs',
        files: { 'main.mts': importLibrary('./lib.ts'), 'lib.ts': library(cjsLibrary) },
        format: 'esm',
        esbuild: { external: ['tsover-runtime'] },
      },
      unbundled: {
        type: 'commonjs',
        files: { 'main.ts': operators('') },
        format: 'esm',
        esbuild: { bundle: false },
      },
      // The runtime left out by `packages`, or by a plugin before tsover's
      // that leaves out every bare import, in one bundle or split across
      // two entries; and CommonJS output after such a plugin.
      packages: {
        type: 'module',
        files: { 'main.ts': importLibrary('./lib.cts'), 'lib.cts': library(cjsLibrary) },
        format: 'esm',
        esbuild: { packages: 'external' },
      },
      'bare-first': {
        type: 'module',
        files: { 'main.ts': importLibrary('./lib.cts'), 'lib.cts': library(cjsLibrary) },
        format: 'esm',
        before: () => [bareExternal()],
      },
      split: {
        type: 'module',
        files: splitFiles,
        format: 'esm',
        esbuild: { external: ['tsover-runtime'], splitting: true },
        entries: ['other.ts'],
      },
      'bare-first-split': {
        type: 'module',
        files: splitFiles,
        format: 'esm',
        esbuild: { splitting: true },
        entries: ['other.ts'],
        before: () => [bareExternal()],
      },
      'bare-first-cjs': {
        type: 'module',
        files: { 'main.ts': importLibrary('./lib.cts'), 'lib.cts': library(cjsLibrary) },
        format: 'cjs',
        before: () => [bareExternal()],
      },
    },
    builds: {
      esbuild: [
        'plain',
        'classic-jsx',
        'automatic-jsx',
        'await-using',
        'cts',
        'cjs',
        'commonjs-package',
        'unbundled',
        'packages',
        'bare-first',
        'split',
        'bare-first-split',
        'bare-first-cjs',
      ],
    },
    expected,
  },
  // Code compiled by the older fork calls the helpers as globals, which
  // importing tsover-runtime for its side effects installs.
  legacy: {
    kinds: {
      esm: { type: 'module', files: { 'main.ts': legacy("import 'tsover-runtime';") } },
      cjs: { type: 'commonjs', files: { 'main.ts': legacy("require('tsover-runtime');") } },
    },
    builds: {
      vite: ['esm'],
      rollup: ['esm'],
      rolldown: ['esm', 'cjs'],
      esbuild: ['esm', 'cjs'],
      webpack: ['esm', 'cjs'],
      rspack: ['esm', 'cjs'],
    },
    expected,
  },
  // A compound assignment whose target has side effects becomes an
  // immediately invoked arrow function. Built with source maps, between a
  // plugin that runs before tsover and one after it, each of which adds a
  // line; the marker after it must map back to where it was written.
  compound: {
    kinds: {
      esm: { type: 'module', files: { 'main.ts': compound(esmExport) } },
      cjs: { type: 'commonjs', files: { 'main.ts': compound(cjsExport) } },
    },
    builds: {
      vite: ['esm', 'esm ssr'],
      rollup: ['esm'],
      rolldown: ['esm', 'cjs'],
      esbuild: ['esm', 'cjs'],
      webpack: ['esm', 'cjs'],
      rspack: ['esm', 'cjs'],
    },
    sourceMap: { marker: 'after-compound', line: compoundLine },
    expected: { ...expected, index: 1 },
  },
  // tsover does not parse a byte order mark followed by a hashbang, and
  // warns instead. These bundlers drop the byte order mark before plugins
  // see the code, so it is rewritten; esbuild and Rolldown do not build such
  // a file at all.
  bom: {
    kinds: {
      esm: {
        type: 'module',
        files: { 'main.ts': `\ufeff#!/usr/bin/env node\n${operators(esmExport)}` },
      },
    },
    builds: { vite: ['esm'], rollup: ['esm'], webpack: ['esm'], rspack: ['esm'] },
    expected,
  },
  // A `'use tsover'` that is not a directive gets a warning, which every
  // bundler shows.
  stray: {
    kinds: {
      esm: {
        type: 'module',
        files: {
          'main.ts': `const seven = 7;
'use tsover';
const result = { plain: seven + 2 };
${print}
`,
        },
      },
    },
    builds: {
      vite: ['esm'],
      rollup: ['esm'],
      rolldown: ['esm'],
      esbuild: ['esm'],
      webpack: ['esm'],
      rspack: ['esm'],
    },
    expected: { plain: 9 },
    warnings: ['not at the start of its file or function'],
  },
  // An import with a query is another plugin's to load, even of a file
  // tsover would rewrite.
  raw: {
    kinds: {
      esm: {
        type: 'module',
        files: {
          'main.ts': `import text from './asset.ts?raw';
const result = { raw: text.includes('a + b') };
${print}
`,
          'asset.ts': "'use tsover';\nexport const c = a + b;\n",
        },
      },
    },
    builds: { vite: ['esm'], esbuild: ['esm'] },
    plugins: { esbuild: () => [rawPlugin()] },
    expected: { raw: true },
  },
  // Script blocks of a Vue component. plugin-vue makes a module of
  // TypeScript ones in a build (`Widget.vue?vue&type=script&setup=true&lang.ts`),
  // which tsover rewrites, and compiles JavaScript ones into the component,
  // which tsover rewrites in its source. Where Vue puts `<script setup>`
  // in the same module, a directive at the top of `<script>` is not one,
  // and tsover says so; a top-level `await` in `<script setup>` makes the
  // compiler put code of its own in front of its directive, which still is.
  vue: {
    kinds: {
      ts: { type: 'module', files: { 'main.ts': vueMain, 'Widget.vue': widget('ts', false) } },
      'ts-await': {
        type: 'module',
        files: { 'main.ts': vueMain, 'Widget.vue': widget('ts', true) },
      },
      js: { type: 'module', files: { 'main.ts': vueMain, 'Widget.vue': widget('js', true) } },
    },
    builds: {
      vite: ['ts ssr', 'ts-await ssr', 'js ssr'],
      webpack: ['ts', 'ts-await', 'js'],
      rspack: ['ts', 'ts-await', 'js'],
    },
    plugins: vuePlugins,
    expected,
    warnings: ['at the start of `<script setup>` or of a function'],
  },
  // Code that Vue's compiler moves out of `setup()`: the arguments of its
  // macros, which go to the component's options. They are rewritten in the
  // component's source, where they are in the directive's scope. And a
  // directive behind another, before a top-level `await`.
  // A component imported with a query of the project's own, as
  // `import.meta.glob` adds one, is the component all the same. The first
  // two in JavaScript, which plugin-vue compiles into the component.
  'vue-query': {
    kinds: {
      glob: {
        type: 'module',
        files: importedAs(
          vueSetup({ lang: 'js', code: `const sum = ${vecSum};` }),
          "const [Widget] = Object.values(import.meta.glob('./*.vue', { eager: true, import: 'default', query: '?page' }));",
        ),
      },
      direct: {
        type: 'module',
        files: importedAs(
          vueSetup({ lang: 'js', code: `const sum = ${vecSum};` }),
          "import Widget from './Widget.vue?page';",
        ),
      },
      // A prop default, which only a rewrite of the source takes in.
      'destructure-default': {
        type: 'module',
        files: importedAs(
          vueSetup({ code: `const { sum = ${vecSum} } = defineProps<{ sum?: object }>();` }),
          "import Widget from './Widget.vue?page';",
        ),
      },
    },
    builds: {
      vite: ['glob ssr', 'direct ssr', 'destructure-default ssr'],
      webpack: ['direct', 'destructure-default'],
      rspack: ['direct', 'destructure-default'],
    },
    plugins: vuePlugins,
    expected: { overloaded: [4, 6] },
  },
  'vue-macros': {
    kinds: {
      'destructure-default': {
        type: 'module',
        files: vueSetup({ code: `const { sum = ${vecSum} } = defineProps<{ sum?: object }>();` }),
      },
      'with-defaults': {
        type: 'module',
        files: vueSetup({
          code: `const props = withDefaults(defineProps<{ sum?: object }>(), { sum: () => ${vecSum} });`,
          shown: 'props.sum',
        }),
      },
      'runtime-default': {
        type: 'module',
        files: vueSetup({
          code: `const props = defineProps({ sum: { type: Object, default: () => ${vecSum} } });`,
          shown: 'props.sum',
        }),
      },
      model: {
        type: 'module',
        files: vueSetup({ code: `const sum = defineModel<object>({ default: () => ${vecSum} });` }),
      },
      'strict-await': {
        type: 'module',
        files: vueSetup({
          prologue: "'use strict';\n'use tsover';\n",
          code: `await Promise.resolve();\nconst sum = ${vecSum};`,
        }),
      },
      'strict-await-semicolons': {
        type: 'module',
        files: vueSetup({
          prologue: "'use strict'; 'use tsover';\n",
          code: `await Promise.resolve();\nconst sum = ${vecSum};`,
        }),
      },
      'js-strict-await': {
        type: 'module',
        files: vueSetup({
          lang: 'js',
          prologue: "'use strict';\n'use tsover';\n",
          code: `await Promise.resolve();\nconst sum = ${vecSum};`,
        }),
      },
    },
    builds: {
      vite: vueMacros.map((kind) => `${kind} ssr`),
      webpack: vueMacros,
      rspack: vueMacros,
    },
    plugins: vuePlugins,
    expected: { overloaded: [4, 6] },
  },
  // A component's source map, through its compiler: the line after a
  // compound assignment over several lines maps back to itself.
  'vue-map': {
    kinds: {
      ts: { type: 'module', files: vueMap('ts') },
      js: { type: 'module', files: vueMap('js') },
    },
    builds: { vite: ['ts ssr', 'js ssr'], webpack: ['ts', 'js'], rspack: ['ts', 'js'] },
    plugins: vuePlugins,
    sourceMap: { marker: 'after-compound', line: vueMarkerLine, file: 'Widget.vue', shift: false },
    expected: { overloaded: [4, 6] },
  },
  // Vue's compiler names a component twice in a block's map on Windows, once
  // with each kind of slash. A loader after vue-loader does that everywhere.
  'vue-map-twice': {
    kinds: { js: { type: 'module', files: vueMap('js') } },
    builds: { webpack: ['js'], rspack: ['js'] },
    plugins: {
      webpack: () => {
        const own = vuePlugins.webpack();
        const twice = { resourceQuery: /type=script/, use: [join(root, 'twice-loader.cjs')] };
        return { ...own, rules: [twice, ...own.rules] };
      },
    },
    sourceMap: { marker: 'after-compound', line: vueMarkerLine, file: 'Widget.vue', shift: false },
    expected: { overloaded: [4, 6] },
  },
  // A helper's name in a component that is no call of it, in a comment or a
  // string, does not stand for the helper's import. Nothing else loads the
  // runtime, whose helpers would otherwise be globals.
  'helper-name': {
    kinds: {
      'vue-comment': { type: 'module', files: helperNameVue('js', '<!-- __tsover_add -->\n', '') },
      'vue-string': {
        type: 'module',
        files: helperNameVue('js', '', "globalThis.helper = '__tsover_add';\n"),
      },
      'vue-ts-comment': {
        type: 'module',
        files: helperNameVue('ts', '<!-- __tsover_add -->\n', ''),
      },
      'svelte-comment': {
        type: 'module',
        files: helperNameSvelte('<!-- __tsover_add -->\n', ''),
      },
      'svelte-string': {
        type: 'module',
        files: helperNameSvelte('', "globalThis.helper = '__tsover_add';\n"),
      },
    },
    builds: {
      vite: [
        'vue-comment ssr',
        'vue-string ssr',
        'vue-ts-comment ssr',
        'svelte-comment ssr',
        'svelte-string ssr',
      ],
      webpack: ['vue-comment', 'vue-string', 'vue-ts-comment'],
      rspack: ['vue-comment', 'vue-string', 'vue-ts-comment'],
    },
    plugins: {
      vite: async () => [
        ...(await vuePlugins.vite()),
        (await load('@sveltejs/vite-plugin-svelte')).svelte(),
      ],
      webpack: vuePlugins.webpack,
    },
    expected: { overloaded: [4, 6] },
  },
  // A Svelte component's scripts, which vite-plugin-svelte compiles into
  // the component from its source: tsover rewrites them there, also behind
  // a generic constraint with a `>` in it.
  svelte: {
    kinds: {
      ts: { type: 'module', files: svelteFiles('ts') },
      js: { type: 'module', files: svelteFiles('js') },
      generic: {
        type: 'module',
        files: svelteFiles('ts', ' generics="T extends Record<string, unknown>"'),
      },
      'generic-arrow': {
        type: 'module',
        files: svelteFiles('ts', " generics='T extends () => number'"),
      },
      // Markup that shows a `<script>` tag as text, which the render then
      // leaves out.
      markup: {
        type: 'module',
        files: (({ 'main.ts': main, ...files }) => ({
          ...files,
          'main.ts': main.replace(
            'body.replace(',
            "body.replace(/<code>.*?<\\/code>/g, '').replace(",
          ),
        }))(svelteFiles('ts', '', "<code>{'<script>'}</code>\n")),
      },
      query: {
        type: 'module',
        files: importedAs(
          svelteFiles('ts'),
          "import Widget, { plain } from './Widget.svelte?page';",
        ),
      },
    },
    builds: {
      vite: ['ts ssr', 'js ssr', 'generic ssr', 'generic-arrow ssr', 'markup ssr', 'query ssr'],
    },
    plugins: { vite: async () => [(await load('@sveltejs/vite-plugin-svelte')).svelte()] },
    expected,
  },
};

function types() {
  return 'export type Seven = number;\nexport interface Unit {\n  x: number;\n  y: number;\n}\n';
}

/** An esbuild plugin that loads `?raw` imports as their text. */
function rawPlugin() {
  return {
    name: 'raw',
    setup(build) {
      build.onLoad({ filter: /.*/ }, (args) =>
        args.suffix === '?raw'
          ? { contents: `export default ${JSON.stringify(readFileSync(args.path, 'utf8'))};` }
          : undefined,
      );
    },
  };
}

/**
 * `code` with a comment line in front, and a source map back to `code` that
 * maps every character, so that a bundler composing it loses no column. A
 * comment keeps a directive in front of every statement a directive.
 * Self-contained: the webpack loader below is made of its source.
 */
function shift(code, file) {
  const digits = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  const vlq = (number) => {
    let rest = number < 0 ? (-number << 1) | 1 : number << 1;
    let text = '';
    do {
      let digit = rest & 31;
      rest >>>= 5;
      if (rest) {
        digit |= 32;
      }
      text += digits[digit];
    } while (rest);
    return text;
  };
  let mappings = '';
  let previous = { line: 0, column: 0 };
  code.split('\n').forEach((text, line) => {
    mappings += ';';
    for (let column = 0; column < text.length; column += 1) {
      const segment = column === 0 ? [0, 0, line - previous.line, -previous.column] : [1, 0, 0, 1];
      mappings += (column === 0 ? '' : ',') + segment.map(vlq).join('');
      previous = { line, column };
    }
  });
  return {
    code: `/* shifted */\n${code}`,
    map: { version: 3, sources: [file], sourcesContent: [code], names: [], mappings },
  };
}

/** Source files of a program's kind. */
const kindDir = (program, kind) => join(root, program, kind.replace(/\W+/g, '-'));

function writeSources() {
  for (const [name, program] of Object.entries(programs)) {
    for (const [kind, { type, files }] of Object.entries(program.kinds)) {
      const dir = kindDir(name, kind);
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, 'package.json'), JSON.stringify({ type }));
      for (const [file, code] of Object.entries(files)) {
        mkdirSync(dirname(join(dir, file)), { recursive: true });
        writeFileSync(join(dir, file), code);
      }
    }
  }
  writeFileSync(
    join(root, 'shift-loader.cjs'),
    `const shift = ${shift.toString()};
module.exports = function (code) {
  const { code: shifted, map } = shift(code, this.resourcePath);
  this.callback(null, shifted, map);
};
`,
  );
  writeFileSync(
    join(root, 'twice-loader.cjs'),
    `module.exports = function (code, map) {
  const one = typeof map === 'string' ? JSON.parse(map) : map;
  if (one?.sources?.length !== 1) {
    return this.callback(null, code, map);
  }
  const [source] = one.sources;
  const other = source.includes('/') ? source.replaceAll('/', '\\\\') : source.replaceAll('\\\\', '/');
  this.callback(null, code, {
    ...one,
    sources: [source, other],
    sourcesContent: [one.sourcesContent[0], one.sourcesContent[0]],
  });
};
`,
  );
  // TypeScript syntax is for a later loader to strip, as in a real build.
  // This one composes its map with the one the module arrives with.
  writeFileSync(
    join(root, 'strip-loader.cjs'),
    `const esbuild = require('esbuild');
const remapping = require('@jridgewell/remapping');
module.exports = function (code, map) {
  const done = this.async();
  esbuild.transform(code, { loader: 'ts', sourcemap: 'external', sourcefile: this.resourcePath }).then(
    (result) => {
      const own = JSON.parse(result.map);
      const before = typeof map === 'string' ? JSON.parse(map) : map;
      done(null, result.code, before ? remapping([own, before], () => null) : own);
    },
    done,
  );
};
`,
  );
}

/** The entry of a program's kind. */
function entry(program, kind) {
  const files = Object.keys(programs[program].kinds[kind].files);
  return join(
    kindDir(program, kind),
    files.find((file) => file.startsWith('main.')),
  );
}

/** Whether a kind builds to CommonJS: its `format`, or else its package's. */
function isCommonJs(program, kind) {
  const { format, type } = programs[program].kinds[kind];
  return format ? format === 'cjs' : type === 'commonjs' && !entry(program, kind).endsWith('.mts');
}

/** A fresh output directory inside the project, so bare imports resolve. */
function outDir(name) {
  const dir = join(root, 'out', name.replace(/\W+/g, '-'));
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  return dir;
}

/** Runs a bundle and reads what it printed. */
function runBundle(file) {
  const ran = spawnSync(process.execPath, [file], { cwd: root, encoding: 'utf8' });
  const last = ran.stdout.trim().split('\n').pop();
  if (ran.status !== 0 || !last) {
    throw new Error(`${file} exited with ${ran.status}:\n${ran.stdout}${ran.stderr}`);
  }
  return JSON.parse(last);
}

/**
 * Where the marker in a bundle maps back to: `ok`, or what went wrong. It
 * must be on the line it was written on, in the file it was written in (the
 * entry, unless the program says), at the statement it starts or the string
 * itself.
 */
function mapsBack(file, program, kind) {
  const {
    marker,
    line,
    file: written = basename(entry(program, kind)),
  } = programs[program].sourceMap;
  const bundle = readFileSync(file, 'utf8').split('\n');
  const generatedLine = bundle.findIndex((text) => text.includes(marker));
  const generatedColumn = bundle[generatedLine].indexOf(marker) - 1;
  const map = JSON.parse(readFileSync(`${file}.map`, 'utf8'));
  const found = new SourceMap(map).findEntry(generatedLine, generatedColumn);
  const source = join(kindDir(program, kind), written)
    .replaceAll('\\', '/')
    .split('/')
    .slice(-3)
    .join('/');
  const text = programs[program].kinds[kind].files[written].split('\n')[line];
  const columns = [text.indexOf('globalThis'), text.indexOf(`'${marker}'`)];
  const at = `${found.originalSource}:${found.originalLine}:${found.originalColumn}`;
  if (!found.originalSource?.replaceAll('\\', '/').endsWith(source)) {
    return `maps to ${at}, not ${source}`;
  }
  if (
    found.originalLine !== line ||
    found.originalColumn < columns[0] ||
    found.originalColumn > columns[1]
  ) {
    return `maps to ${at}, not ${line}:${columns.join('-')}`;
  }
  return 'ok';
}

const plugin = (name) => require(`tsover/plugin/${name}`);

/** Whether a program's map goes through plugins that each add a line. */
const shifts = (program) =>
  programs[program].sourceMap && programs[program].sourceMap.shift !== false;

/** Plugins for Vite, Rollup and Rolldown that add a line before and after tsover. */
function shifting(program) {
  if (!shifts(program)) {
    return { before: [], after: [] };
  }
  const own = (id) => /\.[cm]?ts$/.test(id) && id.includes(program);
  return {
    before: [
      {
        name: 'before',
        enforce: 'pre',
        transform: (code, id) => (own(id) ? shift(code, id) : null),
      },
    ],
    after: [{ name: 'after', transform: (code, id) => (own(id) ? shift(code, id) : null) }],
  };
}

/** Collects the warnings tsover's plugin gives a Rollup-like bundler. */
function rollupLogs(warnings) {
  return (level, log) => {
    if (level === 'warn' && log.plugin === 'tsover') {
      warnings.push(log.message);
    }
  };
}

/**
 * Each bundler: what it is installed as, and how it builds a program's kind
 * into `dir`. Returns the bundle and tsover's warnings.
 */
const bundlers = {
  vite: {
    module: 'vite',
    async build(program, kind, ssr, dir) {
      const { build } = await load('vite');
      const { before, after } = shifting(program);
      const extra = (await programs[program].plugins?.vite?.()) ?? [];
      const warnings = [];
      const output = await build({
        configFile: false,
        root,
        logLevel: 'silent',
        plugins: [...before, plugin('vite')(), ...extra, ...after],
        ...programs[program].vite,
        build: {
          ssr: ssr ? entry(program, kind) : false,
          sourcemap: Boolean(programs[program].sourceMap),
          rollupOptions: {
            input: entry(program, kind),
            onLog: rollupLogs(warnings),
          },
          write: false,
        },
      });
      const [{ output: chunks }] = Array.isArray(output) ? output : [output];
      const chunk = chunks.find((candidate) => candidate.type === 'chunk' && candidate.isEntry);
      const file = join(dir, 'bundle.mjs');
      writeFileSync(file, chunk.code);
      if (chunk.map) {
        writeFileSync(`${file}.map`, JSON.stringify(chunk.map));
      }
      return { file, warnings };
    },
  },
  rollup: {
    module: 'rollup',
    async build(program, kind, _ssr, dir) {
      const { rollup } = await load('rollup');
      const { before, after } = shifting(program);
      const warnings = [];
      const bundle = await rollup({
        input: entry(program, kind),
        onLog: rollupLogs(warnings),
        plugins: [...before, plugin('rollup')(), ...after],
      });
      const file = join(dir, 'bundle.mjs');
      await bundle.write({ file, format: 'es', sourcemap: Boolean(programs[program].sourceMap) });
      await bundle.close();
      return { file, warnings };
    },
  },
  rolldown: {
    module: 'rolldown',
    async build(program, kind, _ssr, dir) {
      const { rolldown } = await load('rolldown');
      const { before, after } = shifting(program);
      const warnings = [];
      const bundle = await rolldown({
        input: entry(program, kind),
        platform: 'node',
        onLog: rollupLogs(warnings),
        plugins: [...before, plugin('rolldown')(), ...after],
      });
      const cjs = isCommonJs(program, kind);
      const file = join(dir, cjs ? 'bundle.cjs' : 'bundle.mjs');
      await bundle.write({
        file,
        format: cjs ? 'cjs' : 'esm',
        minify: true,
        sourcemap: Boolean(programs[program].sourceMap),
      });
      await bundle.close();
      return { file, warnings };
    },
  },
  esbuild: {
    module: 'esbuild',
    async build(program, kind, _ssr, dir) {
      const esbuild = require('esbuild');
      const cjs = isCommonJs(program, kind);
      const own = programs[program].kinds[kind];
      const extension = cjs ? '.cjs' : '.mjs';
      // Split, each entry is a file of the output directory, by its name.
      const file = join(dir, own.esbuild?.splitting ? `main${extension}` : `bundle${extension}`);
      const output = own.esbuild?.splitting
        ? { outdir: dir, entryNames: '[name]', outExtension: { '.js': extension } }
        : { outfile: file };
      // esbuild has no transform step, so no plugin can run before or after
      // tsover on the same module; one before it may resolve what it imports.
      const result = await esbuild.build({
        entryPoints: [
          entry(program, kind),
          ...(own.entries ?? []).map((name) => join(kindDir(program, kind), name)),
        ],
        bundle: true,
        platform: 'node',
        format: cjs ? 'cjs' : 'esm',
        minify: true,
        sourcemap: Boolean(programs[program].sourceMap),
        ...output,
        logLevel: 'silent',
        plugins: [
          ...(own.before?.() ?? []),
          plugin('esbuild')(own.tsover),
          ...(programs[program].plugins?.esbuild?.() ?? []),
        ],
        ...own.esbuild,
      });
      const warnings = result.warnings
        .filter((warning) => warning.pluginName === 'tsover')
        .map((warning) => warning.text);
      return { file, warnings };
    },
  },
  webpack: {
    module: 'webpack',
    build: (program, kind, _ssr, dir) =>
      webpackLike(require('webpack'), plugin('webpack'), program, kind, dir),
  },
  rspack: {
    module: '@rspack/core',
    build: (program, kind, _ssr, dir) =>
      webpackLike(require('@rspack/core').rspack, plugin('rspack'), program, kind, dir),
  },
};

/**
 * What tsover's loaders were given and gave back in the last webpack or
 * Rspack build of a program with a source map, for the report of a map that
 * leads to the wrong place.
 */
let loaderTrace = [];

/** A text's length, a short digest of it, and whether it has a carriage return. */
const digest = (text) =>
  typeof text === 'string'
    ? `${text.length}:${createHash('sha1').update(text).digest('hex').slice(0, 8)}${text.includes('\r') ? ':cr' : ''}`
    : String(text);

/** The sources of a map (an object, or JSON text) and digests of their contents. */
function mapDigest(map) {
  if (map === undefined || map === null || map === '') {
    return null;
  }
  const { sources, sourcesContent } = typeof map === 'string' ? JSON.parse(map) : map;
  return { sources, contents: sourcesContent?.map(digest) };
}

/**
 * A plugin, to go after tsover's, that records every call of tsover's
 * loaders in {@link loaderTrace}.
 */
function tracing() {
  const traced = new Map();
  const trace = (options, stage) => {
    if (!traced.has(options)) {
      traced.set(options, {
        async transform(code, id, map, ...rest) {
          const result = await options.transform(code, id, map, ...rest);
          loaderTrace.push({
            stage,
            id: relative(root, id),
            code: digest(code),
            map: mapDigest(map),
            made: result && { code: digest(result.code), map: mapDigest(result.map) },
          });
          return result;
        },
      });
    }
    return traced.get(options);
  };
  return {
    apply(compiler) {
      for (const rule of compiler.options.module.rules) {
        if (typeof rule.use === 'function' && rule.enforce) {
          const { use, enforce } = rule;
          rule.use = (data) =>
            use(data).map((used) => ({ ...used, options: trace(used.options, enforce) }));
        }
      }
    },
  };
}

function webpackLike(compile, tsover, program, kind, dir) {
  const sourceMap = Boolean(programs[program].sourceMap);
  loaderTrace = [];
  const own = programs[program].plugins?.webpack?.();
  const scripts = /\.[cm]?ts$/;
  const config = {
    mode: 'production',
    target: 'node',
    context: root,
    entry: entry(program, kind),
    output: { path: dir, filename: 'bundle.cjs', library: { type: 'commonjs2' } },
    devtool: sourceMap ? 'source-map' : false,
    optimization: own?.optimization,
    resolve: { extensions: ['.ts', '.js'] },
    module: {
      rules: [
        // Pre loaders run in reverse order of their rules, and tsover's
        // rule comes first, so this runs before it.
        ...(shifts(program)
          ? [{ test: scripts, enforce: 'pre', use: [join(root, 'shift-loader.cjs')] }]
          : []),
        { test: scripts, use: [join(root, 'strip-loader.cjs')] },
        ...(own?.rules ?? []),
      ],
    },
    plugins: [tsover(), ...(sourceMap ? [tracing()] : []), ...(own?.plugins ?? [])],
  };
  return new Promise((resolve, reject) => {
    compile(config, (error, stats) => {
      if (error) {
        reject(error);
      } else if (stats.hasErrors()) {
        reject(new Error(stats.toString({ all: false, errors: true })));
      } else {
        const warnings = stats
          .toJson({ all: false, warnings: true })
          .warnings.map((warning) => warning.message)
          .filter((message) => message.includes('[tsover]'));
        resolve({ file: join(dir, 'bundle.cjs'), warnings });
      }
    });
  });
}

function installed(name) {
  try {
    require.resolve(`${name}/package.json`);
    return true;
  } catch {
    return false;
  }
}

/** Whether `warnings` are exactly one of each expected warning. */
function warnedAsExpected(warnings, texts = []) {
  return (
    warnings.length === texts.length &&
    texts.every((text) => warnings.some((warning) => warning.includes(text)))
  );
}

writeSources();
const report = [];
for (const [name, program] of Object.entries(programs)) {
  for (const [bundlerName, variants] of Object.entries(program.builds)) {
    const bundler = bundlers[bundlerName];
    for (const variant of variants) {
      const [kind, ssr] = variant.split(' ');
      const label = `${name}: ${bundlerName} ${variant}`;
      if (!installed(bundler.module)) {
        report.push({ case: label, error: `${bundler.module} is not installed` });
        continue;
      }
      try {
        const { file, warnings } = await bundler.build(name, kind, ssr === 'ssr', outDir(label));
        const result = runBundle(file);
        const sourceMap = program.sourceMap ? mapsBack(file, name, kind) : undefined;
        const ok =
          isDeepStrictEqual(result, program.expected) &&
          warnedAsExpected(warnings, program.warnings) &&
          (sourceMap === undefined || sourceMap === 'ok');
        const loaders =
          sourceMap !== undefined &&
          sourceMap !== 'ok' &&
          ['webpack', 'rspack'].includes(bundlerName)
            ? loaderTrace
            : undefined;
        report.push({ case: label, ok, result, warnings, sourceMap, loaders });
      } catch (error) {
        report.push({ case: label, error: String(error?.stack ?? error).slice(0, 2000) });
      }
    }
  }
}
const { differential } = await import(pathToFileURL(join(root, 'differential.mjs')).href);
report.push(...(await differential(root)));
console.log(JSON.stringify(report));
