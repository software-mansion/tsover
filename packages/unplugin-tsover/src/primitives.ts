import { types as t, type NodePath } from '@babel/core';
import { directiveText } from './directives.js';

type Binding = NonNullable<ReturnType<NodePath['scope']['getBinding']>>;
const MAX_PASSES = 8;
type Kind = 'number' | 'string' | undefined;

export function unwrap(node: t.Node): t.Node {
  while (
    t.isTSAsExpression(node) ||
    t.isTSTypeAssertion(node) ||
    t.isTSNonNullExpression(node) ||
    t.isTSSatisfiesExpression(node) ||
    t.isTSInstantiationExpression(node) ||
    t.isParenthesizedExpression(node)
  )
    node = node.expression;
  return node;
}

// A successful proof must match a fast path that the runtime already takes.
// In particular, BigInt, boolean and string subtraction can dispatch via prototypes.
function arithmetic(op: string, a: Kind, b: Kind): Kind {
  if (!a || !b) return;
  if (op === '+' && (a === 'string' || b === 'string')) return 'string';
  if (a === 'number' && b === 'number') return 'number';
}

export function provePrimitives(
  program: NodePath<t.Program>,
  operators: ReadonlyMap<string, string>,
) {
  const refs = new WeakMap<t.Identifier, Binding>();
  const numbers = new Map<Binding, t.Node[]>();
  const invalid = new Set<Binding>();
  let dynamic = false;
  let gpuDepth = 0;

  // Babel can resolve defaults nested under a TS parameter property or rest
  // pattern to a body declaration. That binding isn't visible until the body.
  // Parameter decorators cannot see any binding of the function they decorate.
  // Resolve both reads and writes in the enclosing scope in those cases.
  function resolve(scope: NodePath['scope'], node: t.Identifier) {
    let binding = scope.getBinding(node.name);
    while (binding) {
      const owner = binding.scope.path.node;
      if (!t.isFunction(owner)) break;
      const start = node.start!;
      const body = owner.body.start!;
      if (
        start >= body ||
        (binding.identifier.start! < body &&
          !owner.params.some(
            (p) =>
              'decorators' in p && p.decorators?.some((d) => d.start! <= start && start < d.end!),
          ))
      )
        break;
      binding = binding.scope.parent?.getBinding(node.name);
    }
    return binding;
  }

  // Collect on the original tree, including writes in closures and disabled
  // scopes. Babel's constantViolations can miss TS-wrapped assignment targets.
  function write(path: NodePath, target: t.Node, value?: t.Node) {
    const node = unwrap(target);
    if (t.isIdentifier(node)) {
      const binding = resolve(path.scope, node);
      if (!binding) return;
      if (!value || gpuDepth) invalid.add(binding);
      else {
        const writes = numbers.get(binding) ?? [];
        writes.push(value);
        numbers.set(binding, writes);
      }
    } else if (t.isRestElement(node)) write(path, node.argument);
    else if (t.isAssignmentPattern(node)) write(path, node.left);
    else if (t.isObjectPattern(node)) {
      for (const p of node.properties) write(path, t.isRestElement(p) ? p : p.value);
    } else if (t.isArrayPattern(node)) {
      for (const e of node.elements) if (e) write(path, e);
    } else if (!t.isMemberExpression(node)) dynamic = true;
  }

  program.traverse({
    BlockStatement: {
      enter({ node }) {
        if (node.directives.some((d) => directiveText(d) === 'use gpu')) gpuDepth++;
      },
      exit({ node }) {
        if (node.directives.some((d) => directiveText(d) === 'use gpu')) gpuDepth--;
      },
    },
    Identifier({ node, scope }) {
      // Also catches direct eval through erased TS instantiation expressions.
      if (node.name === 'eval') dynamic = true;
      const binding = resolve(scope, node);
      if (binding) refs.set(node, binding);
    },
    WithStatement() {
      dynamic = true;
    },
    // Merged namespaces can resolve a bare name to another block's export.
    TSModuleDeclaration(path) {
      if (!path.node.declare) dynamic = true;
    },
    TSEnumDeclaration(path) {
      // Babel never registers enums. Reads in this block resolve to any outer
      // variable of the same name, so that variable cannot be proven.
      write(path, path.node.id);
    },
    TSParameterProperty(path) {
      // Babel may omit the parameter binding entirely. Don't prove a value
      // from an outer variable that the parameter shadows.
      write(path, path.node.parameter);
    },
    VariableDeclarator(path) {
      const { id, init } = path.node;
      if (t.isIdentifier(id) && init) write(path, id, init);
    },
    AssignmentExpression(path) {
      const { left, operator, right } = path.node;
      // For a numeric accumulator the RHS must also stay numeric.
      write(
        path,
        left,
        operator === '=' || operators.has(operator.slice(0, -1)) ? right : undefined,
      );
    },
    ForXStatement(path) {
      if (!t.isVariableDeclaration(path.node.left)) write(path, path.node.left);
    },
    // ++ and -- preserve an already numeric binding.
  });

  for (const binding of numbers.keys()) {
    const { path, identifier } = binding;
    if (
      dynamic ||
      invalid.has(binding) ||
      (binding.kind !== 'const' && binding.kind !== 'let') ||
      !path.isVariableDeclarator() ||
      path.node.id !== identifier ||
      !path.node.init ||
      path.scope.path.isSwitchStatement() ||
      t.isVariableDeclaration(path.parent, { declare: true }) ||
      path.parentPath.parentPath?.isExportNamedDeclaration()
    )
      numbers.delete(binding);
  }

  let memo = new WeakMap<t.Node, Kind>();
  function kind(node: t.Node): Kind {
    if (memo.has(node)) return memo.get(node);
    const result = infer(unwrap(node));
    memo.set(node, result);
    return result;
  }

  function infer(node: t.Node): Kind {
    if (t.isIdentifier(node)) {
      const binding = refs.get(node);
      if (binding && numbers.has(binding)) return 'number';
    }
    if (t.isNumericLiteral(node)) return 'number';
    if (t.isStringLiteral(node) || t.isTemplateLiteral(node)) return 'string';
    if (t.isUnaryExpression(node)) {
      if (node.operator === 'typeof') return 'string';
      if (node.operator === '+') return 'number';
      if ((node.operator === '-' || node.operator === '~') && kind(node.argument) === 'number')
        return 'number';
    }
    if (t.isBinaryExpression(node)) {
      if (node.operator === '>>>') return 'number';
      if (operators.has(node.operator))
        return arithmetic(node.operator, kind(node.left), kind(node.right));
    }
  }

  // Start with possible numeric inductive invariants, then remove any whose
  // initializer or update can violate them. Never use a partial fixed point.
  for (let pass = 0; pass < MAX_PASSES; pass++) {
    const size = numbers.size;
    for (const [binding, writes] of numbers) {
      if (writes.some((value) => kind(value) !== 'number')) numbers.delete(binding);
    }
    memo = new WeakMap();
    if (numbers.size === size) break;
    if (pass === MAX_PASSES - 1) numbers.clear();
  }

  return (op: string, left: t.Node, right: t.Node) =>
    arithmetic(op, kind(left), kind(right)) !== undefined;
}
