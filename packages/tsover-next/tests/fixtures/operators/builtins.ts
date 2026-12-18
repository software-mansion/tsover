// Inside a scope, operands without overloads behave exactly as they always did.
import { expectType } from '../shared/expect';

enum Level {
  Low,
  High,
}

export function builtins(n: number, s: string, big: bigint, anything: any, maybe: string | number) {
  'use tsover';
  expectType<number>()(n + 1);
  expectType<number>()(n * n - 2 / n);
  expectType<number>()(2 ** n % 3);
  expectType<string>()(s + n);
  expectType<string>()(n + s);
  expectType<string>()(`${s}` + {});
  expectType<bigint>()(big * 2n);
  expectType<any>()(anything + 1);
  expectType<number>()(anything - 1);
  expectType<number>()(Level.Low + 1);
  expectType<string | number>()(maybe + 1);

  let counter = 0;
  counter += 1;
  counter **= 2;
  let text = '';
  text += counter;
  return text;
}
