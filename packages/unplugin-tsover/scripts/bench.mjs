// Bundle the real transform and runtime. Run monomorphic code first, then
// exercise the same sites with eight classes and recheck scalar performance.
import { runInThisContext } from 'node:vm';
import assert from 'node:assert/strict';
import { buildSync } from 'esbuild';
import { transform } from 'unplugin-tsover';

const source = `
import { Operator } from 'tsover-runtime';
export function makeVector(shape) {
  class Vec {
    constructor(x) { this.x = x; this[shape] = true; }
    [Operator.plus](a, b) { return new Vec(a.x + b.x); }
    [Operator.star](a, b) { return new Vec(a.x * b); }
  }
  return [new Vec(0), new Vec(1)];
}
export function scalar(n, data) {
  'use tsover';
  let v = 0;
  for (let i = 0; i < n; ++i) {
    const t = +data[i & 1023];
    v = v * 0.9375 + (t * t + 0.125) * 0.75;
  }
  return v;
}
export function mixed(n, data, v, force) {
  'use tsover';
  for (let i = 0; i < n; ++i) {
    const t = +data[i & 1023];
    v = v * 0.9375 + force * ((t * t + 0.125) * 0.75);
  }
  return v.x;
}`;
const { code } = transform(source, 'benchmark.ts');
const bundle = buildSync({
  stdin: { contents: code, loader: 'ts', resolveDir: process.cwd() },
  bundle: true,
  minify: true,
  format: 'iife',
  globalName: 'workload',
  write: false,
}).outputFiles[0];
const { scalar, mixed, makeVector } = runInThisContext(bundle.text + ';workload');
const data = Float64Array.from({ length: 1024 }, (_, i) => Math.sin(i * 1.2345));
const pairs = Array.from({ length: 8 }, (_, i) => makeVector('shape' + i));
const n = 25000;
const expected = scalar(n, data);
assert.ok(Number.isFinite(expected) && expected > 0);

function measure(name, run) {
  const times = [];
  for (let i = 0; i < 23; ++i) {
    const start = performance.now();
    let result = 0;
    for (let k = 0; k < pairs.length; ++k) result += run(k);
    const elapsed = performance.now() - start;
    assert.ok(Math.abs(result / pairs.length - expected) < 1e-10);
    if (i >= 6) times.push((elapsed * 1e6) / (pairs.length * n));
  }
  console.log(name, times.toSorted((a, b) => a - b)[8].toFixed(2), 'ns/iteration');
}
console.log(bundle.contents.length, 'bytes minified');
measure('scalar', () => scalar(n, data));
measure('one class', () => mixed(n, data, ...pairs[0]));
measure('eight classes', (k) => mixed(n, data, ...pairs[k]));
measure('scalar after vectors', () => scalar(n, data));
