import { readFile, rm } from 'node:fs/promises';
import { join } from 'node:path';

// Every build of a release has the same version, so an archive left by an
// earlier build looks current. Remove only names this build can generate: the
// output directory may belong to a caller-supplied source tree.
export async function removeArtifacts(out: string, version: string, platforms: string[]) {
  await rm(join(out, `tsover-${version}.tgz`), { force: true });
  for (const platform of platforms) {
    await rm(join(out, `tsover-tsover-${platform}-${version}.tgz`), { force: true });
    // The directory name has no version, so check whose package it holds.
    const dir = join(out, 'tsover-' + platform);
    const manifest = await readFile(join(dir, 'package.json'), 'utf8').catch(() => '{}');
    const pkg = JSON.parse(manifest);
    if (pkg.name === '@tsover/tsover-' + platform && pkg.version === version)
      await rm(dir, { recursive: true });
  }
}
