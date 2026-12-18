// Not opened by the editor in the tests: the language server only ever sees
// the rewritten version of this file because the proxy opens it itself.
import { Vec2f } from '../shared/vec';

export function midpoint(a: Vec2f, b: Vec2f) {
  'use tsover';
  return (a + b) * 0.5;
}
