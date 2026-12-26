'use tsover';
import type { Operator } from 'tsover-runtime';

type F = number & { [key in typeof Operator.plus]: (a: F, b: F) => F };

function sum(__tsover_add: F) {
  return __tsover_add + __tsover_add;
}

export const result = sum(1 as F);
export const key = typeof Symbol.operatorPlus;
