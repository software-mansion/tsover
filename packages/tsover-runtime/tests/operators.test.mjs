import assert from 'node:assert/strict';
import test from 'node:test';
import * as runtime from 'tsover-runtime';

const { Operator } = runtime;
const operations = [
  ['plus', 'add', (a, b) => a + b],
  ['minus', 'sub', (a, b) => a - b],
  ['star', 'mul', (a, b) => a * b],
  ['slash', 'div', (a, b) => a / b],
  ['starStar', 'pow', (a, b) => a ** b],
  ['percent', 'mod', (a, b) => a % b],
];

for (const [name, helper, native] of operations) {
  const key = Operator[name];
  const apply = runtime['__tsover_' + helper];

  test(helper + ' preserves method reads, this, deferral and fallback', () => {
    assert.equal(globalThis['__tsover_' + helper], apply);
    const events = [];
    function operand(id, value, result) {
      return {
        get [key]() {
          events.push(id);
          return function (a, b) {
            assert.equal(this, id === 'left' ? a : b);
            events.push('call ' + id);
            return result;
          };
        },
        valueOf() {
          return value;
        },
      };
    }
    const a = operand('left', 6, Operator.deferOperation);
    const b = operand('right', 2, Operator.deferOperation);
    assert.equal(apply(a, b), native(6, 2));
    assert.deepEqual(events, ['left', 'left', 'call left', 'right', 'right', 'call right']);
    assert.equal(apply(a, operand('right', 2, 42)), 42);
    const throwing = {
      get [key]() {
        throw new Error('unexpected lookup');
      },
    };
    assert.equal(apply(operand('left', 6, undefined), throwing), undefined);
    assert.throws(() => apply(throwing, b), /unexpected lookup/);
    let reads = 0;
    const changing = {
      get [key]() {
        return ++reads === 1 ? () => 1 : undefined;
      },
    };
    assert.throws(() => apply(changing, b), TypeError);
  });

  test(helper + ' respects prototype methods outside the primitive fast path', () => {
    for (const type of [Number, String, BigInt]) {
      Object.defineProperty(type.prototype, key, { configurable: true, value: () => 42 });
      try {
        assert.equal(apply(6, 2), native(6, 2));
        if (type === String) assert.equal(apply('6', 2), name === 'plus' ? '62' : 42);
        if (type === BigInt) assert.equal(apply(6n, 2n), 42);
        if (type === Number) assert.equal(apply(6, {}), 42);
      } finally {
        delete type.prototype[key];
      }
    }
  });
}

test('reads keys at dispatch and the sentinel at each decision', () => {
  const key = Symbol('replacement');
  const original = Object.getOwnPropertyDescriptor(Operator, 'deferOperation');
  const plus = Operator.plus;
  let reads = 0;
  try {
    Operator.plus = key;
    Object.defineProperty(Operator, 'deferOperation', {
      get() {
        return ++reads === 3 ? 42 : original.value;
      },
    });
    const left = {
      [key]() {
        return 42;
      },
      valueOf() {
        return 2;
      },
    };
    assert.equal(runtime.__tsover_add(left, 1), 3);
    assert.equal(reads, 3);
  } finally {
    Operator.plus = plus;
    Object.defineProperty(Operator, 'deferOperation', original);
  }
});
