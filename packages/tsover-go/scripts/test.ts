import { $ } from 'bun';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { copyFile, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { parseArgs } from 'node:util';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { testChecker } from './checker-tests';
import { checkHover } from './hover';
import { withDeadline } from './process';
import { releases } from './releases';

const { values } = parseArgs({ options: { packed: { type: 'string' } } });
const root = resolve(import.meta.dir, '..');
const runtime = resolve(root, '../tsover-runtime/src');

async function test(version: string, dir: string) {
  const out = values.packed
    ? resolve(values.packed)
    : join(root, 'typescript-go', version, 'built/npm');
  const main = join(out, `tsover-${version}.tgz`);
  const native = join(out, `tsover-tsover-${process.platform}-${process.arch}-${version}.tgz`);
  await $`npm install --prefix . --ignore-scripts --prefer-offline --no-audit --no-fund --no-package-lock ${main} ${native}`.cwd(
    dir,
  );

  // Check declarations as a downstream consumer with the matching stock
  // compiler. Keep it in a separate prefix so the two tsc bins cannot collide.
  await $`npm install --prefix stock --prefer-offline --ignore-scripts --no-audit --no-fund --no-package-lock typescript@${version}`.cwd(
    dir,
  );

  // npm aliases install the launcher in a directory called "typescript".
  // It must still find @tsover's binary by its manifest name.
  const alias = join(dir, 'alias');
  await $`npm install --prefix ${alias} --ignore-scripts --offline --no-audit --no-fund --no-package-lock typescript@file:${main} ${native}`.cwd(
    dir,
  );

  const bin = join(dir, 'node_modules/tsover/bin/tsc');
  // Drain both streams while Node waits for the native executable. Bun's
  // synchronous spawn can time out on Windows without reporting any output.
  async function run(args: string[], success = true, launcher = bin) {
    const proc = spawn('node', [launcher, ...args], {
      cwd: dir,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '',
      stderr = '';
    proc.stdout.setEncoding('utf8').on('data', (chunk) => {
      stdout += chunk;
    });
    proc.stderr.setEncoding('utf8').on('data', (chunk) => {
      stderr += chunk;
    });
    const command = `${launcher} ${args.join(' ')}`;
    const [exit, signal] = await withDeadline(proc, 90000, () => once(proc, 'close')).catch(
      (cause) => {
        throw new Error(`${command}: ${cause.message}\n${stdout}${stderr}`, { cause });
      },
    );
    const output = stdout + stderr;
    assert(
      exit !== null && !signal && (exit === 0) === success,
      `${command} (exit ${exit}, signal ${signal})\n${output}`,
    );
    return output;
  }
  const stock = join(dir, 'stock/node_modules/typescript/bin/tsc');
  const aliased = join(alias, 'node_modules/typescript/bin/tsc');
  const checkDeclarations = (file = 'out/index.d.ts') =>
    run(
      ['--ignoreConfig', '--noEmit', '--strict', '--target', 'es2022', '--module', 'esnext', file],
      true,
      stock,
    );
  assert.equal((await run(['--version'], true, stock)).trim(), 'Version ' + version);
  assert.equal((await run(['--version'], true, aliased)).trim(), 'Version ' + version + '+tsover');
  assert.equal((await run(['--version'])).trim(), 'Version ' + version + '+tsover');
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
  await run(['-b']);
  const info = JSON.parse(await readFile(join(dir, 'out/tsconfig.tsbuildinfo'), 'utf8'));
  assert.equal(info.version, version + '+tsover');
  assert.doesNotMatch(await run(['-b', '--listEmittedFiles']), /TSFILE:/);
  const dts = await readFile(join(dir, 'out/index.d.ts'), 'utf8');
  for (const key of ['result', 'right', 'chain'])
    assert.match(dts, new RegExp(`const ${key}: Vector;`));
  assert.match(dts, /const deferred: ["']deferred["'];/);
  assert.match(dts, /function narrowed\(.*\): Vector;/);
  for (const key of ['pair', 'mixed', 'reassigned'])
    assert.match(dts, new RegExp(`function ${key}.*: (number \\| Vector|Vector \\| number);`));
  assert.match(dts, /function unbox<T>.*: T;/);
  assert.match(dts, /const tupleResult: ["']ok["'];/);
  assert.match(await readFile(join(dir, 'out/index.js'), 'utf8'), /result = v \+ v/);
  assert.doesNotMatch(await run(['--explainFiles', '--noEmit']), /lib\.tsover\.d\.ts/);
  await run(['--lib', 'es2022,tsover', '--noEmit']);
  assert.equal(
    (await run(['--listFilesOnly', '--lib', 'es2022,tsover'])).match(/lib\.tsover\.d\.ts/g)?.length,
    1,
  );
  assert.doesNotMatch(
    await run(['--ignoreConfig', '--listFilesOnly', '--noLib', 'index.ts']),
    /lib\.tsover\.d\.ts/,
  );
  assert.match(await run(['--extendedDiagnostics', '--noEmit']), /Files:/);
  if (version === '7.1.2') await run(['--disableDynamicImportExtensionRewriting', '--noEmit']);
  await checkDeclarations();
  await checkHover(dir, bin, source);
  await copyFile(join(root, 'tests/api.mjs'), join(dir, 'api.mjs'));
  await run([version], true, join(dir, 'api.mjs'));

  await copyFile(join(root, 'tests/invalid.ts'), file);
  const errors = await run(['--pretty', 'false'], false);
  assert.deepEqual(
    errors.match(/TS\d+/g),
    [
      'TS19002',
      'TS2365',
      'TS2365',
      'TS2365',
      'TS19003',
      'TS2365',
      'TS2365',
      'TS2365',
      'TS2365',
      'TS2365',
      'TS2322',
    ],
    errors,
  );
  assert.equal(errors.match(/Incompatible union members/g)?.length, 4, errors);
  assert.match(errors, /Incompatible union members ('V' and 'number'|'number' and 'V')/);
  assert.doesNotMatch(await readFile(join(dir, 'out/index.d.ts'), 'utf8'), /escaped: T;/);
  await checkDeclarations();

  const prelude = `import './runtime';
interface V { [Symbol.operatorPlus](a: V, b: V): V }
declare const a: V;\n`;
  const members = Array.from({ length: 320 }, (_, i) => i).join(' | ');
  await writeFile(
    file,
    `'use tsover';\n${prelude}declare const x: V | ${members}, y: V | ${members}; x + y; x + x;`,
  );
  assert.deepEqual((await run(['--noEmit', '--pretty', 'false'], false)).match(/TS\d+/g), [
    'TS2590',
  ]);
  await writeFile(
    file,
    prelude +
      `function gpu() { 'use gpu'; return a + a; }
function local() { 'use tsover'; return a + a; }\n`,
  );
  await run(['-b']);
  await writeFile(file, prelude + 'export const outside = a + a;');
  const diagnostics = await run(['-b', '--pretty', 'false'], false);
  assert.doesNotMatch(diagnostics, /TS19000/);
  assert.match(diagnostics, /TS2365/);
  await writeFile(
    file,
    `'use tsover';\n${prelude}interface W { [Symbol.operatorPlus](a: W, b: W): string }
declare let w: W; w += w;`,
  );
  assert.match(await run(['--noEmit'], false), /TS2322/);
  await copyFile(join(runtime, 'disable.d.ts'), join(dir, 'disable.d.ts'));
  await writeFile(
    file,
    `'use tsover';\n${prelude}const off: import('./runtime').TsoverEnabled = false; export const disabled = a + a;`,
  );
  const disabled = await run(['--noEmit'], false);
  assert.doesNotMatch(disabled, /TS19001/);
  assert.match(disabled, /TS2365/);
  assert.doesNotMatch(disabled, /TS2322/);
  await testChecker(dir, run);
  await checkDeclarations('checker-valid/out/index.d.ts');
  // Supply just the core types ourselves so --noLib can check the marker.
  await writeFile(
    file,
    'const off: typeof globalThis extends { __tsover__enabled: true } ? true : false = false;',
  );
  const lib = `node_modules/@tsover/tsover-${process.platform}-${process.arch}/lib/lib.es5.d.ts`;
  await run(['--ignoreConfig', '--noLib', '--noEmit', 'index.ts', lib]);
  // Check resolution from each install, including the alias-only project.
  for (const [prefix, name] of [
    [dir, 'tsover'],
    [alias, 'typescript'],
  ]) {
    const script = join(prefix, 'plugin.mjs');
    await copyFile(join(root, 'tests/plugin.mjs'), script);
    await run([name], true, script);
    const viteConfig = join(prefix, 'vite.config.mts');
    await writeFile(viteConfig, `import plugin from '${name}/plugin/vite'; plugin();`);
    await run([
      '--ignoreConfig',
      '--noEmit',
      '--strict',
      '--skipLibCheck',
      '--module',
      'nodenext',
      viteConfig,
    ]);
  }
  console.log(`Passed tsover ${version}`);
}

for (const version of Object.keys(releases)) {
  if (!values.packed) await $`bun scripts/patch.ts ${version}`.cwd(root);
  const dir = await mkdtemp(join(tmpdir(), 'tsover-go-'));
  try {
    await test(version, dir);
  } finally {
    await rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
}
