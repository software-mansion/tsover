// Small, self-contained API cases, each in its own scratch directory, for the
// regression tests in tests/api.rs. Every case runs the same way against the
// stock compiler and tsover, so a test can compare the two.
//
//   node cases.mjs <sync|async> <server executable> <case> <scratch dir>
//
// Prints what the case saw as JSON.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { SourceMap } from 'node:module';
import { pathToFileURL } from 'node:url';

const [mode, exe, caseName, cwd] = process.argv.slice(2);
const { API, SymbolFlags } = await import(`typescript-native/${mode}`);
const { createFileSystemWithLib, serverFS } = await import('typescript-native/fs');

const file = path.join(cwd, 'a.ts');
const other = path.join(cwd, 'b.ts');
const config = path.join(cwd, 'tsconfig.json');
const second = path.join(cwd, 'second.json');
const extend = JSON.stringify({ extends: './tsconfig.json' });

const V =
  "import { Operator } from 'tsover-runtime';\nexport interface V { [Operator.plus](l: V, r: V): V; }\n";
const SRC = `${V}export function f(a: V) { 'use tsover'; const sum = a + a; return sum; }\n`;
const EDIT = SRC.replace('a + a', 'a + 1');
const GATE = { noEmitOnError: true, declaration: true };

/** One spelling of a path, whatever slashes and case the server answers with. */
function key(name) {
  const resolved = path.resolve(name).split(path.sep).join('/');
  return process.platform === 'win32' ? resolved.toLowerCase() : resolved;
}
const same = (a, b) => key(a) === key(b);
const base = (name) => name.split(/[\\/]/).pop();
const names = (result) => [...result.outputFiles.keys()].map(base).sort();
const layer = (files, more = {}) => ({
  fileSystem: { kind: 'layer', files, ...more },
});

function callbacks(given) {
  const all =
    'directoryExists fileExists getAccessibleEntries readFile realpath stat writeFile removeFile';
  return Object.fromEntries(all.split(' ').map((k) => [k, given[k] ?? serverFS.useOS]));
}

async function attempt(fn) {
  try {
    return await fn();
  } catch (error) {
    return { error: String(error.message).split(cwd).join('<dir>') };
  }
}

/**
 * A project of `a.ts` (plus `more`), supplied as a layer or written to disk,
 * opened in a fresh API.
 */
async function run(
  test,
  { text = SRC, options = {}, more = {}, disk = false, extra = {}, api: apiOptions = {} } = {},
) {
  const compilerOptions = {
    target: 'ES2022',
    module: 'ESNext',
    moduleResolution: 'Bundler',
    types: [],
    strict: true,
    skipLibCheck: true,
    outDir: 'out',
    ...options,
  };
  const files = {
    [config]: JSON.stringify({
      compilerOptions,
      files: ['a.ts', ...Object.keys(more).map((name) => path.relative(cwd, name))],
    }),
    [file]: text,
    ...more,
  };
  if (disk) for (const [name, contents] of Object.entries(files)) fs.writeFileSync(name, contents);
  const api = new API({ tsserverPath: exe, cwd, ...apiOptions });
  try {
    const snapshot = await api.createSnapshot({
      openProjects: [config],
      ...(!disk && layer(files)),
      ...extra,
    });
    return await test(snapshot, snapshot.getProjects()[0], api, files);
  } finally {
    await api.close();
  }
}

const typeText = async (checker, type) => (type ? await checker.typeToString(type) : undefined);

function nodes(sourceFile, kind) {
  const found = [];
  sourceFile.forEachChild(function visit(node) {
    if (kind === undefined || node.kind === kind) found.push(node);
    node.forEachChild(visit);
  });
  return found;
}

/** The type of `sum` and the semantic diagnostic codes of a project. */
async function sum(project) {
  const { checker, program } = project;
  const sourceFile = await program.getSourceFile(file);
  return [
    await typeText(
      checker,
      await checker.getTypeAtPosition(file, sourceFile.text.indexOf('sum =')),
    ),
    (await program.getSemanticDiagnostics()).map((d) => d.code),
  ];
}

const BINARY = 227;
const EQUALS = 63;
const EXPRESSION_STATEMENT = 245;
const PARENTHESIZED = 218;
const PROPERTY_ACCESS = 212;
const ELEMENT_ACCESS = 213;

/** A file with one rewritten operator, and a declaration after it. */
const PLAIN = "'use tsover'; export const sum = Math.PI + 2; export const after = 42;\n";

/** A value as JSON, without the scratch directory (or `dir`) in it. */
function scrub(value, dir = cwd, label = '<dir>') {
  const json = JSON.stringify(value);
  const forward = dir.split(path.sep).join('/');
  return JSON.parse(
    json.split(JSON.stringify(dir).slice(1, -1)).join(label).split(forward).join(label),
  );
}

/** How many requests the server has answered. */
async function requestCount(api) {
  const timing =
    mode === 'async'
      ? await api.client.fetchServerTiming()
      : JSON.parse(api.client.channel.requestSync('getServerTiming', ''));
  return timing.totals.requestCount;
}

/** Calls `see` with every answer the client receives. */
function watch(api, see) {
  const client = api.client;
  const request = client.apiRequest.bind(client);
  client.apiRequest = (method, params) => {
    const result = request(method, params);
    if (result instanceof Promise) return result.then((value) => (see(method, value), value));
    see(method, result);
    return result;
  };
}

const isHelper = (symbolName) => symbolName.includes('tsover');

/** The names of symbols, null for none. */
const symbolNames = (found) => found.map((symbol) => symbol?.name ?? null);

/** A file whose one operator is rewritten, with nothing to import. */
const ROOTED = "'use tsover'; let a = 1; let x = 0; x = a + 1;\n";

/** The stock lib.es5.d.ts, as the server names it. */
async function stockEs5() {
  return run(async (snapshot, { program }) =>
    (await program.getSourceFileNames()).find((name) => name.endsWith('lib.es5.d.ts')),
  );
}

/** A layer with `a.ts` (holding `text`) and a config listing `roots`. */
function rootsLayer(roots, options, text) {
  return layer({
    [config]: JSON.stringify({
      compilerOptions: {
        target: 'ES2022',
        types: [],
        strict: true,
        ...options,
      },
      files: roots,
    }),
    [file]: text,
  });
}

