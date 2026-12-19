/**
 * Bundler plugin that rewrites overloaded operators inside `'use tsover'`
 * scopes into `tsover-runtime` calls, using the native tsover binary.
 */

import { readFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { dirname, extname, isAbsolute, join, parse, relative } from 'node:path';
import { minimatch } from 'minimatch';
import { createUnplugin, type UnpluginFactory, type UnpluginOptions } from 'unplugin';
import { findBinary } from './binary.ts';
import {
  TransformClient,
  type Answer,
  type ModuleKind,
  type Request,
  type SourceMap,
} from './client.ts';
import { beneath, compose, soleContent } from './compose.ts';
import { type ScriptBlock, type SvelteParse, svelteParser, svelteScripts } from './svelte.ts';
import { sourceScripts, type VueParse, vueParser } from './vue.ts';
import type { LoaderOptions } from './loader.ts';
import type {
  EsbuildPlugin,
  Mode,
  RollupLikePlugin,
  TsOverPluginOptions,
  WebpackLikePlugin,
} from './options.ts';

export type {
  EsbuildPlugin,
  Mode,
  RollupLikePlugin,
  TsOverPluginOptions,
  WebpackLikePlugin,
} from './options.ts';

/** Exports the helpers rewritten code calls. Rewritten files import them. */
const runtime = 'tsover-runtime';

const defaultInclude = ['**/*.ts', '**/*.tsx', '**/*.mts', '**/*.cts'];
const defaultExclude = ['node_modules/**', '**/node_modules/**'];

/** Forward slashes, which glob patterns use on every platform. */
function slashes(path: string): string {
  return path.replaceAll('\\', '/');
}

/** A glob, and what part of a module id it is matched against. */
interface Pattern {
  glob: string;
  /**
   * `absolute`: the whole id. `root`: the id relative to the root, which must
   * be inside it. `anywhere`: the id without its file system root (`/`,
   * `C:/`, `//server/share/`).
   */
  against: 'absolute' | 'root' | 'anywhere';
}

/**
 * The patterns of an `include` or `exclude` option. A relative pattern that
 * names a directory (`src/**`) is relative to the root; one that starts with
 * `**` or names no directory (`*.ts`) matches anywhere. The root itself is
 * never part of a glob, so nothing in its path is read as glob syntax.
 */
function patterns(value: string | string[] | undefined, fallback: string[]): Pattern[] {
  const list = value === undefined ? fallback : Array.isArray(value) ? value : [value];
  return list.map((pattern) => {
    const glob = slashes(pattern);
    if (isAbsolute(pattern)) {
      return { glob, against: 'absolute' };
    }
    if (glob.startsWith('**') || !glob.includes('/')) {
      return { glob, against: 'anywhere' };
    }
    return { glob: glob.replace(/^\.\//, ''), against: 'root' };
  });
}

/** What the patterns of each kind are matched against, for one file. */
type Subjects = Record<Pattern['against'], string | undefined>;

function subjects(file: string, root: string): Subjects {
  const local = slashes(relative(root, file));
  const inside = local !== '..' && !local.startsWith('../') && !isAbsolute(local);
  return {
    absolute: slashes(file),
    root: inside ? local : undefined,
    anywhere: slashes(file).slice(slashes(parse(file).root).length),
  };
}

function matches(file: Subjects, list: Pattern[]): boolean {
  return list.some(({ glob, against }) => {
    const subject = file[against];
    // `dot`: ids often pass through dot directories (`~/.cache`,
    // `node_modules/.pnpm`), which `**` would otherwise refuse to cross.
    return subject !== undefined && minimatch(subject, glob, { dot: true, matchBase: true });
  });
}

/** The file a module id refers to, without query or hash. */
function fileOf(id: string): string {
  return id.replace(/[?#].*$/, '');
}

/** The languages a module id's query can give, as extensions. */
const langs = new Set(['ts', 'tsx', 'mts', 'cts', 'js', 'jsx', 'mjs', 'cjs']);

/**
 * The language the query of a module id gives a module whose file is not a
 * script, as an extension: a block of a component that a framework's plugin
 * loads as a module of its own, such as `Widget.vue?vue&type=script&lang.ts`
 * (Vite) or `Widget.vue?vue&type=script&lang=ts` (webpack).
 */
function queryLang(id: string): string | undefined {
  const query = /\?([^#]*)/.exec(id)?.[1] ?? '';
  for (const part of query.split('&')) {
    const lang = /^lang[.=](\w+)$/.exec(part)?.[1];
    if (lang !== undefined && langs.has(lang)) {
      return lang;
    }
  }
  return undefined;
}

/**
 * A rewritten module, its source map back to the code it was given, and
 * the helpers it calls.
 */
interface Rewritten {
  code: string;
  map: SourceMap;
  helpers: string[];
}

/**
 * How a bundler loads a module, in the transform server's terms, and, for a
 * component, which part of it is a script in which language.
 */
type Loading = Pick<
  Request,
  'moduleKind' | 'bindAs' | 'typeOnlyEsm' | 'lang' | 'block' | 'bound' | 'runtime' | 'keepTargets'
>;

/** What every bundler's adapter shares. */
interface Core {
  /** Whether the options include the module `id`. */
  transformInclude(id: string): boolean;
  /** Whether the options exclude the module `id`. */
  excluded(id: string): boolean;
  /**
   * Rewrites one module, or says there is nothing to rewrite. `loading` is
   * what the bundler tells about how it loads the module.
   */
  rewrite(
    code: string,
    id: string,
    loading: Loading,
    warn: (message: string) => void,
  ): Promise<Rewritten | null>;
  /** Stops the transform server until the next rewrite. */
  close(): void;
  /** Where the project is, which relative patterns are relative to. */
  root: string;
}

function core(options: TsOverPluginOptions): Core {
  const root = process.cwd();
  const include = patterns(options.include, defaultInclude);
  const exclude = patterns(options.exclude, defaultExclude);
  const mode: Mode = options.mode ?? 'runtime';
  const client = new TransformClient(() => findBinary(import.meta.url));

  // A script block is matched as a file of its language too, so that
  // `**/*.ts` takes in `Widget.vue?vue&type=script&lang.ts`.
  const names = (id: string): Subjects[] => {
    const file = fileOf(id);
    const lang = queryLang(id);
    return (lang === undefined ? [file] : [file, `${file}.${lang}`]).map((name) =>
      subjects(name, root),
    );
  };
  const excluded = (id: string): boolean =>
    id.startsWith('\0') || names(id).some((name) => matches(name, exclude));
  const transformInclude = (id: string): boolean =>
    !excluded(id) && names(id).some((name) => matches(name, include));

  const rewrite = async (
    code: string,
    id: string,
    loading: Loading,
    warn: (message: string) => void,
  ): Promise<Rewritten | null> => {
    // Most files have no operator scope and never reach the binary.
    if (!code.includes('use tsover')) {
      return null;
    }
    let answer: Answer;
    try {
      answer = await client.transform({
        file: fileOf(id),
        lang: queryLang(id),
        code,
        mode,
        runtime,
        ...loading,
      });
    } catch (error) {
      throw new Error(`[tsover] Failed to transform ${id}: ${(error as Error).message}`, {
        cause: error,
      });
    }
    if (answer.error) {
      throw new Error(`[tsover] Failed to transform ${id}: ${answer.error}`);
    }
    if (answer.warning) {
      warn(`[tsover] ${id}: ${answer.warning}`);
    }
    if (answer.code === undefined || answer.map === undefined) {
      return null;
    }
    return { code: answer.code, map: answer.map, helpers: answer.helpers ?? [] };
  };

  return { transformInclude, excluded, rewrite, close: () => client.close(), root };
}

let instances = 0;

/**
 * The plugin for each bundler unplugin has an adapter for. Declared here
 * rather than as unplugin's `UnpluginInstance`, whose declarations take in
 * those of every bundler unplugin supports, some of which no project has
 * installed (`@farmfe/core`, `unloader`).
 */
export interface TsOverUnplugin {
  vite(options?: TsOverPluginOptions): RollupLikePlugin;
  rollup(options?: TsOverPluginOptions): RollupLikePlugin;
  rolldown(options?: TsOverPluginOptions): RollupLikePlugin;
  webpack(options?: TsOverPluginOptions): WebpackLikePlugin;
  rspack(options?: TsOverPluginOptions): WebpackLikePlugin;
  /** unplugin's esbuild adapter. {@link esbuildPlugin} is tsover's. */
  esbuild(options?: TsOverPluginOptions): EsbuildPlugin;
}

/**
 * The factory `createUnplugin` takes, declared without unplugin's types
 * for the same reason as {@link TsOverUnplugin}.
 */
export type TsOverUnpluginFactory = (
  options: TsOverPluginOptions | undefined,
  meta: { framework: string },
) => { name: string; enforce?: 'pre' | 'post' };

const factory: UnpluginFactory<TsOverPluginOptions | undefined> = (
  options = {},
  meta,
): UnpluginOptions => {
  const { transformInclude, excluded, rewrite, close, root } = core(options);
  const plugin: UnpluginOptions = {
    name: 'tsover',
    enforce: 'pre',
    buildEnd() {
      close();
    },
  };

  if (meta.framework === 'webpack' || meta.framework === 'rspack') {
    // unplugin's own loader drops a returned source map when the module has
    // none yet, and replaces one it has instead of composing the two, so
    // these bundlers get a loader that composes.
    const ident = `tsover-${++instances}`;
    const loader = loaderPath();
    const component = vueLoaderComponents(components(rewrite, root));
    const loaderOptions: LoaderOptions = {
      async transform(code, id, map, moduleType, warn) {
        const result = isComponent(fileOf(id))
          ? await component.rewrite(code, id, warn)
          : await rewrite(code, id, { moduleKind: webpackModuleKind(moduleType) }, warn);
        return result && { code: result.code, map: compose(result.map, map) };
      },
    };
    // vue-loader compiles a block from the rewritten component and maps it
    // there, whatever map the component came with; this takes the block's
    // map, after every other loader, back to the component as written.
    // vue-loader's pitcher puts this loader in a block's request more than
    // once, so it only takes a map that still describes the rewrite.
    const afterOptions: LoaderOptions = {
      async transform(code, id, map) {
        const described = soleContent(map);
        const made = described === undefined ? null : component.madeOf(fileOf(id), described);
        return made ? { code, map: beneath(map, made.map) } : null;
      },
    };
    plugin[meta.framework] = ((compiler: WebpackCompiler) => {
      compiler.options.module.rules.unshift(
        {
          enforce: 'pre',
          use(data: RuleData) {
            const module = ruleId(data);
            const included =
              module !== undefined &&
              (isComponent(fileOf(module)) ? !excluded(module) : transformInclude(module));
            return included ? [{ loader, ident, options: loaderOptions }] : [];
          },
        },
        {
          enforce: 'post',
          use(data: RuleData) {
            const module = ruleId(data);
            const block =
              module !== undefined && module.includes('?vue') && isComponent(fileOf(module));
            return block ? [{ loader, ident: `${ident}-after`, options: afterOptions }] : [];
          },
        },
      );
    }) as never;
  } else {
    // Rollup, and Vite and Rolldown after it, load every module as an ES
    // module unless its own syntax says otherwise, and Rolldown's TypeScript
    // transform keeps one with only type-only imports an ES module.
    const loading: Loading = { moduleKind: 'esm', typeOnlyEsm: true };
    const rewriteComponent = components(rewrite, root);
    // The last rewrite of each component, by file.
    const made = new Map<string, Rewritten | null>();
    const component = async (code: string, id: string, warn: (message: string) => void) => {
      const result = await rewriteComponent(code, id, warn);
      made.set(fileOf(id), result);
      return result;
    };
    const report = onceEach();
    let vueLoad: VueLoad | undefined;
    plugin.vite = {
      configResolved(config) {
        const vue = config.plugins.find((candidate) => candidate.name === 'vite:vue');
        vueLoad = typeof vue?.load === 'function' ? vue.load : vue?.load?.handler;
      },
      // plugin-vue loads a block of a component (its script, compiled, in a
      // build) from the component as it compiled it, which is the rewrite,
      // and maps it there; this takes the block's map back to the component
      // as written.
      async load(id, loadOptions) {
        const block = vueLoad && /[?&]vue&type=(?:script|template)\b/.test(id);
        const rewritten = block ? made.get(fileOf(id)) : undefined;
        if (!rewritten) {
          return null;
        }
        const loaded = await vueLoad!(id, loadOptions);
        if (!loaded || typeof loaded !== 'object' || !loaded.map) {
          return loaded;
        }
        return { code: loaded.code, map: beneath(loaded.map, rewritten.map) };
      },
      // plugin-vue tells what an edit changed by comparing the component as
      // it compiled it, which is the rewrite, with the file as it reads it.
      handleHotUpdate(context) {
        if (!context.file.endsWith('.vue') || excluded(context.file)) {
          return;
        }
        const read = context.read;
        context.read = async () => {
          const code = await read();
          return (await component(code, context.file, () => {}))?.code ?? code;
        };
      },
    };
    plugin.transformInclude = (id) => (isComponent(id) ? !excluded(id) : transformInclude(id));
    plugin.transform = async function (code: string, id: string) {
      const warnings: string[] = [];
      const warn = (message: string) => warnings.push(message);
      const result = isComponent(id)
        ? await component(code, id, warn)
        : await rewrite(code, id, loading, warn);
      // A Vue component's own pass has warned of its scripts' directives.
      const block = /\.vue\?vue&type=script\b/.test(id);
      report(id, block ? [] : warnings, (message) => this.warn(message));
      return result;
    };
  }
  return plugin;
};

/**
 * Whether a module id is a component, as a framework's plugin compiles it:
 * the file (`Widget.vue`), with any query of the project's own
 * (`Widget.vue?page`, as `import.meta.glob` adds), but not one of the
 * framework's requests of its blocks (`Widget.vue?vue&type=style&index=0`,
 * `Widget.svelte?svelte&type=style`) nor of the file as text or an asset
 * (`?raw`, `?url`), which plugin-vue and vite-plugin-svelte do not compile.
 */
function isComponent(id: string): boolean {
  if (!/\.(vue|svelte|astro)$/.test(fileOf(id))) {
    return false;
  }
  const query = new URLSearchParams(/\?([^#]*)/.exec(id)?.[1] ?? '');
  return !notComponents.some((name) => query.has(name));
}

/** Query parameters of a component's id that ask for something else of it. */
const notComponents = ['vue', 'svelte', 'astro', 'raw', 'url', 'inline', 'direct'];

/**
 * Rewrites the scripts of a component that its framework's plugin compiles
 * from the component's source into the component's own module, where tsover
 * would otherwise not see them: Vue's (see ./vue.ts) and Svelte's (see
 * ./svelte.ts), in the component's source, which tsover sees first. Each
 * script is rewritten as a module of its own. Astro's frontmatter it does
 * not, and says so.
 */
function components(rewrite: Core['rewrite'], root: string) {
  let parseVue: VueParse | undefined | null = null;
  let parseSvelte: SvelteParse | undefined | null = null;
  // Every script these frameworks compile is an ES module.
  const loading: Loading = { moduleKind: 'esm' };
  return async (
    code: string,
    id: string,
    warn: (message: string) => void,
  ): Promise<Rewritten | null> => {
    if (!code.includes('use tsover')) {
      return null;
    }
    const file = fileOf(id);
    const unseen = (reason: string) =>
      warn(`[tsover] ${id}: its 'use tsover' scope is not rewritten: ${reason}`);
    let blocks: ScriptBlock[];
    // Svelte tells what changed by the assignments to each variable, so an
    // assignment's target has to stay the user's own expression.
    const keepTargets = file.endsWith('.svelte');
    if (file.endsWith('.vue')) {
      parseVue ??= vueParser(root);
      if (!parseVue) {
        unseen('vue/compiler-sfc, which reads Vue components, is not installed.');
        return null;
      }
      blocks = sourceScripts(parseVue(code, { filename: file }).descriptor);
    } else if (file.endsWith('.svelte')) {
      parseSvelte ??= svelteParser(root);
      const scripts = svelteScripts(code, parseSvelte);
      if (scripts.unsure) {
        unseen(
          parseSvelte
            ? 'Svelte cannot parse it, and its markup did not read to the end, so a script after that may be missed.'
            : 'its markup did not read to the end, so a script after that may be missed. Install svelte, whose svelte/compiler reads components as Svelte does.',
        );
      }
      blocks = scripts.blocks;
    } else {
      const frontmatter = /^\s*---([\s\S]*?)---/.exec(code)?.[1] ?? '';
      if (frontmatter.includes('use tsover')) {
        unseen(
          'Astro compiles the frontmatter into the component. Move the code into a module of its own.',
        );
      }
      // Astro's `<script>` tags become modules of their own.
      return null;
    }
    let current = code;
    let map: SourceMap | undefined;
    // Where the blocks after a rewritten one have moved to.
    let shift = 0;
    // What the scripts rewritten so far bind, in the module they all go to.
    const bound = new Set<string>();
    for (const block of blocks) {
      const start = block.start + shift;
      const end = block.end + shift;
      let sent = current;
      if (block.misplaced) {
        warn(
          `[tsover] ${id}: 'use tsover' at the top of <script> is not a directive once Vue adds <script setup> to its module, so the operators it was meant for were not rewritten. Put it at the start of \`<script setup>\` or of a function instead.`,
        );
        sent = blank(current, block.misplaced[0] + shift, block.misplaced[1] + shift);
      }
      const request = {
        ...loading,
        lang: block.lang,
        block: [start, end] as [number, number],
        bound: [...bound],
        keepTargets,
      };
      const result = await rewrite(sent, id, request, warn);
      if (result) {
        result.helpers.forEach((helper) => bound.add(helper));
        result.map.sourcesContent = [current];
        map = map ? (compose(result.map, map) as SourceMap) : result.map;
        shift += result.code.length - sent.length;
        current = result.code;
      }
    }
    return map ? { code: current, map, helpers: [...bound] } : null;
  };
}

/**
 * {@link components} for vue-loader, which compiles each block of a
 * component from the source that the block's own request is given: every
 * request of the component gets the same rewrite, made once, so that the
 * blocks agree (vue-loader derives the component's id from it), and its
 * warnings go with the component's main request alone.
 */
function vueLoaderComponents(component: ReturnType<typeof components>) {
  const made = new Map<string, { code: string; result: Promise<Rewritten | null> }>();
  // The last few rewrites of each component. vue-loader says which one a
  // block's map describes by the code in it, whichever request of the
  // component came last.
  const kept = new Map<string, Rewritten[]>();
  const keep = (file: string, rewritten: Rewritten | null) => {
    if (!rewritten) {
      return;
    }
    const rewrites = (kept.get(file) ?? []).filter((other) => other.code !== rewritten.code);
    kept.set(file, [...rewrites, rewritten].slice(-keptRewrites));
  };
  return {
    rewrite(code: string, id: string, warn: (message: string) => void) {
      const file = fileOf(id);
      let last = made.get(file);
      if (last?.code !== code) {
        const main = file === id;
        const result = component(code, file, main ? warn : () => {});
        // Before the loader that asked goes on, so before a later one asks
        // what was made.
        result.then(
          (rewritten) => keep(file, rewritten),
          () => {},
        );
        last = { code, result };
        made.set(file, last);
      }
      return last.result;
    },
    /** The rewrite of the component `file` that made `code`, if one did. */
    madeOf: (file: string, code: string): Rewritten | null =>
      kept.get(file)?.find((rewritten) => rewritten.code === code) ?? null,
  };
}

/** How many rewrites of a component are kept for the maps of its blocks. */
const keptRewrites = 4;

/** `text` with spaces from `start` to `end`. */
function blank(text: string, start: number, end: number): string {
  return text.slice(0, start) + ' '.repeat(end - start) + text.slice(end);
}

/**
 * Passes on the warnings of each module once, until they change. A dev
 * server transforms a module again on every edit and every new request.
 */
function onceEach() {
  const last = new Map<string, string>();
  return (id: string, warnings: string[], warn: (message: string) => void) => {
    // Vite marks a module requested again after an edit with `t=`.
    const key = id.replace(/([?&])t=\d+&?/, '$1').replace(/[?&]$/, '');
    const text = warnings.join('\n');
    if (last.get(key) !== text) {
      warnings.forEach(warn);
    }
    if (text) {
      last.set(key, text);
    } else {
      last.delete(key);
    }
  };
}

/**
 * The esbuild plugin. esbuild has no transform step: the first plugin whose
 * `onLoad` returns contents loads the module, and nothing runs after it. So
 * this one returns contents only for a module it rewrote, and leaves every
 * other one to the plugins after it and to esbuild's own loaders, which
 * unplugin's adapter does not. A module imported with a query or hash
 * (`./logo.svg?raw`) is something another plugin makes of the file, and is
 * never touched.
 */
function esbuildAdapter(options: TsOverPluginOptions = {}): EsbuildPlugin {
  return {
    name: 'tsover',
    setup(build: EsbuildBuild) {
      const { transformInclude, rewrite, close } = core(options);
      const loading = esbuildLoading(build.initialOptions);
      if (loading.runtime === esbuildRuntime) {
        // The helpers of a module that `require`s them, as an ES module of
        // its own, whose import of the runtime esbuild writes as an import.
        build.onResolve({ filter: /^tsover:runtime$/ }, (args) => ({
          path: args.resolveDir,
          namespace: esbuildRuntime,
        }));
        build.onLoad({ filter: /.*/, namespace: esbuildRuntime }, (args) => ({
          contents: `export { ${helperNames.join(', ')} } from ${JSON.stringify(runtime)};\n`,
          loader: 'js',
          resolveDir: args.path,
        }));
      }
      build.onLoad({ filter: /.*/, namespace: 'file' }, async (args) => {
        if (args.suffix || !transformInclude(args.path)) {
          return undefined;
        }
        const code = await readFile(args.path, 'utf8');
        const warnings: Array<{ text: string }> = [];
        const result = await rewrite(code, args.path, loading, (text) => warnings.push({ text }));
        if (!result) {
          // Contents left unset: the next plugin, or esbuild, loads it.
          return warnings.length > 0 ? { warnings } : undefined;
        }
        const extension = extname(args.path);
        const map = Buffer.from(JSON.stringify(result.map)).toString('base64');
        return {
          // esbuild reads an inline source map and composes it with its own.
          contents: `${result.code}\n//# sourceMappingURL=data:application/json;base64,${map}\n`,
          loader: build.initialOptions.loader?.[extension] ?? esbuildLoaders[extension] ?? 'ts',
          resolveDir: dirname(args.path),
          warnings,
        };
      });
      build.onEnd(() => close());
    },
  };
}

/** esbuild's default loader for each extension the plugin rewrites. */
const esbuildLoaders: Record<string, string> = {
  '.ts': 'ts',
  '.mts': 'ts',
  '.cts': 'ts',
  '.tsx': 'tsx',
  '.js': 'js',
  '.mjs': 'js',
  '.cjs': 'js',
  '.jsx': 'jsx',
};

/** The helpers the runtime exports. */
const helperNames = ['add', 'sub', 'mul', 'div', 'pow', 'mod'].map((name) => `__tsover_${name}`);

/** Where esbuild's ES module bundles take the helpers from: see below. */
const esbuildRuntime = 'tsover:runtime';

/**
 * How esbuild loads the modules it builds with `options`. Bundling, it takes
 * each module as its syntax says, which the server judges the same way, so
 * it is told nothing; but in an ES module bundle a `require` of a module
 * left out of it (`external`) throws, so the helpers come from a module of
 * the plugin's that imports them. Not bundling, it writes each module out
 * as it is, in its output `format` if one is given.
 */
function esbuildLoading(options: EsbuildBuild['initialOptions']): Loading {
  if (options.bundle !== true) {
    return { bindAs: esbuildModuleKind(options.format) };
  }
  const platform = options.platform ?? 'browser';
  const format = options.format ?? { node: 'cjs', neutral: 'esm' }[platform] ?? 'iife';
  return format === 'esm' ? { runtime: esbuildRuntime } : {};
}

/** The module kind of esbuild's output `format`. */
function esbuildModuleKind(format: string | undefined): ModuleKind | undefined {
  if (format === 'esm') {
    return 'esm';
  }
  return format === 'cjs' ? 'commonjs' : undefined;
}

/** The part of esbuild's plugin build object the plugin uses. */
interface EsbuildBuild {
  initialOptions: {
    loader?: Record<string, string>;
    format?: string;
    bundle?: boolean;
    platform?: string;
  };
  onResolve(
    options: { filter: RegExp },
    callback: (args: { resolveDir: string }) => { path: string; namespace: string },
  ): void;
  onLoad(
    options: { filter: RegExp; namespace?: string },
    callback: (args: {
      path: string;
      suffix?: string;
    }) => Promise<object | undefined> | object | undefined,
  ): void;
  onEnd(callback: () => void): void;
}

/**
 * How webpack or Rspack loads a module of the given type: `javascript/esm`
 * (a `.mjs` file, or `.js` in a `"type": "module"` package) as an ES module,
 * `javascript/dynamic` (`.cjs`, or `.js` in a `"type": "commonjs"` package)
 * as CommonJS, and `javascript/auto` either way.
 */
function webpackModuleKind(type: string | undefined): ModuleKind | undefined {
  if (type === 'javascript/esm') {
    return 'esm';
  }
  return type === 'javascript/dynamic' ? 'commonjs' : undefined;
}

/** plugin-vue's `load` hook. */
type VueLoad = (id: string, options?: { ssr?: boolean }) => Promise<VueLoaded> | VueLoaded;
type VueLoaded = string | { code: string; map?: unknown } | null | undefined;

/** What webpack and Rspack tell a rule's `use` about a module. */
interface RuleData {
  resource?: string | null;
  resourceQuery?: string;
}

/** The module id a rule is asked about. */
function ruleId(data: RuleData): string | undefined {
  return data.resource ? data.resource + (data.resourceQuery ?? '') : undefined;
}

/** The part of a webpack or Rspack compiler the loader is added to. */
interface WebpackCompiler {
  options: { module: { rules: unknown[] } };
}

/** The loader, built next to this package's other entry points. */
function loaderPath(): string {
  const manifest = createRequire(import.meta.url).resolve('tsover/package.json');
  return join(dirname(manifest), 'dist', 'plugin', 'loader.cjs');
}

/**
 * Factory function for creating the tsover unplugin. The esbuild plugin is
 * {@link esbuildPlugin}, not unplugin's.
 */
export const unpluginFactory: TsOverUnpluginFactory = factory as never;

/** The unplugin instance. */
export const unplugin: TsOverUnplugin = createUnplugin(factory) as never;

export const vitePlugin: (options?: TsOverPluginOptions) => RollupLikePlugin = unplugin.vite;
export const rollupPlugin: (options?: TsOverPluginOptions) => RollupLikePlugin = unplugin.rollup;
export const rolldownPlugin: (options?: TsOverPluginOptions) => RollupLikePlugin =
  unplugin.rolldown;
export const esbuildPlugin: (options?: TsOverPluginOptions) => EsbuildPlugin = esbuildAdapter;
export const webpackPlugin: (options?: TsOverPluginOptions) => WebpackLikePlugin = unplugin.webpack;
export const rspackPlugin: (options?: TsOverPluginOptions) => WebpackLikePlugin = unplugin.rspack;
