// ---------------------------------------------------------------------------
// tsover: type-level implementation of operator overloading.
//
// This text is appended to TypeScript's own `lib.es5.d.ts` inside tsover's lib
// overlay, so it is part of every program. Nothing in the compiler is patched:
// the middleware rewrites `a + b` inside 'use tsover' / 'use gpu' scopes into
// `__tsover_add(a, b).__tsover_add()`, and the types below resolve the
// overload.
//
// The resolution order mirrors the checker patch it replaces:
//   1. Expand unions into the operand pairs that can actually occur.
//   2. Try the left operand's overload signatures.
//   3. If the left side has none, or it returns `Symbol.deferOperation`,
//      try the right operand's.
//   4. Otherwise fall back to what the builtin operator would do for the pair.
//
// Why two calls: the first one only captures the operand types. It returns a
// conditional type that distributes over both operands, one member per pair.
// For an operand typed by a type parameter that conditional type is deferred,
// and reading a member of a deferred distributive conditional type makes the
// checker resolve it through the type parameter's constraint. That is what the
// patched checker did by hand, so `v * 2` for `v: T extends Vec2f` is exactly
// `Vec2f`. A pair with no applicable operator has no such member, and the
// complaint about it names the operator and both operand types.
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
  // recognises by name and rewrites into the messages users know. Both carry
  // the operand types as written, not the pair that failed.
  interface OperatorNotApplicable<O extends Op, L, R> {
    readonly __tsover_not_applicable: [O, L, R];
  }
  interface OverloadingDisabled<O extends Op, L, R> {
    readonly __tsover_disabled: [O, L, R];
  }

  // What a single operand pair resolved to, when it is not a type.
  interface PairNotApplicable {
    readonly __tsover_pair_not_applicable: true;
  }
  interface PairDisabled {
    readonly __tsover_pair_disabled: true;
  }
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
   * `[lhs, rhs, result]` triples. There is no limit on their number.
   *
   * Inferring from an overloaded function type only ever sees its last
   * signature. Intersecting it with signatures already seen moves those to
   * the front and drops the identical ones from the end, so each round
   * exposes the next signature from the back. The search ends when a round
   * exposes the signature the previous round did.
   */
  type Signatures<F, Seen = unknown, Acc extends unknown[] = []> = Seen & F extends (
    ...args: infer P
  ) => infer Result
    ? P extends [(infer A)?, (infer B)?, ...unknown[]]
      ? Acc extends [[infer A0, infer B0, infer R0], ...unknown[]]
        ? [[A, B, Result], [A0, B0, R0]] extends [[A0, B0, R0], [A, B, Result]]
          ? Acc
          : Signatures<F, Seen & ((...args: P) => Result), [[A, B, Result], ...Acc]>
        : Signatures<F, Seen & ((...args: P) => Result), [[A, B, Result], ...Acc]>
      : Acc
    : Acc;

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
          ? PairDisabled
          : PairNotApplicable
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

  // The member the rewritten code reads. Its name is the helper's, so that
  // hovering the operator can be answered from it; its type parameters exist
  // only to show the operand types there.
  interface Add<L, R, T> {
    __tsover_add<Lhs = L, Rhs = R>(): T;
  }
  interface Sub<L, R, T> {
    __tsover_sub<Lhs = L, Rhs = R>(): T;
  }
  interface Mul<L, R, T> {
    __tsover_mul<Lhs = L, Rhs = R>(): T;
  }
  interface Div<L, R, T> {
    __tsover_div<Lhs = L, Rhs = R>(): T;
  }
  interface Pow<L, R, T> {
    __tsover_pow<Lhs = L, Rhs = R>(): T;
  }
  interface Mod<L, R, T> {
    __tsover_mod<Lhs = L, Rhs = R>(): T;
  }
  interface Results<L, R, T> {
    '+': Add<L, R, T>;
    '-': Sub<L, R, T>;
    '*': Mul<L, R, T>;
    '/': Div<L, R, T>;
    '**': Pow<L, R, T>;
    '%': Mod<L, R, T>;
  }

  /** One operand pair's resolution, for operands written as `L` and `R`. */
  type Outcome<P, O extends Op, L, R> =
    Is<P, PairNotApplicable> extends true
      ? OperatorNotApplicable<O, L, R>
      : Is<P, PairDisabled> extends true
        ? OverloadingDisabled<O, L, R>
        : Results<L, R, P>[O];

  /**
   * What the rewritten call returns. `L` and `R` are the operand types as
   * written; the defaulted `LX` and `RX` are what it distributes over. When
   * one is a type parameter, the checker substitutes its constraint for it
   * (and only for it) as soon as a member is read. `infer` makes an
   * unconstrained type parameter stand for `unknown` there.
   */
  type Apply<O extends Op, L, R, LX = L, RX = R> = LX extends infer A
    ? ApplyRight<O, L, R, A, RX>
    : never;
  /** The second half of `Apply`, named so that it prints well on its own. */
  type ApplyRight<O extends Op, L, R, A, RX> = RX extends infer B
    ? Outcome<Pair<A, B, O>, O, L, R>
    : never;

  /** `Apply` for two reads of the very same value: only (t, t) can occur. */
  type SameApply<O extends Op, T, X = T> = X extends infer A
    ? Outcome<Pair<A, A, O>, O, T, T>
    : never;

  /** Unreachable code: an operand typed `never` yields `never`, quietly. */
  type Unreachable<O extends Op, L, R> = Results<L, R, never>[O];

  /** Signature used when both operands are the same reference, e.g. `v * v`. */
  interface Same<O extends Op> {
    (lhs: never, rhs: never): Unreachable<O, never, never>;
    <T>(lhs: T, rhs: T): SameApply<O, T>;
  }
}

