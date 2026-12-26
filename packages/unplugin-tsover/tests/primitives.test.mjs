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

function execute(source, options) {
  const bundle = buildSync({
    stdin: { contents: emit(source), loader: 'ts', resolveDir: process.cwd() },
    bundle: true,
    minify: true,
    format: 'iife',
    globalName: 'result',
    write: false,
    target: 'es2022',
    ...options,
  });
  return runInNewContext(bundle.outputFiles[0].text + ';result.value');
}

test('parameter properties and rest defaults cannot see body locals', () => {
  const result = execute(`
    const scale = { [Symbol.operatorStar](a,b) { return 2 * b; } };
    let y: any = 1;
    class K {
      constructor(public a = scale * 3, public b = (y = {
        [Symbol.operatorPlus](a,b) { return 5 + b; }
      })) { const scale = 1; let y = 0; }
    }
    function f(...[a = scale * 4]) { const scale = 1; return a; }
    const factor = 1;
    class Shadow {
      constructor(public factor: any, public doubled = factor * 2) {
        this.doubled = this.doubled + (factor * 3);
      }
    }
    export const value = [new K().a, f(), y + 1, new Shadow(scale).doubled];
  `);
  assert.deepEqual([...result], [6, 8, 6, 10]);
});

test('auto-accessor compound targets are isolated across constructions', () => {
  const result = execute(`
    let nested;
    function key() {
      if (!nested) { nested = true; nested = new Item(); }
      return 'slot';
    }
    class Item {
      slot = 1;
      accessor updated = (this[key()] += 2);
    }
    const item = new Item();
    export const value = [item.slot, item.updated, nested.slot];
  `);
  assert.deepEqual([...result], [3, 3, 3]);
});

test('a pure operand does not make overload side effects removable', () => {
  assert.match(emit('/* @__PURE__ */ make() + v;'), /_tsover_add\(\/\* @__PURE__ \*\/\s*make\(\)/);
  const result = execute(`
    let hits = 0;
    function make() { return { [Symbol.operatorPlus]() { hits++; } }; }
    const unused = /* @__PURE__ */ make() + 1;
    /* #__PURE__ */ make() + 2;
    export const value = hits;
  `);
  assert.equal(result, 2);
});

test('enums shadow outer numbers without disabling unrelated proofs', () => {
  const source = `
    const x = 1, y = 2;
    function f() {
      enum x { Zero }
      Object.assign(x, { [Symbol.operatorPlus]() { return 42; } });
      { return (x as any) + 1; }
    }
    export const value = [f(), y * 3];
  `;
  assert.deepEqual([...execute(source)], [42, 6]);
  assert.match(emit(source), /y \* 3/);
});

test('parameter decorators read and write outside the decorated function', () => {
  const overload = "{ [Symbol.operatorStar]: () => 'overload' }";
  for (const parameter of ['x: any', 'x: any = 1', '{ x }: any = {}', 'public x: any'])
    for (const method of ['constructor', 'static method']) {
      if (parameter.startsWith('public') && method !== 'constructor') continue;
      const result = execute(
        `
          let x: any = 1;
          const dec = (run: any) => (..._: any[]) => run();
          class Item { ${method}(@dec(() => { x = ${overload}; }) ${parameter}) {} }
          export const value = x * 2;
        `,
        { tsconfigRaw: { compilerOptions: { experimentalDecorators: true } } },
      );
      assert.equal(result, 'overload', `${method}(${parameter})`);
    }
  const code = emit('const x = 1; class Item { method(@dec(x * 2) x: any) { x * 3; } }');
  assert.match(code, /@dec\(x \* 2\)/);
  assert.match(code, /_tsover_mul\(x, 3\)/);
});

test('purity annotations never cover the dispatch from an enclosing expression', () => {
  const statements = [
    '/* @__PURE__ */ make() + 1 === 2;',
    '/* @__PURE__ */ make() + 1 ? 1 : 2;',
    '/* @__PURE__ */ make() + 1, 2;',
    '/* @__PURE__ */ make() + 1 as any;',
    '/* @__PURE__ */ (make() + 1) === 2;',
    '/* @__PURE__ keep */ make() + 1;',
    '// #__PURE__\nmake() + 1 || 2;',
  ];
  const result = execute(`
    let hits = 0;
    function make() { return { [Symbol.operatorPlus]() { hits++; } }; }
    ${statements.join('\n')}
    export const value = hits;
  `);
  assert.equal(result, statements.length);
});

test('moving purity annotations keeps other comments and annotated calls', () => {
  const code = emit(`
    before(); // trailing
    /* note */ /* @__PURE__ reason */ make() + 1 === 2;
    /* @__PURE__ */ (make() + 1).run();
    /* @__PURE__ */ other() === 2;
  `);
  assert.match(code, /\/\/ trailing/);
  assert.match(code, /\/\* note \*\//);
  assert.match(code, /\/\* {2}reason \*\//);
  assert.match(code, /_tsover_add\(\/\* @__PURE__ \*\/\s*make\(\), 1\) === 2/);
  assert.match(code, /\/\* @__PURE__ \*\/\s*_tsover_add\(make\(\), 1\)\.run\(\)/);
  assert.match(code, /\/\* @__PURE__ \*\/\s*other\(\) === 2/);
});
