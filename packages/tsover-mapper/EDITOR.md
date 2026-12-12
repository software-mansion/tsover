# Checking the demo in VS Code

The mapper supplies virtual TypeScript and source positions. Both stock language
servers returned diagnostics, hovers and semantic tokens in the automated
[editor tests](demo/lsp.test.mjs), even with `languageId: "plaintext"`.
VS Code itself was unavailable for this test.

VS Code uses a [TextMate grammar](https://code.visualstudio.com/api/language-extensions/syntax-highlight-guide)
for keywords, comments, strings and punctuation. Semantic tokens add information
such as which identifiers are classes. A tsconfig entry alone doesn't select a
grammar. The [demo workspace](demo/tsover.code-workspace) uses
[`files.associations`](https://code.visualstudio.com/docs/languages/overview#_add-a-file-extension-to-a-language)
to pick the existing TypeScript grammar for both extensions.

## Try it

1. Follow the [build instructions](README.md#try-it). Install Microsoft's
   [TypeScript 7 extension](https://marketplace.visualstudio.com/items?itemName=TypeScriptTeam.native-preview).
2. In **File → Open Workspace from File…**, select `demo/tsover.code-workspace`.
   Review the mapper and trust the workspace if you are comfortable running it.
   Approve the workspace SDK and mapper prompts if shown. The
   [7.1 RC announcement](https://devblogs.microsoft.com/typescript/announcing-typescript-7-1-rc/)
   explains why running external code requires permission.
3. Open `check.ts` and verify the TypeScript version is **7.1.1-rc**. If needed,
   run **TypeScript: Select TypeScript Version… → Use Workspace Version**.
   The workspace sets `js/ts.tsdk.path` to the demo's local package.
4. Open `example.tsover`. The status bar should say **TypeScript**. Hover
   `sum` to see `Vector`. Try **Developer: Inspect Editor Tokens and Scopes**
   on `const` and then on `b` in `a + b`. Look for TypeScript TextMate scopes
   on the keyword and a variable semantic token on the operand.
5. Change `a + b` to `a - b` on the `sum` line. The error should point at
   `-` before saving. Undo, then remove the directive. Both additions should
   now have ordinary TypeScript errors. Undo again.
6. In `function.gpu`, remove `'use gpu'` and check that `a += 2 * b` gets
   errors. Undo and check that the errors clear.

## Isolate editor behavior

Switch the language mode of `example.tsover` to **Plain Text** while keeping
`check.ts` open. Repeat steps 4 and 5. The TypeScript grammar should disappear.
Once the project is loaded, the server
[registers providers by filename pattern](https://github.com/microsoft/TypeScript/blob/v7.1-rc/tsc/internal/lsp/server.go#L472).
The [extension activates on JS and TS documents](https://github.com/microsoft/TypeScript/blob/v7.1-rc/packages/vscode-typescript/package.json#L31-L36),
so opening just a plain text file in a fresh window can miss activation.

Check the Problems panel for duplicate errors in TypeScript mode. Both a language
selector and the extension pattern can match. This is a potential client issue
that the server tests can't verify. Switching to Plain Text lets you compare the
two modes. If the editor shows no results, check workspace trust, the active SDK
and `js/ts.contentMappers.enabled`, then restart the TypeScript server.
