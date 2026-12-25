import Link from 'next/link';
import { findNeighbour } from 'fumadocs-core/page-tree';
import { Shape } from '@/components/guide/shapes';
import { getChapter } from '@/lib/chapters';
import { source } from '@/lib/source';

export function GuideFooter({ url }: { url: string }) {
  const { previous, next } = findNeighbour(source.getPageTree(), url);
  const guides = [
    { item: previous, label: 'Previous guide' },
    { item: next, label: 'Next guide' },
  ];

  return (
    <nav className="guide-footer" aria-label="Guides">
      {guides.map(
        ({ item, label }) =>
          item && (
            <Link key={item.url} href={item.url} className="guide-footer-link">
              <Shape name={getChapter(item.url).operator} className="guide-footer-art" />
              <span className="guide-footer-text">
                <span className="guide-footer-label">{label}</span>
                <span className="guide-footer-title">{item.name}</span>
                <span className="guide-footer-label">{item.description}</span>
              </span>
            </Link>
          ),
      )}
    </nav>
  );
}
