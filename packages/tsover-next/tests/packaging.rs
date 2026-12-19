//! The npm packages `scripts/pack.mjs` assembles, used the way an installed
//! project uses them. The project's `node_modules` is put together by hand
//! from the assembled directories and the stock compiler already in this
//! repository, so nothing is downloaded. `scripts/e2e.mjs` does the same with
//! real package managers.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use common::{copy_dir, run, scratch, BINARY};
use serde_json::Value;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}-{arch}")
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "tsc.exe"
    } else {
        "tsc"
    }
}

fn node() -> PathBuf {
    PathBuf::from(if cfg!(windows) { "node.exe" } else { "node" })
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap())
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The assembled packages, built once for every test in this file.
fn packages() -> &'static Path {
    static PACKAGES: OnceLock<PathBuf> = OnceLock::new();
    PACKAGES.get_or_init(|| {
        let out = scratch("packaging-npm");
        let output = Command::new(node())
            .arg(Path::new(ROOT).join("scripts").join("pack.mjs"))
            .args(["--binary", BINARY, "--no-tarballs", "--out"])
            .arg(&out)
            .current_dir(ROOT)
            .output()
            .expect("node runs");
        assert!(
            output.status.success(),
            "pack.mjs failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        out
    })
}

/// The stock `typescript` package and its platform package, as installed in
/// this repository.
fn stock() -> (PathBuf, PathBuf) {
    let typescript =
        fs::canonicalize(Path::new(ROOT).join("node_modules/typescript-native")).unwrap();
    let package = format!("typescript-{}", platform());
    let platform_package = typescript
        .ancestors()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "node_modules"))
        .map(|dir| dir.join("@typescript").join(&package))
        .chain(
            fs::read_dir(Path::new(ROOT).join("../../node_modules/.pnpm"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(&format!("@typescript+{package}@7.1.2"))
                })
                .map(|entry| entry.path().join("node_modules/@typescript").join(&package)),
        )
        .find(|dir| dir.join("lib").join(exe_name()).is_file())
        .expect("the stock platform package is installed");
    (typescript, fs::canonicalize(platform_package).unwrap())
}

/// Links `to` to the directory `from`, or copies it where links are not allowed.
fn link_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(from, to).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(from, to).is_ok();
    if !linked {
        copy_dir(from, to);
    }
}

const VEC: &str = "import { Operator } from 'tsover-runtime';

export class Vec {
  constructor(
    public x: number,
    public y: number,
  ) {}

  [Operator.plus](a: Vec, b: Vec): Vec {
    return new Vec(a.x + b.x, a.y + b.y);
  }

  [Operator.star](a: Vec, b: number): Vec {
    return new Vec(a.x * b, a.y * b);
  }
}
";

const MAIN: &str = "'use tsover';
import { Vec } from './vec.js';

const c: Vec = new Vec(1, 2) + new Vec(3, 4) * 2;
console.log(c.x, c.y);
";

const BAD: &str = "'use tsover';
import { Vec } from './vec.js';

export const bad = new Vec(1, 2) + new Date(3, 4);
";

/// A project with `typescript` aliased to @tsover/typescript and `tsover`
/// installed, laid out the way npm installs them.
fn project(name: &str) -> PathBuf {
    let packages = packages();
    let dir = scratch(name);
    let modules = dir.join("node_modules");
    copy_dir(&packages.join("typescript"), &modules.join("typescript"));
    copy_dir(&packages.join("tsover"), &modules.join("tsover"));
    copy_dir(
        &packages.join(format!("platform-{}", platform())),
        &modules.join(format!("@tsover/typescript-{}", platform())),
    );
    let (_, stock_platform) = stock();
    link_dir(
        &stock_platform,
        &modules.join(format!("@typescript/typescript-{}", platform())),
    );
    let tsover_modules = fs::canonicalize(Path::new(ROOT).join("node_modules")).unwrap();
    link_dir(
        &fs::canonicalize(tsover_modules.join("tsover-runtime")).unwrap(),
        &modules.join("tsover-runtime"),
    );
    for dependency in ["unplugin", "minimatch", "@jridgewell/remapping"] {
        link_dir(
            &fs::canonicalize(tsover_modules.join(dependency)).unwrap(),
            &modules.join(dependency),
        );
    }
    fs::write(
        dir.join("package.json"),
        r#"{ "name": "project", "private": true, "type": "module" }"#,
    )
    .unwrap();
    fs::write(
        dir.join("tsconfig.json"),
        r#"{
  "compilerOptions": {
    "target": "es2022",
    "module": "nodenext",
    "strict": true,
    "rootDir": "src",
    "outDir": "dist",
    "skipLibCheck": true
  },
  "include": ["src"]
}"#,
    )
    .unwrap();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/vec.ts"), VEC).unwrap();
    fs::write(dir.join("src/main.ts"), MAIN).unwrap();
    dir
}

#[test]
fn drop_in_package_mirrors_stock_typescript() {
    let packages = packages();
    let (stock_typescript, _) = stock();
    let stock_manifest = json(&stock_typescript.join("package.json"));
    let manifest = json(&packages.join("typescript/package.json"));

    assert_eq!(manifest["name"], "@tsover/typescript");
    // getExePath and VS Code's extension both insist on exactly this.
    assert_eq!(manifest["bin"], serde_json::json!({ "tsc": "./bin/tsc" }));
    assert_eq!(manifest["exports"], stock_manifest["exports"]);
    assert_eq!(manifest["type"], stock_manifest["type"]);
    assert_eq!(
        manifest["optionalDependencies"][format!("@tsover/typescript-{}", platform())],
        manifest["version"]
    );
    // Every exported file is there.
    for target in manifest["exports"].as_object().unwrap().values() {
        let target = target.as_str().unwrap();
        assert!(
            packages.join("typescript").join(target).is_file(),
            "{target}"
        );
    }
    // The stock JavaScript is unchanged.
    for file in [
        "dist/api/async/api.js",
        "dist/vscode/moduleLoader.js",
        "lib/getExePath.js",
    ] {
        assert_eq!(
            fs::read(packages.join("typescript").join(file)).unwrap(),
            fs::read(stock_typescript.join(file)).unwrap(),
            "{file}"
        );
    }
    let version = fs::read_to_string(packages.join("typescript/lib/version.cjs")).unwrap();
    assert!(
        version.contains("exports.version = \"7.1.2\";"),
        "{version}"
    );
}

