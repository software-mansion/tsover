import type { types as t } from '@babel/core';

// TS's directive check uses the decoded literal. Babel keeps escapes in value.
export function directiveText(directive: t.Directive) {
  return directive.value.extra?.expressionValue ?? directive.value.value;
}
