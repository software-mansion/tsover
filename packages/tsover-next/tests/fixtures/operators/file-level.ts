'use tsover';

import { expectType } from '../shared/expect';
import { Vec2f } from '../shared/vec';

export const sum = new Vec2f(1, 2) + new Vec2f(3, 4);
expectType<Vec2f>()(sum);

export class Body {
  position = new Vec2f(0, 0);

  move(by: Vec2f) {
    this.position += by;
    return this.position * 2;
  }
}
