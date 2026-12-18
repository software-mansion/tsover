'use tsover';

import { Vec2f } from '../shared/vec';

// The operands are typed by type parameters whose constraint has an overload.
export function scale<T extends Vec2f>(v: T) {
  return v * 2;
}

export function sum<T extends Vec2f>(v: T, w: T) {
  return v + w;
}

// Without an overload to turn off, there is nothing to warn about.
export function numbers<N extends number>(n: N) {
  return n * 2;
}
