// Every query of the client about every node and every position of a user's
// file, asked of the stock server and of tsover, for the regression test that
// keeps tsover's rewrite invisible (tests/api.rs).
//
//   node sweep.mjs <sync|async> <stock executable> <tsover executable> <scratch dir>
//
// Prints, as JSON, what tsover answered differently from the stock server,
// answers that name a helper, a node or a position outside the user's text,
// and answers that give something twice. Types of overloaded operators are
// the one expected difference: where the stock server types an operator
// expression on views as `any` (an error), tsover has the operator's result,
// and what follows from it (see `knowsLess`).
// Completions that miss an import tsover's helpers shadow are counted apart
// (see `isShadowedImport`).
//
// A server that dies stops the sweep: it prints `{ "died": ... }`, which
// server and where, instead of comparing what it has.

import fs from 'node:fs';
import path from 'node:path';

const [mode, stockExe, tsoverExe, cwd] = process.argv.slice(2);
const { API, SymbolFlags } = await import(`typescript-native/${mode}`);

const VIEW =
  "import { Operator } from 'tsover-runtime';\n" +
  'export interface V { [Operator.plus](l: V, r: V): V; [Operator.star](l: V, r: number): V; }\n';

/** The programs: one file each, and whether operators in it work on views. */
const PROGRAMS = [
  {
    name: 'numbers',
    file: 'a.ts',
    views: false,
    text: [
      "'use tsover';",
      'declare function f(): number;',
      'declare function dec(n: number): (target: any, context: any) => void;',
      'let x: number | string = 1;',
      'let y = 2;',
      'const o = { p: 1, q: [1, 2] };',
      "if (typeof x === 'number') x += y;",
      'o.p -= 2;',
      'o.q[0] *= 3;',
      'const s = (y += 1) + o.p;',
      'const v = (o.p += 1) * (o.q[0] -= 1) + (y || 1) + (y && 2) + (f() ? y : 2) + (o.q[1]! - 1);',
      'const r = { a: [y + 1], b: undefined ?? -y } ;',
      'const h = (() => y)() + ({ m() { return 1; } }).m() + ((): number => 2)();',
      'const t = f() + 2 * (y - f()) / -y ** 2 % 3;',
      'const u = `a${y + 1}b${o.p * 2}c`;',
      'const n = y + null;',
      'const w = undefined ?? y - 1;',
      'const g = globalThis.Math.PI + y;',
      'function d(a = y + 1, b = a * 2) { return a + b; }',
      'function k(__tsover_add: number) { return __tsover_add + y; }',
      '@dec(y + 1) class C { @dec(2 * y) m() { return this.m.length + 1; } }',
      'export { s, v, r, h, t, u, n, w, g, d, k, C };',
      '',
    ].join('\n'),
  },
  {
    name: 'views',
    file: 'a.ts',
    views: true,
    text: [
      VIEW,
      'declare const a: V, b: V;',
      'export function f(p: V) {',
      "  'use tsover';",
      '  let c = a + b;',
      '  c += p;',
      '  const box = { v: a };',
      '  box.v = box.v + b * 2;',
      '  box.v += b;',
      '  const list = [a];',
      '  list[0] *= 3;',
      '  return [c, (c += a) + b, `${a * 2}`];',
      '}',
      '',
    ].join('\n'),
  },
  {
    name: 'jsx',
    file: 'a.tsx',
    views: false,
    text: [
      "'use tsover';",
      'declare namespace JSX {',
      '  interface IntrinsicElements { div: { n?: number; children?: unknown } }',
      '  interface Element {}',
      '}',
      'let y = 2;',
      'export const e = <div n={y + 1}>{y * 2}{`${y - 1}`}{(y -= 1) + 1}</div>;',
      '',
    ].join('\n'),
  },
  {
    name: 'targets',
    file: 'a.ts',
    views: true,
    text: [
      "import { Operator } from 'tsover-runtime';",
      'export interface V { index: number; [Operator.plus](l: V, r: V): V; }',
      'declare const a: V;',
      'declare const list: number[];',
      'declare const box: { [k: number]: number; v: V };',
      'export function f() {',
      "  'use tsover';",
      '  list[(a + a).index] += 1;',
      '  box[(a + a).index] *= (a + a).index;',
      '  box.v += a;',
      '  return [list, box];',
      '}',
      '',
    ].join('\n'),
  },
  {
    name: 'assignments',
    file: 'a.ts',
    views: false,
    text: [
      "'use tsover';",
      'let x = 0;',
      'let a = 1;',
      'const o = { p: 1 };',
      'x = a + 1;',
      'x = x * 2 + a;',
      'o.p = o.p - a;',
      'const used = (x = a - 1);',
      'for (let i = 0; i < 2; i = i + 1) x = x + i;',
      'export { x, used };',
      '',
    ].join('\n'),
  },
  {
    name: 'directives',
    file: 'a.ts',
    views: false,
    text: [
      "'use tsover';",
      'let y = 2;',
      'export const s = y +',
      '  1;',
      'export const t = y -',
      '  // @ts-expect-error',
      "  'a';",
      '// @ts-expect-error',
      'export const u: string = y *',
      '  2;',
      '',
    ].join('\n'),
  },
  {
    name: 'javascript',
    file: 'a.js',
    views: false,
    options: { allowJs: true, checkJs: true },
    text: [
      "'use tsover';",
      '/** @param {number} n */',
      'export function f(n) {',
      '  let x = n + 1;',
      '  x += 2;',
      '  const o = { p: 1 };',
      '  o.p *= x;',
      '  x = x - 1;',
      '  return x * 2;',
      '}',
      '',
    ].join('\n'),
  },
];

