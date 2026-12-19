#!/usr/bin/env node
// The swap, end to end: installs the packed tarballs into fresh projects with
// real package managers and checks what a user would see. Needs the network
// for the stock compiler and the plugin's dependencies, so it is not part of
// `cargo test`.
//
// Usage: node scripts/e2e.mjs [--pm npm,pnpm,bun,yarn] [--no-pack] [--only swap,stock,plugin]
//
// For every package manager:
//   alias         "typescript": "npm:@tsover/typescript" (here: the tarball)
//   side-by-side  stock "typescript" plus "tsover"
//   plugin        a copy of examples/vite-app, built with tsover/plugin/vite
// and once:
//   stock         stock TypeScript alone rejects the overloaded code
//
// Projects are created under target/e2e-swap/<case> and left there.

import { execFileSync, spawnSync } from 'node:child_process';
import {
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { dirname, isAbsolute, join, relative, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { readTarballs } from './tarballs.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const repo = resolve(root, '..', '..');
const runtime = join(repo, 'packages', 'tsover-runtime');
const work = join(root, 'target', 'e2e-swap');
const tarballDir = join(root, 'target', 'npm', 'tarballs');

const { values: options } = parseArgs({
  options: {
    pm: { type: 'string', default: 'npm,pnpm' },
    'no-pack': { type: 'boolean', default: false },
    only: { type: 'string', default: 'swap,stock,plugin' },
  },
});
const managers = options.pm.split(',');
const only = new Set(options.only.split(','));
const platform = `${process.platform}-${process.arch}`;
const windows = process.platform === 'win32';

if (!existsSync(join(runtime, 'dist', 'index.js'))) {
  throw new Error('build tsover-runtime first: pnpm --filter tsover-runtime build');
}
if (!options['no-pack']) {
  execFileSync('cargo', ['build', '--release'], { cwd: root, stdio: 'inherit' });
  execFileSync(process.execPath, [join(root, 'scripts', 'pack.mjs')], {
    cwd: root,
    stdio: 'inherit',
  });
}
// tsover-runtime as a tarball, like from the registry: a directory dependency
// would bring its `workspace:` dev dependencies along for some managers.
mkdirSync(work, { recursive: true });
const runtimeTarball = join(
  work,
  JSON.parse(
    execFileSync(windows ? 'npm.cmd' : 'npm', ['pack', '--json', '--pack-destination', work], {
      cwd: runtime,
      encoding: 'utf8',
      shell: windows,
    }),
  )[0].filename,
);
// The tarballs scripts/pack.mjs made last, all of one release.
const tarballs = readTarballs(tarballDir, platform);

// --- Reporting ------------------------------------------------------------------

const results = [];
function check(name, condition, detail = '') {
  results.push({ name, ok: Boolean(condition) });
  console.log(`${condition ? 'ok  ' : 'FAIL'} ${name}${condition || !detail ? '' : `\n${detail}`}`);
}

function run(command, args, cwd, extra = {}) {
  const result = spawnSync(command, args, {
    cwd,
    encoding: 'utf8',
    shell: windows && !extra.argv0,
    argv0: extra.argv0,
    env: { ...process.env, ...extra.env },
  });
  if (result.error) {
    throw result.error;
  }
  return { code: result.status, out: `${result.stdout}${result.stderr}` };
}

// --- Projects -------------------------------------------------------------------

const vec = `import { Operator } from 'tsover-runtime';

export class Vec {
  constructor(
    public x: number,
    public y: number,
  ) {}

  [Operator.plus](a: Vec, b: Vec): Vec {
    return new Vec(a.x + b.x, a.y + b.y);
  }

  [Operator.star](a: Vec, b: number): Vec;
  [Operator.star](a: number, b: Vec): Vec;
  [Operator.star](a: Vec | number, b: Vec | number): Vec {
    return typeof a === 'number'
      ? new Vec(a * (b as Vec).x, a * (b as Vec).y)
      : new Vec(a.x * (b as number), a.y * (b as number));
  }
}
`;
const main = `'use tsover';
import { Vec } from './vec.js';

const a = new Vec(1, 2);
const b = new Vec(3, 4);
const c: Vec = a + b * 2;
console.log(c.x, c.y);
`;
const bad = `'use tsover';
import { Vec } from './vec.js';

export const bad = new Vec(1, 2) + new Date(3, 4);
`;
const tsconfig = {
  compilerOptions: {
    target: 'es2022',
    module: 'nodenext',
    strict: true,
    rootDir: 'src',
    outDir: 'dist',
    skipLibCheck: true,
  },
  include: ['src'],
};

function fresh(name) {
  const dir = join(work, name);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  return dir;
}

function fileSpec(spec) {
  return `file:${spec}`;
}

/**
 * Writes package.json (and the package manager's own config) with the
 * platform package pinned to its tarball, then installs.
 */
function install(pm, dir, dependencies, devDependencies) {
  const pin = { [`@tsover/typescript-${platform}`]: fileSpec(tarballs.platform) };
  const manifest = { name: 'e2e', private: true, type: 'module', dependencies, devDependencies };
  if (pm === 'npm' || pm === 'bun') {
    manifest.overrides = pin;
  } else if (pm === 'yarn') {
    manifest.resolutions = pin;
  }
  writeFileSync(join(dir, 'package.json'), `${JSON.stringify(manifest, null, 2)}\n`);
  if (pm === 'pnpm') {
    // Also stops pnpm from treating the repository as this project's workspace.
    const yaml = Object.entries(pin)
      .map(([name, spec]) => `  '${name}': '${spec}'`)
      .join('\n');
    writeFileSync(
      join(dir, 'pnpm-workspace.yaml'),
      `overrides:\n${yaml}\nstrictDepBuilds: false\n`,
    );
  }
  if (pm === 'yarn') {
    writeFileSync(join(dir, 'yarn.lock'), '');
    // The age gate would quarantine a TypeScript release younger than a day.
    writeFileSync(
      join(dir, '.yarnrc.yml'),
      'nodeLinker: pnp\nenableGlobalCache: false\nnpmMinimalAgeGate: 0\n',
    );
  }
  const args = {
    npm: ['install', '--no-audit', '--no-fund'],
    pnpm: ['install'],
    bun: ['install'],
    yarn: ['install'],
  }[pm];
  const result = run(pm, args, dir, { env: { YARN_ENABLE_IMMUTABLE_INSTALLS: 'false' } });
  check(`${relative(work, dir)}: ${pm} install`, result.code === 0, result.out);
  return result.code === 0;
}

/** Runs a package bin the way `npx <bin>` would. */
function bin(pm, dir, name, args) {
  if (pm === 'yarn') {
    return run('yarn', [name, ...args], dir);
  }
  const exe = join(dir, 'node_modules', '.bin', windows ? `${name}.cmd` : name);
  return run(exe, args, dir);
}

/** Where the binary found the stock compiler (the overlay records it). */
/**
 * Whether `path` lies in `dir`, compared by real path: the compiler names
 * the file it runs, while `dir` may reach the scratch directory through a
 * symlink (as `/tmp` does on macOS).
 */
function within(path, dir) {
  if (!existsSync(path)) {
    return false;
  }
  const inside = relative(realpathSync(dir), realpathSync(path));
  return inside !== '' && !inside.startsWith('..') && !isAbsolute(inside);
}

function compilerSource(pm, dir, tsoverBin) {
  let where;
  if (tsoverBin) {
    where = bin(pm, dir, 'tsover', ['where']);
  } else {
    // The platform package, resolved from `typescript` the way getExePath does.
    const resolved = run(
      process.execPath,
      [
        '-e',
        `const { createRequire } = require('node:module');
const manifest = require('node:fs').realpathSync(require.resolve('typescript/package.json'));
console.log(createRequire(manifest).resolve('@tsover/typescript-${platform}/package.json'));`,
      ],
      dir,
    );
    const exe = join(dirname(resolved.out.trim()), 'lib', windows ? 'tsc.exe' : 'tsc');
    // The executable acts as `tsc` unless told otherwise.
    where = run(exe, ['where'], dir, { argv0: 'tsover' });
  }
  const libs = /^libs:\s+(.*)$/m.exec(where.out)?.[1];
  if (!libs) {
    return `(no answer: ${where.out.trim()})`;
  }
  return readFileSync(join(libs, '.tsover-overlay'), 'utf8').split('\n')[1];
}

function writeSources(dir) {
  mkdirSync(join(dir, 'src'));
  writeFileSync(join(dir, 'tsconfig.json'), JSON.stringify(tsconfig, null, 2));
  writeFileSync(join(dir, 'src', 'vec.ts'), vec);
  writeFileSync(join(dir, 'src', 'main.ts'), main);
  writeFileSync(join(dir, 'src', 'bad.ts'), bad);
}

function swap(pm, form) {
  const dir = fresh(`${pm}-${form}`);
  writeSources(dir);
  const dependencies = { 'tsover-runtime': fileSpec(runtimeTarball) };
  const devDependencies =
    form === 'alias'
      ? { typescript: fileSpec(tarballs.typescript) }
      : { typescript: '7.1.2', tsover: fileSpec(tarballs.tsover) };
  if (!install(pm, dir, dependencies, devDependencies)) {
    return;
  }
  const label = `${pm}-${form}`;
  const tsc = (args) =>
    form === 'alias' ? bin(pm, dir, 'tsc', args) : bin(pm, dir, 'tsover', ['tsc', ...args]);

  const rejected = tsc(['-p', '.', '--pretty', 'false']);
  const errors = rejected.out.split('\n').filter((line) => line.includes('error TS'));
  check(
    `${label}: a bad operand pair is TS2365 at the operator, and the rest is accepted`,
    rejected.code !== 0 &&
      errors.length === 1 &&
      errors[0].startsWith(
        "src/bad.ts(4,20): error TS2365: Operator '+' cannot be applied to types 'Vec' and 'Date'.",
      ),
    rejected.out,
  );

  rmSync(join(dir, 'src', 'bad.ts'));
  const accepted = tsc(['-p', '.']);
  check(`${label}: overloaded code type-checks`, accepted.code === 0, accepted.out);

  const emitted = tsc(['-p', '.', '--rewriteOperators']);
  const ran = run(process.execPath, [join('dist', 'main.js')], dir);
  check(
    `${label}: --rewriteOperators output runs under Node`,
    emitted.code === 0 && ran.code === 0 && ran.out.trim() === '7 10',
    `${emitted.out}\n${ran.out}`,
  );

  if (form === 'side-by-side') {
    // Both print `Version 7.1.2`; only stock TypeScript rejects the overloads.
    const stock = bin(pm, dir, 'tsc', ['-p', '.', '--noEmit', '--pretty', 'false']);
    check(
      `${label}: \`tsc\` is still stock TypeScript`,
      stock.code !== 0 && stock.out.includes("error TS2365: Operator '+' cannot be applied"),
      stock.out,
    );
  }

  if (pm !== 'yarn') {
    const source = compilerSource(pm, dir, form !== 'alias');
    check(
      `${label}: the binary runs the stock compiler installed with it`,
      within(source, dir),
      source,
    );
  }

  if (form === 'alias') {
    // The TypeScript API client must start tsover, not the stock compiler.
    writeFileSync(
      join(dir, 'api.mjs'),
      `const cp = process.getBuiltinModule('node:child_process');
const spawned = [];
const spawn = cp.spawn;
cp.spawn = (exe, args, options) => (spawned.push(exe), spawn(exe, args, options));
const { createRequire } = await import('node:module');
const require = createRequire(import.meta.url);
const manifest = require('typescript/package.json');
const failed = [];
for (const key of Object.keys(manifest.exports)) {
  const specifier = key === '.' ? 'typescript' : 'typescript/' + key.slice(2);
  try {
    key.endsWith('.json') ? require(specifier) : await import(specifier);
  } catch (error) {
    failed.push(specifier + ': ' + error.message);
  }
}
const { API } = await import('typescript/async');
const api = new API({ cwd: process.cwd() });
const parsed = await api.parseConfigFile('tsconfig.json');
await api.close();
const sync = await import('typescript/sync');
const syncApi = new sync.API({ cwd: process.cwd() });
syncApi.parseConfigFile('tsconfig.json');
syncApi.close();
// The overloaded code type-checks through the API too.
const checker = new API({ cwd: process.cwd() });
const program = await checker.createProgram(parsed.fileNames, parsed.options);
const errors = (await program.getSemanticDiagnostics()).map((d) => d.code + ' ' + d.text);
await checker.close();
console.log(JSON.stringify({ failed, files: parsed.fileNames.length, spawned, errors, version: require('typescript').version }));
`,
    );
    const api =
      pm === 'yarn'
        ? run('yarn', ['node', 'api.mjs'], dir)
        : run(process.execPath, ['api.mjs'], dir);
    let report;
    try {
      report = JSON.parse(api.out.trim().split('\n').pop());
    } catch {
      report = undefined;
    }
    check(
      `${label}: every stock export resolves, the API client spawns tsover, and it accepts the overloads`,
      report &&
        report.failed.length === 0 &&
        report.files === 2 &&
        report.version === '7.1.2' &&
        report.spawned.length === 3 &&
        report.errors.length === 0 &&
        report.spawned.every((exe) =>
          exe.includes(`@tsover${windows ? '\\' : '/'}typescript-${platform}`),
        ),
      api.out,
    );
  }
}

function stockOnly(pm) {
  const dir = fresh(`${pm}-stock`);
  writeSources(dir);
  rmSync(join(dir, 'src', 'bad.ts'));
  if (!install(pm, dir, { 'tsover-runtime': fileSpec(runtimeTarball) }, { typescript: '7.1.2' })) {
    return;
  }
  const result = bin(pm, dir, 'tsc', ['-p', '.', '--pretty', 'false']);
  check(
    `${pm}-stock: stock TypeScript rejects the same overloaded code`,
    result.code !== 0 && result.out.includes("error TS2365: Operator '+' cannot be applied"),
    result.out,
  );
}

// --- The bundler plugin -----------------------------------------------------------

/** Decodes source map `mappings` into absolute segments per generated line. */
function decodeMappings(mappings) {
  const digits = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  const state = [0, 0, 0, 0];
  return mappings.split(';').map((line) => {
    let column = 0;
    return line
      .split(',')
      .filter(Boolean)
      .map((field) => {
        const values = [];
        let value = 0;
        let shift = 0;
        for (const char of field) {
          const digit = digits.indexOf(char);
          value += (digit & 31) << shift;
          if (digit & 32) {
            shift += 5;
          } else {
            values.push(value & 1 ? -(value >> 1) : value >> 1);
            value = 0;
            shift = 0;
          }
        }
        column += values[0];
        for (let index = 1; index < values.length; index++) {
          state[index - 1] += values[index];
        }
        return { column, source: state[0], line: state[1], originalColumn: state[2] };
      });
  });
}

function plugin(pm) {
  const dir = fresh(`${pm}-plugin`);
  const example = join(repo, 'examples', 'vite-app');
  for (const entry of ['index.html', 'public', 'src', 'tsconfig.json', 'vite.config.ts']) {
    cpSync(join(example, entry), join(dir, entry), { recursive: true });
  }
  if (
    !install(
      pm,
      dir,
      { 'tsover-runtime': fileSpec(runtimeTarball) },
      {
        typescript: fileSpec(tarballs.typescript),
        tsover: fileSpec(tarballs.tsover),
        vite: '7.3.1',
      },
    )
  ) {
    return;
  }
  const label = `${pm}-plugin`;
  // The example's own `"build": "tsc && vite build"`, with source maps.
  if (pm === 'yarn') {
    // Stock TypeScript 7 cannot resolve `vite/client` through Plug'n'Play either.
    console.log(`skip ${label}: type-checking (TypeScript 7 resolves no types under Plug'n'Play)`);
  } else {
    const typecheck = bin(pm, dir, 'tsc', []);
    check(
      `${label}: the example type-checks with its "tsover" lib entry`,
      typecheck.code === 0,
      typecheck.out,
    );
  }
  const build = bin(pm, dir, 'vite', ['build', '--sourcemap']);
  check(`${label}: vite build`, build.code === 0, build.out);
  if (build.code !== 0) {
    return;
  }
  const assets = join(dir, 'dist', 'assets');
  const bundle = readdirSync(assets).find((name) => name.endsWith('.js'));
  const code = readFileSync(join(assets, bundle), 'utf8');
  // The helpers are imported, so the minifier renames them: `a * 2` and
  // `2 * a` are calls of one function, whatever it is called.
  const calls = /\w+\(\w+,\w+\),\w+=([\w$]+)\(\w+,2\),\w+=\1\(2,\w+\)/.exec(code);
  check(
    `${label}: operators in the 'use tsover' file became runtime calls`,
    calls !== null,
    code.slice(-600),
  );
  if (!calls) {
    return;
  }
  const mul = `${calls[1]}(2,`;

  // Run it, with just enough of a DOM.
  writeFileSync(
    join(dir, 'run.mjs'),
    `const elements = {};
globalThis.document = {
  createElement: () => ({ relList: { supports: () => true } }),
  querySelector: (selector) => (elements[selector] ??= { innerHTML: '', addEventListener() {} }),
};
await import(${JSON.stringify(pathToFileURL(join(assets, bundle)).href)});
console.log(elements['#app'].innerHTML.replace(/\\s+/g, ' '));
`,
  );
  const ran = run(process.execPath, ['run.mjs'], dir);
  check(
    `${label}: the bundle runs and computes with the overloads`,
    ran.out.includes('a + b = (7, 10)') &&
      ran.out.includes('a * 2 = (8, 12)') &&
      ran.out.includes('2 * a = (8, 12)'),
    ran.out,
  );

  // The final source map leads from the rewritten call back to `2 * a` in
  // src/main.ts, through Vite's own transforms.
  const map = JSON.parse(readFileSync(join(assets, `${bundle}.map`), 'utf8'));
  const lines = decodeMappings(map.mappings);
  const generatedLine = code.split('\n').findIndex((line) => line.includes(mul));
  const generatedColumn = code.split('\n')[generatedLine].indexOf(mul) + mul.length - 2;
  const segment = lines[generatedLine].findLast((candidate) => candidate.column <= generatedColumn);
  const source = map.sources[segment.source];
  const original = map.sourcesContent[segment.source].split('\n')[segment.line];
  check(
    `${label}: the source map points at the operand in src/main.ts`,
    source.endsWith('src/main.ts') &&
      original === 'const e = 2 * a;' &&
      segment.originalColumn === original.indexOf('2'),
    JSON.stringify({ source, line: segment.line, column: segment.originalColumn, original }),
  );
}

for (const pm of managers) {
  if (only.has('swap')) {
    swap(pm, 'alias');
    swap(pm, 'side-by-side');
  }
  if (only.has('plugin')) {
    plugin(pm);
  }
}
if (only.has('stock')) {
  stockOnly(managers[0]);
}

const failed = results.filter((result) => !result.ok);
console.log(`\n${results.length - failed.length} passed, ${failed.length} failed`);
process.exitCode = failed.length === 0 ? 0 : 1;
