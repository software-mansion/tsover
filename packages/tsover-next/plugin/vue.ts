/**
 * The script blocks of a Vue component, which tsover rewrites in the
 * component's source before its compiler reads it: @vitejs/plugin-vue and
 * vue-loader both compile a block from that source, and move parts of it
 * (the arguments of `<script setup>`'s macros) where a rewrite of the
 * compiled module would no longer see them in the directive's scope.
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
 * The script blocks of a component to rewrite in its source, in the order
 * they are written: those with a `'use tsover'`. Every compiler takes them
 * from there. plugin-vue makes a module of a TypeScript block in a build
 * (`Widget.vue?vue&type=script&setup=true&lang.ts`), but the arguments of
 * `<script setup>`'s macros (prop defaults, `withDefaults`, `defineModel`,
 * `defineEmits`) go to the component's options, out of `setup()` and so out
 * of the directive's scope there: they are only in it in the source.
 */
export function sourceScripts(descriptor: VueDescriptor): ScriptBlock[] {
  const { script, scriptSetup } = descriptor;
  if (script?.src || scriptSetup?.src) {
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
    const directive = prologueDirective(block.content);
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

/** Spaces, line breaks and comments. */
const gap = /^(?:\s|\/\/[^\n]*|\/\*[\s\S]*?\*\/)*/;

/**
 * What, at the start of the next line, carries an expression on rather than
 * starting a statement (`++` and `--` there start one).
 */
const continues = /^(?:(?!\+\+|--)[-+*/%.([?:,=<>&|^`]|in\b|instanceof\b)/;

/** A string literal, as a directive is written. */
const directiveString = /^(['"])((?:(?!\1)[^\\\n]|\\.)*)\1/;

/**
 * Where a `'use tsover'` directive in the prologue of a block is, relative
 * to the block, if there is one: the directives at its top, such as
 * `'use strict'`, each a string on its own.
 */
function prologueDirective(content: string): [number, number] | undefined {
  let at = 0;
  for (;;) {
    at += gap.exec(content.slice(at))![0].length;
    const found = directiveString.exec(content.slice(at));
    if (!found) {
      return undefined;
    }
    const start = at;
    at += found[0].length;
    const rest = content.slice(at);
    const after = gap.exec(rest)![0];
    // A string followed by more of an expression (`'a' + b`, or `'a'` and a
    // line that starts with `(`) is no directive.
    const next = rest.slice(after.length);
    const ends = next === '' || next[0] === ';' || (after.includes('\n') && !continues.test(next));
    if (!ends) {
      return undefined;
    }
    const semicolon = next[0] === ';' ? after.length + 1 : 0;
    if (found[2] === 'use tsover') {
      return [start, at + semicolon];
    }
    at += semicolon;
  }
}