#[test]
fn platform_package_holds_the_binary_and_depends_on_stock() {
    let packages = packages();
    let dir = packages.join(format!("platform-{}", platform()));
    let manifest = json(&dir.join("package.json"));
    assert_eq!(
        manifest["name"],
        format!("@tsover/typescript-{}", platform())
    );
    assert_eq!(
        manifest["dependencies"][format!("@typescript/typescript-{}", platform())],
        "7.1.2"
    );
    assert_eq!(manifest["preferUnplugged"], true);
    let (os, cpu) = platform()
        .split_once('-')
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .unwrap();
    assert_eq!(manifest["os"][0], os);
    assert_eq!(manifest["cpu"][0], cpu);
    assert_eq!(
        fs::read(dir.join("lib").join(exe_name())).unwrap(),
        fs::read(BINARY).unwrap()
    );
}

#[test]
fn tsover_package_exports_every_plugin() {
    let packages = packages();
    let manifest = json(&packages.join("tsover/package.json"));
    assert_eq!(
        manifest["bin"],
        serde_json::json!({ "tsover": "./bin/tsover.js" })
    );
    // Rewritten code imports the helpers tsover-runtime exports by name.
    assert_eq!(manifest["peerDependencies"]["tsover-runtime"], ">=0.0.8");
    assert_eq!(manifest["engines"]["node"], ">=18.12.0");
    let names = [
        "vite", "rollup", "rolldown", "esbuild", "webpack", "rspack", "options",
    ];
    for name in names {
        let entry = &manifest["exports"][format!("./plugin/{name}")];
        for condition in ["import", "require"] {
            for field in ["types", "default"] {
                let file = entry[condition][field].as_str().unwrap();
                assert!(packages.join("tsover").join(file).is_file(), "{file}");
            }
        }
    }
    // The tsdk directory VS Code is pointed at in the side-by-side setup.
    let tsdk = json(&packages.join("tsover/tsdk/package.json"));
    assert_eq!(tsdk["name"], "@tsover/typescript");
    assert!(tsdk["bin"]["tsc"].is_string());
}

#[test]
fn installed_tsc_checks_and_emits() {
    let dir = project("packaging-tsc");
    let tsc = dir.join("node_modules/typescript/bin/tsc");
    fs::write(dir.join("src/bad.ts"), BAD).unwrap();
    let rejected = run(
        &node(),
        &[tsc.to_str().unwrap(), "-p", ".", "--pretty", "false"],
        &dir,
    );
    assert_eq!(rejected.code, 2, "{}{}", rejected.stdout, rejected.stderr);
    assert_eq!(
        rejected.stdout.trim(),
        "src/bad.ts(4,20): error TS2365: Operator '+' cannot be applied to types 'Vec' and 'Date'."
    );

    fs::remove_file(dir.join("src/bad.ts")).unwrap();
    let emitted = run(
        &node(),
        &[tsc.to_str().unwrap(), "-p", ".", "--rewriteOperators"],
        &dir,
    );
    assert_eq!(emitted.code, 0, "{}{}", emitted.stdout, emitted.stderr);
    let ran = run(&node(), &["dist/main.js"], &dir);
    assert_eq!(ran.stdout.trim(), "7 10", "{}", ran.stderr);
}

#[test]
fn the_binary_finds_the_stock_compiler_it_depends_on() {
    let dir = project("packaging-where");
    let (_, stock_platform) = stock();
    let tsover = dir.join("node_modules/tsover/bin/tsover.js");
    let where_ = run(&node(), &[tsover.to_str().unwrap(), "where"], &dir);
    assert_eq!(where_.code, 0, "{}", where_.stderr);
    let libs = where_
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("libs:"))
        .expect("`tsover where` names the overlay")
        .trim()
        .to_string();
    let marker = fs::read_to_string(Path::new(&libs).join(".tsover-overlay")).unwrap();
    // The marker names the compiler the way a user would, without the
    // verbatim prefix `fs::canonicalize` adds on Windows.
    let expected = stock_platform.join("lib").join(exe_name());
    let expected = expected.to_string_lossy();
    assert_eq!(
        marker.lines().nth(1).unwrap(),
        expected.strip_prefix(r"\\?\").unwrap_or(&expected)
    );
    // `tsover tsc` through the same launcher.
    let checked = run(&node(), &[tsover.to_str().unwrap(), "tsc", "-p", "."], &dir);
    assert_eq!(checked.code, 0, "{}{}", checked.stdout, checked.stderr);
}

#[test]
fn api_client_spawns_tsover_and_every_export_resolves() {
    let dir = project("packaging-api");
    fs::write(
        dir.join("api.mjs"),
        r#"const cp = process.getBuiltinModule('node:child_process');
const spawned = [];
const spawn = cp.spawn;
cp.spawn = (exe, args, options) => (spawned.push(exe), spawn(exe, args, options));
const { createRequire } = await import('node:module');
const require = createRequire(import.meta.url);
const failed = [];
for (const key of Object.keys(require('typescript/package.json').exports)) {
  const specifier = key === '.' ? 'typescript' : 'typescript/' + key.slice(2);
  try {
    key.endsWith('.json') ? require(specifier) : await import(specifier);
  } catch (error) {
    failed.push(specifier + ': ' + error.message);
  }
}
const { API } = await import('typescript/async');
const api = new API({ cwd: process.cwd() });
const files = (await api.parseConfigFile('tsconfig.json')).fileNames.length;
await api.close();
console.log(JSON.stringify({ failed, files, spawned, version: require('typescript').version }));
"#,
    )
    .unwrap();
    let output = run(&node(), &["api.mjs"], &dir);
    let report: Value = serde_json::from_str(output.stdout.trim())
        .unwrap_or_else(|_| panic!("{}{}", output.stdout, output.stderr));
    assert_eq!(report["failed"], serde_json::json!([]));
    assert_eq!(report["files"], 2);
    assert_eq!(report["version"], "7.1.2");
    let spawned = report["spawned"][0].as_str().unwrap();
    let expected = dir
        .join("node_modules/@tsover")
        .join(format!("typescript-{}", platform()))
        .join("lib")
        .join(exe_name());
    assert_eq!(
        fs::canonicalize(spawned).unwrap(),
        fs::canonicalize(expected).unwrap()
    );
}

