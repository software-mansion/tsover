import { transformSync, types as t, type NodePath, type PluginObj } from '@babel/core';

const helpers = new Map([
  ['+', 'add'],
  ['-', 'sub'],
  ['*', 'mul'],
  ['/', 'div'],
  ['%', 'mod'],
  ['**', 'pow'],
]);

type Operation = NodePath<t.BinaryExpression> | NodePath<t.AssignmentExpression>;

function enabled(path: Operation) {
  let active = false;
  for (let parent: NodePath | null = path.parentPath; parent; parent = parent.parentPath) {
    // Enum constants must remain statically evaluable by the next transform.
    if (parent.isTSEnumDeclaration()) return false;
    const body = parent.isProgram() ? parent.node : parent.isFunction() ? parent.node.body : null;
    if (!t.isBlockStatement(body) && !t.isProgram(body)) continue;
    for (const directive of body.directives) {
      if (directive.value.value === 'use gpu') return false;
      if (directive.value.value === 'use tsover') active = true;
    }
  }
  return active;
}

function compound(path: NodePath<t.AssignmentExpression>, helper: t.Identifier) {
  let left: t.Node = path.node.left;
  while (
    t.isTSAsExpression(left) ||
    t.isTSTypeAssertion(left) ||
    t.isTSNonNullExpression(left) ||
    t.isTSSatisfiesExpression(left)
  ) {
    left = left.expression;
  }
  const assign = (target: t.Identifier | t.MemberExpression) =>
    t.assignmentExpression(
      '=',
      target,
      t.callExpression(helper, [t.cloneNode(target), path.node.right]),
    );
  if (t.isIdentifier(left)) return assign(left);
  if (!t.isMemberExpression(left))
    throw path.buildCodeFrameError('Unsupported compound assignment target');

  // Capture the reference once, before the read and RHS. In a function body
  // keep await and yield in place. Defaults cannot see body declarations.
  const scope = path.scope.getFunctionParent() ?? path.scope.getProgramParent();
  // A computed key in a field initializer can construct another instance
  // before the first write. Each instance needs its own temporaries.
  const initializer = path.find(
    (p) =>
      p.parentPath === scope.path ||
      (p.key === 'value' &&
        p.parentPath !== null &&
        (p.parentPath.isClassProperty() || p.parentPath.isClassPrivateProperty())),
  );
  const temps: t.Identifier[] = [];
  const values: t.Expression[] = [];
  function capture(value: t.Expression) {
    const temp = scope.generateUidIdentifier('ref');
    temps.push(temp);
    values.push(value);
    return t.cloneNode(temp);
  }
  const receiver = t.isSuper(left.object) ? left.object : capture(left.object);
  const key =
    left.computed && !t.isPrivateName(left.property) ? capture(left.property) : left.property;
  const result = assign(t.memberExpression(receiver, key, left.computed));
  if (!temps.length) return result;
  if (initializer?.listKey === 'params' || initializer?.key === 'value')
    return t.callExpression(t.arrowFunctionExpression(temps, result), values);
  for (const id of temps) scope.push({ id: t.cloneNode(id) });
  return t.sequenceExpression([
    ...temps.map((id, i) => t.assignmentExpression('=', id, values[i])),
    result,
  ]);
}

/** Transform the supplied module, including in-memory edits from other plugins. */
export function transform(code: string, id: string) {
  if (!code.includes('use tsover')) return null;
  const imports = new Map<string, t.Identifier>();
  function helper(path: Operation, op: string) {
    const name = helpers.get(op);
    if (!name || !enabled(path)) return;
    if (!imports.has(name))
      imports.set(name, path.scope.getProgramParent().generateUidIdentifier('tsover_' + name));
    return t.cloneNode(imports.get(name)!);
  }
  const plugin: PluginObj = {
    visitor: {
      BinaryExpression: {
        exit(path) {
          const { operator, left, right } = path.node;
          const fn = helper(path, operator);
          if (fn && !t.isPrivateName(left)) path.replaceWith(t.callExpression(fn, [left, right]));
        },
      },
      AssignmentExpression: {
        exit(path) {
          const fn = helper(path, path.node.operator.slice(0, -1));
          if (fn) path.replaceWith(compound(path, fn));
        },
      },
      Program: {
        exit(path) {
          if (!imports.size) return;
          const specifiers = Array.from(imports, ([name, local]) =>
            t.importSpecifier(local, t.identifier('__tsover_' + name)),
          );
          path.unshiftContainer(
            'body',
            t.importDeclaration(specifiers, t.stringLiteral('tsover-runtime')),
          );
        },
      },
    },
  };
  const result = transformSync(code, {
    filename: id,
    sourceFileName: id,
    sourceMaps: true,
    configFile: false,
    babelrc: false,
    parserOpts: {
      plugins: [
        'typescript',
        'decorators-legacy',
        ...(/\.[jt]sx$/.test(id) ? ['jsx' as const] : []),
      ],
    },
    plugins: [plugin],
  });
  return imports.size && result?.code ? { code: result.code, map: result.map } : null;
}
