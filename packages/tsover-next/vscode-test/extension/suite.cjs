// Runs inside VS Code's extension host, next to the TypeScript 7 extension
// (TypeScriptTeam.native-preview), on a workspace that installed the packed
// tsover tarballs. Does what a user does to switch to the workspace version,
// then checks what the editor shows. Results go to TSOVER_VSCODE_REPORT.

const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const vscode = require('vscode');

const extensionId = 'TypeScriptTeam.native-preview';
const results = [];
const notes = [];

function check(name, ok, detail) {
  results.push({ name, ok: Boolean(ok), detail: ok ? undefined : detail });
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(what, probe, timeout = 60000) {
  const deadline = Date.now() + timeout;
  for (;;) {
    const value = await probe();
    if (value) {
      return value;
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await sleep(250);
  }
}

const windows = process.platform === 'win32';

/** Every process, with its parent and command line (quotes removed). */
function processes() {
  if (windows) {
    const script =
      'Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,CommandLine | ConvertTo-Json -Compress';
    const output = execFileSync('powershell', ['-NoProfile', '-Command', script], {
      encoding: 'utf8',
      maxBuffer: 64 * 1024 * 1024,
    });
    return JSON.parse(output).map((entry) => ({
      pid: entry.ProcessId,
      ppid: entry.ParentProcessId,
      args: (entry.CommandLine ?? '').replaceAll('"', ''),
    }));
  }
  const output = execFileSync('ps', ['-A', '-o', 'pid=,ppid=,args='], { encoding: 'utf8' });
  return output
    .split('\n')
    .map((line) => /^\s*(\d+)\s+(\d+)\s+(.*)$/.exec(line))
    .filter(Boolean)
    .map(([, pid, ppid, args]) => ({ pid: Number(pid), ppid: Number(ppid), args }));
}

/** Whether a process runs `exe` (Windows paths are case-insensitive). */
function runs(entry, exe) {
  return windows
    ? entry.args.toLowerCase().startsWith(exe.toLowerCase())
    : entry.args.startsWith(exe);
}

/** Every process below this extension host. */
function descendants() {
  const all = processes();
  const below = new Set([process.pid]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const entry of all) {
      if (!below.has(entry.pid) && below.has(entry.ppid)) {
        below.add(entry.pid);
        grew = true;
      }
    }
  }
  return all.filter((entry) => entry.pid !== process.pid && below.has(entry.pid));
}

function languageServers() {
  return descendants().filter((entry) => / --lsp\b/.test(entry.args));
}

function errors(uri) {
  return vscode.languages
    .getDiagnostics(uri)
    .filter((diagnostic) => diagnostic.severity === vscode.DiagnosticSeverity.Error);
}

function codeOf(diagnostic) {
  return typeof diagnostic.code === 'object' ? diagnostic.code.value : diagnostic.code;
}

async function open(uri) {
  const document = await vscode.workspace.openTextDocument(uri);
  await vscode.window.showTextDocument(document, { preview: false });
  return document;
}

/** "TypeScript: Select TypeScript Version" -> "Use Workspace Version". */
async function selectWorkspaceVersion() {
  const picked = vscode.commands.executeCommand('typescript.native-preview.selectVersion');
  // The list is built asynchronously; give it time to show.
  await sleep(3000);
  // Items: "Use Built-in TypeScript" (when VS Code bundles one), "Use
  // TypeScript 7", then one "Use Workspace Version" per workspace install.
  const builtin = Boolean(vscode.extensions.getExtension('vscode.typescript-language-features'));
  const steps = builtin ? 2 : 1;
  for (let step = 0; step < steps; step++) {
    await vscode.commands.executeCommand('workbench.action.quickOpenSelectNext');
  }
  await vscode.commands.executeCommand('workbench.action.acceptSelectedQuickOpenItem');
  await picked;
}

async function run() {
  const reportFile = process.env.TSOVER_VSCODE_REPORT;
  const scenario = process.env.TSOVER_VSCODE_SCENARIO;
  const folder = vscode.workspace.workspaceFolders[0].uri;
  const file = (name) => vscode.Uri.joinPath(folder, 'src', name);
  const platformPackage = `@tsover/typescript-${process.platform}-${process.arch}`;

  try {
    const tsoverExe = fs.realpathSync(
      path.join(folder.fsPath, 'node_modules', platformPackage, 'lib', windows ? 'tsc.exe' : 'tsc'),
    );
    const extension = vscode.extensions.getExtension(extensionId);
    check(`${extensionId} is installed`, extension, 'not installed');
    notes.push(`VS Code ${vscode.version}, ${extensionId} ${extension?.packageJSON.version}`);

    // Opening a TypeScript file activates the extension and starts its server.
    await open(file('good.ts'));
    await extension.activate();
    const before = await waitFor('a language server', () => languageServers()[0], 60000);
    notes.push(`server before selecting a version: ${before.args}`);
    check(
      'before opting in, the extension runs its own TypeScript 7',
      !runs(before, tsoverExe),
      before.args,
    );

    await selectWorkspaceVersion();
    const tsdk = vscode.workspace.getConfiguration('js/ts').inspect('tsdk.path')?.workspaceValue;
    notes.push(`js/ts.tsdk.path after selecting the workspace version: ${tsdk}`);
    const expectedTsdk =
      scenario === 'side-by-side' ? 'node_modules/tsover/tsdk' : 'node_modules/typescript';
    check(
      `"Use Workspace Version" picked ${expectedTsdk}`,
      tsdk === expectedTsdk,
      `js/ts.tsdk.path is ${tsdk}`,
    );

    // The server process is the tsover binary, and it runs the stock compiler
    // from its lib overlay.
    const server = await waitFor(
      'the tsover language server',
      () => languageServers().find((entry) => runs(entry, tsoverExe)),
      60000,
    ).catch(() => undefined);
    const servers = languageServers();
    notes.push(`language server processes: ${JSON.stringify(servers.map((entry) => entry.args))}`);
    check('the language server process is the tsover binary', server, JSON.stringify(servers));
    const compiler = server && servers.find((entry) => entry.ppid === server.pid);
    check(
      'tsover runs the stock compiler from its overlay below it',
      compiler && /tsover/.test(compiler.args) && / --lsp\b/.test(compiler.args),
      JSON.stringify(servers),
    );

    // A bad operand pair: TS2365 over the operator expression.
    const bad = await open(file('bad.ts'));
    const badErrors = await waitFor('diagnostics for bad.ts', () => {
      const found = errors(bad.uri);
      return found.length > 0 && found;
    }).catch(() => []);
    const text = bad.getText();
    const start = bad.positionAt(text.indexOf('new Vec(1, 2) + new Date(3, 4)'));
    const end = bad.positionAt(text.indexOf(';', text.indexOf('new Vec(1, 2) + ')));
    const summary = JSON.stringify(
      badErrors.map((diagnostic) => ({
        code: codeOf(diagnostic),
        message: diagnostic.message,
        range: [
          diagnostic.range.start.line,
          diagnostic.range.start.character,
          diagnostic.range.end.line,
          diagnostic.range.end.character,
        ],
      })),
    );
    notes.push(`bad.ts errors: ${summary}`);
    check(
      'TS2365 on the bad operand pair, over the whole operator expression',
      badErrors.length === 1 &&
        String(codeOf(badErrors[0])) === '2365' &&
        badErrors[0].message === "Operator '+' cannot be applied to types 'Vec' and 'Date'." &&
        badErrors[0].range.start.isEqual(start) &&
        badErrors[0].range.end.isEqual(end),
      `${summary}, expected ${start.line}:${start.character}-${end.line}:${end.character}`,
    );

    // Valid overloaded code: no operator errors. By now the server has
    // answered for bad.ts, so an empty list is an answer, not a delay.
    const good = await open(file('good.ts'));
    await sleep(2000);
    const goodErrors = errors(good.uri);
    check(
      'no errors on valid overloaded code in a scope',
      goodErrors.length === 0,
      JSON.stringify(goodErrors.map((diagnostic) => diagnostic.message)),
    );

    // Hovering the operator shows the overload that was picked.
    const goodText = good.getText();
    const plus = good.positionAt(goodText.indexOf('a + b') + 2);
    const hovers = await vscode.commands.executeCommand(
      'vscode.executeHoverProvider',
      good.uri,
      plus,
    );
    const hoverText = (hovers ?? [])
      .flatMap((hover) => hover.contents)
      .map((content) => (typeof content === 'string' ? content : content.value))
      .join('\n');
    notes.push(`hover on '+': ${JSON.stringify(hoverText)}`);
    check(
      'hovering the operator shows the overload',
      hoverText.includes('(operator) +<Vec, Vec>: Vec'),
      hoverText,
    );

    // Formatting `a+b` inside a scope.
    const unformatted = await open(file('format.ts'));
    const edits = await vscode.commands.executeCommand(
      'vscode.executeFormatDocumentProvider',
      unformatted.uri,
      { tabSize: 2, insertSpaces: true },
    );
    const workspaceEdit = new vscode.WorkspaceEdit();
    workspaceEdit.set(unformatted.uri, edits ?? []);
    await vscode.workspace.applyEdit(workspaceEdit);
    const formatted = unformatted.getText();
    notes.push(`formatted: ${JSON.stringify(formatted)}`);
    check(
      'formatting `a+b` in a scope gives `a + b`',
      formatted.includes('return a + b * 2;') && !formatted.includes('__tsover'),
      formatted,
    );
  } catch (error) {
    check('the run finished', false, String(error && error.stack ? error.stack : error));
  } finally {
    fs.writeFileSync(reportFile, JSON.stringify({ results, notes }, null, 2));
    await vscode.commands.executeCommand('workbench.action.closeAllEditors');
  }
}

module.exports = { run };
