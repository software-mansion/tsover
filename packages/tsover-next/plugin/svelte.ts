/**
 * The scripts of a Svelte component, which vite-plugin-svelte compiles into
 * the component's module from its source, which tsover sees first.
 */

/** Where a component's script is in its source, and its language. */
export interface ScriptBlock {
  /** The start and end of its code, in UTF-16 code units. */
  start: number;
  end: number;
  /** As an extension: `ts` or `js`. */
  lang: string;
  /**
   * A `'use tsover'` in it that is not to be taken for a directive, which
   * is blanked out and warned about.
   */
  misplaced?: [number, number];
}

/**
 * The `<script>` blocks of a Svelte component (its instance script and its
 * module script) that have a `'use tsover'`, in order. A script loaded with
 * `src` is a module of its own.
 */
export function svelteScripts(code: string): ScriptBlock[] {
  const blocks: ScriptBlock[] = [];
  for (const found of code.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/g)) {
    const [element, attributes = '', body = ''] = found;
    if (!body.includes('use tsover') || /\bsrc=/.test(attributes)) {
      continue;
    }
    const start = found.index + element.length - '</script>'.length - body.length;
    const typescript = /\blang=["']?(ts|typescript)\b/.test(attributes);
    blocks.push({ start, end: start + body.length, lang: typescript ? 'ts' : 'js' });
  }
  return blocks;
}
