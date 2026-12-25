import { expect, test } from 'bun:test';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { removeArtifacts } from './artifacts';
import { withDeadline } from './process';

// Like the Windows launcher: a parent waiting for a child that has its pipes.
const compiler = `console.log(process.pid); setTimeout(() => {}, 30000)`;
const launcher = `require('node:child_process').execFileSync(
  process.execPath, ['-e', ${JSON.stringify(compiler)}], { stdio: 'inherit' })`;

function alive(pid: number) {
  try {
    return process.kill(pid, 0);
  } catch {
    return false;
  }
}

for (const wait of ['close', 'stdout'] as const) {
  test(`a deadline bounds waiting for ${wait} when a descendant holds the pipes`, async () => {
    const proc = spawn('node', ['-e', launcher], { stdio: ['pipe', 'pipe', 'pipe'] });
    let output = '';
    const start = performance.now();
    try {
      const work = async () => {
        if (wait === 'stdout') for await (const chunk of proc.stdout) output += chunk;
        else {
          proc.stdout.on('data', (chunk) => {
            output += chunk;
          });
          await once(proc, 'close');
        }
      };
      await expect(withDeadline(proc, 3000, work)).rejects.toThrow('Timed out after 3000 ms');
      expect(performance.now() - start).toBeLessThan(14000);
      expect(Number(output)).toBeGreaterThan(0);
      expect(alive(proc.pid!)).toBe(false);
      // Elsewhere the real launcher replaces itself with the compiler.
      if (process.platform === 'win32') expect(alive(Number(output))).toBe(false);
    } finally {
      if (Number(output) && alive(Number(output))) process.kill(Number(output));
    }
  }, 20000);
}

test('a deadline passes results through', async () => {
  const proc = spawn('node', ['-e', 'process.exit(3)'], { stdio: 'ignore' });
  expect((await withDeadline(proc, 10000, () => once(proc, 'close')))[0]).toBe(3);
});

test('only artifacts generated for the same version are removed', async () => {
  const out = await mkdtemp(join(tmpdir(), 'tsover-artifacts-'));
  try {
    const keep = [
      'notes.txt',
      'tsover-7.0.2.tgz',
      'tsover-custom-7.1.2.tgz',
      'tsover-tsover-linux-x64-7.0.2.tgz',
      'typescript-7.1.2.tgz',
    ];
    const stale = ['tsover-7.1.2.tgz', 'tsover-tsover-linux-x64-7.1.2.tgz'];
    for (const file of [...keep, ...stale]) await writeFile(join(out, file), '');
    for (const [dir, version] of [
      ['linux-x64', '7.1.2'],
      ['linux-arm64', '7.0.2'],
    ]) {
      await mkdir(join(out, 'tsover-' + dir));
      await writeFile(
        join(out, 'tsover-' + dir, 'package.json'),
        JSON.stringify({ name: '@tsover/tsover-' + dir, version }),
      );
    }
    await mkdir(join(out, 'tsover-win32-x64'));
    await removeArtifacts(out, '7.1.2', ['linux-x64', 'linux-arm64', 'win32-x64']);
    expect((await readdir(out)).toSorted()).toEqual(
      [...keep, 'tsover-linux-arm64', 'tsover-win32-x64'].toSorted(),
    );
  } finally {
    await rm(out, { recursive: true, force: true });
  }
});
