type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

/**
 * Compile-time assertion that a value has exactly the type `Expected`.
 * A mismatch is reported as a type error on the argument.
 */
export declare function expectType<Expected>(): <Actual>(
  value: Actual & ([Equal<Expected, Actual>] extends [true] ? unknown : { expected: Expected }),
) => void;
