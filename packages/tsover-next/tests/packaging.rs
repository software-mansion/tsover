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
    for dependency in ["unplugin", "minimatch"] {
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
    for name in ["vite", "rollup", "rolldown", "esbuild", "webpack", "rspack"] {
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
    assert_eq!(
        Path::new(marker.lines().nth(1).unwrap()),
        stock_platform.join("lib").join(exe_name())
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
    let rewritten = &report["rewritten"];
    assert_eq!(
        rewritten["code"],
        "'use tsover';\nconst c = __tsover_add(a , b);\n"
    );
    assert_eq!(rewritten["map"]["version"], 3);
    assert_eq!(
        rewritten["map"]["sourcesContent"][0],
        "'use tsover';\nconst c = a + b;\n"
    );
    assert!(rewritten["map"]["mappings"].as_str().unwrap().contains(';'));
}
