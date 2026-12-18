/**
 * The webpack and Rspack loader of the tsover plugin, which the plugin adds
 * to the compiler's rules with the work to do as its options. It imports
 * nothing, so the plugin's code and state stay in one place.
 */

/** A rewritten module, with its source map back to the original source. */
export interface LoaderResult {
  code: string;
  map: unknown;
}

export interface LoaderOptions {
  /**
   * Rewrites one module, given the source map it arrived with and the type
   * the bundler parses it as (`javascript/auto`, `javascript/esm`,
   * `javascript/dynamic`, if known); `null` when it is left alone.
   */
  transform(
    code: string,
    id: string,
    map: unknown,
    moduleType: string | undefined,
    warn: (message: string) => void,
  ): Promise<LoaderResult | null>;
}

/** The part of webpack's and Rspack's loader context this loader uses. */
interface LoaderContext {
  resource: string;
  /** The module being built. Both bundlers set it, though neither documents it. */
  _module?: { type?: string };
  async(): (error: Error | null, code?: string, map?: unknown, meta?: unknown) => void;
  getOptions(): LoaderOptions;
  emitWarning(warning: Error): void;
}

/**
 * Passes loader metadata on. An AST an earlier loader parsed (webpack's
 * `webpackAST`) describes code that the rewrite changed, so it is dropped.
 */
function rewrittenMeta(meta: unknown): unknown {
  if (meta === null || typeof meta !== 'object' || !('webpackAST' in meta)) {
    return meta;
  }
  const { webpackAST: _stale, ...rest } = meta as Record<string, unknown>;
  return rest;
}

export default function tsoverLoader(
  this: LoaderContext,
  code: string,
  map?: unknown,
  meta?: unknown,
): void {
  const callback = this.async();
  const warn = (message: string) => this.emitWarning(new Error(message));
  this.getOptions()
    .transform(code, this.resource, map, this._module?.type, warn)
    .then(
      (result) =>
        result
          ? callback(null, result.code, result.map, rewrittenMeta(meta))
          : callback(null, code, map, meta),
      (error: Error) => callback(error),
    );
}