const cases = {
  // Resending a file's text unchanged keeps its rewrite.
  async repeat() {
    return run(async (snapshot, project) => {
      const before = await sum(project);
      const changed = await snapshot.update({
        ...layer({ [file]: SRC }),
        ensurePrograms: true,
      });
      const after = changed.getProjects()[0];
      const sourceFile = await after.program.getSourceFile(file);
      const node = nodes(sourceFile, BINARY)[0];
      return {
        before,
        after: await sum(after),
        node: await attempt(async () =>
          typeText(after.checker, await after.checker.getTypeAtLocation(node)),
        ),
      };
    });
  },

  // noEmitOnError looks at the checked program, which has an error the plain
  // one does not, for every kind of emit.
  async gate() {
    const text =
      V.replace('r: V', 'r: string') +
      "export function f(a: V) { 'use tsover'; const sum: string = a + 'a'; return sum; }\n";
    return run(
      async (snapshot, { program }) => {
        const all = await program.emitToString();
        const javascript = await program.emitToString(1);
        const written = await program.emit();
        return {
          emitSkipped: all.emitSkipped,
          codes: all.diagnostics.map((d) => d.code),
          all: names(all),
          javascript: names(javascript),
          written: written.emitSkipped,
          onDisk: fs.existsSync(path.join(cwd, 'gated')),
        };
      },
      { text, options: { ...GATE, outDir: 'gated' } },
    );
  },

  // A byte order mark in a file from disk, a layer or a callback.
  ...Object.fromEntries(
    ['disk', 'layer', 'callback'].map((kind) => [
      `bom-${kind}`,
      async () => {
        const bom = `﻿// 🙂 π\r\n${SRC}`;
        return run(
          async (snapshot, { program, checker }) => {
            const sourceFile = await program.getSourceFile(file);
            const position = sourceFile.text.lastIndexOf('V)');
            const declaration = sourceFile.text.indexOf('V {');
            const binary = nodes(sourceFile, BINARY)[0];
            return {
              text: sourceFile.text.length,
              position,
              symbol: (await checker.getSymbolAtPosition(file, position))?.name,
              declaration: (await checker.getSymbolAtPosition(file, declaration))?.name,
              binary: [binary.pos, binary.end],
              type: await attempt(async () =>
                typeText(checker, await checker.getTypeAtLocation(binary)),
              ),
              diagnostics: (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos]),
            };
          },
          {
            disk: kind !== 'layer',
            text: kind === 'callback' ? SRC : bom,
            api:
              kind === 'callback'
                ? {
                    fs: callbacks({
                      readFile: (name) => (same(name, file) ? bom : serverFS.useOS),
                    }),
                  }
                : {},
          },
        );
      },
    ]),
  ),

  // An update that opens another project.
  async open() {
    return run(async (snapshot) => {
      const next = await snapshot.update({
        ...layer({ [second]: extend }),
        openProjects: [second],
        ensurePrograms: true,
      });
      return Promise.all(next.getProjects().map(sum));
    });
  },

  // Another spelling of a file's name in an update.
  async alias() {
    return run(async (snapshot) => {
      const relative = await snapshot.update({
        ...layer({ 'a.ts': `${EDIT} ` }),
        ensurePrograms: true,
      });
      const projects = relative.getProjects();
      return { projects: projects.length, sum: await sum(projects[0]) };
    });
  },

  // A complete file system with the bundled libraries.
  async full() {
    return run(
      async (snapshot, project, api, files) => {
        const full = await api.createSnapshot({
          openProjects: [config],
          fileSystem: createFileSystemWithLib(Object.entries(files)),
        });
        const { program } = full.getProjects()[0];
        return {
          files: (await program.getSourceFileNames()).length,
          global: (await program.getGlobalDiagnostics()).map((d) => d.code),
          semantic: (await program.getSemanticDiagnostics()).map((d) => d.code),
        };
      },
      { text: 'export const a = [1].map((x) => x + 1);' },
    );
  },

  // A change notification answered in one snapshot does not leak into a
  // sibling made from the same base.
  async branch() {
    let read = SRC;
    return run(
      async (snapshot) => {
        read = EDIT;
        const changed = await snapshot.update({
          fileNotifications: { changed: [file] },
          ensurePrograms: true,
        });
        await sum(changed.getProjects()[0]);
        const sibling = await snapshot.update({ ensurePrograms: true });
        read = SRC;
        const project = sibling.getProjects()[0];
        return {
          text: (await project.program.getSourceFile(file)).text === SRC,
          sum: await sum(project),
        };
      },
      {
        disk: true,
        api: {
          fs: callbacks({
            readFile: (name) => (same(name, file) ? read : serverFS.useOS),
          }),
        },
      },
    );
  },

  // A file shared by a clean and a dirty project.
  async shared() {
    return run(async (snapshot, project, api, files) => {
      const before = await api.createSnapshot({
        openProjects: [config, second],
        ...layer({ ...files, [second]: extend }),
      });
      const next = await before.update({
        ...layer({ [file]: `// fresh\n${EDIT}` }),
        ensurePrograms: [before.getConfiguredProject(second).id],
      });
      const dirty = next.getConfiguredProject(config);
      const clean = next.getConfiguredProject(second);
      return {
        dirty: dirty.dirty,
        text: (await dirty.program.getSourceFile(file)).text.includes('a + a'),
        sum: await sum(dirty),
        clean: [clean.dirty, (await clean.program.getSourceFile(file)).text.startsWith('// fresh')],
      };
    });
  },

  // Emit writes through the client's writeFile callback, or not at all.
  ...Object.fromEntries(
    ['noop', 'callback'].map((kind) => [
      `write-${kind}`,
      async () => {
        const writes = [];
        return run(
          async (snapshot, project) => ({
            emitSkipped: await attempt(async () => (await project.program.emit()).emitSkipped),
            writes: writes.toSorted(),
            onDisk: fs.existsSync(path.join(cwd, 'written')),
          }),
          {
            options: { ...GATE, outDir: 'written' },
            api: {
              fs: callbacks({
                writeFile:
                  kind === 'noop'
                    ? serverFS.noop
                    : (name, data) => {
                        writes.push([base(name), data.includes('__tsover')]);
                      },
              }),
            },
          },
        );
      },
    ]),
  ),

  // Emit keeps to the outputs the options select.
  async 'declarations-only'() {
    return run(async (snapshot, project) => names(await project.program.emitToString()), {
      options: { ...GATE, emitDeclarationOnly: true },
    });
  },
  ...Object.fromEntries(
    [true, false].map((gated) => [
      `json-${gated}`,
      async () =>
        run(async (snapshot, project) => names(await project.program.emitToString()), {
          text: `${SRC}import json from './data.json' with { type: 'json' };\nexport const data = json;\n`,
          options: { resolveJsonModule: true, noEmitOnError: gated },
          more: { [path.join(cwd, 'data.json')]: '{"p": 1}' },
        }),
    ]),
  ),

  // A layer symlink to a file with operators.
  async symlink() {
    return run(
      async (snapshot, project) => ({
        text: (await project.program.getSourceFile(file)).text === SRC,
        sum: await sum(project),
      }),
      {
        disk: true,
        text: 'export const x = 123;',
        extra: layer({ [other]: SRC }, { symlinks: { [file]: { target: 'b.ts' } } }),
      },
    );
  },

  // Related information pointing into a rewritten file.
  async related() {
    return run(
      async (snapshot, project) => {
        const related = (await project.program.getSemanticDiagnostics())[0].relatedInformation[0];
        return [base(related.fileName), related.pos, related.end, related.sourceLines];
      },
      {
        text: "'use tsover'; export const x = Math.PI + 2; export interface I { prop: number }",
        more: {
          [other]: "import type { I } from './a'; const i: I = { prop: 's' };",
        },
      },
    );
  },

  // Declaration maps point into the user's text.
  async 'declaration-map'() {
    return run(
      async (snapshot, project) => {
        const result = await project.program.emitToString();
        const [, text] = [...result.outputFiles].find(([n]) => n.endsWith('.d.ts.map'));
        const map = new SourceMap(JSON.parse(typeof text === 'string' ? text : text.text));
        return [1, 14, 21, 40].map((column) => {
          const entry = map.findEntry(1, column);
          return [entry.originalLine, entry.originalColumn];
        });
      },
      {
        text: "'use tsover'; export const x = Math.PI + 2; export const after = 42;",
        options: { declaration: true, declarationMap: true },
      },
    );
  },

  // A string that looks like a node handle is a string.
  async literal() {
    return run(async (snapshot, { program, checker }) => {
      const value = `1.#${(await program.getSourceFile(file)).nodeId}`;
      const type = await checker.getStringLiteralType(value);
      return [type.value === value, (await checker.typeToString(type)) === `"${value}"`];
    });
  },

  // Names of the rewrite's helpers stay out of lists of names, in projects
  // with operators and without.
  ...Object.fromEntries(
    [
      ['plain', 'export const x = {} + {};\n'],
      ['paired', SRC],
    ].map(([kind, text]) => [
      `helpers-${kind}`,
      async () => {
        const source = `${text}export const probe = 1;\n__ts`;
        return run(
          async (snapshot, project) => {
            const position = source.length;
            const completions = await project.languageService.getCompletionsAtPosition(
              file,
              position,
            );
            const sourceFile = await project.program.getSourceFile(file);
            const inside = sourceFile.text.indexOf('return');
            const scope = await project.checker.getSymbolsInScope(
              { document: file, position: inside >= 0 ? inside : position },
              SymbolFlags.Value,
            );
            return {
              codes: (await project.program.getSemanticDiagnostics()).map((d) => d.code),
              completions: completions.entries.length > 0,
              probe: completions.entries.some((e) => e.name === 'probe'),
              helperCompletions: completions.entries.map((e) => e.name).filter(isHelper),
              scope: scope.some((s) => s.name === 'probe'),
              helperScope: scope.map((s) => s.name).filter(isHelper),
            };
          },
          { text: source },
        );
      },
    ]),
  ),

  // Byte order marks, characters outside the BMP and CRLF before operators.
  async positions() {
    const text = `﻿// π ≈ 3.14 🙂\r\n${SRC}`;
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const at = (needle) => sourceFile.text.indexOf(needle);
        const singles = [];
        // Single characters: `a` and `V` around the operators.
        for (const needle of ['a + a', 'V) {', 'sum + 1']) {
          const position = at(needle);
          singles.push([
            position,
            (await checker.getSymbolAtPosition(file, position))?.name,
            await typeText(checker, await checker.getTypeAtPosition(file, position)),
          ]);
        }
        return {
          text: sourceFile.text.length,
          statements: sourceFile.statements.map((s) => [s.pos, s.end]),
          singles,
          slices: nodes(sourceFile, BINARY).map((n) => sourceFile.text.slice(n.pos, n.end)),
          diagnostics: (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos, d.end]),
        };
      },
      { text: text.replace('return sum;', 'return sum + 1;') },
    );
  },

  // JSON-RPC traffic the client libraries never send, against the async
  // protocol: ids in tsover's own namespace, page limits, closing stdin.
  async transport() {
    fs.writeFileSync(config, JSON.stringify({ files: ['a.ts', 'b.ts'] }));
    fs.writeFileSync(file, SRC);
    // Diagnostics of a file without operators read the same from both servers.
    fs.writeFileSync(other, 'export const s: string = 1;\n');
    const server = rpc();
    const result = {};
    result.initialize = await server.ask(0, 'initialize');
    // Ids that look like tsover's own still get their answers.
    result.ids = await server.many([
      [`tsover:client`, 'getDefaultFormatCodeSettings'],
      [`tsover:999`, 'notAMethod'],
      [`tsover:page:1`, 'getDefaultFormatCodeSettings'],
      [42, 'notAMethod'],
    ]);
    const opened = await server.send(1, 'createSnapshot', {
      openProjects: [config],
      fileSystem: {
        kind: 'layer',
        files: { [file]: `//${'x'.repeat(20000)}\n${SRC}` },
      },
    });
    const { snapshot, projects } = opened.result;
    const params = { snapshot, project: projects[0].handle, file };
    // Paging: the first request is a cold getSourceFile of a rewritten file.
    const requests = [
      { method: 'getSourceFile', params },
      ...Array.from({ length: 4 }, () => ({
        method: 'getSemanticDiagnostics',
        params: { ...params, file: other },
      })),
    ];
    // The limit is per request: continuations may ask for their own or none.
    result.pages = {};
    for (const limits of [[100], [100, 100, 100, 100, 100]]) {
      const pages = [];
      let reply = await server.send(2, 'batchRequests', {
        requests,
        maxResponseBytesPerPage: limits[0],
      });
      while (reply.result) {
        pages.push(reply.result.responses.map((r) => r.method));
        const token = reply.result.continuationToken;
        if (!token) break;
        const limit = limits[pages.length];
        reply = await server.send(3, 'batchRequests', {
          continuationToken: token,
          ...(limit && { maxResponseBytesPerPage: limit }),
        });
      }
      result.pages[limits.length] = { pages, error: reply.error?.message };
    }
    await server.close();
    // Requests still being answered when the client closes stdin.
    result.closing = {};
    for (const method of ['initialize', 'getDefaultFormatCodeSettings', 'createSnapshot']) {
      const request =
        method === 'createSnapshot'
          ? {
              openProjects: [config],
              fileSystem: { kind: 'layer', files: { [file]: EDIT } },
            }
          : {};
      const last = rpc();
      last.end(frame({ jsonrpc: '2.0', id: 7, method, params: request }));
      const replies = await last.closed;
      result.closing[method] = replies.map((m) => [m.id, m.error ? 'error' : 'result']);
    }
    return result;
  },

  // isolatedDeclarations skips the declarations of a file with operators
  // (TS9010) but still emits its JavaScript: the user's, not the rewrite.
  async 'partial-emit'() {
    const writes = {};
    const javascript = (files) =>
      Object.entries(files)
        .filter(([name]) => /\.js(\.map)?$/.test(name))
        .map(([name, text]) => [base(name), text.includes('__tsover')])
        .sort();
    return run(
      async (snapshot, { program }) => {
        const text = await program.emitToString();
        const emitted = await program.emit();
        const outputs = Object.fromEntries([...text.outputFiles].map(([n, f]) => [n, f.text]));
        return {
          emitSkipped: [text.emitSkipped, emitted.emitSkipped],
          codes: text.diagnostics.map((d) => d.code),
          text: javascript(outputs),
          written: javascript(writes),
        };
      },
      {
        text: PLAIN,
        options: {
          declaration: true,
          isolatedDeclarations: true,
          sourceMap: true,
          inlineSources: true,
        },
        api: {
          fs: callbacks({
            writeFile: (name, text) => void (writes[name] = text),
          }),
        },
      },
    );
  },

  // One file in two projects that parse it differently (module options).
  async 'parse-options'() {
    return run(
      async (snapshot, project, api, files) => {
        const options = { module: 'nodenext', moduleResolution: 'nodenext' };
        const both = await api.createSnapshot({
          openProjects: [config, second],
          ...layer({
            ...files,
            [second]: JSON.stringify({
              extends: './tsconfig.json',
              compilerOptions: options,
            }),
          }),
        });
        const seen = [];
        for (const { program, checker } of both.getProjects()) {
          const sourceFile = await program.getSourceFile(file);
          const symbol = await checker.getSymbolAtPosition(file, PLAIN.indexOf('after'));
          const declaration = await attempt(
            async () => (await symbol.declarations[0].resolve({ program })).pos,
          );
          seen.push({
            node: sourceFile.nodeId,
            type: await attempt(async () =>
              typeText(checker, await checker.getTypeAtLocation(nodes(sourceFile, BINARY)[0])),
            ),
            declaration,
          });
        }
        return {
          types: seen.map((s) => s.type),
          declarations: seen.map((s) => s.declaration),
          distinct: seen[0].node !== seen[1].node,
        };
      },
      { text: PLAIN },
    );
  },

  // Document identifiers given as file URIs, in the spellings the server accepts.
  async uris() {
    return run(
      async (snapshot, { program, checker }) => {
        const href = pathToFileURL(file).href;
        const seen = [];
        for (const [label, uri] of [
          ['plain', href],
          ['query', `${href}?v=1`],
          ['fragment', `${href}#ref`],
          ['scheme', href.replace('file:', 'FILE:')],
          ['localhost', href.replace('file:///', 'file://localhost/')],
        ]) {
          const id = { uri };
          seen.push([
            label,
            await attempt(async () => (await program.getSourceFile(id))?.text === PLAIN),
            await attempt(
              async () =>
                (await checker.getSymbolAtPosition(id, PLAIN.indexOf('after')))?.name ?? null,
            ),
          ]);
        }
        return seen;
      },
      { text: PLAIN },
    );
  },

  // The client goes away while the server waits for its answer to a callback.
  async 'eof-callback'() {
    fs.writeFileSync(config, JSON.stringify({ files: ['a.ts'] }));
    fs.writeFileSync(file, SRC);
    const server = rpc(['--callbacks', 'readFile']);
    server.write(1, 'createSnapshot', { openProjects: [config] });
    const [callback] = await server.take(1);
    server.end();
    const exit = await Promise.race([
      server.closed.then(() => server.exitCode()),
      new Promise((resolve) => setTimeout(() => resolve('still open'), 15000).unref()),
    ]);
    if (exit === 'still open') server.kill();
    return { callback: callback?.method, exit };
  },

  // A write that fails is reported (TS5033), and the other outputs are still written.
  async 'write-errors'() {
    const written = [];
    return run(
      async (snapshot, { program }) => {
        const result = await attempt(() => program.emit());
        return { result: scrub(result), written };
      },
      {
        options: { declaration: true, sourceMap: true },
        api: {
          fs: callbacks({
            writeFile: (name) => {
              written.push(base(name));
              if (name.endsWith('.js')) throw new Error('test failure');
            },
          }),
        },
      },
    );
  },

  async 'write-errors-disk'() {
    fs.writeFileSync(path.join(cwd, 'blocked'), 'a file, not a directory');
    return run(
      async (snapshot, { program }) => {
        const result = await attempt(() => program.emit());
        return {
          emitSkipped: result.emitSkipped,
          codes: (result.diagnostics ?? []).map((d) => d.code),
          error: result.error,
        };
      },
      { options: { outDir: 'blocked', declaration: true } },
    );
  },

  // Positions in an operator expression outside its operands: the
  // operator is a token, the space and comments around it the expression.
  async between() {
    const text = "'use tsover'; export const sum = 1 + /* c */ 2;\nexport const n = 3 ** 2 * 4;\n";
    return run(
      async (snapshot, { checker }) => {
        const positions = Array.from({ length: text.length }, (_, i) => i);
        const types = await checker.getTypeAtPosition(file, positions);
        const symbols = await checker.getSymbolAtPosition(file, positions);
        const single = [];
        for (const needle of ['+', ' /*', '**', '* 4']) {
          const position = text.indexOf(needle);
          single.push([
            await typeText(checker, await checker.getTypeAtPosition(file, position)),
            (await checker.getSymbolAtPosition(file, position))?.name ?? null,
          ]);
        }
        return scrub({
          types: await Promise.all(types.map((type) => typeText(checker, type))),
          symbols: symbols.map((symbol) => symbol?.name ?? null),
          single,
        });
      },
      { text },
    );
  },

  // Files on disk in UTF-16 (either byte order) and UTF-8 with a byte order mark.
  async encodings() {
    const little = Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(SRC, 'utf16le')]);
    const big = Buffer.concat([Buffer.from([0xfe, 0xff]), Buffer.from(SRC, 'utf16le').swap16()]);
    const bom = Buffer.from(`﻿${SRC}`);
    return run(
      async (snapshot) => {
        const seen = {};
        for (const [label, bytes] of [
          ['utf16le', little],
          ['utf16be', big],
          ['utf8bom', bom],
        ]) {
          fs.writeFileSync(file, bytes);
          const next = await snapshot.update({
            fileNotifications: { changed: [file] },
            ensurePrograms: true,
          });
          seen[label] = await sum(next.getProjects()[0]);
        }
        return seen;
      },
      { disk: true },
    );
  },

  // A list of nodes with an operator token the rewrite replaced.
  async 'token-list'() {
    return run(
      async (snapshot, { program, checker }) => {
        const node = nodes(await program.getSourceFile(file), BINARY)[0];
        const list = [node.left, node.operatorToken, node.right];
        return {
          types: await attempt(async () =>
            Promise.all(
              (await checker.getTypeAtLocation(list)).map((type) => typeText(checker, type)),
            ),
          ),
          symbols: await attempt(async () =>
            (await checker.getSymbolAtLocation(list)).map((symbol) => symbol?.name ?? null),
          ),
          token: await attempt(async () =>
            typeText(checker, await checker.getTypeAtLocation(node.operatorToken)),
          ),
        };
      },
      { text: PLAIN },
    );
  },

  // Server requests for a cold symbol lookup after an edit, in projects of
  // a few and of many rewritten files: only the files the answer names are
  // paired.
  async 'cold-lookup'() {
    const counts = {};
    for (const count of [2, 30]) {
      const more = Object.fromEntries(
        Array.from({ length: count }, (_, i) => [path.join(cwd, `m${i}.ts`), PLAIN]),
      );
      counts[count] = await run(
        async (snapshot, project, api) => {
          const next = await snapshot.update({
            ...layer({ [file]: `${PLAIN}//x\n` }),
            ensurePrograms: true,
          });
          const before = await requestCount(api);
          await next.getProjects()[0].checker.getSymbolAtPosition(file, PLAIN.indexOf('after'));
          return (await requestCount(api)) - before;
        },
        { text: PLAIN, more, api: { collectTiming: true } },
      );
    }
    return counts;
  },

  // Names that start like a helper's are the user's.
  async 'helpers-user'() {
    const text = 'export const __tsoverUser = 42;\n__ts';
    return run(
      async (snapshot, project) => {
        const completions = await project.languageService.getCompletionsAtPosition(
          file,
          text.length,
        );
        const scope = await project.checker.getSymbolsInScope(
          { document: file, position: text.length },
          SymbolFlags.Value,
        );
        return {
          completions: completions.entries.map((e) => e.name).filter(isHelper),
          scope: scope.map((s) => s.name).filter(isHelper),
        };
      },
      { text },
    );
  },

  // Global names asked for directly: the helpers are not there.
  async 'helpers-global'() {
    const text = 'export const g = globalThis.Array;\n';
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const all = nodes(sourceFile);
        const textOf = (node) => sourceFile.text.slice(node.pos, node.end).trim();
        const access = all.find((node) => textOf(node) === 'globalThis.Array');
        const global = all.find((node) => textOf(node) === 'globalThis');
        const type = await checker.getTypeAtLocation(global);
        const symbol = await checker.resolveName('globalThis', SymbolFlags.Value);
        const asked = [];
        for (const name of ['__tsover_add', '__tsover', '__tsover__enabled', 'Array']) {
          asked.push([
            name,
            (await checker.resolveName(name, 0xffffffff))?.name ?? null,
            await checker.isValidPropertyAccess(access, name),
            (await checker.getTypeOfPropertyOfType(type, name)) ? 'type' : null,
            (await checker.getPropertyOfType(type, name))?.name ?? null,
          ]);
        }
        return {
          names: asked,
          exports: (await checker.getExportsOfModule(symbol)).map((s) => s.name).filter(isHelper),
          properties: (await checker.getPropertiesOfType(type)).map((s) => s.name).filter(isHelper),
        };
      },
      { text },
    );
  },

  // Every answer to a walk over programs that never name a helper, in
  // which `__tsover` appears.
  async 'helpers-walk'() {
    const programs = [
      "export function add<T>(a: T, b: T) { 'use tsover'; const s = a + b; return s; }\n" +
        'export const n = add(1, 2); let x = 1; x += 2; export const m = 2 ** 3 % 4;\n',
      `${V}export function g<T extends V>(a: T, b: V) { 'use tsover'; let c = a + b; c += a; return [c, b + 1]; }\n`,
    ];
    const leaks = [];
    for (const text of programs) {
      await run(
        async (snapshot, { checker, program, languageService }, api) => {
          watch(api, (method, result) => {
            const json = method === 'getSourceFile' ? undefined : JSON.stringify(result);
            if (json?.includes('__tsover')) leaks.push([method, json.slice(0, 200)]);
          });
          const sourceFile = await program.getSourceFile(file);
          for (const node of nodes(sourceFile)) {
            const type = await attempt(() => checker.getTypeAtLocation(node));
            if (type && !type.error) {
              await attempt(() => checker.typeToString(type));
              for (const signature of (await attempt(() => checker.getSignaturesOfType(type, 0))) ??
                [])
                await attempt(() => checker.signatureToString(signature));
            }
            const symbol = await attempt(() => checker.getSymbolAtLocation(node));
            if (symbol && !symbol.error) {
              await attempt(() => checker.symbolToString(symbol));
              const own = await attempt(() => checker.getTypeOfSymbol(symbol));
              if (own && !own.error) await attempt(() => checker.typeToString(own));
            }
            const contextual = await attempt(() => checker.getContextualType(node));
            if (contextual && !contextual.error)
              await attempt(() => checker.typeToString(contextual));
          }
          const positions = Array.from({ length: text.length }, (_, i) => i);
          for (const type of await checker.getTypeAtPosition(file, positions))
            if (type) await checker.typeToString(type);
          await checker.getSymbolAtPosition(file, positions);
          for (const position of [0, text.indexOf('return'), text.length]) {
            await checker.getSymbolsInScope({ document: file, position }, 0xffffffff);
            await languageService.getCompletionsAtPosition(file, position);
          }
          const global = await checker.resolveName('globalThis', SymbolFlags.Value);
          await checker.getExportsOfModule(global);
          await program.getSemanticDiagnostics();
          await program.getSuggestionDiagnostics();
          await program.emitToString();
        },
        { text, options: { declaration: true } },
      );
    }
    return leaks;
  },

  // Files whose names differ only in case where the stock server's case
  // folding keeps them apart: `İ` and `i̇`.
  async 'case-folding'() {
    const dotted = path.join(cwd, 'İ.ts');
    const combining = path.join(cwd, 'i̇.ts');
    return run(
      async (snapshot) => {
        const next = await snapshot.update({
          ...layer({ [combining]: `${PLAIN} ` }),
          ensurePrograms: true,
        });
        return (await next.getProjects()[0].program.getSourceFile(dotted))?.text === PLAIN;
      },
      { text: PLAIN, more: { [dotted]: PLAIN } },
    );
  },

  // The libraries as the client sees them: where the stock server keeps them.
  async 'lib-paths'() {
    return run(async (snapshot, project) => {
      const { program, checker } = project;
      const libs = (await program.getSourceFileNames()).filter((name) =>
        /lib\.[^/\\]*\.d\.ts$/.test(name),
      );
      const es5 = libs.find((name) => name.endsWith('lib.es5.d.ts'));
      const array = await checker.resolveName('Array', SymbolFlags.Value);
      const declaration = await array.declarations[0].resolve(project);
      return {
        libs,
        found: Boolean(await program.getSourceFile(es5)),
        declaration: [declaration.kind, declaration.pos],
      };
    });
  },

  // The stock lib.es5.d.ts as the client sees it: its name, text and tree,
  // nothing past its end, and its path only where the protocol carries
  // paths.
  async 'stock-lib'() {
    const es5 = await run(async (snapshot, project) =>
      (await project.program.getSourceFileNames()).find((n) => n.endsWith('lib.es5.d.ts')),
    );
    const onDisk = fs.readFileSync(es5, 'utf8');
    const text = `'use tsover'; const x = 1; const z = x + null;\nexport const where = ${JSON.stringify(es5)};\n`;
    const read = [];
    const fs_ = callbacks({
      readFile: (name) => (read.push(name), serverFS.useOS),
    });
    const seen = await run(
      async (snapshot, project) => {
        const { program, checker } = project;
        const tree = await program.getSourceFile(es5);
        const eof = tree.endOfFileToken;
        const end = tree.text.length;
        const past = [];
        for (const position of [end - 1, end, end + 3]) {
          past.push([
            await typeText(checker, await checker.getTypeAtPosition(es5, position)),
            (await checker.getSymbolAtPosition(es5, position))?.name ?? null,
          ]);
        }
        const user = await program.getSourceFile(file);
        const binary = nodes(user, BINARY)[0];
        const found = await project.languageService.getReferencedSymbolsForNode(
          binary.right,
          binary.right.end - 1,
        );
        // In the library: inside its stock text, past it; elsewhere.
        const references = [0, 0, 0];
        for (const handle of found.flatMap((symbol) => symbol.references)) {
          const node = await handle.resolve(project);
          const inLib = same(node.getSourceFile().fileName, es5);
          references[inLib ? (node.end <= end ? 0 : 1) : 2] += 1;
        }
        const array = await checker.resolveName('Array', SymbolFlags.Value);
        const declarations = [];
        for (const handle of array.declarations) {
          const node = await handle.resolve(project);
          declarations.push([same(node.getSourceFile().fileName, es5), node.kind, node.pos]);
        }
        const uri = pathToFileURL(es5).href;
        const byUri = [];
        for (const id of [{ uri }, { uri: uri.replace('/lib.es5', '/%6cib.es5') }]) {
          byUri.push([
            Boolean(await program.getSourceFile(id)),
            (await program.getSourceFileMetadata(id))?.isDefaultLibrary,
          ]);
        }
        const emitted = [...(await program.emitToString()).outputFiles.values()][0].text;
        return {
          tree: [
            same(tree.fileName, es5),
            tree.text === onDisk,
            nodes(tree).length,
            [eof.pos, eof.end],
            tree.statements.length,
          ],
          past,
          references,
          declarations,
          byUri,
          literal: [user.text === text, emitted.includes(es5)],
          read: read.filter((name) => name.endsWith('lib.es5.d.ts')).map((name) => same(name, es5)),
        };
      },
      { text, api: { fs: fs_ } },
    );
    // The library listed as a root, without the default ones.
    seen.root = await run(
      async (snapshot, project) => {
        const tree = await project.program.getSourceFile(es5);
        return tree ? [same(tree.fileName, es5), tree.text === onDisk] : null;
      },
      { text: PLAIN, options: { noLib: true }, more: { [es5]: onDisk } },
    );
    return seen;
  },

  // The stock lib.es5.d.ts listed as a root: next to the default libraries,
  // where it is one file and a valid project emits, and alone, where it is
  // the only library and its operators are still overloaded.
  async 'lib-root'() {
    const es5 = await stockEs5();
    const seen = {};
    for (const [label, options, roots] of [
      ['beside', { noEmitOnError: true }, ['a.ts', es5]],
      ['alone', { noLib: true }, ['a.ts', es5]],
    ]) {
      seen[label] = await run(
        async (snapshot, { program, checker }) => {
          const user = await program.getSourceFile(file);
          const emitted = await program.emitToString();
          return [
            (await program.getSourceFileNames()).filter((name) => same(name, es5)).length,
            emitted.emitSkipped,
            emitted.outputFiles.size,
            emitted.diagnostics.map((d) => d.code),
            (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos]),
            await typeText(checker, await checker.getTypeAtLocation(nodes(user, BINARY).at(-1))),
          ];
        },
        { text: ROOTED, extra: rootsLayer(roots, options, ROOTED) },
      );
    }
    return seen;
  },

  // The stock lib.es5.d.ts as a file of a full file system the client
  // supplies, with no library directory behind it.
  async 'client-lib'() {
    const es5 = await stockEs5();
    return run(
      async (snapshot, { program, checker }) => {
        const user = await program.getSourceFile(file);
        return [
          (await program.getSourceFileNames()).filter((name) => same(name, es5)).length,
          await typeText(checker, await checker.getTypeAtLocation(nodes(user, BINARY).at(-1))),
          (await program.getGlobalDiagnostics()).map((d) => d.code),
          (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos]),
        ];
      },
      {
        text: ROOTED,
        extra: {
          fileSystem: {
            kind: 'full',
            files: {
              [config]: JSON.stringify({
                compilerOptions: {
                  lib: ['es5'],
                  types: [],
                  strict: true,
                  skipLibCheck: true,
                },
                files: ['a.ts'],
              }),
              [file]: ROOTED,
              [es5]: fs.readFileSync(es5, 'utf8'),
            },
          },
        },
      },
    );
  },

  // lib.es5.d.ts as the client's `readFile` callback answers it, in other
  // text than on disk: its tree is that text.
  async 'lib-callback'() {
    const es5 = await stockEs5();
    const onDisk = fs.readFileSync(es5, 'utf8');
    const seen = {};
    for (const [label, text] of [
      ['crlf', onDisk.replace(/\n/g, '\r\n')],
      ['appended', `${onDisk}\ninterface FromTheHost { a: number }\n`],
      ['shorter', onDisk.replace(/\/\*[^]*?\*\//g, '')],
    ]) {
      const readFile = (name) => (same(name, es5) ? text : serverFS.useOS);
      seen[label] = await run(
        async (snapshot, { program }) => {
          const tree = await program.getSourceFile(es5);
          return [
            tree.text === text,
            tree.end,
            tree.statements.length,
            tree.statements.at(-1)?.name?.text,
            (await program.getSemanticDiagnostics()).map((d) => d.code),
          ];
        },
        { text: ROOTED, api: { fs: callbacks({ readFile }) } },
      );
    }
    return seen;
  },

  // A name only a newer library declares, in a program whose library is
  // ES5: unknown, with or without an operator scope in the file. (In a
  // rewritten file its type is `any` rather than the unresolved type the
  // stock checker prints as `/*unresolved*/ any`: both have the flags of
  // `any`.)
  async 'es5-names'() {
    const seen = [];
    for (const scope of ['', "'use tsover'; export const s = Math.PI + 2;\n"]) {
      const text = `${scope}export type T = SymbolConstructor;\nexport const after = 42;\n`;
      seen.push(
        await run(
          async (snapshot, { program, checker }) => [
            (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos]),
            (await checker.getTypeAtPosition(file, text.indexOf('SymbolConstructor'))).flags,
            (await checker.getSymbolsInScope({ document: file, position: text.length }, 0xffffffff))
              .map((symbol) => symbol.name)
              .filter((name) => name === 'SymbolConstructor'),
          ],
          { text, options: { lib: ['es5'] } },
        ),
      );
    }
    return seen;
  },

  // Frames, ids and keys the client libraries never send, on the async protocol.
  async frames() {
    fs.writeFileSync(config, JSON.stringify({ files: ['a.ts'] }));
    fs.writeFileSync(file, SRC);
    const initialize = (id) => frame({ jsonrpc: '2.0', id, method: 'initialize', params: {} });
    const result = {};
    for (const [label, bytes] of [
      ['length', Buffer.from('Content-Length: abc\r\n\r\n{}')],
      ['truncated', initialize(1).subarray(0, -5)],
      ...[true, {}, [], 3.5, '', -1].map((id) => [`id ${JSON.stringify(id)}`, initialize(id)]),
    ]) {
      const server = rpc();
      server.end(bytes);
      const replies = await server.closed;
      result[label] = [server.exitCode(), replies.map((m) => [m.id, m.error ? 'error' : 'result'])];
    }
    // A key spelled with an escape still routes the request.
    const server = rpc();
    const opened = await server.send(1, 'createSnapshot', {
      openProjects: [config],
    });
    const { snapshot, projects } = opened.result;
    const params = { snapshot, project: projects[0].handle, file };
    const body = JSON.stringify({
      jsonrpc: '2.0',
      id: 2,
      method: 'getSourceFile',
      params,
    });
    server.raw(frame(body.replace('"method"', '"m\\u0065thod"')));
    const [tree] = await server.take(1);
    result.escaped = Buffer.from(tree?.result?.data ?? '', 'base64').includes('__tsover_add');
    await server.close();
    return result;
  },

  // Trees the client keeps using after the snapshot it got them from is
  // released: a child that left the file alone, a child whose program was
  // not rebuilt, and projects that take turns being rebuilt.
  async 'release-parent'() {
    const text = "'use tsover'; let a = 1; export const z = a + 2;\n";
    const typeOfSum = async (project) => {
      const sourceFile = await project.program.getSourceFile(file);
      return attempt(async () =>
        typeText(
          project.checker,
          await project.checker.getTypeAtLocation(nodes(sourceFile, BINARY)[0]),
        ),
      );
    };
    const seen = {};
    for (const [label, changes] of [
      ['other file', { ...layer({ [other]: 'export const y = 2;' }), ensurePrograms: true }],
      ['dirty', { ...layer({ [file]: `${text}// changed\n` }), ensurePrograms: [] }],
    ]) {
      seen[label] = await run(
        async (snapshot, project) => {
          await typeOfSum(project);
          const next = await snapshot.update(changes);
          await snapshot.dispose();
          const child = next.getProjects()[0];
          return [child.dirty, await typeOfSum(child)];
        },
        { text, more: { [other]: 'export const y = 1;' } },
      );
    }
    seen.alternating = await run(
      async (snapshot, project, api, files) => {
        const settings = { ...JSON.parse(files[config]) };
        settings.compilerOptions = {
          ...settings.compilerOptions,
          strict: false,
        };
        let current = await snapshot.update({
          ...layer({ [second]: JSON.stringify(settings) }),
          openProjects: [second],
          ensurePrograms: true,
        });
        const rows = [];
        for (let round = 0; round < 4; round++) {
          const row = [];
          for (const each of current.getProjects()) row.push([each.dirty, await typeOfSum(each)]);
          rows.push(row);
          const next = await current.update({
            ...layer({ [file]: `// ${round}\n${text}` }),
            ensurePrograms: [current.getProjects()[round % 2].id],
          });
          await current.dispose();
          current = next;
        }
        return rows;
      },
      { text },
    );
    return seen;
  },

  // Completions with symbols from a snapshot prepared for auto-imports.
  async 'prepared-completions'() {
    const text = "'use tsover'; export const a = 1; const z = a + 2;\na";
    return run(
      async (snapshot, { languageService }) => {
        const seen = [];
        for (const includeSymbol of [true, false]) {
          const completions = await attempt(() =>
            languageService.getCompletionsAtPosition(file, text.length, {
              includeSymbol,
            }),
          );
          seen.push(
            completions?.error ??
              completions?.entries
                .filter((entry) => entry.name === 'a')
                .map((entry) => [entry.name, entry.symbol?.name ?? null]),
          );
        }
        return seen;
      },
      { text, extra: { prepareAutoImports: file } },
    );
  },

  // Completions inside an operator expression, with and without symbols:
  // how many, and what the client can do with the symbol of a local (its
  // type, and its declaration in the client's tree).
  async 'symbol-completions'() {
    const text = "'use tsover'; export let x = 1; const a = ({ p: x }).p + x;\n";
    return run(
      async (snapshot, project) => {
        const { languageService, checker } = project;
        const seen = [];
        for (const includeSymbol of [false, true]) {
          const { entries } = await languageService.getCompletionsAtPosition(
            file,
            text.indexOf('p: x'),
            { includeSymbol },
          );
          const x = entries.find((entry) => entry.name === 'x');
          seen.push([
            entries.length,
            x?.kind,
            x?.symbol?.name ?? null,
            x?.symbol ? await typeText(checker, await checker.getTypeOfSymbol(x.symbol)) : null,
            x?.symbol ? (await x.symbol.declarations[0].resolve(project)).getText() : null,
          ]);
        }
        return seen;
      },
      { text, options: { lib: ['es5'] }, extra: { prepareAutoImports: file } },
    );
  },

  // What every position of operator expressions answers: operands, their
  // ends, the operator, parentheses, space and comments around them.
  async 'operator-positions'() {
    const text =
      "'use tsover';\ndeclare function f(): number;\nlet y = 2;\n" +
      'export const s = (y += 1) + f() * (y - f()) /* c */ + -y;\n' +
      'export const t = `${y + 1}` + (y);\n';
    return run(
      async (snapshot, { checker }) => {
        const positions = Array.from({ length: text.length + 1 }, (_, i) => i);
        const types = await checker.getTypeAtPosition(file, positions);
        const symbols = await checker.getSymbolAtPosition(file, positions);
        const seen = [];
        for (const position of positions) {
          seen.push([
            position,
            await typeText(checker, types[position]),
            symbols[position]?.name ?? null,
          ]);
        }
        return seen;
      },
      { text },
    );
  },

  // Calls of a function among operands, which the rewrite copies.
  async 'copied-usages'() {
    const text =
      "'use tsover';\nexport function g(n: number) { return n; }\n" +
      'let t = g(1) + g(2) * g(3);\nt += g(4) + t;\nexport const u = (t -= 1) * t;\nexport { t };\n';
    return run(
      async (snapshot, { program, languageService }) => {
        const sourceFile = await program.getSourceFile(file);
        const seen = [];
        // The function, and the variable its results go to.
        for (const declaration of [nodes(sourceFile, 263)[0], nodes(sourceFile, 261)[0]]) {
          const usages = await languageService.getSignatureUsage(declaration);
          seen.push(
            usages.map((usage) => [usage.name.index, usage.name.kind, usage.call?.index ?? null]),
          );
        }
        return seen;
      },
      { text },
    );
  },

  // The target of a compound assignment, narrowed where it is read.
  async 'compound-read'() {
    const text =
      "'use tsover';\nlet x: number | string = 1;\nif (typeof x === 'number') x += 1;\n" +
      'const o = { p: 1 as number | undefined };\nif (o.p !== undefined) o.p *= 2;\nexport { x, o };\n';
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const targets = nodes(sourceFile).filter(
          (node) =>
            (node.pos === text.indexOf(' x +=') || node.pos === text.indexOf(' o.p *=')) &&
            node.kind !== BINARY,
        );
        const seen = [];
        for (const node of [...targets, ...targets.flatMap((target) => nodes(target))]) {
          const symbol = await checker.getSymbolAtLocation(node);
          seen.push([
            node.kind,
            node.pos,
            await typeText(checker, await checker.getTypeAtLocation(node)),
            symbol
              ? await typeText(checker, await checker.getTypeOfSymbolAtLocation(symbol, node))
              : null,
            await typeText(checker, (await checker.getTypeAtPosition(file, [node.end - 1]))[0]),
          ]);
        }
        return seen;
      },
      { text },
    );
  },

  // Names looked up from an operator token: those of its expression.
  async 'operator-token-scope'() {
    const text = "'use tsover';\nexport function f(a: number) { const b = 2; return a + b; }\n";
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const token = nodes(sourceFile, BINARY)[0].operatorToken;
        const local = (list) =>
          list
            .filter((symbol) => symbol.declarations.some((d) => base(d.path ?? '') === 'a.ts'))
            .map((symbol) => symbol.name)
            .sort();
        return [
          token.kind,
          (await checker.resolveName('b', SymbolFlags.Value, token))?.name ?? null,
          local(await checker.getSymbolsInScope(token, SymbolFlags.Value)),
        ];
      },
      { text },
    );
  },

  // The user's own names that are spelled like a helper.
  async 'own-helper-names'() {
    const text =
      "'use tsover';\nimport * as rt from 'tsover-runtime';\n" +
      'export function k(__tsover_add: number) { return __tsover_add + 1; }\nexport const q = rt.';
    return run(
      async (snapshot, { checker, languageService }) => {
        const inBody = text.indexOf('return') + 'return '.length;
        const at = { document: file, position: inBody };
        const resolved = await checker.resolveName('__tsover_add', SymbolFlags.Value, at);
        // The runtime's exports of the other helpers' names are no
        // completions with tsover (see the sweep's `isShadowedImport`).
        const completed = async (position) =>
          ((await languageService.getCompletionsAtPosition(file, position))?.entries ?? [])
            .map((entry) => entry.name)
            .filter((name) => name === '__tsover_add');
        return [
          resolved?.name ?? null,
          (await checker.getSymbolsInScope(at, SymbolFlags.Value))
            .filter((symbol) => symbol.name.startsWith('__tsover'))
            .map((symbol) => symbol.name),
          await completed(inBody),
          await completed(text.length),
        ];
      },
      { text },
    );
  },

  // The signature of an operator expression, which is a call in the rewrite.
  async 'operator-signature'() {
    const text =
      "'use tsover';\nlet y = 1;\nexport const z = y + 2;\nexport const same = y === 1;\n";
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const binary = nodes(sourceFile, BINARY)[0];
        const describe = async (signature) =>
          signature && [
            await checker.signatureToString(signature),
            signature.declaration?.kind ?? null,
            signature.parameters.length,
            await typeText(checker, await checker.getReturnTypeOfSignature(signature)),
          ];
        return [
          await describe(await checker.getResolvedSignature(binary)),
          await describe(await checker.getSignatureFromDeclaration(binary)),
          await typeText(checker, await checker.getContextualTypeForArgumentAtIndex(binary, 0)),
        ];
      },
      { text },
    );
  },

  // The signature of an operator expression where the file has no binary
  // expression of the checker's unknown signature: none at all, or only the
  // assignments the rewrite makes of a plain assignment, as a statement and
  // where its value is used. The stock checker answers the unknown
  // signature for any binary expression: the operator's (described), and
  // every other one's (whether it is the unknown signature).
  async 'lone-operator-signature'() {
    const seen = [];
    for (const text of [
      "'use tsover';\nlet y = 1;\nexport const z = y + 2;\n",
      "'use tsover';\nlet x = 0;\nlet a = 1;\nx = a + 1;\n",
      "'use tsover';\nlet x = 0;\nlet a = 1;\nexport const used = (x = a - 1);\n",
    ]) {
      seen.push(
        await run(
          async (snapshot, { program, checker }) => {
            const sourceFile = await program.getSourceFile(file);
            const binary = nodes(sourceFile, BINARY).at(-1);
            const describe = async (signature) =>
              signature && [
                await checker.isUnknownSignature(signature),
                await checker.signatureToString(signature),
                signature.declaration ?? null,
                signature.parameters.length,
                await typeText(checker, await checker.getReturnTypeOfSignature(signature)),
              ];
            const unknown = [];
            for (const node of nodes(sourceFile, BINARY)) {
              unknown.push(
                await checker.isUnknownSignature(await checker.getResolvedSignature(node)),
              );
            }
            return [
              await describe(await checker.getResolvedSignature(binary)),
              await describe(await checker.getSignatureFromDeclaration(binary)),
              await typeText(checker, await checker.getContextualTypeForArgumentAtIndex(binary, 0)),
              unknown,
            ];
          },
          { text },
        ),
      );
    }
    return seen;
  },

  // A helper the user names through `globalThis`, which has none.
  async 'written-helper'() {
    const text =
      "'use tsover';\nexport const h = globalThis.__tsover_add;\nexport const s = h + 1;\n";
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const access = nodes(sourceFile, 212)[0];
        return [
          (await checker.getSymbolAtLocation(access))?.name ?? null,
          (await checker.getSymbolAtLocation(access.name))?.name ?? null,
          (await checker.getSymbolAtPosition(file, text.indexOf('__tsover_add')))?.name ?? null,
        ];
      },
      { text },
    );
  },

  // A project that does not follow references (`noResolve`), so the
  // rewritten file's reference to the helper file brings nothing in: the
  // operator, diagnostics and emit, and what the client sees of the config
  // and the project, also with an option error the program reports in the
  // config.
  async 'no-resolve'() {
    const text = "'use tsover'; export const sum = Math.PI + 1;\n";
    const ours = (name) => key(name).startsWith(key(cwd));
    const located = (found) => found.map((d) => [d.code, d.fileName && base(d.fileName), d.pos]);
    /** The type of the operator and the semantic diagnostics of a project. */
    const operator = async ({ program, checker }) => {
      const binary = nodes(await program.getSourceFile(file), BINARY)[0];
      return [
        await typeText(checker, await checker.getTypeAtLocation(binary)),
        located(await program.getSemanticDiagnostics()),
      ];
    };
    const seen = {};
    for (const [label, options] of [
      ['gated', { ...GATE, noResolve: true }],
      ['options', { noResolve: true, mapRoot: 'maps' }],
    ]) {
      seen[label] = await run(
        async (snapshot, { program, checker }, api, files) => {
          const sourceFile = await program.getSourceFile(file);
          const binary = nodes(sourceFile, BINARY)[0];
          const emitted = await program.emitToString();
          const project = await snapshot.getDefaultProjectForFile(file);
          // An edit, then a config that follows references.
          const edited = await snapshot.update({
            ...layer({ [file]: text.replace('1;', '2;') }),
            ensurePrograms: true,
          });
          const resolved = JSON.parse(files[config]);
          resolved.compilerOptions.noResolve = false;
          const resolving = await edited.update({
            ...layer({ [config]: JSON.stringify(resolved) }),
            ensurePrograms: true,
          });
          return {
            type: await typeText(checker, await checker.getTypeAtLocation(binary)),
            signature: await attempt(async () =>
              checker.signatureToString(await checker.getResolvedSignature(binary)),
            ),
            semantic: located(await program.getSemanticDiagnostics()),
            program: located(await program.getProgramDiagnostics()),
            global: located(await program.getGlobalDiagnostics()),
            config: located(await program.getConfigFileParsingDiagnostics()),
            configFiles: (await program.getConfigFileNames()).map(base),
            configText: (await program.getConfigSourceFile(config))?.text,
            roots: project?.parsedCommandLine.fileNames.map(base),
            names: (await program.getSourceFileNames()).filter(ours).map(base),
            emit: [emitted.emitSkipped, names(emitted), emitted.diagnostics.map((d) => d.code)],
            updates: [
              await operator(edited.getProjects()[0]),
              await operator(resolving.getProjects()[0]),
            ],
          };
        },
        { text, more: { [other]: 'export const b = 1 + 2;\n' }, options },
      );
    }
    return seen;
  },

  // What the client sees of tsover's own files: every file system callback
  // it is asked, and the answers to requests that name a helper file in
  // tsover's cache (TSOVER_CACHE_DIR), as for a file not in the program.
  async 'helper-path'() {
    const cache = process.env.TSOVER_CACHE_DIR;
    const asked = new Set();
    const methods = 'directoryExists fileExists getAccessibleEntries readFile realpath stat';
    const record = (method) => (name) => {
      asked.add(`${method} ${name}`);
      return serverFS.useOS;
    };
    const given = Object.fromEntries(methods.split(' ').map((method) => [method, record(method)]));
    return run(
      async (snapshot, { program, checker }) => {
        await program.getSemanticDiagnostics();
        await program.emitToString();
        const direct = [];
        // Its directories, without the locks taken while one is made.
        const dirs = fs.readdirSync(cache).filter((dir) => !dir.startsWith('.'));
        for (const dir of dirs.toSorted()) {
          const helper = path.join(cache, dir, 'tsover-helpers.d.ts');
          direct.push([
            (await program.getSourceFile(helper))?.text.length ?? null,
            await attempt(async () => !!(await program.getSourceFileMetadata(helper))),
            await attempt(
              async () => (await program.getSemanticDiagnostics([helper, file])).length,
            ),
            await attempt(async () =>
              typeText(checker, await checker.getTypeAtPosition(helper, 0)),
            ),
          ]);
        }
        return scrub(scrub({ asked: [...asked].toSorted(), direct }), cache, '<cache>');
      },
      { text: PLAIN, api: { fs: callbacks(given) } },
    );
  },

  // Synthetic programs that do not follow references: one an update of a
  // snapshot with rewrites creates, the same once its file has no scope and
  // once it has one again, and one the client creates on its own.
  async 'no-resolve-programs'() {
    const scoped = "'use tsover'; export const sum = Math.PI + 1;\n";
    const unscoped = scoped.replace("'use tsover'; ", '');
    const leak = 'export const leak = globalThis.__tsover_add;\n';
    const created = [
      { rootFiles: [other], compilerOptions: { noResolve: true, strict: true, target: 9 } },
    ];
    const describe = async (snapshot) => {
      const { program, checker } = snapshot.getProjects().find((p) => !p.configFileName);
      const binary = nodes(await program.getSourceFile(other), BINARY)[0];
      return [
        await typeText(checker, await checker.getTypeAtLocation(binary)),
        (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos]),
      ];
    };
    return run(async (snapshot, project, api) => {
      const seen = [];
      let current = await snapshot.update({
        ...layer({ [other]: scoped + leak }),
        createPrograms: created,
      });
      seen.push(await describe(current));
      for (const text of [unscoped, scoped]) {
        current = await current.update({
          ...layer({ [other]: text + leak }),
          ensurePrograms: true,
        });
        seen.push(await describe(current));
      }
      const own = await api.createSnapshot({
        ...layer({ [other]: scoped + leak }),
        createPrograms: created,
      });
      seen.push(await describe(own));
      return seen;
    });
  },

  // Globals of the user's named like a helper, in a module's global
  // augmentation and in a script: the diagnostics and emit, and whether any
  // of them names the helper file.
  async 'helper-collisions'() {
    const seen = {};
    for (const [label, text, options] of [
      [
        'module',
        `${PLAIN}declare global { var __tsover_add: number; }\nexport const leak = __tsover_add;\n`,
        {},
      ],
      [
        'script',
        "'use tsover'; var __tsover_add = 42; const sum = Math.PI + 1; const leak = __tsover_add;\n",
        { moduleDetection: 'legacy' },
      ],
    ]) {
      seen[label] = await run(
        async (snapshot, { program }) => {
          const semantic = await program.getSemanticDiagnostics();
          const emitted = await program.emitToString();
          return {
            semantic: semantic.map((d) => [d.code, d.pos, d.end, d.relatedInformation?.length]),
            emit: [emitted.emitSkipped, emitted.diagnostics.map((d) => d.code)],
            helperFile: JSON.stringify([semantic, emitted.diagnostics]).includes('tsover-helpers'),
          };
        },
        { text, options: { ...GATE, ...options } },
      );
    }
    return seen;
  },

  // Helper names written in a rewritten file and in an unscoped one beside
  // it, under ES5 libraries, where `SymbolConstructor` is one of them: the
  // diagnostics of one clean file, of the others and of the project, the
  // types at the names, and emit under noEmitOnError.
  async 'written-siblings'() {
    const clean = path.join(cwd, 'c.ts');
    const access = 'export const h = globalThis.__tsover_add;\n';
    const sibling = `export type T = SymbolConstructor;\n${access}`;
    return run(
      async (snapshot, { program, checker }) => {
        const diagnostics = async (files) =>
          (await program.getSemanticDiagnostics(files)).map((d) => [
            base(d.fileName),
            d.code,
            d.pos,
            d.end,
          ]);
        const sourceFile = await program.getSourceFile(other);
        const emitted = await program.emitToString();
        return {
          clean: await diagnostics(clean),
          listed: await diagnostics([clean]),
          sibling: await diagnostics([other, clean]),
          all: await diagnostics(),
          types: [
            await typeText(checker, await checker.getTypeAtPosition(other, 15)),
            await typeText(
              checker,
              await checker.getTypeAtLocation(nodes(sourceFile, PROPERTY_ACCESS)[0]),
            ),
          ],
          emit: [emitted.emitSkipped, names(emitted), emitted.diagnostics.map((d) => d.code)],
        };
      },
      {
        text: PLAIN + access,
        more: { [other]: sibling, [clean]: 'export const ok = 42;\n' },
        options: { ...GATE, lib: ['es5'] },
      },
    );
  },

  // Helpers the user names, which the stock checker does not know, in a
  // rewritten file: no symbol, `any`, and its diagnostics. Answers about
  // several items keep a slot for each.
  async 'written-helpers'() {
    const text =
      "'use tsover';\nexport const h = globalThis.__tsover_add;\nexport const k = __tsover_add;\n" +
      'export const n = __tsover.any;\nexport const s = Math.PI + 2;\nexport const after = 42;\n';
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const named = (name) =>
          nodes(sourceFile).filter(
            (node) => sourceFile.text.slice(node.pos, node.end).trim() === name,
          );
        const asked = [
          named('globalThis.__tsover_add')[0],
          named('__tsover_add')[0],
          named('__tsover_add')[1],
          named('__tsover.any')[0],
          named('after')[0],
        ];
        const positions = [
          text.indexOf('__tsover_add'),
          text.indexOf('__tsover_add', text.indexOf('k =')),
          text.indexOf('__tsover.any'),
          text.indexOf('after'),
        ];
        const types = async (found) => Promise.all(found.map((type) => typeText(checker, type)));
        return {
          one: [
            await typeText(checker, await checker.getTypeAtLocation(asked[0])),
            await typeText(checker, await checker.getTypeAtPosition(file, positions[0])),
          ],
          types: await types(await checker.getTypeAtLocation(asked)),
          atPositions: await types(await checker.getTypeAtPosition(file, positions)),
          symbols: symbolNames(await checker.getSymbolAtLocation(asked)),
          symbolsAt: symbolNames(await checker.getSymbolAtPosition(file, positions)),
          diagnostics: (await program.getSemanticDiagnostics(file)).map((d) => [
            d.code,
            d.pos,
            d.end,
          ]),
          all: (await program.getSemanticDiagnostics()).map((d) => [d.code, d.pos]),
        };
      },
      { text },
    );
  },

  // `globalThis.` member completions where a local is named like a helper,
  // with and without a scope in the file.
  async 'global-members'() {
    const seen = [];
    for (const scope of ['', "'use tsover'; export const s = Math.PI + 2;\n"]) {
      const text = `${scope}export const __tsover_add = 1;\nexport const g = globalThis.`;
      seen.push(
        await run(
          async (snapshot, { languageService }) => {
            const helpers = [];
            for (const includeSymbol of [false, true]) {
              const completions = await languageService.getCompletionsAtPosition(
                file,
                text.length,
                { includeSymbol },
              );
              helpers.push(completions.entries.map((e) => e.name).filter(isHelper));
            }
            return helpers;
          },
          { text, extra: { prepareAutoImports: file } },
        ),
      );
    }
    return seen;
  },

  // A build orchestrator for an app that references a library: created
  // when no project has an operator scope, refused with what to do instead
  // when the library has one.
  async 'build-orchestrator'() {
    const seen = {};
    for (const [label, library] of [
      ['plain', 'export const v = 1 + 2;\n'],
      ['scoped', "'use tsover'; export const v = Math.PI + 2;\n"],
    ]) {
      const root = path.join(cwd, label);
      for (const [name, text] of [
        ['lib/tsconfig.json', '{ "compilerOptions": { "composite": true }, "files": ["v.ts"] }'],
        ['lib/v.ts', library],
        ['app/tsconfig.json', '{ "files": ["w.ts"], "references": [{ "path": "../lib" }] }'],
        ['app/w.ts', 'export const w = 1;\n'],
      ]) {
        fs.mkdirSync(path.dirname(path.join(root, name)), { recursive: true });
        fs.writeFileSync(path.join(root, name), text);
      }
      const api = new API({ tsserverPath: exe, cwd: root });
      try {
        seen[label] = await attempt(async () => {
          const orchestrator = await api.createBuildOrchestrator([path.join(root, 'app')], {
            cwd: root,
            dry: true,
          });
          await orchestrator.dispose();
          return 'created';
        });
      } finally {
        await api.close();
      }
    }
    return seen;
  },

  // A build orchestrator for an app that references a library whose file
  // the client's `readFile` callback supplies, with another text on disk: a
  // scope only the callback has, one only the disk has, and the
  // `tsover-runtime` declarations only the callback brings in.
  async 'build-callback'() {
    const plain = 'export const v = 1 + 2;\n';
    const seen = {};
    for (const [label, onDisk, supplied] of [
      ['scoped', plain, "'use tsover'; export const v = Math.PI + 2;\n"],
      ['plain', "'use tsover'; export const v = Math.PI + 2;\n", plain],
      ['runtime', plain, `import type { Operator } from 'tsover-runtime';\n${plain}`],
    ]) {
      const root = path.join(cwd, label);
      const library = path.join(root, 'lib', 'v.ts');
      for (const [name, text] of [
        ['lib/tsconfig.json', '{ "compilerOptions": { "composite": true }, "files": ["v.ts"] }'],
        ['lib/v.ts', onDisk],
        ['app/tsconfig.json', '{ "files": ["w.ts"], "references": [{ "path": "../lib" }] }'],
        ['app/w.ts', 'export const w = 1;\n'],
      ]) {
        fs.mkdirSync(path.dirname(path.join(root, name)), { recursive: true });
        fs.writeFileSync(path.join(root, name), text);
      }
      const readFile = (name) => (same(name, library) ? supplied : serverFS.useOS);
      const api = new API({ tsserverPath: exe, cwd: root, fs: callbacks({ readFile }) });
      try {
        seen[label] = await attempt(async () => {
          const orchestrator = await api.createBuildOrchestrator([path.join(root, 'app')], {
            cwd: root,
            dry: true,
          });
          await orchestrator.dispose();
          return 'created';
        });
      } finally {
        await api.close();
      }
    }
    return seen;
  },

  // Plain assignments of operator expressions, as statements and as values:
  // the assignment, its target and its value, by node and by position, and
  // the value's contextual type.
  async 'assignment-statements'() {
    const sources = {
      numbers: "'use tsover'; let a = 1; let x = 0; x = a + 1;\n",
      used: "'use tsover'; let a = 1; let x = 0; export const value = (x = a + 1);\n",
      narrowed:
        "'use tsover'; let y = 1 as 1 | 2 | 3; if (y === 2) y = y + 1; export const after = y;\n",
      vectors: `${V}export function f(a: V) { 'use tsover'; let x = a; x = a + a; return x; }\n`,
      // What the stock checker answers for the overloaded operator.
      vectorsControl: `${V}declare function add(a: V, b: V): V;\nexport function f(a: V) { let x = a; x = add(a, a); return x; }\n`,
    };
    const seen = {};
    const describe = async ({ program, checker }, name, text) => {
      const sourceFile = await program.getSourceFile(name);
      const assignments = nodes(sourceFile, BINARY).filter(
        (node) => node.operatorToken.kind === EQUALS,
      );
      const asked = assignments.flatMap((node) => [
        node,
        node.left,
        node.operatorToken,
        node.right,
      ]);
      const statement = nodes(sourceFile, EXPRESSION_STATEMENT).at(-1);
      const types = async (found) => Promise.all(found.map((type) => typeText(checker, type)));
      const at = assignments[0];
      return [
        await types(await checker.getTypeAtLocation(asked)),
        await typeText(checker, await checker.getTypeAtLocation(statement.expression)),
        await types(
          await checker.getTypeAtPosition(name, [
            text.indexOf(' = ', at.pos) - 1,
            text.indexOf(' = ', at.pos) + 1,
          ]),
        ),
        await typeText(checker, await checker.getContextualType(at.right)),
        (await program.getSemanticDiagnostics(name)).map((d) => [d.code, d.pos]),
      ];
    };
    for (const [label, text] of Object.entries(sources)) {
      seen[label] = await run((snapshot, project) => describe(project, file, text), { text });
    }
    // The same in a checked JavaScript file.
    const script = path.join(cwd, 'b.js');
    const js = "'use tsover'; let a = 1; let x = 0; x = a + 1; export const value = (x = a + 2);\n";
    seen.js = await run((snapshot, project) => describe(project, script, js), {
      text: PLAIN,
      options: { allowJs: true, checkJs: true },
      more: { [script]: js },
    });
    return seen;
  },

  // An operator expression inside the target of a compound assignment, and
  // the target itself, by node and by position; `control` is what the stock
  // checker answers for the overloaded operator written as a call.
  async 'compound-targets'() {
    const declarations = `${V.replace('V {', 'V { index: number;')}declare const a: V;\ndeclare const list: number[];\ndeclare function add(a: V, b: V): V;\n`;
    const seen = {};
    for (const [label, body] of [
      ['operator', "export function f() { 'use tsover'; list[(a + a).index] += 1; }\n"],
      ['control', 'export function f() { list[(add(a, a)).index] += 1; }\n'],
    ]) {
      const text = declarations + body;
      seen[label] = await run(
        async (snapshot, { program, checker }) => {
          const sourceFile = await program.getSourceFile(file);
          const inList = nodes(sourceFile).filter((node) => node.end > text.indexOf('list['));
          const inner = inList.find((node) => node.kind === PARENTHESIZED).expression;
          const access = inList.find((node) => node.kind === PROPERTY_ACCESS);
          const target = inList.find((node) => node.kind === ELEMENT_ACCESS);
          const index = text.indexOf('index]');
          return [
            await Promise.all(
              (await checker.getTypeAtLocation([inner, access, target])).map((t) =>
                typeText(checker, t),
              ),
            ),
            await typeText(checker, await checker.getTypeAtPosition(file, index)),
            (await checker.getSymbolAtPosition(file, index))?.name ?? null,
            await typeText(checker, await checker.getTypeAtPosition(file, text.indexOf('list['))),
            (await program.getSemanticDiagnostics(file)).map((d) => d.code),
          ];
        },
        { text },
      );
    }
    return seen;
  },

  // Contextual types in and around operator expressions.
  async 'operand-context'() {
    const text =
      "'use tsover';\nlet y = 1;\nexport const z = y + 2 * (y || 3) - (y ? 4 : y) + (y && 5) + (y ?? 6)!;\n" +
      'export const w: number = y + 1;\nexport const v: number = (y || 7);\n' +
      // What functions among operands return.
      'export const q = ({ a: 1, m() { return 2; } }).a + (async () => y)() + ((): number => 3)();\n' +
      'export const r = (() => { return 5; })() + (function () { return 6; })() + (() => 1);\n';
    return run(
      async (snapshot, { program, checker }) => {
        const sourceFile = await program.getSourceFile(file);
        const seen = [];
        for (const node of nodes(sourceFile)) {
          seen.push([
            node.kind,
            node.pos,
            await typeText(checker, await checker.getContextualType(node)),
          ]);
        }
        return seen;
      },
      { text },
    );
  },
};

