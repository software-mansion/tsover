'use tsover';

import type { TsoverEnabled } from './runtime';
export const enabled: TsoverEnabled = true;
interface V {
  [Symbol.operatorPlus](a: V, b: V): V;
}
interface Bad {
  [Symbol.operatorPlus]<T>(a: Bad, b: number): T;
  [Symbol.operatorMinus](a: Bad): Bad;
  [Symbol.operatorStar](this: Date, a: Bad, b: number): Bad;
  [Symbol.operatorSlash](a: Bad, b: number, extra: string): Bad;
  [Symbol.operatorPercent](a: Bad, b: number): number | typeof Symbol.deferOperation;
}
declare const bad: Bad;
export const escaped = bad + 1;
export const arity = bad - 1;
export const receiver = bad * 1;
export const extra = bad / 1;
export const deferral = bad % 1;
declare const v: V;
export const concat = 'label' + v;
export function independent<T extends V | number>(a: T, b: T) {
  return a + b;
}
declare const obj: { readonly value: V | number };
export const property = obj.value + obj.value;
declare function read(): V | number;
export const calls = read() + read();
declare const mixed: V | boolean | number;
export const builtin = mixed + mixed;
export const unrelated: string = 42;