const base = (name) => name.split(/[\\/]/).pop();

/** Well-known symbols are named with an ID internal to the checker. */
const normal = (text) => text?.replace(/(__@\w+)@\d+/g, '$1');

/** Calls `fn`, and describes a failure as one, without its message. */
async function attempt(fn) {
  try {
    return await fn();
  } catch (error) {
    if (progress.died) throw error;
    return { failed: true };
  }
}

/** What a server answered, by query, and what was wrong with the answers. */
class Session {
  constructor(api, project, program, user) {
    this.api = api;
    this.project = project;
    this.checker = project.checker;
    this.ls = project.languageService;
    this.program = program;
    this.user = user;
    this.answers = new Map();
    // Answers that are types or signatures, and queries about one.
    this.typed = new Set();
    this.problems = [];
    this.types = new Map();
    this.symbols = new Map();
    this.signatures = new Map();
    this.pendingTypes = [];
    this.pendingSymbols = [];
    this.pendingSignatures = [];
    // Only what queries about the user's file answer is asked about in
    // turn, not everything those answers lead to.
    this.expand = true;
  }

  record(key, value) {
    this.answers.set(normal(key), normal(JSON.stringify(value)));
  }

  problem(kind, key, detail) {
    this.problems.push([kind, key, detail]);
  }

  /** A node handle: index and kind in a file, by base name. */
  handle(handle, key) {
    if (!handle) return null;
    const file = base(handle.path ?? '');
    if (file === this.user.file && handle.index >= this.user.count)
      this.problem('outside', key, handle.index);
    return [handle.index, handle.kind, file];
  }

  handles(list, key) {
    const described = (list ?? []).map((handle) => this.handle(handle, key));
    this.unique(described, key);
    return described;
  }

  unique(list, key) {
    const seen = new Set();
    for (const item of list) {
      const json = JSON.stringify(item);
      if (seen.has(json)) this.problem('twice', key, item);
      seen.add(json);
    }
  }

