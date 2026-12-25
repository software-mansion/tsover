import path from 'node:path';
import { expect, test } from 'vitest';
import { unpluginFactory, type TsOverPluginOptions } from '../src/plugin/index.js';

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
