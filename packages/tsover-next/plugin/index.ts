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
import { compose } from './compose.ts';
import { leadingDirective, sourceScripts, type VueCompiler, vueParser } from './vue.ts';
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

/** A rewritten module and its source map back to the code it was given. */
interface Rewritten {
  code: string;
  map: SourceMap;
}

/**
 * How a bundler loads a module, in the transform server's terms, and, for a
 * component, which part of it is a script in which language.
 */
type Loading = Pick<Request, 'moduleKind' | 'typeOnlyEsm' | 'lang' | 'block'>;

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
    return { code: answer.code, map: answer.map };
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
          ? await component(code, id, warn)
          : await rewrite(code, id, { moduleKind: webpackModuleKind(moduleType) }, warn);
        return result && { code: result.code, map: compose(result.map, map) };
      },
    };
    plugin[meta.framework] = ((compiler: WebpackCompiler) => {
      compiler.options.module.rules.unshift({
        enforce: 'pre',
        use(data: { resource?: string | null; resourceQuery?: string }) {
          const id = data.resource ? data.resource + (data.resourceQuery ?? '') : undefined;
          const included =
            id !== undefined && (isComponent(fileOf(id)) ? !excluded(id) : transformInclude(id));
          return included ? [{ loader, ident, options: loaderOptions }] : [];
        },
      });
    }) as never;
  } else {
    // Rollup, and Vite and Rolldown after it, load every module as an ES
    // module unless its own syntax says otherwise, and Rolldown's TypeScript
    // transform keeps one with only type-only imports an ES module.
    const loading: Loading = { moduleKind: 'esm', typeOnlyEsm: true };
    let serving = false;
    const component = components(rewrite, root);
    const report = onceEach();
    const compiler = (): VueCompiler => (serving ? 'vite serve' : 'vite build');
    plugin.vite = {
      configResolved(config) {
        serving = config.command === 'serve';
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
          return (await component(code, context.file, compiler(), () => {}))?.code ?? code;
        };
      },
    };
    plugin.transformInclude = (id) => (isComponent(id) ? !excluded(id) : transformInclude(id));
    plugin.transform = async function (code: string, id: string) {
      const warnings: string[] = [];
      const warn = (message: string) => warnings.push(message);
      const result = isComponent(id)
        ? await component(code, id, compiler(), warn)
        : await rewrite(code, id, loading, warn);
      report(id, warnings, (message) => this.warn(message));
      return result;
    };
  }
  return plugin;
};

/**
 * Whether a module id is a component file itself, as a framework's plugin
 * compiles it (`Widget.vue`), rather than one of its blocks
 * (`Widget.vue?vue&type=style&index=0&lang.css`).
 */
function isComponent(id: string): boolean {
  return /\.(vue|svelte|astro)$/.test(id);
}

/**
 * Rewrites the scripts of a component that its framework's plugin compiles
 * into the component's own module, where tsover, whose transform runs
 * first, would otherwise not see them: Vue's, in the component's source
 * (see ./vue.ts). Svelte's and Astro's it cannot, and says so.
 */
