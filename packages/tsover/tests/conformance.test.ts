import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import path from 'node:path';
import ts from 'tsover';
import { expect, test } from 'vitest';

const stock: typeof import('typescript') = createRequire(import.meta.url)(
  ts.versionMajorMinor.startsWith('6.') ? 'typescript6' : 'typescript',
);

test('declarations are checked with the matching stock TypeScript release', () => {
  expect(ts.version).toBe(stock.version + '+tsover');
});

// Keep each case in a module, with the same runtime declarations consumers use.
function compile(source: string) {
  const file = path.join(__dirname, 'fixtures', 'case.ts');
  const options: ts.CompilerOptions = {
    target: ts.ScriptTarget.ES2022,
    module: ts.ModuleKind.ESNext,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    types: [],
    strict: true,
    skipLibCheck: true,
    declaration: true,
    emitDeclarationOnly: true,
  };
  const host = ts.createCompilerHost(options);
  const read = host.readFile;
  host.readFile = (name) => (name === file ? source : read(name));
  const program = ts.createProgram([file], options, host);
  const diagnostics = ts.getPreEmitDiagnostics(program);
  let declaration = '';
  const emit = program.emit(undefined, (name, text) => {
    if (name.endsWith('case.d.ts')) declaration = text;
  });
  // An operator's return type may print successfully while mentioning type
  // parameters that don't exist in the consumer's declaration scope.
  const consumer = file.replace(/\.ts$/, '.d.ts');
  const consumerOptions = {
    target: stock.ScriptTarget.ES2022,
    module: stock.ModuleKind.ESNext,
    moduleResolution: stock.ModuleResolutionKind.Bundler,
    types: [],
    strict: true,
  };
  const consumerHost = stock.createCompilerHost(consumerOptions);
  const readDeclaration = consumerHost.readFile;
  consumerHost.readFile = (name) => (name === consumer ? declaration : readDeclaration(name));
  const check = stock.createProgram([consumer], consumerOptions, consumerHost);
  expect(check.getSemanticDiagnostics(check.getSourceFile(consumer))).toEqual([]);
  return { declaration, diagnostics: [...diagnostics, ...emit.diagnostics] };
}

test('builtin unions keep stock diagnostics inside a directive', () => {
  const { diagnostics } = compile(`
    'use tsover';
    import 'tsover-runtime';
    declare const value: number | string;
    export const result = 1 + value;
  `);
  expect(diagnostics.map((d) => d.code)).toEqual([2365]);
});

