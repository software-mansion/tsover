#!/usr/bin/env node
// Development launcher: runs the cargo build output as `tsc`. The published
// launchers are npm/typescript/lib/tsc.js (`tsc` of @tsover/typescript) and
// npm/tsover/bin/tsover.js (`tsover`); scripts/pack.mjs assembles them.
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const exe = process.platform === 'win32' ? 'tsover.exe' : 'tsover';
const binary =
  process.env.TSOVER_BIN ??
  [join(root, 'target', 'release', exe), join(root, 'target', 'debug', exe)].find(existsSync);

if (!binary) {
  console.error('tsover: native binary not found. Run `pnpm run build:native` first.');
  process.exit(1);
}

const result = spawnSync(binary, ['tsc', ...process.argv.slice(2)], { stdio: 'inherit' });
if (result.error) {
  console.error(`tsover: ${result.error.message}`);
  process.exit(1);
}
process.exit(result.status ?? 1);
