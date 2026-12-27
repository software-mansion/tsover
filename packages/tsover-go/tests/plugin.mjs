import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const entry = process.argv[2] + '/plugin';
const { transform, vitePlugin } = await import(entry);
for (const name of ['vite', 'rollup', 'rolldown', 'esbuild', 'rspack', 'webpack']) {
  const subpath = entry + '/' + name;
  const { default: create } = await import(subpath);
  assert.equal(create, require(subpath));
  assert.ok(create());
}
const source = "'use tsover'; export const sum = a + b;";
const result = transform(source, 'index.ts');
assert.match(result.code, /__tsover_add/);
assert.deepEqual(vitePlugin().transform(source, 'index.ts'), result);
