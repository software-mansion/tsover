/**
 * A long-lived `tsover transform --stdio` process, shared by every file a
 * plugin instance transforms. Requests and answers are single lines of JSON,
 * matched by `id`, so any number can be in flight.
 *
 * A server that dies fails the requests it was answering, and only those:
 * the next request starts a new one. Nothing about one file can take the
 * bundler down.
 */

import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { createInterface } from 'node:readline';
import type { Binary } from './binary.ts';
import type { Mode } from './options.ts';

export interface SourceMap {
  version: 3;
  file: string;
  sources: string[];
  sourcesContent: string[];
  names: string[];
  mappings: string;
}

export interface Answer {
  id: number;
  /** The rewritten code. Absent when there was nothing to rewrite. */
  code?: string;
  map?: SourceMap;
  /** Why the file was left alone. */
  warning?: string;
  /** Why the request failed. */
  error?: string;
  /** The helpers the rewritten code calls, which the module now binds. */
  helpers?: string[];
}

/** How a bundler loads a module, as the server's `moduleKind` names it. */
export type ModuleKind = 'esm' | 'commonjs';

export interface Request {
  file: string;
  code: string;
  mode: Mode;
  /**
   * The language of a module whose file name does not end in it (`ts` for
   * `Widget.vue?vue&type=script&lang.ts`), as an extension.
   */
  lang?: string;
  /**
   * The part of `code` that is the script, `[start, end]` in UTF-16 code
   * units, when `code` is a whole component. The rest is left as it is.
   */
  block?: [number, number];
  /**
   * Helpers the module the code ends up in imports already, as an earlier
   * script of the same component does: the code gets no import of them.
   */
  bound?: string[];
  /** The module rewritten code imports the operator helpers from. */
  runtime: string;
  /**
   * How the bundler loads this file when its extension and syntax do not
   * say. The server then binds the helpers with an `import` or a `require`.
   */
  moduleKind?: ModuleKind;
  /**
   * How the helpers are bound whatever the file says, for code written out
   * as it is, as esbuild does without bundling.
   */
  bindAs?: ModuleKind;
  /**
   * Whether the bundler's TypeScript transform keeps a file whose imports
   * and exports are all type-only an ES module, as Rolldown's does. Then
   * they make the file an ES module, where by default they say nothing.
   */
  typeOnlyEsm?: boolean;
  /**
   * Whether a compound assignment's target stays an assignment's target,
   * written as it was, for a compiler that tells what changed by the
   * assignments it sees (Svelte's).
   */
  keepTargets?: boolean;
}

/**
 * A UTF-16 surrogate without its other half. `String.prototype.isWellFormed`
 * says the same, but Node 18 does not have it.
 */
const loneSurrogate = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

interface Pending {
  resolve(answer: Answer): void;
  reject(error: Error): void;
}

/** One server process and the requests it owes answers to. */
interface Server {
  child: ChildProcessWithoutNullStreams;
  pending: Map<number, Pending>;
  stderr: string;
}

export class TransformClient {
  private server: Server | undefined;
  private nextId = 0;

  constructor(private readonly binary: () => Binary) {}

  transform(request: Request): Promise<Answer> {
    if (loneSurrogate.test(request.code)) {
      // JSON can carry it, but the server cannot read it into a string.
      return Promise.reject(
        new Error('the code contains an unpaired UTF-16 surrogate, which tsover cannot read'),
      );
    }
    const server = this.start();
    const id = ++this.nextId;
    const promise = new Promise<Answer>((resolve, reject) => {
      server.pending.set(id, { resolve, reject });
    });
    if (server.pending.size === 1) {
      // Keep the event loop alive while answers are outstanding, and only then.
      setRef(server.child, true);
    }
    server.child.stdin.write(`${JSON.stringify({ id, ...request })}\n`);
    return promise;
  }

  close(): void {
    const server = this.server;
    if (server) {
      this.detach(server);
      server.child.stdin.end();
      fail(server, new Error('tsover: the transform server was closed'));
    }
  }

  private start(): Server {
    if (this.server) {
      return this.server;
    }
    const binary = this.binary();
    const child = spawn(binary.path, ['transform', '--stdio'], {
      // The executable is called `tsc` and acts like it unless told otherwise.
      argv0: 'tsover',
      env: { ...process.env, ...binary.env },
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    const server: Server = { child, pending: new Map(), stderr: '' };
    this.server = server;
    createInterface({ input: child.stdout }).on('line', (line) => receive(server, line));
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (text: string) => {
      server.stderr = (server.stderr + text).slice(-4000);
    });
    // Writing to a server that died fails with EPIPE here. Its `close`
    // event reports why it died.
    child.stdin.on('error', () => {
      this.detach(server);
      child.kill();
    });
    child.on('error', (error) => {
      this.detach(server);
      fail(server, new Error(`tsover: cannot start ${binary.path}: ${error.message}`));
    });
    child.on('close', (code, signal) => {
      this.detach(server);
      const reason = signal ? `signal ${signal}` : `code ${code}`;
      fail(
        server,
        new Error(
          `tsover: the transform server exited with ${reason}${server.stderr ? `:\n${server.stderr}` : ''}`,
        ),
      );
    });
    setRef(child, false);
    return server;
  }

  /** Stops sending new requests to `server`. */
  private detach(server: Server): void {
    if (this.server === server) {
      this.server = undefined;
    }
  }
}

function receive(server: Server, line: string): void {
  let answer: Answer;
  try {
    answer = JSON.parse(line);
  } catch {
    return;
  }
  const pending = server.pending.get(answer.id);
  if (!pending) {
    return;
  }
  server.pending.delete(answer.id);
  if (server.pending.size === 0) {
    setRef(server.child, false);
  }
  pending.resolve(answer);
}

function fail(server: Server, error: Error): void {
  const pending = [...server.pending.values()];
  server.pending.clear();
  for (const request of pending) {
    request.reject(error);
  }
}

function setRef(child: ChildProcessWithoutNullStreams, ref: boolean): void {
  for (const handle of [child, child.stdin, child.stdout, child.stderr] as Array<{
    ref?(): void;
    unref?(): void;
  }>) {
    if (ref) {
      handle.ref?.();
    } else {
      handle.unref?.();
    }
  }
}
