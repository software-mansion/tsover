import { DM_Mono, Instrument_Sans } from 'next/font/google';
import type { Node } from 'fumadocs-core/page-tree';
import { DocsLayout } from 'fumadocs-ui/layouts/docs';
import { MobileHeader } from '@/components/guide/mobile-header';
import { Shape } from '@/components/guide/shapes';
import { Logo } from '@/components/logo';
import { getChapter } from '@/lib/chapters';
import { baseOptions, gitConfig, homeUrl } from '@/lib/layout.shared';
import { source } from '@/lib/source';
// oxlint-disable-next-line no-unassigned-import -- side effect
import './guide.css';

const sans = Instrument_Sans({ subsets: ['latin'] });
const mono = DM_Mono({ subsets: ['latin'], weight: ['400', '500'] });

// Set on the root instead of the layout, so that popovers and dialogs portaled to the body get them too
const fontVariables = `:root{--guide-sans:${sans.style.fontFamily};--guide-mono:${mono.style.fontFamily}}`;

function withOperatorIcon(node: Node): Node {
  if (node.type === 'page') {
    return { ...node, icon: <Shape name={getChapter(node.url).operator} /> };
  }
  if (node.type === 'folder') {
    return { ...node, children: node.children.map(withOperatorIcon) };
  }
  return node;
}

export default function Layout({ children }: LayoutProps<'/docs'>) {
  const base = baseOptions();
  const tree = source.getPageTree();

  return (
    <>
      <style href="guide-fonts" precedence="default">
        {fontVariables}
      </style>
      <DocsLayout
        tree={{ ...tree, children: tree.children.map(withOperatorIcon) }}
        {...base}
        nav={{
          ...base.nav,
          title: <Logo className="h-8 w-auto" />,
          component: (
            <MobileHeader
              homeUrl={homeUrl}
              githubUrl={`https://github.com/${gitConfig.user}/${gitConfig.repo}`}
            />
          ),
        }}
      >
        {children}
      </DocsLayout>
    </>
  );
}
