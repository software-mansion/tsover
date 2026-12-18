import { Operator } from 'tsover-runtime';

export class Vec2f {
  x: number;
  y: number;

  constructor(x: number, y: number) {
    this.x = x;
    this.y = y;
  }

  [Operator.plus](lhs: Vec2f, rhs: Vec2f): Vec2f {
    return new Vec2f(lhs.x + rhs.x, lhs.y + rhs.y);
  }

  [Operator.star](lhs: Vec2f | number, rhs: Vec2f | number): Vec2f;
  [Operator.star](
    lhs: Vec2f | number,
    rhs: Vec2f | number,
  ): Vec2f | typeof Operator.deferOperation {
    if (typeof lhs === 'number' && rhs instanceof Vec2f) {
      return new Vec2f(lhs * rhs.x, lhs * rhs.y);
    } else if (typeof rhs === 'number' && lhs instanceof Vec2f) {
      return new Vec2f(lhs.x * rhs, lhs.y * rhs);
    }
    return Operator.deferOperation;
  }
}

export function lerp(a: Vec2f, b: Vec2f, t: number) {
  'use tsover';
  return a * (1 - t) + b * t;
}

export function double(v: Vec2f) {
  'use tsover';
  return v + v;
}