  /** A type: its text, and its flags. Learned types are asked about later. */
  async type(type, key) {
    this.typed.add(normal(key));
    if (!type || type.failed) return type ?? null;
    if (!this.types.has(type.id)) {
      const text = await attempt(() => this.checker.typeToString(type));
      this.types.set(type.id, [text, type.flags]);
      if (this.expand) this.pendingTypes.push([type, text]);
    }
    return this.types.get(type.id);
  }

  async symbol(symbol, key) {
    if (!symbol || symbol.failed) return symbol ?? null;
    if (!this.symbols.has(symbol.id)) {
      const declarations = symbol.declarations.map((handle) => this.handle(handle, key));
      this.symbols.set(symbol.id, [symbol.name, symbol.flags, declarations]);
      if (this.expand) this.pendingSymbols.push(symbol);
    }
    return this.symbols.get(symbol.id);
  }

  async symbolList(list, key) {
    if (!list || list.failed) return list ?? null;
    const described = [];
    for (const symbol of list) described.push(await this.symbol(symbol, key));
    this.unique(described, key);
    return described;
  }

  async signature(signature, key) {
    this.typed.add(normal(key));
    if (!signature || signature.failed) return signature ?? null;
    if (!this.signatures.has(signature.id)) {
      const text = await attempt(() => this.checker.signatureToString(signature));
      this.signatures.set(signature.id, [text, this.handle(signature.declaration, key)]);
      if (this.expand) this.pendingSignatures.push(signature);
    }
    return this.signatures.get(signature.id);
  }

  /** Names visible somewhere, without the thousands of globals. */
  scope(list) {
    if (!list || list.failed) return list ?? null;
    return list
      .filter((symbol) => symbol.declarations.some((h) => base(h.path ?? '') === this.user.file))
      .map((symbol) => symbol.name)
      .toSorted();
  }
}

