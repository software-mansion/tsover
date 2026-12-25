'use tsover';

export type { TsoverEnabled } from './runtime';

interface V {
  x: number;
  [Symbol.operatorPlus](a: V, b: V): V;
  [Symbol.operatorStar](a: V, b: number): V;
}
interface Bad {
  [Symbol.operatorPlus]<T>(a: Bad, b: number): T;
  [Symbol.operatorPercent](a: Bad, b: number): number | typeof Symbol.deferOperation;
}
declare const v: V | number;
declare const bad: Bad;

// Builtin concatenation must not hide the overloaded member.
export function nonNull<T extends V | number | undefined>(a: T): string {
  return 'n' + a!; // TS2365
}
export function conditional<T extends V | number>(a: T, c: boolean): string {
  return 'n' + (c ? a : 1); // TS2365
}
export function independent<T extends V | number>(a: T | undefined, b: T | undefined) {
  return a! + b!; // TS2365
}

// The variable may hold a number by the time the closure runs.
export function reassigned<T extends V | number>(a: T, next: T) {
  if (typeof a === 'number') return;
  const read = (): V => a * 2; // TS2322
  a = next;
  return read();
}
export function method<T extends V | number>(a: T, next: T) {
  if (typeof a === 'number') return;
  const object = {
    read(): V {
      return a * 2; // TS2322
    },
  };
  a = next;
  return object;
}

// Displaying the operand checks these bodies. Their errors must survive the probe.
export const nested =
  v + // TS2365
  {
    foo() {
      return missingName; // TS2304
    },
  };
export const concise = v + (() => missingArrow); // TS2365 TS2304
export const recursive =
  v + // TS2365
  function /* TS7023 */ again() {
    return [again()];
  };

export const generic = bad + 1; // TS19002
export const deferral = bad % 1; // TS19003
