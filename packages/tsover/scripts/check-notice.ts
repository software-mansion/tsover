// Apache 2.0 §4(b) requires modified files to state that we changed them.
// Fails the publish when that notice names a year other than the current one.
import { existsSync } from 'fs';
import { readdir, readFile } from 'fs/promises';
import { join, relative, resolve } from 'path';

const root = resolve(import.meta.dirname, '..');
const year = new Date().getUTCFullYear();
const notice =
  /Modified by Software Mansion S\.A\. in (\d{4}) to implement operator overloading\./g;

const errors: string[] = [];

function check(path: string, content: string): number {
  let count = 0;
  for (const match of content.matchAll(notice)) {
    count++;
    if (Number(match[1]) !== year) {
      errors.push(`${relative(root, path)}: notice says ${match[1]}, expected ${year}`);
    }
  }
  return count;
}

const patchScript = join(root, 'scripts/patch.ts');
if (check(patchScript, await readFile(patchScript, 'utf8')) === 0) {
  errors.push(`${relative(root, patchScript)}: SWM_CHANGE_NOTICE not found`);
}

// The patched compiler that ships in the package.
const lib = join(root, 'lib');
const files = existsSync(lib) ? await readdir(lib, { recursive: true, withFileTypes: true }) : [];
let shipped = 0;
for (const entry of files) {
  if (!entry.isFile() || !/\.[cm]?[jt]s$/.test(entry.name)) continue;
  const path = join(entry.parentPath, entry.name);
  shipped += check(path, await readFile(path, 'utf8'));
}
if (shipped === 0) {
  errors.push('lib/: no change notice found, run `pnpm run patch` first');
}

if (errors.length > 0) {
  console.error(`Change notice check failed:\n${errors.map((e) => `  ✗ ${e}`).join('\n')}`);
  process.exit(1);
}

console.log(`✓ Change notice says ${year} (${shipped} occurrences in lib/)`);
