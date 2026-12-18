#!/usr/bin/env node
// The `tsover` command: `tsover tsc ...`, `tsover lsp`, `tsover transform`,
// `tsover where`. Runs the native binary of the platform package
// @tsover/typescript-<platform>-<arch>, which is called `tsc` and therefore
// has to be told that it was started as `tsover`.

import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';

const platformPackage = `@tsover/typescript-${process.platform}-${process.arch}`;
const exeName = process.platform === 'win32' ? 'tsc.exe' : 'tsc';

function findExe() {
  if (process.env.TSOVER_BIN) {
    return process.env.TSOVER_BIN;
  }
  const require = createRequire(import.meta.url);
  let manifest;
  try {
    manifest = require.resolve(`${platformPackage}/package.json`);
  } catch {
    console.error(
      `tsover: cannot find ${platformPackage}. Either this platform is not supported, ` +
        'or optional dependencies were not installed.',
    );
    process.exit(1);
  }
  const exe = join(dirname(manifest), 'lib', exeName);
  if (!existsSync(exe)) {
    console.error(`tsover: ${platformPackage} has no executable at ${exe}.`);
    process.exit(1);
  }
  if (process.versions.pnp && !process.env.TSOVER_TSC) {
    try {
      const stock = createRequire(manifest).resolve(
        `@typescript/typescript-${process.platform}-${process.arch}/package.json`,
      );
      process.env.TSOVER_TSC = join(dirname(stock), 'lib', exeName);
    } catch {
      // The binary searches on its own and reports what it could not find.
    }
  }
  return exe;
}

const exe = findExe();
const args = process.argv.slice(2);

if (process.platform !== 'win32' && typeof process.execve === 'function') {
  try {
    process.execve(exe, ['tsover', ...args], process.env);
  } catch {
    // Fall back to a child process below.
  }
}

const result = spawnSync(exe, args, { argv0: 'tsover', stdio: 'inherit', windowsHide: true });
if (result.error) {
  console.error(`tsover: cannot run ${exe}: ${result.error.message}`);
  process.exit(1);
}
process.exitCode = result.status ?? 1;