function components(rewrite: Core['rewrite'], root: string) {
  let parseVue: ReturnType<typeof vueParser> | null = null;
  // Every block Vue compiles is an ES module.
  const loading: Loading = { moduleKind: 'esm' };
  return async (
    code: string,
    id: string,
    compiler: VueCompiler,
    warn: (message: string) => void,
  ): Promise<Rewritten | null> => {
    if (!code.includes('use tsover')) {
      return null;
    }
    const file = fileOf(id);
    const unseen = (reason: string) =>
      warn(`[tsover] ${id}: its 'use tsover' scope is not rewritten: ${reason}`);
    if (!file.endsWith('.vue')) {
      const reason = unseenScope(code, file);
      if (reason) {
        unseen(reason);
      }
      return null;
    }
    parseVue ??= vueParser(root);
    if (!parseVue) {
      unseen('vue/compiler-sfc, which reads Vue components, is not installed.');
      return null;
    }
    const { descriptor } = parseVue(code, { filename: file });
    let current = code;
    let map: SourceMap | undefined;
    // Where the blocks after a rewritten one have moved to.
    let shift = 0;
    for (const block of sourceScripts(descriptor, compiler)) {
      const start = block.loc.start.offset + shift;
      const end = block.loc.end.offset + shift;
      let sent = current;
      const directive = leadingDirective(block.content);
      if (!block.setup && descriptor.scriptSetup && directive) {
        // Vue puts `<script setup>` in the same module, behind it, so a
        // directive here would take in what `<script setup>` says too; and
        // where plugin-vue makes a module of the two, imports go in front
        // of it and it is none. It is left out here as it is there.
        warn(
          `[tsover] ${id}: 'use tsover' at the top of <script> is not a directive once Vue adds <script setup> to its module, so the operators it was meant for were not rewritten. Put it at the start of \`<script setup>\` or of a function instead.`,
        );
        sent = blank(current, start + directive[0], start + directive[1]);
      }
      const lang = block.lang || 'js';
      const result = await rewrite(sent, id, { ...loading, lang, block: [start, end] }, warn);
      if (result) {
        result.map.sourcesContent = [current];
        map = map ? (compose(result.map, map) as SourceMap) : result.map;
        shift += result.code.length - sent.length;
        current = result.code;
      }
    }
    return map ? { code: current, map } : null;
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
  return (code: string, id: string, warn: (message: string) => void) => {
    const file = fileOf(id);
    let last = made.get(file);
    if (last?.code !== code) {
      const main = file === id;
      last = { code, result: component(code, file, 'vue-loader', main ? warn : () => {}) };
      made.set(file, last);
    }
    return last.result;
  };
}

/** `text` with spaces from `start` to `end`. */
function blank(text: string, start: number, end: number): string {
  return text.slice(0, start) + ' '.repeat(end - start) + text.slice(end);
}

/**
 * Why the code of a `'use tsover'` scope in a Svelte or Astro component
 * never reaches tsover as a script, if it does not: its framework's plugin
 * compiles it inside its own transform, which runs after tsover's, from
 * the component's source. Svelte compiles every script into the component,
 * and Astro its frontmatter (its `<script>` tags become modules of their
 * own).
 */
function unseenScope(code: string, file: string): string | undefined {
  if (file.endsWith('.astro')) {
    const frontmatter = /^\s*---([\s\S]*?)---/.exec(code)?.[1] ?? '';
    return frontmatter.includes('use tsover')
      ? 'Astro compiles the frontmatter into the component. Move the code into a module of its own.'
      : undefined;
  }
  const unseen = [...code.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/g)].some(
    ([, attributes = '', body = '']) => body.includes('use tsover') && !/\bsrc=/.test(attributes),
  );
  return unseen
    ? 'Svelte compiles its scripts into the component. Move the code into a module of its own.'
    : undefined;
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
      build.onLoad({ filter: /.*/, namespace: 'file' }, async (args) => {
        if (args.suffix || !transformInclude(args.path)) {
          return undefined;
        }
        const code = await readFile(args.path, 'utf8');
        const warnings: Array<{ text: string }> = [];
        // esbuild takes both module kinds, but a `require` of a module it
        // leaves out of an ES module bundle throws.
        const loading = { moduleKind: esbuildModuleKind(build.initialOptions.format) };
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

/**
 * The module kind of what esbuild writes, which is what a module that does
 * not say how it loads others is best bound as.
 */
function esbuildModuleKind(format: string | undefined): ModuleKind | undefined {
  if (format === 'esm') {
    return 'esm';
  }
  return format === 'cjs' ? 'commonjs' : undefined;
}

/** The part of esbuild's plugin build object the plugin uses. */
interface EsbuildBuild {
  initialOptions: { loader?: Record<string, string>; format?: string };
  onLoad(
    options: { filter: RegExp; namespace?: string },
    callback: (args: { path: string; suffix?: string }) => Promise<object | undefined>,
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