async function sweepNodes(session, nodes, names) {
  const { checker, ls } = session;
  for (const node of nodes) {
    const at = `${node.kind}@${node.pos}-${node.end}`;
    const ask = async (method, fn, describe) => {
      const key = `${method} ${at}`;
      const value = await attempt(fn);
      session.record(key, value?.failed ? value : await describe(value, key));
    };
    await ask(
      'getTypeAtLocation',
      () => checker.getTypeAtLocation(node),
      (t, k) => session.type(t, k),
    );
    await ask(
      'getSymbolAtLocation',
      () => checker.getSymbolAtLocation(node),
      (s, k) => session.symbol(s, k),
    );
    await ask(
      'getSymbolOfNode',
      () => checker.getSymbolOfNode(node),
      (s, k) => session.symbol(s, k),
    );
    await ask(
      'getResolvedSymbol',
      () => checker.getResolvedSymbol(node),
      (s, k) => session.symbol(s, k),
    );
    await ask(
      'getShorthandAssignmentValueSymbol',
      () => checker.getShorthandAssignmentValueSymbol(node),
      (s, k) => session.symbol(s, k),
    );
    await ask(
      'getExportSpecifierLocalTargetSymbol',
      () => checker.getExportSpecifierLocalTargetSymbol(node),
      (s, k) => session.symbol(s, k),
    );
    await ask(
      'getPropertySymbolOfDestructuringAssignment',
      () => checker.getPropertySymbolOfDestructuringAssignment(node),
      (s, k) => session.symbol(s, k),
    );
    await ask(
      'getResolvedSignature',
      () => checker.getResolvedSignature(node),
      (s, k) => session.signature(s, k),
    );
    await ask(
      'getSignatureFromDeclaration',
      () => checker.getSignatureFromDeclaration(node),
      (s, k) => session.signature(s, k),
    );
    await ask(
      'getContextualType',
      () => checker.getContextualType(node),
      (t, k) => session.type(t, k),
    );
    await ask(
      'getContextualTypeForArgumentAtIndex',
      () => checker.getContextualTypeForArgumentAtIndex(node, 0),
      (t, k) => session.type(t, k),
    );
    await ask(
      'getTypeFromTypeNode',
      () => checker.getTypeFromTypeNode(node),
      (t, k) => session.type(t, k),
    );
    await ask(
      'getTypeOfAssignmentPattern',
      () => checker.getTypeOfAssignmentPattern(node),
      (t, k) => session.type(t, k),
    );
    await ask(
      'getConstantValue',
      () => checker.getConstantValue(node),
      (v) => v ?? null,
    );
    await ask(
      'isContextSensitive',
      () => checker.isContextSensitive(node),
      (v) => v,
    );
    await ask(
      'isImplementationOfOverload',
      () => checker.isImplementationOfOverload(node),
      (v) => v,
    );
    await ask(
      'isOptionalParameter',
      () => checker.isOptionalParameter(node),
      (v) => v,
    );
    await ask(
      'isValidPropertyAccess',
      () => checker.isValidPropertyAccess(node, 'p'),
      (v) => v,
    );
    await ask(
      'getSymbolsOfParameterPropertyDeclaration',
      () => checker.getSymbolsOfParameterPropertyDeclaration(node),
      (v) => v && [v.parameterSymbol?.name, v.propertySymbol?.name],
    );
    await ask(
      'getJsxIntrinsicTagNamesAt',
      () => checker.getJsxIntrinsicTagNamesAt(node),
      (l, k) => session.symbolList(l, k),
    );
    await ask(
      'getSymbolsInScope',
      () => checker.getSymbolsInScope(node, SymbolFlags.Value | SymbolFlags.Type),
      (l) => session.scope(l),
    );
    for (const name of names) {
      await ask(
        `resolveName ${name}`,
        () => checker.resolveName(name, SymbolFlags.Value, node),
        (s, k) => session.symbol(s, k),
      );
    }
    await ask(
      'getReferencedSymbolsForNode',
      () => ls.getReferencedSymbolsForNode(node, node.end - 1),
      async (entries, k) => {
        const out = [];
        for (const entry of entries ?? []) {
          out.push([session.handle(entry.definition, k), session.handles(entry.references, k)]);
        }
        return out;
      },
    );
    await ask(
      'getSignatureUsage',
      () => ls.getSignatureUsage(node),
      (usages, k) => {
        const out = (usages ?? []).map((usage) => [
          session.handle(usage.name, k),
          session.handle(usage.call, k),
        ]);
        session.unique(out, k);
        return out;
      },
    );
    // The narrowed type of what the node names, there.
    const symbol = await attempt(() => checker.getSymbolAtLocation(node));
    if (symbol && !symbol.failed) {
      await ask(
        'getTypeOfSymbolAtLocation',
        () => checker.getTypeOfSymbolAtLocation(symbol, node),
        (t, k) => session.type(t, k),
      );
      await ask(
        'symbolToString at',
        () => checker.symbolToString(symbol, node),
        (v) => v,
      );
    }
    const type = await attempt(() => checker.getTypeAtLocation(node));
    if (type && !type.failed) {
      await ask(
        'typeToString at',
        () => checker.typeToString(type, node),
        (v, k) => (session.typed.add(normal(k)), v),
      );
    }
  }
}

/** Whether a completion entry imports from a module. */
const isImported = (entry) =>
  Boolean(entry.source || entry.data || entry.labelDetails?.description);
const entryNames = (list) => list.map((entry) => entry.name).toSorted();

async function sweepPositions(session) {
  const { checker, ls, user } = session;
  const positions = Array.from({ length: user.text.length + 1 }, (_, i) => i);
  const types = await checker.getTypeAtPosition(user.name, positions);
  const symbols = await checker.getSymbolAtPosition(user.name, positions);
  for (const position of positions) {
    session.record(
      `getTypeAtPosition ${position}`,
      await session.type(types[position], `getTypeAtPosition ${position}`),
    );
    session.record(
      `getSymbolAtPosition ${position}`,
      await session.symbol(symbols[position], `getSymbolAtPosition ${position}`),
    );
    const document = { document: user.name, position };
    session.record(
      `getSymbolsInScope ${position}`,
      session.scope(await attempt(() => checker.getSymbolsInScope(document, SymbolFlags.Value))),
    );
    const completions = await attempt(() => ls.getCompletionsAtPosition(user.name, position));
    // Names in scope, and imports from modules, apart (see `isShadowedImport`).
    const entries = completions?.entries ?? [];
    session.record(
      `getCompletionsAtPosition ${position}`,
      completions?.failed
        ? completions
        : [
            entryNames(entries.filter((entry) => !isImported(entry))),
            entryNames(entries.filter(isImported)),
          ],
    );
  }
}

