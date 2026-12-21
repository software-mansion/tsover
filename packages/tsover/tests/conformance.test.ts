import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import ts from 'tsover';
import { expect, test } from 'vitest';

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