declare function __tsover_add<R>(lhs: never, rhs: R): __tsover.Unreachable<'+', never, R>;
declare function __tsover_add<L>(lhs: L, rhs: never): __tsover.Unreachable<'+', L, never>;
declare function __tsover_add<L, R>(lhs: L, rhs: R): __tsover.Apply<'+', L, R>;
declare function __tsover_sub<R>(lhs: never, rhs: R): __tsover.Unreachable<'-', never, R>;
declare function __tsover_sub<L>(lhs: L, rhs: never): __tsover.Unreachable<'-', L, never>;
declare function __tsover_sub<L, R>(lhs: L, rhs: R): __tsover.Apply<'-', L, R>;
declare function __tsover_mul<R>(lhs: never, rhs: R): __tsover.Unreachable<'*', never, R>;
declare function __tsover_mul<L>(lhs: L, rhs: never): __tsover.Unreachable<'*', L, never>;
declare function __tsover_mul<L, R>(lhs: L, rhs: R): __tsover.Apply<'*', L, R>;
declare function __tsover_div<R>(lhs: never, rhs: R): __tsover.Unreachable<'/', never, R>;
declare function __tsover_div<L>(lhs: L, rhs: never): __tsover.Unreachable<'/', L, never>;
declare function __tsover_div<L, R>(lhs: L, rhs: R): __tsover.Apply<'/', L, R>;
declare function __tsover_pow<R>(lhs: never, rhs: R): __tsover.Unreachable<'**', never, R>;
declare function __tsover_pow<L>(lhs: L, rhs: never): __tsover.Unreachable<'**', L, never>;
declare function __tsover_pow<L, R>(lhs: L, rhs: R): __tsover.Apply<'**', L, R>;
declare function __tsover_mod<R>(lhs: never, rhs: R): __tsover.Unreachable<'%', never, R>;
declare function __tsover_mod<L>(lhs: L, rhs: never): __tsover.Unreachable<'%', L, never>;
declare function __tsover_mod<L, R>(lhs: L, rhs: R): __tsover.Apply<'%', L, R>;
