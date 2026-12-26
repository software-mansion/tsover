import plugin, { type Options } from 'unplugin-tsover';
import type { UnpluginInstance } from 'unplugin';

// Keep the CJS entry points for existing 5.x and 6.x configurations. The
// standalone transform runs on the input supplied by the bundler.
export interface TsOverPluginOptions extends Options {
  /** @deprecated Ignored. The transform no longer reads a TypeScript project. */
  tsconfigPath?: string;
}

export const unplugin: UnpluginInstance<TsOverPluginOptions | undefined, false> = plugin;
export const unpluginFactory: typeof unplugin.raw = unplugin.raw;
export const vitePlugin: typeof unplugin.vite = unplugin.vite;
export const webpackPlugin: typeof unplugin.webpack = unplugin.webpack;
export const rollupPlugin: typeof unplugin.rollup = unplugin.rollup;
export const rolldownPlugin: typeof unplugin.rolldown = unplugin.rolldown;
export const esbuildPlugin: typeof unplugin.esbuild = unplugin.esbuild;
export const rspackPlugin: typeof unplugin.rspack = unplugin.rspack;
