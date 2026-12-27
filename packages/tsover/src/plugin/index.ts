import plugin, { type Options } from '@tsover/plugin';
import type { UnpluginInstance } from 'unplugin';

export { transform } from '@tsover/plugin';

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
