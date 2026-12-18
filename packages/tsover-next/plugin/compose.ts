/**
 * Source maps through a chain of transforms, for bundlers that leave this to
 * their loaders (webpack and Rspack).
 */

import remapping, { type SourceMapInput } from '@jridgewell/remapping';
import type { SourceMap } from './client.ts';

/**
 * `map`, of the rewrite, on top of `before`, the map the module arrived with
 * from earlier loaders (an object, JSON text, or nothing).
 */
export function compose(map: SourceMap, before: unknown): unknown {
  if (before === undefined || before === null || before === '') {
    return map;
  }
  const earlier = (typeof before === 'string' ? JSON.parse(before) : before) as SourceMapInput;
  // The rewrite's map has one source, the module, which is what the earlier
  // map describes the making of.
  return remapping([map as SourceMapInput, earlier], () => null);
}
