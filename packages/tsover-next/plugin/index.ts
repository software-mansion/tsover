/**
 * Bundler plugin that rewrites overloaded operators inside `'use tsover'`
 * scopes into `tsover-runtime` calls, using the native tsover binary.
 */

import { minimatch } from 'minimatch';
import {
  createUnplugin,
  type UnpluginFactory,
  type UnpluginInstance,
  type UnpluginOptions,
} from 'unplugin';
import { findBinary } from './binary.ts';
import { TransformClient, type Mode } from './client.ts';

export type { Mode } from './client.ts';

export interface TsOverPluginOptions {
  /**
   * Accepted for compatibility and ignored: the rewrite needs no type
   * information, so there is no program to configure.
   */
  tsconfigPath?: string;

  /**
   * Include patterns for files to transform. Defaults to all TypeScript files.
   */
  include?: string | string[];

  /**
   * Exclude patterns for files to skip. Defaults to node_modules.
   */
  exclude?: string | string[];

  /**
   * How operators are rewritten. `'runtime'`, the default and only mode so
   * far, rewrites every overloadable operator inside a `'use tsover'` scope,
   * including arithmetic on plain numbers. `'use gpu'` functions are left to
   * TypeGPU's own plugin.
   */
  mode?: Mode;
}

const defaultInclude = ['**/*.ts', '**/*.tsx', '**/*.mts', '**/*.cts'];

function patterns(value: string | string[] | undefined, fallback: string[]): string[] {
  if (value === undefined) {
    return fallback;
  }
  return Array.isArray(value) ? value : [value];
}

function matches(id: string, list: string[]): boolean {
  // `dot`: absolute ids often pass through dot directories (`~/.cache`,
  // `node_modules/.pnpm`), which `**` would otherwise refuse to cross.
  return list.some(
    (pattern) =>
      minimatch(id, pattern, { dot: true }) ||
      minimatch(id, pattern, { dot: true, matchBase: true }),
  );
}

/**
 * Factory function for creating the tsover unplugin
 */
export const unpluginFactory: UnpluginFactory<TsOverPluginOptions | undefined> = (
  options = {},
): UnpluginOptions => {
  const include = patterns(options.include, defaultInclude);
  const exclude = patterns(options.exclude, ['node_modules/**', '**/node_modules/**']);
  const mode: Mode = options.mode ?? 'runtime';
  const client = new TransformClient(() => findBinary(import.meta.url));

  return {
    name: 'tsover',
    enforce: 'pre',

    transformInclude(id: string) {
      const file = id.replace(/[?#].*$/, '');
      return !matches(file, exclude) && matches(file, include);
    },

    async transform(code: string, id: string) {
      // Most files have no operator scope and never reach the binary.
      if (!code.includes('use tsover')) {
        return null;
      }
      const file = id.replace(/[?#].*$/, '');
      const answer = await client.transform(file, code, mode);
      if (answer.error) {
        throw new Error(`[tsover] Failed to transform ${id}: ${answer.error}`);
      }
      if (answer.warning) {
        this.warn(`[tsover] ${id}: ${answer.warning}`);
      }
      if (answer.code === undefined) {
        return null;
      }
      return { code: answer.code, map: answer.map };
    },

    buildEnd() {
      client.close();
    },
  };
};

/**
 * Create the unplugin instance
 */
export const unplugin: UnpluginInstance<TsOverPluginOptions | undefined, boolean> =
  createUnplugin(unpluginFactory);

export const vitePlugin: typeof unplugin.vite = unplugin.vite;
export const webpackPlugin: typeof unplugin.webpack = unplugin.webpack;
export const rollupPlugin: typeof unplugin.rollup = unplugin.rollup;
export const rolldownPlugin: typeof unplugin.rolldown = unplugin.rolldown;
export const esbuildPlugin: typeof unplugin.esbuild = unplugin.esbuild;
export const rspackPlugin: typeof unplugin.rspack = unplugin.rspack;