/** Asks about every type, symbol and signature the other queries found. */
async function sweepFound(session) {
  const { checker } = session;
  const ask = async (key, fn, describe) => {
    const value = await attempt(fn);
    session.record(key, value?.failed ? value : await describe(value, key));
  };
  const type = (t, k) => session.type(t, k);
  const symbol = (s, k) => session.symbol(s, k);
  const symbols = (l, k) => session.symbolList(l, k);
  session.expand = false;
  {
    const types = session.pendingTypes.splice(0);
    for (const [t, text] of types) {
      // Types are keyed by their text: one server's IDs are not the other's.
      const at = `type ${JSON.stringify(text)}`;
      await ask(`getPropertiesOfType ${at}`, () => checker.getPropertiesOfType(t), symbols);
      for (const kind of [0, 1]) {
        await ask(
          `getSignaturesOfType ${kind} ${at}`,
          () => checker.getSignaturesOfType(t, kind),
          async (list, k) => {
            const out = [];
            for (const s of list ?? []) out.push(await session.signature(s, k));
            return out;
          },
        );
      }
      await ask(`getApparentType ${at}`, () => checker.getApparentType(t), type);
      await ask(`getBaseTypeOfLiteralType ${at}`, () => checker.getBaseTypeOfLiteralType(t), type);
      await ask(`getWidenedType ${at}`, () => checker.getWidenedType(t), type);
      await ask(`getNonNullableType ${at}`, () => checker.getNonNullableType(t), type);
      await ask(`getAwaitedType ${at}`, () => checker.getAwaitedType(t), type);
      await ask(`getReducedType ${at}`, () => checker.getReducedType(t), type);
      await ask(`getBaseConstraintOfType ${at}`, () => checker.getBaseConstraintOfType(t), type);
      await ask(
        `getIndexInfosOfType ${at}`,
        () => checker.getIndexInfosOfType(t),
        (l) => (l ?? []).length,
      );
      await ask(
        `isArrayType ${at}`,
        () => checker.isArrayType(t),
        (v) => v,
      );
      await ask(
        `isArrayLikeType ${at}`,
        () => checker.isArrayLikeType(t),
        (v) => v,
      );
      await ask(`getSymbolOfType ${at}`, async () => t.getSymbol?.(), symbol);
    }
    const found = session.pendingSymbols.splice(0);
    for (const s of found) {
      const at = `symbol ${JSON.stringify(session.symbols.get(s.id))}`;
      await ask(`getTypeOfSymbol ${at}`, () => checker.getTypeOfSymbol(s), type);
      await ask(`getDeclaredTypeOfSymbol ${at}`, () => checker.getDeclaredTypeOfSymbol(s), type);
      await ask(
        `getNonMissingTypeOfSymbol ${at}`,
        () => checker.getNonMissingTypeOfSymbol(s),
        type,
      );
      await ask(`getParentOfSymbol ${at}`, () => checker.getParentOfSymbol(s), symbol);
      await ask(`getMergedSymbol ${at}`, () => checker.getMergedSymbol(s), symbol);
      await ask(`getExportSymbolOfSymbol ${at}`, () => checker.getExportSymbolOfSymbol(s), symbol);
      await ask(`getRootSymbols ${at}`, () => checker.getRootSymbols(s), symbols);
      await ask(
        `getSymbolFlags ${at}`,
        () => checker.getSymbolFlags(s),
        (v) => v,
      );
      await ask(
        `getFullyQualifiedName ${at}`,
        () => checker.getFullyQualifiedName(s),
        (v) => v,
      );
      await ask(
        `symbolToString ${at}`,
        () => checker.symbolToString(s),
        (v) => v,
      );
      await ask(
        `isReadonlySymbol ${at}`,
        () => checker.isReadonlySymbol(s),
        (v) => v,
      );
      await ask(
        `getDocumentationCommentOfSymbol ${at}`,
        () => checker.getDocumentationCommentOfSymbol(s),
        (v) => v,
      );
      await ask(
        `getReferencesToSymbolInFile ${at}`,
        () => checker.getReferencesToSymbolInFile(session.user.name, s),
        (l, k) => session.handles(l, k),
      );
    }
    const signatures = session.pendingSignatures.splice(0);
    for (const s of signatures) {
      const at = `signature ${JSON.stringify(session.signatures.get(s.id))}`;
      await ask(`getReturnTypeOfSignature ${at}`, () => checker.getReturnTypeOfSignature(s), type);
      await ask(`getRestTypeOfSignature ${at}`, () => checker.getRestTypeOfSignature(s), type);
      await ask(`getParameters ${at}`, () => s.getParameters(), symbols);
      await ask(
        `isUnknownSignature ${at}`,
        () => checker.isUnknownSignature(s),
        (v) => v,
      );
    }
  }
}

