/**
 * The plugin's options, and what each bundler sees of the plugin. Kept apart
 * from the implementation so that the published declarations of a bundler's
 * entry point refer to nothing but this file: no `unplugin` types, which
 * would require the types of every bundler unplugin supports. Published as
 * `tsover/plugin/options`, for
 * `import type { TsOverPluginOptions } from 'tsover/plugin/options'`.
 */

/**
 * How operators are rewritten. `runtime` (the only mode today) turns every
 * overloadable operator inside a `'use tsover'` scope into a call, plain
 * number arithmetic included. A typed mode that consults the compiler and
 * leaves primitives alone is planned; it will be another value here and of
 * the server's `mode` field.
 */
export type Mode = 'runtime';

export interface TsOverPluginOptions {
  /**
   * Accepted for compatibility and ignored: the rewrite needs no type
   * information, so there is no program to configure.
   */
  tsconfigPath?: string;

  /**
   * Include patterns for files to transform. Defaults to all TypeScript
   * files, which takes in a component's TypeScript script blocks that a
   * framework's plugin loads as modules of their own
   * (`Widget.vue?vue&type=script&lang.ts` is matched as `Widget.vue.ts`).
   * JavaScript files are rewritten too when included. Components
   * (`Widget.vue`) are read unless excluded. Relative patterns are resolved
   * against the working directory.
   */
  include?: string | string[];

  /**
   * Exclude patterns for files to skip. Defaults to node_modules. Relative
   * patterns are resolved against the working directory.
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

// What each bundler's configuration accepts, described by shape, so that
// these declarations need no bundler's types. Each is assignable to that
// bundler's own plugin type.

/** A Vite, Rollup or Rolldown plugin. */
export interface RollupLikePlugin {
  name: string;
}

/** An esbuild plugin. */
export interface EsbuildPlugin {
  name: string;
  setup(build: unknown): void | Promise<void>;
}

/** A webpack or Rspack plugin. */
export interface WebpackLikePlugin {
  apply(compiler: unknown): void;
}