#[test]
fn plugin_rewrites_with_a_source_map_from_esm_and_commonjs() {
    let dir = project("packaging-plugin");
    fs::write(
        dir.join("plugin.mjs"),
        r#"import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const { default: vite } = await import('tsover/plugin/vite');
// CommonJS gets the plugin itself, as `module.exports`.
const webpack = require('tsover/plugin/webpack');
const plugin = vite();
const context = { warn: (message) => console.error(message) };
const id = process.cwd() + '/src/main.ts';
const results = {
  included: plugin.transformInclude(id),
  excluded: plugin.transformInclude(process.cwd() + '/node_modules/x/index.ts'),
  untouched: await plugin.transform.call(context, 'const c = a + b;', id),
  rewritten: await plugin.transform.call(context, "'use tsover';\nconst c = a + b;\n", id),
  commonjs: Object.fromEntries(
    ['vite', 'rollup', 'rolldown', 'esbuild', 'webpack', 'rspack'].map((name) => [
      name,
      typeof require('tsover/plugin/' + name),
    ]),
  ),
  webpack: typeof webpack,
};
plugin.buildEnd();
console.log(JSON.stringify(results));
"#,
    )
    .unwrap();
    let output = run(&node(), &["plugin.mjs"], &dir);
    let report: Value = serde_json::from_str(output.stdout.trim())
        .unwrap_or_else(|_| panic!("{}{}", output.stdout, output.stderr));
    assert_eq!(report["included"], true);
    assert_eq!(report["excluded"], false);
    assert_eq!(report["untouched"], Value::Null);
    assert_eq!(report["webpack"], "function");
    for (name, kind) in report["commonjs"].as_object().unwrap() {
        assert_eq!(kind, "function", "require('tsover/plugin/{name}')");
    }
    let rewritten = &report["rewritten"];
    assert_eq!(
        rewritten["code"],
        "'use tsover';import { __tsover_add } from \"tsover-runtime\";\nconst c = __tsover_add(a , b);\n"
    );
    assert_eq!(rewritten["map"]["version"], 3);
    assert_eq!(
        rewritten["map"]["sourcesContent"][0],
        "'use tsover';\nconst c = a + b;\n"
    );
    assert!(rewritten["map"]["mappings"].as_str().unwrap().contains(';'));
}

