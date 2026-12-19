/**
 * Runtime library for TypeScript operator overloading polyfill
 */

// Extend the global Symbol interface to include operators
// This should already be provided by tsover for projects
// that use it, but for projects that support tsover (rather than
// depend on it) benefit from this duplication.
declare global {
  interface SymbolConstructor {
    readonly deferOperation: unique symbol;

    // binary operations
    readonly operatorPlus: unique symbol;
    readonly operatorMinus: unique symbol;
    readonly operatorStar: unique symbol;
    readonly operatorSlash: unique symbol;
    readonly operatorStarStar: unique symbol;
    readonly operatorPercent: unique symbol;
    readonly operatorEqEq: unique symbol;

    // unary operations
    readonly operatorPrePlusPlus: unique symbol;
    readonly operatorPreMinusMinus: unique symbol;
    readonly operatorPostPlusPlus: unique symbol;
    readonly operatorPostMinusMinus: unique symbol;
    readonly operatorPreMinus: unique symbol;
  }
}

/**
 * `true` if the user uses the `tsover` Language Server, `false` if the user is using the
 * standard TypeScript Language Server or has opted out via `tsover-runtime/disable`.
 */
export type TsoverEnabled = typeof globalThis extends {
  __tsover__disabled: true;
}
  ? false
  : typeof globalThis extends { __tsover__enabled: true }
    ? true
    : false;

function polyfillSymbol(name: string): void {
  // Polyfill the symbol if it doesn't exist
  if (typeof (Symbol as any)[name] === 'undefined') {
    Object.defineProperty(Symbol, name, {
      value: Symbol.for(`Symbol.${name}`),
      writable: false,
      enumerable: false,
      configurable: false,
    });
  }
}

type WithBinOp<T extends symbol> = {
  [Key in T]: (a: unknown, b: unknown) => unknown;
};

/**
 * Checks if a value has the [T] property
 */
function hasOperator<T extends symbol>(value: unknown, operator: T): value is WithBinOp<T> {
  return typeof (value as Record<symbol, unknown>)?.[operator] === 'function';
}

function binOp<T extends symbol>(
  a: unknown,
  b: unknown,
  opSymbol: T,
  fallback: (a: never, b: never) => unknown,
): unknown {
  let result: unknown = Operator.deferOperation;
  // Check if left operand has operator overloading
  if (hasOperator(a, opSymbol)) {
    result = a[opSymbol](a, b);
  }

  // Check if right operand has operator overloading
  if (result === Operator.deferOperation && hasOperator(b, opSymbol)) {
    result = b[opSymbol](a, b);
  }

  if (result === Operator.deferOperation) {
    // Fall back to standard JavaScript + operator
    return fallback(a as never, b as never);
  }

  return result;
}

// The helpers below are what tsover rewrites operators into: inside a
// `'use tsover'` scope, `a + b` becomes `__tsover_add(a, b)`, and the rewritten
// file imports the helpers it calls by name (or requires them, in CommonJS).
// The same functions are also installed as globals of these names, for code
// rewritten by older tools, which call them without importing them: see the
// end of this file.

const normalAdd = (a: number, b: number) => a + b;

/**
 * Performs the + operation with support for operator overloading
 * If either operand has Symbol.operatorPlus, uses that operator
 * Otherwise falls back to standard JavaScript + behavior
 */
export function __tsover_add(a: any, b: any): any {
  // Fast paths for numerics or strings
  if (
    (typeof a === 'number' || typeof a === 'string') &&
    (typeof b === 'number' || typeof b === 'string')
  ) {
    // The types here don't matter, we let JS handle it as it would
    return (a as number) + (b as number);
  }

  return binOp(a, b, Operator.plus, normalAdd);
}

const normalSub = (a: number, b: number) => a - b;

/**
 * Performs the - operation with support for operator overloading
 * If either operand has Symbol.operatorMinus, uses that operator
 * Otherwise falls back to standard JavaScript - behavior
 */
