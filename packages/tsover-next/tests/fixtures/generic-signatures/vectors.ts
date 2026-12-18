// Operator methods with generic signatures. The result reflects the type
// arguments inferred for the operands, like a call of the method would.
import { Operator } from 'tsover-runtime';

export class V2 {
  readonly kind = 'v2';
  constructor(
    public x: number,
    public y: number,
  ) {}

  // Both operands of the same vector type.
  [Operator.plus]<T extends V2 | V3>(lhs: T, rhs: T): T {
    return lhs.add(rhs) as T;
  }

  // Generic in one operand only.
  [Operator.minus]<T extends V2 | V3>(lhs: T, rhs: number): T {
    return lhs.offset(-rhs) as T;
  }

  // A generic signature after a non-generic one.
  [Operator.star](lhs: V2, rhs: number): V2;
  [Operator.star]<T extends V2 | V3>(lhs: T, rhs: T): T;
  [Operator.star](lhs: V2 | V3, rhs: V2 | V3 | number): V2 | V3 {
    return typeof rhs === 'number' ? lhs.offset(rhs) : lhs.add(rhs);
  }

  add(other: V2 | V3): V2 {
    return new V2(this.x + other.x, this.y + other.y);
  }

  offset(by: number): V2 {
    return new V2(this.x + by, this.y + by);
  }
}

export class V3 {
  readonly kind = 'v3';
  constructor(
    public x: number,
    public y: number,
    public z: number,
  ) {}

  [Operator.plus]<T extends V2 | V3>(lhs: T, rhs: T): T {
    return lhs.add(rhs) as T;
  }

  [Operator.minus]<T extends V2 | V3>(lhs: T, rhs: number): T {
    return lhs.offset(-rhs) as T;
  }

  [Operator.star](lhs: V3, rhs: number): V3;
  [Operator.star]<T extends V2 | V3>(lhs: T, rhs: T): T;
  [Operator.star](lhs: V2 | V3, rhs: V2 | V3 | number): V2 | V3 {
    return typeof rhs === 'number' ? lhs.offset(rhs) : lhs.add(rhs);
  }

  add(other: V2 | V3): V3 {
    return new V3(this.x + other.x, this.y + other.y, this.z + ('z' in other ? other.z : 0));
  }

  offset(by: number): V3 {
    return new V3(this.x + by, this.y + by, this.z + by);
  }
}
