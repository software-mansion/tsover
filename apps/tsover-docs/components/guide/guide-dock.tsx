'use client';
import { useId, useRef } from 'react';
import { ChevronUp, Search, X } from 'lucide-react';
import Link from 'next/link';
import { flattenTree } from 'fumadocs-core/page-tree';
import type { TOCItemType } from 'fumadocs-core/toc';
import { useMediaQuery } from 'fumadocs-core/utils/use-media-query';
import { useSearchContext } from 'fumadocs-ui/contexts/search';
import { useTreeContext } from 'fumadocs-ui/contexts/tree';
import { Shape } from '@/components/guide/shapes';
import { useCurrentSection } from '@/components/guide/use-current-section';
import { getChapter } from '@/lib/chapters';

/** Matches the breakpoint of the dock in guide.css, and `md` in Fumadocs */
const SMALL_SCREEN = '(width < 48rem)';

interface GuideDockProps {
  title: string;
  url: string;
  toc: TOCItemType[];
}

/**
 * Navigation for small screens. Unmounts on larger ones, which stops tracking the scroll position and
 * closes the sheet if it was open, so that it can't keep the page inert while hidden.
 */
export function GuideDock(props: GuideDockProps) {
  // `null` until mounted, when CSS decides whether to show the dock
  const isSmallScreen = useMediaQuery(SMALL_SCREEN);

  return isSmallScreen !== false && <Dock {...props} />;
}

/**
 * Names the guide and section being read, and opens a sheet listing every guide along with the
 * sections of the current one.
 */
function Dock({ title, url, toc }: GuideDockProps) {
  const sheet = useRef<HTMLDialogElement>(null);
  const headingId = useId();
  const { root } = useTreeContext();
  const { setOpenSearch } = useSearchContext();
  const section = useCurrentSection(toc);
  const open = () => {
    sheet.current?.showModal();
    sheet.current?.querySelector('[aria-current=location]')?.scrollIntoView({ block: 'nearest' });
  };
  const close = () => sheet.current?.close();

  return (
    <>
      <div className="guide-dock">
        <button
          type="button"
          className="guide-dock-trigger"
          aria-haspopup="dialog"
          aria-label={`${[title, section?.title].filter(Boolean).join(', ')}. Browse guides and sections`}
          onClick={open}
        >
          <Shape name={getChapter(url).operator} className="guide-dock-art" />
          <span className="guide-dock-text">
            <span className="guide-dock-title">{title}</span>
            <span className="guide-dock-section">{section?.title ?? 'Guides and sections'}</span>
          </span>
          <ChevronUp aria-hidden="true" />
        </button>
        <button
          type="button"
          className="guide-dock-search"
          aria-label="Search"
          onClick={() => setOpenSearch(true)}
        >
          <Search />
        </button>
      </div>

      <dialog
        ref={sheet}
        className="guide-sheet"
        aria-labelledby={headingId}
        // The dialog has no padding of its own, so only clicks on the backdrop target it
        onClick={(event) => event.target === event.currentTarget && close()}
      >
        <div className="guide-sheet-panel">
          <div className="guide-sheet-header">
            <h2 id={headingId}>Guides</h2>
            <button type="button" className="guide-icon-button" aria-label="Close" onClick={close}>
              <X />
            </button>
          </div>
          <ul>
            {flattenTree(root.children).map((item) => {
              const isCurrent = item.url === url;

              return (
                <li key={item.url}>
                  <Link
                    href={item.url}
                    className="guide-sheet-guide"
                    aria-current={isCurrent ? 'page' : undefined}
                    onClick={close}
                  >
                    <Shape name={getChapter(item.url).operator} className="guide-sheet-art" />
                    <span>
                      <span className="guide-sheet-title">{item.name}</span>
                      <span className="guide-sheet-description">{item.description}</span>
                    </span>
                  </Link>
                  {isCurrent && toc.length > 0 && (
                    <ul className="guide-sheet-sections">
                      {toc.map((entry) => (
                        <li key={entry.url} data-depth={entry.depth}>
                          <a
                            href={entry.url}
                            aria-current={entry === section ? 'location' : undefined}
                            onClick={close}
                          >
                            {entry.title}
                          </a>
                        </li>
                      ))}
                    </ul>
                  )}
                </li>
              );
            })}
          </ul>
        </div>
      </dialog>
    </>
  );
}
