/**
 * The script blocks of a Vue component that its compiler takes from the
 * component's source rather than from a module tsover sees: @vitejs/plugin-vue
 * compiles some into the component's own module, and vue-loader compiles
 * each block from the component's source that its request is given. tsover
 * rewrites those in the component's source, before the compiler reads it.
 */

import { createRequire } from 'node:module';
import { join } from 'node:path';
import type { ScriptBlock } from './svelte.ts';

/** A script block, as vue/compiler-sfc parses it. */
interface VueBlock {
  content: string;
  lang?: string;
  src?: string;
  setup?: boolean | string;
  loc: { start: { offset: number }; end: { offset: number } };
}

export interface VueDescriptor {
  script: VueBlock | null;
  scriptSetup: VueBlock | null;
}

export type VueParse = (
  source: string,
  options: { filename: string },
) => { descriptor: VueDescriptor };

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
 * What compiles a component: plugin-vue in a Vite build or under its dev
 * server, or vue-loader.
 */
export type VueCompiler = 'vite build' | 'vite serve' | 'vue-loader';

/**
 * The script blocks of a component to rewrite in its source, in the order
 * they are written: those with a `'use tsover'` that its compiler compiles
 * from that source. For vue-loader that is all of them. plugin-vue compiles
 * them into the component's module where it can (`canInlineMain` in
 * plugin-vue): for JavaScript, and for TypeScript under the dev server.
 * Otherwise it makes a module of them
 * (`Widget.vue?vue&type=script&setup=true&lang.ts`), which tsover rewrites
 * like any other: then there are none here.
 */
export function sourceScripts(descriptor: VueDescriptor, compiler: VueCompiler): ScriptBlock[] {
  const { script, scriptSetup } = descriptor;
  if (script?.src || scriptSetup?.src) {
    return [];
  }
  const lang = script?.lang || scriptSetup?.lang;
  const inline =
    compiler === 'vue-loader' ||
    !lang ||
    lang === 'js' ||
    (lang === 'ts' && compiler === 'vite serve');
  if (!inline) {
    return [];
  }
  const blocks = [script, scriptSetup].filter(
    (block): block is VueBlock => block !== null && block.content.includes('use tsover'),
  );
  const [first, second] = blocks;
  const ordered =
    first && second && second.loc.start.offset < first.loc.start.offset ? [second, first] : blocks;
  return ordered.map((block) => {
    const start = block.loc.start.offset;
    const directive = leadingDirective(block.content);
    // Vue puts `<script setup>` in the same module, behind `<script>`, so a
    // directive at the top of `<script>` would take in what `<script
    // setup>` says too; and where plugin-vue makes a module of the two,
    // imports go in front of it and it is none. It is left out here too.
    const misplaced =
      !block.setup && scriptSetup && directive
        ? ([start + directive[0], start + directive[1]] as [number, number])
        : undefined;
    return { start, end: block.loc.end.offset, lang: block.lang || 'js', misplaced };
  });
}

/**
 * Where a `'use tsover'` directive at the top of a block is, relative to
 * the block, if there is one.
 */
function leadingDirective(content: string): [number, number] | undefined {
  const found = /^((?:\s|\/\/[^\n]*\n|\/\*[\s\S]*?\*\/)*)(['"])use tsover\2;?/.exec(content);
  return found ? [found[1]!.length, found[0].length] : undefined;
}