/// Runs a Node script in `dir` and parses the JSON it prints last.
fn node_json(dir: &Path, name: &str, script: &str, env: &[(&str, &str)]) -> Value {
    fs::write(dir.join(name), script).unwrap();
    let output = Command::new(node())
        .arg(name)
        .current_dir(dir)
        .envs(env.iter().copied())
        .output()
        .expect("node runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim().lines().last().unwrap_or_default()).unwrap_or_else(|_| {
        panic!(
            "{name} exited with {}:\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn plugin_output_loads_the_runtime_it_calls() {
    let dir = project("packaging-plugin-runtime");
    let report = node_json(
        &dir,
        "build.mjs",
        r#"import { writeFileSync } from 'node:fs';
const { default: vite } = await import('tsover/plugin/vite');
const plugin = vite();
const id = process.cwd() + '/src/probe.ts';
// Nothing else in the program imports tsover-runtime.
const { code } = await plugin.transform.call({ warn() {} }, "'use tsover';\nconst seven = 7;\nexport const val = seven + 2;\n", id);
plugin.buildEnd();
writeFileSync('probe.mjs', code);
const { val } = await import('./probe.mjs');
console.log(JSON.stringify({ val }));
"#,
        &[],
    );
    assert_eq!(report["val"], 9);
}

#[test]
fn plugin_patterns_are_relative_to_the_working_directory() {
    let dir = project("packaging-plugin-patterns");
    let script = r#"import { resolve } from 'node:path';
const { default: vite } = await import('tsover/plugin/vite');
const cwd = process.cwd();
const included = vite({ include: 'src/**/*.ts' });
const excluded = vite({ exclude: ['./src/**/*.ts'] });
const named = vite({ include: '*.mts' });
const defaults = vite();
console.log(JSON.stringify({
  include: [included.transformInclude(cwd + '/src/probe.ts'), included.transformInclude(cwd + '/lib/probe.ts')],
  exclude: [excluded.transformInclude(cwd + '/src/probe.ts'), excluded.transformInclude(cwd + '/lib/probe.ts')],
  named: [named.transformInclude(cwd + '/deep/a.mts'), named.transformInclude(cwd + '/deep/a.ts')],
  query: included.transformInclude(cwd + '/src/probe.ts?v=1'),
  // A component's script block is a module of its language.
  blocks: [
    defaults.transformInclude(cwd + '/src/W.vue?vue&type=script&setup=true&lang.ts'),
    defaults.transformInclude(cwd + '/src/W.vue?vue&type=script&lang=tsx'),
    defaults.transformInclude(cwd + '/src/W.vue?vue&type=style&index=0&lang.css'),
    // Read only to warn of scopes it cannot rewrite.
    defaults.transformInclude(cwd + '/src/W.vue'),
    vite({ exclude: '**/*.vue' }).transformInclude(cwd + '/src/W.vue?vue&type=script&lang.ts'),
    vite({ include: '**/*.js' }).transformInclude(cwd + '/src/W.vue?vue&type=script&lang.js'),
  ],
  defaults: [
    defaults.transformInclude(cwd + '/src/a.ts'),
    defaults.transformInclude(resolve(cwd, '../elsewhere/a.ts')),
    defaults.transformInclude(cwd + '/node_modules/x/a.ts'),
    defaults.transformInclude(resolve(cwd, '../node_modules/x/a.ts')),
  ],
}));
"#;
    // A working directory whose name is glob syntax is still a literal root.
    for cwd in [dir.clone(), dir.join("app{1,2}")] {
        fs::create_dir_all(&cwd).unwrap();
        let report = node_json(&cwd, "patterns.mjs", script, &[]);
        let at = cwd.display();
        assert_eq!(report["include"], serde_json::json!([true, false]), "{at}");
        assert_eq!(report["exclude"], serde_json::json!([false, true]), "{at}");
        assert_eq!(report["named"], serde_json::json!([true, false]), "{at}");
        assert_eq!(report["query"], true, "{at}");
        assert_eq!(
            report["blocks"],
            serde_json::json!([true, true, false, true, false, true]),
            "{at}"
        );
        assert_eq!(
            report["defaults"],
            serde_json::json!([true, true, false, false]),
            "{at}"
        );
    }
}

#[test]
fn a_failing_transform_server_fails_its_requests_and_nothing_else() {
    let dir = project("packaging-plugin-crash");
    let script = r#"const { default: vite } = await import('tsover/plugin/vite');
const plugin = vite();
const id = process.cwd() + '/src/main.ts';
const context = { warn() {} };
const transform = (code) => plugin.transform.call(context, code, id);
const outcome = (settled) => settled.status === 'fulfilled' ? 'ok' : settled.reason.message;
const big = "'use tsover';\n" + 'x = a + b;\n'.repeat(100000);
const results = {};
// Writes to a server that dies at once, among them more than a pipe holds.
results.crashed = (await Promise.allSettled([transform("'use tsover'; a + b"), transform(big)])).map(outcome);
if (!process.env.TSOVER_BIN) {
  // A server that exited normally after a build does not fail the next one's requests.
  await transform("'use tsover'; a + b");
  plugin.buildEnd();
  results.reused = outcome((await Promise.allSettled([transform("'use tsover'; c + d")]))[0]);
  // Code the server cannot read fails alone, and at once.
  results.surrogate = (await Promise.allSettled([
    transform("'use tsover'; a + '" + String.fromCharCode(0xd800) + "'"),
    transform("'use tsover'; a + b"),
  ])).map(outcome);
  plugin.buildEnd();
}
console.log(JSON.stringify(results));
"#;
    // `node transform --stdio` exits at once, like a server that crashed.
    let report = node_json(
        &dir,
        "crash.mjs",
        script,
        &[("TSOVER_BIN", node().to_str().unwrap())],
    );
    for message in report["crashed"].as_array().unwrap() {
        let message = message.as_str().unwrap();
        assert!(
            message.contains("the transform server exited with code 1"),
            "{message}"
        );
    }
    let report = node_json(&dir, "crash.mjs", script, &[]);
    assert_eq!(report["reused"], "ok");
    let surrogate = report["surrogate"].as_array().unwrap();
    assert!(
        surrogate[0]
            .as_str()
            .unwrap()
            .contains("unpaired UTF-16 surrogate"),
        "{surrogate:?}"
    );
    assert_eq!(surrogate[1], "ok");
}

#[test]
fn webpack_loader_keeps_and_composes_source_maps() {
    let dir = project("packaging-plugin-loader");
    let report = node_json(
        &dir,
        "loader.mjs",
        r#"import { createRequire, SourceMap } from 'node:module';
const require = createRequire(import.meta.url);
const { unpluginFactory } = await import('tsover/plugin');
const id = process.cwd() + '/src/main.ts';
const results = {};
for (const framework of ['webpack', 'rspack']) {
  const plugin = unpluginFactory({}, { framework });
  // The plugin adds its own rules, not unplugin's transform loader: one
  // for modules and Vue components, and one after vue-loader, which takes
  // a component's blocks and nothing else.
  const rules = [];
  plugin[framework]({ options: { module: { rules } } });
  const [rule, after] = rules;
  const [use] = rule.use({ resource: id, resourceQuery: '' });
  const block = { resource: process.cwd() + '/src/W.vue', resourceQuery: '?vue&type=script&lang.ts' };
  const loader = require(use.loader);
  const run = (code, map, meta) =>
    new Promise((resolve, reject) => {
      loader.call(
        {
          resource: id,
          _module: { type: 'javascript/auto' },
          getOptions: () => use.options,
          emitWarning() {},
          async: () => (error, code, map, meta) =>
            error ? reject(error) : resolve({ code, map, meta }),
        },
        code,
        map,
        meta,
      );
    });
  // Where the rewritten `b` comes from.
  const origin = ({ code, map }) => {
    const lines = code.split('\n');
    const line = lines.findIndex((text) => text.includes('__tsover_add('));
    const column = lines[line].indexOf(', b)') + 2;
    const entry = new SourceMap(typeof map === 'string' ? JSON.parse(map) : map).findEntry(line, column);
    return [entry.originalSource.split('/').pop(), entry.originalLine, entry.originalColumn];
  };
  const source = "'use tsover';\nconst c = a + b;\n";
  // The module arrives as it is on disk...
  const alone = origin(await run(source));
  // ...or from an earlier loader that added a line to original.ts.
  const earlier = {
    version: 3,
    sources: ['original.ts'],
    sourcesContent: ["'use tsover';const c = a + b;\n"],
    names: [],
    // Line 1 column 0 is column 13 of line 0, and column 14 (`b`) is 27.
    mappings: 'AAAA;AAAa,cAAc',
  };
  const composed = origin(await run(source, JSON.stringify(earlier)));
  // Metadata from earlier loaders is passed on, without an AST of the code
  // before the rewrite.
  const meta = { sentinel: 42 };
  const untouched = await run('const c = a + b;\n', earlier, meta);
  const rewritten = await run(source, undefined, { ...meta, webpackAST: {} });
  plugin.buildEnd();
  results[framework] = {
    alone,
    composed,
    untouched: untouched.map === earlier && untouched.meta === meta,
    meta: rewritten.meta,
    rules: rules.map((added) => added.enforce),
    after: [after.use({ resource: id, resourceQuery: '' }).length, after.use(block).length],
  };
}
console.log(JSON.stringify(results));
"#,
        &[],
    );
    for framework in ["webpack", "rspack"] {
        let result = &report[framework];
        assert_eq!(result["rules"], serde_json::json!(["pre", "post"]));
        assert_eq!(result["after"], serde_json::json!([0, 1]));
        assert_eq!(result["alone"], serde_json::json!(["main.ts", 1, 14]));
        assert_eq!(
            result["composed"],
            serde_json::json!(["original.ts", 0, 27])
        );
        assert_eq!(result["untouched"], true);
        assert_eq!(result["meta"], serde_json::json!({ "sentinel": 42 }));
    }
}

#[test]
fn declarations_match_what_the_modules_export() {
    let dir = project("packaging-declarations");
    fs::create_dir(dir.join("types")).unwrap();
    // A strict consumer that checks libraries, with no bundler installed.
    fs::write(
        dir.join("types/tsconfig.json"),
        r#"{
  "compilerOptions": {
    "module": "nodenext",
    "strict": true,
    "noEmit": true,
    "skipLibCheck": false,
    "types": []
  },
  "include": ["*"]
}"#,
    )
    .unwrap();
    fs::write(
        dir.join("types/esm.mts"),
        r#"import vite from 'tsover/plugin/vite';
import esbuild from 'tsover/plugin/esbuild';
import webpack from 'tsover/plugin/webpack';
import type { TsOverPluginOptions } from 'tsover/plugin/options';
import { esbuildPlugin, unplugin, unpluginFactory, vitePlugin } from 'tsover/plugin';
import { tsoverVersion, version } from 'typescript';

// The aggregate entry, whose declarations must not take in unplugin's: they
// need every bundler's, `@farmfe/core` and `unloader` among them.
const all = [esbuildPlugin(), vitePlugin(), unplugin.rollup(), unplugin.webpack(), typeof unpluginFactory];
const options: TsOverPluginOptions = { include: 'src/**/*.ts' };
const same: Parameters<typeof vite>[0] = options;
// One plugin, not an array: assignable to a bundler's plugin type.
const plugin: { name: string } = vite(options);
const setup: (build: { onLoad(): void }) => void | Promise<void> = esbuild().setup;
const apply: (compiler: { hooks: object }) => void = webpack().apply;
export const used: string[] = [plugin.name, typeof setup, typeof apply, tsoverVersion, version, typeof same, typeof all];
"#,
    )
    .unwrap();
    fs::write(
        dir.join("types/cjs.cts"),
        r#"import vite = require('tsover/plugin/vite');
import rspack = require('tsover/plugin/rspack');
import aggregate = require('tsover/plugin');
import type { TsOverPluginOptions } from 'tsover/plugin/options';

export const rollup = aggregate.rollupPlugin();

export const options: TsOverPluginOptions = { mode: 'runtime' };

export const plugins: Array<{ name: string } | { apply(compiler: unknown): void }> = [vite(), rspack()];
"#,
    )
    .unwrap();
    let tsc = dir.join("node_modules/typescript/bin/tsc");
    let checked = run(
        &node(),
        &[tsc.to_str().unwrap(), "-p", "types", "--pretty", "false"],
        &dir,
    );
    assert_eq!(checked.code, 0, "{}{}", checked.stdout, checked.stderr);
    // And at runtime: CommonJS gets the function, ESM its default.
    let report = node_json(
        &dir,
        "shape.cjs",
        r#"const vite = require('tsover/plugin/vite');
const { tsoverVersion } = require('typescript');
import('tsover/plugin/vite').then((esm) =>
  console.log(JSON.stringify({ cjs: typeof vite, esm: typeof esm.default, tsoverVersion })),
);
"#,
        &[],
    );
    assert_eq!(report["cjs"], "function");
    assert_eq!(report["esm"], "function");
    assert_eq!(
        report["tsoverVersion"],
        json(&packages().join("tsover/package.json"))["version"]
    );
}

/// Without `process.execve` (Node before 22.15, or Windows) the launchers
/// run the binary as a child. Stopping the launcher must stop the child, or
/// a watch or language server outlives its editor.
#[cfg(unix)]
#[test]
fn fallback_launchers_pass_termination_on() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let dir = project("packaging-launchers");
    fs::write(dir.join("noexecve.cjs"), "process.execve = undefined;\n").unwrap();
    let launchers = [
        (
            "node_modules/typescript/bin/tsc",
            vec!["--watch", "-p", ".", "--pretty", "false"],
        ),
        (
            "node_modules/tsover/bin/tsover.js",
            vec!["tsc", "--watch", "-p", ".", "--pretty", "false"],
        ),
    ];
    for (launcher, args) in launchers {
        let mut child = Command::new(node())
            .args(["--require", "./noexecve.cjs", launcher])
            .args(&args)
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("Watching for file changes") {
            line.clear();
            assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "{launcher} ended");
        }
        let binaries = common::child_processes(child.id());
        assert_eq!(binaries.len(), 1, "{launcher}: {binaries:?}");

        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{launcher} ignored SIGTERM");
            std::thread::sleep(Duration::from_millis(50));
        }
        while common::process_alive(binaries[0]) {
            if Instant::now() > deadline {
                common::kill_process(binaries[0]);
                panic!("{launcher} left its binary running");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn api_client_type_checks_overloaded_code() {
    let dir = project("packaging-api-check");
    fs::write(dir.join("src/bad.ts"), BAD).unwrap();
    let report = node_json(
        &dir,
        "check.mjs",
        r#"import path from 'node:path';
const results = {};
for (const mode of ['sync', 'async']) {
  const { API } = await import(`typescript/${mode}`);
  const api = new API({ cwd: process.cwd() });
  const errors = async (program) =>
    (await program.getSemanticDiagnostics()).map((d) => `${path.basename(d.fileName)} ${d.code} ${d.text}`);
  try {
    const snapshot = await api.createSnapshot({ openProjects: [path.resolve('tsconfig.json')] });
    const config = await api.parseConfigFile('tsconfig.json');
    results[mode] = {
      snapshot: await errors(snapshot.getProjects()[0].program),
      program: await errors(await api.createProgram(config.fileNames, config.options)),
    };
  } finally {
    await api.close();
  }
}
console.log(JSON.stringify(results));
"#,
        &[],
    );
    let expected = serde_json::json!([
        "bad.ts 2365 Operator '+' cannot be applied to types 'Vec' and 'Date'."
    ]);
    for mode in ["sync", "async"] {
        assert_eq!(report[mode]["snapshot"], expected, "{mode}");
        assert_eq!(report[mode]["program"], expected, "{mode}");
    }
}

/// Links dev dependencies of this package, such as bundlers, into a project.
fn link_dev_dependencies(dir: &Path, dependencies: &[&str]) {
    let tsover_modules = fs::canonicalize(Path::new(ROOT).join("node_modules")).unwrap();
    for dependency in dependencies {
        let installed = fs::canonicalize(tsover_modules.join(dependency))
            .unwrap_or_else(|_| panic!("{dependency} is a dev dependency: run pnpm install"));
        link_dir(&installed, &dir.join("node_modules").join(dependency));
    }
}

/// Vue script blocks are rewritten in the component's source, in a build
/// and under the dev server, and so are Svelte scripts; a
/// `'use tsover'` scope in Astro's frontmatter, which tsover never sees,
/// gets a warning instead of being left alone silently.
#[test]
fn vite_rewrites_component_scripts_or_warns_of_them() {
    let dir = project("packaging-components");
    link_dev_dependencies(&dir, &["vite", "@vitejs/plugin-vue", "vue"]);
    let widget = "<script setup lang=\"ts\">\n'use tsover';\nimport { Vec } from './vec';\nconst props = defineProps<{ a: Vec; b: Vec }>();\nconst sum: Vec = props.a + props.b;\n</script>\n\n<template><p>{{ sum.x }},{{ sum.y }}</p></template>\n";
    fs::write(dir.join("src/Widget.vue"), widget).unwrap();
    fs::write(
        dir.join("src/vec.ts"),
        "import 'tsover-runtime';\nexport class Vec {\n  constructor(public x: number, public y: number) {}\n  [Symbol.operatorPlus](a: Vec, b: Vec) {\n    return new Vec(a.x + b.x, a.y + b.y);\n  }\n}\n",
    )
    .unwrap();
    // A directive Vue moves away from the top of `<script>`, which is only
    // warned of; and TSX, which the dev server makes a module of.
    fs::write(
        dir.join("src/Top.vue"),
        "<script lang=\"ts\">\n'use tsover';\nexport const n = 1;\n</script>\n<script setup lang=\"ts\">\nconst m = 2;\n</script>\n<template><p>{{ m }}</p></template>\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/Tsx.vue"),
        "<script setup lang=\"tsx\">\n'use tsover';\nconst x = { v: 1 };\nconst total = x + x;\n</script>\n<template><p>{{ total }}</p></template>\n",
    )
    .unwrap();
    let report = node_json(
        &dir,
        "components.mjs",
        r#"import { readFileSync } from 'node:fs';
import nodeModule, { SourceMap } from 'node:module';
// Svelte is this package's dev dependency, which the project would find:
// without it, the plugin reads a component's markup itself.
nodeModule.registerHooks?.({
  resolve(specifier, context, next) {
    if (specifier === 'svelte/compiler') {
      throw Object.assign(new Error(`Cannot find module '${specifier}'`), { code: 'MODULE_NOT_FOUND' });
    }
    return next(specifier, context);
  },
});
const { default: vite } = await import('tsover/plugin/vite');
const cwd = process.cwd();
const transformed = async (id, code) => {
  const plugin = vite();
  if (!plugin.transformInclude(id)) return 'excluded';
  const warnings = [];
  const result = await plugin.transform.call({ warn: (message) => warnings.push(message) }, code, id);
  plugin.buildEnd();
  return result === null ? warnings : 'rewritten';
};
const vue = readFileSync('src/Widget.vue', 'utf8');
const results = {
  svelte: await transformed(cwd + '/src/C.svelte', "<script lang=\"ts\">\n'use tsover';\nlet n = a + b;\n</script>"),
  // Without Svelte installed, its markup is read past what shows a
  // `<script>` as text; where it cannot be read to its end, that is said.
  svelteMarkup: await transformed(cwd + '/src/C.svelte', "<code>{'<script>'}</code>\n<p title=\"<script>\">{`${'}'}`}</p>\n<script>\n'use tsover';\nlet n = a + b;\n</script>"),
  svelteUnread: await transformed(cwd + '/src/C.svelte', "<p>{'<script>}</p>\n<script>\n'use tsover';\nlet n = a + b;\n</script>"),
  astro: await transformed(cwd + '/src/A.astro', "---\n'use tsover';\nconst n = a + b;\n---\n<p>{n}</p>"),
  astroScript: await transformed(cwd + '/src/A.astro', "---\nconst n = 1;\n---\n<script>\n'use tsover';\nx = a + b;\n</script>"),
  vue: await transformed(cwd + '/src/Widget.vue', vue),
  vueWithoutLang: await transformed(cwd + '/src/Widget.vue', vue.replace(' lang="ts"', '').replace(/<\{.*\}>/, '').replace(': Vec =', ' =')),
  none: await transformed(cwd + '/src/C.svelte', '<script>let n = a + b;</script>'),
  excluded: await transformed(cwd + '/node_modules/x/C.svelte', "<script>'use tsover';</script>"),
};
// plugin-vue compares the component as it compiled it with the file it
// reads after an edit, to tell what changed: both are the rewrite.
const hot = vite();
const context = { file: cwd + '/src/Widget.vue', read: async () => vue };
await hot.handleHotUpdate(context);
results.hotRead = (await context.read()).includes('__tsover_add(');
hot.buildEnd();
// And the real dev server, with plugin-vue.
const { createServer } = await import('vite');
const { default: pluginVue } = await import('@vitejs/plugin-vue');
const logged = [];
const logger = {
  info() {}, warn: (message) => logged.push(message), warnOnce: (message) => logged.push(message),
  error: (message) => logged.push(message), clearScreen() {}, hasErrorLogged: () => false, hasWarned: false,
};
const server = await createServer({
  configFile: false, root: cwd, logLevel: 'warn', customLogger: logger, appType: 'custom',
  server: { middlewareMode: true, hmr: false, ws: false }, plugins: [vite(), pluginVue()],
});
const served = await server.transformRequest('/src/Widget.vue');
// Where the right operand and a template expression map back to.
const lines = served.code.split('\n');
const at = (needle) => {
  const line = lines.findIndex((text) => text.includes(needle));
  const entry = new SourceMap(served.map).findEntry(line, lines[line].indexOf(needle));
  return [entry.originalLine, entry.originalColumn];
};
const { createSSRApp, h } = await import('vue');
const { renderToString } = await import('vue/server-renderer');
const { default: Widget } = await server.ssrLoadModule('/src/Widget.vue');
const { Vec } = await server.ssrLoadModule('/src/vec.ts');
const html = await renderToString(
  createSSRApp({ render: () => h(Widget, { a: new Vec(1, 2), b: new Vec(3, 4) }) }),
);
// Requested twice, as after an edit, a component warns once.
await server.transformRequest('/src/Top.vue');
server.moduleGraph.invalidateAll();
await server.transformRequest('/src/Top.vue');
await server.transformRequest('/src/Tsx.vue');
const tsx = await server.transformRequest('/src/Tsx.vue?vue&type=script&setup=true&lang.tsx');
results.devServer = {
  html: html.replace(/<[^>]*>/g, ''),
  operand: at('props.b'),
  template: at('sum.y'),
  tsx: tsx.code.includes('__tsover_add('),
  logged,
};
console.log(JSON.stringify(results));
// Closing a middleware-mode server without a WebSocket server never settles.
process.exit(0);
"#,
        &[],
    );
    let warning = |name: &str, text: &str| {
        let warnings = report[name]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: {report}"));
        assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
        let warning = warnings[0].as_str().unwrap();
        assert!(
            warning.contains("is not rewritten") && warning.contains(text),
            "{name}: {warning}"
        );
    };
    warning("astro", "frontmatter");
    warning("svelteUnread", "did not read to the end");
    for quiet in ["astroScript", "none"] {
        assert_eq!(report[quiet], serde_json::json!([]), "{quiet}");
    }
    for rewritten in ["svelte", "svelteMarkup", "vue", "vueWithoutLang"] {
        assert_eq!(report[rewritten], "rewritten", "{rewritten}: {report}");
    }
    assert_eq!(report["excluded"], "excluded");
    assert_eq!(report["hotRead"], true);
    let dev = &report["devServer"];
    assert_eq!(dev["html"], "4,6", "{dev}");
    assert_eq!(dev["operand"], serde_json::json!([4, 27]), "{dev}");
    assert_eq!(dev["template"], serde_json::json!([7, 28]), "{dev}");
    assert_eq!(dev["tsx"], true, "{dev}");
    let logged: Vec<&str> = dev["logged"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message.as_str().unwrap())
        .collect();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].contains("Top.vue") && logged[0].contains("top of <script>"),
        "{logged:?}"
    );
}