export function __tsover_sub(a: any, b: any): any {
  // Fast paths for numerics
  if (typeof a === 'number' && typeof b === 'number') {
    return a - b;
  }

  return binOp(a, b, Operator.minus, normalSub);
}

const normalMul = (a: number, b: number) => a * b;

/**
 * Performs the * operation with support for operator overloading
 * If either operand has Symbol.operatorStar, uses that operator
 * Otherwise falls back to standard JavaScript * behavior
 */
export function __tsover_mul(a: any, b: any): any {
  // Fast paths for numerics
  if (typeof a === 'number' && typeof b === 'number') {
    return a * b;
  }

  return binOp(a, b, Operator.star, normalMul);
}

const normalDiv = (a: number, b: number) => a / b;

/**
 * Performs the / operation with support for operator overloading
 * If either operand has Symbol.operatorSlash, uses that operator
 * Otherwise falls back to standard JavaScript / behavior
 */
export function __tsover_div(a: any, b: any): any {
  // Fast paths for numerics
  if (typeof a === 'number' && typeof b === 'number') {
    return a / b;
  }

  return binOp(a, b, Operator.slash, normalDiv);
}

const normalPow = (a: number, b: number) => a ** b;

/**
 * Performs the ** operation with support for operator overloading
 * If either operand has Symbol.operatorStarStar, uses that operator
 * Otherwise falls back to standard JavaScript ** behavior
 */
export function __tsover_pow(a: any, b: any): any {
  // Fast paths for numerics
  if (typeof a === 'number' && typeof b === 'number') {
    return a ** b;
  }

  return binOp(a, b, Operator.starStar, normalPow);
}

const normalMod = (a: number, b: number) => a % b;

/**
 * Performs the % operation with support for operator overloading
 * If either operand has Symbol.operatorPercent, uses that operator
 * Otherwise falls back to standard JavaScript % behavior
 */
export function __tsover_mod(a: any, b: any): any {
  // Fast paths for numerics
  if (typeof a === 'number' && typeof b === 'number') {
    return a % b;
  }

  return binOp(a, b, Operator.percent, normalMod);
}

export const Operator = /* @__PURE__ */ (() => {
  polyfillSymbol('deferOperation');

  polyfillSymbol('operatorPlus');
  polyfillSymbol('operatorMinus');
  polyfillSymbol('operatorStar');
  polyfillSymbol('operatorSlash');
  polyfillSymbol('operatorStarStar');
  polyfillSymbol('operatorPercent');
  polyfillSymbol('operatorEqEq');

  polyfillSymbol('operatorPrePlusPlus');
  polyfillSymbol('operatorPreMinusMinus');
  polyfillSymbol('operatorPostPlusPlus');
  polyfillSymbol('operatorPostMinusMinus');
  polyfillSymbol('operatorPreMinus');

  return {
    deferOperation: Symbol.deferOperation,
    plus: Symbol.operatorPlus,
    minus: Symbol.operatorMinus,
    star: Symbol.operatorStar,
    slash: Symbol.operatorSlash,
    starStar: Symbol.operatorStarStar,
    percent: Symbol.operatorPercent,
    eqEq: Symbol.operatorEqEq,

    prePlusPlus: Symbol.operatorPrePlusPlus,
    preMinusMinus: Symbol.operatorPreMinusMinus,
    postPlusPlus: Symbol.operatorPostPlusPlus,
    postMinusMinus: Symbol.operatorPostMinusMinus,
    preMinus: Symbol.operatorPreMinus,
  } as const;
})();

// Installed by a statement of the module rather than by the initializer of
// `Operator`, which is marked pure: a bundler removes a pure initializer
// whose value nothing reads, and code compiled by older tools reaches the
// helpers only through these globals, after importing this package for its
// side effects alone.
(globalThis as any).__tsover_add = __tsover_add;
(globalThis as any).__tsover_sub = __tsover_sub;
(globalThis as any).__tsover_mul = __tsover_mul;
(globalThis as any).__tsover_div = __tsover_div;
(globalThis as any).__tsover_pow = __tsover_pow;
(globalThis as any).__tsover_mod = __tsover_mod;
