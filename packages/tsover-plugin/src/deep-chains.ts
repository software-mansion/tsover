import { types as t } from '@babel/core';

// Babel's parser reads a left-associated chain of binary expressions with a
// loop, but its traversal, fast traversal and printer recurse once per
// operator. A generated chain of a few thousand operators therefore overflows
// the call stack. Lowering a chain into one const binding per step inside an
// arrow IIFE keeps the exact grouping and evaluation order while bounding the
// expression depth Babel has to walk and print.
export const DEEP_CHAIN_LIMIT = 200;

const OPERATOR = /(?:\*\*|<<|>>>|>>|&&|\|\||\?\?|[+\-*/%&|^]|\b(?:in|instanceof)\b)/g;

/** Cheap guard: a chain needs at least DEEP_CHAIN_LIMIT operator tokens. */
export function mayHaveDeepChain(code: string) {
  return (code.match(OPERATOR)?.length ?? 0) >= DEEP_CHAIN_LIMIT;
}

interface Site {
  node: t.BinaryExpression;
  // The object or array that owns the node, and the key/offset that holds it.
  container: any;
  key: string | number;
}

function hasDecoratedParameter(param: t.Node): boolean {
  if (
    'decorators' in param &&
    (param as t.Node & { decorators?: unknown[] | null }).decorators?.length
  )
    return true;
  if (t.isTSParameterProperty(param)) return hasDecoratedParameter(param.parameter);
  if (t.isAssignmentPattern(param)) return hasDecoratedParameter(param.left);
  if (t.isRestElement(param)) return hasDecoratedParameter(param.argument);
  return false;
}

// await and yield cannot move into a synchronous arrow body; such chains keep
// the upstream path and are reported by the caller if Babel still overflows.
const AWAIT_OR_YIELD = /(?:^|[^\w$])(?:await|yield)(?:[^\w$]|$)/;

/**
 * Replace every left-deep binary chain deeper than DEEP_CHAIN_LIMIT in `ast`
 * with an arrow IIFE that binds each step to a const. Mutates the tree.
 * `parameterDecorators` tells the caller the AST needs the parameter-decorator
 * parser pass, so it must not be fed straight to transformFromAstSync.
 */
export function lowerDeepChains(ast: t.File, code: string) {
  const sites: Site[] = [];
  let parameterDecorators = false;
  interface Frame {
    node: t.Node;
    container: any;
    key: string | number;
    parent: t.Node | null;
  }
  const stack: Frame[] = [{ node: ast, container: ast, key: 'program', parent: null }];
  while (stack.length) {
    const { node, container, key, parent } = stack.pop()!;
    if (t.isBinaryExpression(node)) {
      const inLeftSpine = parent !== null && t.isBinaryExpression(parent) && parent.left === node;
      if (!inLeftSpine) {
        let depth = 0;
        for (let cur: t.Node = node; t.isBinaryExpression(cur); cur = cur.left) depth++;
        if (depth >= DEEP_CHAIN_LIMIT) sites.push({ node, container, key });
      }
    } else if (
      (t.isClassMethod(node) || t.isClassPrivateMethod(node)) &&
      node.params.some(hasDecoratedParameter)
    ) {
      parameterDecorators = true;
    }
    const keys = t.VISITOR_KEYS[node.type];
    if (!keys) continue;
    for (const childKey of keys) {
      const child = (node as any)[childKey];
      if (Array.isArray(child)) {
        for (let i = 0; i < child.length; i++)
          if (t.isNode(child[i]))
            stack.push({ node: child[i], container: child, key: i, parent: node });
      } else if (t.isNode(child)) {
        stack.push({ node: child, container: node, key: childKey, parent: node });
      }
    }
  }

  let yielded = false;
  let lowered = false;
  let prefix = '_tsover_deep';
  while (code.includes(prefix)) prefix += '_';
  // Inner sites may sit in the right operands of an outer chain. Nodes are
  // moved, not cloned, so their containers stay valid; process inner first.
  sites.sort((a, b) => (b.node.start ?? 0) - (a.node.start ?? 0));
  for (const site of sites) {
    const { node } = site;
    if (typeof node.start !== 'number' || typeof node.end !== 'number') continue;
    if (AWAIT_OR_YIELD.test(code.slice(node.start, node.end))) {
      yielded = true;
      continue;
    }
    const spine: t.BinaryExpression[] = [];
    for (let cur: t.Node = node; t.isBinaryExpression(cur); cur = cur.left) spine.push(cur);
    spine.reverse();
    const statements: t.Statement[] = [];
    let previous: t.Identifier | null = null;
    spine.forEach((step, index) => {
      const local = t.identifier(`${prefix}${index}`);
      const left = previous ? t.cloneNode(previous) : step.left;
      statements.push(
        t.variableDeclaration('const', [
          t.variableDeclarator(local, t.binaryExpression(step.operator, left, step.right)),
        ]),
      );
      previous = local;
    });
    statements.push(t.returnStatement(t.cloneNode(previous!)));
    const replacement = t.callExpression(
      t.arrowFunctionExpression([], t.blockStatement(statements)),
      [],
    );
    // Keep comments (for example a purity annotation) attached to the chain.
    replacement.leadingComments = node.leadingComments;
    replacement.trailingComments = node.trailingComments;
    site.container[site.key] = replacement;
    lowered = true;
  }
  return { lowered, parameterDecorators, yielded };
}
