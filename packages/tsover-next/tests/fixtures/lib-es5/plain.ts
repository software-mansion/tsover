// `lib.es5.d.ts` alone has no `SymbolConstructor`, which the helper
// declarations look overloads up on.
export function area(width: number, height: number) {
  'use tsover';
  return width * height;
}

export const label: string = 'area: ' + area(2, 3);
