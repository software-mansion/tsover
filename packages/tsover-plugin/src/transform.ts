import {
  parseSync,
  transformFromAstSync,
  transformSync,
  types as t,
  type NodePath,
  type ParserOptions,
  type PluginObj,
} from '@babel/core';
import { lowerDeepChains, mayHaveDeepChain } from './deep-chains.js';
import { directiveText } from './directives.js';
import { provePrimitives, unwrap } from './primitives.js';
import { parseParameterDecorators } from './parameter-decorators.js';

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
      if (directiveText(directive) === 'use gpu') return false;
      if (directiveText(directive) === 'use tsover') active = true;
    }
  }
  return active;
}

const PURE = /[@#]__PURE__/;
const PURE_ALL = /[@#]__PURE__/g;
// Babel shares one comment object between neighboring nodes. Marking its value
// hides every reference to it when printing.
const REMOVED = '\0removed';

// Babel attaches a leading purity annotation to the outermost node or statement
// that starts at the binary expression. Keep it on the original call, never on
// the new dispatch.
function preservePurity(path: NodePath<t.BinaryExpression>) {
  if (!helpers.has(path.node.operator) || !enabled(path)) return;
  let owner: NodePath = path;
  let parenthesized = false;
  while (!owner.node.leadingComments?.some((c) => PURE.test(c.value))) {
    const { parentPath: parent, node, key } = owner;
    const parenStart = node.extra?.parenStart as number | undefined;
    parenthesized ||= parenStart !== undefined;
    if (
      !parent ||
      owner.isStatement() ||
      (!parent.isExpressionStatement() && parent.node.start !== (parenStart ?? node.start)) ||
      // Here the annotation already belongs to an enclosing call.
      key === 'callee'
    )
      return;
    owner = parent;
  }
  for (const comment of owner.node.leadingComments!) {
    const rest = comment.value.replace(PURE_ALL, '');
    if (rest !== comment.value) comment.value = rest.trim() ? rest : REMOVED;
  }
  if (parenthesized || owner.node.extra?.parenthesized) return;
  let target: t.Node = path.node;
  while (t.isBinaryExpression(target) && !target.extra?.parenthesized) target = unwrap(target.left);
  if (t.isCallExpression(target) || t.isNewExpression(target))
    t.addComment(target, 'leading', ' @__PURE__ ');
}

function compound(path: NodePath<t.AssignmentExpression>, helper: t.Identifier) {
  const left = unwrap(path.node.left);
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
        (p.parentPath.isClassProperty() ||
          p.parentPath.isClassPrivateProperty() ||
          p.parentPath.isClassAccessorProperty())),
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

function hasRuntimeImport(program: NodePath<t.Program>) {
  for (const statement of program.node.body) {
    if (
      !t.isImportDeclaration(statement) ||
      statement.source.value !== 'tsover-runtime' ||
      statement.importKind === 'type'
    )
      continue;
    if (!statement.specifiers.length) return true;
    // A previous pass can leave both native arithmetic and helper calls.
    // Unused value imports alone can be erased by the TS transform.
    for (const specifier of statement.specifiers) {
      if (!t.isImportSpecifier(specifier) || specifier.importKind === 'type') continue;
      const binding = program.scope.getBinding(specifier.local.name);
      if (
        binding?.referencePaths.some((p) => p.key === 'callee' && p.parentPath?.isCallExpression())
      )
        return true;
    }
  }
  return false;
}

/** Transform the supplied module, including in-memory edits from other plugins. */
export function transform(code: string, id: string) {
  // A backslash can start an escape anywhere in a directive.
  if (!code.includes('use tsover') && !/['"][a-z ]{0,9}\\/.test(code)) return null;
  const imports = new Map<string, t.Identifier>();
  let native: ReturnType<typeof provePrimitives>;
  let used = false;
  let changed = false;
  function helper(path: Operation, op: string) {
    const name = helpers.get(op);
    if (!name || !enabled(path)) return;
    used = true;
    if (native(op, path.node.left, path.node.right)) return;
    if (!imports.has(name))
      imports.set(name, path.scope.getProgramParent().generateUidIdentifier('tsover_' + name));
    return t.cloneNode(imports.get(name)!);
  }
  const plugin: PluginObj & { parserOverride: typeof parseParameterDecorators } = {
    parserOverride: parseParameterDecorators,
    pre({ ast }) {
      // The standard parser preserves the parameter decorator AST when
      // recovering from this specific error. Reject all other parse errors.
      const { errors } = ast as t.File & { errors?: Array<SyntaxError & { reasonCode: string }> };
      for (const error of errors ?? []) {
        if (error.reasonCode !== 'UnsupportedParameterDecorator') throw error;
      }
    },
    visitor: {
      // Printing a module can also touch expressions outside the directive.
      // Babel otherwise emits invalid TS such as `x as number++` and `<<T>`.
      UpdateExpression({ node }) {
        if (t.isTSAsExpression(node.argument) || t.isTSSatisfiesExpression(node.argument))
          node.argument = t.parenthesizedExpression(node.argument);
      },
      TSTypeAssertion({ node }) {
        if (t.isTSFunctionType(node.typeAnnotation) && node.typeAnnotation.typeParameters)
          node.typeAnnotation = t.tsParenthesizedType(node.typeAnnotation);
      },
      BinaryExpression: {
        enter: preservePurity,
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
        enter(path) {
          native = provePrimitives(path, helpers);
        },
        exit(path) {
          if (!used) return;
          // Even a fully optimized module still installs Symbol.operatorPlus
          // and the legacy helpers. A bare import survives TS import elision.
          if (!imports.size && hasRuntimeImport(path)) return;
          changed = true;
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
  const options = (decorators: 'decorators-legacy' | 'decorators') => ({
    filename: id,
    sourceFileName: id,
    sourceMaps: true,
    configFile: false,
    babelrc: false,
    shouldPrintComment: (value: string) => value !== REMOVED,
    parserOpts: {
      errorRecovery: decorators === 'decorators',
      plugins: [
        'typescript',
        decorators,
        'decoratorAutoAccessors',
        'deferredImportEvaluation',
        ...(/\.[jt]sx$/.test(id) ? ['jsx' as const] : []),
      ] as NonNullable<ParserOptions['plugins']>,
    },
  });
  const parse = (decorators: 'decorators-legacy' | 'decorators') => {
    const transformOptions = options(decorators);
    if (mayHaveDeepChain(code)) {
      let ast: t.File | null | undefined;
      try {
        ast = parseSync(code, {
          filename: id,
          configFile: false,
          babelrc: false,
          parserOpts: transformOptions.parserOpts,
        });
      } catch {
        // The parameter-decorator override or the decorator fallback may
        // handle syntax the plain parser rejects; use the upstream path.
        ast = undefined;
      }
      if (ast) {
        const { lowered, parameterDecorators } = lowerDeepChains(ast, code);
        if (lowered && !parameterDecorators)
          return transformFromAstSync(ast, code, { ...transformOptions, plugins: [plugin] });
      }
    }
    return transformSync(code, { ...transformOptions, plugins: [plugin] });
  };
  // Babel's traversal, fast traversal and printer all recurse per operator.
  // When a chain cannot be lowered (for example one holding await/yield), a
  // stack overflow must still name the module and say how to avoid it.
  const tooDeep = (error: RangeError) =>
    new Error(
      `[tsover] Cannot transform ${id}: the module nests expressions too deeply for Babel to traverse. Split the deeply nested expression (for example a long arithmetic chain) into smaller statements with intermediate bindings.`,
      { cause: error },
    );
  let result;
  try {
    // Parameter decorators require legacy parsing. Standard decorators can
    // also appear after export, which the legacy parser rejects.
    result = parse('decorators-legacy');
  } catch (error) {
    if (error instanceof RangeError && /call stack/i.test(error.message)) throw tooDeep(error);
    if (!code.includes('@') || (error as { code?: string }).code !== 'BABEL_PARSE_ERROR')
      throw error;
    try {
      result = parse('decorators');
    } catch (retryError) {
      if (retryError instanceof RangeError && /call stack/i.test(retryError.message))
        throw tooDeep(retryError);
      throw retryError;
    }
  }
  return changed && result?.code ? { code: result.code, map: result.map } : null;
}
