#!/usr/bin/env node
// Assembles the npm packages from a release build, as directories and
// `npm pack` tarballs:
//
//   target/npm/typescript/          @tsover/typescript           drop-in `typescript`
//   target/npm/platform-<p>/        @tsover/typescript-<p>       the native binary
//   target/npm/tsover/              tsover                       CLI and bundler plugins
//   target/npm/tarballs/*.tgz
//   target/npm/tarballs/index.json   which tarball is which, and of which version,
//                                    for the test harnesses (scripts/tarballs.mjs)
//
// Usage: node scripts/pack.mjs [options]
//   --binary <path>        tsover executable (default: target/release/tsover[.exe])
//   --platform <os-arch>   platform of that binary (default: this machine's)
//   --version <version>    version of all three packages (default: Cargo.toml's).
//                          @tsover/typescript stands in for `typescript`, so other
//                          packages' `typescript` peer ranges must accept it: the
//                          major and minor are those of the wrapped TypeScript, and
//                          the patch is tsover's own, never below TypeScript's
//                          (7.1.2, 7.1.3, ... for TypeScript 7.1.2)
//   --platforms <list>     platforms the main packages depend on, comma separated,
//                          or `all` for every published one (default: --platform)
//   --only-platform        build the platform package only (for CI matrix jobs)
//   --out <dir>            output directory (default: target/npm)
//   --no-tarballs          skip `npm pack`

import { execFileSync } from 'node:child_process';
import {
  appendFileSync,
  chmodSync,
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(join(root, 'package.json'));

/** Platforms a release publishes, as `process.platform-process.arch`. */
export const PLATFORMS = [
  'darwin-arm64',
  'darwin-x64',
  'linux-arm64',
  'linux-x64',
  'win32-arm64',
  'win32-x64',
];

const { values: options } = parseArgs({
  options: {
    binary: { type: 'string' },
    platform: { type: 'string', default: `${process.platform}-${process.arch}` },
    version: { type: 'string' },
    platforms: { type: 'string' },
    'only-platform': { type: 'boolean', default: false },
    out: { type: 'string', default: join(root, 'target', 'npm') },
    'no-tarballs': { type: 'boolean', default: false },
  },
});

const platform = options.platform;
const [os, cpu] = platform.split('-');
const exeName = os === 'win32' ? 'tsc.exe' : 'tsc';
const binary = resolve(
  options.binary ?? join(root, 'target', 'release', os === 'win32' ? 'tsover.exe' : 'tsover'),
);
const cargoVersion = /^version\s*=\s*"([^"]+)"/m.exec(
  readFileSync(join(root, 'Cargo.toml'), 'utf8'),
)[1];
const platforms =
  options.platforms === 'all'
    ? PLATFORMS
    : (options.platforms?.split(',').map((name) => name.trim()) ?? [platform]);
const out = resolve(options.out);

// The stock compiler this release wraps: the `typescript-native` dev
// dependency, pinned to an exact version.
const ownManifest = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
const stockVersion = /^npm:typescript@(\d+\.\d+\.\d+)$/.exec(
  ownManifest.devDependencies['typescript-native'],
)?.[1];
if (!stockVersion) {
  throw new Error('package.json must pin typescript-native to an exact npm:typescript@x.y.z');
}
const version = options.version ?? cargoVersion;
checkVersion(version, stockVersion);
const stockDir = dirname(require.resolve('typescript-native/package.json'));
const stockManifest = JSON.parse(readFileSync(join(stockDir, 'package.json'), 'utf8'));
if (stockManifest.version !== stockVersion) {
  throw new Error(
    `installed typescript-native is ${stockManifest.version}, expected ${stockVersion}: run pnpm install`,
  );
}

/**
 * `x.y.z` as numbers; nothing for anything else: prereleases, and numbers
 * with leading zeros, which are not valid semver (`7.1.02`).
 */
function parseVersion(text) {
  return /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.exec(text)?.slice(1).map(Number);
}

/**
 * Refuses a version that `typescript` peer dependency ranges would not accept
 * for TypeScript `stock`, or that misstates which release is wrapped.
 */
