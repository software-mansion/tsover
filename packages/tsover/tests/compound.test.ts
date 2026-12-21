import { expect, test } from 'vitest';
import { Operator } from 'tsover-runtime';

class Box {
  constructor(public value: number) {}
  [Operator.plus](left: Box, right: number) {
    return new Box(left.value + right);
  }
  [Operator.star](left: Box, right: number) {
    return new Box(left.value * right);
  }
}

test('compound assignment evaluates the receiver, key, read, RHS and write in order', () => {
  'use tsover';
  const events: string[] = [];
  let value = new Box(2);
  const object = {
    get slot() {
      events.push('read');
      return value;
    },
    set slot(next: Box) {
      events.push('write');
      value = next;
    },
  };
  function receiver() {
    events.push('receiver');
    return object;
  }
  function key() {
    events.push('key');
    return 'slot' as const;
  }
  function rhs() {
    events.push('rhs');
    return 3;
  }

  const result = (receiver()[key()] += rhs());
  expect(events).toEqual(['receiver', 'key', 'read', 'rhs', 'write']);
  expect(result).toBe(value);
  expect(value.value).toBe(5);

  events.length = 0;
  receiver().slot *= 2;
  expect(events).toEqual(['receiver', 'read', 'write']);
  expect(value.value).toBe(10);
});

test('indexed updates preserve the reference across await and do not escape short circuits', async () => {
  'use tsover';
  const items = [new Box(2), new Box(9)];
  let i = 0;
  const update = async (enabled: boolean) => enabled && (items[i++]! += await Promise.resolve(3));
  expect(await update(false)).toBe(false);
  expect(await update(true)).toBe(items[0]);
  expect(i).toBe(1);
  expect(items.map((item) => item.value)).toEqual([5, 9]);
});