/**
 * Where the sweep is, for the message when a server stops answering: a
 * request that is never answered leaves the process to end on its own.
 * `died` is set when the server's process is gone.
 */
const progress = {
  server: '',
  program: '',
  sent: 0,
  last: [],
  done: false,
  died: null,
};
const which = (exe) => (exe === stockExe ? 'the stock server' : 'tsover');
process.on('exit', (code) => {
  if (progress.done) return;
  console.error(
    `sweep stopped (exit ${code}) with ${which(progress.server)} on program ` +
      `'${progress.program}' after ${progress.sent} requests; the last ones:\n  ` +
      progress.last.join('\n  '),
  );
});

/** Records that the server is gone, once, and returns the error to throw. */
function died(detail) {
  progress.died ??= {
    server: which(progress.server),
    program: progress.program,
    after: progress.sent,
    detail: String(detail),
    last: [...progress.last],
  };
  return new Error(`${progress.died.server} died: ${progress.died.detail}`);
}

/** Whether a sync request failed because the server's process is gone. */
const isLostChannel = (error) =>
  /Unexpected EOF|EPIPE|ECONNRESET|pipe (is being|has been) (closed|ended)|SyncRpcChannel is closed/i.test(
    String(error?.message),
  );

/**
 * Watches the requests of `api`: for answers that name a helper the user did
 * not write (`leaks`), and for the server's process ending, which fails the
 * request in flight and every later one at once (an async request to a
 * dead server is never answered).
 */
