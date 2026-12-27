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

test('parameter defaults keep their own scope and run only for omitted values', () => {
  const obj = { slot: new Box(1) };
  function update(value = (obj.slot += 1), next = value) {
    'use tsover';
    // oxlint-disable-next-line no-shadow -- the initializer must see the outer obj
    const obj = { slot: new Box(99) };
    return [next.value, obj.slot.value];
  }
  expect(update(new Box(10))).toEqual([10, 99]);
  expect(update()).toEqual([2, 99]);
  expect(obj.slot.value).toBe(2);
});

test('destructured arrow defaults evaluate computed keys once in parameter scope', () => {
  'use tsover';
  const items = [new Box(2)];
  let index = 0;
  const update = ({ value = (items[index++]! *= 3) } = {}) => ({ value, index });
  expect(update({ value: new Box(7) })).toEqual({ value: new Box(7), index: 0 });
  expect(update()).toEqual({ value: items[0], index: 1 });
  expect(items[0].value).toBe(6);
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
