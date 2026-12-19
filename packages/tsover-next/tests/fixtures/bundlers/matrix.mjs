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
// Run from a project that has `tsover` and `tsover-runtime` installed, with
// the bundlers, @vitejs/plugin-vue and vue next to them: tests/packaging.rs
// lays one out.

import { spawnSync } from 'node:child_process';
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire, SourceMap } from 'node:module';
import { dirname, join } from 'node:path';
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

/** A Svelte component in TypeScript or JavaScript, and what renders it. */
function svelteFiles(lang) {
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

<script${type(' lang="ts"')}>
'use tsover';
let { a, b } = $props();
const sum = $derived(a + b);
</script>

<p>{sum.x},{sum.y}</p>
`,
  };
}

const legacy = (loadRuntime) => `${loadRuntime}
${vec}
const sum = __tsover_add(new Vec(1, 2), new Vec(3, 4));
const seven = 7;
const result = { plain: __tsover_add(seven, 2), overloaded: [sum.x, sum.y] };
${print}
`;

/**
 * Each program: its kinds (a directory in a package of the given module
 * type, its files, its entry, the output `format` if not the package's, and
 * esbuild options of its own), which bundlers build which kinds (`ssr`
 * after a kind is Vite's SSR build of it), Vite options of its own, what it
 * prints, and the substrings tsover's warnings must have, one each.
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
    },
    builds: {
      rolldown: ['computed', 'assign', 'ambient', 'empty-import'],
      esbuild: ['computed', 'assign', 'ambient', 'empty-import'],
      webpack: ['computed', 'assign', 'ambient', 'empty-import'],
      rspack: ['computed', 'assign', 'ambient', 'empty-import'],
    },
    expected,
  },
  // A `require` the file tests for first is not CommonJS: the module runs
  // as an ES module, where there is no `require`.
  guard: {
    kinds: {
      esm: {
        type: 'module',
        files: {
          'main.ts': operators('').replace(
            "'use tsover';\n",
            "'use tsover';\nif (typeof require !== 'undefined') require('node:path');\n",
          ),
        },
      },
    },
    builds: { vite: ['esm ssr'], rollup: ['esm'], webpack: ['esm'] },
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
    },
    builds: { esbuild: ['plain', 'classic-jsx', 'automatic-jsx', 'await-using'] },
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
    plugins: {
      vite: async () => [(await load('@vitejs/plugin-vue')).default()],
      // webpack's minifier breaks Vue's server renderer, tsover or not.
      webpack: () => ({
        rules: [{ test: /\.vue$/, loader: 'vue-loader' }],
        plugins: [new (require('vue-loader').VueLoaderPlugin)()],
        optimization: { minimize: false },
      }),
    },
    expected,
    warnings: ['at the start of `<script setup>` or of a function'],
  },
  // A Svelte component's scripts, which vite-plugin-svelte compiles into
  // the component from its source: tsover rewrites them there.
  svelte: {
    kinds: {
      ts: { type: 'module', files: svelteFiles('ts') },
      js: { type: 'module', files: svelteFiles('js') },
    },
    builds: { vite: ['ts ssr', 'js ssr'] },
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
 * must be on the line it was written on, at the statement it starts or the
 * string itself.
 */
function mapsBack(file, program, kind) {
  const { marker, line } = programs[program].sourceMap;
  const bundle = readFileSync(file, 'utf8').split('\n');
  const generatedLine = bundle.findIndex((text) => text.includes(marker));
  const generatedColumn = bundle[generatedLine].indexOf(marker) - 1;
  const map = JSON.parse(readFileSync(`${file}.map`, 'utf8'));
  const found = new SourceMap(map).findEntry(generatedLine, generatedColumn);
  const source = entry(program, kind).replaceAll('\\', '/').split('/').slice(-3).join('/');
  const written = Object.values(programs[program].kinds[kind].files)[0].split('\n')[line];
  const columns = [written.indexOf('globalThis'), written.indexOf(`'${marker}'`)];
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

/** Plugins for Vite, Rollup and Rolldown that add a line before and after tsover. */
function shifting(program) {
  if (!programs[program].sourceMap) {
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
      const file = join(dir, cjs ? 'bundle.cjs' : 'bundle.mjs');
      // esbuild has no transform step, so no plugin can run before or after
      // tsover on the same module.
      const result = await esbuild.build({
        entryPoints: [entry(program, kind)],
        bundle: true,
        platform: 'node',
        format: cjs ? 'cjs' : 'esm',
        minify: true,
        sourcemap: Boolean(programs[program].sourceMap),
        outfile: file,
        logLevel: 'silent',
        plugins: [plugin('esbuild')(), ...(programs[program].plugins?.esbuild?.() ?? [])],
        ...programs[program].kinds[kind].esbuild,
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

function webpackLike(compile, tsover, program, kind, dir) {
  const sourceMap = Boolean(programs[program].sourceMap);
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
        ...(sourceMap
          ? [{ test: scripts, enforce: 'pre', use: [join(root, 'shift-loader.cjs')] }]
          : []),
        { test: scripts, use: [join(root, 'strip-loader.cjs')] },
        ...(own?.rules ?? []),
      ],
    },
    plugins: [tsover(), ...(own?.plugins ?? [])],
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
        report.push({ case: label, ok, result, warnings, sourceMap });
      } catch (error) {
        report.push({ case: label, error: String(error?.stack ?? error).slice(0, 2000) });
      }
    }
  }
}
console.log(JSON.stringify(report));
