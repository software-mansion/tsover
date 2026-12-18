// ---------------------------------------------------------------------------
// tsover: type-level implementation of operator overloading.
//
// This text is appended to TypeScript's own `lib.es5.d.ts` inside tsover's lib
// overlay, so it is part of every program. Nothing in the compiler is patched:
// the middleware rewrites `a + b` inside 'use tsover' / 'use gpu' scopes into
// `__tsover_add(a, b).__tsover_add()`, and the types below resolve it.
//
// The resolution mirrors the checker patch it replaces:
//   1. Expand unions into the operand pairs that can actually occur.
//   2. Try the left operand's overload signatures, then, if it has none or
//      the match returns `Symbol.deferOperation`, the right operand's.
//   3. If no pair resolves through an overload, the operator is the builtin
//      one, and it is typed exactly as the stock checker types it, on the
//      operand types as a whole (`Stock` below).
//
// Why two calls: the first one captures the operand types and returns an
// object type whose single method the rewritten code then calls. That method
// returns the result, and its `this` parameter carries a `Report` of what the
// stock checker would have said about the operator. When there is something
// to say, the call's receiver does not match its `this` parameter; the
// compiler complains (while still typing the call by its return type), and
// the middleware turns the complaint into the stock diagnostics.
//
// Operands typed by a type parameter take the other overloads of the helpers:
// they return a conditional type distributing over the operand. It stays
// deferred while the operand is generic, and reading a member of a deferred
// distributive conditional type makes the checker resolve it through the type
// parameter's constraint. That is what the patched checker did by hand, so
// `v * 2` for `v: T extends Vec2f` is exactly `Vec2f`.
// ---------------------------------------------------------------------------

// oxlint-disable-next-line no-var -- only `var` declarations show up on `typeof globalThis`
declare var __tsover__enabled: true;

/**
 * Declared in `lib.es2015.symbol.d.ts`. This empty declaration merges with it,
 * and stands in for it in a program whose `lib` stops at ES5.
 */
