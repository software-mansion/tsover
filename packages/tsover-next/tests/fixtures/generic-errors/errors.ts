import { Operator } from 'tsover-runtime';
import { Vec2f, Vec3f } from '../shared/vec';

export function mismatch<T extends Vec2f>(v: T, w: Vec3f) {
  'use tsover';
  return v + w;
}

export function noSuchOverload<T extends Vec2f>(v: T) {
  'use tsover';
  return v - v;
}

export function mismatchOnTheRight<T extends Vec3f>(v: Vec2f, w: T) {
  'use tsover';
  return v + w;
}

export function unconstrained<T>(v: T) {
  'use tsover';
  return v + 1;
}

export class Vec4 {
  constructor(public x: number) {}

  [Operator.plus](lhs: Vec4, rhs: Vec4): Vec4 {
    return new Vec4(lhs.x + rhs.x);
  }

  wrong(other: Vec2f) {
    'use tsover';
    return this + other;
  }
}

export function unionOnTheLeft(a: Vec2f | Vec3f, b: Vec2f) {
  'use tsover';
  return a + b;
}

export function unionsOnBothSides(a: Vec2f | Vec3f, b: Vec3f | Vec2f) {
  'use tsover';
  return a + b;
}

export function unionOfLiterals(a: Vec3f, b: 1 | 2) {
  'use tsover';
  return a ** b;
}

export function compoundOnAUnion(a: Vec2f | Vec3f, b: Vec2f) {
  'use tsover';
  a += b;
  return a;
}
