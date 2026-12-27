export type OperatorName = 'plus' | 'minus' | 'times' | 'slash';
export type OperandName = 'block' | 'torus' | 'bar';

export interface Chapter {
  /** The operator that stands for the guide, both in its opening and in navigation */
  operator: OperatorName;
  /** The shapes on either side of the operator in the opening illustration */
  operands: [OperandName, OperandName];
}

const chapters: Record<string, Chapter> = {
  '/docs': { operator: 'plus', operands: ['block', 'torus'] },
  '/docs/configuration': { operator: 'minus', operands: ['torus', 'block'] },
  '/docs/defining-overloads': { operator: 'times', operands: ['block', 'bar'] },
};

const fallback: Chapter = { operator: 'slash', operands: ['block', 'torus'] };

/** Accepts page URLs as produced by the Fumadocs source, with or without a trailing slash. */
export function getChapter(url: string): Chapter {
  return chapters[url.replace(/\/$/, '')] ?? fallback;
}
