import { createRequire } from 'node:module';
import path from 'node:path';
import { expect, test } from 'vitest';
import { transform, unpluginFactory, type TsOverPluginOptions } from 'tsover/plugin';

function filter(options?: TsOverPluginOptions) {
  const plugin = unpluginFactory(options, { framework: 'vite' });
  if (Array.isArray(plugin) || !plugin.transformInclude) throw new Error('Expected a file filter');
  return plugin.transformInclude;
}

test('default globs include sibling workspaces under hidden ancestors', () => {
  const matches = filter();
  const sibling = path.resolve('../.t3/workspace/packages/lib/src');
  expect(matches(path.join(sibling, 'vector.ts'))).toBe(true);
  expect(matches(path.join(sibling, 'vector.js'))).toBe(false);
});

test('default exclusions cover nested and hoisted dependencies', () => {
  const matches = filter();
  for (const root of ['.', 'packages/app', '..', '../.t3/workspace']) {
    expect(matches(path.resolve(root, 'node_modules/lib/index.ts'))).toBe(false);
  }
});

test('custom project globs and absolute paths override the defaults', () => {
  const sibling = path.resolve('../.t3/workspace/lib.ts');
  const matches = filter({
    include: ['src/**/*.ts', sibling.split(path.sep).join('/')],
    exclude: 'src/generated/**',
  });
  expect(matches(path.resolve('src/index.ts'))).toBe(true);
  expect(matches(path.resolve('src/generated/types.ts'))).toBe(false);
  expect(matches(path.resolve('other/index.ts'))).toBe(false);
  expect(matches(sibling)).toBe(true);
});

test('bundled adapters work with require and default imports', async () => {
  const require = createRequire(import.meta.url);
  for (const name of ['vite', 'rollup', 'rolldown', 'webpack', 'rspack', 'esbuild']) {
    const create = require('tsover/plugin/' + name);
    expect(typeof create).toBe('function');
    expect(create()).toBeTruthy();
    expect((await import('tsover/plugin/' + name)).default).toBe(create);
  }
});

test('the bundler hook transforms the supplied source without a project', () => {
  const plugin = unpluginFactory({ tsconfigPath: 'missing.json' }, { framework: 'vite' });
  const id = path.resolve('outside-project.ts');
  const hook = plugin.transform;
  if (typeof hook !== 'function') throw new Error('Expected a transform hook');
  for (const n of [1, 2]) {
    const source = `'use tsover'; export const value = v + ${n};`;
    const result = transform(source, id);
    expect(result?.code).toContain('__tsover_add');
    expect(result?.map?.sourcesContent).toEqual([source]);
    expect(Reflect.apply(hook, {}, [source, id])).toEqual(result);
  }
});
