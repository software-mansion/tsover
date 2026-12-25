import { getPageImage, getPageUrl, source } from '@/lib/source';
import { DocsBody, DocsDescription, DocsPage, DocsTitle } from 'fumadocs-ui/layouts/docs/page';
import { notFound } from 'next/navigation';
import { getMDXComponents } from '@/mdx-components';
import type { Metadata } from 'next';
import { createRelativeLink } from 'fumadocs-ui/mdx';
import { LLMCopyButton, ViewOptions } from '@/components/ai/page-actions';
import { ChapterArt } from '@/components/guide/chapter-art';
import { GuideDock } from '@/components/guide/guide-dock';
import { GuideFooter } from '@/components/guide/guide-footer';
import { getChapter } from '@/lib/chapters';
import { gitConfig } from '@/lib/layout.shared';

export default async function Page(props: PageProps<'/docs/[[...slug]]'>) {
  const params = await props.params;
  const page = source.getPage(params.slug);
  if (!page) notFound();

  const MDX = page.data.body;
  const markdownUrl = `${process.env.NEXT_PUBLIC_BASE_PATH}/llms.mdx/docs/${[...page.slugs, 'index.mdx'].join('/')}`;

  return (
    <DocsPage
      toc={page.data.toc}
      full={page.data.full}
      footer={{
        component: (
          <>
            <GuideFooter url={page.url} />
            <GuideDock title={page.data.title} url={page.url} toc={page.data.toc} />
          </>
        ),
      }}
    >
      <header className="chapter">
        <div className="chapter-text">
          <DocsTitle className="chapter-title">{page.data.title}</DocsTitle>
          <DocsDescription className="chapter-description">{page.data.description}</DocsDescription>
          <div className="chapter-actions">
            <LLMCopyButton markdownUrl={markdownUrl} />
            <ViewOptions
              markdownUrl={markdownUrl}
              githubUrl={`https://github.com/${gitConfig.user}/${gitConfig.repo}/blob/${gitConfig.branch}/apps/tsover-docs/content/docs/${page.path}`}
            />
          </div>
        </div>
        <ChapterArt chapter={getChapter(page.url)} />
      </header>
      <DocsBody>
        <MDX
          components={getMDXComponents({
            // this allows you to link to other pages with relative file paths
            a: createRelativeLink(source, page),
          })}
        />
      </DocsBody>
    </DocsPage>
  );
}

export async function generateStaticParams() {
  return source.generateParams();
}

export async function generateMetadata(props: PageProps<'/docs/[[...slug]]'>): Promise<Metadata> {
  const params = await props.params;
  const page = source.getPage(params.slug);
  if (!page) notFound();

  return {
    title: page.data.title,
    description: page.data.description,
    alternates: {
      canonical: getPageUrl(page),
    },
    openGraph: {
      url: getPageUrl(page),
      images: getPageImage(page).url,
    },
  };
}
