#!/usr/bin/env node
// The `tsc` command of @tsover/typescript. Same as stock TypeScript's: find
// the native executable of this package's platform package and replace this
// process with it. That executable is tsover, which acts as `tsc` because of
// its name and runs the stock compiler it depends on.

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import module from 'node:module';
import path from 'node:path';
import url from 'node:url';
import getExePath from './getExePath.js';

const exe = getExePath({ fs, module, path, url });

if (process.versions.pnp && !process.env.TSOVER_TSC) {
  // Yarn Plug'n'Play: the binary cannot resolve packages on its own, so it is
  // told where its stock compiler dependency was unplugged to.
  try {
    const manifest = path.join(path.dirname(exe), '..', 'package.json');
    const stock = module
      .createRequire(manifest)
      .resolve(`@typescript/typescript-${process.platform}-${process.arch}/package.json`);
    process.env.TSOVER_TSC = path.join(path.dirname(stock), 'lib', path.basename(exe));
  } catch {
    // The binary searches on its own and reports what it could not find.
  }
}

if (process.platform !== 'win32' && typeof process.execve === 'function') {
  // > v22.15.0
  try {
    // Pass env explicitly to work around https://github.com/nodejs/node/pull/60029.
    process.execve(exe, [exe, ...process.argv.slice(2)], process.env);
  } catch {
    // may not be available, ignore the error and fallback
  }
}

try {
  execFileSync(exe, process.argv.slice(2), { stdio: 'inherit', windowsHide: true });
} catch (error) {
  if (error.status) {
    process.exitCode = error.status;
  } else {
    throw error;
  }
}
