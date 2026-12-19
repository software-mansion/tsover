import { expectType } from '../shared/expect';
import { V2, V3 } from './vectors';

// Like the patched checker, tsover tries a generic signature of an operator
// method without inferring its type arguments: it is known by its base
// signature, and takes only operands typed `any` or `never`. Other operands
// get the builtin operator.

export function sameType(a: V2, b: V2, c: V3, d: V3) {
  'use tsover';
  return [a + b, c + d];
}

export function genericInOneOperand(a: V2, c: V3) {
  'use tsover';
  return [a - 1, c - 1];
}

export function genericAfterNonGeneric(a: V2, b: V2, c: V3) {
  'use tsover';
  // The non-generic signature applies...
  expectType<V2>()(a * 2);
  expectType<V3>()(c * 3);
  // ...the generic one does not.
  return [a * b, a * c];
}

export function unionOperands(u: V2 | V3) {
  'use tsover';
  // Each pair of members fails on its own.
  return u + u;
}

export function typeParameter<T extends V2>(v: T, w: T) {
  'use tsover';
  return v + w;
}

export function builtin(n: number) {
  'use tsover';
  expectType<number>()(n * 2);
}