function watch(api, leaks, text) {
  const written = new Set(text.match(/__tsover[\w$]*/g) ?? []);
  const client = api.client;
  const request = client.apiRequest.bind(client);
  const see = (method, result) => {
    if (method === 'getSourceFile' || method === 'getCachedSourceFile') return;
    const json = JSON.stringify(result) ?? '';
    for (const name of new Set(json.match(/__tsover[\w$]*/g) ?? [])) {
      if (!written.has(name)) leaks.push([method, name]);
    }
  };
  let watched = null;
  // What fails each request in flight. A race of every answer with one
  // promise of the death would keep every answer for as long as the server
  // lives.
  const inFlight = new Set();
  const lost = (code, signal) => {
    if (api.closing) return;
    const error = died(`exit ${signal ?? code}`);
    for (const fail of inFlight) fail(error);
    inFlight.clear();
  };
  // The client starts the process while it sends the first request, and
  // the process may be gone by the time it is found.
  const watchProcess = () => {
    const child = client.process;
    if (watched) return;
    if (!child) return void setTimeout(watchProcess, 10).unref();
    watched = child;
    if (child.exitCode !== null || child.signalCode !== null) {
      lost(child.exitCode, child.signalCode);
    } else {
      child.once('exit', lost);
    }
  };
  client.apiRequest = (method, params) => {
    if (progress.died) throw died();
    progress.sent += 1;
    progress.last.push(`${method} ${(JSON.stringify(params) ?? '').slice(0, 300)}`);
    if (progress.last.length > 6) progress.last.shift();
    let result;
    try {
      result = request(method, params);
    } catch (error) {
      throw isLostChannel(error) ? died(error.message) : error;
    }
    if (result instanceof Promise) {
      watchProcess();
      return new Promise((resolve, fail) => {
        if (progress.died) return fail(died());
        inFlight.add(fail);
        result.then(
          (value) => {
            inFlight.delete(fail);
            see(method, value);
            resolve(value);
          },
          (error) => {
            inFlight.delete(fail);
            fail(error);
          },
        );
      });
    }
    see(method, result);
    return result;
  };
}

/**
 * Ends the server of `api`: closed when it is alive, which its process
 * ending then is no death of, and its process killed when not, as a dead
 * server answers no request to release what it held.
 */
async function end(api) {
  api.closing = true;
  if (!progress.died) return api.close();
  (api.client.process ?? api.client.channel?.child)?.kill();
}

function allNodes(sourceFile) {
  const found = [];
  sourceFile.forEachChild(function visit(node) {
    found.push(node);
    node.forEachChild(visit);
  });
  return found;
}

/** Everything one server answers about one program. */
async function sweep(exe, program) {
  const dir = path.join(cwd, program.name);
  fs.mkdirSync(dir, { recursive: true });
  const name = path.join(dir, program.file);
  fs.writeFileSync(name, program.text);
  fs.writeFileSync(
    path.join(dir, 'tsconfig.json'),
    JSON.stringify({
      compilerOptions: {
        target: 'ES2022',
        module: 'ESNext',
        moduleResolution: 'Bundler',
        types: [],
        strict: true,
        skipLibCheck: true,
        noEmit: true,
        jsx: 'preserve',
        ...program.options,
      },
      files: [program.file],
    }),
  );
  Object.assign(progress, {
    server: exe,
    program: program.name,
    sent: 0,
    last: [],
  });
  const api = new API({ tsserverPath: exe, cwd: dir });
  const leaks = [];
  watch(api, leaks, program.text);
  try {
    const snapshot = await api.createSnapshot({
      openProjects: [path.join(dir, 'tsconfig.json')],
    });
    const project = snapshot.getProjects()[0];
    const sourceFile = await project.program.getSourceFile(name);
    const nodes = allNodes(sourceFile);
    // Every node of the encoded tree, node lists among them.
    const view = sourceFile.view;
    const count = (view.byteLength - view.getUint32(40, true)) / 28;
    const user = { name, file: program.file, text: program.text, count };
    const session = new Session(api, project, project.program, user);
    const names = [...new Set(nodes.filter((n) => n.kind === 80).map((n) => n.text))];
    await sweepNodes(session, nodes, names);
    await sweepPositions(session);
    await sweepFound(session);
    const diagnostics = await project.program.getSemanticDiagnostics(name);
    session.record(
      'getSemanticDiagnostics',
      diagnostics.map((d) => [d.code, d.start, d.end]),
    );
    for (const diagnostic of diagnostics) {
      if (diagnostic.end > program.text.length)
        session.problem('outside', 'diagnostic', diagnostic.code);
    }
    for (const [method, json] of leaks) session.problem('helper', method, json);
    return session;
  } finally {
    await end(api);
  }
}

/**
 * Whether a difference is a type of an overloaded operator (see above): in
 * the program whose operators all work on views, an answer that is a type or
 * a signature, or a query about one.
 */
