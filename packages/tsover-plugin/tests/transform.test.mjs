import assert from 'node:assert/strict';
import { mkdtemp, realpath, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';
import { build as bundle } from 'esbuild';
import { build as viteBuild, createServer } from 'vite';
import plugin, { transform } from '@tsover/plugin';

const { esbuild, vite } = plugin;
const deepChainTerms = 2499;

const runtime = fileURLToPath(import.meta.resolve('tsover-runtime'));
const entry = fileURLToPath(new URL('./fixtures/operators.ts', import.meta.url));

test('matches project and sibling paths, skipping dependencies, declarations and virtual modules', () => {
  const match = plugin.raw({}, { framework: 'vite' }).transformInclude;
  for (const id of [
    '../.t3/lib/a.ts',
    'file.tsx',
    'src/file.mts',
    'src/file.cts',
    'file.tsx?worker_file&type=module',
    'file.ts?worker_file&type=ignore',
  ])
    assert.ok(match(id));
  for (const id of [
    '../node_modules/lib/a.ts',
    'app/node_modules/lib/a.ts',
    'file.ts?raw',
    'file.ts?url',
    'file.ts?worker',
    'file.ts?worker_file&type=classic',
    'file.ts?worker_file&type=module&raw',
    'App.vue?vue&type=script&lang.ts',
    'App.vue?worker_file&type=module',
    'file.d.ts?worker_file&type=module',
    'node_modules/lib/a.ts?worker_file&type=module',
    '\0virtual.ts',
    '\0virtual.ts?worker_file&type=module',
    'file.d.ts',
    'file.d.mts',
  ])
    assert.ok(!match(id));
  const custom = plugin.raw(
    { include: 'src/**/*.ts', exclude: ['src/generated/**'] },
    { framework: 'vite' },
  ).transformInclude;
  assert.ok(custom('src/file.ts'));
  assert.ok(!custom('src/generated/file.ts'));
  assert.ok(!custom('outside.ts'));
});

test('only prologue directives opt in, including function bodies and TSX', () => {
  for (const source of [
    'const x = a + b;',
    'const x = 1; "use tsover"; const y = x + 1;',
    '"use gpu"; function nested() { "use tsover"; return a + b; }',
    '"use tsover"; const enum Code { Value = 1 + 2 }',
    '// use tsover\nfunction f() { return a + b; }',
  ])
    assert.equal(transform(source, 'case.ts'), null);
  const source = '"use strict"; "use tsover"; export const view = <div>{a + b}</div>';
  const result = transform(source, 'case.tsx');
  assert.match(result.code, /__tsover_add/);
  assert.deepEqual(result.map.sourcesContent, [source]);
  assert.ok(result.map.mappings.length);
  assert.equal(transform(result.code, 'case.tsx'), null);
});

test('all compound operators dispatch through distinct helpers', () => {
  const source = "'use tsover'; x += 2; x -= 1; x *= 3; x /= 2; x **= 2; x %= 3;";
  const { code } = transform(source, 'case.ts');
  for (const name of ['add', 'sub', 'mul', 'div', 'pow', 'mod'])
    assert.ok(code.includes('__tsover_' + name));
  assert.equal(transform(code, 'case.ts'), null);
});

async function exercise(code) {
  const mod = await import('data:text/javascript;base64,' + Buffer.from(code).toString('base64'));
  assert.deepEqual(mod.dispatch('local'), [10, 'deferred', 5, 'local']);
  assert.deepEqual(mod.update(), [['receiver', 'key', 'read', 'rhs', 'write'], 3, true]);
  assert.deepEqual(mod.defaults(new mod.Box(12)), [12, 99]);
  assert.deepEqual(mod.defaults(), [3, 99]);
  assert.deepEqual(mod.destructured(), [
    [1, 0],
    [6, 1],
  ]);
  assert.deepEqual(await mod.suspended(), ['ready', 2, 3, 10]);
  assert.deepEqual(mod.fieldInitializer(), [3, 3, 3]);
  assert.deepEqual(new mod.Child().run(), [7, 3]);
  assert.deepEqual(mod.scopes(), ['[object Object]1', 5]);
}

test('esbuild runs a minified TS bundle with no compiler or tsconfig lookup', async () => {
  const output = await bundle({
    entryPoints: [entry],
    bundle: true,
    format: 'esm',
    minify: true,
    write: false,
    plugins: [esbuild()],
  });
  await exercise(output.outputFiles[0].text);
});

test('Vite transforms before TypeScript erasure', async () => {
  const output = await viteBuild({
    configFile: false,
    logLevel: 'silent',
    plugins: [vite()],
    build: { write: false, lib: { entry, formats: ['es'], fileName: 'bundle' } },
  });
  const result = Array.isArray(output) ? output[0] : output;
  await exercise(result.output[0].code);
});

test('Vite transforms module worker entries in development and production', async () => {
  // Vite only serves files under the resolved root, and macOS links /var.
  const root = await realpath(await mkdtemp(path.join(tmpdir(), 'tsover-worker-')));
  let server;
  try {
    const overload = "{ [Symbol.for('Symbol.operatorPlus')]: () => 42 } as any";
    await writeFile(path.join(root, 'plain.ts'), `'use tsover'; export default (${overload}) + 1;`);
    await writeFile(
      path.join(root, 'view.tsx'),
      `'use tsover'; const h = (_: any, p: any) => p.sum; postMessage(<i sum={(${overload}) + 1} />);`,
    );
    await writeFile(
      path.join(root, 'main.ts'),
      "new Worker(new URL('./view.tsx', import.meta.url), { type: 'module' });",
    );
    const config = {
      root,
      configFile: false,
      logLevel: 'silent',
      resolve: { alias: { 'tsover-runtime': runtime } },
      esbuild: { jsxFactory: 'h' },
    };
    server = await createServer({
      ...config,
      plugins: [vite()],
      server: { middlewareMode: true, hmr: false, ws: false, watch: null },
      optimizeDeps: { noDiscovery: true },
    });
    const main = await server.transformRequest('/main.ts');
    const [url] = main.code.match(/\/view\.tsx\?worker_file&type=module/);
    for (const request of [url, '/plain.ts?worker_file&type=module', '/plain.ts'])
      assert.match((await server.transformRequest(request)).code, /_tsover_add\(/, request);
    assert.doesNotMatch((await server.transformRequest('/plain.ts?raw')).code, /_tsover_add/);

    const { output } = await viteBuild({
      ...config,
      plugins: [vite()],
      worker: { plugins: () => [vite()] },
      build: { write: false, rollupOptions: { input: path.join(root, 'main.ts') } },
    });
    const worker = output.find((file) => file.type === 'asset' && file.fileName.endsWith('.js'));
    const messages = [];
    runInNewContext(String(worker.source), { postMessage: (value) => messages.push(value) });
    assert.deepEqual(messages, [42]);
  } finally {
    await server?.close();
    await rm(root, { recursive: true, force: true });
  }
});

test('parameters with a type and default keep their decorators', () => {
  for (const [parameter, expected] of [
    ['@dec(x + 1) y: number = 1', /@dec\(_tsover_add\(x, 1\)\)\s*y: number = 1/],
    ['@dec(x + 1) { y }: any = {}', /@dec\(_tsover_add\(x, 1\)\)\s*\{\s*y\s*\}: any = \{\}/],
    ['@dec(x + 1) public y: number = 1', /@dec\(_tsover_add\(x, 1\)\)\s*public y: number = 1/],
  ])
    for (const prefix of ['', 'export @outer ']) {
      const source = `'use tsover'; ${prefix}class Item { constructor(${parameter}) {} }`;
      assert.match(transform(source, 'case.ts').code, expected);
    }
});

test('supports automatic accessors, deferred imports and both decorator syntaxes', () => {
  for (const source of [
    'class Item { accessor value = x + 1 }',
    'export @dec class Item { value = x + 1 }',
    'export @dec class Item { constructor(@param x: any) { x + 1; } }',
    '@dec export class Item { value = x + 1 }',
    'class Item { constructor(@dec x: any) { x + 1; } }',
    'import defer * as ns from "dep"; ns.x + 1;',
  ]) {
    assert.match(transform(`'use tsover'; ${source}`, 'case.ts').code, /__tsover_add/);
    assert.equal(transform(`// use tsover\n${source}`, 'case.ts'), null);
  }
});

test('uses decoded directives just like the checker', () => {
  assert.match(transform(String.raw`'use\x20tsover'; x + 1`, 'case.ts').code, /__tsover_add/);
  assert.equal(
    transform(String.raw`'use tsover'; function f() { 'use\u0020gpu'; return x + 1; }`, 'case.ts'),
    null,
  );
});

test('printing a transformed file preserves casts in unrelated TS expressions', async () => {
  const source = `
    let x: unknown = 1;
    const o = { n: 3 };
    const previous = [(x as number)++, (o.n satisfies number)--];
    const id = < <T>(x: T) => T>((x: unknown) => x);
    export function run() {
      'use tsover';
      return [previous, x, o.n, id(o.n + 1)];
    }
  `;
  const result = transform(source, 'case.ts');
  const output = await bundle({
    stdin: { contents: result.code, loader: 'ts', resolveDir: process.cwd() },
    bundle: true,
    format: 'esm',
    write: false,
  });
  const mod = await import(
    'data:text/javascript;base64,' + Buffer.from(output.outputFiles[0].text).toString('base64')
  );
  assert.deepEqual(mod.run(), [[1, 3], 2, 2, 3]);
});

test('a type-only runtime reference and shadowed helper names work in production', async () => {
  const output = await bundle({
    entryPoints: [fileURLToPath(new URL('./fixtures/type-only.ts', import.meta.url))],
    bundle: true,
    plugins: [esbuild()],
    format: 'iife',
    globalName: 'mod',
    minify: true,
    write: false,
  });
  const mod = runInNewContext(output.outputFiles[0].text + ';mod');
  assert.equal(mod.result, 2);
  assert.equal(mod.key, 'symbol');
});

test('tree shaking keeps the runtime registration for a bare import', async () => {
  const output = await bundle({
    stdin: {
      contents: "import 'tsover-runtime'; export const key = typeof Symbol.operatorPlus;",
      resolveDir: process.cwd(),
    },
    bundle: true,
    minify: true,
    write: false,
    format: 'iife',
    globalName: 'mod',
  });
  const context = {};
  assert.equal(runInNewContext(output.outputFiles[0].text + ';mod.key', context), 'symbol');
  assert.equal(typeof context.__tsover_add, 'function');
});

const deepChainEntry = fileURLToPath(new URL('./fixtures/deep-chain.ts', import.meta.url));

test('a generated deep arithmetic chain keeps its value and evaluation order', async () => {
  const output = await bundle({
    entryPoints: [deepChainEntry],
    bundle: true,
    format: 'esm',
    write: false,
    plugins: [esbuild()],
  });
  const mod = await import(
    'data:text/javascript;base64,' + Buffer.from(output.outputFiles[0].text).toString('base64')
  );
  const { result, reads, log } = mod.run();
  assert.equal(result, -deepChainTerms);
  assert.equal(reads, deepChainTerms);
  assert.equal(log.length, deepChainTerms * 2);
  assert.deepEqual(log.slice(0, 6), ['r1', 'c0-1', 'r2', 'c-1-1', 'r3', 'c-2-1']);
  assert.deepEqual(log.slice(-2), [`r${deepChainTerms}`, `c${1 - deepChainTerms}-1`]);
});

test('a generated deep arithmetic chain transforms without overflowing the stack', () => {
  const source = "'use tsover'; export const s = " + Array(2500).fill('x').join(' + ');
  const result = transform(source, 'generated.ts');
  assert.ok(result);
  assert.match(result.code, /__tsover_add/);
  assert.equal(transform(source, 'generated.ts').map.sourcesContent[0], source);
});

test('a deep chain before traversal fails with the file name and a diagnostic', () => {
  const terms = Array(3000).fill('await Promise.resolve(1)').join(' + ');
  const source = `'use tsover'; export async function run() { return ${terms}; }`;
  assert.throws(
    () => transform(source, 'generated-await.ts'),
    (error) => {
      assert.ok(error instanceof Error);
      assert.ok(!(error instanceof RangeError));
      assert.match(error.message, /generated-await\.ts/);
      assert.match(error.message, /nests expressions too deeply/);
      assert.match(error.message, /intermediate bindings/);
      return true;
    },
  );
});
