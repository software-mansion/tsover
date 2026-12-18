// A project without operator scopes: tsover must be invisible here.
export interface Point {
  x: number;
  y: number;
}

export function length(point: Point): number {
  return Math.sqrt(point.x * point.x + point.y * point.y);
}

export const label = 'length: ' + length({ x: 3, y: 4 });

export function broken(point: Point) {
  const text: string = point.x - point.y;
  return text + missing;
}

export class Counter {
  count = 0;
  increment(by = 1) {
    this.count += by;
    return this;
  }
}
