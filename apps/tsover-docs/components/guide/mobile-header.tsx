'use client';
import { useTheme } from 'next-themes';
import { Moon, Sun } from 'lucide-react';
import { Logo } from '@/components/logo';

/**
 * Scrolls away with the page. Everything needed while reading lives in the dock at the bottom, see
 * `GuideDock`.
 */
export function MobileHeader({ homeUrl, githubUrl }: { homeUrl: string; githubUrl: string }) {
  const { resolvedTheme, setTheme } = useTheme();

  return (
    <header className="guide-mobile-header">
      <a href={homeUrl}>
        <Logo className="h-7 w-auto" />
      </a>
      <div className="guide-mobile-header-actions">
        <a href={githubUrl} className="guide-mobile-header-github">
          GitHub
        </a>
        <button
          type="button"
          className="guide-icon-button"
          aria-label="Toggle theme"
          onClick={() => setTheme(resolvedTheme === 'dark' ? 'light' : 'dark')}
        >
          <Moon className="dark:hidden" />
          <Sun className="hidden dark:block" />
        </button>
      </div>
    </header>
  );
}
