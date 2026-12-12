import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';

function project(t) {
  const dir = mkdtempSync(join(tmpdir(), 'tsover-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  symlinkSync(resolve('node_modules'), join(dir, 'node_modules'), 'dir');
  writeFileSync(
    join(dir, 'tsconfig.json'),
    JSON.stringify({
      compilerOptions: {
        strict: true,
        module: 'esnext',
        target: 'es2022',
        noEmit: true,
        types: [],
      },
      contentMappers: [{ package: 'tsover-mapper', extensions: ['.custom'] }],
    }),
  );
  return dir;
}

for (const name of ['tsc', 'tsrs']) {
  const compiler = resolve('node_modules/.bin', name);
  const check = (cwd) =>
    spawnSync(compiler, ['--runExternalCode', '--pretty', 'false'], {
      cwd,
      encoding: 'utf8',
      timeout: 15000,
    });

  test(name + ' checks imports from both custom extensions', () => {
    const result = check(process.cwd());
    assert.equal(result.status, 0, result.stdout + result.stderr);
  });

  test(name + ' checks primitive operations in global scripts without the runtime', (t) => {
    const dir = project(t);
    for (const file of ['one.custom', 'two.custom']) {
      copyFileSync('../tests/primitives.custom', join(dir, file));
    }
    const result = check(dir);
    assert.equal(result.status, 0, result.stdout + result.stderr);
  });

  test(name + ' respects extension and scope boundaries and maps diagnostics', (t) => {
    const dir = project(t);
    const setup = `import type { Vector } from ${JSON.stringify(resolve('vector'))};
declare let a: Vector, b: Vector;`;
    writeFileSync(
      join(dir, 'mapped.custom'),
      `${setup}
function add() {
  'use gpu';
  const ok: Vector = a + b;
  const bad = a + 1;
  const fixed = a;
  fixed += b;
}
a + b;
`,
    );
    writeFileSync(join(dir, 'ordinary.ts'), `'use tsover';\n${setup}\na + b;\n`);
    writeFileSync(join(dir, 'ignored.tsover'), 'const invalid: number = false;');
    const result = check(dir);
    const errors = [...result.stdout.matchAll(/^(.+\(\d+,\d+\)): error (TS\d+)/gm)].map(
      ([, location, code]) => [location, code],
    );
    assert.deepEqual(
      errors,
      [
        ['mapped.custom(6,17)', 'TS2769'],
        ['mapped.custom(8,3)', 'TS2588'],
        ['mapped.custom(10,1)', 'TS2365'],
        ['ordinary.ts(4,1)', 'TS2365'],
      ],
      result.stdout + result.stderr,
    );
  });
}