// oxlint-disable-next-line no-empty-interface
interface SymbolConstructor {}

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

  // ---- Small helpers ------------------------------------------------------

  type IsAny<T> = 0 extends 1 & T ? true : false;
  type IsNever<T> = [T] extends [never] ? true : false;
  type IsUnknown<T> = IsAny<T> extends true ? false : unknown extends T ? true : false;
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
  type Assignable<T, K> = [T] extends [K] ? true : false;
  type Not<A> = A extends true ? false : true;
  type And<A, B> = A extends true ? B : false;
  type Or<A, B> = A extends true ? true : B;
  /** Some member of `T` (other than `null` and `undefined`) is a `K`. */
  type Some<T, K> = true extends (T extends null | undefined ? never : T extends K ? true : never)
    ? true
    : false;

  /** `strictNullChecks` is on. */
  type Strict = null extends string ? false : true;

  /**
   * A constraint for the captured operand types. It accepts every type, and
   * because it names primitives, literal operands are not widened when they
   * are inferred: `x + 2n` keeps `2n`, like the checker does.
   */
  // oxlint-disable-next-line no-restricted-types -- `{}` is what makes it accept every value
  type Operand = {} | null | undefined | void;

  /**
   * `T`, unless it is generic. An argument typed by a type parameter is not
   * assignable to a conditional type that has to infer from it, so the
   * overloads of the helpers that take `T & Concrete<T>` only accept operands
   * whose type is fully known.
   */
  type Concrete<T> = T extends infer _ ? unknown : never;

  // ---- What the middleware reports ----------------------------------------

  /**
   * The diagnostics the stock checker reports on an operator expression, as
   * the `this` type of the method the rewritten code calls. The middleware
   * recognises it by name and reports each entry:
   *
   * - `['nullish', side, 'null' | 'undefined']`: the operand may be null or
   *   undefined (TS18047-TS18050, TS2531-TS2533).
   * - `['unknown', side]`: the operand is `unknown` (TS18046, TS2571).
   * - `['arithmetic', side]`: the operand is not a number, bigint or enum
   *   (TS2362, TS2363).
   * - `['symbol', side]`: `+` on a symbol (TS2469).
   * - `['operands', left, right, 'as-is' | 'base']`: the operator does not
   *   apply to the two types, printed as they are or widened (TS2365).
   * - `['disabled']`: overloading is turned off by `tsover-runtime/disable`
   *   although an operand has an overload (warning TS95199).
   */
  interface Report<D> {
    readonly __tsover_report: D;
  }
  type ReportOf<D> = D extends [] ? unknown : Report<D>;

  // ---- The builtin operators ----------------------------------------------
  //
  // A port of `checkBinaryLikeExpression` for `+ - * / ** %`. Each check is
  // done on `LS` / `RS`, the operand types; a type parameter operand stands
  // for its constraint there and is flagged by `LG` / `RG`, since the checker
  // looks at a few of its flags rather than its constraint. `LD` / `RD` are
  // the operand types as they are to be printed. A check yields
  // `[result, diagnostics]`.

  /** `null` / `undefined` members of `T`, the way type facts see them. */
  type NullishOf<T> = IsAny<T> extends true ? never : T extends null | undefined ? `${T}` : never;

  /** `checkNonNullType`: the operand's type afterwards, and what is wrong with it. */
  type NonNull<T, G> =
    And<Strict, And<Not<G>, IsUnknown<T>>> extends true ? [any, 'unknown'] : NonNullFacts<T>;
  type NonNullFacts<T> =
    NullishOf<T> extends infer F ? ([F] extends [never] ? [T, never] : [NonNullType<T>, F]) : never;
  // oxlint-disable-next-line no-restricted-types -- `T & {}` is how the checker removes null and undefined
  type NonNullType<T> = [T] extends [null | undefined] ? any : Strict extends true ? T & {} : T;

  type NonNullDiagnostics<F, Side> = [F] extends [never]
    ? []
    : [F] extends ['unknown']
      ? [['unknown', Side]]
      : [['nullish', Side, F]];

  /** How an operand prints once `checkNonNullType` is done with it. */
  // oxlint-disable-next-line no-restricted-types -- see `NonNullType`
  type Shown<D, T, F, G> = G extends true ? ([F] extends [never] ? D : D & {}) : T;

  /** `isTypeAssignableToKindEx(t, kind, strict = true)`. */
  type KindStrict<T, K, G> = G extends true
    ? Assignable<T, K>
    : IsAny<T> extends true
      ? false
      : IsUnknown<T> extends true
        ? false
        : IsNever<T> extends true
          ? true
          : [T] extends [void | null | undefined]
            ? false
            : Assignable<T, K>;
  /** `isTypeAssignableToKind(t, AnyOrUnknown)`: only the type's own flags count. */
  type IsAnyOrUnknown<T, G> = G extends true ? false : Or<IsAny<T>, IsUnknown<T>>;
  /** `maybeTypeOfKind`, which does not look at constraints. */
  type MaybeKind<T, K, G> = G extends true ? false : IsAny<T> extends true ? false : Some<T, K>;
  type CloseEnough<T, G> = Or<
    IsAnyOrUnknown<T, G>,
    Or<Assignable<T, number>, Or<Assignable<T, bigint>, Assignable<T, string>>>
  >;

  type Stock<O extends Op, LD, RD, LS, RS, LG, RG> = O extends '+'
    ? Plus<LD, RD, LS, RS, LG, RG>
    : Arithmetic<LD, RD, LS, RS, LG, RG>;

  type Arithmetic<LD, RD, LS, RS, LG, RG> =
    NonNull<LS, LG> extends [infer L, infer LF]
      ? NonNull<RS, RG> extends [infer R, infer RF]
        ? ArithmeticChecked<
            Shown<LD, L, LF, LG>,
            Shown<RD, R, RF, RG>,
            L,
            R,
            LG,
            RG,
            [
              ...NonNullDiagnostics<LF, 'left'>,
              ...NonNullDiagnostics<RF, 'right'>,
              ...(Assignable<L, number | bigint> extends true ? [] : [['arithmetic', 'left']]),
              ...(Assignable<R, number | bigint> extends true ? [] : [['arithmetic', 'right']]),
            ]
          >
        : never
      : never;

  type ArithmeticChecked<LD, RD, L, R, LG, RG, D extends unknown[]> =
    Or<
      And<IsAnyOrUnknown<L, LG>, IsAnyOrUnknown<R, RG>>,
      And<Not<MaybeKind<L, bigint, LG>>, Not<MaybeKind<R, bigint, RG>>>
    > extends true
      ? [number, D]
      : And<Assignable<L, bigint>, Assignable<R, bigint>> extends true
        ? [bigint, D]
        : [any, [...D, ['operands', LD, RD, 'base']]];

  type Plus<LD, RD, LS, RS, LG, RG> =
    Or<Assignable<LS, string>, Assignable<RS, string>> extends true
      ? PlusChecked<Shown<LD, LS, never, LG>, Shown<RD, RS, never, RG>, LS, RS, LG, RG, []>
      : NonNull<LS, LG> extends [infer L, infer LF]
        ? NonNull<RS, RG> extends [infer R, infer RF]
          ? PlusChecked<
              Shown<LD, L, LF, LG>,
              Shown<RD, R, RF, RG>,
              L,
              R,
              LG,
              RG,
              [...NonNullDiagnostics<LF, 'left'>, ...NonNullDiagnostics<RF, 'right'>]
            >
          : never
        : never;

  type PlusChecked<LD, RD, L, R, LG, RG, D extends unknown[]> =
    PlusResult<L, R, LG, RG> extends infer T
      ? [T] extends [never]
        ? [
            any,
            [
              ...D,
              [
                'operands',
                LD,
                RD,
                And<CloseEnough<L, LG>, CloseEnough<R, RG>> extends true ? 'as-is' : 'base',
              ],
            ],
          ]
        : MaybeKind<L, symbol, false> extends true
          ? [T, [...D, ['symbol', 'left']]]
          : MaybeKind<R, symbol, false> extends true
            ? [T, [...D, ['symbol', 'right']]]
            : [T, D]
      : never;

  /** The result of `+`, or `never` when the checker finds none. */
  type PlusResult<L, R, LG, RG> =
    And<KindStrict<L, number, LG>, KindStrict<R, number, RG>> extends true
      ? number
      : And<KindStrict<L, bigint, LG>, KindStrict<R, bigint, RG>> extends true
        ? bigint
        : Or<KindStrict<L, string, LG>, KindStrict<R, string, RG>> extends true
          ? string
          : Or<And<Not<LG>, IsAny<L>>, And<Not<RG>, IsAny<R>>> extends true
            ? any
            : never;

  // ---- Overloads -----------------------------------------------------------

  /**
   * The call signatures of an operator method, in declaration order, as
   * `[lhs, rhs, result, generic]`. There is no limit on their number.
   *
   * Inferring from an overloaded function type only ever sees its last
   * signature. Intersecting it with signatures already seen moves those to
   * the front and drops the identical ones from the end, so each round
   * exposes the next signature from the back. The search ends when a round
   * exposes the signature the previous round did.
   *
   * A generic signature is inferred from as its base signature, with its
   * type parameters replaced by their constraints. Being generic, it is not
   * identical to that, so it stays at the end: the round after it exposes it
   * again. The search then looks one signature further from the end, past
   * the generic ones found so far (`G` counts them). If that is a signature
   * already seen, it has ended. Up to four generic signatures are followed.
   */
  type Signatures<F, Seen = unknown, Acc extends unknown[] = [], G extends unknown[] = []> =
    FromEnd<Seen & F, [...G, 0]['length']> extends infer E
      ? [E] extends [never]
        ? Acc
        : Acc extends [infer Last, ...unknown[]]
          ? SameSignature<E, Last> extends true
            ? Stalled<F, Seen, Acc, G>
            : Discover<F, Seen, Acc, G, E>
          : Discover<F, Seen, Acc, G, E>
      : never;

  /** The last signature found was exposed again: it is generic, or the search is over. */
  type Stalled<F, Seen, Acc extends unknown[], G extends unknown[]> = G['length'] extends 4
    ? Acc
    : FromEnd<Seen & F, [...G, 0, 0]['length']> extends infer E
      ? [E] extends [never]
        ? Acc
        : Acc extends [[infer A, infer B, infer Result, unknown, infer P], ...infer Rest]
          ? Includes<Acc, E> extends true
            ? // Over. If one further is the last signature found once more, that
              // is either generic and the method's first signature, or the
              // method's only signature. Either way it is the only one left to
              // tell apart, and treating it as generic is exact then.
              SameSignature<E, Acc[0]> extends true
              ? [[A, B, Result, true, P], ...Rest]
              : Acc
            : Discover<F, Seen, [[A, B, Result, true, P], ...Rest], [...G, 0], E>
          : Acc
      : never;

  type Discover<F, Seen, Acc extends unknown[], G extends unknown[], E> = E extends [
    infer A,
    infer B,
    infer Result,
    unknown,
    infer P extends unknown[],
  ]
    ? Signatures<F, Seen & ((...args: P) => Result), [[A, B, Result, false, P], ...Acc], G>
    : Acc;

  /** A signature found: `[lhs, rhs, result, generic, parameters]`. */
  type Found<P, Result> = P extends [(infer A)?, (infer B)?, ...unknown[]]
    ? [A, B, Result, false, P]
    : never;
  type AnySignature = (...args: never) => unknown;
  /** The `N`th call signature of `X` counted from the end, inferred from. */
  type FromEnd<X, N> = N extends 1
    ? X extends (...args: infer P) => infer Result
      ? Found<P, Result>
      : never
    : N extends 2
      ? X extends { (...args: infer P): infer Result; (...args: never): unknown }
        ? Found<P, Result>
        : never
      : N extends 3
        ? X extends {
            (...args: infer P): infer Result;
            (...args: never): unknown;
            (...args: never): unknown;
          }
          ? Found<P, Result>
          : never
        : N extends 4
          ? X extends {
              (...args: infer P): infer Result;
              (...args: never): unknown;
              (...args: never): unknown;
              (...args: never): unknown;
            }
            ? Found<P, Result>
            : never
          : X extends {
                (...args: infer P): infer Result;
                (...args: never): unknown;
                (...args: never): unknown;
                (...args: never): unknown;
                (...args: never): unknown;
              }
            ? Found<P, Result>
            : never;

  type SameSignature<E, S> = E extends [infer A, infer B, infer R, unknown, infer P]
    ? S extends [infer A0, infer B0, infer R0, unknown, infer P0]
      ? [[A, B, R, P], [A0, B0, R0, P0]] extends [[A0, B0, R0, P0], [A, B, R, P]]
        ? true
        : false
      : false
    : false;
  type Includes<Acc, E> = Acc extends [infer S, ...infer Rest]
    ? SameSignature<E, S> extends true
      ? true
      : Includes<Rest, E>
    : false;

  /** The operator method `S` of `T`. */
  type MethodOf<T, S> =
    IsAny<T> extends true
      ? never
      : [S] extends [never]
        ? never
        : T extends null | undefined
          ? never
          : T extends { readonly [K in S & symbol]: infer F }
            ? F
            : never;

  type SignaturesOf<T, S> = [MethodOf<T, S>] extends [never] ? [] : Signatures<MethodOf<T, S>>;

  interface NoMatch {
    readonly __tsover_no_match: true;
  }

  /**
   * The result of the first signature accepting both operands. `F` is the
   * method they come from.
   */
  type Match<Sigs, L, R, F> = Sigs extends [
    [infer A, infer B, infer Result, infer Generic, unknown],
    ...infer Rest,
  ]
    ? [L] extends [A]
      ? [R] extends [B]
        ? Generic extends true
          ? GenericMatch<F, L, R, Result> extends infer M
            ? Is<M, NoMatch> extends true
              ? Match<Rest, L, R, F>
              : M
            : never
          : Result
        : Match<Rest, L, R, F>
      : Match<Rest, L, R, F>
    : NoMatch;

  /**
   * A generic signature accepted the operands as far as its base signature
   * goes. Relating the method to a signature taking the operands makes the
   * checker infer its type arguments from them, like a call would: whether
   * it really applies (`<T>(lhs: T, rhs: T)` takes no `Vec2f` and `Vec3f`),
   * and which members of the base result it can return.
   */
  type GenericMatch<F, L, R, Result> = [F] extends [(lhs: L, rhs: R) => unknown]
    ? Or<IsAny<Result>, Not<IsUnion<Result>>> extends true
      ? Result
      : Narrowed<F, L, R, Result> extends infer N
        ? [N] extends [never]
          ? Result
          : N
        : never
    : NoMatch;
  type IsUnion<T, U = T> = T extends unknown ? ([U] extends [T] ? false : true) : never;
  /** The members of `All` the method returns for the operands. */
  type Narrowed<F, L, R, All, M = All> = M extends unknown
    ? [F] extends [(lhs: L, rhs: R) => Exclude<All, M>]
      ? never
      : M
    : never;

  type FromRight<L, R, S> = Match<SignaturesOf<R, S>, L, R, MethodOf<R, S>>;

  /** What an overload makes of one operand pair, or `NoMatch`. */
  type Overload<L, R, S> =
    SignaturesOf<L, S> extends infer LS
      ? LS extends []
        ? Settled<FromRight<L, R, S>>
        : Match<LS, L, R, MethodOf<L, S>> extends infer M
          ? IsDefer<M> extends true
            ? Settled<FromRight<L, R, S>>
            : M
          : never
      : never;
  type Settled<M> = IsDefer<M> extends true ? NoMatch : M;

  /** Some member of `L` or `R` has an overload of the operator. */
  type HasOverload<L, R, S> = Or<
    true extends (L extends L ? (SignaturesOf<L, S> extends [] ? never : true) : never)
      ? true
      : false,
    true extends (R extends R ? (SignaturesOf<R, S> extends [] ? never : true) : never)
      ? true
      : false
  >;

  /** Each operand pair that can occur, with what an overload makes of it. */
  type Pairs<L, R, S> = L extends infer A
    ? R extends infer B
      ? [A, B, Overload<A, B, S>]
      : never
    : never;
  /** `Pairs` for two reads of the very same value: only (t, t) can occur. */
  type SamePairs<T, S> = T extends infer A ? [A, A, Overload<A, A, S>] : never;

  /** `true` for a union of pairs if an overload resolves any of them. */
  type Overloaded<P> = P extends [unknown, unknown, infer M]
    ? Is<M, NoMatch> extends true
      ? never
      : true
    : never;

  interface PairFailed {
    readonly __tsover_pair_failed: true;
  }
  /** One pair of a partly overloaded expression: its overload, else its builtin. */
  type PairResult<O extends Op, P> = P extends [infer A, infer B, infer M]
    ? Is<M, NoMatch> extends true
      ? Stock<O, A, B, A, B, false, false> extends [infer T, []]
        ? T
        : PairFailed
      : M
    : never;
  type HasFailed<T> = true extends (
    T extends PairFailed ? (IsAny<T> extends true ? never : true) : never
  )
    ? true
    : false;

  // ---- Putting it together ----------------------------------------------------

  /**
   * `l <op> r`. `L` and `R` are the operand types as captured, `LS` / `RS`
   * what checks are done on (the constraint, for a type parameter), `LG` /
   * `RG` whether the operand is a type parameter.
   */
  type Compute<O extends Op, L, R, LS, RS, LG, RG> = Disabled extends true
    ? Builtin<O, L, R, LS, RS, LG, RG, DisabledWarning<O, LS, RS>>
    : Pairs<LS, RS, Operators[O]> extends infer P
      ? [Overloaded<P>] extends [never]
        ? Builtin<O, L, R, LS, RS, LG, RG, []>
        : Mixed<O, L, R, P>
      : never;

  type SameCompute<O extends Op, T, S, G> = Disabled extends true
    ? Builtin<O, T, T, S, S, G, G, DisabledWarning<O, S, S>>
    : SamePairs<S, Operators[O]> extends infer P
      ? [Overloaded<P>] extends [never]
        ? Builtin<O, T, T, S, S, G, G, []>
        : Mixed<O, T, T, P>
      : never;

  type Builtin<O extends Op, L, R, LS, RS, LG, RG, Extra extends unknown[]> =
    Stock<O, L, R, LS, RS, LG, RG> extends [infer T, infer D extends unknown[]]
      ? Done<O, L, R, T, [...D, ...Extra], 'builtin'>
      : never;

  /** Some pair resolved through an overload: every other pair must have a builtin. */
  type Mixed<O extends Op, L, R, P> =
    PairResult<O, P> extends infer T
      ? HasFailed<T> extends true
        ? Done<O, L, R, any, [['operands', L, R, 'base']], 'overload'>
        : Done<O, L, R, T, [], 'overload'>
      : never;

  type DisabledWarning<O extends Op, L, R> =
    HasOverload<L, R, Operators[O]> extends true
      ? And<PrimitiveLike<L>, And<PrimitiveLike<R>, BuiltinApplies<O, L, R>>> extends true
        ? []
        : [['disabled']]
      : [];
  type PrimitiveLike<T> = Or<
    Or<KindStrict<T, string, false>, KindStrict<T, number, false>>,
    Or<
      Or<KindStrict<T, bigint, false>, KindStrict<T, boolean, false>>,
      Or<KindStrict<T, symbol, false>, Assignable<T, null | undefined>>
    >
  >;
  type BuiltinApplies<O extends Op, L, R> = Or<
    Or<
      And<KindStrict<L, number, false>, KindStrict<R, number, false>>,
      And<KindStrict<L, bigint, false>, KindStrict<R, bigint, false>>
    >,
    Or<
      O extends '+' ? Or<KindStrict<L, string, false>, KindStrict<R, string, false>> : false,
      Or<IsAny<L>, IsAny<R>>
    >
  >;

  // The method the rewritten code calls. Its name is the helper's, so that
  // hovering the operator can be answered from it. `Lhs` and `Rhs` show the
  // operand types there, and `Resolution` tells whether an overload is
  // involved (`'overload'`) or the operator is the builtin one (`'builtin'`).
  interface Add<L, R, T, This, Via> {
    __tsover_add<Lhs = L, Rhs = R, Resolution = Via>(this: This): T;
  }
  interface Sub<L, R, T, This, Via> {
    __tsover_sub<Lhs = L, Rhs = R, Resolution = Via>(this: This): T;
  }
  interface Mul<L, R, T, This, Via> {
    __tsover_mul<Lhs = L, Rhs = R, Resolution = Via>(this: This): T;
  }
  interface Div<L, R, T, This, Via> {
    __tsover_div<Lhs = L, Rhs = R, Resolution = Via>(this: This): T;
  }
  interface Pow<L, R, T, This, Via> {
    __tsover_pow<Lhs = L, Rhs = R, Resolution = Via>(this: This): T;
  }
  interface Mod<L, R, T, This, Via> {
    __tsover_mod<Lhs = L, Rhs = R, Resolution = Via>(this: This): T;
  }
  interface Results<L, R, T, This, Via> {
    '+': Add<L, R, T, This, Via>;
    '-': Sub<L, R, T, This, Via>;
    '*': Mul<L, R, T, This, Via>;
    '/': Div<L, R, T, This, Via>;
    '**': Pow<L, R, T, This, Via>;
    '%': Mod<L, R, T, This, Via>;
  }
  type Done<O extends Op, L, R, T, D, Via> = Results<L, R, T, ReportOf<D>, Via>[O];

  // What the helpers return when an operand is typed by a type parameter. `L`
  // and `R` are the operand types as written; the defaulted `LX` and `RX` are
  // what they distribute over, and the checker substitutes the constraint for
  // them (and only for them) once a member is read. `infer` makes an
  // unconstrained type parameter stand for `unknown` there.
  //
  // The result is intersected with `{}` (`Untail`), which leaves the object
  // type it is as it is. Resolving a conditional type for a constraint follows a
  // conditional type in its true branch as a tail call and keeps treating it
  // as a constraint, which adds the true branch of every check that fails but
  // could pass for another instantiation: `[true] extends [never]` would add
  // the builtin operator next to the overload. An intersection is no
  // conditional type, so it ends the tail call. (`[...][0]` would not: it is
  // simplified away before that.)
  // oxlint-disable-next-line no-restricted-types -- an empty object type disappears from an intersection with an object type
  type Untail = {};
  type GenericLeft<O extends Op, L, R, LX = L> = LX extends infer A
    ? Compute<O, L, R, A, R, true, false> & Untail
    : never;
  type GenericRight<O extends Op, L, R, RX = R> = RX extends infer B
    ? Compute<O, L, R, L, B, false, true> & Untail
    : never;
  type GenericBoth<O extends Op, L, R, LX = L, RX = R> = LX extends infer A
    ? GenericBothRight<O, L, R, A, RX>
    : never;
  /** The second half of `GenericBoth`, named so that it prints well on its own. */
  type GenericBothRight<O extends Op, L, R, A, RX> = RX extends infer B
    ? Compute<O, L, R, A, B, true, true> & Untail
    : never;
  type SameGeneric<O extends Op, T, X = T> = X extends infer A
    ? SameCompute<O, T, A, true> & Untail
    : never;

  /** Signature used when both operands are the same reference, e.g. `v * v`. */
  interface Same<O extends Op> {
    <T extends Operand>(lhs: T & Concrete<T>, rhs: T): SameCompute<O, T, T, false>;
    <T>(lhs: T, rhs: T): SameGeneric<O, T>;
  }
}

