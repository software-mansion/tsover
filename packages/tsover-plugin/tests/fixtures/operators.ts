import { Operator } from 'tsover-runtime';

export class Box {
  constructor(public value: number) {}
  [Operator.plus](a: Box, b: number) {
    return new Box(a.value + b);
  }
  [Operator.star](a: number, b: Box) {
    return new Box(a * b.value);
  }
}

export function dispatch(_tsover_add: unknown) {
  'use tsover';
  const value = new Box(4);
  const a = {
    [Operator.plus]: (_a: unknown, _b: unknown): typeof Operator.deferOperation =>
      Operator.deferOperation,
  };
  const b = { [Operator.plus]: (_a: unknown, _b: unknown) => 'deferred' };
  return [(2 * (value + 1)).value, a + b, 2 ** 3 - 10 / 2 + (5 % 3), _tsover_add];
}

export function update() {
  'use tsover';
  const log: string[] = [];
  let value = new Box(1);
  const obj = {
    get slot() {
      log.push('read');
      return value;
    },
    set slot(next: Box) {
      log.push('write');
      value = next;
    },
  };
  function receiver() {
    log.push('receiver');
    return obj;
  }
  function key() {
    log.push('key');
    return 'slot' as const;
  }
  function rhs() {
    log.push('rhs');
    return 2;
  }
  const result = (receiver()[key()] += rhs());
  return [log, value.value, result === value];
}

const outer = { slot: new Box(1) };
export function defaults(value = (outer.slot += 2), next = value) {
  'use tsover';
  // oxlint-disable-next-line no-shadow -- defaults must see the outer binding
  const outer = { slot: new Box(99) };
  return [next.value, outer.slot.value];
}

export async function suspended() {
  'use tsover';
  const items = [new Box(1), new Box(7)];
  let index = 0;
  const twice = async (enabled: boolean) =>
    enabled && (items[index++]! += await Promise.resolve(2));
  await twice(false);
  await twice(true);
  function* generate(): Generator<string, void, number> {
    items[index++]! += yield 'ready';
  }
  const task = generate();
  const first = task.next().value;
  task.next(3);
  return [first, index, ...items.map((item) => item.value)];
}

class Base {
  get slot() {
    return new Box(4);
  }
  set slot(value: Box) {
    this.saved = value;
  }
  saved = new Box(0);
}
export class Child extends Base {
  #value = new Box(1);
  run() {
    'use tsover';
    super.slot += 3;
    this.#value += 2;
    return [this.saved.value, this.#value.value];
  }
}

export function scopes() {
  'use tsover';
  function gpu() {
    'use gpu';
    return new Box(1) + 1;
  }
  const nested = () => new Box(2) + 3;
  return [gpu(), nested().value];
}

export function destructured() {
  'use tsover';
  const items = [new Box(4)];
  let index = 0;
  const read = ({ value = (items[index++]! += 2) } = {}) => [value.value, index];
  return [read({ value: new Box(1) }), read()];
}

export function fieldInitializer() {
  'use tsover';
  let nested: Item | undefined;
  let entered = false;
  function key() {
    if (!entered) {
      entered = true;
      nested = new Item();
    }
    return 'slot' as const;
  }
  class Item {
    slot = new Box(1);
    result = (this[key()] += 2);
  }
  const item = new Item();
  return [item.slot.value, item.result.value, nested?.slot.value];
}
