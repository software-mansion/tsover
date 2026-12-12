import { Operator } from '../../tsover-runtime/src/index';

export class Vector {
  constructor(
    public x: number,
    public y: number,
  ) {}

  [Operator.plus](a: Vector, b: Vector): Vector {
    return new Vector(a.x + b.x, a.y + b.y);
  }

  [Operator.star](a: number, b: Vector): Vector {
    return new Vector(a * b.x, a * b.y);
  }
}