// Both operands known, the right one generic, the left one generic, both.
declare function __tsover_add<L extends __tsover.Operand, R extends __tsover.Operand>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R & __tsover.Concrete<R>,
): __tsover.Compute<'+', L, R, L, R, false, false>;
declare function __tsover_add<L extends __tsover.Operand, R>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R,
): __tsover.GenericRight<'+', L, R>;
declare function __tsover_add<L, R extends __tsover.Operand>(
  lhs: L,
  rhs: R & __tsover.Concrete<R>,
): __tsover.GenericLeft<'+', L, R>;
declare function __tsover_add<L, R>(lhs: L, rhs: R): __tsover.GenericBoth<'+', L, R>;

declare function __tsover_sub<L extends __tsover.Operand, R extends __tsover.Operand>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R & __tsover.Concrete<R>,
): __tsover.Compute<'-', L, R, L, R, false, false>;
declare function __tsover_sub<L extends __tsover.Operand, R>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R,
): __tsover.GenericRight<'-', L, R>;
declare function __tsover_sub<L, R extends __tsover.Operand>(
  lhs: L,
  rhs: R & __tsover.Concrete<R>,
): __tsover.GenericLeft<'-', L, R>;
declare function __tsover_sub<L, R>(lhs: L, rhs: R): __tsover.GenericBoth<'-', L, R>;

