/**
 * Bundler plugin that rewrites overloaded operators inside `'use tsover'`
 * scopes into `tsover-runtime` calls, using the native tsover binary.
 */

import { createRequire } from 'node:module';
import { dirname, isAbsolute, join, posix } from 'node:path';
import { escape, minimatch } from 'minimatch';
import {
  createUnplugin,
  type UnpluginFactory,
  type UnpluginInstance,
  type UnpluginOptions,
} from 'unplugin';
import { findBinary } from './binary.ts';
import { TransformClient, type Answer, type SourceMap } from './client.ts';
import { compose } from './compose.ts';
import type { LoaderOptions } from './loader.ts';
import type {
  EsbuildPlugin,
  Mode,
  RollupLikePlugin,
  TsOverPluginOptions,
  WebpackLikePlugin,
} from './options.ts';

export type {
  EsbuildPlugin,
  Mode,
  RollupLikePlugin,
  TsOverPluginOptions,
  WebpackLikePlugin,
} from './options.ts';

/** Installs the helpers rewritten code calls. Rewritten files import it. */
const runtime = 'tsover-runtime';

const defaultInclude = ['**/*.ts', '**/*.tsx', '**/*.mts', '**/*.cts'];
const defaultExclude = ['node_modules/**', '**/node_modules/**'];

/** Forward slashes, which glob patterns use on every platform. */
function slashes(path: string): string {
  return path.replaceAll('\\', '/');
}

/**
 * Patterns that match absolute module ids. A relative pattern that names a
 * directory (`src/**`) is relative to `root`; one that starts with `**` or
 * names no directory (`*.ts`) matches anywhere.
 */
function patterns(value: string | string[] | undefined, fallback: string[], root: string) {
  const list = value === undefined ? fallback : Array.isArray(value) ? value : [value];
  // Escaped with character classes, which mean the same on every platform.
  const base = escape(slashes(root), { windowsPathsNoEscape: true });
  return list.map((pattern) => {
    const glob = slashes(pattern);
    if (isAbsolute(pattern) || glob.startsWith('**') || !glob.includes('/')) {
      return glob;
    }
    return posix.join(base, glob.replace(/^\.\//, ''));
  });
}

function matches(file: string, list: string[]): boolean {
  // `dot`: absolute ids often pass through dot directories (`~/.cache`,
  // `node_modules/.pnpm`), which `**` would otherwise refuse to cross.
  return list.some((pattern) => minimatch(file, pattern, { dot: true, matchBase: true }));
}

/** The file a module id refers to, without query or hash. */
function fileOf(id: string): string {
  return id.replace(/[?#].*$/, '');
}

let instances = 0;

/**
 * Factory function for creating the tsover unplugin
 */
export const unpluginFactory: UnpluginFactory<TsOverPluginOptions | undefined> = (
  options = {},
  meta,
): UnpluginOptions => {
  const root = process.cwd();
  const include = patterns(options.include, defaultInclude, root);
  const exclude = patterns(options.exclude, defaultExclude, root);
  const mode: Mode = options.mode ?? 'runtime';
  const client = new TransformClient(() => findBinary(import.meta.url));

  const transformInclude = (id: string): boolean => {
    if (id.startsWith('\0')) {
      return false;
    }
    const file = slashes(fileOf(id));
    return !matches(file, exclude) && matches(file, include);
  };

  const rewrite = async (
    code: string,
    id: string,
    warn: (message: string) => void,
  ): Promise<{ code: string; map: SourceMap } | null> => {
    // Most files have no operator scope and never reach the binary.
    if (!code.includes('use tsover')) {
      return null;
    }
    let answer: Answer;
    try {
      answer = await client.transform({ file: fileOf(id), code, mode, runtime });
    } catch (error) {
      throw new Error(`[tsover] Failed to transform ${id}: ${(error as Error).message}`, {
        cause: error,
      });
    }
    if (answer.error) {
      throw new Error(`[tsover] Failed to transform ${id}: ${answer.error}`);
    }
    if (answer.warning) {
      warn(`[tsover] ${id}: ${answer.warning}`);
    }
    if (answer.code === undefined || answer.map === undefined) {
      return null;
    }
    return { code: answer.code, map: answer.map };
  };

  const plugin: UnpluginOptions = {
    name: 'tsover',
    enforce: 'pre',
    buildEnd() {
      client.close();
    },
  };

  if (meta.framework === 'webpack' || meta.framework === 'rspack') {
    // unplugin's own loader drops a returned source map when the module has
    // none yet, and replaces one it has instead of composing the two, so
    // these bundlers get a loader that composes.
    const ident = `tsover-${++instances}`;
    const loader = loaderPath();
    const loaderOptions: LoaderOptions = {
      async transform(code, id, map, warn) {
        const result = await rewrite(code, id, warn);
        return result && { code: result.code, map: compose(result.map, map) };
      },
    };
    plugin[meta.framework] = ((compiler: WebpackCompiler) => {
      compiler.options.module.rules.unshift({
        enforce: 'pre',
        use(data: { resource?: string | null; resourceQuery?: string }) {
          const id = data.resource ? data.resource + (data.resourceQuery ?? '') : undefined;
          return id !== undefined && transformInclude(id)
            ? [{ loader, ident, options: loaderOptions }]
            : [];
        },
      });
    }) as never;
  } else {
    plugin.transformInclude = transformInclude;
    plugin.transform = async function (code: string, id: string) {
      return rewrite(code, id, (message) => this.warn(message));
    };
  }
  return plugin;
};

/** The part of a webpack or Rspack compiler the loader is added to. */
interface WebpackCompiler {
  options: { module: { rules: unknown[] } };
}

/** The loader, built next to this package's other entry points. */
function loaderPath(): string {
  const manifest = createRequire(import.meta.url).resolve('tsover/package.json');
  return join(dirname(manifest), 'dist', 'plugin', 'loader.cjs');
}

/**
 * Create the unplugin instance
 */
export const unplugin: UnpluginInstance<TsOverPluginOptions | undefined, false> =
  createUnplugin(unpluginFactory);

export const vitePlugin: (options?: TsOverPluginOptions) => RollupLikePlugin =
  unplugin.vite as never;
export const rollupPlugin: (options?: TsOverPluginOptions) => RollupLikePlugin =
  unplugin.rollup as never;
export const rolldownPlugin: (options?: TsOverPluginOptions) => RollupLikePlugin =
  unplugin.rolldown as never;
export const esbuildPlugin: (options?: TsOverPluginOptions) => EsbuildPlugin =
  unplugin.esbuild as never;
export const webpackPlugin: (options?: TsOverPluginOptions) => WebpackLikePlugin =
  unplugin.webpack as never;
export const rspackPlugin: (options?: TsOverPluginOptions) => WebpackLikePlugin =
  unplugin.rspack as never;
