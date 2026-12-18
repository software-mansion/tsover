// The package as code rewritten by tsover loads it: the helpers by name,
// from an ES module and from CommonJS, and the globals older rewrites call.
// Runs against the build: `pnpm run build` first.

import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { test } from 'node:test';
import * as esm from 'tsover-runtime';

const require = createRequire(import.meta.url);
const cjs = require('tsover-runtime');

const helpers = {
  __tsover_add: [7, 2, 9],
  __tsover_sub: [7, 2, 5],
  __tsover_mul: [7, 2, 14],
  __tsover_div: [7, 2, 3.5],
  __tsover_pow: [7, 2, 49],
  __tsover_mod: [7, 2, 1],
};

class Vec {
  constructor(x) {
    this.x = x;
  }
  [esm.Operator.plus](a, b) {
    return new Vec(a.x + b.x);
  }
  [esm.Operator.star](a, b) {
    return typeof b === 'number' ? new Vec(a.x * b) : esm.Operator.deferOperation;
  }
}

for (const [kind, runtime] of [
  ['import', esm],
  ['require', cjs],
]) {
  test(`${kind}: every helper is exported by name and computes plain numbers`, () => {
    for (const [name, [a, b, expected]] of Object.entries(helpers)) {
      assert.equal(typeof runtime[name], 'function', name);
      assert.equal(runtime[name](a, b), expected, name);
    }
    assert.equal(runtime.__tsover_add('a', 1), 'a1');
  });

  test(`${kind}: helpers call overloads and fall back on a deferred one`, () => {
    assert.equal(runtime.__tsover_add(new Vec(1), new Vec(2)).x, 3);
    assert.equal(runtime.__tsover_mul(new Vec(3), 2).x, 6);
    // The overload defers, so `*` applies: NaN, like `{} * {}`.
    assert.ok(Number.isNaN(runtime.__tsover_mul(new Vec(3), new Vec(2))));
  });

  test(`${kind}: Operator holds the operator symbols`, () => {
    assert.equal(runtime.Operator.plus, Symbol.operatorPlus);
    assert.equal(runtime.Operator.percent, Symbol.operatorPercent);
    assert.equal(typeof runtime.Operator.deferOperation, 'symbol');
  });
}

test('both builds agree on the symbols, so overloads work across them', () => {
  assert.equal(cjs.Operator.plus, esm.Operator.plus);
  assert.equal(cjs.__tsover_add(new Vec(1), new Vec(2)).x, 3);
});

test('the helpers are also installed as globals', () => {
  for (const name of Object.keys(helpers)) {
    assert.equal(typeof globalThis[name], 'function', name);
  }
  assert.equal(globalThis.__tsover_add(new Vec(1), new Vec(2)).x, 3);
});
