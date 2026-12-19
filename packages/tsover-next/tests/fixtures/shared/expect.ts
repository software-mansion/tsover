type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;
type IsAny<T> = 0 extends 1 & T ? true : false;

/**
 * Compile-time assertion that a value has exactly the type `Expected`.
 * A mismatch is reported as a type error on the argument. `any` passes only
 * for `any`: it would be assignable to anything else.
 */
export declare function expectType<Expected>(): <Actual>(
  value: [IsAny<Actual>, IsAny<Expected>] extends [true, false]
    ? never
    : Actual & ([Equal<Expected, Actual>] extends [true] ? unknown : { expected: Expected }),
) => void;
