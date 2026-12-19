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

/**
 * `map`, of what later loaders made of a rewritten module (an object, JSON
 * text, or nothing), taken back through `rewrite`, the map of the rewrite,
 * to the code the rewrite was given. A map of more than one source is left
 * as it is.
 */
export function beneath(map: unknown, rewrite: SourceMap): unknown {
  if (map === undefined || map === null || map === '') {
    return map;
  }
  const later = (typeof map === 'string' ? JSON.parse(map) : map) as { sources?: unknown[] };
  if (later.sources?.length !== 1) {
    return map;
  }
  return remapping([later as SourceMapInput, rewrite as SourceMapInput], () => null);
}
