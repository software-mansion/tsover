/**
 * Rolldown plugin that rewrites overloaded operators into tsover-runtime calls.
 *
 * The only export is the default one, so CommonJS gets the plugin itself as
 * `module.exports`. The options type is exported by `tsover/plugin/options`. The
 * type annotation keeps the declarations of this entry point free of
 * unplugin's types.
 */

import { rolldownPlugin } from './index.ts';
import type { RollupLikePlugin, TsOverPluginOptions } from './options.ts';

const plugin: (options?: TsOverPluginOptions) => RollupLikePlugin = rolldownPlugin;

export default plugin;
