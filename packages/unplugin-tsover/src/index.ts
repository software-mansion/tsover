import path from 'node:path';
import { Minimatch } from 'minimatch';
import { createUnplugin } from 'unplugin';
import { transform } from './transform.js';

export { transform };

export interface Options {
  root?: string;
  include?: string | string[];
  exclude?: string | string[];
}

function patterns(value: string | string[]) {
  return [value].flat().map((glob) => new Minimatch(glob, { dot: true, matchBase: true }));
}

const plugin = createUnplugin<Options | undefined, false>((options = {}) => {
  const root = path.resolve(options.root ?? '.');
  const include = patterns(options.include ?? '**/*.{ts,tsx,mts,cts}');
  const exclude = patterns(options.exclude ?? '**/node_modules/**');
  return {
    name: 'unplugin-tsover',
    enforce: 'pre',
    transformInclude(id) {
      if (id.includes('\0') || /[?#]|\.d\.[cm]?ts$/.test(id)) return false;
      const file = path.resolve(root, id);
      const absolute = file.split(path.sep).join('/');
      const relative = path.relative(root, file).split(path.sep).join('/');
      const matches = (glob: Minimatch) => glob.match(absolute) || glob.match(relative);
      return !exclude.some(matches) && include.some(matches);
    },
    transform,
  };
});

export default plugin;
