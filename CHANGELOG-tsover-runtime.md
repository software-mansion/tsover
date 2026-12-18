# 0.0.8

- The operator helpers are exported by name (`__tsover_add`, `__tsover_sub`, `__tsover_mul`, `__tsover_div`, `__tsover_pow`, `__tsover_mod`), so rewritten code can import them instead of relying on globals that production bundles tree-shake away. The globals are still installed.
- A CommonJS build, under the `require` export condition.

# 0.0.7

- Importing or referencing `tsover-runtime/disable` acts as an explicit disable mechanism for new versions of `tsover`

# 0.0.6

- Remove unused dependencies
- Improve build output

# 0.0.5

- Support for '%' overloads

# 0.0.4

- Support for '\*\*' overloads

# 0.0.3

- Not exporting the helper functions, limiting the public API surface.

# 0.0.2

- Populating the global scope with helper functions, so that code transformers (like `tsover/plugin`, `unplugin-typegpu`) have access to them without requiring a direct runtime dependency (a transitive dependency is fine).

# 0.0.1

- Initial release of the `tsover-runtime` package.
- `Operator` object with reexported symbols.
- `add`, `sub`, `mul`, `div` functions.
- `TsoverEnabled` type, to apply conditional logic at the type level.