const isOperatorType = (program, key, stock, tsover) =>
  program.views &&
  (stock.typed.has(key) ||
    tsover.typed.has(key) ||
    /^\S+( \d)? (type|signature) /.test(key) ||
    key === 'getSemanticDiagnostics');

/** Whether `list` has an item equal to `item`. */
const has = (list, item) => list.some((known) => JSON.stringify(known) === JSON.stringify(item));

/**
 * Whether, in the program whose operators work on views, the stock server
 * answers less than tsover only because an operator is an error there and
 * its result `any`: nothing about a member of the result (no symbol, no
 * members to complete, no usages of the operator's signature), a property
 * access it cannot reject (`any` has every property), or references that
 * miss those through a result.
 */
const knowsLess = (program, key, stock, tsover) => {
  if (!program.views) return false;
  if (stock === undefined || ['null', '[]', '[[],[]]'].includes(stock)) return true;
  if (key.startsWith('isValidPropertyAccess ')) return stock === 'true';
  if (key.startsWith('getReferencesToSymbolInFile ')) {
    const more = JSON.parse(tsover);
    return JSON.parse(stock).every((reference) => has(more, reference));
  }
  if (key.startsWith('getReferencedSymbolsForNode ')) {
    const more = JSON.parse(tsover);
    return JSON.parse(stock).every(([definition, references]) =>
      more.some(
        ([known, all]) =>
          JSON.stringify(known) === JSON.stringify(definition) &&
          references.every((reference) => has(all, reference)),
      ),
    );
  }
  return false;
};

/**
 * Whether a difference is the one tsover cannot avoid with what the stock
 * server offers: its helpers are globals of the names `tsover-runtime`
 * exports them by, and the server does not offer to import a name that a
 * global already has. Completions are otherwise the same.
 */
const isShadowedImport = (key, stock, tsover) => {
  if (!key.startsWith('getCompletionsAtPosition ')) return false;
  const [stockNames, stockImports] = JSON.parse(stock);
  const [names, imports] = JSON.parse(tsover);
  const missing = stockImports.filter((name) => !imports.includes(name));
  return (
    JSON.stringify(stockNames) === JSON.stringify(names) &&
    imports.every((name) => stockImports.includes(name)) &&
    missing.every((name) => /^__tsover_(add|sub|mul|div|mod|pow)$/.test(name))
  );
};

/** Sweeps `program` on one server; a server that dies ends the sweep with its report. */
async function sweepOrStop(exe, program) {
  try {
    return await sweep(exe, program);
  } catch (error) {
    if (!progress.died) throw error;
    progress.done = true;
    console.log(JSON.stringify({ died: progress.died }));
    process.exit(0);
  }
}

const report = { differences: [], expected: 0, limits: 0, problems: [] };
for (const program of PROGRAMS) {
  const stock = await sweepOrStop(stockExe, program);
  const tsover = await sweepOrStop(tsoverExe, program);
  for (const [key, value] of tsover.answers) {
    const expected = stock.answers.get(key);
    if (value === expected) continue;
    if (isOperatorType(program, key, stock, tsover) || knowsLess(program, key, expected, value)) {
      report.expected += 1;
      continue;
    }
    if (expected && isShadowedImport(key, expected, value)) {
      report.limits += 1;
      continue;
    }
    report.differences.push([program.name, key, expected ?? 'not asked', value]);
  }
  for (const key of stock.answers.keys()) {
    if (tsover.answers.has(key)) continue;
    if (isOperatorType(program, key, stock, tsover)) report.expected += 1;
    else report.differences.push([program.name, key, stock.answers.get(key), 'not asked']);
  }
  const before = new Set(stock.problems.map((problem) => JSON.stringify(problem)));
  for (const problem of tsover.problems) {
    if (!before.has(JSON.stringify(problem))) report.problems.push([program.name, ...problem]);
  }
}
progress.done = true;
console.log(JSON.stringify(report));
