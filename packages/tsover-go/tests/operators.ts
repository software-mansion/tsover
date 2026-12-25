'use tsover';

import type { TsoverEnabled } from './runtime';

export const enabled: TsoverEnabled = true;
interface Vector {
  [Symbol.operatorPlus](a: Vector, b: Vector): Vector;
  [Symbol.operatorMinus](a: Vector, b: Vector): Vector;
  [Symbol.operatorStar](a: Vector, b: number): Vector;
  [Symbol.operatorStar](a: number, b: Vector): Vector;
  [Symbol.operatorSlash](a: Vector, b: number): Vector;
  [Symbol.operatorPercent](a: Vector, b: number): Vector;
  [Symbol.operatorStarStar](a: Vector, b: number): Vector;
}
declare let v: Vector;
export const result = v + v;
export const right = 2 * v;
v += v;
v -= v;
v *= 2;
v /= 2;
v %= 2;
v **= 2;
export const chain = (((v - v) * 2) / 3) ** 2 % 4;

interface Left {
  [Symbol.operatorPlus](a: Left, b: Right): typeof Symbol.deferOperation;
}
interface Right {
  [Symbol.operatorPlus](a: Left, b: Right): 'deferred';
}
declare const left: Left, rhs: Right;
export const deferred = left + rhs;

export function pair<T extends Vector | number>(a: T) {
  return a + a;
}
export function narrowed(a: Vector | number) {
  if (typeof a === 'number') return v * a;
  return v + a;
}
export function mixed(a: Vector | number) {
  return a * 2;
}

// With no overload on either operand, TypeScript checks the union as a whole.
declare const builtin: string | number;
// @ts-expect-error number + (string | number) is invalid
export const invalid = 1 + builtin;

export function reassigned(a: Vector | number, other: Vector | number) {
  if (Math.random()) a = other;
  let t = a;
  t += t;
  return t + t;
}
interface Box<T> {
  [Symbol.operatorPlus](a: Box<T>, b: number): T;
  [Symbol.operatorPlus]<U>(a: Box<T>, b: U): U;
}
export function unbox<T>(box: Box<T>) {
  return box + 1;
}
interface Tuple {
  [Symbol.operatorPlus](...args: [Tuple, number, boolean?]): 'ok';
}
declare const tuple: Tuple;
export const tupleResult = tuple + 1;
