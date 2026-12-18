import { defineConfig } from 'tsdown';

export default defineConfig({
  // ES module for `import`, CommonJS for `require`: code tsover rewrites
  // binds the helpers with whichever its own module kind uses.
  format: ['esm', 'cjs'],
  entry: ['src/index.ts'],
  copy: ['src/disable.d.ts'],
  platform: 'neutral',
  target: false,
  unbundle: true,
  sourcemap: false,
});
