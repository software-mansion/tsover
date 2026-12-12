// tsover operator helper: a type-level mirror of the patched checker.

// Overloaded operands first, so a branded `number & { [op]: ... }` keeps its overload.
export function binary<O extends Operator, L extends HasOperator<O>, R>(
  op: O & CheckOperands<O, L, R>,
  l: L,
  r: R,
): Result<O, L, R>;
export function binary<O extends Operator, L, R extends HasOperator<O>>(
  op: O & CheckOperands<O, L, R>,
  l: L,
  r: R,
): Result<O, L, R>;

// For a type parameter such as T extends Vec the conditional search can
// remain deferred. Infer a concrete method result from the constraint.
// NoInfer prevents the method from widening the supplied operand types.
export function binary<O extends Operator, L, R, T>(
  op: O & (unknown extends T ? never : Defers<T> extends true ? never : unknown),
  l: L & HasOperator<O> & { [P in OperatorSymbols[O]]: (l: NoInfer<L>, r: NoInfer<R>) => T },
  r: R,
): T;

// Plain primitives (also generic ones like `T extends number`) skip the type-level search.
export function binary(op: Operator, l: number, r: number): number;
export function binary(op: Operator, l: bigint, r: bigint): bigint;
export function binary(op: '+', l: string, r: StringOperand): string;
export function binary(op: '+', l: StringOperand, r: string): string;

// Unions mixing overloads and primitives, and invalid operands.
export function binary<O extends Operator, L, R>(
  op: O & CheckOperands<O, L, R>,
  l: L,
  r: R,
): Result<O, L, R>;
type Operator = '+' | '-' | '*' | '/' | '%' | '**';
type StringOperand = string | number | bigint | boolean | object | null | undefined;
type SymbolFor<N> = N extends keyof SymbolConstructor ? SymbolConstructor[N] : never;
type OperatorSymbols = {
  '+': SymbolFor<'operatorPlus'>;
  '-': SymbolFor<'operatorMinus'>;
  '*': SymbolFor<'operatorStar'>;
  '/': SymbolFor<'operatorSlash'>;
  '%': SymbolFor<'operatorPercent'>;
  '**': SymbolFor<'operatorStarStar'>;
};

// Only `any` matches this when the operator symbol is not declared (no tsover-runtime).
type HasOperator<O extends Operator> = [OperatorSymbols[O]] extends [never]
  ? { readonly missingOperator: unique symbol }
  : { readonly [P in OperatorSymbols[O]]: unknown };
type IsAny<T> = 0 extends 1 & T ? true : false;

// Wrap successes in [T] to distinguish an `any` result from an error.
// Unmatched operator calls fail on `op` with this type in the message.
interface InvalidOperands<O, L, R> {
  'tsover: operator cannot be applied to types': [O, L, R];
}

// Reject the whole operation if even one pair of union members fails.
type CheckOperands<O, L, R> = [Extract<Evaluate<O, L, R>, InvalidOperands<any, any, any>>] extends [
  never,
]
  ? unknown
  : InvalidOperands<O, L, R>;
type Result<O, L, R> = Unwrap<Evaluate<O, L, R>>;
type Unwrap<X> = X extends [infer T] ? T : never;
type Evaluate<O, L, R> = O extends Operator
  ? L extends unknown
    ? R extends unknown
      ? OrBuiltin<FromLeft<OperatorSymbols[O], L, R>, Builtin<O, L, R>>
      : never
    : never
  : never;
type OrBuiltin<X, D> = X extends [unknown] ? X : D;

// Try the left operand's signatures first. Try the right when the left has
// none or returns Symbol.deferOperation. A non-matching left skips the right.
type FromLeft<K extends PropertyKey, L, R> =
  Signatures<Method<L, K>> extends infer S
    ? S extends []
      ? FromRight<K, L, R>
      : Match<S, L, R> extends [infer T]
        ? Defers<T> extends true
          ? FromRight<K, L, R>
          : [T]
        : []
    : never;
type FromRight<K extends PropertyKey, L, R> =
  Match<Signatures<Method<R, K>>, L, R> extends [infer T]
    ? Defers<T> extends true
      ? []
      : [T]
    : [];
type Method<T, K extends PropertyKey> =
  IsAny<T> extends true ? never : T extends { readonly [P in K]: infer F } ? F : never;
type Defers<T> = [SymbolFor<'deferOperation'>] extends [never]
  ? false
  : [T] extends [SymbolFor<'deferOperation'>]
    ? [SymbolFor<'deferOperation'>] extends [T]
      ? true
      : false
    : false;

// TypeScript repeats the first signature when a method has fewer than
// eight overloads. Match the first applicable signature in declaration order.
type Signatures<F> = [F] extends [never]
  ? []
  : F extends {
        (a: infer A1, b: infer B1, ...rest: any): infer R1;
        (a: infer A2, b: infer B2, ...rest: any): infer R2;
        (a: infer A3, b: infer B3, ...rest: any): infer R3;
        (a: infer A4, b: infer B4, ...rest: any): infer R4;
        (a: infer A5, b: infer B5, ...rest: any): infer R5;
        (a: infer A6, b: infer B6, ...rest: any): infer R6;
        (a: infer A7, b: infer B7, ...rest: any): infer R7;
        (a: infer A8, b: infer B8, ...rest: any): infer R8;
      }
    ? [
        [A1, B1, R1],
        [A2, B2, R2],
        [A3, B3, R3],
        [A4, B4, R4],
        [A5, B5, R5],
        [A6, B6, R6],
        [A7, B7, R7],
        [A8, B8, R8],
      ]
    : [];
type Match<S, L, R> = S extends [[infer A, infer B, infer T], ...infer Rest]
  ? [L] extends [A]
    ? [R] extends [B]
      ? [T]
      : Match<Rest, L, R>
    : Match<Rest, L, R>
  : [];

// Builtin result for one pair of (non-union) operands, as in checkBinaryLikeExpression.
type Builtin<O, L, R> = O extends '+'
  ? true extends Is<L, symbol> | Is<R, symbol>
    ? InvalidOperands<O, L, R>
    : [Is<L, number>, Is<R, number>] extends [true, true]
      ? [number]
      : [Is<L, bigint>, Is<R, bigint>] extends [true, true]
        ? [bigint]
        : true extends Is<L, string> | Is<R, string>
          ? [string]
          : true extends IsAny<L> | IsAny<R>
            ? [any]
            : InvalidOperands<O, L, R>
  : [L, R] extends [number | bigint, number | bigint]
    ? [IsAny<L>, IsAny<R>] extends [true, true]
      ? [number]
      : true extends Is<L, bigint> | Is<R, bigint>
        ? [L, R] extends [bigint, bigint]
          ? [bigint]
          : InvalidOperands<O, L, R>
        : [number]
    : InvalidOperands<O, L, R>;

// Strict kind check: `any` and `never` are not of any kind.
type Is<T, U> =
  IsAny<T> extends true ? false : [T] extends [never] ? false : [T] extends [U] ? true : false;
