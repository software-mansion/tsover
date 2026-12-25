'use tsover';

export type { TsoverEnabled } from './runtime';

interface V {
  x: number;
  [Symbol.operatorPlus](a: V, b: V): V;
  [Symbol.operatorStar](a: V, b: number): V;
}
interface W {
  w: number;
  [Symbol.operatorPlus](a: W, b: W): W;
}
interface Box<T> {
  [Symbol.operatorPlus](a: Box<T>, b: T | undefined): T;
}
declare const v: V;
declare function isV(value: unknown): value is V;

// The overload is on one member of a constraint nested in another type.
export function nonNull<T extends V | number | undefined>(a: T) {
  return a! * 2;
}
export function conditional<T extends V | number>(a: T, c: boolean) {
  return (c ? a : 1) * 2;
}
export function object<T extends V | string>(a: T) {
  return typeof a === 'object' ? a * 2 : 0;
}
export function excluded<T extends V | number>(a: Exclude<T, string>) {
  return a * 2;
}
export function defined<T extends V | number>(a?: T) {
  return a === undefined ? 0 : a * 2;
}
export function sameOperand<T extends V | W>(a: T | undefined) {
  return a === undefined ? undefined : a + a;
}

// A narrowed primitive must not bring the overloaded branch back.
export function primitive<T extends V | number>(a: T): number {
  return typeof a === 'number' ? a * 2 : 0;
}
export function overloaded<T extends V | W>(a: T): V | undefined {
  return isV(a) ? a + a : undefined;
}
export function narrowedNonNull<T extends V | number | undefined>(a: T): V | undefined {
  return typeof a === 'number' || a === undefined ? undefined : a! * 2;
}
export function negative<T extends V | number>(a: T): V | undefined {
  return typeof a === 'object' ? undefined : v * a;
}

// Generics without an overload keep their identity.
export function unconstrained<T>(box: Box<T>, a: T, b: T | undefined): T[] {
  return [box + a, box + b, box + a!];
}
export function constrained<T extends V | number>(box: Box<T>, a: T, b: T | undefined): T[] {
  return [box + a, box + b, box + a!];
}
export function primitiveConstraint<T extends number>(box: Box<T>, a: T): T {
  return box + a;
}
export function builtin<T extends number | undefined>(a: T): number {
  return a! * 2;
}
export function concat<T>(a: T, b: T | undefined): string {
  return 'n' + a + b + a!;
}

// Closures keep narrowing when the variable is not reassigned after them.
export function closure<T extends V | number>(a: T): V[] {
  if (typeof a === 'number') return [];
  return [1].map(() => a * 2);
}
export function settled<T extends V | number>(a: T, next: T): V[] {
  a = next;
  if (typeof a === 'number') return [];
  return [1].map(() => a * 2);
}
export function local<T extends V | number>(items: T[]): (V | undefined)[] {
  return items.map((item) => {
    if (typeof item === 'number') return undefined;
    return (() => item * 2)();
  });
}
