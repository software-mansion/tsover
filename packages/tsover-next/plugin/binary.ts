/**
 * Finds the native tsover binary: the `lib/tsc` executable of the platform
 * package `@tsover/typescript-<platform>-<arch>`.
 */

import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';

const exeName = process.platform === 'win32' ? 'tsc.exe' : 'tsc';

export const platformPackage: string = `@tsover/typescript-${process.platform}-${process.arch}`;

export interface Binary {
  /** The executable. It acts as `tsc` unless started with another `argv0`. */
  path: string;
  /** Environment the binary needs on top of `process.env`. */
  env: Record<string, string>;
}

/**
 * Resolves the binary from `from` (a file or `import.meta.url`), the way
 * Node resolves the platform package. `TSOVER_BIN` overrides it.
 */
export function findBinary(from: string): Binary {
  const override = process.env.TSOVER_BIN;
  if (override) {
    return { path: override, env: {} };
  }
  const require = createRequire(from);
  let manifest: string;
  try {
    manifest = require.resolve(`${platformPackage}/package.json`);
  } catch {
    throw new Error(
      `tsover: cannot find ${platformPackage}. Either this platform is not supported, ` +
        'or optional dependencies were not installed.',
    );
  }
  const path = join(dirname(manifest), 'lib', exeName);
  if (!existsSync(path)) {
    throw new Error(`tsover: ${platformPackage} has no executable at ${path}.`);
  }
  const env: Record<string, string> = {};
  if (process.versions.pnp && !process.env.TSOVER_TSC) {
    // Under Yarn Plug'n'Play the binary cannot look into zip archives, so it
    // is told where the stock compiler it depends on was unplugged to.
    try {
      const stock = createRequire(manifest).resolve(
        `@typescript/typescript-${process.platform}-${process.arch}/package.json`,
      );
      env.TSOVER_TSC = join(dirname(stock), 'lib', exeName);
    } catch {
      // The binary searches on its own and reports what it could not find.
    }
  }
  return { path, env };
}
