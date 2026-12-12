import { sum, scaled } from './example.tsover';
import { accumulate } from './function.gpu';
import type { Vector } from './vector';

export const result: Vector = accumulate(sum, scaled);
