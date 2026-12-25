import { useEffect, useState } from 'react';
import type { TOCItemType } from 'fumadocs-core/toc';

/** A section is being read once its heading passes this fraction of the viewport */
const READING_LINE = 0.3;

function findCurrentSection(toc: TOCItemType[]): string | undefined {
  const headings = toc.flatMap((item) => document.getElementById(item.url.slice(1)) ?? []);
  const { scrollHeight } = document.documentElement;

  // The last sections may be too short to ever reach the reading line
  if (window.scrollY > 0 && window.scrollY + window.innerHeight >= scrollHeight - 1) {
    const target = headings.find((heading) => `#${heading.id}` === window.location.hash);
    const isVisible = target && target.getBoundingClientRect().top >= 0;
    return (isVisible ? target : headings.at(-1))?.id;
  }

  const line = window.innerHeight * READING_LINE;
  return headings.findLast((heading) => heading.getBoundingClientRect().top <= line)?.id;
}

/**
 * The section being read, or `undefined` in the introduction. `useActiveAnchor` from Fumadocs always
 * settles on the closest heading instead.
 */
export function useCurrentSection(toc: TOCItemType[]): TOCItemType | undefined {
  const [current, setCurrent] = useState<string>();

  useEffect(() => {
    const update = () => setCurrent(findCurrentSection(toc));
    const events = ['scroll', 'resize', 'hashchange'] as const;

    update();
    for (const event of events) window.addEventListener(event, update, { passive: true });
    return () => {
      for (const event of events) window.removeEventListener(event, update);
    };
  }, [toc]);

  return toc.find((item) => item.url === `#${current}`);
}
