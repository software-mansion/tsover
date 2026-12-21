import { $ } from 'bun';
import assert from 'node:assert/strict';
import { copyFile, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { checkHover } from './hover';
import { releases } from './releases';

const root = resolve(import.meta.dir, '..');
const runtime = resolve(root, '../tsover-runtime/src');

async function test(version: string, dir: string) {
  const out = join(root, 'typescript-go', version, 'built/npm');
  const main = join(out, `tsover-${version}.tgz`);
  const native = join(out, `tsover-tsover-${process.platform}-${process.arch}-${version}.tgz`);
  await $`npm install --prefix . --ignore-scripts --offline --no-audit --no-fund --no-package-lock ${main} ${native}`.cwd(
    dir,
  );

  const bin = join(dir, 'node_modules/tsover/bin/tsc');
  function run(args: string[], success = true) {
    const proc = Bun.spawnSync(['node', bin, ...args], { cwd: dir, timeout: 30000 });
    const output = proc.stdout.toString() + proc.stderr.toString();
    assert.equal(proc.exitCode === 0, success, `tsc ${args.join(' ')}\n${output}`);
    return output;
  }
  assert.equal(run(['--version']).trim(), 'Version ' + version + '+tsover');
  await copyFile(join(runtime, 'index.ts'), join(dir, 'runtime.ts'));
  const config = {
    compilerOptions: {
      target: 'es2022',
      module: 'esnext',
      lib: ['es2022'],
      strict: true,
      types: [],
      incremental: true,
      declaration: true,
      outDir: 'out',
    },
  };
  await writeFile(join(dir, 'tsconfig.json'), JSON.stringify(config));
  const file = join(dir, 'index.ts');
  const source = await readFile(join(root, 'tests/operators.ts'), 'utf8');
  await writeFile(file, source);
  run(['-b']);
  const info = JSON.parse(await readFile(join(dir, 'out/tsconfig.tsbuildinfo'), 'utf8'));
  assert.equal(info.version, version + '+tsover');
  assert.doesNotMatch(run(['-b', '--listEmittedFiles']), /TSFILE:/);
  const dts = await readFile(join(dir, 'out/index.d.ts'), 'utf8');
  for (const key of ['result', 'right', 'chain'])
    assert.match(dts, new RegExp(`const ${key}: Vector;`));
  assert.match(dts, /const deferred: ["']deferred["'];/);
  assert.match(dts, /function narrowed\(.*\): Vector;/);
  for (const key of ['pair', 'mixed'])
    assert.match(dts, new RegExp(`function ${key}.*: (number \\| Vector|Vector \\| number);`));
  assert.match(await readFile(join(dir, 'out/index.js'), 'utf8'), /result = v \+ v/);
  assert.match(run(['--explainFiles', '--noEmit']), /lib\.tsover\.d\.ts/);
  assert.equal(
    run(['--listFilesOnly', '--lib', 'es2022,tsover']).match(/lib\.tsover\.d\.ts/g)?.length,
    1,
  );
  assert.doesNotMatch(
    run(['--ignoreConfig', '--listFilesOnly', '--noLib', 'index.ts']),
    /lib\.tsover\.d\.ts/,
  );
  assert.match(run(['--extendedDiagnostics', '--noEmit']), /Files:/);
  if (version === '7.1.2') run(['--disableDynamicImportExtensionRewriting', '--noEmit']);
  await checkHover(dir, bin, source);
  await copyFile(join(root, 'tests/api.mjs'), join(dir, 'api.mjs'));
  await $`node api.mjs ${version}`.cwd(dir);

  const prelude = `import './runtime';
interface V { [Symbol.operatorPlus](a: V, b: V): V }
declare const a: V;\n`;
  await writeFile(
    file,
    prelude +
      `function gpu() { 'use gpu'; return a + a; }
function local() { 'use tsover'; return a + a; }\n`,
  );
  run(['-b']);
  await writeFile(file, prelude + 'export const outside = a + a;');
  const diagnostics = run(['-b', '--pretty', 'false'], false);
  assert.match(diagnostics, /TS19000/);
  assert.match(diagnostics, /TS2365/);
  await writeFile(
    file,
    `'use tsover';\n${prelude}interface W { [Symbol.operatorPlus](a: W, b: W): string }
declare let w: W; w += w;`,
  );
  assert.match(run(['--noEmit'], false), /TS2322/);
  await copyFile(join(runtime, 'disable.d.ts'), join(dir, 'disable.d.ts'));
  await writeFile(
    file,
    `'use tsover';\n${prelude}const off: import('./runtime').TsoverEnabled = false; export const disabled = a + a;`,
  );
  const disabled = run(['--noEmit'], false);
  assert.match(disabled, /TS19001/);
  assert.match(disabled, /TS2365/);
  assert.doesNotMatch(disabled, /TS2322/);
  console.log(`Passed tsover ${version}`);
}

for (const version of Object.keys(releases)) {
  await $`bun scripts/patch.ts ${version}`.cwd(root);
  const dir = await mkdtemp(join(tmpdir(), 'tsover-go-'));
  try {
    await test(version, dir);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
