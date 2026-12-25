import assert from 'node:assert/strict';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { buildSync } from 'esbuild';
import { transform } from 'unplugin-tsover';

function emit(body) {
  const source = `'use tsover'; ${body}`;
  return transform(source, 'case.ts')?.code ?? source;
}

test('proves numeric locals, loop invariants and primitive addition without types', () => {
  const code = emit(`
    function step(data, vector) {
      let sum = 0;
      for (let i = 0; i < 10; i += 1) {
        const t = +data[i];
        const drive = (t * t + 0.125) * 0.75;
        sum = sum * 0.9 + drive;
      }
      return ['sum: ' + sum, typeof data + '!', vector * sum];
    }
  `);
  assert.doesNotMatch(code, /__tsover_add/);
  assert.match(code, /_tsover_mul\(vector, sum\)/);
  assert.match(code, /i \+= 1/);
  assert.match(code, /sum = sum \* 0.9 \+ drive/);
  assert.equal(transform(code, 'case.ts'), null);
});

test('unknowns, coercible primitives and casts retain dispatch', () => {
  for (const expression of [
    '1n + 2n',
    'true + 1',
    'null + 1',
    '"4" - 2',
    '(-x) * 2',
    '(x as number) + 2',
    'obj.value + 3',
    'Number(x) * 2',
    'Math.random() * 2',
    '(x + 1) + 1',
  ])
    assert.match(emit(`const r = ${expression};`), /__tsover_/, expression);
  assert.match(emit('function f(x: number = 1) { return x + 1; }'), /__tsover_add/);
  assert.match(emit('declare const x = 1; const r = x + 1;'), /__tsover_add/);
});

test('tracks writes even through casts, closures, patterns and disabled scopes', () => {
  for (const write of [
    'x = box;',
    '(x as any) = box;',
    '({x} = box);',
    '[x] = box;',
    'for (x of boxes) {}',
    'for (x in box) {}',
    'x += box;',
    'x ||= box;',
    'function change() { x = box; }',
    "function change() { 'use gpu'; x = 2; }",
    'eval("x=box");',
    '(eval<void>)("x=box");',
  ])
    assert.match(emit(`let x: any = 1; ${write} const y = x + 1;`), /__tsover_add/, write);
  assert.match(
    emit(
      'const x = 1; namespace N { export const x = box; } namespace N { export const r = x + 1; }',
    ),
    /__tsover_add/,
  );
  assert.match(emit('const x = 1; function f(x) { return x + 1; }'), /__tsover_add/);
});

test('gives up on unsettled numeric cycles and memoizes shared expressions', () => {
  const vars = Array.from({ length: 100 }, (_, i) => `let x${i}=0;`).join('');
  const writes = Array.from({ length: 99 }, (_, i) => `x${i}=x${i + 1};`).join('');
  assert.match(emit(`${vars} while (again) { ${writes} x99 = box; } x0 + 1;`), /__tsover_add/);
  const chain = Array.from({ length: 100 }, (_, i) => `const x${i + 1}=x${i}+x${i};`).join('');
  assert.doesNotMatch(emit(`const x0 = 0; ${chain} x100 + 1;`), /__tsover_add/);
});

test('a fully optimized bundle still initializes symbols and global helpers', () => {
  const code = emit('export const total = 2 + 3;');
  assert.match(code, /import ["']tsover-runtime["']/);
  assert.equal(transform(code, 'case.ts'), null);
  const bundle = buildSync({
    stdin: { contents: code, loader: 'ts', resolveDir: process.cwd() },
    bundle: true,
    minify: true,
    format: 'iife',
    globalName: 'result',
    write: false,
  });
  const result = runInNewContext(
    bundle.outputFiles[0].text +
      '; [result.total, typeof Symbol.operatorPlus, typeof globalThis.__tsover_add]',
  );
  assert.deepEqual([...result], [5, 'symbol', 'function']);
});
