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
 * The code `map` (an object, JSON text, or nothing) is a map into, if it is
 * a map of one piece of code. Vue's compiler names a component twice in a
 * block's map on Windows, once with each kind of slash, so a map of several
 * sources that all hold the same code counts as a map of one.
 */
export function soleContent(map: unknown): string | undefined {
  if (map === undefined || map === null || map === '') {
    return undefined;
  }
  const { sources, sourcesContent } = (typeof map === 'string' ? JSON.parse(map) : map) as {
    sources?: unknown[];
    sourcesContent?: unknown[];
  };
  const [content] = sourcesContent ?? [];
  const one =
    typeof content === 'string' &&
    sourcesContent!.length === (sources?.length ?? 0) &&
    sourcesContent!.every((other) => other === content);
  return one ? content : undefined;
}

/**
 * `map`, of what later loaders made of a rewritten module (an object, JSON
 * text, or nothing), taken back through `rewrite`, the map of the rewrite,
 * to the code the rewrite was given. A map of more than one piece of code
 * (see {@link soleContent}) is left as it is, unless it has one source.
 */
export function beneath(map: unknown, rewrite: SourceMap): unknown {
  if (map === undefined || map === null || map === '') {
    return map;
  }
  const later = (typeof map === 'string' ? JSON.parse(map) : map) as { sources?: unknown[] };
  if (later.sources?.length !== 1 && soleContent(later) === undefined) {
    return map;
  }
  // Every source of the later map is the rewritten module; the source of
  // the rewrite's own map, one level down, is the code as written.
  return remapping(later as SourceMapInput, (_source, context) =>
    context.depth === 1 ? (rewrite as SourceMapInput) : null,
  );
}
