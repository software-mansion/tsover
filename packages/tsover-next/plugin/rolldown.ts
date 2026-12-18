/**
 * rolldown plugin that rewrites overloaded operators into tsover-runtime calls.
 */

import { unplugin } from './index.ts';

export type { TsOverPluginOptions } from './index.ts';

const plugin: typeof unplugin.rolldown = unplugin.rolldown;

export default plugin;