/// The programs in `tests/fixtures/bundlers/matrix.mjs`, built by every
/// bundler tsover has a plugin for, as ES modules and as CommonJS where the
/// bundler takes CommonJS, with production settings, and run under Node;
/// then Vue and Svelte components compiled with and without tsover, which
/// must come out the same (`differential.mjs`).
/// The bundlers are this package's dev dependencies, so nothing is
/// downloaded. Rollup, and Vite's build with it, take CommonJS only through
/// `@rollup/plugin-commonjs`, so they build ES modules alone.
#[test]
fn bundled_output_runs_under_every_bundler() {
    let dir = project("packaging-bundlers");
    link_dev_dependencies(
        &dir,
        &[
            "vite",
            "rollup",
            "rolldown",
            "esbuild",
            "webpack",
            "@rspack/core",
            "@vitejs/plugin-vue",
            "vue",
            "vue-loader",
            "svelte",
            "@sveltejs/vite-plugin-svelte",
            "happy-dom",
        ],
    );
    let fixtures = Path::new(ROOT).join("tests/fixtures/bundlers");
    fs::copy(
        fixtures.join("differential.mjs"),
        dir.join("differential.mjs"),
    )
    .unwrap();
    let script = fs::read_to_string(fixtures.join("matrix.mjs")).unwrap();
    let report = node_json(&dir, "matrix.mjs", &script, &[]);
    let cases = report.as_array().unwrap();
    let failed: Vec<String> = cases
        .iter()
        .filter(|case| case["ok"] != true)
        .map(|case| format!("{}: {}", case["case"], case))
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
    let names: Vec<&str> = cases
        .iter()
        .map(|case| case["case"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "operators: vite esm",
            "operators: vite esm ssr",
            "operators: vite mts",
            "operators: rollup esm",
            "operators: rollup mts",
            "operators: rolldown esm",
            "operators: rolldown cjs",
            "operators: rolldown cts",
            "operators: rolldown mts",
            "operators: esbuild esm",
            "operators: esbuild cjs",
            "operators: esbuild cts",
            "operators: esbuild mts",
            "operators: webpack esm",
            "operators: webpack cjs",
            "operators: webpack cts",
            "operators: webpack mts",
            "operators: rspack esm",
            "operators: rspack cjs",
            "operators: rspack cts",
            "operators: rspack mts",
            "type-only: rolldown cjs",
            "type-only: rolldown export=",
            "type-only: esbuild cjs",
            "type-only: esbuild export=",
            "type-only: webpack cjs",
            "type-only: webpack export=",
            "type-only: rspack cjs",
            "type-only: rspack export=",
            "locals: vite esm",
            "locals: vite esm ssr",
            "locals: rollup esm",
            "locals: rolldown esm",
            "locals: esbuild esm",
            "locals: webpack esm",
            "locals: rspack esm",
            "exports: rolldown computed",
            "exports: rolldown assign",
            "exports: rolldown ambient",
            "exports: rolldown empty-import",
            "exports: esbuild computed",
            "exports: esbuild assign",
            "exports: esbuild ambient",
            "exports: esbuild empty-import",
            "exports: webpack computed",
            "exports: webpack assign",
            "exports: webpack ambient",
            "exports: webpack empty-import",
            "exports: webpack cast",
            "exports: webpack non-null",
            "exports: webpack paren",
            "exports: webpack template-key",
            "exports: webpack key",
            "exports: webpack assign-module",
            "exports: rspack computed",
            "exports: rspack assign",
            "exports: rspack ambient",
            "exports: rspack empty-import",
            "exports: rspack cast",
            "exports: rspack non-null",
            "exports: rspack paren",
            "exports: rspack template-key",
            "exports: rspack key",
            "exports: rspack assign-module",
            "guard: vite esm ssr",
            "guard: vite paren ssr",
            "guard: vite exports ssr",
            "guard: vite umd ssr",
            "guard: vite try ssr",
            "guard: vite hot ssr",
            "guard: rollup esm",
            "guard: rollup paren",
            "guard: rollup exports",
            "guard: rollup umd",
            "guard: rollup try",
            "guard: rollup hot",
            "guard: webpack esm",
            "guard: webpack paren",
            "guard: webpack exports",
            "guard: webpack umd",
            "guard: webpack try",
            "guard: webpack hot",
            "esm-output: esbuild plain",
            "esm-output: esbuild classic-jsx",
            "esm-output: esbuild automatic-jsx",
            "esm-output: esbuild await-using",
            "esm-output: esbuild cts",
            "esm-output: esbuild cjs",
            "esm-output: esbuild commonjs-package",
            "esm-output: esbuild unbundled",
            "esm-output: esbuild packages",
            "esm-output: esbuild bare-first",
            "esm-output: esbuild split",
            "esm-output: esbuild bare-first-split",
            "esm-output: esbuild bare-first-cjs",
            "legacy: vite esm",
            "legacy: rollup esm",
            "legacy: rolldown esm",
            "legacy: rolldown cjs",
            "legacy: esbuild esm",
            "legacy: esbuild cjs",
            "legacy: webpack esm",
            "legacy: webpack cjs",
            "legacy: rspack esm",
            "legacy: rspack cjs",
            "compound: vite esm",
            "compound: vite esm ssr",
            "compound: rollup esm",
            "compound: rolldown esm",
            "compound: rolldown cjs",
            "compound: esbuild esm",
            "compound: esbuild cjs",
            "compound: webpack esm",
            "compound: webpack cjs",
            "compound: rspack esm",
            "compound: rspack cjs",
            "bom: vite esm",
            "bom: rollup esm",
            "bom: webpack esm",
            "bom: rspack esm",
            "stray: vite esm",
            "stray: rollup esm",
            "stray: rolldown esm",
            "stray: esbuild esm",
            "stray: webpack esm",
            "stray: rspack esm",
            "raw: vite esm",
            "raw: esbuild esm",
            "vue: vite ts ssr",
            "vue: vite ts-await ssr",
            "vue: vite js ssr",
            "vue: webpack ts",
            "vue: webpack ts-await",
            "vue: webpack js",
            "vue: rspack ts",
            "vue: rspack ts-await",
            "vue: rspack js",
            "vue-query: vite glob ssr",
            "vue-query: vite direct ssr",
            "vue-query: vite destructure-default ssr",
            "vue-query: webpack direct",
            "vue-query: webpack destructure-default",
            "vue-query: rspack direct",
            "vue-query: rspack destructure-default",
            "vue-macros: vite destructure-default ssr",
            "vue-macros: vite with-defaults ssr",
            "vue-macros: vite runtime-default ssr",
            "vue-macros: vite model ssr",
            "vue-macros: vite strict-await ssr",
            "vue-macros: vite strict-await-semicolons ssr",
            "vue-macros: vite js-strict-await ssr",
            "vue-macros: webpack destructure-default",
            "vue-macros: webpack with-defaults",
            "vue-macros: webpack runtime-default",
            "vue-macros: webpack model",
            "vue-macros: webpack strict-await",
            "vue-macros: webpack strict-await-semicolons",
            "vue-macros: webpack js-strict-await",
            "vue-macros: rspack destructure-default",
            "vue-macros: rspack with-defaults",
            "vue-macros: rspack runtime-default",
            "vue-macros: rspack model",
            "vue-macros: rspack strict-await",
            "vue-macros: rspack strict-await-semicolons",
            "vue-macros: rspack js-strict-await",
            "vue-map: vite ts ssr",
            "vue-map: vite js ssr",
            "vue-map: webpack ts",
            "vue-map: webpack js",
            "vue-map: rspack ts",
            "vue-map: rspack js",
            "vue-map-twice: webpack js",
            "vue-map-twice: rspack js",
            "helper-name: vite vue-comment ssr",
            "helper-name: vite vue-string ssr",
            "helper-name: vite vue-ts-comment ssr",
            "helper-name: vite svelte-comment ssr",
            "helper-name: vite svelte-string ssr",
            "helper-name: webpack vue-comment",
            "helper-name: webpack vue-string",
            "helper-name: webpack vue-ts-comment",
            "helper-name: rspack vue-comment",
            "helper-name: rspack vue-string",
            "helper-name: rspack vue-ts-comment",
            "svelte: vite ts ssr",
            "svelte: vite js ssr",
            "svelte: vite generic ssr",
            "svelte: vite generic-arrow ssr",
            "svelte: vite markup ssr",
            "svelte: vite query ssr",
            "differential: vue vite ssr build",
            "differential: vue vite client build",
            "differential: vue vite ssr dev",
            "differential: vue vite client dev",
            "differential: vue webpack ssr build",
            "differential: svelte vite ssr build",
            "differential: svelte vite client build",
            "differential: svelte vite ssr dev",
            "differential: svelte vite client dev",
        ]
    );
}

