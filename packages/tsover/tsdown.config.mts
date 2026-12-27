import { defineConfig } from 'tsdown';

export default defineConfig({
  format: ['cjs'],
  entry: {
    plugin: 'src/plugin/index.ts',
    'plugin/vite': 'src/plugin/vite.ts',
    'plugin/webpack': 'src/plugin/webpack.ts',
    'plugin/rolldown': 'src/plugin/rolldown.ts',
    'plugin/rollup': 'src/plugin/rollup.ts',
    'plugin/esbuild': 'src/plugin/esbuild.ts',
    'plugin/rspack': 'src/plugin/rspack.ts',
  },
  platform: 'node',
  // All compiler packages ship these adapters. Keep their runtime dependencies external.
  external: ['@babel/core', 'minimatch', 'unplugin'],
});
