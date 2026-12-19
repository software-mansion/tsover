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
 * A `<script>` element, whose attribute values may hold a `>`
 * (`generics="T extends Record<string, unknown>"`), or a comment, in which
 * a `<script>` is text.
 */
const element = /<!--[\s\S]*?-->|<script\b((?:[^>"']|"[^"]*"|'[^']*')*)>([\s\S]*?)<\/script\s*>/g;

/**
 * The `<script>` blocks of a Svelte component (its instance script and its
 * module script) that have a `'use tsover'`, in order. A script loaded with
 * `src` is a module of its own.
 */
export function svelteScripts(code: string): ScriptBlock[] {
  const blocks: ScriptBlock[] = [];
  for (const found of code.matchAll(element)) {
    const [whole, attributes, body] = found;
    if (attributes === undefined || body === undefined) {
      continue;
    }
    if (!body.includes('use tsover') || /\ssrc\s*=/.test(` ${attributes}`)) {
      continue;
    }
    const start =
      found.index + whole.length - whole.slice(whole.lastIndexOf('</')).length - body.length;
    const typescript = /(?:^|\s)lang\s*=\s*["']?(ts|typescript)\b/.test(attributes);
    blocks.push({ start, end: start + body.length, lang: typescript ? 'ts' : 'js' });
  }
  return blocks;
}
