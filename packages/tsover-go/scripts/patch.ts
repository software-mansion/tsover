import { $ } from 'bun';
import { parseArgs } from 'node:util';
import { existsSync } from 'node:fs';
import { readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { version as defaultVersion } from '../package.json';
import { buildPackages } from './package';
import { releases } from './releases';

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: { 'patch-only': { type: 'boolean' }, targets: { type: 'string' } },
});
if (positionals.length > 1 || (values['patch-only'] && values.targets !== undefined))
  throw new Error(
    'Usage: bun scripts/patch.ts [version] [--patch-only | --targets all|os-arch,...]',
  );
const version = (positionals[0] ?? defaultVersion).replace(/^(typescript\/)?v/, '');
if (!Object.hasOwn(releases, version))
  throw new Error(`Unsupported TypeScript release ${version}. Expected ${Object.keys(releases)}`);
const release = releases[version as keyof typeof releases];
const root = resolve(import.meta.dir, '..');
const override = process.env.TSOVER_GO_SOURCE_DIR;
const checkout = override ? resolve(override) : resolve(root, 'typescript-go', version);
const go = resolve(checkout, release.dir);
const notice =
  '/*! Modified by Software Mansion S.A. in 2026 to implement operator overloading. */\n';

if (!override) {
  if (!existsSync(checkout)) {
    await $`git clone --depth 1 --branch ${release.tag} --single-branch https://github.com/microsoft/${release.repo}.git ${checkout}`;
  }
  const head = (await $`git rev-parse HEAD`.cwd(checkout).text()).trim();
  if (head !== release.commit) throw new Error(`Unexpected checkout at ${checkout}: ${head}`);
}
if (
  !(await readFile(resolve(go, 'internal/core/version.go'), 'utf8')).includes(
    `var version = "${version}"`,
  )
) {
  throw new Error(`Expected TypeScript ${version} in ${go}`);
}

// Always patch the pristine pinned files in our cache. Never reset a checkout
// or remove unrelated files. A caller-supplied source tree must be clean.
const changes = new Map<string, string>();
async function edit(file: string, transform: (source: string) => string, prefix = notice) {
  const path = resolve(go, 'internal', file);
  const source = override
    ? await readFile(path, 'utf8')
    : await $`git show HEAD:./internal/${file}`.cwd(go).text();
  if (source.startsWith(notice)) throw new Error(`Already patched: ${path}`);
  changes.set(path, prefix + transform(source));
}

function insert(source: string, anchor: string, addition: string) {
  if (!source.includes(anchor) || source.indexOf(anchor) !== source.lastIndexOf(anchor)) {
    throw new Error(`Expected exactly one occurrence of ${JSON.stringify(anchor)}`);
  }
  return source.replace(anchor, () => anchor + addition);
}

