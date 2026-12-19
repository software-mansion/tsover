// ---------------------------------------------------------------------------
// tsover: type-level implementation of operator overloading.
//
// This text is appended to TypeScript's own `lib.es5.d.ts` inside tsover's lib
// overlay, so it is part of every program. Nothing in the compiler is patched:
// the middleware rewrites `a + b` inside 'use tsover' / 'use gpu' scopes into
// `__tsover_add(a , b , a satisfies unknown , b satisfies unknown)
// .__tsover_add()`, and the types below resolve it. The last two arguments
// are second views of the operands (see `Helper`); `a += b` becomes
// `__tsover_add((a += __tsover.any, a) , b , ...).__tsover_add(1, ...)`, the
// arguments telling the method what kind of expression it types and
// checking the value against the target (see `Check`).
//
// The resolution mirrors the checker patch it replaces:
//   1. Expand unions into the operand pairs that can actually occur.
//   2. Try the left operand's overload signatures, then, if it has none or
//      the match returns `Symbol.deferOperation`, the right operand's.
//   3. If no pair resolves through an overload and no operand has one, the
//      operator is the builtin one, and it is typed exactly as the stock
//      checker types it, on the operand types as a whole (`Stock` below).
//      Otherwise each pair no overload resolves gets the builtin operator.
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
  /**
   * `T` is exactly `M`; `any` and `never` are not. Both directions count:
   * without `strictNullChecks`, `null` is assignable to anything.
   */
  type Is<T, M> =
    IsAny<T> extends true
      ? false
      : IsNever<T> extends true
        ? false
        : [T, M] extends [M, T]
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
  type Concrete<T> = [T] extends [infer _] ? (Is<T, Skip> extends true ? never : unknown) : never;

  /**
   * What the rewrite passes for the second view of an operand that has none
   * (see the helpers below). It is no concrete operand type.
   */
  interface Skip {
    readonly __tsover_skip: true;
  }
  const skip: Skip;
  /**
   * Second views of the literals `null` and `undefined`. Without
   * `strictNullChecks` the literals widen to `any` when inferred from; these
   * are declared with the types themselves, which do not.
   */
  const nul: null;
  const undef: undefined;
  /**
   * What the rewrite adds to a compound assignment's target, so that the
   * checker sees the write and nothing else (see the method below).
   */
  const any: any;
  /**
   * A plain assignment of an operator expression, `x = a + b`, which the
   * checker calls compound-like: it compares the value with the base type
   * of the variable's type, and narrows that base type by the value. The
   * rewritten value is a call, so the rewrite writes the variable once more
   * by a compound assignment, which narrows it to the base type of what the
   * first write narrowed it to: `x = <call>, x += __tsover.any`.
   *
   * A plain write narrows a type with literal members by a primitive to the
   * type itself, `1 | 2 | string` by `number`, which the checker narrows
   * from its base type to `number`. Where the variable is declared with
   * literal types, the second write is a compound-like one instead, which
   * reads nothing but what the call gave: `x = __tsover.value = <call>, x =
   * __tsover.base(__tsover.value) + __tsover.base(__tsover.value)`. `value`
   * is narrowed to what the call gives, and the sum of its `base` is that as
   * a primitive, or `any` for an object (whose type is no literal's).
   *
   * Where the assignment is used, both writes are the arguments of
   * `widened`, which gives the first.
   */
  let value: string | number | bigint | boolean | symbol | object | null | undefined;
  function base<T>(
    value: T,
  ): T extends string ? string : T extends bigint ? bigint : T extends number ? number : any;
  function widened<T>(value: T, write: unknown): T;

  // ---- What the middleware reports ----------------------------------------

  /**
   * The diagnostics the stock checker reports on an operator expression, as
   * the `this` type of the method the rewritten code calls. `D` is a union of
   * entries; the middleware recognises the name and reports each one:
   *
   * - `['nullish', side, 'null' | 'undefined']`: the operand may be null or
   *   undefined (TS18047-TS18050, TS2531-TS2533).
   * - `['unknown', side]`: the operand is `unknown` (TS18046, TS2571).
   * - `['arithmetic', side]`: the operand is not a number, bigint or enum
   *   (TS2362, TS2363).
   * - `['symbol', side]`: `+` on a symbol (TS2469).
   * - `['operands', left, right, 'as-is' | 'base']`: the operator does not
   *   apply to the two types, printed as they are or widened (TS2365).
   * - `['pairs', lefts, rights, 'as-is' | 'base']`: nor to any pair of a
   *   member of the one union and a member of the other (see `Compact`).
   * - `['assign', value, target]`: a compound assignment's value does not fit
   *   the type its target is read as (TS2322).
   * - `['disabled']`: overloading is turned off by `tsover-runtime/disable`
   *   although an operand has an overload (warning TS95199).
   * - `['outside']`: an operand of an operator outside scopes has an
   *   overload of it (warning TS95198, see `OutsideOf`).
   * - `['forced']`: nothing in itself; asked for by the rewrite when the
   *   stock checker reports something about the operator's syntax.
   */
  interface Report<D> {
    readonly __tsover_report: D;
  }
  type ReportOf<E> = [E] extends [never] ? unknown : Report<E>;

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
  /** The checker removes null and undefined with `NonNullable`, and prints it so. */
  type NonNullType<T> = [T] extends [null | undefined]
    ? any
    : Strict extends true
      ? NonNullable<T>
      : T;

  type NonNullDiagnostics<F, Side> = [F] extends [never]
    ? []
    : [F] extends ['unknown']
      ? [['unknown', Side]]
      : [['nullish', Side, F]];

  /** How an operand prints once `checkNonNullType` is done with it. */
  type Shown<D, T, F, G> = G extends true ? ([F] extends [never] ? D : NonNullable<D>) : T;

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
   * already seen, it has ended. Up to 24 generic signatures are followed:
   * signatures declared before more of them are not found.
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
  type Stalled<F, Seen, Acc extends unknown[], G extends unknown[]> = G['length'] extends 24
    ? Generic<Acc>
    : FromEnd<Seen & F, [...G, 0, 0]['length']> extends infer E
      ? [E] extends [never]
        ? Acc
        : Acc extends [
              [infer A, infer B, infer Result, unknown, infer P extends unknown[]],
              ...infer Rest,
            ]
          ? Includes<Acc, E> extends true
            ? // Over. If one further is the last signature found once more, that
              // is either generic and the method's first signature, or the
              // method's only signature. Only a non-generic one is identical
              // to its own base signature. (A generic one may well be
              // assignable to it, and the other way round.)
              SameSignature<E, Acc[0]> extends true
              ? Equals<F, (...args: P) => Result> extends true
                ? Acc
                : [[A, B, Result, true, P], ...Rest]
              : Acc
            : Discover<F, Seen, [[A, B, Result, true, P], ...Rest], [...G, 0], E>
          : Acc
      : never;

  /** The last signature found, marked generic. */
  type Generic<Acc extends unknown[]> = Acc extends [
    [infer A, infer B, infer Result, unknown, infer P],
    ...infer Rest,
  ]
    ? [[A, B, Result, true, P], ...Rest]
    : Acc;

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
  /**
   * The `N`th call signature of `X` counted from the end, inferred from. One
   * pattern per position: an object type with `N` call signatures.
   */
  type FromEnd<X, N> = N extends 1
    ? X extends (...args: infer P) => infer Result
      ? Found<P, Result>
      : never
    : N extends 2
      ? X extends {
          (...args: infer P): infer Result;
          (...args: never): unknown;
        }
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
          : N extends 5
            ? X extends {
                (...args: infer P): infer Result;
                (...args: never): unknown;
                (...args: never): unknown;
                (...args: never): unknown;
                (...args: never): unknown;
              }
              ? Found<P, Result>
              : never
            : N extends 6
              ? X extends {
                  (...args: infer P): infer Result;
                  (...args: never): unknown;
                  (...args: never): unknown;
                  (...args: never): unknown;
                  (...args: never): unknown;
                  (...args: never): unknown;
                }
                ? Found<P, Result>
                : never
              : N extends 7
                ? X extends {
                    (...args: infer P): infer Result;
                    (...args: never): unknown;
                    (...args: never): unknown;
                    (...args: never): unknown;
                    (...args: never): unknown;
                    (...args: never): unknown;
                    (...args: never): unknown;
                  }
                  ? Found<P, Result>
                  : never
                : N extends 8
                  ? X extends {
                      (...args: infer P): infer Result;
                      (...args: never): unknown;
                      (...args: never): unknown;
                      (...args: never): unknown;
                      (...args: never): unknown;
                      (...args: never): unknown;
                      (...args: never): unknown;
                      (...args: never): unknown;
                    }
                    ? Found<P, Result>
                    : never
                  : N extends 9
                    ? X extends {
                        (...args: infer P): infer Result;
                        (...args: never): unknown;
                        (...args: never): unknown;
                        (...args: never): unknown;
                        (...args: never): unknown;
                        (...args: never): unknown;
                        (...args: never): unknown;
                        (...args: never): unknown;
                        (...args: never): unknown;
                      }
                      ? Found<P, Result>
                      : never
                    : N extends 10
                      ? X extends {
                          (...args: infer P): infer Result;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                          (...args: never): unknown;
                        }
                        ? Found<P, Result>
                        : never
                      : N extends 11
                        ? X extends {
                            (...args: infer P): infer Result;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                            (...args: never): unknown;
                          }
                          ? Found<P, Result>
                          : never
                        : N extends 12
                          ? X extends {
                              (...args: infer P): infer Result;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                              (...args: never): unknown;
                            }
                            ? Found<P, Result>
                            : never
                          : N extends 13
                            ? X extends {
                                (...args: infer P): infer Result;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                                (...args: never): unknown;
                              }
                              ? Found<P, Result>
                              : never
                            : N extends 14
                              ? X extends {
                                  (...args: infer P): infer Result;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                  (...args: never): unknown;
                                }
                                ? Found<P, Result>
                                : never
                              : N extends 15
                                ? X extends {
                                    (...args: infer P): infer Result;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                    (...args: never): unknown;
                                  }
                                  ? Found<P, Result>
                                  : never
                                : N extends 16
                                  ? X extends {
                                      (...args: infer P): infer Result;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                      (...args: never): unknown;
                                    }
                                    ? Found<P, Result>
                                    : never
                                  : N extends 17
                                    ? X extends {
                                        (...args: infer P): infer Result;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                        (...args: never): unknown;
                                      }
                                      ? Found<P, Result>
                                      : never
                                    : N extends 18
                                      ? X extends {
                                          (...args: infer P): infer Result;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                          (...args: never): unknown;
                                        }
                                        ? Found<P, Result>
                                        : never
                                      : N extends 19
                                        ? X extends {
                                            (...args: infer P): infer Result;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                            (...args: never): unknown;
                                          }
                                          ? Found<P, Result>
                                          : never
                                        : N extends 20
                                          ? X extends {
                                              (...args: infer P): infer Result;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                              (...args: never): unknown;
                                            }
                                            ? Found<P, Result>
                                            : never
                                          : N extends 21
                                            ? X extends {
                                                (...args: infer P): infer Result;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                                (...args: never): unknown;
                                              }
                                              ? Found<P, Result>
                                              : never
                                            : N extends 22
                                              ? X extends {
                                                  (...args: infer P): infer Result;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                  (...args: never): unknown;
                                                }
                                                ? Found<P, Result>
                                                : never
                                              : N extends 23
                                                ? X extends {
                                                    (...args: infer P): infer Result;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                    (...args: never): unknown;
                                                  }
                                                  ? Found<P, Result>
                                                  : never
                                                : N extends 24
                                                  ? X extends {
                                                      (...args: infer P): infer Result;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                      (...args: never): unknown;
                                                    }
                                                    ? Found<P, Result>
                                                    : never
                                                  : N extends 25
                                                    ? X extends {
                                                        (...args: infer P): infer Result;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                        (...args: never): unknown;
                                                      }
                                                      ? Found<P, Result>
                                                      : never
                                                    : N extends 26
                                                      ? X extends {
                                                          (...args: infer P): infer Result;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                          (...args: never): unknown;
                                                        }
                                                        ? Found<P, Result>
                                                        : never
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

  /**
   * The result of the first signature accepting both operands, boxed as
   * `[result]` so that no result type (`null` without `strictNullChecks`,
   * `unknown`) passes for `false`, no signature.
   *
   * Like the patched checker, a signature is tried without inferring its type
   * arguments: a parameter typed by a type parameter only accepts `any` and
   * `never`. A generic signature is known by its base signature only, so it
   * applies when both operands are `any` or `never`.
   */
  type Match<Sigs, L, R> = Sigs extends [
    [infer A, infer B, infer Result, infer Generic, unknown],
    ...infer Rest,
  ]
    ? (
        Generic extends true
          ? And<AnyOrNever<L>, AnyOrNever<R>>
          : And<Assignable<L, A>, Assignable<R, B>>
      ) extends true
      ? [Result]
      : Match<Rest, L, R>
    : false;
  type AnyOrNever<T> = Or<IsAny<T>, IsNever<T>>;

  type FromRight<L, R, S> = Match<SignaturesOf<R, S>, L, R>;

  /** The boxed result an overload gives one operand pair, or `false`. */
  type Overload<L, R, S> =
    SignaturesOf<L, S> extends infer LS
      ? LS extends []
        ? Settled<FromRight<L, R, S>>
        : Match<LS, L, R> extends infer M
          ? Deferred<M> extends true
            ? Settled<FromRight<L, R, S>>
            : M
          : never
      : never;
  /** The match returned `Symbol.deferOperation`. */
  type Deferred<M> = M extends [infer T] ? IsDefer<T> : false;
  type Settled<M> = Deferred<M> extends true ? false : M;

  /** Some member of `L` or `R` has an overload of the operator. */
  type HasOverload<L, R, S> = Or<
    true extends (L extends L ? (SignaturesOf<L, S> extends [] ? never : true) : never)
      ? true
      : false,
    true extends (R extends R ? (SignaturesOf<R, S> extends [] ? never : true) : never)
      ? true
      : false
  >;

  /**
   * The members of `T`, boxed. `never` is no union to expand: it is an
   * operand type of its own, which overloads may accept.
   */
  type Each<T> = [T] extends [never] ? [never] : T extends unknown ? [T] : never;

  /** Each operand pair that can occur, with what an overload makes of it. */
  type Pairs<L, R, S> =
    Each<L> extends infer EA
      ? EA extends [infer A]
        ? Each<R> extends infer EB
          ? EB extends [infer B]
            ? [A, B, Overload<A, B, S>]
            : never
          : never
        : never
      : never;
  /** `Pairs` for operands of the very same type parameter: only (t, t) can occur. */
  type SamePairs<T, S> =
    Each<T> extends infer E ? (E extends [infer A] ? [A, A, Overload<A, A, S>] : never) : never;

  /** `true` for a union of pairs if an overload resolves any of them. */
  type Overloaded<P> = P extends [unknown, unknown, infer M]
    ? M extends [unknown]
      ? true
      : never
    : never;

  /**
   * One pair of a partly overloaded expression, as `[result, entries]`: its
   * overload, else the builtin operator on the pair, which reports what it
   * finds wrong with it (the patched checker's `checkDeeper`).
   */
  type PairOutcome<O extends Op, P> = P extends [infer A, infer B, infer M]
    ? M extends [infer T]
      ? [T, never]
      : Stock<O, A, B, A, B, false, false> extends [infer T, infer D extends unknown[]]
        ? [T, D[number]]
        : never
    : never;
  type ResultOf<X> = X extends [infer T, unknown] ? T : never;
  type EntriesOf<X> = X extends [unknown, infer E] ? E : never;

  // ---- Putting it together ----------------------------------------------------

  /**
   * `l <op> r`. `L` and `R` are the operand types as written, `LS` / `RS` the
   * types overloads are looked up on (a type parameter's constraint, narrowed
   * where the operand is read), `LG` / `RG` whether the operand is typed by a
   * type parameter.
   */
  type Compute<O extends Op, L, R, LS, RS, LG, RG> = Disabled extends true
    ? Builtin<O, L, R, LS, RS, LG, RG, DisabledWarning<O, LS, RS>>
    : Pairs<LS, RS, Operators[O]> extends infer P
      ? [Overloaded<P>] extends [never]
        ? PairWise<O, LS, RS, P> extends true
          ? Mixed<O, L, R, P, LG, 'builtin'>
          : WithoutOverload<O, L, R, LS, RS, LG, RG, P>
        : Mixed<O, L, R, P, LG, 'overload'>
      : never;

  type SameCompute<O extends Op, T, S> = Disabled extends true
    ? Builtin<O, T, T, S, S, true, true, DisabledWarning<O, S, S>>
    : SamePairs<S, Operators[O]> extends infer P
      ? [Overloaded<P>] extends [never]
        ? PairWise<O, S, S, P> extends true
          ? Mixed<O, T, T, P, true, 'builtin'>
          : WithoutOverload<O, T, T, S, S, true, true, P>
        : Mixed<O, T, T, P, true, 'overload'>
      : never;

  /**
   * No overload resolves a pair, but some operand has one and there are
   * several pairs: the patched checker reports on each pair.
   */
  type PairWise<O extends Op, L, R, P> =
    HasOverload<L, R, Operators[O]> extends true ? (true extends IsUnion<P> ? true : false) : false;
  type IsUnion<T, All = T> = T extends unknown ? ([All] extends [T] ? false : true) : never;

  /**
   * No operand has an overload: the builtin operator on the operands. In a
   * scope the patched checker applies it to each pair of members of a
   * union, and only where a pair fails to the union as a whole: what it
   * rejects of a union, it accepts where it accepts every pair, as the union
   * of what they give. `(number | string) + 1` is `string | number`.
   */
  type WithoutOverload<O extends Op, L, R, LS, RS, LG, RG, P> =
    Stock<O, L, R, LS, RS, LG, RG> extends [infer T, infer D extends unknown[]]
      ? D extends []
        ? Done<O, L, R, T, never, 'builtin', Assignee<O, L, R, LS, RS>, LG>
        : (true extends IsUnion<P> ? PairOutcome<O, P> : never) extends infer X
          ? [X] extends [never]
            ? Done<O, L, R, T, D[number], 'builtin', Assignee<O, L, R, LS, RS>, LG>
            : [EntriesOf<X>] extends [never]
              ? Done<O, L, R, ResultOf<X>, never, 'builtin', Assignee<O, L, R, LS, RS>, LG>
              : Done<O, L, R, T, D[number], 'builtin', Assignee<O, L, R, LS, RS>, LG>
          : never
      : never;

  type Builtin<O extends Op, L, R, LS, RS, LG, RG, Extra extends unknown[]> =
    Stock<O, L, R, LS, RS, LG, RG> extends [infer T, infer D extends unknown[]]
      ? Done<O, L, R, T, D[number] | Extra[number], 'builtin', Assignee<O, L, R, LS, RS>, LG>
      : never;

  /** Each pair resolved through its overload or, failing that, the builtin operator. */
  type Mixed<O extends Op, L, R, P, LG, Via> =
    PairOutcome<O, P> extends infer X
      ? Done<O, L, R, ResultOf<X>, Compact<EntriesOf<X>>, Via, Base<L>, LG>
      : never;

  /**
   * The entries about pairs the operator does not apply to, as few as they
   * can be: the compiler leaves out members of a long union it prints.
   * Pairs with the same right operand become one entry with a union of left
   * operands, and entries with the same left operands one with a union of
   * right operands. `['pairs', lefts, rights, how]` stands for every pair of
   * a left and a right operand.
   */
  type Compact<E> = ByLeft<ByRight<E>>;
  type ByRight<E, All = E> = E extends ['operands', unknown, infer RD, infer F]
    ? ['pairs', LeftsOf<All, RD, F>, RD, F]
    : E;
  type LeftsOf<All, RD, F> = All extends ['operands', infer LD, infer R, F]
    ? Equals<R, RD> extends true
      ? LD
      : never
    : never;
  type ByLeft<E, All = E> = E extends ['pairs', infer LD, unknown, infer F]
    ? ['pairs', LD, RightsOf<All, LD, F>, F]
    : E;
  type RightsOf<All, LD, F> = All extends ['pairs', infer L, infer RD, F]
    ? Equals<L, LD> extends true
      ? RD
      : never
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

  // ---- Operators outside scopes ----------------------------------------------
  //
  // With the `outside` option of the rewrite, check mode leaves an operator
  // outside scopes as it is and passes it through a probe of its operands:
  // `a + b` becomes `__tsover.outside('+', <view of a>, <view of b>)
  // .__tsover_outside(a + b)`. A view is the second view of a reference (see
  // `Helper`), a copy of another operand, or `skip` for the result of an
  // operator: a builtin operator gives a primitive, which has no overloads.
  // The method gives back the expression as it is, and its `this` type
  // reports what the patched checker warned about: an operand has an
  // overload of the operator, which applies only inside a scope (or not at
  // all once `tsover-runtime/disable` is imported). Mode 4 asks for what the
  // stock checker reports on the syntax of the operator expression, which
  // the call around it does not have (see `ForcedOf`).

  /** `['outside']` or `['disabled']`, if the patched checker warned. */
  type OutsideOf<O extends Op, L, R> = Warning<
    O,
    Seen<L>,
    Seen<R>,
    Disabled extends true ? ['disabled'] : ['outside']
  >;
  /** A view: `skip` stands for a primitive. */
  type Seen<T> = Is<T, Skip> extends true ? never : T;
  /** `W`, where an operand has an overload of the operator the builtin one does not stand in for. */
  type Warning<O extends Op, L, R, W> =
    HasOverload<L, R, Operators[O]> extends true
      ? And<PrimitiveLike<L>, And<PrimitiveLike<R>, BuiltinApplies<O, L, R>>> extends true
        ? never
        : W
      : never;
  interface Probe<E> {
    __tsover_outside<T, Mode extends number = 0>(
      this: ReportOf<E | ForcedOf<Mode>>,
      value: T,
      mode?: Mode,
    ): T;
  }
  /**
   * Distributes over operands typed by a type parameter, like `GenericLeft`.
   * An operand typed `never` has no overload, and distributing over it would
   * leave no probe.
   */
  type ProbeOf<O extends Op, L, R, LX = L, RX = R> = [LX] extends [never]
    ? Probe<never> & Untail
    : [RX] extends [never]
      ? Probe<never> & Untail
      : LX extends infer A
        ? RX extends infer B
          ? Probe<OutsideOf<O, A, B>> & Untail
          : never
        : never;
  /** No overload of any operator, on a primitive, which may be branded. */
  type NoOverloads = { readonly [K in Operators[Op] & symbol]?: never };
  /** An operand no probe warns about, told apart without inferring anything. */
  type Plain =
    | ((number | string | bigint | boolean | symbol) & NoOverloads)
    | null
    | undefined
    | Skip;
  /**
   * Probes an operator outside scopes. Most operands are primitives, which
   * the first signature takes without the inference the second needs.
   */
  function outside(operator: Op, lhs: Plain, rhs: Plain): Probe<never> & Untail;
  function outside<O extends Op, L, R>(operator: O, lhs: L, rhs: R): ProbeOf<O, L, R>;

  // ---- The method the rewritten code calls ----------------------------------
  //
  // Its name is the helper's, so that hovering the operator can be answered
  // from it. `Lhs` and `Rhs` show the operand types there, and `Resolution`
  // tells whether an overload is involved (`'overload'`) or the operator is
  // the builtin one (`'builtin'`).
  //
  // Its first argument, left out for a plain binary expression, says what
  // the operator expression is (`Mode`), as flags:
  //
  // - 1: a compound assignment whose value is not used, `a += b;`.
  // - 2: a compound assignment whose value is used. Both are typed alike.
  // - 4 (added): the stock checker reports on the operator's syntax.
  // - 8 (added to 1 or 2): the target is a property access, or a binding
  //   that cannot be assigned. The checker compares the value with what the
  //   target accepts itself (see `Check`).
  // - 16 (added): the right operand starts on a line of its own, in a file
  //   with `@ts-expect-error` or `@ts-ignore` comments. The compiler applies
  //   those by the line a diagnostic starts on, and the stock checker reports
  //   on the right operand where it is, so what is about the right operand is
  //   reported apart, on a receiver on the right operand's line (see
  //   `Right`): `.__tsover_add(16, (__tsover_w, __tsover_r) =>
  //   __tsover_r.__tsover_right())`, or `(__tsover_w, __tsover_r) =>
  //   (t = __tsover_w, __tsover_r.__tsover_right())` for a compound
  //   assignment.
  //
  // A compound assignment `t -= v` becomes
  // `__tsover_sub((t += __tsover.any, t) , v , ...).__tsover_sub(1,
  // (__tsover_w) => t = __tsover_w)`. The target is written where it is: the
  // checker reports there what cannot be read or written, and types the
  // target afterwards as it types it after any compound assignment, as the
  // base type of what it was. Adding `any` has it report nothing else. A copy
  // then reads the target as that base type, as the checker reads a compound
  // assignment's target. A second copy, in a function that never runs, is
  // assigned the value where the checker compares it with what the target
  // accepts (`Check`). It does compare with a literal type where the stock
  // checker compares with its base type; the middleware widens the type it
  // prints and drops the complaint if the value fits that. Elsewhere the value is `never` there, and the method's
  // `this` type carries the comparison with the type the target reads as
  // (`AssignOf`).

  /**
   * `getBaseTypeOfLiteralType`: a literal type widens, an enum member stays
   * itself rather than becoming its enum (a union of all of them, `E`, stays
   * `E`), and anything else stays as it is.
   */
  type Base<T> = T extends null | undefined
    ? T
    : T extends string
      ? Or<Equals<T, string>, And<Equals<T, `${T}`>, Unbranded<T, string>>> extends true
        ? string
        : T
      : T extends number
        ? Or<Equals<T, number>, And<NumericLiteral<T>, Unbranded<T, number>>> extends true
          ? number
          : T
        : T extends bigint
          ? Or<Equals<T, bigint>, And<BigIntLiteral<T>, Unbranded<T, bigint>>> extends true
            ? bigint
            : T
          : T extends boolean
            ? Or<Equals<T, boolean>, Or<Equals<T, true>, Equals<T, false>>> extends true
              ? boolean
              : T
            : T;
  /** `T` is a number literal type, not an enum member or a branded number. */
  type NumericLiteral<T> = `${T & number}` extends `${infer N extends number}`
    ? Equals<T, N>
    : false;
  /** `T` is a bigint literal type, not a branded bigint. */
  type BigIntLiteral<T> = `${T & bigint}` extends `${infer N extends bigint}`
    ? Equals<T, N>
    : false;
  /** `T` has no members its primitive `P` lacks, as a brand would add. */
  type Unbranded<T, P> = Equals<keyof T, keyof P>;
  /** `A` and `B` are the very same type. */
  type Equals<A, B> =
    (<X>() => X extends A ? 1 : 2) extends <X>() => X extends B ? 1 : 2 ? true : false;

  /**
   * What the checker compares a compound assignment's value with: the
   * target's type as read, widened, and without null and undefined if the
   * operator checked it for them (`checkNonNullType` replaces the operand's
   * type).
   */
  type Assignee<O extends Op, L, R, LS, RS> = O extends '+'
    ? Or<Assignable<LS, string>, Assignable<RS, string>> extends true
      ? Base<L>
      : NonNullAssignee<L>
    : NonNullAssignee<L>;
  type NonNullAssignee<L> = And<Strict, IsUnknown<L>> extends true ? any : WithoutNullish<Base<L>>;
  /** `T` without null and undefined, printed as itself if it had none. */
  type WithoutNullish<T> = [Extract<T, null | undefined>] extends [never] ? T : NonNullType<T>;

  /**
   * Entries that keep the checker from comparing a compound assignment's
   * value with its target: `+` that does not apply, an arithmetic operand
   * that is no number.
   */
  type Blocking<O extends Op> = O extends '+'
    ? ['operands' | 'symbol', ...unknown[]]
    : ['arithmetic', ...unknown[]];
  type Blocked<O extends Op, E> = [Extract<E, Blocking<O>>] extends [never] ? false : true;
  type Compound<Mode> = Mode extends
    | 1
    | 2
    | 5
    | 6
    | 9
    | 10
    | 13
    | 14
    | 17
    | 18
    | 21
    | 22
    | 25
    | 26
    | 29
    | 30
    ? true
    : false;
  type ForcedOf<Mode> = Mode extends 4 | 5 | 6 | 13 | 14 | 20 | 21 | 22 | 29 | 30
    ? ['forced']
    : never;
  /** Flag 16: the entries about the right operand are reported apart. */
  type Apart<Mode> = Mode extends 16 | 17 | 18 | 20 | 21 | 22 | 25 | 26 | 29 | 30 ? true : false;
  type OnRight<E> = Extract<E, [unknown, 'right', ...unknown[]]>;
  /** The entries the method's `this` type reports. */
  type Here<E, Mode> = Apart<Mode> extends true ? Exclude<E, OnRight<E>> : E;
  /** Reports the entries about the right operand on the receiver of its call. */
  interface Right<E> {
    __tsover_right(this: ReportOf<E>): void;
  }
  /** What reports the entries about the right operand, when they are apart. */
  type RightOf<E, Mode> = Right<Apart<Mode> extends true ? OnRight<E> : never>;
  /**
   * The checker compares a compound assignment's value with its target
   * itself: the target is a property access (flag 8), whose setter takes
   * the value, or one typed by a type parameter (`G`) or by `never`.
   */
  type ByTarget<L, G, Mode> = Or<
    Mode extends 9 | 10 | 13 | 14 | 25 | 26 | 29 | 30 ? true : false,
    Or<G, IsNever<L>>
  >;
  /** A compound assignment's value that does not fit what its target reads as. */
  type AssignOf<O extends Op, L, T, E, B, G, Mode> =
    Compound<Mode> extends true
      ? Or<ByTarget<L, G, Mode>, Blocked<O, E>> extends true
        ? never
        : Assignable<T, B> extends true
          ? never
          : ['assign', T, Reported<T, B>]
      : never;
  /**
   * The target as an assignability error prints it: without null and
   * undefined, unless the value may be one of them or nothing else is left.
   */
  type Reported<T, B> = [Extract<T, null | undefined>] extends [never]
    ? [NonNullable<B>] extends [never]
      ? B
      : WithoutNullish<B>
    : B;
  /** What the second copy of a compound assignment's target is assigned. */
  type Check<O extends Op, L, T, E, G, Mode> =
    And<ByTarget<L, G, Mode>, Not<Blocked<O, E>>> extends true ? T : never;

  interface Add<L, R, T, E, Via, B, G> {
    __tsover_add<Lhs = L, Rhs = R, Resolution = Via, Mode extends number = 0>(
      this: ReportOf<Here<E | AssignOf<'+', L, T, E, B, G, Mode> | ForcedOf<Mode>, Mode>>,
      mode?: Mode,
      check?: (value: Check<'+', L, T, E, G, Mode>, right: RightOf<E, Mode>) => unknown,
    ): T;
  }
  interface Sub<L, R, T, E, Via, B, G> {
    __tsover_sub<Lhs = L, Rhs = R, Resolution = Via, Mode extends number = 0>(
      this: ReportOf<Here<E | AssignOf<'-', L, T, E, B, G, Mode> | ForcedOf<Mode>, Mode>>,
      mode?: Mode,
      check?: (value: Check<'-', L, T, E, G, Mode>, right: RightOf<E, Mode>) => unknown,
    ): T;
  }
  interface Mul<L, R, T, E, Via, B, G> {
    __tsover_mul<Lhs = L, Rhs = R, Resolution = Via, Mode extends number = 0>(
      this: ReportOf<Here<E | AssignOf<'*', L, T, E, B, G, Mode> | ForcedOf<Mode>, Mode>>,
      mode?: Mode,
      check?: (value: Check<'*', L, T, E, G, Mode>, right: RightOf<E, Mode>) => unknown,
    ): T;
  }
  interface Div<L, R, T, E, Via, B, G> {
    __tsover_div<Lhs = L, Rhs = R, Resolution = Via, Mode extends number = 0>(
      this: ReportOf<Here<E | AssignOf<'/', L, T, E, B, G, Mode> | ForcedOf<Mode>, Mode>>,
      mode?: Mode,
      check?: (value: Check<'/', L, T, E, G, Mode>, right: RightOf<E, Mode>) => unknown,
    ): T;
  }
  interface Pow<L, R, T, E, Via, B, G> {
    __tsover_pow<Lhs = L, Rhs = R, Resolution = Via, Mode extends number = 0>(
      this: ReportOf<Here<E | AssignOf<'**', L, T, E, B, G, Mode> | ForcedOf<Mode>, Mode>>,
      mode?: Mode,
      check?: (value: Check<'**', L, T, E, G, Mode>, right: RightOf<E, Mode>) => unknown,
    ): T;
  }
  interface Mod<L, R, T, E, Via, B, G> {
    __tsover_mod<Lhs = L, Rhs = R, Resolution = Via, Mode extends number = 0>(
      this: ReportOf<Here<E | AssignOf<'%', L, T, E, B, G, Mode> | ForcedOf<Mode>, Mode>>,
      mode?: Mode,
      check?: (value: Check<'%', L, T, E, G, Mode>, right: RightOf<E, Mode>) => unknown,
    ): T;
  }
  interface Results<L, R, T, E, Via, B, G> {
    '+': Add<L, R, T, E, Via, B, G>;
    '-': Sub<L, R, T, E, Via, B, G>;
    '*': Mul<L, R, T, E, Via, B, G>;
    '/': Div<L, R, T, E, Via, B, G>;
    '**': Pow<L, R, T, E, Via, B, G>;
    '%': Mod<L, R, T, E, Via, B, G>;
  }
  type Done<O extends Op, L, R, T, E, Via, B, LG> = Results<L, R, T, E, Via, B, LG>[O];

  // ---- Operands typed by a type parameter -----------------------------------
  //
  // The helpers return a conditional type distributing over such an operand.
  // `L` and `R` are the operand types as written; the defaulted `LX` and `RX`
  // are what they distribute over, and the checker substitutes the constraint
  // for them (and only for them) once a member is read. `infer` makes an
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
  type GenericLeft<O extends Op, L, R, RS, RG, LX = L> = LX extends infer A
    ? Compute<O, L, R, A, RS, true, RG> & Untail
    : never;
  type GenericRight<O extends Op, L, R, LS, LG, RX = R> = RX extends infer B
    ? Compute<O, L, R, LS, B, LG, true> & Untail
    : never;
  type GenericBoth<O extends Op, L, R, LX = L, RX = R> = LX extends infer A
    ? GenericBothRight<O, L, R, A, RX>
    : never;
  /** The second half of `GenericBoth`, named so that it prints well on its own. */
  type GenericBothRight<O extends Op, L, R, A, RX> = RX extends infer B
    ? Compute<O, L, R, A, B, true, true> & Untail
    : never;
  type SameGeneric<O extends Op, T, X = T> = X extends infer A
    ? SameCompute<O, T, A> & Untail
    : never;

  /**
   * An operand as written, unless that is the literal `null` or `undefined`
   * read as `any` (see `nul`): then its second view `V`.
   */
  type Lit<T, V> =
    IsAny<T> extends true
      ? [V] extends [null | undefined]
        ? IsAny<V> extends true
          ? T
          : V
        : T
      : T;

  /**
   * The helpers. The rewrite passes each operand twice: as written, and, for
   * a reference, a second time with a non-generic contextual type
   * (`satisfies unknown`), which makes the checker read a type parameter with
   * a union constraint as that constraint, narrowed where it is read. That is
   * the type the patched checker looked overloads up on. Other operands get
   * `skip` for a second view, and when both do, the two are left out.
   *
   * Each operand is then concrete (`C`: overloads are looked up on it), typed
   * by a type parameter with a concrete second view (`U`: overloads are
   * looked up on the view), or generic (`G`: overloads are looked up on its
   * constraint, see `GenericLeft`). The overloads are tried in that order,
   * left before right. Two operands of the very same type parameter only
   * ever pair up member by member, whichever of them has a second view (an
   * asserted operand, `x!` or `x as T`, has none).
   */
  interface Helper<O extends Op> {
    <L extends Operand, R extends Operand, LT = Skip, RT = Skip>(
      lhs: L & Concrete<L>,
      rhs: R & Concrete<R>,
      lt?: LT,
      rt?: RT,
    ): Compute<O, Lit<L, LT>, Lit<R, RT>, Lit<L, LT>, Lit<R, RT>, false, false>;
    <L extends Operand, R, LT, RT extends Operand>(
      lhs: L & Concrete<L>,
      rhs: R,
      lt: LT,
      rt: RT & Concrete<RT>,
    ): Compute<O, Lit<L, LT>, R, Lit<L, LT>, RT, false, true>;
    <L extends Operand, R, LT = Skip>(
      lhs: L & Concrete<L>,
      rhs: R,
      lt?: LT,
      rt?: unknown,
    ): GenericRight<O, Lit<L, LT>, R, Lit<L, LT>, false>;
    <L, R extends Operand, LT extends Operand, RT = Skip>(
      lhs: L,
      rhs: R & Concrete<R>,
      lt: LT & Concrete<LT>,
      rt?: RT,
    ): Compute<O, L, Lit<R, RT>, LT, Lit<R, RT>, true, false>;
    <L, R, LT extends Operand>(
      lhs: L & NoInfer<R>,
      rhs: R & NoInfer<L>,
      lt: LT & Concrete<LT>,
      rt: unknown,
    ): SameCompute<O, L, LT>;
    <L, R, LT extends Operand, RT extends Operand>(
      lhs: L,
      rhs: R,
      lt: LT & Concrete<LT>,
      rt: RT & Concrete<RT>,
    ): Compute<O, L, R, LT, RT, true, true>;
    <L, R, LT extends Operand>(
      lhs: L,
      rhs: R,
      lt: LT & Concrete<LT>,
      rt?: unknown,
    ): GenericRight<O, L, R, LT, true>;
    <L, R extends Operand, RT = Skip>(
      lhs: L,
      rhs: R & Concrete<R>,
      lt?: unknown,
      rt?: RT,
    ): GenericLeft<O, L, Lit<R, RT>, Lit<R, RT>, false>;
    // After the overload above: `any` passes for the very same type.
    <L, R, RT extends Operand>(
      lhs: L & NoInfer<R>,
      rhs: R & NoInfer<L>,
      lt: unknown,
      rt: RT & Concrete<RT>,
    ): SameCompute<O, L, RT>;
    <L, R, RT extends Operand>(
      lhs: L,
      rhs: R,
      lt: unknown,
      rt: RT & Concrete<RT>,
    ): GenericLeft<O, L, R, RT, true>;
    <L, R>(lhs: L & NoInfer<R>, rhs: R & NoInfer<L>, lt?: unknown, rt?: unknown): SameGeneric<O, L>;
    <L, R>(lhs: L, rhs: R, lt?: unknown, rt?: unknown): GenericBoth<O, L, R>;
  }
}

// oxlint-disable no-var -- only `var` declarations are properties of `globalThis`, which the rewrite calls them through where a local name would shadow them
declare var __tsover_add: __tsover.Helper<'+'>;
declare var __tsover_sub: __tsover.Helper<'-'>;
declare var __tsover_mul: __tsover.Helper<'*'>;
declare var __tsover_div: __tsover.Helper<'/'>;
declare var __tsover_pow: __tsover.Helper<'**'>;
declare var __tsover_mod: __tsover.Helper<'%'>;
// oxlint-enable no-var
