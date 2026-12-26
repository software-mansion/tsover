import { $ } from 'bun';
import * as jsonc from 'comment-json';
import { existsSync } from 'fs';
import { rm, mkdir, readFile, writeFile } from 'fs/promises';
import { resolve } from 'path';

// The same override applies to the initial bootstrap and subsequent test builds.
const tag = process.env.TSOVER_TYPESCRIPT_TAG ?? process.argv[2];

const SWM_LICENSE = `\
/*
 * Copyright 2026 Software Mansion S.A.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
`;

const SWM_CHANGE_NOTICE = `\
/*! Modified by Software Mansion S.A. in 2026 to implement operator overloading. */
`;

if (!tag) {
  console.log('No tag specified. Fetching available tags from GitHub...\n');

  const allTags: string[] = [];
  let url: string | null = 'https://api.github.com/repos/microsoft/TypeScript/tags?per_page=100';

  while (url) {
    const response: Response = await fetch(url);
    if (!response.ok) {
      console.error('Failed to fetch tags from GitHub');
      process.exit(1);
    }

    const tags = (await response.json()) as Array<{ name: string }>;
    allTags.push(...tags.map((t) => t.name));

    // Parse Link header for pagination
    const linkHeader = response.headers.get('link');
    url = null;

    if (linkHeader) {
      const nextMatch = linkHeader.match(/<([^>]+)>;\s*rel="next"/);
      if (nextMatch) {
        url = nextMatch[1];
      }
    }
  }

  console.log('Available tags:');
  for (const t of allTags) {
    console.log(`  - ${t}`);
  }
  console.log(`\nTotal: ${allTags.length} tags`);
  console.log('\nUsage: bun scripts/patch.ts <tag>');
  process.exit(1);
}

const typescriptTargetDir = resolve(import.meta.dir, '..', 'typescript');
const versionFilePath = resolve(typescriptTargetDir, '.tsover-version');

console.log(`Patching TypeScript ${tag} ...`);

// Check if we already have the correct version
let shouldClone = true;
if (existsSync(versionFilePath)) {
  const currentVersion = await readFile(versionFilePath, 'utf-8');
  if (currentVersion.trim() === tag) {
    console.log(`TypeScript ${tag} already downloaded. Resetting and reapplying patches...`);
    shouldClone = false;
  } else {
    console.log(
      `Mismatched version: ${currentVersion.trim()} != ${tag}. Resetting and reapplying patches...`,
    );
  }
}

function injectBefore(source: string, toInject: string, postludePattern: RegExp): string {
  const result = postludePattern.exec(source);
  if (!result || result.length < 1) {
    throw new Error('Could not find pattern to inject after');
  }

  return source.slice(0, result.index) + toInject + source.slice(result.index);
}

function injectAfter(source: string, preludePattern: RegExp, toInject: string): string {
  const result = preludePattern.exec(source);
  if (!result || result.length < 1) {
    throw new Error('Could not find pattern to inject after');
  }

  const injectPoint = result.index + result[0].length;
  return source.slice(0, injectPoint) + toInject + source.slice(injectPoint);
}

if (shouldClone) {
  // Remove existing directory if it exists
  if (existsSync(typescriptTargetDir)) {
    console.log(`Removing existing directory: ${typescriptTargetDir}`);
    await rm(typescriptTargetDir, { recursive: true, force: true });
  }

  // Create directory
  await mkdir(typescriptTargetDir, { recursive: true });

  // Clone the TypeScript repository (shallow clone, single branch, single commit)
  console.log(`Cloning microsoft/TypeScript@${tag} ...`);
  await $`git clone --depth 1 --branch ${tag} --single-branch https://github.com/microsoft/TypeScript.git ${typescriptTargetDir}`;

  // Write version file
  await writeFile(versionFilePath, tag);
} else {
  // Reset local unstaged changes
  process.chdir(typescriptTargetDir);
  await $`git checkout -- .`;
  await $`git clean -fd`;
  // Write version file
  await writeFile(versionFilePath, tag);
}

// Store original directory and ensure we're in the target directory
const originalCwd = process.cwd();
process.chdir(typescriptTargetDir);

