import { Vec2f, Vec3f } from '../shared/vec';
import { midpoint } from './math';

export function ok(a: Vec2f, b: Vec2f) {
  'use tsover';
  const sum = a + b;
  return midpoint(sum, b).x;
}

export function broken(a: Vec2f, b: Vec3f) {
  'use tsover';
  return a + b;
}
