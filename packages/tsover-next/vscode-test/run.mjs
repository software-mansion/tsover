#!/usr/bin/env node
// Checks tsover in a real VS Code: downloads VS Code and the TypeScript 7
// extension (TypeScriptTeam.native-preview) into target/vscode-test, installs
// the packed tarballs into a throwaway workspace with npm, and runs
// extension/suite.cjs inside the editor. Opens a VS Code window for about a
// minute per scenario, which closes itself.
//
// Usage: node vscode-test/run.mjs [--scenario alias|side-by-side] [--no-pack]
//                                   [--workspace-only]
//
// --workspace-only prepares target/vscode-test/workspaces/<scenario> and stops,
// for editors/neovim/test.lua.
//
//   alias         "typescript": "npm:@tsover/typescript" (here: the tarball)
//   side-by-side  stock "typescript" plus "tsover", with
//                 "js/ts.tsdk.path": "node_modules/tsover/tsdk"

import { execFileSync, spawnSync } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import {
  downloadAndUnzipVSCode,
  resolveCliPathFromVSCodeExecutablePath,
  runTests,
} from '@vscode/test-electron';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '..');
const repo = resolve(root, '..', '..');
const cache = join(root, 'target', 'vscode-test');
const tarballDir = join(root, 'target', 'npm', 'tarballs');
const platform = `${process.platform}-${process.arch}`;
const extensionId = 'TypeScriptTeam.native-preview';

const { values: options } = parseArgs({
  options: {
    scenario: { type: 'string', default: 'alias' },
    'no-pack': { type: 'boolean', default: false },
    version: { type: 'string', default: 'stable' },
    'workspace-only': { type: 'boolean', default: false },
  },
});
const scenario = options.scenario;
if (!['alias', 'side-by-side'].includes(scenario)) {
  throw new Error(`unknown scenario ${scenario}`);
}

if (!options['no-pack']) {
  execFileSync('cargo', ['build', '--release'], { cwd: root, stdio: 'inherit' });
  execFileSync(process.execPath, [join(root, 'scripts', 'pack.mjs')], {
    cwd: root,
    stdio: 'inherit',
  });
}
// The tarballs scripts/pack.mjs made last, by what they are.
const packed = JSON.parse(readFileSync(join(tarballDir, 'index.json'), 'utf8'));
const tarball = (role) =>
  join(tarballDir, role === 'platform' ? packed.platforms[platform] : packed[role]);

// npm is a batch file on Windows, which only a shell runs.
const windows = process.platform === 'win32';
const npm = (args, cwd) =>
  spawnSync(windows ? 'npm.cmd' : 'npm', args, { cwd, encoding: 'utf8', shell: windows });

// --- The workspace ---------------------------------------------------------------

const workspace = join(cache, 'workspaces', scenario);
rmSync(workspace, { recursive: true, force: true });
mkdirSync(join(workspace, 'src'), { recursive: true });
mkdirSync(cache, { recursive: true });
const packedRuntime = npm(
  ['pack', '--json', '--pack-destination', cache],
  join(repo, 'packages', 'tsover-runtime'),
);
if (packedRuntime.status !== 0) {
  throw new Error(`npm pack failed:\n${packedRuntime.stdout}${packedRuntime.stderr}`);
}
const runtimeTarball = join(cache, JSON.parse(packedRuntime.stdout)[0].filename);
const devDependencies =
  scenario === 'alias'
    ? { typescript: `file:${tarball('typescript')}` }
    : { typescript: '7.1.2', tsover: `file:${tarball('tsover')}` };