try {
  // Install dependencies
  console.log('Installing dependencies ...');
  await $`npm ci --no-fund --no-audit`;

  // Apply patches
  console.log('Applying tsover patches...');

  // Patch types.ts
  const typesPath = resolve(typescriptTargetDir, 'src', 'compiler', 'types.ts');
  let typesContent = await readFile(typesPath, 'utf-8');

  const patchErrors: unknown[] = [];

  // Both incremental programs and solution builds use the compiler version
  // to decide whether they can reuse diagnostics from .tsbuildinfo.
  const versionPath = resolve(typescriptTargetDir, 'src/compiler/corePublic.ts');
  const versionSource = await readFile(versionPath, 'utf8');
  const upstreamVersion = `export const version = "${tag.slice(1)}"`;
  if (!versionSource.includes(upstreamVersion))
    throw new Error(`Unexpected version in ${versionPath}`);
  await writeFile(
    versionPath,
    SWM_CHANGE_NOTICE +
      versionSource.replace(upstreamVersion, `export const version = "${tag.slice(1)}+tsover"`),
  );

  try {
    typesContent = SWM_CHANGE_NOTICE + typesContent;

    typesContent = injectAfter(
      typesContent,
      /export interface NodeLinks \{[\S\s]*nonExistentPropCheckCache\?: Set<string>;/,
      `
      useTsoverScope?: boolean;    // True if node is within a 'use tsover' directive scope,
      useGpuScope?: boolean;       // True if node is within a 'use gpu' directive scope
      `,
    );

    typesContent = injectAfter(
      typesContent,
      /export interface TypeChecker \{/,
      `
      __tsover__isInUseTsoverScope(node: Node): boolean;
      __tsover__isInUseGpuScope(node: Node): boolean;
      __tsover__couldHaveOverloadedOperators(
        left: Expression,
        operator: BinaryOperator,
        right: Expression,
        leftType: Type,
        rightType: Type,
      ): boolean;
      `,
    );

    await writeFile(typesPath, typesContent);

    console.log('  ✓ Patched types.ts');
  } catch (error) {
    patchErrors.push('  ✗ Could not find pattern in types.ts');
    patchErrors.push(error);
  }

  // Patch checker.ts
  const checkerPath = resolve(typescriptTargetDir, 'src', 'compiler', 'checker.ts');
  let checkerContent = await readFile(checkerPath, 'utf-8');

  try {
    checkerContent = SWM_CHANGE_NOTICE + checkerContent;

    if (!checkerContent.includes('isPrologueDirective')) {
      // Only import isPrologueDirective if it's not already imported
      checkerContent = injectBefore(
        checkerContent,
        `isPrologueDirective,`,
        /} from "\.\/_namespaces\/ts\.js";/,
      );
    }

    checkerContent = injectAfter(
      checkerContent,
      /export function createTypeChecker\(host: TypeCheckerHost\): TypeChecker \{/,
      `
    const __tsover__overloaded = {
        [SyntaxKind.PlusToken]: 'operatorPlus',
        [SyntaxKind.MinusToken]: 'operatorMinus',
        [SyntaxKind.AsteriskToken]: 'operatorStar',
        [SyntaxKind.SlashToken]: 'operatorSlash',
        [SyntaxKind.AsteriskAsteriskToken]: 'operatorStarStar',
        [SyntaxKind.PercentToken]: 'operatorPercent',
    };

    const __tsover__compoundOperators = {
        [SyntaxKind.PlusEqualsToken]: SyntaxKind.PlusToken,
        [SyntaxKind.MinusEqualsToken]: SyntaxKind.MinusToken,
        [SyntaxKind.AsteriskEqualsToken]: SyntaxKind.AsteriskToken,
        [SyntaxKind.SlashEqualsToken]: SyntaxKind.SlashToken,
        [SyntaxKind.AsteriskAsteriskEqualsToken]: SyntaxKind.AsteriskAsteriskToken,
        [SyntaxKind.PercentEqualsToken]: SyntaxKind.PercentToken,
    } as Record<SyntaxKind, BinaryOperator | undefined>;

    function __tsover__getDeferOperationSymbolType(): Type | undefined {
        const ctorType = getGlobalESSymbolConstructorSymbol(/*reportErrors*/ false);
        return ctorType && getTypeOfPropertyOfType(getTypeOfSymbol(ctorType), 'deferOperation' as __String);
    }

    function __tsover__findDirective(statements: readonly Statement[], directive: string): Statement | undefined {
        for (const statement of statements) {
            if (isPrologueDirective(statement)) {
                if (isStringLiteral(statement.expression) && statement.expression.text === directive) {
                    return statement;
                }
            }
            else {
                break;
            }
        }
        return undefined;
    }

    function __tsover__isInUseTsoverScope(node: Node): boolean {
        const links = getNodeLinks(node);
        if (links.useTsoverScope !== undefined) {
            return links.useTsoverScope;
        }
        return links.useTsoverScope = __tsover__computeIsInDirectiveScope(node, 'use tsover');
    }

    function __tsover__isInUseGpuScope(node: Node): boolean {
        const links = getNodeLinks(node);
        if (links.useGpuScope !== undefined) {
            return links.useGpuScope;
        }
        return links.useGpuScope = __tsover__computeIsInDirectiveScope(node, 'use gpu');
    }

    let __tsover__explicitlyDisabledCache: boolean | undefined;
    function __tsover__isExplicitlyDisabled(): boolean {
        if (__tsover__explicitlyDisabledCache !== undefined) {
            return __tsover__explicitlyDisabledCache;
        }

        const isDisabled = !!globalThisSymbol.exports?.has(escapeLeadingUnderscores("__tsover__disabled"));
        return __tsover__explicitlyDisabledCache = isDisabled;
    }

    function __tsover__computeIsInDirectiveScope(node: Node, directive: string): boolean {
        // Check source file level first
        const sourceFile = getSourceFileOfNode(node);
        if (__tsover__findDirective(sourceFile.statements, directive)) {
            return true;
        }

        // Walk up through containing functions (transitive lexical scope)
        let current: Node | undefined = node;
        while (current) {
            if (isFunctionLikeDeclaration(current) && current.body && isBlock(current.body)) {
                if (__tsover__findDirective(current.body.statements, directive)) {
                    return true;
                }
            }
            current = current.parent;
        }
        return false;
    }

    function __tsover__getOverloadOperandType(reference: Expression, type: Type): Type {
        // For naked type parameters, overload lookup should follow the current
        // control-flow branch instead of immediately widening back to the full constraint.
        if (type.flags & TypeFlags.TypeVariable) {
            const constraint = getBaseConstraintOfType(type as TypeVariable);
            if (constraint) {
                const target = getReferenceCandidate(skipParentheses(reference, /*excludeJSDocTypeAssertions*/ true));
                return getFlowTypeOfReference(target, constraint, constraint);
            }
        }
        return type;
    }

    function __tsover__isInOverloadingScope(node: Node): boolean {
        return __tsover__isInUseTsoverScope(node) || __tsover__isInUseGpuScope(node);
    }

    // Use the same candidate check for the transformer and the type checker.
    // In particular, do not distribute builtin arithmetic over unions.
    function __tsover__operands(left: Expression, operator: BinaryOperator, right: Expression, lhs: Type, rhs: Type) {
        const baseOp = __tsover__compoundOperators[operator] ?? operator;
        const name = __tsover__overloaded[baseOp as keyof typeof __tsover__overloaded];
        if (!name || __tsover__isExplicitlyDisabled() || !__tsover__isInOverloadingScope(left)) return;

        const leftType = __tsover__getOverloadOperandType(left, lhs);
        const rightType = __tsover__getOverloadOperandType(right, rhs);
        const property = getPropertyNameForKnownSymbolName(name);
        const hasOperator = (t: Type) => !!getTypeOfPropertyOfType(t, property);
        if (someType(leftType, hasOperator) || someType(rightType, hasOperator)) {
            return { leftType, rightType, property, baseOp };
        }
    }

    function __tsover__couldHaveOverloadedOperators(left: Expression, operator: BinaryOperator, right: Expression, lhs: Type, rhs: Type): boolean {
        return !!__tsover__operands(left, operator, right, lhs, rhs);
    }

    function __tsover__getOverloadReturnType(
        left: Expression,
        operatorToken: BinaryOperatorToken,
        right: Expression,
        lhs: Type,
        rhs: Type,
        checkBuiltin: (lt: Type, rt: Type, baseOp: BinaryOperator) => Type,
        reportInvalidPair: (a: Type, b: Type) => void,
    ): Type | undefined {
        const operands = __tsover__operands(left, operatorToken.kind, right, lhs, rhs);
        if (!operands) return undefined;
        const { leftType, rightType, property, baseOp } = operands;
        const defer = __tsover__getDeferOperationSymbolType();
        const hasUnion = (leftType.flags | rightType.flags) & TypeFlags.Union;

        // Missing methods and explicit deferral are the only ways to continue
        // dispatch. A present method with incompatible parameters is an error.
        function dispatch(receiver: Type, a: Type, b: Type): Type | undefined {
            const method = getTypeOfPropertyOfType(receiver, property);
            if (!method) return undefined;
            const signatures = getSignaturesOfType(method, SignatureKind.Call);
            for (const signature of signatures) {
                // Type parameters on a containing vector or matrix are already
                // substituted. Method-local parameters would require inference.
                if (signature.typeParameters?.length || getMinArgumentCount(signature) > 2) continue;
                const first = tryGetTypeAtPosition(signature, 0);
                const second = tryGetTypeAtPosition(signature, 1);
                const self = getThisTypeOfSignature(signature);
                if (!first || !second || (self && !isTypeAssignableTo(receiver, self)) ||
                    !isTypeAssignableTo(a, first) || !isTypeAssignableTo(b, second)) continue;

                const result = getReturnTypeOfSignature(signature);
                if (defer && isTypeIdenticalTo(result, defer)) return undefined;
                if (defer && someType(result, t => isTypeIdenticalTo(t, defer))) {
                    error(operatorToken, Diagnostics.An_operator_overload_must_return_either_a_value_or_Symbol_deferOperation_not_a_union_of_both);
                    return errorType;
                }
                return result;
            }

            if (signatures.length && signatures.every(s => s.typeParameters?.length)) {
                error(operatorToken, Diagnostics.Operator_overloads_cannot_declare_their_own_type_parameters);
            }
            else {
                reportInvalidPair(hasUnion ? a : lhs, hasUnion ? b : rhs);
            }
            return errorType;
        }

        if (!hasUnion) {
            return dispatch(leftType, leftType, rightType) ?? dispatch(rightType, leftType, rightType);
        }

        // Two independent values of the same T may be different members of T.
        // Adjacent reads of the same identifier agree even after reassignment.
        // Property reads and calls can run user code between reads.
        const l = skipParentheses(left, true);
        const r = skipParentheses(right, true);
        const sameValue = leftType === rightType && isIdentifier(l) && isIdentifier(r) &&
            isMatchingReference(l, r);
        if (!sameValue && !checkCrossProductUnion([leftType, rightType])) return errorType;

        const leftMembers = leftType.flags & TypeFlags.Union ? (leftType as UnionType).types : [leftType];
        const rightMembers = rightType.flags & TypeFlags.Union ? (rightType as UnionType).types : [rightType];
        const results = new Set<Type>();
        for (const a of leftMembers) {
            for (const b of sameValue ? [a] : rightMembers) {
                const result = dispatch(a, a, b) ?? dispatch(b, a, b) ?? checkBuiltin(a, b, baseOp);
                if (result === errorType) return errorType;
                results.add(result);
            }
        }
        return getUnionType([...results]);
    }
  `,
    );

    // Making some functions public for use outside of the type checker (by the plugin)
    checkerContent = injectAfter(
      checkerContent,
      /const checker: TypeChecker = {/,
      `
      __tsover__isInUseTsoverScope,
      __tsover__isInUseGpuScope,
      __tsover__couldHaveOverloadedOperators,
      `,
    );

    // Probe builtin union pairs with the original worker. Use the base
    // operator so assignment is checked once, against the final result.
    const worker =
      /(function checkBinaryLikeExpressionWorker\([^)]*?errorNode\?: Node,)\s*\): Type \{\s*const operator = operatorToken\.kind;/;
    if (!worker.test(checkerContent)) throw new Error('Missing binary expression worker');
    checkerContent = checkerContent.replace(
      worker,
      `$1
        builtinOperator?: BinaryOperator,
    ): Type {
        const operator = builtinOperator ?? operatorToken.kind;
        if (builtinOperator === undefined) {
            const result = __tsover__getOverloadReturnType(
                left, operatorToken, right, leftType, rightType, checkBuiltinPair, reportInvalidPair,
            );
            if (result) {
                if (result !== errorType) checkAssignmentOperator(result);
                return result;
            }
        }

        function reportInvalidPair(a: Type, b: Type) {
            if (a === leftType && b === rightType) return reportOperatorError();
            const detail = chainDiagnosticMessages(undefined, Diagnostics.Incompatible_union_members_0_and_1, ...getTypeNamesForErrorDisplay(a, b));
            const message = chainDiagnosticMessages(detail, Diagnostics.Operator_0_cannot_be_applied_to_types_1_and_2,
                tokenToString(operatorToken.kind), ...getTypeNamesForErrorDisplay(leftType, rightType));
            errorOrSuggestion(true, errorNode || operatorToken, message);
        }

        function checkBuiltinPair(a: Type, b: Type, baseOp: BinaryOperator): Type {
            // TypeScript recovers from invalid arithmetic with any or number.
            // Collect the probe's diagnostics to detect that recovery and emit
            // just one error with the full operand types at the original node.
            const saved = diagnostics;
            diagnostics = createDiagnosticCollection();
            try {
                const result = checkBinaryLikeExpressionWorker(left, operatorToken, right, a, b, checkMode, errorNode, baseOp);
                if (!diagnostics.getDiagnostics().length) return result;
            }
            finally {
                diagnostics = saved;
            }
            reportInvalidPair(a, b);
            return errorType;
        }
`,
    );

    await writeFile(checkerPath, checkerContent);

    console.log('  ✓ Patched checker.ts');
  } catch (error) {
    patchErrors.push('  ✗ Could not find pattern in checker.ts');
    patchErrors.push(error);
  }

  // Patch commandLineParser.ts - add tsover lib entry
  const cmdParserPath = resolve(typescriptTargetDir, 'src', 'compiler', 'commandLineParser.ts');
  let cmdParserContent = await readFile(cmdParserPath, 'utf-8');

  // Look for the esnext.sharedmemory entry and insert tsover after it
  const cmdParserPattern = /(\["esnext\.sharedmemory", "lib\.esnext\.sharedmemory\.d\.ts"\],)/;
  if (cmdParserPattern.test(cmdParserContent)) {
    cmdParserContent = SWM_CHANGE_NOTICE + cmdParserContent;
    cmdParserContent = cmdParserContent.replace(
      cmdParserPattern,
      `$1\n    ["tsover", "lib.tsover.d.ts"],`,
    );
    await writeFile(cmdParserPath, cmdParserContent);
    console.log('  ✓ Patched commandLineParser.ts');
  } else {
    patchErrors.push('  ✗ Could not find pattern in commandLineParser.ts');
  }

  // Patch libs.json - add tsover to end of libs array
  try {
    const libsJsonPath = resolve(typescriptTargetDir, 'src', 'lib', 'libs.json');
    const libsJsonContent = jsonc.parse(
      await readFile(libsJsonPath, 'utf-8'),
    ) as jsonc.CommentObject;

    (libsJsonContent!.libs as jsonc.CommentArray<string>)!.push('tsover');
    await writeFile(libsJsonPath, jsonc.stringify(libsJsonContent, undefined, 4));
    console.log('  ✓ Patched libs.json');
  } catch (error) {
    patchErrors.push('  ✗ Could not find libs array end in libs.json');
    patchErrors.push(error);
  }

  // Patch diagnosticMessages.json
  try {
    const diagnosticsJsonPath = resolve(
      typescriptTargetDir,
      'src',
      'compiler',
      'diagnosticMessages.json',
    );
    const diagnosticsJsonContent = jsonc.parse(
      await readFile(diagnosticsJsonPath, 'utf-8'),
    ) as jsonc.CommentObject;

    const diagnosticCodes = (Object.values(diagnosticsJsonContent) as jsonc.CommentObject[])
      .map((d) => d.code as number)
      .toSorted((a, b) => a - b);
    // Reserve the two former opt-in warning codes for existing tooling.
    const baseCode = diagnosticCodes[diagnosticCodes.length - 1] + 3;
    jsonc.assign(diagnosticsJsonContent, {
      'Operator overloads cannot declare their own type parameters.': {
        category: 'Error',
        code: baseCode,
      },
      'An operator overload must return either a value or Symbol.deferOperation, not a union of both.':
        {
          category: 'Error',
          code: baseCode + 1,
        },
      "Incompatible union members '{0}' and '{1}'.": {
        category: 'Message',
        code: baseCode + 2,
      },
    });
    await writeFile(diagnosticsJsonPath, jsonc.stringify(diagnosticsJsonContent, undefined, 4));
    console.log('  ✓ Patched diagnosticMessages.json');
  } catch (error) {
    patchErrors.push('  ✗ Could not patch diagnosticMessages.json');
    patchErrors.push(error);
  }

  // Patch program.ts - auto-load lib.tsover.d.ts so the fork is enabled by default.
  const programPath = resolve(typescriptTargetDir, 'src', 'compiler', 'program.ts');
  let programContent = await readFile(programPath, 'utf-8');

  try {
    programContent = SWM_CHANGE_NOTICE + programContent;

    let injected = `
            // tsover: always include lib.tsover.d.ts so the fork's TsoverEnabled
            // defaults to true. Disable program-wide via "types": ["tsover-runtime/disable"].`;
    // Some versions of program.ts require an additional parameter to `processRootFile`
    if (programContent.includes('/*ignoreNoDefaultLib*/')) {
      injected += `
            processRootFile(pathForLibFile("lib.tsover.d.ts"), /*isDefaultLib*/ true, /*ignoreNoDefaultLib*/ false, { kind: FileIncludeKind.LibFile });`;
    } else {
      injected += `
            processRootFile(pathForLibFile("lib.tsover.d.ts"), /*isDefaultLib*/ true, { kind: FileIncludeKind.LibFile });`;
    }

    // Inject after the default and `--lib` branches rejoin, so the tsover lib is also
    // loaded without an explicit `lib` option while staying inside the `noLib` guard.
    programContent = injectAfter(
      programContent,
      /if \(!options\.lib && defaultLibraryFileName\) \{[\s\S]*?forEach\(options\.lib, \(libFileName, index\) => \{[\s\S]*?\n\s*\}\);\s*\}/,
      injected,
    );

    await writeFile(programPath, programContent);
    console.log('  ✓ Patched program.ts');
  } catch (error) {
    patchErrors.push('  ✗ Could not find pattern in program.ts');
    patchErrors.push(error);
  }

  // Create tsover.d.ts. Only the enabled marker lives here; SymbolConstructor
  // augmentations and the TsoverEnabled type are owned by tsover-runtime.
  const tsoverDtsPath = resolve(typescriptTargetDir, 'src', 'lib', 'tsover.d.ts');
  const tsoverDtsContent = `${SWM_LICENSE}
declare var __tsover__enabled: true;
`;
  await writeFile(tsoverDtsPath, tsoverDtsContent);
  console.log('  ✓ Created tsover.d.ts');

  if (patchErrors.length > 0) {
    throw new AggregateError(patchErrors, 'Failed to patch TypeScript');
  }

  // Rebuild after patching
  console.log('Rebuilding TypeScript with patches...');
  await $`npm run build:compiler`;

  console.log(`✓ Successfully patched TypeScript ${tag}`);

  // Show diff
  console.log('\nChanges applied:');
  console.log('================');
  await $`git diff -w`.cwd(typescriptTargetDir);
} finally {
  // Restore original working directory
  process.chdir(originalCwd);
}
