import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

// Exercise the installed language server, including its workspace and document
// setup. The position is on a variable whose type comes from an overload.
export async function checkHover(dir: string, bin: string, text: string) {
  const uri = pathToFileURL(join(dir, 'index.ts')).href;
  const server = spawn('node', [bin, '--lsp', '--stdio'], {
    cwd: dir,
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  // Both servers log cancellation on a normal shutdown. Preserve stderr
  // for failure reports without treating these messages as test failures.
  let errors = '';
  server.stderr.on('data', (chunk) => {
    errors += chunk;
  });
  const timer = setTimeout(() => server.kill(), 20000);
  function write(message: object) {
    const body = JSON.stringify({ jsonrpc: '2.0', ...message });
    server.stdin.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
  }
  function send(method: string, params: object, id?: number) {
    write({ id, method, params });
  }
  let stopped = false;
  try {
    send(
      'initialize',
      { processId: process.pid, rootUri: pathToFileURL(dir).href, capabilities: {} },
      1,
    );
    let data = Buffer.alloc(0);
    for await (const chunk of server.stdout) {
      data = Buffer.concat([data, chunk]);
      while (true) {
        const boundary = data.indexOf('\r\n\r\n');
        if (boundary < 0) break;
        const size = Number(
          /Content-Length: (\d+)/i.exec(data.toString('ascii', 0, boundary))?.[1],
        );
        assert(Number.isFinite(size));
        const end = boundary + 4 + size;
        if (data.length < end) break;
        const response = JSON.parse(data.toString('utf8', boundary + 4, end));
        data = data.subarray(end);
        if (response.method && response.id !== undefined) {
          const result =
            response.method === 'workspace/configuration'
              ? response.params.items.map(() => null)
              : null;
          write({ id: response.id, result });
        } else if (response.id === 1) {
          assert(!response.error, JSON.stringify(response.error));
          send('initialized', {});
          send('textDocument/didOpen', {
            textDocument: { uri, languageId: 'typescript', version: 1, text },
          });
          const lines = text.split('\n');
          const line = lines.findIndex((s) => s.includes('const result ='));
          send(
            'textDocument/hover',
            { textDocument: { uri }, position: { line, character: lines[line].indexOf('result') } },
            2,
          );
        } else if (response.id === 2) {
          assert.match(JSON.stringify(response), /result: Vector/);
          write({ method: 'shutdown', id: 3 });
        } else if (response.id === 3) {
          assert(!response.error, JSON.stringify(response.error));
          write({ method: 'exit' });
          stopped = true;
        }
      }
    }
    assert(stopped, 'Language server exited before completing hover and shutdown');
  } catch (error) {
    console.error(errors);
    throw error;
  } finally {
    clearTimeout(timer);
    if (!stopped) server.kill();
  }
}
