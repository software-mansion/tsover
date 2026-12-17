// @ts-check

import { createMDX } from 'fumadocs-mdx/next';

const withMDX = createMDX();

/** @type {import('next').NextConfig} */
const config = {
  output: 'export',
  basePath: '/tsover',
  // Emit docs/index.html instead of docs.html: GitHub Pages then serves /docs/
  // and 301s /docs to it, where docs.html left /docs/ a 404.
  trailingSlash: true,
  serverExternalPackages: ['typescript', 'twoslash'],
  reactStrictMode: true,
};

export default withMDX(config);
