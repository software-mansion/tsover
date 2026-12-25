/**
 * AST transformation logic
 */

import ts from 'tsover';
import { shouldTransformBinaryExpression } from './type-detection.js';
import { opToRuntimeFn, assignmentOps } from './utils.js';

export interface TransformResult {
  code: string;
  map?: string;
}

export interface TransformOptions {
  checker: ts.TypeChecker;
  sourceFile: ts.SourceFile;
}

// Evaluate the reference before reading its value or evaluating the RHS.
// Keep the RHS in place so await, yield, and short-circuiting retain their scope.
function compoundTarget(
  node: ts.BinaryExpression,
  left: ts.Expression,
  context: ts.TransformationContext,
) {
  const { factory } = context;
  const setup: ts.Expression[] = [];
  function capture(expr: ts.Expression) {
    const temp = factory.createTempVariable(context.hoistVariableDeclaration);
    setup.push(factory.createAssignment(temp, expr));
    return temp;
  }
  while (
    ts.isParenthesizedExpression(left) ||
    ts.isNonNullExpression(left) ||
    ts.isAsExpression(left) ||
    ts.isTypeAssertionExpression(left) ||
    ts.isSatisfiesExpression(left)
  ) {
    left = left.expression;
  }
  if (!ts.isPropertyAccessExpression(left) && !ts.isElementAccessExpression(left)) {
    return { target: left, setup };
  }

  // Parameter defaults can't see body variables. Moving them into the body
  // would also change which bindings they see when names shadow.
  const inDefault = ts.findAncestor(node, (ancestor) =>
    ts.isFunctionLike(ancestor) ? 'quit' : ts.isParameter(ancestor),
  );
  if (inDefault) context.startLexicalEnvironment();
  const receiver =
    left.expression.kind === ts.SyntaxKind.SuperKeyword
      ? left.expression
      : capture(left.expression);
  const target = ts.isPropertyAccessExpression(left)
    ? factory.updatePropertyAccessExpression(left, receiver, left.name)
    : factory.updateElementAccessExpression(left, receiver, capture(left.argumentExpression));
  const locals = inDefault && context.endLexicalEnvironment();
  return { target, setup, locals };
}

export function transformSourceFile(options: TransformOptions): TransformResult {
  const { checker, sourceFile } = options;

  // Create a transformer that visits all binary expressions
  const transformer: ts.TransformerFactory<ts.SourceFile> = (context) => {
    return (file) => {
      function visit(node: ts.Node): ts.Node {
        // Check if this is a binary expression
        if (ts.isBinaryExpression(node)) {
          const runtimeFn = opToRuntimeFn[node.operatorToken.kind as keyof typeof opToRuntimeFn];

          // Check if either operand has operator overloading
          if (runtimeFn && shouldTransformBinaryExpression(node, checker)) {
            const left = ts.visitNode(node.left, visit) as ts.Expression;
            const right = ts.visitNode(node.right, visit) as ts.Expression;
            const compound = assignmentOps.includes(node.operatorToken.kind)
              ? compoundTarget(node, left, context)
              : undefined;
            const callExpression = ts.factory.createCallExpression(
              ts.factory.createIdentifier(`__tsover_${runtimeFn}`),
              undefined, // type arguments
              [compound?.target ?? left, right],
            );
            if (!compound) return callExpression;
            const assignment = ts.factory.createAssignment(compound.target, callExpression);
            const result = compound.setup.length
              ? ts.factory.createParenthesizedExpression(
                  ts.factory.createCommaListExpression([...compound.setup, assignment]),
                )
              : assignment;
            return compound.locals
              ? context.factory.createImmediatelyInvokedArrowFunction([
                  ...compound.locals,
                  context.factory.createReturnStatement(result),
                ])
              : result;
          }
        }

        return ts.visitEachChild(node, visit, context);
      }

      return ts.visitNode(file, visit) as ts.SourceFile;
    };
  };

  // Apply the transformation
  const result = ts.transform(sourceFile, [transformer]);
  const transformedSourceFile = result.transformed[0];

  // Print the transformed code
  const printer = ts.createPrinter({
    newLine: ts.NewLineKind.LineFeed,
  });

  const transformedCode = printer.printFile(transformedSourceFile);
  result.dispose();

  return { code: transformedCode };
}
