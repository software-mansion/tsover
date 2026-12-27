// @ts-check

import { createMDX } from 'fumadocs-mdx/next';

const withMDX = createMDX();

const basePath = '/tsover';

/** @type {import('next').NextConfig} */
const config = {
  output: 'export',
  basePath,
  // Next.js prefixes its own links and assets, but not URLs we build or fetch ourselves
  env: { NEXT_PUBLIC_BASE_PATH: basePath },
  // Emit docs/index.html instead of docs.html: GitHub Pages then serves /docs/
  // and 301s /docs to it, where docs.html left /docs/ a 404.
  trailingSlash: true,
  serverExternalPackages: ['typescript', 'twoslash'],
  reactStrictMode: true,
};

export default withMDX(config);
