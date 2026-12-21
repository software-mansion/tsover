import { it, expect } from 'vitest';
import * as path from 'node:path';
import ts from 'tsover';

const FIXTURES = path.resolve(__dirname, 'fixtures');

interface Compiled {
  checker: ts.TypeChecker;
  diagnostics: readonly ts.Diagnostic[];
  exprFile: ts.SourceFile;
  binaryExpr: ts.BinaryExpression;
}

function compileFixture(fixtureDir: string): Compiled {
  const configPath = path.join(fixtureDir, 'tsconfig.json');
  const configFile = ts.readConfigFile(configPath, ts.sys.readFile);
  if (configFile.error) {
    throw new Error(ts.flattenDiagnosticMessageText(configFile.error.messageText, '\n'));
  }
  const parsed = ts.parseJsonConfigFileContent(configFile.config, ts.sys, fixtureDir);
  if (parsed.errors.length > 0) {
    throw new Error(
      parsed.errors.map((d) => ts.flattenDiagnosticMessageText(d.messageText, '\n')).join('\n'),
    );
  }

  const program = ts.createProgram(parsed.fileNames, parsed.options);
  const checker = program.getTypeChecker();
  const diagnostics = ts.getPreEmitDiagnostics(program);

  const exprPath = path.join(fixtureDir, 'expr.ts');
  const exprFile = program.getSourceFile(exprPath);
  if (!exprFile) {
    throw new Error(`Could not load source file: ${exprPath}`);
  }

  let binaryExpr: ts.BinaryExpression | undefined;
  function visit(node: ts.Node): void {
    if (
      !binaryExpr &&
      ts.isBinaryExpression(node) &&
      node.operatorToken.kind === ts.SyntaxKind.PlusToken
    ) {
      binaryExpr = node;
      return;
    }
    ts.forEachChild(node, visit);
  }
  visit(exprFile);
  if (!binaryExpr) {
    throw new Error(`Could not find a + BinaryExpression in ${exprPath}`);
  }

  return { checker, diagnostics, exprFile, binaryExpr };
}

it.each([
  ['disable-active', [2365]],
  ['disable-inactive', []],
  ['no-directive', [2365]],
  ['no-directive-primitive-intersection', []],
  ['no-directive-primitive-intersection-mixed', [2365]],
] as const)('uses only native diagnostics for %s', (fixture, expected) => {
  const { checker, binaryExpr, diagnostics, exprFile } = compileFixture(
    path.join(FIXTURES, fixture),
  );
  expect(diagnostics.filter((d) => d.file === exprFile).map((d) => d.code)).toEqual(expected);
  const type = (node: ts.Node) => checker.typeToString(checker.getTypeAtLocation(node));
  if (fixture === 'disable-inactive') expect(type(binaryExpr)).toBe('Vec2f');
  if (fixture === 'disable-active') expect(type(binaryExpr)).not.toBe('Vec2f');
  if (fixture.startsWith('no-directive-primitive-intersection')) {
    expect(type(binaryExpr.left)).toBe('T & number');
    if (fixture.endsWith('mixed')) expect(type(binaryExpr.right)).toBe('T');
  }
  expect(
    checker.__tsover__couldHaveOverloadedOperators(
      binaryExpr.left,
      binaryExpr.operatorToken.kind,
      binaryExpr.right,
      checker.getTypeAtLocation(binaryExpr.left),
      checker.getTypeAtLocation(binaryExpr.right),
    ),
  ).toBe(fixture === 'disable-inactive');
});
