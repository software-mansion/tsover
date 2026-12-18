// Drives the official TypeScript 7 API client against a `tsc --api` server
// and prints what it saw as JSON, for tests/api.rs.
//
//   node client.mjs <sync|async> <server executable> <scenario> <project dir> [JSON options]
//
// Scenarios are written with `await` everywhere so the same code runs on the
// synchronous client, where awaiting a plain value is a no-op.

import fs from 'node:fs';
import path from 'node:path';

const [mode, exe, scenario, dir, extra] = process.argv.slice(2);
const options = extra ? JSON.parse(extra) : {};
const { API } = await import(
  mode === 'sync' ? 'typescript-native/sync' : 'typescript-native/async'
);

const SyntaxKind = { BinaryExpression: 227, VariableDeclaration: 261, Parameter: 170 };

function connect(extraOptions = {}) {
  if (options.pipe) {
    // A server started separately with `--pipe`: wait for its socket.
    const deadline = Date.now() + 20000;
    while (!fs.existsSync(options.pipe) && Date.now() < deadline) {
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20);
    }
    return new API({ pipe: options.pipe, ...extraOptions });
  }
  return new API({ tsserverPath: exe, cwd: dir, ...extraOptions });
}

/** One spelling of a path, whatever slashes and case a server answers with. */
function key(name) {
  const resolved = path.resolve(name).split(path.sep).join('/');
  return process.platform === 'win32' ? resolved.toLowerCase() : resolved;
}

function within(name, directory) {
  return key(name).startsWith(`${key(directory)}/`);
}

function relative(fileName) {
  return fileName ? path.relative(dir, fileName).split(path.sep).join('/') : undefined;
}

function diagnostic(d) {
  return {
    file: relative(d.fileName),
    line: d.startPosition?.line,
    character: d.startPosition?.character,
    pos: d.pos,
    end: d.end,
    code: d.code,
    category: d.category,
    text: d.text,
    sourceLines: d.sourceLines,
    related: (d.relatedInformation ?? []).map(diagnostic),
  };
}

async function allDiagnostics(program) {
  return [
    ...(await program.getConfigFileParsingDiagnostics()),
    ...(await program.getProgramDiagnostics()),
    ...(await program.getSyntacticDiagnostics()),
    ...(await program.getSemanticDiagnostics()),
    ...(await program.getGlobalDiagnostics()),
  ].map(diagnostic);
}

async function openProject(api, extraParams = {}) {
  const snapshot = await api.createSnapshot({
    openProjects: [path.join(dir, 'tsconfig.json')],
    ...extraParams,
  });
  const project = snapshot.getProjects()[0];
  return { snapshot, project };
}

function collect(sourceFile, kind) {
  const found = [];
  sourceFile.forEachChild(function visit(node) {
    if (node.kind === kind) found.push(node);
    node.forEachChild(visit);
  });
  return found;
}

async function typeText(checker, type) {
  return type ? await checker.typeToString(type) : undefined;
}

async function outputs(result) {
  const files = {};
  for (const [name, file] of result.outputFiles) files[relative(name)] = file.text;
  return {
    emitSkipped: result.emitSkipped,
    diagnostics: result.diagnostics.map(diagnostic),
    files,
  };
}

