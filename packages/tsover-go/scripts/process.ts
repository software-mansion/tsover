import { spawn, type ChildProcess } from 'node:child_process';
import { once } from 'node:events';
import { setTimeout as sleep } from 'node:timers/promises';

// On Windows the launcher waits for tsc.exe, which inherits its pipes. Killing
// only the launcher leaves the pipes open, and their readers never finish.
async function stop(proc: ChildProcess) {
  if (proc.pid !== undefined && proc.exitCode === null && proc.signalCode === null) {
    const exited = once(proc, 'exit').catch(() => {});
    if (process.platform === 'win32') {
      const killer = spawn('taskkill', ['/pid', String(proc.pid), '/T', '/F'], {
        stdio: ['ignore', 'ignore', 'inherit'],
        timeout: 5000,
      });
      await once(killer, 'exit').catch(console.error);
    }
    proc.kill('SIGKILL');
    await Promise.race([exited, sleep(5000, undefined, { ref: false })]);
  }
  // Do not depend on a surviving descendant to close these.
  for (const stream of [proc.stdin, proc.stdout, proc.stderr]) stream?.destroy();
}

/** Run `work` on a process, stopping the process if it fails or takes over `ms`. */
export async function withDeadline<T>(proc: ChildProcess, ms: number, work: () => Promise<T>) {
  const { promise: expired, reject } = Promise.withResolvers<never>();
  const timer = setTimeout(() => reject(new Error(`Timed out after ${ms} ms`)), ms);
  try {
    return await Promise.race([work(), expired]);
  } catch (error) {
    await stop(proc);
    throw error;
  } finally {
    clearTimeout(timer);
  }
}
