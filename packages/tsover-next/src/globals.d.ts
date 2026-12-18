// ---------------------------------------------------------------------------
// tsover: type-level implementation of operator overloading.
//
// This text is appended to TypeScript's own `lib.es5.d.ts` inside tsover's lib
// overlay, so it is part of every program. Nothing in the compiler is patched:
// the middleware rewrites `a + b` inside 'use tsover' / 'use gpu' scopes into
// `__tsover_add(a, b)`, and the types below resolve the overload.
//
// The resolution order mirrors the checker patch it replaces:
//   1. Expand unions into the operand pairs that can actually occur.
//   2. Try the left operand's overload signatures.
//   3. If the left side has none, or it returns `Symbol.deferOperation`,
//      try the right operand's.
//   4. Otherwise fall back to what the builtin operator would do for the pair.
// ---------------------------------------------------------------------------

// oxlint-disable-next-line no-var -- only `var` declarations show up on `typeof globalThis`
declare var __tsover__enabled: true;

declare namespace __tsover {
  /** `true` when `tsover-runtime/disable` is part of the program. */
  type Disabled = typeof globalThis extends { __tsover__disabled: true } ? true : false;

  /**
   * Looks up a well-known symbol without declaring it, so that this file never
   * conflicts with the `SymbolConstructor` augmentation in `tsover-runtime`.
   */
  type Sym<K extends string> = SymbolConstructor extends { readonly [P in K]: infer S } ? S : never;
  type Defer = Sym<'deferOperation'>;

  interface Operators {
    '+': Sym<'operatorPlus'>;
    '-': Sym<'operatorMinus'>;
    '*': Sym<'operatorStar'>;
    '/': Sym<'operatorSlash'>;
    '**': Sym<'operatorStarStar'>;
    '%': Sym<'operatorPercent'>;
  }
  type Op = keyof Operators;

  // Markers. They only ever show up inside diagnostics, which the middleware
  // recognises by name and rewrites into the messages users know.
  interface OperatorNotApplicable<O extends Op, L, R> {
    readonly __tsover_not_applicable: [O, L, R];
  }
  interface OverloadingDisabled<O extends Op, L, R> {
    readonly __tsover_disabled: [O, L, R];
  }
  type Failure = OperatorNotApplicable<any, any, any> | OverloadingDisabled<any, any, any>;
  interface NoMatch {
    readonly __tsover_no_match: true;
  }

  type IsAny<T> = 0 extends 1 & T ? true : false;
  type IsNever<T> = [T] extends [never] ? true : false;
  /** `T` is exactly the marker `M`; `any` and `never` are not. */
  type Is<T, M> =
    IsAny<T> extends true
      ? false
      : IsNever<T> extends true
        ? false
        : [T] extends [M]
          ? true
          : false;
  type IsDefer<T> = IsNever<Defer> extends true ? false : Is<T, Defer>;

  /**
   * The call signatures of an operator method, in declaration order, as
   * `[lhs, rhs, result]` triples. Inference against a type with fewer
   * signatures repeats the first one, which is harmless for a first-match
   * search. More than 12 overloads of a single operator are not supported.
   */
  type Signatures<F> = F extends {
    (lhs: infer A1, rhs: infer B1): infer R1;
    (lhs: infer A2, rhs: infer B2): infer R2;
    (lhs: infer A3, rhs: infer B3): infer R3;
    (lhs: infer A4, rhs: infer B4): infer R4;
    (lhs: infer A5, rhs: infer B5): infer R5;
    (lhs: infer A6, rhs: infer B6): infer R6;
    (lhs: infer A7, rhs: infer B7): infer R7;
    (lhs: infer A8, rhs: infer B8): infer R8;
    (lhs: infer A9, rhs: infer B9): infer R9;
    (lhs: infer A10, rhs: infer B10): infer R10;
    (lhs: infer A11, rhs: infer B11): infer R11;
    (lhs: infer A12, rhs: infer B12): infer R12;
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
        [A9, B9, R9],
        [A10, B10, R10],
        [A11, B11, R11],
        [A12, B12, R12],
      ]
    : [];

  type SignaturesOf<T, S> =
    IsAny<T> extends true
      ? []
      : [S] extends [never]
        ? []
        : T extends { readonly [K in S & symbol]: infer F }
          ? Signatures<F>
          : [];

