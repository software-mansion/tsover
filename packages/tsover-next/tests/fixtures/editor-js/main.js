/** @import { Vec2f, Vec3f } from '../shared/vec' */

/**
 * @param {Vec2f} a
 * @param {Vec2f} b
 */
export function ok(a, b) {
  'use tsover';
  const sum = a + b;
  return sum.x;
}

/**
 * @param {Vec2f} a
 * @param {Vec3f} b
 */
export function broken(a, b) {
  'use tsover';
  return a + b;
}