const scenarios = {
  async diagnostics() {
    const api = connect();
    const { project } = await openProject(api);
    const result = await allDiagnostics(project.program);
    await api.close();
    return result;
  },

  async types() {
    const api = connect();
    const { project } = await openProject(api);
    const file = path.join(dir, options.file);
    const sourceFile = await project.program.getSourceFile(file);
    const { checker } = project;
    const text = sourceFile.text;
    const result = { binary: [], positions: {} };
    // Nodes of the user's tree, asked about directly.
    for (const node of collect(sourceFile, SyntaxKind.BinaryExpression)) {
      const expression = text.slice(node.pos, node.end).trim();
      if (!options.expressions.includes(expression)) continue;
      const type = await checker.getTypeAtLocation(node);
      const left = await checker.getTypeAtLocation(node.left);
      result.binary.push({
        expression,
        type: await typeText(checker, type),
        left: await typeText(checker, left),
      });
      if (options.operatorToken && !result.operatorToken) {
        // The operator itself has no counterpart in the rewrite.
        try {
          result.operatorToken = {
            type: await typeText(checker, await checker.getTypeAtLocation(node.operatorToken)),
          };
        } catch (error) {
          result.operatorToken = { error: String(error.message) };
        }
      }
    }
    // Positions in the user's text.
    for (const needle of options.positions) {
      const position = text.indexOf(needle);
      const type = await checker.getTypeAtPosition(file, position);
      const symbol = await checker.getSymbolAtPosition(file, position);
      const entry = { type: await typeText(checker, type), symbol: symbol?.name };
      if (symbol) {
        entry.symbolType = await typeText(checker, await checker.getTypeOfSymbol(symbol));
        const declarations = [];
        for (const handle of symbol.declarations ?? []) {
          const node = await handle.resolve(project);
          declarations.push({ kind: node.kind, text: text.slice(node.pos, node.end).trim() });
        }
        entry.declarations = declarations;
      }
      result.positions[needle] = entry;
    }
    // References to a symbol in the user's text: no copies from the rewrite.
    // A `|` in a needle marks the position within it.
    const references = async (needle) => {
      const position = text.indexOf(needle.replace('|', '')) + Math.max(needle.indexOf('|'), 0);
      const symbol = await checker.getSymbolAtPosition(file, position);
      const handles = await checker.getReferencesToSymbolInFile(file, symbol);
      const found = [];
      for (const handle of handles) {
        const node = await handle.resolve(project);
        found.push([node.pos, node.end, text.slice(node.pos, node.end).trim()]);
      }
      return found;
    };
    if (typeof options.references === 'string') {
      result.references = (await references(options.references)).map(([pos]) =>
        text.slice(pos).trimStart().slice(0, options.references.length),
      );
    } else if (options.references) {
      result.references = {};
      for (const needle of options.references) result.references[needle] = await references(needle);
    }
    await api.close();
    return result;
  },

  async emit() {
    const api = connect();
    const { project } = await openProject(api);
    const result = { toString: await outputs(await project.program.emitToString()) };
    if (options.outDir) {
      // Write-through emit into a scratch directory, through a configuration
      // supplied as a file system layer.
      const config = JSON.parse(fs.readFileSync(path.join(dir, 'tsconfig.json'), 'utf8'));
      config.compilerOptions = {
        ...config.compilerOptions,
        outDir: options.outDir,
        ...options.compilerOptions,
      };
      const layered = await api.createSnapshot({
        openProjects: [path.join(dir, 'tsconfig.json')],
        fileSystem: {
          kind: 'layer',
          files: { [path.join(dir, 'tsconfig.json')]: JSON.stringify(config) },
        },
      });
      const { program } = layered.getProjects()[0];
      // With the same options, emitting to strings and to disk agree.
      result.layered = await outputs(await program.emitToString());
      const written = await program.emit();
      result.written = {
        emitSkipped: written.emitSkipped,
        diagnostics: written.diagnostics.map(diagnostic),
      };
    }
    await api.close();
    return result;
  },

  async overlay() {
    // A file supplied by the client, never on disk.
    const api = connect();
    const file = path.join(dir, options.file);
    const { snapshot, project } = await openProject(api, {
      fileSystem: { kind: 'layer', files: { [file]: options.text } },
    });
    const sourceFile = await project.program.getSourceFile(file);
    const position = options.text.indexOf(options.position);
    const result = {
      // The compiler drops a byte order mark.
      text: sourceFile.text === options.text.replace(/^\ufeff/, ''),
      diagnostics: (await project.program.getSemanticDiagnostics(file)).map(diagnostic),
      type: await typeText(
        project.checker,
        await project.checker.getTypeAtPosition(file, position),
      ),
    };
    await snapshot.dispose?.();
    await api.close();
    return result;
  },

  async callbacks() {
    // File contents supplied through the client's readFile callback.
    const file = path.join(dir, options.file);
    const { serverFS } = await import('typescript-native/fs');
    const api = connect({
      fs: {
        directoryExists: serverFS.useOS,
        fileExists: serverFS.useOS,
        getAccessibleEntries: serverFS.useOS,
        readFile: (name) =>
          path.resolve(name) === path.resolve(file) ? options.text : serverFS.useOS,
        realpath: serverFS.useOS,
        stat: serverFS.useOS,
        writeFile: serverFS.useOS,
        removeFile: serverFS.useOS,
      },
    });
    const { project } = await openProject(api);
    const position = options.text.indexOf(options.position);
    const result = {
      diagnostics: (await project.program.getSemanticDiagnostics(file)).map(diagnostic),
      type: await typeText(
        project.checker,
        await project.checker.getTypeAtPosition(file, position),
      ),
    };
    await api.close();
    return result;
  },

  async update() {
    // Edit a file through updateSnapshot; the old snapshot keeps answering
    // for the old text.
    const api = connect();
    const file = path.join(dir, options.file);
    const { snapshot: before, project } = await openProject(api);
    const original = fs.readFileSync(file, 'utf8');
    const edited = original.replace(options.replace[0], options.replace[1]);
    const after = await before.update({
      fileSystem: { kind: 'layer', files: { [file]: edited } },
      ensurePrograms: true,
    });
    const projectAfter = after.getProjects()[0];
    const third = await after.update({
      fileSystem: {
        kind: 'layer',
        files: { [file]: edited.replace(options.again[0], options.again[1]) },
      },
      ensurePrograms: true,
    });
    const projectThird = third.getProjects()[0];
    const result = {
      before: (await project.program.getSemanticDiagnostics(file)).map(diagnostic),
      after: (await projectAfter.program.getSemanticDiagnostics(file)).map(diagnostic),
      third: (await projectThird.program.getSemanticDiagnostics(file)).map(diagnostic),
      afterText: (await projectAfter.program.getSourceFile(file)).text === edited,
      sameHandle: projectAfter.handle === project.handle,
    };
    await third.dispose?.();
    await after.dispose?.();
    await before.dispose?.();
    await api.close();
    return result;
  },

  async dump() {
    // Everything a client can read about a project, for comparing servers.
    const api = connect();
    const { snapshot, project } = await openProject(api);
    const { program, checker } = project;
    const result = {
      project: {
        id: project.id,
        configFileName: relative(project.configFileName),
        dirty: project.dirty,
      },
      diagnostics: await allDiagnostics(program),
      files: {},
    };
    for (const name of await program.getSourceFileNames()) {
      if (!within(name, dir)) continue;
      const sourceFile = await program.getSourceFile(name);
      const entry = {
        text: sourceFile.text,
        statements: sourceFile.statements.map((s) => [s.kind, s.pos, s.end]),
      };
      const types = [];
      for (let position = 0; position < sourceFile.text.length; position += 7) {
        const type = await checker.getTypeAtPosition(name, position);
        const symbol = await checker.getSymbolAtPosition(name, position);
        types.push([position, await typeText(checker, type), symbol?.name]);
      }
      entry.types = types;
      entry.binary = [];
      for (const node of collect(sourceFile, SyntaxKind.BinaryExpression)) {
        entry.binary.push([
          node.pos,
          await typeText(checker, await checker.getTypeAtLocation(node)),
        ]);
      }
      result.files[relative(name)] = entry;
    }
    if (Object.keys(result.files).length === 0) throw new Error(`no files of ${dir}`);
    // Lists of names, where tsover's helpers must not show.
    const main = path.join(dir, 'main.ts');
    const mainText = (await program.getSourceFile(main)).text;
    result.completions = [];
    for (const needle of ['return Math', 'point.x', 'this.count']) {
      const position = mainText.indexOf(needle) + needle.length;
      const completions = await project.languageService.getCompletionsAtPosition(main, position);
      result.completions.push(completions?.entries.map((e) => e.name));
    }
    result.scope = (
      await checker.getSymbolsInScope(
        { document: main, position: mainText.indexOf('return') },
        111551,
      )
    ).map((s) => s.name);
    result.emit = await outputs(await program.emitToString());
    const updated = await snapshot.update({
      fileNotifications: { changed: [path.join(dir, 'main.ts')] },
      ensurePrograms: true,
    });
    result.updatedProjects = updated.getProjects().map((p) => [p.id, p.dirty]);
    await api.close();
    return result;
  },

  async concurrent() {
    // Requests in flight together, which the async client sends as one
    // batchRequests message.
    const api = connect();
    const { project } = await openProject(api);
    const file = path.join(dir, options.file);
    const { checker, program } = project;
    const text = (await program.getSourceFile(file)).text;
    const positions = options.positions.map((needle) => text.indexOf(needle));
    const ask = async (position) => {
      const type = await checker.getTypeAtPosition(file, position);
      return typeText(checker, type);
    };
    const sequential = [];
    for (const position of positions) sequential.push(await ask(position));
    const [parallel, diagnostics, sourceFile] = await Promise.all([
      Promise.all(positions.map(ask)),
      program.getSemanticDiagnostics(file),
      program.getSourceFile(file),
    ]);
    const binary = collect(sourceFile, SyntaxKind.BinaryExpression);
    const nodeTypes = await Promise.all(
      binary.map(async (node) => typeText(checker, await checker.getTypeAtLocation(node))),
    );
    await api.close();
    return { sequential, parallel, diagnostics: diagnostics.map(diagnostic), nodeTypes };
  },

  async projects() {
    // Several projects in one snapshot, each with its own rewritten files.
    const api = connect();
    const configs = options.projects.map((name) => path.resolve(dir, name, 'tsconfig.json'));
    const snapshot = await api.createSnapshot({ openProjects: configs });
    const result = {};
    const ids = new Set();
    for (const config of configs) {
      // The client's own lookup, which knows how the server spells paths.
      const project = snapshot.getConfiguredProject(config);
      if (!project || key(project.configFileName) !== key(config)) {
        throw new Error(`no project for ${config}: ${project?.configFileName}`);
      }
      ids.add(project.id);
      result[path.basename(path.dirname(config))] = (
        await project.program.getSemanticDiagnostics()
      ).map(diagnostic);
    }
    result.distinct = ids.size === configs.length && snapshot.getProjects().length === ids.size;
    const operators = snapshot.getConfiguredProject(
      path.resolve(dir, 'operators', 'tsconfig.json'),
    );
    const file = path.resolve(dir, 'operators', 'vectors.ts');
    const text = (await operators.program.getSourceFile(file)).text;
    result.type = await typeText(
      operators.checker,
      await operators.checker.getTypeAtPosition(file, text.indexOf('result = value')),
    );
    await snapshot.dispose?.();
    await api.close();
    return result;
  },

  async timing() {
    // Round trips through the server, for the overhead measurement.
    const api = connect();
    const { project } = await openProject(api);
    const file = path.join(dir, options.file);
    const text = (await project.program.getSourceFile(file)).text;
    let requests = 0;
    const started = process.hrtime.bigint();
    for (let round = 0; round < options.rounds; round++) {
      for (let position = 0; position < text.length; position += 13) {
        await project.checker.getTypeAtPosition(file, position);
        requests++;
      }
      await project.program.getSemanticDiagnostics(file);
      requests++;
    }
    const elapsed = Number(process.hrtime.bigint() - started) / 1e6;
    await api.close();
    return { milliseconds: elapsed, requests };
  },
};

const result = await scenarios[scenario]();
process.stdout.write(JSON.stringify(result));
