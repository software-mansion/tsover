/**
 * The script blocks of a Vue component that @vitejs/plugin-vue compiles
 * into the component's own module, where nothing after it sees them as a
 * script of their own. tsover rewrites those in the component's source,
 * before plugin-vue reads it.
 */

import { createRequire } from 'node:module';
import { join } from 'node:path';

/** A script block, as vue/compiler-sfc parses it. */
export interface VueBlock {
  content: string;
  lang?: string;
  src?: string;
  setup?: boolean | string;
  loc: { start: { offset: number }; end: { offset: number } };
}

interface VueDescriptor {
  script: VueBlock | null;
  scriptSetup: VueBlock | null;
}

type VueParse = (source: string, options: { filename: string }) => { descriptor: VueDescriptor };

/** vue/compiler-sfc's `parse`, from the project's own Vue, if it has one. */
export function vueParser(root: string): VueParse | undefined {
  try {
    return (createRequire(join(root, 'package.json'))('vue/compiler-sfc') as { parse: VueParse })
      .parse;
  } catch {
    return undefined;
  }
}

/**
 * The script blocks of a component to rewrite in its source, in the order
 * they are written:
 * those with a `'use tsover'` that plugin-vue compiles into the component's
 * module. That is all of them where it can (`canInlineMain` in plugin-vue):
 * for JavaScript, and for TypeScript under the dev server. Otherwise it
 * makes a module of them (`Widget.vue?vue&type=script&setup=true&lang.ts`),
 * which tsover rewrites like any other: then there are none here.
 */
export function inlineScripts(descriptor: VueDescriptor, serving: boolean): VueBlock[] {
  const { script, scriptSetup } = descriptor;
  if (script?.src || scriptSetup?.src) {
    return [];
  }
  const lang = script?.lang || scriptSetup?.lang;
  const inline = !lang || lang === 'js' || (lang === 'ts' && serving);
  if (!inline) {
    return [];
  }
  const blocks = [script, scriptSetup].filter(
    (block): block is VueBlock => block !== null && block.content.includes('use tsover'),
  );
  const [first, second] = blocks;
  return first && second && second.loc.start.offset < first.loc.start.offset
    ? [second, first]
    : blocks;
}

/**
 * Where a `'use tsover'` directive at the top of a block is, relative to
 * the block, if there is one.
 */
export function leadingDirective(content: string): [number, number] | undefined {
  const found = /^((?:\s|\/\/[^\n]*\n|\/\*[\s\S]*?\*\/)*)(['"])use tsover\2;?/.exec(content);
  return found ? [found[1]!.length, found[0].length] : undefined;
}
