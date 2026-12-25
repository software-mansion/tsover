import assert from 'node:assert/strict';
import { copyFile, mkdir, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';

const root = resolve(import.meta.dir, '..');

type Run = (args: string[], success?: boolean) => Promise<string>;

/**
 * Checks generic operands, and that incremental builds can replay tsover's
 * diagnostics. `run` starts the packaged compiler in `dir`.
 */
export async function testChecker(dir: string, run: Run) {
  async function project(name: string, fixture: string) {
    const out = join(dir, name);
    await mkdir(out, { recursive: true });
    await copyFile(join(root, '../tsover-runtime/src/index.ts'), join(out, 'runtime.ts'));
    await copyFile(join(root, 'tests', fixture), join(out, 'index.ts'));
    const compilerOptions = {
      target: 'es2022',
      module: 'esnext',
      lib: ['es2022'],
      strict: true,
      types: [],
      incremental: true,
      declaration: true,
      outDir: 'out',
    };
    await writeFile(
      join(out, 'tsconfig.json'),
      JSON.stringify({ compilerOptions, files: ['index.ts'] }),
    );
    return out;
  }

  async function valid() {
    const out = await project('checker-valid', 'generics.ts');
    await run(['-p', out, '--pretty', 'false']);
    const dts = await readFile(join(out, 'out/index.d.ts'), 'utf8');
    for (const key of ['nonNull', 'conditional', 'excluded', 'defined'])
      assert.match(dts, new RegExp(`function ${key}<.*: (number \\| V|V \\| number);`), dts);
    assert.match(dts, /function sameOperand<.*: V \| W \| undefined;/, dts);
  }

  // The buildinfo stores message keys only. An unchanged second build must
  // look them up instead of using the messages from the checker.
  async function invalid(flag: '-p' | '-b') {
    const out = await project('checker-invalid' + flag, 'generics-invalid.ts');
    const source = await readFile(join(out, 'index.ts'), 'utf8');
    const expected = source
      .split('\n')
      .flatMap((line, i) =>
        [...(line.split(/\/[/*]/)[1] ?? '').matchAll(/TS\d+/g)].map((code) => `${i + 1} ${code}`),
      );
    const args = [flag, out, '--pretty', 'false'];
    const first = await run(args, false);
    const actual = [...first.matchAll(/index\.ts\((\d+),\d+\): error (TS\d+)/g)].map(
      ([, line, code]) => `${line} ${code}`,
    );
    assert.deepEqual(actual.toSorted(), expected.toSorted(), first);
    assert.match(first, /Incompatible union members/);
    assert.equal(await run(args, false), first);
  }

  await Promise.all([valid(), invalid('-p'), invalid('-b')]);
}