/// `tsover transform FILE` prints the rewrite for reading. Its helpers are
/// not bound, which it says, on stderr so the code stays as it is.
#[test]
fn transform_command_says_its_output_does_not_run_alone() {
    let dir = project("packaging-transform");
    let launcher = dir.join("node_modules/tsover/bin/tsover.js");
    let rewritten = run(
        &node(),
        &[launcher.to_str().unwrap(), "transform", "src/main.ts"],
        &dir,
    );
    assert_eq!(rewritten.code, 0, "{}", rewritten.stderr);
    assert!(
        rewritten.stdout.contains("__tsover_add("),
        "{}",
        rewritten.stdout
    );
    assert!(!rewritten.stdout.contains("tsover-runtime\";"));
    assert!(
        rewritten.stderr.contains("without importing them"),
        "{}",
        rewritten.stderr
    );
    let untouched = run(
        &node(),
        &[launcher.to_str().unwrap(), "transform", "src/vec.ts"],
        &dir,
    );
    assert_eq!(untouched.stderr, "");
}

/// Node 18 has no `String.prototype.isWellFormed`, and the plugin supports it.
#[test]
fn plugin_works_without_newer_string_methods() {
    let dir = project("packaging-plugin-node18");
    let report = node_json(
        &dir,
        "old-node.mjs",
        r#"delete String.prototype.isWellFormed;
const { default: rollup } = await import('tsover/plugin/rollup');
const plugin = rollup();
const id = process.cwd() + '/src/a.ts';
const context = { warn() {} };
const { code } = await plugin.transform.call(context, "'use tsover'; x + y;", id);
const surrogate = await plugin.transform
  .call(context, "'use tsover'; x + '" + String.fromCharCode(0xd800) + "';", id)
  .catch((error) => error.message);
plugin.buildEnd();
console.log(JSON.stringify({ code, surrogate }));
"#,
        &[],
    );
    assert!(
        report["code"]
            .as_str()
            .unwrap()
            .contains("__tsover_add(x , y)"),
        "{report}"
    );
    assert!(
        report["surrogate"]
            .as_str()
            .unwrap()
            .contains("unpaired UTF-16 surrogate"),
        "{report}"
    );
}