writeFileSync(
  join(workspace, 'package.json'),
  JSON.stringify(
    {
      name: 'vscode-workspace',
      private: true,
      type: 'module',
      dependencies: { 'tsover-runtime': `file:${runtimeTarball}` },
      devDependencies,
      overrides: { [`@tsover/typescript-${platform}`]: `file:${tarball('platform')}` },
    },
    null,
    2,
  ),
);
if (scenario === 'side-by-side') {
  mkdirSync(join(workspace, '.vscode'));
  writeFileSync(
    join(workspace, '.vscode', 'settings.json'),
    JSON.stringify({ 'js/ts.tsdk.path': 'node_modules/tsover/tsdk' }, null, 2),
  );
}
writeFileSync(
  join(workspace, 'tsconfig.json'),
  JSON.stringify(
    {
      compilerOptions: { target: 'es2022', module: 'nodenext', strict: true, noEmit: true },
      include: ['src'],
    },
    null,
    2,
  ),
);
const sources = {
  'vec.ts': `import { Operator } from 'tsover-runtime';

export class Vec {
  constructor(
    public x: number,
    public y: number,
  ) {}

  [Operator.plus](a: Vec, b: Vec): Vec {
    return new Vec(a.x + b.x, a.y + b.y);
  }

  [Operator.star](a: Vec, b: number): Vec {
    return new Vec(a.x * b, a.y * b);
  }
}
`,
  'good.ts': `'use tsover';
import { Vec } from './vec.js';

const a = new Vec(1, 2);
const b = new Vec(3, 4);
export const c: Vec = a + b;
export const d: Vec = (a + b) * 2;
`,
  'bad.ts': `'use tsover';
import { Vec } from './vec.js';

export const bad = new Vec(1, 2) + new Date(3, 4);
`,
  'format.ts': `import { Vec } from './vec.js';

export function sum(a: Vec, b: Vec) {
  'use tsover';
  return a+b*2;
}
`,
};
for (const [name, text] of Object.entries(sources)) {
  writeFileSync(join(workspace, 'src', name), text);
}
const install = npm(['install', '--no-audit', '--no-fund'], workspace);
if (install.status !== 0) {
  throw new Error(`npm install failed:\n${install.stdout}${install.stderr}`);
}

if (options['workspace-only']) {
  console.log(workspace);
  process.exit(0);
}

// --- VS Code and the extension ---------------------------------------------------

const vscodeExe = await downloadAndUnzipVSCode({ version: options.version, cachePath: cache });
const extensionsDir = join(cache, 'extensions');
// VS Code puts its IPC socket in here, so the path has to stay short.
const userDataDir = mkdtempSync(join(tmpdir(), 'tsover-vsc-'));
const cli = resolveCliPathFromVSCodeExecutablePath(vscodeExe);
const installed = existsSync(extensionsDir)
  ? readdirSync(extensionsDir).some((name) =>
      name.toLowerCase().startsWith(extensionId.toLowerCase()),
    )
  : false;
if (!installed) {
  execFileSync(
    cli,
    [
      `--extensions-dir=${extensionsDir}`,
      `--user-data-dir=${userDataDir}`,
      '--install-extension',
      extensionId,
    ],
    { stdio: 'inherit', shell: windows },
  );
}

// A fresh profile each run, so no earlier choice of TypeScript version carries
// over. TypeScript 7 is switched on the way the extension does it itself on
// its first start.
mkdirSync(join(userDataDir, 'User'), { recursive: true });
writeFileSync(
  join(userDataDir, 'User', 'settings.json'),
  JSON.stringify(
    {
      'js/ts.experimental.useTsgo': true,
      'extensions.autoUpdate': false,
      'extensions.autoCheckUpdates': false,
      'telemetry.telemetryLevel': 'off',
      'update.mode': 'none',
      'workbench.startupEditor': 'none',
      'chat.disableAIFeatures': true,
    },
    null,
    2,
  ),
);

// --- Run -------------------------------------------------------------------------

const report = join(cache, `report-${scenario}.json`);
rmSync(report, { force: true });
let exitCode = 0;
try {
  await runTests({
    vscodeExecutablePath: vscodeExe,
    extensionDevelopmentPath: join(here, 'extension'),
    extensionTestsPath: join(here, 'extension', 'suite.cjs'),
    launchArgs: [
      workspace,
      `--extensions-dir=${extensionsDir}`,
      `--user-data-dir=${userDataDir}`,
      '--disable-extension=GitHub.copilot',
      '--disable-extension=GitHub.copilot-chat',
    ],
    extensionTestsEnv: { TSOVER_VSCODE_REPORT: report, TSOVER_VSCODE_SCENARIO: scenario },
  });
} catch (error) {
  console.error(`VS Code exited with an error: ${error.message}`);
  exitCode = 1;
} finally {
  rmSync(userDataDir, { recursive: true, force: true });
}

if (!existsSync(report)) {
  console.error('no report: the suite did not run');
  process.exit(1);
}
const { results, notes } = JSON.parse(readFileSync(report, 'utf8'));
console.log(`\nVS Code, ${scenario}:`);
for (const note of notes) {
  console.log(`  note: ${note}`);
}
for (const result of results) {
  console.log(
    `${result.ok ? 'ok  ' : 'FAIL'} ${result.name}${result.ok ? '' : `\n     ${result.detail}`}`,
  );
}
const failed = results.filter((result) => !result.ok).length;
console.log(`${results.length - failed} passed, ${failed} failed`);
process.exitCode = failed === 0 && exitCode === 0 ? 0 : 1;
