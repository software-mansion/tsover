import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import rpc from 'vscode-jsonrpc/node.js';

for (const name of ['tsc', 'tsrs']) {
  for (const languageId of ['typescript', 'plaintext']) {
    test(
      `${name} maps hovers, semantic tokens and unsaved edits in ${languageId} mode`,
      { timeout: 15000 },
      async (t) => {
        const server = spawn('node_modules/.bin/' + name, ['--lsp', '--stdio'], {
          stdio: ['pipe', 'pipe', 'inherit'],
        });
        const client = rpc.createMessageConnection(server.stdout, server.stdin);
        t.after(() => {
          client.dispose();
          server.kill();
        });
        client.onRequest('client/registerCapability', () => null);
        client.onRequest('workspace/configuration', ({ items }) => items.map(() => null));
        client.listen();
        await client.sendRequest('initialize', {
          processId: process.pid,
          rootUri: pathToFileURL(process.cwd()).href,
          initializationOptions: { runExternalCode: true },
          capabilities: {
            workspace: { didChangeWatchedFiles: { dynamicRegistration: true } },
            textDocument: {
              diagnostic: {},
              hover: {},
              semanticTokens: {
                requests: { full: true },
                tokenTypes: ['class', 'variable', 'property'],
                tokenModifiers: [],
                formats: ['relative'],
              },
            },
          },
        });
        await client.sendNotification('initialized', {});
        const text = readFileSync('example.tsover', 'utf8');
        const textDocument = { uri: pathToFileURL('example.tsover').href };
        await client.sendNotification('textDocument/didOpen', {
          textDocument: { ...textDocument, version: 1, languageId, text },
        });

        const diagnostics = async () => {
          const { items } = await client.sendRequest('textDocument/diagnostic', { textDocument });
          return items.filter((item) => item.severity === 1);
        };
        const change = (version, updated) =>
          client.sendNotification('textDocument/didChange', {
            textDocument: { ...textDocument, version },
            contentChanges: [{ text: updated }],
          });
        const lines = text.split('\n');
        const line = lines.findIndex((s) => s.includes('const sum'));
        const position = { line, character: lines[line].indexOf('sum') };
        const hover = await client.sendRequest('textDocument/hover', { textDocument, position });
        assert.match(hover.contents.value, /sum: Vector/);
        assert.deepEqual(hover.range.start, position);
        assert.deepEqual(await diagnostics(), []);
        const tokens = await client.sendRequest('textDocument/semanticTokens/full', {
          textDocument,
        });
        // Decode relative LSP token positions and check the RHS after the rewrite.
        let row = 0;
        let column = 0;
        const variables = [];
        for (let i = 0; i < tokens.data.length; i += 5) {
          const [dy, dx, length, kind] = tokens.data.slice(i, i + 4);
          row += dy;
          column = dy ? dx : column + dx;
          if (row === line && kind === 1) variables.push(lines[row].slice(column, column + length));
        }
        assert.deepEqual(variables, ['sum', 'a', 'b']);

        // UTF-16 client position after an emoji and a transformed expression.
        const bad = '/* 🦀 */ const ok = a + b; export const wrong: string = ok;';
        await change(2, text + '\n' + bad);
        const errors = await diagnostics();
        assert.equal(errors.length, 1);
        assert.equal(errors[0].code, 2322);
        assert.deepEqual(errors[0].range.start, {
          line: lines.length,
          character: bad.indexOf('wrong'),
        });

        await change(3, text.replace('a + b', 'a - b'));
        const [invalid] = await diagnostics();
        assert.equal(invalid.code, 2769);
        assert.deepEqual(invalid.range, {
          start: { line, character: lines[line].indexOf('+') },
          end: { line, character: lines[line].indexOf('+') + 1 },
        });

        await change(4, text.replace('use tsover', 'use strict'));
        assert.ok(
          (await diagnostics()).some((d) => d.code === 2365 && d.range.start.line === line),
        );
        await client.sendRequest('shutdown');
        await client.sendNotification('exit');
      },
    );
  }
}
