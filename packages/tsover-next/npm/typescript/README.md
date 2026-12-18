# @tsover/typescript

TypeScript 7 with operator overloading, as a drop-in replacement for the `typescript` package.

```json
{
  "devDependencies": {
    "typescript": "npm:@tsover/typescript@__VERSION__"
  }
}
```

`tsc`, the editor and the TypeScript API (`typescript/sync`, `typescript/async`, ...) then run [tsover](https://tsover.swmansion.com), which wraps the unmodified native compiler from `typescript@__TYPESCRIPT__`.

This package contains the JavaScript files of `typescript@__TYPESCRIPT__` unchanged (Apache-2.0, see `LICENSE` and `NOTICE.txt`); only `package.json`, `lib/tsc.js` and `lib/version.cjs` differ. The native executable comes from `@tsover/typescript-<platform>-<arch>`.
