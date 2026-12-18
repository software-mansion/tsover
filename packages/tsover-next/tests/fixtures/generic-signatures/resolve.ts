import { expectType } from '../shared/expect';
import { V2, V3 } from './vectors';

export function sameType(a: V2, b: V2, c: V3, d: V3) {
  'use tsover';
  expectType<V2>()(a + b);
  expectType<V3>()(c + d);
}

export function genericInOneOperand(a: V2, c: V3) {
  'use tsover';
  expectType<V2>()(a - 1);
  expectType<V3>()(c - 1);
}

export function genericAfterNonGeneric(a: V2, b: V2, c: V3, d: V3) {
  'use tsover';
  expectType<V2>()(a * 2);
  // Not inferred: relating an overloaded method to a signature, the checker
  // erases the type parameters of its signatures. A generic signature among
  // overloads is resolved through its constraints, as its base signature.
  expectType<V2 | V3>()(a * b);
  expectType<V2 | V3>()(c * d);
  expectType<V2 | V3>()(a * c);
}

export function unionOperands(u: V2 | V3) {
  'use tsover';
  // Two reads of one value: only (V2, V2) and (V3, V3) can occur.
  expectType<V2 | V3>()(u + u);
}

export function typeParameter<T extends V2>(v: T, w: T) {
  'use tsover';
  expectType<V2>()(v + w);
}

export function builtin(n: number) {
  'use tsover';
  expectType<number>()(n * 2);
}
