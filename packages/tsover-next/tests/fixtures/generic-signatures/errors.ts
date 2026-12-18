import { V2, V3 } from './vectors';

export function differentTypes(a: V2, c: V3) {
  'use tsover';
  // `T` cannot be both: no overload applies.
  return a + c;
}

export function wrongScalar(a: V2) {
  'use tsover';
  return a - 'one';
}