declare function __tsover_mul<L extends __tsover.Operand, R extends __tsover.Operand>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R & __tsover.Concrete<R>,
): __tsover.Compute<'*', L, R, L, R, false, false>;
declare function __tsover_mul<L extends __tsover.Operand, R>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R,
): __tsover.GenericRight<'*', L, R>;
declare function __tsover_mul<L, R extends __tsover.Operand>(
  lhs: L,
  rhs: R & __tsover.Concrete<R>,
): __tsover.GenericLeft<'*', L, R>;
declare function __tsover_mul<L, R>(lhs: L, rhs: R): __tsover.GenericBoth<'*', L, R>;

declare function __tsover_div<L extends __tsover.Operand, R extends __tsover.Operand>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R & __tsover.Concrete<R>,
): __tsover.Compute<'/', L, R, L, R, false, false>;
declare function __tsover_div<L extends __tsover.Operand, R>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R,
): __tsover.GenericRight<'/', L, R>;
declare function __tsover_div<L, R extends __tsover.Operand>(
  lhs: L,
  rhs: R & __tsover.Concrete<R>,
): __tsover.GenericLeft<'/', L, R>;
declare function __tsover_div<L, R>(lhs: L, rhs: R): __tsover.GenericBoth<'/', L, R>;

declare function __tsover_pow<L extends __tsover.Operand, R extends __tsover.Operand>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R & __tsover.Concrete<R>,
): __tsover.Compute<'**', L, R, L, R, false, false>;
declare function __tsover_pow<L extends __tsover.Operand, R>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R,
): __tsover.GenericRight<'**', L, R>;
declare function __tsover_pow<L, R extends __tsover.Operand>(
  lhs: L,
  rhs: R & __tsover.Concrete<R>,
): __tsover.GenericLeft<'**', L, R>;
declare function __tsover_pow<L, R>(lhs: L, rhs: R): __tsover.GenericBoth<'**', L, R>;

declare function __tsover_mod<L extends __tsover.Operand, R extends __tsover.Operand>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R & __tsover.Concrete<R>,
): __tsover.Compute<'%', L, R, L, R, false, false>;
declare function __tsover_mod<L extends __tsover.Operand, R>(
  lhs: L & __tsover.Concrete<L>,
  rhs: R,
): __tsover.GenericRight<'%', L, R>;
declare function __tsover_mod<L, R extends __tsover.Operand>(
  lhs: L,
  rhs: R & __tsover.Concrete<R>,
): __tsover.GenericLeft<'%', L, R>;
declare function __tsover_mod<L, R>(lhs: L, rhs: R): __tsover.GenericBoth<'%', L, R>;
