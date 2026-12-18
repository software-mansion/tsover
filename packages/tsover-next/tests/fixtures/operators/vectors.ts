// Ported from packages/tsover/tests/vector.test.ts. Every `expectType` is a
// compile-time assertion, so this project type-checking cleanly is the test.
import { expectType } from '../shared/expect';
import { Vec2f, Vec3f } from '../shared/vec';

export function plus() {
  'use tsover';
  expectType<Vec2f>()(new Vec2f(1, 2) + new Vec2f(3, 4));
}

export function percent() {
  'use tsover';
  expectType<Vec2f>()(new Vec2f(2.5, 6) % new Vec2f(1, 5));
}

export function power() {
  'use tsover';
  expectType<Vec2f>()(new Vec2f(2, 3) ** new Vec2f(-1, 2));
  expectType<Vec2f>()(new Vec2f(2, 3) ** 2);
}

export function scalarOnEitherSide(vec: Vec2f) {
  'use tsover';
  expectType<Vec2f>()(vec * 2);
  // The left operand has no overload, so the right one's is used.
  expectType<Vec2f>()(2 * vec);
}

export function union(value: Vec2f | number): Vec2f | number {
  'use tsover';
  const result = value * 2;
  expectType<Vec2f | number>()(result);
  return result;
}

export function unionConstraint<T extends Vec2f | Vec3f>(vec: T): T {
  'use tsover';
  // Two reads of one value: only (Vec2f, Vec2f) and (Vec3f, Vec3f) can occur.
  const result = vec * vec;
  expectType<Vec2f | Vec3f>()(result);
  return result as T;
}

export function narrowedToVector<T extends Vec2f | number>(value: T): Vec2f | number {
  'use tsover';
  if (typeof value !== 'number') {
    const result = value + value;
    expectType<Vec2f>()(result);
    return result;
  }
  return value;
}

export function narrowedToNumber<T extends Vec2f | number>(value: T): Vec2f | number {
  'use tsover';
  if (typeof value === 'number') {
    expectType<number>()(value + value);
    const result = value + 1;
    expectType<number>()(result);
    return result;
  }
  return value;
}

export function typeParameter<T extends Vec2f>(vec: T): Vec2f {
  'use tsover';
  // The result stays a deferred type until T is known, but it is usable as
  // what the overload returns.
  const result: Vec2f = vec * 2;
  return result;
}

export function chained(a: Vec2f, b: Vec2f, t: number) {
  'use tsover';
  expectType<Vec2f>()(a * (1 - t) + b * t);
  expectType<Vec2f>()((a + b) * 0.5 + a);
}

export function compoundAssignment(position: Vec2f, velocity: Vec2f, dt: number) {
  'use tsover';
  position += velocity * dt;
  position *= 2;
  expectType<Vec2f>()(position);

  const body = { position };
  body.position += velocity;
  expectType<Vec2f>()(body.position);
  return position;
}

export function gpu(a: Vec2f, b: Vec2f) {
  'use gpu';
  expectType<Vec2f>()(a + b);
}

export function nested() {
  'use tsover';
  // Scopes are lexical: inner functions inherit them.
  return (a: Vec2f, b: Vec2f) => expectType<Vec2f>()(a + b);
}
