// `this` inside a class is a type parameter too.
import { Operator } from 'tsover-runtime';
import { expectType } from '../shared/expect';
import { Vec2f } from '../shared/vec';

export class Vec4 {
  constructor(
    public x: number,
    public y: number,
    public z: number,
    public w: number,
  ) {}

  [Operator.plus](lhs: Vec4, rhs: Vec4): Vec4 {
    return new Vec4(lhs.x + rhs.x, lhs.y + rhs.y, lhs.z + rhs.z, lhs.w + rhs.w);
  }

  [Operator.star](lhs: Vec4 | number, rhs: Vec4 | number): Vec4 {
    const l = typeof lhs === 'number' ? new Vec4(lhs, lhs, lhs, lhs) : lhs;
    const r = typeof rhs === 'number' ? new Vec4(rhs, rhs, rhs, rhs) : rhs;
    return new Vec4(l.x * r.x, l.y * r.y, l.z * r.z, l.w * r.w);
  }

  doubled() {
    'use tsover';
    return this * 2;
  }

  plus(other: Vec4) {
    'use tsover';
    return this + other;
  }

  check(other: Vec4) {
    'use tsover';
    expectType<Vec4>()(this * 2);
    expectType<Vec4>()(2 * this);
    expectType<Vec4>()(this + other);
    expectType<Vec4>()(other + this);
    expectType<Vec4>()(this + this);
    expectType<Vec4>()((this + other) * 0.5);
  }
}

export class Position extends Vec2f {
  // Inherited overloads, through `this`.
  twice() {
    'use tsover';
    return this * 2;
  }

  moved(by: Vec2f) {
    'use tsover';
    expectType<Vec2f>()(this + by);
    return this + by;
  }
}