await edit('checker/types.go', (s) =>
  insert(s, 'type NodeLinks struct {\n', '\tuseTsoverScope core.Tristate\n'),
);
await edit('checker/checker.go', (s) => {
  s = insert(
    s,
    'type Checker struct {\n',
    '\ttsoverExplicitlyDisabled core.Tristate\n\ttsoverProbe *tsoverProbe\n',
  );
  // The diagnostics collection owns a mutex. Intercept speculative errors
  // instead of copying it. 7.1 also returns the diagnostic to its caller.
  const hook = s.match(
    /func \(c \*Checker\) addDiagnostic\(diagnostic \*ast\.Diagnostic\)( \*ast\.Diagnostic)? \{/,
  );
  if (!hook) throw new Error('Missing diagnostic hook');
  s = insert(
    s,
    hook[0],
    `\n\tif c.tsoverProbe.capture(diagnostic) { return${hook[1] ? ' diagnostic' : ''} }`,
  );
  return insert(
    s,
    '\trightType := c.checkExpressionEx(right, checkMode)\n',
    `\tif result := c.tsoverCheckOperator(left, operatorToken, right, leftType, rightType, checkMode, errorNode); result != nil {
\t\tif result != c.errorType {
\t\t\tc.checkAssignmentOperator(left, operator, right, leftType, result)
\t\t}
\t\treturn result
\t}
\treturn c.checkBuiltinBinaryExpression(left, operatorToken, right, leftType, rightType, checkMode, errorNode, operator)
}

func (c *Checker) checkBuiltinBinaryExpression(left, operatorToken, right *ast.Node, leftType, rightType *Type, checkMode CheckMode, errorNode *ast.Node, operator ast.Kind) *Type {
`,
  );
});

await edit('diagnostics/diagnostics.go', (s) =>
  insert(
    s,
    '\t\tmessage = keyToMessage(key)\n',
    '\t\tif message == nil { message = tsoverKeyToMessage(key) }\n',
  ),
);

await edit('compiler/fileloader.go', (s) =>
  insert(
    s,
    '\tif len(rootFiles) > 0 && compilerOptions.NoLib.IsFalseOrUnknown() {\n',
    `\t\ttsoverLib := loader.pathForLibFile("lib.tsover.d.ts")
\t\tloader.addRootTask(tsoverLib.path, tsoverLib, &FileIncludeReason{kind: fileIncludeKindLibFile${release.defaultLib}})
`,
  ),
);

// Mirror an existing library's entries, including the embed directive and its
// variable as a pair. 7.0 also has a fileInfo table which 7.1 removed.
async function registerLib(file: string, entries = 1) {
  await edit(file, (source) => {
    const pattern = /^\t(?:\/\/go:embed .*scripthost.*\n\t.*scripthost.*|.*scripthost.*)$/gm;
    if (source.match(pattern)?.length !== entries)
      throw new Error(`Unexpected lib entries in ${file}`);
    return source.replace(pattern, (line) => line + '\n' + line.replaceAll('scripthost', 'tsover'));
  });
}
await registerLib(`tsoptions/${release.libMap}`);
await registerLib('compiler/program_test.go');
await registerLib('bundled/libs_generated.go');
await registerLib('bundled/embed_generated.go', release.embedEntries);

// The invalid-lib diagnostic lists every valid choice in the parser baseline.
const libBaseline =
  '../testdata/baselines/reference/tsoptions/commandLineParsing/parseCommandLine/Parse invalid option of library flags.js';
await edit(libBaseline, (s) => insert(s, "'scripthost', ", "'tsover', "), '');

const moduleName = (await readFile(resolve(go, 'go.mod'), 'utf8'))
  .split('\n')[0]
  .replace(/^module /, '');
for (const file of ['checker/tsover.go', 'diagnostics/tsover.go', 'lib.tsover.d.ts']) {
  const contents = await readFile(resolve(root, 'patch', file), 'utf8');
  const target = file.endsWith('.ts') ? 'bundled/libs/' + file : file;
  changes.set(
    resolve(go, 'internal', target),
    contents.replaceAll('github.com/microsoft/TypeScript/tsc/', moduleName + '/'),
  );
}
// A cached compiler is a build input. Refuse unrelated edits instead of
// silently including them in the binary or cleaning someone else's files.
if (!override) {
  const status = await $`git status --porcelain=v1 -z --no-renames --untracked-files=all`
    .cwd(checkout)
    .text();
  for (const entry of status.split('\0')) {
    if (!entry) continue;
    const file = resolve(checkout, entry.slice(3));
    if (!changes.has(file)) throw new Error(`Unexpected change in cached checkout: ${file}`);
  }
}
for (const [path, contents] of changes) await writeFile(path, contents);
console.log(`Patched TypeScript ${version} in ${go}`);
if (!values['patch-only']) {
  await buildPackages(
    go,
    resolve(checkout, 'built/npm'),
    version,
    release.cmd,
    release.commit,
    release.integrity,
    moduleName,
    values.targets,
  );
}
