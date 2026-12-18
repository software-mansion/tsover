import { Vec2f } from '../shared/vec.js';

export function lerp(a: Vec2f, b: Vec2f, t: number) {
  'use tsover';
  return a * (1 - t) + b * t;
}

export function shader(a: Vec2f, b: Vec2f) {
  'use gpu';
  return a + b;
}

export const result = lerp(new Vec2f(0, 0), new Vec2f(2, 4), 0.5);
