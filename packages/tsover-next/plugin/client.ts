/**
 * A long-lived `tsover transform --stdio` process, shared by every file a
 * plugin instance transforms. Requests and answers are single lines of JSON,
 * matched by `id`, so any number can be in flight.
 */

import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { createInterface } from 'node:readline';
import type { Binary } from './binary.ts';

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
  /** A request the server did not understand. */
  error?: string;
}

/**
 * How operators are rewritten. `runtime` (the only mode today) turns every
 * overloadable operator inside a `'use tsover'` scope into a call, plain
 * number arithmetic included. A typed mode that consults the compiler and
 * leaves primitives alone is planned; it will be another value here and of
 * the server's `mode` field.
 */
export type Mode = 'runtime';

interface Pending {
  resolve(answer: Answer): void;
  reject(error: Error): void;
}

export class TransformClient {
  private child: ChildProcessWithoutNullStreams | undefined;
  private readonly pending = new Map<number, Pending>();
  private nextId = 0;
  private stderr = '';

  constructor(private readonly binary: () => Binary) {}

  transform(file: string, code: string, mode: Mode): Promise<Answer> {
    const child = this.start();
    const id = ++this.nextId;
    const promise = new Promise<Answer>((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
    });
    if (this.pending.size === 1) {
      // Keep the event loop alive while answers are outstanding, and only then.
      this.setRef(child, true);
    }
    child.stdin.write(`${JSON.stringify({ id, file, code, mode })}\n`);
    return promise;
  }

  close(): void {
    const child = this.child;
    this.child = undefined;
    if (child) {
      child.stdin.end();
      this.fail(new Error('tsover: the transform server was closed'));
    }
  }

  private start(): ChildProcessWithoutNullStreams {
    if (this.child) {
      return this.child;
    }
    const binary = this.binary();
    const child = spawn(binary.path, ['transform', '--stdio'], {
      // The executable is called `tsc` and acts like it unless told otherwise.
      argv0: 'tsover',
      env: { ...process.env, ...binary.env },
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    this.child = child;
    this.stderr = '';
    createInterface({ input: child.stdout }).on('line', (line) => this.receive(line));
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (text: string) => {
      this.stderr = (this.stderr + text).slice(-4000);
    });
    child.on('error', (error) => {
      if (this.child === child) {
        this.child = undefined;
      }
      this.fail(new Error(`tsover: cannot start ${binary.path}: ${error.message}`));
    });
    child.on('exit', (code, signal) => {
      if (this.child === child) {
        this.child = undefined;
      }
      const reason = signal ? `signal ${signal}` : `code ${code}`;
      this.fail(
        new Error(
          `tsover: the transform server exited with ${reason}${this.stderr ? `:\n${this.stderr}` : ''}`,
        ),
      );
    });
    this.setRef(child, false);
    return child;
  }

  private receive(line: string): void {
    let answer: Answer;
    try {
      answer = JSON.parse(line);
    } catch {
      return;
    }
    const pending = this.pending.get(answer.id);
    if (!pending) {
      return;
    }
    this.pending.delete(answer.id);
    if (this.pending.size === 0 && this.child) {
      this.setRef(this.child, false);
    }
    pending.resolve(answer);
  }

  private fail(error: Error): void {
    const pending = [...this.pending.values()];
    this.pending.clear();
    for (const request of pending) {
      request.reject(error);
    }
  }

  private setRef(child: ChildProcessWithoutNullStreams, ref: boolean): void {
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
}
