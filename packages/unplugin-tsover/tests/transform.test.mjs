import assert from 'node:assert/strict';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { build as bundle } from 'esbuild';
import { build as viteBuild } from 'vite';
import plugin, { transform } from 'unplugin-tsover';
import esbuild from 'unplugin-tsover/esbuild';
import vite from 'unplugin-tsover/vite';

const entry = fileURLToPath(new URL('./fixtures/operators.ts', import.meta.url));

test('matches project and sibling paths, skipping dependencies, declarations and virtual modules', () => {
  const match = plugin.raw({}, { framework: 'vite' }).transformInclude;
  for (const id of ['../.t3/lib/a.ts', 'file.tsx', 'src/file.mts', 'src/file.cts'])
    assert.ok(match(id));
  for (const id of [
    '../node_modules/lib/a.ts',
    'app/node_modules/lib/a.ts',
    'file.ts?raw',
    '\0virtual.ts',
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

test('all adapter entrypoints load without a TypeScript compiler API', async () => {
  for (const adapter of ['esbuild', 'vite', 'rolldown', 'rollup', 'webpack', 'rspack']) {
    const { default: create } = await import('unplugin-tsover/' + adapter);
    assert.equal(typeof create, 'function');
    assert.ok(create());
  }
});
