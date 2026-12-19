# tsover-runtime

Minimal runtime library for overloading operators in [tsover](https://tsover.swmansion.com).

## What it exports

- `Operator`: the symbols overloads are keyed by (`Operator.plus` is `Symbol.operatorPlus`, and so on) and `Operator.deferOperation`, which an overload returns to fall back to the built-in operator.
- `__tsover_add`, `__tsover_sub`, `__tsover_mul`, `__tsover_div`, `__tsover_pow` and `__tsover_mod`: the functions tsover rewrites `+`, `-`, `*`, `/`, `**` and `%` into inside `'use tsover'` scopes. A rewritten file imports the ones it calls (`import { __tsover_add } from "tsover-runtime"`, or `require` in CommonJS), so your project needs `tsover-runtime` as a dependency. You do not call them yourself.
- `TsoverEnabled`: a type that is `true` when the program is checked by tsover.
- `tsover-runtime/disable`: types only. Add it to `compilerOptions.types` to turn tsover's operator checking off for a program.

The package works with both `import` and `require`. Loading it also installs the six helpers as globals of the same names, for code rewritten by older tools, which calls them without importing them: `import "tsover-runtime"` (or `require`) installs them even in a production bundle.

## Documentation

To get started, or to learn more about the project, [visit the official website](https://tsover.swmansion.com).

## tsover is created by Software Mansion

[![swm](https://logo.swmansion.com/logo?color=white&variant=desktop&width=150&tag=tsover-github 'Software Mansion')](https://swmansion.com)

Since 2012 [Software Mansion](https://swmansion.com) is a software agency with
experience in building web and mobile apps. We are Core React Native
Contributors and experts in dealing with all kinds of React Native issues. We
can help you build your next dream product –
[Hire us](https://swmansion.com/contact/projects?utm_source=tsover&utm_medium=readme).
