/**
 * The scripts of a Svelte component, which vite-plugin-svelte compiles into
 * the component's module from its source, which tsover sees first.
 */

import { createRequire } from 'node:module';
import { join } from 'node:path';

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

/** A `<script>` element as Svelte's parser gives it. */
interface SvelteScript {
  content: { start: number; end: number };
  attributes: Array<{ name: string; value: true | Array<{ data?: string }> }>;
}

export type SvelteParse = (
  source: string,
  options: { modern: true },
) => { instance?: SvelteScript | null; module?: SvelteScript | null };

/** svelte/compiler's `parse`, from the project's own Svelte, if it has one. */
export function svelteParser(root: string): SvelteParse | undefined {
  try {
    return (createRequire(join(root, 'package.json'))('svelte/compiler') as { parse: SvelteParse })
      .parse;
  } catch {
    return undefined;
  }
}

/** A component's `<script>`: where its code is, and its attributes. */
interface Found {
  start: number;
  end: number;
  attributes: Record<string, string | true>;
}

/**
 * The `<script>` blocks of a Svelte component (its instance script and its
 * module script) that have a `'use tsover'`, in order. A script loaded with
 * `src` is a module of its own. They are found by Svelte's own parser where
 * the project has one, and by reading the markup otherwise; `unsure` says
 * that the markup could not be read to its end, so a script after that may
 * have been missed.
 */
export function svelteScripts(
  code: string,
  parse?: SvelteParse,
): { blocks: ScriptBlock[]; unsure: boolean } {
  const { found, unsure } = (parse && parsed(code, parse)) ?? scanned(code);
  const blocks = found
    .filter(({ start, end, attributes }) => {
      return code.slice(start, end).includes('use tsover') && attributes.src === undefined;
    })
    .map(({ start, end, attributes }) => {
      const lang = attributes.lang ?? attributes.type;
      const typescript =
        typeof lang === 'string' && /^(?:ts|typescript|text\/typescript)$/.test(lang);
      return { start, end, lang: typescript ? 'ts' : 'js' };
    });
  return { blocks, unsure };
}

/**
 * The scripts Svelte's parser finds; `undefined` for a component it cannot
 * parse, which Svelte will not compile either.
 */
function parsed(code: string, parse: SvelteParse): { found: Found[]; unsure: boolean } | undefined {
  let root: ReturnType<SvelteParse>;
  try {
    root = parse(code, { modern: true });
  } catch {
    return undefined;
  }
  // The module script and the instance script, in the order they are written.
  const [first, second] = [root.module, root.instance];
  const ordered =
    first && second && second.content.start < first.content.start
      ? [second, first]
      : [first, second];
  const found = ordered
    .filter((script): script is SvelteScript => Boolean(script))
    .map((script) => ({
      start: script.content.start,
      end: script.content.end,
      attributes: Object.fromEntries(
        script.attributes.map(({ name, value }) => [
          name,
          value === true ? true : value.map((part) => part.data ?? '').join(''),
        ]),
      ),
    }));
  return { found, unsure: false };
}

/**
 * The scripts found by reading the markup: past comments, `{...}`
 * expressions (`{'<script>'}`), the attributes of other elements, and the
 * text of `<style>`, any of which may hold a `<script>` that is none.
 */
function scanned(code: string): { found: Found[]; unsure: boolean } {
  const found: Found[] = [];
  let at = 0;
  while (at < code.length) {
    const next = code.slice(at).search(/<!--|<script\b|<style\b|<\/?[A-Za-z]|\{/i);
    if (next < 0) {
      break;
    }
    at += next;
    const rest = code.slice(at);
    let end: number;
    if (rest.startsWith('<!--')) {
      end = closing(code, at, '-->');
    } else if (rest.startsWith('{')) {
      end = expressionEnd(code, at);
    } else if (/^<script\b/i.test(rest)) {
      const tag = tagEnd(code, at);
      const close = tag < 0 ? -1 : code.toLowerCase().indexOf('</script', tag);
      if (close >= 0) {
        found.push({ start: tag, end: close, attributes: attributesOf(code.slice(at, tag)) });
      }
      end = close < 0 ? -1 : closing(code, close, '>');
    } else if (/^<style\b/i.test(rest)) {
      const tag = tagEnd(code, at);
      const close = tag < 0 ? -1 : code.toLowerCase().indexOf('</style', tag);
      end = close < 0 ? -1 : closing(code, close, '>');
    } else {
      end = tagEnd(code, at);
    }
    if (end < 0) {
      return { found, unsure: true };
    }
    at = end;
  }
  return { found, unsure: false };
}

/** Where the first `text` at or after `from` ends, or -1. */
function closing(code: string, from: number, text: string): number {
  const at = code.indexOf(text, from);
  return at < 0 ? -1 : at + text.length;
}

/**
 * Where a tag that starts at `start` ends, past quoted attribute values and
 * `{...}` ones, or -1.
 */
function tagEnd(code: string, start: number): number {
  let at = start + 1;
  while (at < code.length) {
    const char = code[at]!;
    if (char === '>') {
      return at + 1;
    }
    if (char === '"' || char === "'") {
      at = closing(code, at + 1, char);
    } else if (char === '{') {
      at = expressionEnd(code, at);
    } else {
      at += 1;
    }
    if (at < 0) {
      return -1;
    }
  }
  return -1;
}

/**
 * Where a `{...}` expression that starts at `start` ends, past the strings,
 * template literals and comments in it, or -1.
 */
function expressionEnd(code: string, start: number): number {
  let depth = 0;
  let at = start;
  while (at < code.length) {
    const char = code[at]!;
    if (char === '{') {
      depth += 1;
    } else if (char === '}') {
      depth -= 1;
      if (depth === 0) {
        return at + 1;
      }
    } else if (char === '"' || char === "'" || char === '`') {
      at = stringEnd(code, at);
      if (at < 0) {
        return -1;
      }
      continue;
    } else if (code.startsWith('//', at)) {
      at = code.indexOf('\n', at);
      if (at < 0) {
        return -1;
      }
    } else if (code.startsWith('/*', at)) {
      at = closing(code, at + 2, '*/');
      if (at < 0) {
        return -1;
      }
      continue;
    }
    at += 1;
  }
  return -1;
}

/** Where a string literal that starts at `start` ends, or -1. */
function stringEnd(code: string, start: number): number {
  const quote = code[start];
  for (let at = start + 1; at < code.length; at += 1) {
    if (code[at] === '\\') {
      at += 1;
    } else if (code[at] === quote) {
      return at + 1;
    } else if (quote === '`' && code.startsWith('${', at)) {
      at = expressionEnd(code, at + 1) - 1;
      if (at < 0) {
        return -1;
      }
    }
  }
  return -1;
}

/** The attributes of an opening tag, by name. */
function attributesOf(tag: string): Record<string, string | true> {
  const attributes: Record<string, string | true> = {};
  const attribute = /([^\s=>/"'{}]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>"']+)))?/g;
  for (const [, name, double, single, bare] of tag.replace(/^<script\b/i, '').matchAll(attribute)) {
    attributes[name!] = double ?? single ?? bare ?? true;
  }
  return attributes;
}
