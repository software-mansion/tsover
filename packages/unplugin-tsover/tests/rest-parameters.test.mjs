import assert from 'node:assert/strict';
import { mkdtemp, realpath, rm, writeFile } from 'node:fs/promises';
import { SourceMap } from 'node:module';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';
import { build as bundle } from 'esbuild';
import { build as viteBuild } from 'vite';
import { transform } from 'unplugin-tsover';
import esbuild from 'unplugin-tsover/esbuild';
import vite from 'unplugin-tsover/vite';

const runtime = fileURLToPath(import.meta.resolve('tsover-runtime'));
const tsconfigRaw = { compilerOptions: { experimentalDecorators: true } };
const emit = (body) => transform(`'use tsover'; ${body}`, 'case.ts').code;
const run = (code) => JSON.parse(runInNewContext(code + ';JSON.stringify(result.value)'));

function execute(body) {
  const code = emit(body);
  assert.equal(transform(code, 'case.ts'), null);
  return bundle({
    stdin: { contents: code, loader: 'ts', resolveDir: process.cwd() },
    bundle: true,
    format: 'iife',
    globalName: 'result',
    write: false,
    target: 'es2022',
    tsconfigRaw,
  }).then((output) => run(output.outputFiles[0].text));
}

test('bundlers run decorators on rest parameters in order', async () => {
  const root = await realpath(await mkdtemp(path.join(tmpdir(), 'tsover-')));
  const entry = path.join(root, 'entry.ts');
  try {
    await writeFile(
      entry,
      `'use tsover';
      const log: any[] = [];
      const plus = (name: string): any => ({
        [Symbol.operatorPlus]: (a: any, b: any) => name + ':' + (typeof a === 'object' ? b : a),
      });
      const dec = (label: any) => {
        log.push(['evaluate', label]);
        return (_: any, key: any, index: number) => { log.push([label, key ?? 'new', index]); };
      };
      const sum = (values: any[]) => values.reduce((a, b) => a + b, plus('sum'));
      class Item {
        total: any;
        constructor(first: any, @dec(plus('a') + 1) @dec('b') ...args: any[]) {
          this.total = [first, args.length, sum(args)];
        }
        method<T>(@dec(plus('c') + 2) x: T, @dec(plus('d') + 3) ...args: T[]) {
          return [x, args.length, sum(args)];
        }
        static make(@dec(plus('e') + 4) ...[a, b = plus('default') + 5]: any[]) { return [a, b]; }
        async *stream(@dec(plus('f') + 6) ...{ length }: any[]) { yield length; }
      }
      export const value = [
        log, new Item(0, 7, 8).total, new Item(0).method(1, 9), Item.make(1), Item.make(1, 2),
      ];`,
    );
    const shared = { alias: { 'tsover-runtime': runtime } };
    const direct = await bundle({
      ...shared,
      entryPoints: [entry],
      bundle: true,
      format: 'iife',
      globalName: 'result',
      write: false,
      target: 'es2022',
      tsconfigRaw,
      plugins: [esbuild({ root })],
    });
    const output = await viteBuild({
      root,
      configFile: false,
      logLevel: 'silent',
      resolve: shared,
      esbuild: { tsconfigRaw },
      plugins: [vite({ root })],
      build: { write: false, lib: { entry, name: 'result', formats: ['iife'] } },
    });
    const results = [direct.outputFiles[0].text, output[0].output[0].code].map(run);
    for (const [log, ...values] of results) {
      assert.deepEqual(values, [
        [0, 2, 'sum:78'],
        [1, 1, 'sum:9'],
        [1, 'default:5'],
        [1, 2],
      ]);
      // Decorators of one parameter run in reverse, after all are evaluated.
      const rest = log.filter(([label]) => label !== 'evaluate');
      assert.deepEqual(
        new Set(rest.map(String)),
        new Set([
          'b,new,1',
          'a:1,new,1',
          'd:3,method,1',
          'c:2,method,0',
          'e:4,make,0',
          'f:6,stream,0',
        ]),
      );
      const labels = log.map(String);
      assert.ok(labels.indexOf('evaluate,a:1') < labels.indexOf('evaluate,b'));
      assert.ok(labels.indexOf('b,new,1') < labels.indexOf('a:1,new,1'));
      assert.equal(log.length, 12);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('proofs account for decorators and names of rest parameters', async () => {
  const overload = "{ [Symbol.operatorStar]: () => 'overload' }";
  for (const parameter of ['...x: any[]', '...[x]: any[]', '...{ x }: any'])
    for (const method of ['constructor', 'static method']) {
      const value = await execute(`
        let x: any = 1;
        const dec = (run: any) => (..._: any[]) => run();
        class Item { ${method}(@dec(() => { x = ${overload}; }) ${parameter}) {} }
        export const value = x * 2;
      `);
      assert.equal(value, 'overload', `${method}(${parameter})`);
    }
  assert.deepEqual(
    await execute(`
      const x: any = 1;
      const seen: any[] = [];
      const dec = (value: any) => { seen.push(value); return () => {}; };
      class Item {
        static bare(@dec(x * 2) ...x: any[]) {
          Object.assign(x, ${overload});
          return x * 3;
        }
        static pattern(@dec(x * 4) ...[x]: any[]) { return x * 3; }
      }
      export const value = [seen, Item.bare(), Item.pattern(${overload}), x * 5];
    `),
    [[2, 4], 'overload', 'overload', 5],
  );
  // Unrelated locals and values visible to the decorator stay native.
  const code = emit(
    'const y = 1; class Item { method(@dec(y * 2) ...x: any[]) { x * y; y * 3; } }',
  );
  assert.match(code, /@dec\(y \* 2\)\s*\.\.\.x: any\[\]/);
  assert.match(code, /_tsover_mul\(x, y\)/);
  assert.match(code, /y \* 3/);
});

test('decorated rest parameters keep their syntax in both decorator grammars', () => {
  for (const [parameter, expected] of [
    ['@dec ...args', /@dec\s*\.\.\.args\)/],
    ['@dec... args: T[]', /@dec\s*\.\.\.args: T\[\]\)/],
    ['@a.b<T>(x + 1) ...args: [a: T, b?: T]', /@a\.b<T>\(_tsover_add\(x, 1\)\)\s*\.\.\.args: \[/],
    ['@dec /* , */ ... /* ) */ args: T[] /* , */', /\.\.\.args: T\[\]/],
    ['@dec // ...\n ...args', /\.\.\.args/],
    ['@dec(class { m(@inner(x + 2) ...q) {} }) ...args', /@inner\(_tsover_add\(x, 2\)\)\s*\.\.\.q/],
    ['a = [...b], @dec(...a) ...args', /@dec\(\.\.\.a\)\s*\.\.\.args/],
  ])
    for (const prefix of ['', 'export @outer '])
      for (const method of ['constructor', 'method', '#method']) {
        const { code } = transform(
          `'use tsover'; ${prefix}class Item<T> { ${method}(${parameter}) { x + 1; } }`,
          'case.ts',
        );
        assert.match(code, expected);
        assert.equal(transform(code, 'case.ts'), null);
      }
});

function locate(text, marker) {
  const before = text.slice(0, text.indexOf(marker)).split('\n');
  return [before.length - 1, before.at(-1).length];
}

test('locations around decorated rest parameters match the original source', () => {
  const source = [
    "'use tsover';",
    'class Item {',
    '  constructor(@first(x + 1)   ...args: any[]) {}',
    '  method(@second(x + 2) ...{ length }: any[]) {}',
    '}',
    'after + 3;',
  ].join('\n');
  const { code, map } = transform(source, 'case.ts');
  assert.deepEqual(map.sourcesContent, [source]);
  const sourceMap = new SourceMap(map);
  for (const marker of ['first', '...args', 'args', 'any[]', 'second', '...{', 'length', 'after']) {
    const { originalLine, originalColumn } = sourceMap.findEntry(...locate(code, marker));
    assert.deepEqual([originalLine, originalColumn], locate(source, marker), marker);
  }
});

test('invalid rest parameters and unrelated syntax errors are still rejected', () => {
  // The caret marks the reported location.
  for (const body of [
    'class Item { method(@dec ^...args: any[],) {} }',
    'class Item { method(@dec ^...args: any[] /* ) */ , b) {} }',
    'class Item { method(@dec ^...args: any[] = []) {} }',
    'class Item { method(@dec ^...args?: any[]) {} }',
    'class Item { method(@dec ... ^...args) {} }',
    'class Item { method(...^@dec args) {} }',
    'class Item { constructor(@dec public ^...args: any[]) {} }',
    'class Item { set value(@dec ^...args: any[]) {} }',
    'class Item { method(@dec ^...args: any[]): void; }',
    'interface Item { method(@dec ^...args: any[]): void }',
    'function method(@dec ^...args: any[]) {}',
    '@dec class Item {} const y = ^...x;',
    // Errors elsewhere don't blame a valid parameter.
    'class Item { method(@dec ...args) {} } const y = ^;',
    'class Item { method(@dec ...args) {} } const y = ^...x;',
  ]) {
    const source = `'use tsover'; x + 1; ${body}`;
    assert.throws(
      () => transform(source.replace('^', ''), 'case.ts'),
      { code: 'BABEL_PARSE_ERROR', pos: source.indexOf('^') },
      body,
    );
  }
});

test('decorators on ordinary array parameters dispatch in the outer scope', async () => {
  const result = await execute(`
    const seen: any[] = [];
    const x = { [Symbol.operatorPlus]: () => 'outer' };
    const dec = (v: any) => { seen.push(v); return () => {}; };
    class Item {
      static read(@dec(x + 1) [x]: any, @dec(x + 2) ...[y]: any[]) { return x + y; }
    }
    export const value = [seen, Item.read([3], 4)];
  `);
  assert.deepEqual(result, [['outer', 'outer'], 7]);
});