  /** The result of the first signature accepting both operands. */
  type Match<Sigs, L, R> = Sigs extends [[infer A, infer B, infer Result], ...infer Rest]
    ? [L] extends [A]
      ? [R] extends [B]
        ? Result
        : Match<Rest, L, R>
      : Match<Rest, L, R>
    : NoMatch;

  type FromRight<L, R, S> = Match<SignaturesOf<R, S>, L, R>;

  type Overload<L, R, S> =
    SignaturesOf<L, S> extends infer LS
      ? LS extends []
        ? FromRight<L, R, S>
        : Match<LS, L, R> extends infer M
          ? IsDefer<M> extends true
            ? FromRight<L, R, S>
            : M
          : never
      : never;

  type HasOverload<L, R, S> =
    SignaturesOf<L, S> extends [] ? (SignaturesOf<R, S> extends [] ? false : true) : true;

  type StringLike = string;
  type NumberLike = number;
  type BigIntLike = bigint;

  type BuiltinPlus<L, R> =
    IsAny<L> extends true
      ? any
      : IsAny<R> extends true
        ? any
        : [L] extends [StringLike]
          ? [R] extends [symbol]
            ? NoMatch
            : string
          : [R] extends [StringLike]
            ? [L] extends [symbol]
              ? NoMatch
              : string
            : BuiltinArithmetic<L, R>;

  type BuiltinArithmetic<L, R> =
    IsAny<L> extends true
      ? IsAny<R> extends true
        ? number
        : [R] extends [NumberLike | BigIntLike]
          ? number
          : NoMatch
      : IsAny<R> extends true
        ? [L] extends [NumberLike | BigIntLike]
          ? number
          : NoMatch
        : [L] extends [NumberLike]
          ? [R] extends [NumberLike]
            ? number
            : NoMatch
          : [L] extends [BigIntLike]
            ? [R] extends [BigIntLike]
              ? bigint
              : NoMatch
            : NoMatch;

  type Builtin<L, R, O extends Op> = O extends '+' ? BuiltinPlus<L, R> : BuiltinArithmetic<L, R>;

  type BuiltinOrFailure<L, R, O extends Op, Overloaded> =
    Builtin<L, R, O> extends infer B
      ? Is<B, NoMatch> extends true
        ? Overloaded extends true
          ? OverloadingDisabled<O, L, R>
          : OperatorNotApplicable<O, L, R>
        : B
      : never;

  /** What `l <op> r` evaluates to for one concrete pair of operand types. */
  type Pair<L, R, O extends Op> = Disabled extends true
    ? BuiltinOrFailure<L, R, O, HasOverload<L, R, Operators[O]>>
    : Overload<L, R, Operators[O]> extends infer Resolved
      ? Is<Resolved, NoMatch> extends true
        ? BuiltinOrFailure<L, R, O, false>
        : IsDefer<Resolved> extends true
          ? BuiltinOrFailure<L, R, O, false>
          : Resolved
      : never;

  type Pairs<L, R, O extends Op> = L extends unknown
    ? R extends unknown
      ? Pair<L, R, O>
      : never
    : never;

  /** Pairs for two reads of the very same value: only (t, t) can occur. */
  type SamePairs<T, O extends Op> = T extends unknown ? Pair<T, T, O> : never;

  type ResultOf<P> = P extends Failure ? any : P;
  type CheckOf<P> = [Extract<P, Failure>] extends [never] ? unknown : Extract<P, Failure>;

  type Result<L, R, O extends Op> = ResultOf<Pairs<L, R, O>>;
  type Check<L, R, O extends Op> = CheckOf<Pairs<L, R, O>>;

  /** Signature used when both operands are the same reference, e.g. `v * v`. */
  type Same<O extends Op> = <T>(
    lhs: T,
    rhs: T & NoInfer<CheckOf<SamePairs<T, O>>>,
  ) => ResultOf<SamePairs<T, O>>;
}

declare function __tsover_add<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '+'>>,
): __tsover.Result<L, R, '+'>;
declare function __tsover_sub<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '-'>>,
): __tsover.Result<L, R, '-'>;
declare function __tsover_mul<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '*'>>,
): __tsover.Result<L, R, '*'>;
declare function __tsover_div<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '/'>>,
): __tsover.Result<L, R, '/'>;
declare function __tsover_pow<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '**'>>,
): __tsover.Result<L, R, '**'>;
declare function __tsover_mod<L, R>(
  lhs: L,
  rhs: R & NoInfer<__tsover.Check<L, R, '%'>>,
): __tsover.Result<L, R, '%'>;
