import { types as t, type ParserOptions } from '@babel/core';

type Parse = (code: string, options: ParserOptions) => t.File;
type Position = t.SourceLocation['start'];
type ParseError = SyntaxError & { pos: number; loc: Position };
type Token = { type: unknown; start: number; end: number; loc: t.SourceLocation };

const ELLIPSIS = '...';

/**
 * Babel cannot parse a decorated rest parameter, and throws at its ellipsis.
 * Blank that ellipsis in place, parse again and restore the rest element in the
 * AST. Every other location still matches the original source.
 */
export function parseParameterDecorators(code: string, options: ParserOptions, parse: Parse) {
  if (!code.includes('@')) return parse(code, options);
  const errors = new Map<number, ParseError>();
  let source = code;
  let ast: t.File | undefined;
  while (!ast) {
    try {
      ast = parse(source, errors.size ? { ...options, tokens: true } : options);
    } catch (e) {
      const error = e as ParseError;
      if (!source.startsWith(ELLIPSIS, error.pos)) throw error;
      errors.set(error.pos, error);
      source = source.slice(0, error.pos) + '   ' + source.slice(error.pos + ELLIPSIS.length);
    }
  }

  // Comments are the only tokens with a string type.
  const tokens = errors.size
    ? (ast.tokens as Token[]).filter((token) => typeof token.type !== 'string')
    : [];
  t.traverseFast(ast, (node) => {
    // TypeScript allows parameter decorators only in class methods with a body.
    if (!t.isClassMethod(node) && !t.isClassPrivateMethod(node)) return;
    if (errors.size) restoreRest(node);
    // Babel drops decorators from typed defaults when printing and skips
    // decorators on rest and array patterns during traversal. A TS parameter
    // property without modifiers visits both pieces and prints the same syntax.
    for (const [i, param] of node.params.entries()) {
      if (
        t.isAssignmentPattern(param) &&
        'decorators' in param.left &&
        param.left.decorators?.length
      ) {
        param.decorators = param.left.decorators;
        param.left.decorators = null;
      } else if ((t.isRestElement(param) || t.isArrayPattern(param)) && param.decorators?.length) {
        const decorators = param.decorators;
        param.decorators = null;
        const first = decorators[0];
        const wrapper = { type: 'TSParameterProperty', decorators, parameter: param };
        node.params[i] = locate(
          wrapper as unknown as t.TSParameterProperty,
          first.start!,
          first.loc!.start,
          param.end!,
          param.loc!.end,
        );
      }
    }
  });
  // Anything left was not a valid rest parameter. Report the original error.
  for (const error of errors.values()) throw error;
  return ast;

  function restoreRest(node: t.ClassMethod | t.ClassPrivateMethod) {
    const param = node.params.at(-1);
    if (!t.isIdentifier(param) && !t.isArrayPattern(param) && !t.isObjectPattern(param)) return;
    const { decorators, typeAnnotation } = param;
    if (!decorators?.length || param.optional || node.kind === 'set') return;
    // Babel's own check for a comma after a rest element was bypassed.
    const next = tokens.find((token) => token.start >= param.end!)!;
    if (source[next.start] !== ')') return;
    for (const [pos, { loc }] of errors) {
      if (pos < decorators.at(-1)!.end! || pos >= param.start!) continue;
      errors.delete(pos);
      const end = param.loc!.end;
      const rest = locate(t.restElement(param), pos, loc, param.end!, end);
      rest.typeAnnotation = typeAnnotation;
      param.decorators = param.typeAnnotation = null;
      if (typeAnnotation) {
        const last = tokens[tokens.findIndex((token) => token.start >= typeAnnotation.start!) - 1];
        locate(param, param.start!, param.loc!.start, last.end, last.loc.end);
      }
      rest.decorators = decorators;
      node.params[node.params.length - 1] = rest;
      return;
    }
  }
}

function locate<T extends t.Node>(
  node: T,
  start: number,
  startLoc: Position,
  end: number,
  endLoc: Position,
) {
  return Object.assign(node, { start, end, loc: { ...node.loc, start: startLoc, end: endLoc } });
}
