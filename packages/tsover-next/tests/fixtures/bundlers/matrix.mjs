// Builds one small program with every bundler tsover has a plugin for, as an
// ES module and as CommonJS where the bundler takes CommonJS, runs each
// output under Node, and prints one JSON report on its last line:
//
//   [{ "case": "webpack cjs", "result": { "plain": 9, "overloaded": [4, 6] } }, ...]
//
// with `error` instead of `result` for a build or run that failed, and
// `skipped` (and why) for a bundler that is not installed. Production
// settings throughout, so the helpers have to survive tree-shaking.
//
// Run from a project that has `tsover` and `tsover-runtime` installed, with
// the bundlers next to them: tests/packaging.rs lays one out.

import { spawnSync } from 'node:child_process';
import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const root = process.cwd();
const require = createRequire(join(root, 'package.json'));
/** A bundler installed in the project. Windows needs a URL, not a path. */
const load = (name) => import(pathToFileURL(require.resolve(name)).href);

// `Symbol.operatorPlus` is only there once tsover-runtime has run, so the
// overload works only if the helpers the rewrite binds were bundled and
// loaded. Plain numbers go through the same helpers.
const program = (exportResult) => `'use tsover';
class Vec {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
  [Symbol.operatorPlus](a, b) {
    return new Vec(a.x + b.x, a.y + b.y);
  }
}
const sum = new Vec(1, 2) + new Vec(3, 4);
const seven = 7;
const result = { plain: seven + 2, overloaded: [sum.x, sum.y] };
${exportResult}
console.log(JSON.stringify(result));
`;

/** Source files, each in a package of its own module type. */
const sources = {
  esm: { dir: 'esm', type: 'module', file: 'main.ts', code: program('export { result };') },
  cjs: { dir: 'cjs', type: 'commonjs', file: 'main.ts', code: program('module.exports = result;') },
  cts: {
    dir: 'cjs',
    type: 'commonjs',
    file: 'main.cts',
    code: program('module.exports = result;'),
  },
};

function writeSources() {
  for (const { dir, type, file, code } of Object.values(sources)) {
    mkdirSync(join(root, dir), { recursive: true });
    writeFileSync(join(root, dir, 'package.json'), JSON.stringify({ type }));
    writeFileSync(join(root, dir, file), code);
  }
}

const entry = (kind) => join(root, sources[kind].dir, sources[kind].file);

/** A fresh output directory inside the project, so bare imports resolve. */
function outDir(name) {
  const dir = join(root, 'out', name.replace(/\W+/g, '-'));
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  return dir;
}

/** Runs a bundle and reads what it printed. */
function runBundle(file) {
  const ran = spawnSync(process.execPath, [file], { cwd: root, encoding: 'utf8' });
  const last = ran.stdout.trim().split('\n').pop();
  if (ran.status !== 0 || !last) {
    throw new Error(`${file} exited with ${ran.status}:\n${ran.stdout}${ran.stderr}`);
  }
  return JSON.parse(last);
}

const plugin = (name) => require(`tsover/plugin/${name}`);

/** Each bundler: what it is installed as, and how it builds each kind. */
const bundlers = {
  vite: {
    module: 'vite',
    kinds: { client: 'esm', ssr: 'esm' },
    async build(kind, variant, dir) {
      const { build } = await load('vite');
      const output = await build({
        configFile: false,
        root,
        logLevel: 'silent',
        plugins: [plugin('vite')()],
        build: {
          ssr: variant === 'ssr' ? entry(kind) : false,
          rollupOptions: { input: entry(kind) },
          write: false,
        },
      });
      const [{ output: chunks }] = Array.isArray(output) ? output : [output];
      const file = join(dir, 'bundle.mjs');
      writeFileSync(file, chunks.find((chunk) => chunk.type === 'chunk' && chunk.isEntry).code);
      return file;
    },
  },
  rollup: {
    module: 'rollup',
    kinds: { esm: 'esm' },
    async build(kind, _variant, dir) {
      const { rollup } = await load('rollup');
      const bundle = await rollup({
        input: entry(kind),
        logLevel: 'silent',
        plugins: [plugin('rollup')()],
      });
      const file = join(dir, 'bundle.mjs');
      await bundle.write({ file, format: 'es' });
      await bundle.close();
      return file;
    },
  },
  rolldown: {
    module: 'rolldown',
    kinds: { esm: 'esm', cjs: 'cjs', cts: 'cts' },
    async build(kind, _variant, dir) {
      const { rolldown } = await load('rolldown');
      const bundle = await rolldown({
        input: entry(kind),
        platform: 'node',
        logLevel: 'silent',
        plugins: [plugin('rolldown')()],
      });
      const esm = kind === 'esm';
      const file = join(dir, esm ? 'bundle.mjs' : 'bundle.cjs');
      await bundle.write({ file, format: esm ? 'esm' : 'cjs', minify: true });
      await bundle.close();
      return file;
    },
  },
  esbuild: {
    module: 'esbuild',
    kinds: { esm: 'esm', cjs: 'cjs', cts: 'cts' },
    async build(kind, _variant, dir) {
      const esbuild = require('esbuild');
      const esm = kind === 'esm';
      const file = join(dir, esm ? 'bundle.mjs' : 'bundle.cjs');
      await esbuild.build({
        entryPoints: [entry(kind)],
        bundle: true,
        platform: 'node',
        format: esm ? 'esm' : 'cjs',
        minify: true,
        outfile: file,
        logLevel: 'silent',
        plugins: [plugin('esbuild')()],
      });
      return file;
    },
  },
  webpack: {
    module: 'webpack',
    kinds: { esm: 'esm', cjs: 'cjs', cts: 'cts' },
    build: (kind, _variant, dir) => webpackLike(require('webpack'), plugin('webpack'), kind, dir),
  },
  rspack: {
    module: '@rspack/core',
    kinds: { esm: 'esm', cjs: 'cjs', cts: 'cts' },
    build: (kind, _variant, dir) =>
      webpackLike(require('@rspack/core').rspack, plugin('rspack'), kind, dir),
  },
};

function webpackLike(compile, tsover, kind, dir) {
  const config = {
    mode: 'production',
    target: 'node',
    context: root,
    entry: entry(kind),
    output: { path: dir, filename: 'bundle.cjs', library: { type: 'commonjs2' } },
    devtool: false,
    plugins: [tsover()],
  };
  return new Promise((resolve, reject) => {
    compile(config, (error, stats) => {
      if (error) {
        reject(error);
      } else if (stats.hasErrors()) {
        reject(new Error(stats.toString({ all: false, errors: true })));
      } else {
        resolve(join(dir, 'bundle.cjs'));
      }
    });
  });
}

function installed(name) {
  try {
    require.resolve(`${name}/package.json`);
    return true;
  } catch {
    return false;
  }
}

writeSources();
const report = [];
for (const [name, bundler] of Object.entries(bundlers)) {
  for (const [variant, kind] of Object.entries(bundler.kinds)) {
    const label = variant === kind ? `${name} ${kind}` : `${name} ${variant}`;
    if (!installed(bundler.module)) {
      report.push({ case: label, skipped: `${bundler.module} is not installed` });
      continue;
    }
    try {
      const file = await bundler.build(kind, variant, outDir(label));
      report.push({ case: label, result: runBundle(file) });
    } catch (error) {
      report.push({ case: label, error: String(error?.stack ?? error).slice(0, 2000) });
    }
  }
}
console.log(JSON.stringify(report));
