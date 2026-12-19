// Compiles Vue and Svelte components with and without tsover, where no
// operand has an overload, and checks that they render the same and export
// the same values: in SSR and client builds, under the dev server for both,
// and through vue-loader. The components use every construct their compilers
// treat specially, so a rewrite that moves code out of a directive's scope,
// or breaks what the compiler expects, shows as a difference.
//
// matrix.mjs runs it, from the same project, and adds its cases to its
// report: `ok` is true when both outputs are the same and every component
// with a `'use tsover'` was rewritten.

import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { basename, dirname, join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { pathToFileURL } from 'node:url';

const values = "export const base = Number('5');\nexport const word = String('w');\n";

const vueFiles = {
  'values.ts': values,
  // Defaults by destructuring, which the compiler hoists into the
  // component's options, out of `setup()`.
  'Props.vue': `<script setup lang="ts">
'use tsover';
import { base, word } from './values';
const { count = base + 2, label = word + '!' } = defineProps<{ count?: number; label?: string }>();
const doubled = count * 2 - 1;
</script>
<template><p>{{ count }}|{{ label }}|{{ doubled }}|{{ count % 3 }}|{{ label + count }}</p></template>
`,
  'WithDefaults.vue': `<script setup lang="ts">
'use tsover';
import { base, word } from './values';
const props = withDefaults(defineProps<{ n?: number; s?: string }>(), {
  n: base * 3,
  s: () => word + base,
});
</script>
<template><p>{{ props.n + 1 }}|{{ props.s }}</p></template>
`,
  'Model.vue': `<script setup lang="ts">
'use tsover';
import { base } from './values';
const model = defineModel<number>({ default: base ** 2 });
const emit = defineEmits({ change: (value: number) => value - 1 >= 0 });
const next = model.value + 1;
emit('change', next - 2);
</script>
<template><p>{{ model }}|{{ next }}</p></template>
`,
  'Generic.vue': `<script setup lang="ts" generic="T extends Record<string, unknown>">
'use tsover';
import { base } from './values';
const props = defineProps<{ item?: T }>();
const size = Object.keys(props.item ?? {}).length + base;
</script>
<template><p>{{ size }}|{{ size / 2 }}</p></template>
`,
  // A top-level await, behind another directive.
  'Await.vue': `<script setup lang="ts">
'use strict';
'use tsover';
import { base } from './values';
const v = await Promise.resolve(base);
const total = v ** 2 % 7;
</script>
<template><p>{{ total }}|{{ v - total }}</p></template>
`,
  'Two.vue': `<script lang="ts">
export function twice(n: number) {
  'use tsover';
  return n * 2 + 1;
}
export const named = 'x' + String(1);
</script>

<script setup lang="ts">
'use tsover';
import { base } from './values';
const t = twice(base) - 3;
</script>
<template><p>{{ t }}|{{ named }}</p></template>
`,
  'Plain.vue': `<script setup>
'use tsover';
import { base } from './values';
const props = defineProps({ n: { type: Number, default: base + 1 } });
const shown = props.n * 10 + 'px';
</script>
<template><p>{{ shown }}</p></template>
`,
  'app.ts': `import { h, Suspense } from 'vue';
import Props from './Props.vue';
import WithDefaults from './WithDefaults.vue';
import Model from './Model.vue';
import Generic from './Generic.vue';
import Await from './Await.vue';
import Two, { twice, named } from './Two.vue';
import Plain from './Plain.vue';

export const App = {
  render: () =>
    h(Suspense, null, {
      default: () =>
        h('div', [
          h(Props),
          h(Props, { count: 7, label: 'q' }),
          h(WithDefaults),
          h(Model),
          h(Generic, { item: { a: 1 } }),
          h(Await),
          h(Two),
          h(Plain),
        ]),
    }),
};
export const exported = { twice: twice(5), named };
`,
  'render-ssr.ts': `import { createSSRApp } from 'vue';
import { renderToString } from 'vue/server-renderer';
import { App, exported } from './app';
export async function run() {
  return { html: await renderToString(createSSRApp(App)), exported };
}
`,
  'render-client.ts': `import { createApp, nextTick } from 'vue';
import { App, exported } from './app';
export async function run() {
  const target = document.createElement('div');
  createApp(App).mount(target);
  // Until the component that awaits has resolved.
  for (let i = 0; i < 10; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 5));
    await nextTick();
  }
  return { html: target.innerHTML, exported };
}
`,
};

const svelteFiles = {
  'values.ts': values,
  'Runes.svelte': `<script module lang="ts">
'use tsover';
import { base } from './values';
export const doubled = base * 2;
</script>

<script lang="ts" generics="T extends Record<string, unknown>">
'use tsover';
import { word } from './values';
let { n = base + 1, item }: { n?: number; item?: T } = $props();
let count = $state(n * 2);
const label = $derived(word + count);
</script>

<p>{label}|{count + 1}|{n % 4}|{Object.keys(item ?? {}).length - 1}</p>
`,
  'Legacy.svelte': `<script>
'use tsover';
import { base } from './values';
export let k = base - 1;
$: sq = k ** 2;
</script>

<p>{sq}|{k + 'x'}</p>
`,
  'Module.svelte': `<script module>
'use tsover';
export function f(a) {
  return a * 3 + 1;
}
</script>

<p>{f(2)}</p>
`,
  // Svelte tells what changed by the assignments it sees: compound
  // assignments to members of objects, arrays and stores, with keys that
  // read the same twice and keys that do not, have to update the page.
  'Counter.svelte': `<script>
'use tsover';
import { writable } from 'svelte/store';
import { base } from './values';
let data = { stats: { count: base } };
let list = [1, base + 3];
let rows = [{ v: 1 }, { v: 2 }];
let calls = 0;
const store = writable({ a: { b: 1 } });
const next = () => calls++;
function bump() {
  data.stats.count += 2;
  list[list.length - 1] += 2;
  rows[next()].v *= 10;
  $store.a.b += 1;
}
</script>

<button on:click={bump}>{data.stats.count}|{list[1]}|{rows[0].v}|{rows[1].v}|{$store.a.b}</button>
`,
  'Deep.svelte': `<script module>
'use tsover';
export const shared = $state({ hits: { n: 0 } });
export function hit() {
  shared.hits.n += 1;
}
</script>

<script>
'use tsover';
let { start = 2 } = $props();
let s = $state({ n: { m: 1 } });
let total = $state(start);
function bump() {
  s.n.m += 1;
  total *= 3;
  hit();
}
</script>

<button onclick={bump}>{s.n.m}|{total}|{shared.hits.n}</button>
`,
  'Root.svelte': `<script lang="ts">
import Runes from './Runes.svelte';
import Legacy from './Legacy.svelte';
import Module from './Module.svelte';
import Counter from './Counter.svelte';
import Deep from './Deep.svelte';
</script>

<Runes /><Runes n={7} item={{ a: 1 }} /><Legacy /><Legacy k={3} /><Module /><Counter /><Deep />
`,
  'app.ts': `export { default as Root } from './Root.svelte';
import { doubled } from './Runes.svelte';
import { f } from './Module.svelte';
export const exported = { doubled, f: f(4) };
`,
  'render-ssr.ts': `import { render } from 'svelte/server';
import { Root, exported } from './app';
export async function run() {
  return { html: render(Root).body, exported };
}
`,
  'render-client.ts': `import { mount, flushSync } from 'svelte';
import { Root, exported } from './app';
export async function run() {
  const target = document.createElement('div');
  mount(Root, { target });
  flushSync();
  const html = target.innerHTML;
  for (const button of target.querySelectorAll('button')) {
    button.click();
  }
  flushSync();
  return { html, clicked: target.innerHTML, exported };
}
`,
};

/** Makes happy-dom's window the global scope, for a client build to run in. */
const domSetup = `import { Window } from 'happy-dom';
const window = new Window();
for (const key of Object.getOwnPropertyNames(window)) {
  if (!(key in globalThis)) {
    try {
      globalThis[key] = window[key];
    } catch {}
  }
}
globalThis.window = window;
globalThis.document = window.document;
`;

/** Module hooks that import from a dev server over HTTP, as a browser does. */
const httpHooks = `export async function resolve(specifier, context, next) {
  if (/^https?:/.test(specifier)) {
    return { url: specifier, shortCircuit: true };
  }
  if (context.parentURL?.startsWith('http') && /^[./]/.test(specifier)) {
    return { url: new URL(specifier, context.parentURL).href, shortCircuit: true };
  }
  return next(specifier, context);
}
export async function load(url, context, next) {
  if (!url.startsWith('http')) {
    return next(url, context);
  }
  const response = await fetch(url);
  const source = await response.text();
  if (!response.ok) {
    throw new Error(\`\${url}: \${response.status} \${source.slice(0, 300)}\`);
  }
  return { format: 'module', source, shortCircuit: true };
}
`;

export async function differential(root) {
  const require = createRequire(join(root, 'package.json'));
  const load = (name) => import(pathToFileURL(require.resolve(name)).href);
  const tsover = (name) => require(`tsover/plugin/${name}`);
  const dom = join(root, 'dom.mjs');
  const hooks = join(root, 'http-hooks.mjs');
  writeFileSync(dom, domSetup);
  writeFileSync(hooks, httpHooks);

  const frameworks = {
    vue: { files: vueFiles, vite: async () => [(await load('@vitejs/plugin-vue')).default()] },
    svelte: {
      files: svelteFiles,
      vite: async () => [(await load('@sveltejs/vite-plugin-svelte')).svelte()],
    },
  };

  /** The components of a framework that have a `'use tsover'`. */
  const scoped = (name) =>
    Object.entries(frameworks[name].files)
      .filter(([file, code]) => /\.(vue|svelte)$/.test(file) && code.includes('use tsover'))
      .map(([file]) => file);

  /** A Vite plugin that notes the components whose compiled code calls a helper. */
  const noting = (seen) => ({
    name: 'note-rewrites',
    enforce: 'post',
    transform(code, id) {
      if (code.includes('__tsover_')) {
        seen.add(basename(id.split('?')[0]));
      }
      return null;
    },
  });

  /** The same for webpack, from each module's code as its loaders left it. */
  const notingModules = (seen) => ({
    apply(compiler) {
      compiler.hooks.compilation.tap('note-rewrites', (compilation) =>
        compilation.hooks.succeedModule.tap('note-rewrites', (module) => {
          const code = module.originalSource?.()?.source();
          if (module.resource && String(code).includes('__tsover_')) {
            seen.add(basename(module.resource.split('?')[0]));
          }
        }),
      );
    },
  });

  /** A fresh copy of a framework's files, with an entry that prints a render. */
  function write(name, dir, env) {
    rmSync(dir, { recursive: true, force: true });
    for (const [file, code] of Object.entries(frameworks[name].files)) {
      mkdirSync(dirname(join(dir, file)), { recursive: true });
      writeFileSync(join(dir, file), code);
    }
    writeFileSync(join(dir, 'package.json'), '{ "type": "module" }\n');
    writeFileSync(
      join(dir, 'main.ts'),
      `import { run } from './render-${env}';\nconsole.log(JSON.stringify(await run()));\n`,
    );
  }

  /** Runs a build and reads what it printed; a client build in a DOM. */
  function runFile(file, client) {
    const args = client ? ['--import', pathToFileURL(dom).href, file] : [file];
    const ran = spawnSync(process.execPath, args, { cwd: root, encoding: 'utf8' });
    const last = ran.stdout.trim().split('\n').pop();
    if (ran.status !== 0 || !last) {
      throw new Error(`${file} exited with ${ran.status}:\n${ran.stdout}${ran.stderr}`);
    }
    return JSON.parse(last);
  }

  async function viteBuild(name, dir, env, on) {
    const { build } = await load('vite');
    const seen = new Set();
    const entry = join(dir, 'main.ts');
    const output = await build({
      configFile: false,
      root: dir,
      logLevel: 'silent',
      mode: 'production',
      plugins: [
        ...(on ? [tsover('vite')()] : []),
        ...(await frameworks[name].vite()),
        noting(seen),
      ],
      build: {
        ssr: env === 'ssr' ? entry : false,
        target: 'esnext',
        write: false,
        rollupOptions: { input: entry },
      },
    });
    const [{ output: chunks }] = Array.isArray(output) ? output : [output];
    const file = join(dir, `bundle-${on}.mjs`);
    writeFileSync(file, chunks.find((chunk) => chunk.type === 'chunk' && chunk.isEntry).code);
    return { result: runFile(file, env === 'client'), seen };
  }

  async function viteDev(name, dir, env, on) {
    const { createServer } = await load('vite');
    const seen = new Set();
    // A cache of its own: one made for the other configuration would be
    // optimized again while the modules load.
    const cacheDir = join(dir, `.vite-${on}`);
    const server = await createServer({
      configFile: false,
      root: dir,
      cacheDir,
      logLevel: 'silent',
      appType: 'custom',
      server: { port: 0, host: '127.0.0.1', hmr: false },
      optimizeDeps: { noDiscovery: true, include: [] },
      plugins: [
        ...(on ? [tsover('vite')()] : []),
        ...(await frameworks[name].vite()),
        noting(seen),
      ],
    });
    try {
      if (env === 'ssr') {
        const { run } = await server.ssrLoadModule('/render-ssr.ts');
        return { result: JSON.parse(JSON.stringify(await run())), seen };
      }
      // The client environment's modules are for a browser: a child process
      // imports them over HTTP, in a DOM.
      await server.listen();
      const url = `${server.resolvedUrls.local[0]}render-client.ts`;
      const script = `import { register } from 'node:module';
register(${JSON.stringify(pathToFileURL(hooks).href)});
const { run } = await import(${JSON.stringify(url)});
console.log(JSON.stringify(await run()));
process.exit(0);
`;
      const child = spawn(
        process.execPath,
        ['--import', pathToFileURL(dom).href, '--input-type=module', '-e', script],
        { cwd: root },
      );
      let out = '';
      child.stdout.on('data', (data) => (out += data));
      child.stderr.on('data', (data) => (out += data));
      const [code] = await once(child, 'close');
      const last = out.trim().split('\n').pop();
      if (code !== 0 || !last?.startsWith('{')) {
        throw new Error(`the client exited with ${code}:\n${out}`);
      }
      return { result: JSON.parse(last), seen };
    } finally {
      await server.close();
    }
  }

  /** vue-loader under webpack, for SSR. */
  async function vueLoader(name, dir, env, on) {
    const webpack = require('webpack');
    const seen = new Set();
    const out = join(dir, `out-${on}`);
    const strip = join(root, 'strip-loader.cjs');
    const config = {
      mode: 'production',
      target: 'node',
      context: dir,
      entry: join(dir, 'main.ts'),
      output: { path: out, filename: 'bundle.mjs', module: true, library: { type: 'module' } },
      experiments: { outputModule: true },
      // webpack's minifier breaks Vue's server renderer, tsover or not.
      optimization: { minimize: false },
      resolve: { extensions: ['.ts', '.js'] },
      module: {
        rules: [
          { test: /\.ts$/, use: [strip] },
          { test: /\.vue$/, loader: 'vue-loader' },
        ],
      },
      plugins: [
        ...(on ? [tsover('webpack')()] : []),
        new (require('vue-loader').VueLoaderPlugin)(),
        notingModules(seen),
      ],
    };
    await new Promise((resolve, reject) =>
      webpack(config, (error, stats) =>
        error || stats.hasErrors()
          ? reject(error ?? new Error(stats.toString({ all: false, errors: true })))
          : resolve(),
      ),
    );
    const file = join(out, 'bundle.mjs');
    return { result: runFile(file, env === 'client'), seen };
  }

  const cases = [
    ['vue', 'vite', 'ssr', 'build', viteBuild],
    ['vue', 'vite', 'client', 'build', viteBuild],
    ['vue', 'vite', 'ssr', 'dev', viteDev],
    ['vue', 'vite', 'client', 'dev', viteDev],
    ['vue', 'webpack', 'ssr', 'build', vueLoader],
    ['svelte', 'vite', 'ssr', 'build', viteBuild],
    ['svelte', 'vite', 'client', 'build', viteBuild],
    ['svelte', 'vite', 'ssr', 'dev', viteDev],
    ['svelte', 'vite', 'client', 'dev', viteDev],
  ];
  const report = [];
  for (const [name, bundler, env, how, make] of cases) {
    const label = `differential: ${name} ${bundler} ${env} ${how}`;
    try {
      const dir = join(root, 'differential', label.slice(14).replace(/\W+/g, '-'));
      write(name, dir, env);
      const without = await make(name, dir, env, false);
      const rewritten = await make(name, dir, env, true);
      const missing = scoped(name).filter((component) => !rewritten.seen.has(component));
      report.push({
        case: label,
        ok: isDeepStrictEqual(without.result, rewritten.result) && missing.length === 0,
        without: without.result,
        result: rewritten.result,
        missing,
      });
    } catch (error) {
      report.push({ case: label, error: String(error?.stack ?? error).slice(0, 2000) });
    }
  }
  return report;
}
