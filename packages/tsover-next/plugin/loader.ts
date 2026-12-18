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
   * Rewrites one module, given the source map it arrived with; `null` when
   * it is left alone.
   */
  transform(
    code: string,
    id: string,
    map: unknown,
    warn: (message: string) => void,
  ): Promise<LoaderResult | null>;
}

/** The part of webpack's and Rspack's loader context this loader uses. */
interface LoaderContext {
  resource: string;
  async(): (error: Error | null, code?: string, map?: unknown) => void;
  getOptions(): LoaderOptions;
  emitWarning(warning: Error): void;
}

export default function tsoverLoader(this: LoaderContext, code: string, map?: unknown): void {
  const callback = this.async();
  const warn = (message: string) => this.emitWarning(new Error(message));
  this.getOptions()
    .transform(code, this.resource, map, warn)
    .then(
      (result) => (result ? callback(null, result.code, result.map) : callback(null, code, map)),
      (error: Error) => callback(error),
    );
}
