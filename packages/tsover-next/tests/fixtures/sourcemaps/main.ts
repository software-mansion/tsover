'use tsover';
import { Operator } from 'tsover-runtime';

export class Num {
  value: number;
  constructor(value: number) {
    this.value = value;
  }
  [Operator.plus](lhs: Num, rhs: Num): Num {
    return new Num(lhs.value + rhs.value);
  }
}

const one = new Num(1);
// The point is a token after a rewritten operator on the same line.
// prettier-ignore
export const total = one + one + one, marker = one;
