import { Callout } from 'fumadocs-ui/components/callout';
import type { ComponentProps } from 'react';

export function GuideCallout({ type = 'info', ...props }: ComponentProps<typeof Callout>) {
  return <Callout type={type} data-callout={type} {...props} />;
}
