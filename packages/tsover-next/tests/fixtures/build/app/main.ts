import { Vec2f, double, lerp } from '../vec/index.js';

export const middle = lerp(new Vec2f(0, 0), new Vec2f(2, 4), 0.5);

export function scaled(v: Vec2f) {
  'use tsover';
  return double(v) * 2;
}

export const result: Vec2f = scaled(middle);
