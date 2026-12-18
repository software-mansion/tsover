// Operands typed by a type parameter resolve through its constraint, like the
// patched checker did. Every `expectType` is a compile-time assertion of the
// exact type, so this project type-checking cleanly is the test.
import { expectType } from '../shared/expect';
import { Vec2f, Vec3f } from '../shared/vec';

export function scale<T extends Vec2f>(v: T) {
  'use tsover';
  return v * 2;
}

export function scaleFromTheLeft<T extends Vec2f>(v: T) {
  'use tsover';
  return 2 * v;
}

export function double<T extends Vec2f>(v: T) {
  'use tsover';
  return v + v;
}

export function sum<T extends Vec2f>(v: T, w: Vec2f) {
  'use tsover';
  return v + w;
}

export function sumOfTwoParameters<T extends Vec2f, U extends Vec2f>(v: T, w: U) {
  'use tsover';
  return v + w;
}

export function exact<T extends Vec2f>(v: T, w: T, plain: Vec2f) {
  'use tsover';
  expectType<Vec2f>()(v * 2);
  expectType<Vec2f>()(2 * v);
  expectType<Vec2f>()(v + v);
  expectType<Vec2f>()(v + w);
  expectType<Vec2f>()(v + plain);
  expectType<Vec2f>()(plain + v);
  expectType<Vec2f>()(v * v);
  expectType<Vec2f>()(v ** 2);
  expectType<Vec2f>()((v + w) * 0.5 + v);
  let acc = plain;
  acc += v;
  acc *= 2;
  expectType<Vec2f>()(acc);
}

export function inferred<T extends Vec2f>(v: T) {
  'use tsover';
  const scaled = v * 2;
  expectType<Vec2f>()(scaled);
  return scaled;
}

export function chainOfConstraints<T extends Vec2f, U extends T>(v: U, w: T) {
  'use tsover';
  expectType<Vec2f>()(v * 2);
  expectType<Vec2f>()(v + w);
  return v + v;
}

export function numericParameter<N extends number>(n: N, m: N) {
  'use tsover';
  expectType<number>()(n * 2);
  expectType<number>()(n + m);
  expectType<number>()(n ** n);
  expectType<string>()(n + 'px');
  return n * 2;
}

export function unionConstraint<T extends Vec2f | Vec3f>(vec: T, make: () => T) {
  'use tsover';
  expectType<Vec2f | Vec3f>()(vec * 2);
  expectType<Vec2f | Vec3f>()(vec * vec);
  // Not a reference, so control flow plays no part.
  expectType<Vec2f | Vec3f>()(make() * 2);
  if (vec instanceof Vec2f) {
    expectType<Vec2f>()(vec + vec);
    expectType<Vec2f>()(vec * 2);
  } else {
    expectType<Vec3f>()(vec * 2);
  }
}

export function unionWithNumber<T extends Vec2f | number>(value: T) {
  'use tsover';
  if (typeof value === 'number') {
    expectType<number>()(value * 2);
  } else {
    expectType<Vec2f>()(value * 2);
  }
  return value * 2;
}

export function nonReference<T extends Vec2f>(make: () => T, pick: { v: T }) {
  'use tsover';
  expectType<Vec2f>()(make() * 2);
  expectType<Vec2f>()(pick.v + make());
}

export function unreachable(value: string) {
  'use tsover';
  if (typeof value !== 'string') {
    // `value` is `never` here. That is not an operator error, and the
    // result is a `number`, as without the directive.
    expectType<number>()(value * 2);
  }
}

// Inferred return types of exported generic functions are what the
// declaration file says.
export const halves = <T extends Vec2f>(v: T) => {
  'use tsover';
  return v * 0.5;
};
