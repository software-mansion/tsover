// Ported from packages/tsover/tests/branded-numbers.test.ts.
import { Operator } from 'tsover-runtime';
import { expectType } from '../shared/expect';

type F32 = F32Class & number;
declare class F32Class {
  [Operator.plus](lhs: F32, rhs: F32): F32;
  [Operator.plus](lhs: F32, rhs: number): F32;
  valueOf(): number;
}

declare const scalar: F32;

export function inScope() {
  'use tsover';
  // In a tsover scope, branded types respect overloads.
  expectType<F32>()(scalar + 1);
  expectType<F32>()(scalar + scalar);
  // No overload for minus: the brand is still a number.
  expectType<number>()(scalar - 1);
}

// Outside of a tsover scope, the branded types behave as plain numbers.
expectType<number>()(scalar + 1);
