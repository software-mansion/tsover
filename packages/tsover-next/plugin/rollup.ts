/**
 * rollup plugin that rewrites overloaded operators into tsover-runtime calls.
 */

import { unplugin } from './index.ts';

export type { TsOverPluginOptions } from './index.ts';

const plugin: typeof unplugin.rollup = unplugin.rollup;

export default plugin;
