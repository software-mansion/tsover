// Reads back which tarballs scripts/pack.mjs made last, for the test
// harnesses. The directory may hold tarballs of other versions or platforms,
// and separate runs may have packed the platform package and the others, so
// a set that mixes releases is refused rather than installed.

import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

/**
 * The tarballs in `dir` to install on `platform`: `{ platform, typescript,
 * tsover, version }`, the first three absolute paths.
 */
export function readTarballs(dir, platform) {
  const indexFile = join(dir, 'index.json');
  if (!existsSync(indexFile)) {
    throw new Error(`no ${indexFile}: run scripts/pack.mjs`);
  }
  const index = JSON.parse(readFileSync(indexFile, 'utf8'));
  const entries = {
    platform: index.platforms?.[platform],
    typescript: index.typescript,
    tsover: index.tsover,
  };
  for (const [role, entry] of Object.entries(entries)) {
    if (typeof entry?.file !== 'string' || typeof entry?.version !== 'string') {
      const what = role === 'platform' ? `${platform} tarball` : `${role} tarball`;
      throw new Error(`no ${what} in ${indexFile}: run scripts/pack.mjs`);
    }
  }
  const versions = new Set(Object.values(entries).map((entry) => entry.version));
  if (versions.size !== 1) {
    const listed = Object.entries(entries)
      .map(([role, entry]) => `${role} ${entry.version}`)
      .join(', ');
    throw new Error(
      `the tarballs in ${dir} are of different releases (${listed}): ` +
        'run scripts/pack.mjs for one version',
    );
  }
  return {
    platform: join(dir, entries.platform.file),
    typescript: join(dir, entries.typescript.file),
    tsover: join(dir, entries.tsover.file),
    version: entries.tsover.version,
  };
}
