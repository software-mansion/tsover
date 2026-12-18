// Operator methods with many overloads. The first signature that accepts
// both operands wins, in declaration order.
import { Operator } from 'tsover-runtime';
import { expectType } from '../shared/expect';

interface Tag<N extends number> {
  readonly tag: N;
}
interface Out<N extends number> {
  readonly out: N;
}

/** 24 overloads; only the last accepts `Tag<23>`. */
export declare class Many {
  [Operator.plus](lhs: Many, rhs: Tag<0>): Out<0>;
  [Operator.plus](lhs: Many, rhs: Tag<1>): Out<1>;
  [Operator.plus](lhs: Many, rhs: Tag<2>): Out<2>;
  [Operator.plus](lhs: Many, rhs: Tag<3>): Out<3>;
  [Operator.plus](lhs: Many, rhs: Tag<4>): Out<4>;
  [Operator.plus](lhs: Many, rhs: Tag<5>): Out<5>;
  [Operator.plus](lhs: Many, rhs: Tag<6>): Out<6>;
  [Operator.plus](lhs: Many, rhs: Tag<7>): Out<7>;
  [Operator.plus](lhs: Many, rhs: Tag<8>): Out<8>;
  [Operator.plus](lhs: Many, rhs: Tag<9>): Out<9>;
  [Operator.plus](lhs: Many, rhs: Tag<10>): Out<10>;
  [Operator.plus](lhs: Many, rhs: Tag<11>): Out<11>;
  [Operator.plus](lhs: Many, rhs: Tag<12>): Out<12>;
  [Operator.plus](lhs: Many, rhs: Tag<13>): Out<13>;
  [Operator.plus](lhs: Many, rhs: Tag<14>): Out<14>;
  [Operator.plus](lhs: Many, rhs: Tag<15>): Out<15>;
  [Operator.plus](lhs: Many, rhs: Tag<16>): Out<16>;
  [Operator.plus](lhs: Many, rhs: Tag<17>): Out<17>;
  [Operator.plus](lhs: Many, rhs: Tag<18>): Out<18>;
  [Operator.plus](lhs: Many, rhs: Tag<19>): Out<19>;
  [Operator.plus](lhs: Many, rhs: Tag<20>): Out<20>;
  [Operator.plus](lhs: Many, rhs: Tag<21>): Out<21>;
  [Operator.plus](lhs: Many, rhs: Tag<22>): Out<22>;
  [Operator.plus](lhs: Many, rhs: Tag<23>): Out<23>;
}

/** The 1st and the 15th overload both accept a number. */
export declare class Both {
  [Operator.star](lhs: Both, rhs: number): Out<1>;
  [Operator.star](lhs: Both, rhs: Tag<2>): Out<2>;
  [Operator.star](lhs: Both, rhs: Tag<3>): Out<3>;
  [Operator.star](lhs: Both, rhs: Tag<4>): Out<4>;
  [Operator.star](lhs: Both, rhs: Tag<5>): Out<5>;
  [Operator.star](lhs: Both, rhs: Tag<6>): Out<6>;
  [Operator.star](lhs: Both, rhs: Tag<7>): Out<7>;
  [Operator.star](lhs: Both, rhs: Tag<8>): Out<8>;
  [Operator.star](lhs: Both, rhs: Tag<9>): Out<9>;
  [Operator.star](lhs: Both, rhs: Tag<10>): Out<10>;
  [Operator.star](lhs: Both, rhs: Tag<11>): Out<11>;
  [Operator.star](lhs: Both, rhs: Tag<12>): Out<12>;
  [Operator.star](lhs: Both, rhs: Tag<13>): Out<13>;
  [Operator.star](lhs: Both, rhs: Tag<14>): Out<14>;
  [Operator.star](lhs: Both, rhs: number | string): Out<15>;
  [Operator.star](lhs: Both, rhs: Tag<16>): Out<16>;
  [Operator.star](lhs: Both, rhs: Tag<17>): Out<17>;
  [Operator.star](lhs: Both, rhs: Tag<18>): Out<18>;
  [Operator.star](lhs: Both, rhs: Tag<19>): Out<19>;
  [Operator.star](lhs: Both, rhs: Tag<20>): Out<20>;
}

export function lastOfMany(many: Many, tag: Tag<23>, early: Tag<12>) {
  'use tsover';
  expectType<Out<23>>()(many + tag);
  expectType<Out<12>>()(many + early);
  // Only the last 12 overloads used to be seen.
  expectType<Out<0>>()(many + { tag: 0 as const });
}

export function firstWins(both: Both, tag: Tag<14>, last: Tag<20>) {
  'use tsover';
  // Not the 15th, which accepts a number too.
  expectType<Out<1>>()(both * 1);
  expectType<Out<15>>()(both * 'x');
  expectType<Out<14>>()(both * tag);
  expectType<Out<20>>()(both * last);
}

export function throughAConstraint<M extends Many>(many: M, tag: Tag<23>) {
  'use tsover';
  expectType<Out<23>>()(many + tag);
  return many + tag;
}