function checkVersion(candidate, stock) {
  const [major, minor, patch] = parseVersion(candidate) ?? [];
  const [stockMajor, stockMinor, stockPatch] = parseVersion(stock);
  if (major !== stockMajor || minor !== stockMinor || !(patch >= stockPatch)) {
    throw new Error(
      `version ${candidate} does not track TypeScript ${stock}: use ${stockMajor}.${stockMinor}.N ` +
        `with N >= ${stockPatch} (no prerelease), so that \`typescript\` peer ranges accept the drop-in package`,
    );
  }
}

const repository = {
  type: 'git',
  url: 'git+https://github.com/software-mansion/tsover.git',
  directory: 'packages/tsover-next',
};
const common = {
  version,
  license: 'Apache-2.0',
  homepage: 'https://tsover.swmansion.com',
  repository,
};

function writeJson(file, value) {
  writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function template(name, replacements) {
  let text = readFileSync(join(root, 'npm', name), 'utf8');
  for (const [key, value] of Object.entries(replacements)) {
    text = text.replaceAll(`__${key}__`, value);
  }
  return text;
}

function fresh(dir) {
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  return dir;
}

const license = join(stockDir, 'LICENSE');

function optionalDependencies() {
  return Object.fromEntries(platforms.map((name) => [`@tsover/typescript-${name}`, version]));
}

// --- @tsover/typescript-<platform> ---------------------------------------------

function platformPackage() {
  if (!existsSync(binary)) {
    throw new Error(`no tsover binary at ${binary}: run cargo build --release`);
  }
  const dir = fresh(join(out, `platform-${platform}`));
  mkdirSync(join(dir, 'lib'));
  cpSync(binary, join(dir, 'lib', exeName));
  chmodSync(join(dir, 'lib', exeName), 0o755);
  cpSync(license, join(dir, 'LICENSE'));
  writeFileSync(
    join(dir, 'README.md'),
    template('platform/README.md', {
      PLATFORM: platform,
      EXE: exeName,
      TYPESCRIPT: stockVersion,
    }),
  );
  writeJson(join(dir, 'package.json'), {
    name: `@tsover/typescript-${platform}`,
    description: `The tsover executable for ${platform}`,
    ...common,
    // Yarn Plug'n'Play has to extract it to run it.
    preferUnplugged: true,
    engines: stockManifest.engines,
    os: [os],
    cpu: [cpu],
    files: ['lib', 'LICENSE', 'README.md'],
    // The stock compiler tsover runs. Only ever installed on this platform,
    // because this package is.
    dependencies: { [`@typescript/typescript-${platform}`]: stockVersion },
  });
  return dir;
}

// --- @tsover/typescript ----------------------------------------------------------

function typescriptPackage() {
  const dir = fresh(join(out, 'typescript'));
  // Everything stock `typescript` ships, unchanged: the API client, the AST
  // utilities, the VS Code module loader, schemas and enums.
  for (const entry of ['dist', 'enums', 'schemas', 'vendor', 'NOTICE.txt', 'LICENSE']) {
    cpSync(join(stockDir, entry), join(dir, entry), { recursive: true });
  }
  mkdirSync(join(dir, 'lib'));
  mkdirSync(join(dir, 'bin'));
  // `getExePath` derives the platform package from this package's name, which
  // is how the API client (`typescript/sync`, `typescript/async`) ends up
  // spawning tsover.
  for (const file of ['getExePath.js', 'getExePath.d.ts', 'version.d.cts']) {
    cpSync(join(stockDir, 'lib', file), join(dir, 'lib', file));
  }
  appendFileSync(
    join(dir, 'lib/version.d.cts'),
    '/** The version of tsover, which wraps TypeScript `version`. */\nexport declare const tsoverVersion: string;\n',
  );
  cpSync(join(root, 'npm/typescript/lib/tsc.js'), join(dir, 'lib/tsc.js'));
  cpSync(join(root, 'npm/typescript/bin/tsc'), join(dir, 'bin/tsc'));
  chmodSync(join(dir, 'bin/tsc'), 0o755);
  // Tools read `require("typescript").version` to learn the language version.
  const [major, minor] = stockVersion.split('.');
  writeFileSync(
    join(dir, 'lib/version.cjs'),
    [
      `exports.version = ${JSON.stringify(stockVersion)};`,
      `exports.versionMajorMinor = ${JSON.stringify(`${major}.${minor}`)};`,
      `exports.tsoverVersion = ${JSON.stringify(version)};`,
      '',
    ].join('\n'),
  );
  writeFileSync(
    join(dir, 'README.md'),
    template('typescript/README.md', { VERSION: version, TYPESCRIPT: stockVersion }),
  );
  writeJson(join(dir, 'package.json'), {
    // Scoped, with `typescript` as the base name: VS Code's TypeScript 7
    // extension and `getExePath` look for `<scope>/typescript-<platform>-<arch>`
    // with an executable named `tsc` (the `typescript` base name), so both find
    // tsover with no configuration.
    name: '@tsover/typescript',
    description: `TypeScript ${stockVersion} with operator overloading`,
    ...common,
    keywords: ['TypeScript', 'operator-overloading', 'tsover'],
    type: stockManifest.type,
    preferUnplugged: true,
    engines: stockManifest.engines,
    files: ['bin', 'lib', 'schemas', 'dist', 'enums', 'vendor', 'NOTICE.txt', 'LICENSE'],
    // Exactly one bin, named `tsc`: `getExePath` insists on it.
    bin: { tsc: './bin/tsc' },
    exports: stockManifest.exports,
    tsover: { typescript: stockVersion },
    optionalDependencies: optionalDependencies(),
  });
  return dir;
}

// --- tsover --------------------------------------------------------------------

/** Conditional exports of one tsdown entry, ESM and CommonJS. */
function exportFor(name) {
  return {
    import: { types: `./dist/${name}.d.mts`, default: `./dist/${name}.mjs` },
    require: { types: `./dist/${name}.d.cts`, default: `./dist/${name}.cjs` },
  };
}

async function tsoverPackage() {
  const dir = fresh(join(out, 'tsover'));
  mkdirSync(join(dir, 'bin'));
  cpSync(join(root, 'npm/tsover/bin/tsover.js'), join(dir, 'bin/tsover.js'));
  chmodSync(join(dir, 'bin/tsover.js'), 0o755);
  cpSync(license, join(dir, 'LICENSE'));
  cpSync(join(root, 'npm/tsover/README.md'), join(dir, 'README.md'));

  const entries = ['vite', 'rollup', 'rolldown', 'esbuild', 'webpack', 'rspack'];
  // The options type, in declarations that need no bundler's types.
  const typeEntries = ['options'];
  const dependencies = ['unplugin', 'minimatch', '@jridgewell/remapping'];
  const { build } = await import('tsdown');
  await build({
    config: false,
    cwd: root,
    entry: {
      plugin: 'plugin/index.ts',
      ...Object.fromEntries(
        [...entries, ...typeEntries].map((name) => [`plugin/${name}`, `plugin/${name}.ts`]),
      ),
      // The webpack and Rspack loader, which the plugin refers to by path.
      'plugin/loader': 'plugin/loader.ts',
      // The helpers for esbuild's ES module bundles, which it binds by path.
      'plugin/runtime': 'plugin/runtime.ts',
    },
    outDir: join(dir, 'dist'),
    format: ['esm', 'cjs'],
    platform: 'node',
    target: 'node20',
    // `import.meta.url` in the CommonJS build.
    shims: true,
    dts: { oxc: true },
    // tsover-runtime is the project's own (a peer dependency): the bridge
    // for esbuild imports it rather than carrying a copy.
    deps: { neverBundle: [...dependencies, 'tsover-runtime'] },
    logLevel: 'warn',
  });

  // For editors in the side-by-side setup (stock `typescript` plus `tsover`):
  // pointing VS Code's `js/ts.tsdk.path` here makes it run tsover, because it
  // finds the executable from this name, without a second `tsc` bin that
  // would shadow stock TypeScript's.
  mkdirSync(join(dir, 'tsdk'));
  writeJson(join(dir, 'tsdk/package.json'), {
    name: '@tsover/typescript',
    version,
    private: true,
    bin: { tsc: '../bin/tsover.js' },
  });

  const pluginDependencies = Object.fromEntries(
    dependencies.map((name) => [name, ownManifest.devDependencies[name]]),
  );
  writeJson(join(dir, 'package.json'), {
    name: 'tsover',
    description: 'Operator overloading for TypeScript: CLI and bundler plugins',
    ...common,
    keywords: [
      'esbuild-plugin',
      'operator-overloading',
      'rollup-plugin',
      'typescript',
      'unplugin',
      'vite-plugin',
      'webpack-plugin',
    ],
    type: 'module',
    // unplugin's minimum.
    engines: { node: '>=18.12.0' },
    files: ['bin', 'dist', 'tsdk', 'LICENSE', 'README.md'],
    bin: { tsover: './bin/tsover.js' },
    exports: {
      './plugin': exportFor('plugin'),
      ...Object.fromEntries(
        [...entries, ...typeEntries].map((name) => [
          `./plugin/${name}`,
          exportFor(`plugin/${name}`),
        ]),
      ),
      './package.json': './package.json',
    },
    dependencies: pluginDependencies,
    // Rewritten code imports the helpers by name, which tsover-runtime
    // exports from 0.0.8. It must be the project's own dependency: the
    // imports are resolved from the project's files.
    peerDependencies: { 'tsover-runtime': '>=0.0.8' },
    optionalDependencies: optionalDependencies(),
  });
  return dir;
}

// --- Tarballs ------------------------------------------------------------------

/** `npm pack`'s name for a tarball of `name`, any version: `<scope>-<name>-<version>.tgz`. */
function tarballPattern(name) {
  const stem = name.replace(/^@/, '').replace('/', '-');
  const escaped = stem.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  return new RegExp(`^${escaped}-\\d+\\.\\d+\\.\\d+(-[0-9A-Za-z.-]+)?\\.tgz$`);
}

/**
 * Packs each directory into `tarballs/`, replacing earlier tarballs of the
 * same package, and records which tarball is which, and of which version, in
 * `tarballs/index.json` (kept across runs, so platform packages packed by
 * separate runs add up). Other files in the directory are left alone.
 * `scripts/tarballs.mjs` reads the index back.
 */
function pack(dirs) {
  const tarballs = join(out, 'tarballs');
  mkdirSync(tarballs, { recursive: true });
  const indexFile = join(tarballs, 'index.json');
  const index = readIndex(indexFile);
  const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm';
  for (const [role, dir] of dirs) {
    const { name } = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'));
    const pattern = tarballPattern(name);
    for (const file of readdirSync(tarballs)) {
      if (pattern.test(file)) {
        rmSync(join(tarballs, file));
      }
    }
    const output = execFileSync(npm, ['pack', '--json', '--pack-destination', tarballs], {
      cwd: dir,
      encoding: 'utf8',
      shell: process.platform === 'win32',
    });
    const [{ filename }] = JSON.parse(output);
    const entry = { file: filename, version };
    if (role === 'platform') {
      index.platforms[platform] = entry;
    } else {
      index[role] = entry;
    }
    console.log(join(tarballs, filename));
  }
  writeJson(indexFile, index);
}

/** Whether an index entry is in the current format: `{ file, version }`. */
function valid(entry) {
  return typeof entry?.file === 'string' && typeof entry?.version === 'string';
}

/** The index as earlier runs left it, without entries of an older format. */
function readIndex(file) {
  const index = { platforms: {} };
  if (!existsSync(file)) {
    return index;
  }
  const earlier = JSON.parse(readFileSync(file, 'utf8'));
  for (const role of ['typescript', 'tsover']) {
    if (valid(earlier[role])) {
      index[role] = earlier[role];
    }
  }
  for (const [name, entry] of Object.entries(earlier.platforms ?? {})) {
    if (valid(entry)) {
      index.platforms[name] = entry;
    }
  }
  return index;
}

const dirs = [['platform', platformPackage()]];
if (!options['only-platform']) {
  dirs.push(['typescript', typescriptPackage()], ['tsover', await tsoverPackage()]);
}
if (!options['no-tarballs']) {
  pack(dirs);
} else {
  for (const [, dir] of dirs) {
    console.log(dir);
  }
}
