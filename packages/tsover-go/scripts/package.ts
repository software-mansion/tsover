import { $ } from 'bun';
import { copyFile, cp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { repository } from '../package.json';

// Use the matching released JS API instead of patching two unrelated Hereby
// pipelines. The only native executable in the output is built from source.
export async function buildPackages(
  go: string,
  out: string,
  version: string,
  cmd: string,
  commit: string,
  moduleName: string,
) {
  const platform = `${process.platform}-${process.arch}`;
  const main = join(out, 'tsover');
  const native = join(out, 'tsover-' + platform);
  const name = '@tsover/tsover-' + platform;
  const exe = join(native, 'lib', process.platform === 'win32' ? 'tsc.exe' : 'tsc');
  for (const dir of [main, native]) {
    await rm(dir, { recursive: true, force: true });
    await mkdir(dir, { recursive: true });
  }
  const archive = (
    await $`npm pack --ignore-scripts --silent --prefer-offline typescript@${version}`
      .cwd(out)
      .text()
  ).trim();
  if (archive !== `typescript-${version}.tgz`)
    throw new Error(`Unexpected npm archive: ${archive}`);
  await $`tar -xzf ${archive} --strip-components=1 -C ${main}`.cwd(out);
  await rm(join(out, archive));
  const pkg = await Bun.file(join(main, 'package.json')).json();
  if (pkg.gitHead !== commit || pkg.version !== version)
    throw new Error('npm and Go source revisions differ');
  delete pkg.gitHead;
  const deps = Object.fromEntries(
    Object.entries(pkg.optionalDependencies).map(([key, value]) => {
      if (!key.startsWith('@typescript/typescript-') || value !== version)
        throw new Error('Unexpected dependency: ' + key);
      return [key.replace('@typescript/typescript-', '@tsover/tsover-'), value];
    }),
  );
  if (!deps[name]) throw new Error('Unsupported npm platform: ' + platform);
  const metadata = {
    version,
    repository,
    author: 'Software Mansion S.A.',
    license: pkg.license,
    engines: pkg.engines,
    homepage: 'https://tsover.swmansion.com',
    bugs: { url: 'https://github.com/software-mansion/tsover/issues' },
    description: 'A native TypeScript compiler with type-safe operator overloading',
    keywords: [...pkg.keywords, 'operator-overloading'],
    type: pkg.type,
    preferUnplugged: true,
    publishConfig: { access: 'public' },
  };
  const manifest = (dir: string, data: object) =>
    writeFile(join(dir, 'package.json'), JSON.stringify({ ...data, ...metadata }, null, 2) + '\n');
  await manifest(main, { ...pkg, name: 'tsover', optionalDependencies: deps });
  await manifest(native, {
    name,
    os: [process.platform],
    cpu: [process.arch],
    files: ['lib', 'NOTICE.txt'],
    exports: { './package.json': './package.json' },
  });

  const resolver = join(main, 'lib/getExePath.js');
  const source = await readFile(resolver, 'utf8');
  if (source.split('@typescript').length !== 2) throw new Error('Unexpected launcher scope');
  const adapted = source
    .replace('@typescript', '@tsover')
    .replace('baseName === "typescript" ? "tsc" : "tsgo"', '"tsc"');
  await writeFile(
    resolver,
    '// Modified by Software Mansion S.A. to resolve the tsover binary.\n' + adapted,
  );
  const notice = await readFile(join(main, 'NOTICE.txt'), 'utf8');
  await copyFile(join(main, 'LICENSE'), join(native, 'LICENSE'));
  for (const dir of [main, native]) {
    await writeFile(
      join(dir, 'NOTICE.txt'),
      notice + '\n\ntsover modifications Copyright 2026 Software Mansion S.A.\n',
    );
    await writeFile(
      join(dir, 'README.md'),
      `# ${dir === main ? 'tsover' : name}

Native TypeScript ${version} with operator overloading. See [tsover](https://tsover.swmansion.com) for setup.
The compiler checks overloads. Rewriting operators at runtime requires a separate transform.
`,
    );
  }

  await cp(join(go, 'internal/bundled/libs'), join(native, 'lib'), { recursive: true });
  // Stock tsc must invalidate build info that was checked with overloads.
  const flags = `-s -w -X ${moduleName}/internal/core.version=${version}+tsover`;
  await $`go build -tags=noembed -trimpath -ldflags=${flags} -o ${exe} ./cmd/${cmd}`
    .cwd(go)
    .env({ ...process.env, GOWORK: 'off' });
  for (const dir of [native, main]) {
    await $`npm pack --silent --ignore-scripts --pack-destination ${out}`.cwd(dir);
  }
  console.log(`Built ${version} in ${out}`);
}
