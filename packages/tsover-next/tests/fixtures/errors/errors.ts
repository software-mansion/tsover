import { Vec2f, Vec3f } from '../shared/vec';

export function mismatched(a: Vec2f, b: Vec3f) {
  'use tsover';
  return a + b;
}

export function noSuchOverload(a: Vec2f) {
  'use tsover';
  return a - a;
}

export function scalarWithoutOverload(a: Vec2f) {
  'use tsover';
  a += 1;
  return a;
}

export function builtinStillChecked(text: string) {
  'use tsover';
  return text - 2;
}

// Ported from packages/tsover/tests/vector.test.ts: `right` is still broad
// here, so the overload is not guaranteed.
export function broadRight<T extends Vec2f | number>(left: T, right: T): T {
  'use tsover';
  if (typeof left !== 'number') {
    return left + right;
  }
  return left;
}

export function unrelatedErrorsKeepTheirPlace(a: Vec2f, b: Vec2f) {
  'use tsover';
  const sum: string = a + b;
  return sum + missing;
}