test('incremental builds distinguish tsover from stock TypeScript', () => {
  const cwd = mkdtempSync(path.join(tmpdir(), 'tsover-build-'));
  try {
    writeFileSync(path.join(cwd, 'index.ts'), 'export const n = 1;');
    writeFileSync(
      path.join(cwd, 'tsconfig.json'),
      JSON.stringify({
        compilerOptions: { incremental: true, types: [], skipLibCheck: true, target: 'ES2022' },
      }),
    );
    const build = () =>
      execFileSync(
        process.execPath,
        [path.join(__dirname, '../bin/tsc'), '-b', '--listEmittedFiles'],
        { cwd, encoding: 'utf8' },
      );
    expect(build()).toContain('index.js');
    const info = path.join(cwd, 'tsconfig.tsbuildinfo');
    const data = JSON.parse(readFileSync(info, 'utf8'));
    expect(data.version).toBe(ts.version);
    expect(data.version).toMatch(/\+tsover$/);
    expect(build()).not.toContain('index.js');
    data.version = data.version.split('+')[0];
    writeFileSync(info, JSON.stringify(data));
    expect(build()).toContain('index.js');
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
});

test('generic containers and concrete overloads remain usable and emit scoped types', () => {
  const { diagnostics, declaration } = compile(`
    'use gpu';
    import 'tsover-runtime';
    interface Box<T> {
      [Symbol.operatorPlus](left: Box<T>, right: number): T;
      [Symbol.operatorPlus]<U>(left: Box<T>, right: U): U;
    }
    declare const box: Box<string>;
    export const value = box + 1;
    export function unbox<T>(x: Box<T>) { return x + 1; }
  `);
  expect(diagnostics).toEqual([]);
  expect(declaration).toContain('const value: string;');
  expect(declaration).toContain('function unbox<T>(x: Box<T>): T;');
});

test('method-local type parameters never escape into emitted declarations', () => {
  const { diagnostics, declaration } = compile(`
    'use tsover';
    import 'tsover-runtime';
    interface Box { [Symbol.operatorPlus]<T>(a: Box, b: number): T }
    declare const box: Box;
    export const result = box + 1;
  `);
  expect(diagnostics.map((d) => d.messageText)).toEqual([
    'Operator overloads cannot declare their own type parameters.',
  ]);
  expect(declaration).not.toContain('result: T;');
});

test('dispatch requires two arguments, a valid receiver and an unambiguous result', () => {
  const { diagnostics, declaration } = compile(`
    'use tsover';
    import 'tsover-runtime';
    interface Bad {
      [Symbol.operatorPlus](a: Bad, b: number, extra: string): Bad;
      [Symbol.operatorMinus](a: Bad): Bad;
      [Symbol.operatorStar](this: Date, a: Bad, b: number): Bad;
      [Symbol.operatorPercent](a: Bad, b: number): number | typeof Symbol.deferOperation;
      [Symbol.operatorSlash](...args: [Bad, number, boolean?]): 'ok';
    }
    declare const bad: Bad;
    bad + 1;
    bad - 1;
    bad * 1;
    bad % 1;
    export const good = bad / 1;
    interface Left { [Symbol.operatorPlus](a: Left, b: Right): typeof Symbol.deferOperation }
    interface Right { [Symbol.operatorPlus](this: Right, a: Left, b: Right): 'right' }
    declare const left: Left, right: Right;
    export const deferred = left + right;
    left + 'wrong';
  `);
  expect(diagnostics.map((d) => d.code)).toEqual([2365, 2365, 2365, expect.any(Number), 2365]);
  expect(diagnostics[3].messageText).toContain('Symbol.deferOperation');
  expect(declaration).toContain('const good: "ok";');
  expect(declaration).toContain('const deferred: "right";');
});

const vector = `
  'use tsover';
  import 'tsover-runtime';
  interface V { [Symbol.operatorPlus](a: V, b: V): V }
`;

test('adjacent reads of the same identifier correlate even after reassignment', () => {
  const { diagnostics, declaration } = compile(
    vector +
      `
    export function local<T extends V | number>(p: T) {
      let s = p;
      s = p;
      return s + s;
    }
    export function param(s: V | number, other: V | number) {
      if (Math.random()) s = other;
      return s + s;
    }
    export function compound(s: V | number) {
      let t = s;
      t += t;
      return t;
    }
  `,
  );
  expect(diagnostics).toEqual([]);
  for (const name of ['local', 'param', 'compound']) {
    expect(declaration).toMatch(new RegExp(`function ${name}.*: (number \\| V|V \\| number);`));
  }
});

test('independent reads get one error with the first incompatible pair', () => {
  const { diagnostics, declaration } = compile(
    vector +
      `
    export function self<T extends V | number>(a: T) { return a + a; }
    export function same(a: V | number) { return a + (a); }
    function pair<T extends V | number>(a: T, b: T) { return a + b; }
    function independent(a: V | number, b: V | number) { return a + b; }
    declare function read(): V | number;
    read() + read();
    declare const obj: { readonly value: V | number };
    obj.value + obj.value;
  `,
  );
  expect(diagnostics.map((d) => d.code)).toEqual([2365, 2365, 2365, 2365]);
  expect(new Set(diagnostics.map((d) => d.start)).size).toBe(4);
  for (const diagnostic of diagnostics) {
    expect(ts.flattenDiagnosticMessageText(diagnostic.messageText, '\n')).toMatch(
      /Incompatible union members ('number' and 'V'|'V' and 'number')/,
    );
  }
  expect(declaration).toMatch(/function self.*: (number \| V|V \| number);/);
  expect(declaration).toMatch(/function same.*: (number \| V|V \| number);/);
});

test('builtin failures in mixed unions are grouped and later diagnostics survive', () => {
  const { diagnostics } = compile(
    vector +
      `
    declare const value: V | number | boolean;
    value + value;
    const unrelated: string = 42;
  `,
  );
  expect(diagnostics.map((d) => d.code)).toEqual([2365, 2322]);
  expect(ts.flattenDiagnosticMessageText(diagnostics[0].messageText, '\n')).toMatch(
    /Incompatible union members '(false|true)' and '(false|true)'/,
  );
});

test('independent operands use the compiler union complexity limit', () => {
  const members = Array.from({ length: 320 }, (_, i) => String(i)).join(' | ');
  const { diagnostics } = compile(
    vector +
      `
    declare const a: V | ${members}, b: V | ${members};
    a + b;
    a + a;
  `,
  );
  expect(diagnostics.map((d) => d.code)).toEqual([2590]);
});

function compileEnabled(compiler: typeof ts, options: ts.CompilerOptions) {
  const file = path.join(__dirname, 'fixtures', 'case.ts');
  const compilerOptions: ts.CompilerOptions = {
    target: compiler.ScriptTarget.ES2022,
    module: compiler.ModuleKind.NodeNext,
    moduleResolution: compiler.ModuleResolutionKind.NodeNext,
    types: [],
    strict: true,
    noEmit: true,
    ...options,
  };
  const host = compiler.createCompilerHost(compilerOptions);
  const read = host.readFile;
  host.readFile = (name) =>
    path.resolve(name) === file
      ? `
    import type { TsoverEnabled } from 'tsover-runtime';
    export const enabled: true = null! as TsoverEnabled;
  `
      : read(name);
  const program = compiler.createProgram([file], compilerOptions, host);
  const sourceFile = program.getSourceFile(file);
  if (!sourceFile) throw new Error(`Could not load source file: ${file}`);
  return program.getSemanticDiagnostics(sourceFile);
}

test('TsoverEnabled stays true without an explicit lib option', () => {
  expect(compileEnabled(ts, {}).map((d) => d.code)).toEqual([]);
  expect(compileEnabled(ts, { lib: ['es2022', 'dom'] }).map((d) => d.code)).toEqual([]);
  expect(compileEnabled(ts, { types: ['tsover-runtime/disable'] }).map((d) => d.code)).toEqual([
    2322,
  ]);
  expect(compileEnabled(stock as unknown as typeof ts, {}).map((d) => d.code)).toEqual([2322]);
});