/// Runs `scripts/pack.mjs` with `args`.
fn pack(args: &[&str]) -> common::Run {
    let script = Path::new(ROOT).join("scripts").join("pack.mjs");
    let mut all = vec![script.to_str().unwrap(), "--binary", BINARY];
    all.extend_from_slice(args);
    run(&node(), &all, Path::new(ROOT))
}

#[test]
fn pack_refuses_a_version_that_is_not_semver() {
    let out = scratch("packaging-pack-semver");
    let packed = pack(&[
        "--version",
        "7.1.02",
        "--no-tarballs",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_ne!(packed.code, 0);
    assert!(
        packed.stderr.contains("does not track TypeScript"),
        "{}",
        packed.stderr
    );
    assert!(fs::read_dir(&out).unwrap().next().is_none());
}

/// Repacking replaces the package's own earlier tarballs, nothing else, and
/// the harnesses refuse a set of tarballs from different releases.
#[test]
fn repacking_keeps_other_files_and_releases_apart() {
    let out = scratch("packaging-pack-tarballs");
    let tarballs = out.join("tarballs");
    fs::create_dir_all(&tarballs).unwrap();
    let platform_package = format!("tsover-typescript-{}", platform());
    let unrelated = ["tsover-2026-notes.txt", "tsover-typescript-notes.tgz"];
    for name in unrelated {
        fs::write(tarballs.join(name), "keep").unwrap();
    }
    fs::write(
        tarballs.join(format!("{platform_package}-7.1.2.tgz")),
        "old",
    )
    .unwrap();
    // The other packages of 7.1.2, as a full pack records them.
    fs::write(
        tarballs.join("index.json"),
        r#"{
  "typescript": { "file": "tsover-typescript-7.1.2.tgz", "version": "7.1.2" },
  "tsover": { "file": "tsover-7.1.2.tgz", "version": "7.1.2" },
  "platforms": { "elsewhere-x64": "an-older-format.tgz" }
}"#,
    )
    .unwrap();

    let out_arg = out.to_str().unwrap();
    let packed = pack(&["--only-platform", "--version", "7.1.3", "--out", out_arg]);
    assert_eq!(packed.code, 0, "{}{}", packed.stdout, packed.stderr);
    let mut names: Vec<String> = fs::read_dir(&tarballs)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let mut expected = vec![
        "index.json".to_string(),
        format!("{platform_package}-7.1.3.tgz"),
    ];
    expected.extend(unrelated.iter().map(|name| name.to_string()));
    expected.sort();
    assert_eq!(names, expected);
    let index = json(&tarballs.join("index.json"));
    assert_eq!(index["platforms"][platform()]["version"], "7.1.3");
    assert!(index["platforms"].get("elsewhere-x64").is_none());

    let report = node_json(
        &out,
        "read.mjs",
        &format!(
            r#"import {{ readTarballs }} from {};
try {{
  readTarballs({}, {});
  console.log(JSON.stringify({{ read: true }}));
}} catch (error) {{
  console.log(JSON.stringify({{ error: error.message }}));
}}
"#,
            serde_json::to_string(&url_of(
                &Path::new(ROOT).join("scripts").join("tarballs.mjs")
            ))
            .unwrap(),
            serde_json::to_string(tarballs.to_str().unwrap()).unwrap(),
            serde_json::to_string(&platform()).unwrap(),
        ),
        &[],
    );
    let error = report["error"].as_str().unwrap_or_default();
    assert!(error.contains("different releases"), "{report}");
    assert!(error.contains("platform 7.1.3"), "{report}");
}

/// A `file:` URL for an absolute path, which `import` takes on every platform.
fn url_of(path: &Path) -> String {
    let path = path.to_str().unwrap().replace('\\', "/");
    if path.starts_with('/') {
        format!("file://{path}")
    } else {
        format!("file:///{path}")
    }
}