function frame(message) {
  const body = typeof message === 'string' ? message : JSON.stringify(message);
  return Buffer.from(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
}

/** A raw async server, read frame by frame. */
function rpc(args = []) {
  const child = spawn(exe, ['--api', '--async', '--cwd', cwd, ...args], {
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  child.stdin.on('error', () => {});
  let buffer = Buffer.alloc(0);
  const received = [];
  let waiting;
  child.stdout.on('data', (chunk) => {
    buffer = Buffer.concat([buffer, chunk]);
    for (;;) {
      const end = buffer.indexOf('\r\n\r\n');
      if (end < 0) break;
      const length = Number(/Content-Length: (\d+)/i.exec(buffer.subarray(0, end).toString())[1]);
      if (buffer.length < end + 4 + length) break;
      received.push(JSON.parse(buffer.subarray(end + 4, end + 4 + length).toString()));
      buffer = buffer.subarray(end + 4 + length);
    }
    waiting?.();
  });
  let exitCode;
  const closed = new Promise((resolve) =>
    child.on('close', (code) => {
      exitCode = code;
      resolve(received);
    }),
  );
  async function take(count) {
    const deadline = Date.now() + 20000;
    while (received.length < count && Date.now() < deadline) {
      await new Promise((resolve) => {
        waiting = resolve;
        setTimeout(resolve, 50);
      });
    }
    return received.splice(0, count);
  }
  const request = (id, method, params = {}) => frame({ jsonrpc: '2.0', id, method, params });
  return {
    closed,
    take,
    exitCode: () => exitCode,
    kill: () => child.kill(),
    raw: (bytes) => child.stdin.write(bytes),
    write: (id, method, params) => child.stdin.write(request(id, method, params)),
    end: (bytes) => child.stdin.end(bytes),
    async send(id, method, params) {
      child.stdin.write(request(id, method, params));
      return (await take(1))[0];
    },
    async ask(id, method, params) {
      const reply = await this.send(id, method, params);
      return [reply?.id, reply?.error ? 'error' : 'result'];
    },
    async many(list) {
      child.stdin.write(Buffer.concat(list.map(([id, method]) => request(id, method))));
      const replies = await take(list.length);
      return replies
        .map((m) => [m.id, m.error ? 'error' : 'result'])
        .toSorted((a, b) => String(a[0]).localeCompare(String(b[0])));
    },
    async close() {
      child.stdin.end();
      await closed;
    },
  };
}

const result = await cases[caseName]();
process.stdout.write(JSON.stringify(result));
