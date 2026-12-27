import { $ } from 'bun';
import { createHash } from 'node:crypto';
import { copyFile, cp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import compiler from '../../tsover/package.json';
import { repository } from '../package.json';
import { removeArtifacts } from './artifacts';

// Match the npm and Go names used by TypeScript's release builds.
function goTarget(os: string, arch: string) {
  const GOOS = os === 'win32' ? 'windows' : os === 'sunos' ? 'illumos' : os;
  const GOARCH =
    arch === 'x64'
      ? 'amd64'
      : arch === 'mips64el'
        ? 'mips64le'
        : arch === 'ppc64' && os !== 'aix'
          ? 'ppc64le'
          : arch;
  return { GOOS, GOARCH, GOARM: '6', CGO_ENABLED: '0', GOWORK: 'off' };
}

// Build the same CJS entry points as 5.x and 6.x without building either
// compiler. Keep TypeScript's own API exports and dist files intact.
async function bundlePlugin(main: string) {
  const workspace = join(import.meta.dir, '../../..');
  await $`pnpm --filter @tsover/plugin --filter tsover run build`.cwd(workspace);
  await cp(join(workspace, 'packages/tsover/dist'), join(main, 'dist'), {
    recursive: true,
    force: false,
    errorOnExist: true,
  });
  return Object.fromEntries(
    Object.entries(compiler.exports).filter(
      ([key]) => key === './plugin' || key.startsWith('./plugin/'),
    ),
  );
}

// Use the matching released JS API instead of patching two unrelated Hereby
// pipelines. The only native executable in the output is built from source.
export async function buildPackages(
  go: string,
  out: string,
  version: string,
  cmd: string,
  commit: string,
  integrity: string,
  moduleName: string,
  targets = `${process.platform}-${process.arch}`,
) {
  const main = join(out, 'tsover');
  await rm(main, { recursive: true, force: true });
  await mkdir(main, { recursive: true });
  const archive = (
    await $`npm pack --ignore-scripts --silent --prefer-offline typescript@${version}`
      .cwd(out)
      .text()
  ).trim();
  if (archive !== `typescript-${version}.tgz`)
    throw new Error(`Unexpected npm archive: ${archive}`);
  const digest = createHash('sha512')
    .update(await readFile(join(out, archive)))
    .digest('base64');
  if ('sha512-' + digest !== integrity) throw new Error(`Integrity mismatch for ${archive}`);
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
  const prefix = '@tsover/tsover-';
  const supported = Object.keys(deps).map((key) => key.slice(prefix.length));
  const platforms = targets === 'all' ? supported : targets.split(',');
  for (const platform of platforms) {
    if (!Object.hasOwn(deps, prefix + platform))
      throw new Error('Unsupported npm platform: ' + platform);
  }
  await removeArtifacts(out, version, supported);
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
  const plugin = await bundlePlugin(main);
  await manifest(main, {
    ...pkg,
    name: 'tsover',
    exports: { ...pkg.exports, ...plugin },
    dependencies: { ...pkg.dependencies, ...compiler.dependencies },
    optionalDependencies: deps,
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
  async function pack(dir: string, name: string) {
    await writeFile(
      join(dir, 'NOTICE.txt'),
      notice + '\n\ntsover modifications Copyright 2026 Software Mansion S.A.\n',
    );
    await writeFile(
      join(dir, 'README.md'),
      `# ${name}

Native TypeScript ${version} with operator overloading. See [tsover](https://tsover.swmansion.com) for setup.
The compiler checks overloads. For runtime dispatch use the bundled plugin
(\`tsover/plugin/vite\` or \`typescript/plugin/vite\` under the TypeScript alias)
and install \`tsover-runtime\` in your application.
`,
    );
    await $`npm pack --silent --ignore-scripts --pack-destination ${out}`.cwd(dir);
  }

  for (const platform of new Set(platforms)) {
    const [os, arch] = platform.split('-');
    const target = goTarget(os, arch);
    const name = prefix + platform;
    const native = join(out, 'tsover-' + platform);
    const exe = join(native, 'lib', os === 'win32' ? 'tsc.exe' : 'tsc');
    // removeArtifacts left any unrecognized or different-version directory
    // intact. Fail on a collision rather than overwriting its contents.
    await mkdir(native);
    await manifest(native, {
      name,
      os: [os],
      cpu: [arch],
      files: ['lib', 'NOTICE.txt'],
      exports: { './package.json': './package.json' },
    });

    await copyFile(join(main, 'LICENSE'), join(native, 'LICENSE'));
    await cp(join(go, 'internal/bundled/libs'), join(native, 'lib'), { recursive: true });
    const flags = `-s -w -X ${moduleName}/internal/core.version=${version}+tsover`;
    await $`go build -tags=noembed -trimpath -ldflags=${flags} -o ${exe} ./cmd/${cmd}`
      .cwd(go)
      .env({ ...process.env, ...target });
    const info = await $`go version -m ${exe}`.cwd(go).text();
    for (const key of ['GOOS', 'GOARCH'] as const) {
      if (!info.split(/\s+/).includes(`${key}=${target[key]}`))
        throw new Error(`Invalid ${key} for ${name}`);
    }
    await pack(native, name);
  }
  await pack(main, 'tsover');
  console.log(`Built ${version} in ${out}`);
}
