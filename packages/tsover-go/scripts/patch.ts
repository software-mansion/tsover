import { $ } from 'bun';
import { existsSync } from 'node:fs';
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';

const args = process.argv.slice(2);
const tag = args.find((arg) => !arg.startsWith('--'));
const patchOnly = args.includes('--patch-only');

if (!tag) {
  console.error('Usage: bun scripts/patch.ts <typescript-go-tag> [--patch-only]');
  process.exit(1);
}

const versionMatch = tag.match(/(?:typescript\/v|v)?(\d+\.\d+\.\d+(?:-[\w.-]+)?)/);
if (!versionMatch || Number(versionMatch[1].split('.')[0]) < 7) {
  throw new Error(`Expected a TypeScript 7+ tag, received: ${tag}`);
}

const version = versionMatch[1];
const packageRoot = resolve(import.meta.dir, '..');
const sourceOverride = process.env.TSOVER_GO_SOURCE_DIR;
const typescriptTargetDir = sourceOverride
  ? resolve(sourceOverride)
  : resolve(packageRoot, 'typescript-go');
const versionFilePath = resolve(typescriptTargetDir, '.tsover-version');

const SWM_LICENSE = `/*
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

const SWM_CHANGE_NOTICE =
  '/*! Modified by Software Mansion S.A. in 2026 to implement operator overloading. */\n';

const PACKAGE_README = `# tsover

A native TypeScript 7 compiler with type-safe operator overloading.

See [tsover.swmansion.com](https://tsover.swmansion.com) for setup and usage.

This package contains the JavaScript launcher and compiler API. The matching
\`@tsover/tsover-<platform>-<arch>\` package contains the native executable and
is installed automatically through optional dependencies.

The TypeScript Go port is maintained by Microsoft and licensed under Apache-2.0.
The tsover modifications are Copyright 2026 Software Mansion S.A.
`;

function replaceOnce(source: string, search: string, replacement: string, file: string): string {
  const first = source.indexOf(search);
  if (first === -1) {
    throw new Error(
      `Could not find patch anchor in ${file}: ${JSON.stringify(search.slice(0, 100))}`,
    );
  }
  if (source.indexOf(search, first + search.length) !== -1) {
    throw new Error(
      `Patch anchor is ambiguous in ${file}: ${JSON.stringify(search.slice(0, 100))}`,
    );
  }
  return source.slice(0, first) + replacement + source.slice(first + search.length);
}

async function patchFile(
  relativePath: string,
  transform: (source: string) => string,
  addNotice = true,
): Promise<void> {
  const path = resolve(typescriptTargetDir, relativePath);
  let source = await readFile(path, 'utf8');
  source = transform(source);
  if (addNotice) source = SWM_CHANGE_NOTICE + source;
  await writeFile(path, source);
  console.log(`  ✓ ${relativePath}`);
}

async function prepareSource(): Promise<void> {
  if (sourceOverride) {
    console.log(`Using TypeScript Go source from ${typescriptTargetDir}`);
    return;
  }

  let reuse = false;
  if (existsSync(versionFilePath)) {
    reuse = (await readFile(versionFilePath, 'utf8')).trim() === tag;
  }

  if (reuse) {
    console.log(`Resetting existing microsoft/typescript-go@${tag} checkout...`);
    await $`git checkout -- .`.cwd(typescriptTargetDir);
    await $`git clean -fd`.cwd(typescriptTargetDir);
  } else {
    if (existsSync(typescriptTargetDir)) {
      await rm(typescriptTargetDir, { recursive: true, force: true });
    }
    await mkdir(typescriptTargetDir, { recursive: true });
    console.log(`Cloning microsoft/typescript-go@${tag}...`);
    await $`git clone --depth 1 --branch ${tag} --single-branch https://github.com/microsoft/typescript-go.git ${typescriptTargetDir}`;
  }

  await writeFile(versionFilePath, `${tag}\n`);
}

const TSO_CHECKER_SUPPORT = String.raw`
var __tsover__overloadedOperators = map[ast.Kind]string{
	ast.KindPlusToken:               "operatorPlus",
	ast.KindMinusToken:              "operatorMinus",
	ast.KindAsteriskToken:           "operatorStar",
	ast.KindSlashToken:              "operatorSlash",
	ast.KindAsteriskAsteriskToken:   "operatorStarStar",
	ast.KindPercentToken:            "operatorPercent",
}

var __tsover__compoundOperators = map[ast.Kind]ast.Kind{
	ast.KindPlusEqualsToken:               ast.KindPlusToken,
	ast.KindMinusEqualsToken:              ast.KindMinusToken,
	ast.KindAsteriskEqualsToken:           ast.KindAsteriskToken,
	ast.KindSlashEqualsToken:              ast.KindSlashToken,
	ast.KindAsteriskAsteriskEqualsToken:   ast.KindAsteriskAsteriskToken,
	ast.KindPercentEqualsToken:            ast.KindPercentToken,
}

func __tsover__baseOperator(operator ast.Kind) ast.Kind {
	if base, ok := __tsover__compoundOperators[operator]; ok {
		return base
	}
	return operator
}

func (c *Checker) __tsover__findBinarySignature(signatures []*Signature, lhs *Type, rhs *Type) *Type {
	for _, signature := range signatures {
		parameter1 := c.getTypeAtPosition(signature, 0)
		parameter2 := c.getTypeAtPosition(signature, 1)
		if c.isTypeAssignableTo(lhs, parameter1) && c.isTypeAssignableTo(rhs, parameter2) {
			return c.getReturnTypeOfSignature(signature)
		}
	}
	return nil
}

func (c *Checker) __tsover__getDeferOperationSymbolType() *Type {
	constructor := c.getGlobalESSymbolConstructorSymbolOrNil()
	if constructor == nil {
		return nil
	}
	return c.getTypeOfPropertyOfType(c.getTypeOfSymbol(constructor), "deferOperation")
}

func __tsover__findDirective(statements []*ast.Node, directive string) *ast.Node {
	for _, statement := range statements {
		if !ast.IsPrologueDirective(statement) {
			break
		}
		if statement.Expression().Text() == directive {
			return statement
		}
	}
	return nil
}

func (c *Checker) __tsover__computeIsInDirectiveScope(node *ast.Node, directive string) bool {
	sourceFile := ast.GetSourceFileOfNode(node)
	if sourceFile != nil && __tsover__findDirective(sourceFile.Statements.Nodes, directive) != nil {
		return true
	}

	for current := node; current != nil; current = current.Parent {
		if ast.IsFunctionLikeDeclaration(current) {
			body := current.Body()
			if body != nil && ast.IsBlock(body) && __tsover__findDirective(body.Statements(), directive) != nil {
				return true
			}
		}
	}
	return false
}

func (c *Checker) __tsover__isInUseTsoverScope(node *ast.Node) bool {
	links := c.nodeLinks.Get(node)
	if !links.useTsoverScope.IsUnknown() {
		return links.useTsoverScope.IsTrue()
	}
	result := c.__tsover__computeIsInDirectiveScope(node, "use tsover")
	links.useTsoverScope = core.BoolToTristate(result)
	return result
}

func (c *Checker) __tsover__isInUseGpuScope(node *ast.Node) bool {
	links := c.nodeLinks.Get(node)
	if !links.useGpuScope.IsUnknown() {
		return links.useGpuScope.IsTrue()
	}
	result := c.__tsover__computeIsInDirectiveScope(node, "use gpu")
	links.useGpuScope = core.BoolToTristate(result)
	return result
}

func (c *Checker) __tsover__isInOverloadingScope(node *ast.Node) bool {
	return c.__tsover__isInUseTsoverScope(node) || c.__tsover__isInUseGpuScope(node)
}

func (c *Checker) __tsover__isExplicitlyDisabled() bool {
	if !c.tsoverExplicitlyDisabled.IsUnknown() {
		return c.tsoverExplicitlyDisabled.IsTrue()
	}
	disabled := c.globalThisSymbol.Exports["__tsover__disabled"] != nil
	c.tsoverExplicitlyDisabled = core.BoolToTristate(disabled)
	return disabled
}

func (c *Checker) __tsover__getOverloadOperandType(reference *ast.Node, t *Type) *Type {
	if t.flags&TypeFlagsTypeVariable != 0 {
		constraint := c.getBaseConstraintOfType(t)
		if constraint != nil {
			target := c.getReferenceCandidate(ast.SkipParentheses(reference))
			return c.getFlowTypeOfReferenceEx(target, constraint, constraint, nil, nil)
		}
	}
	return t
}

func (c *Checker) __tsover__primitiveStrippedIntersectionTypes(t *Type) []*Type {
	if t.flags&TypeFlagsIntersection == 0 {
		return nil
	}
	stripped := make([]*Type, 0, len(t.Types()))
	for _, candidate := range t.Types() {
		if !c.__tsover__isPrimitiveLike(c.getBaseConstraintOrType(candidate)) {
			stripped = append(stripped, candidate)
		}
	}
	if len(stripped) == 0 || len(stripped) == len(t.Types()) {
		return nil
	}
	return stripped
}

func (c *Checker) __tsover__collectOverloadCandidateTypes(t *Type, expandTypeVariables bool) []*Type {
	if t.flags&TypeFlagsUnion != 0 {
		var result []*Type
		for _, member := range t.Types() {
			result = append(result, c.__tsover__collectOverloadCandidateTypes(member, expandTypeVariables)...)
		}
		return result
	}

	if stripped := c.__tsover__primitiveStrippedIntersectionTypes(t); stripped != nil {
		var result []*Type
		for _, member := range stripped {
			result = append(result, c.__tsover__collectOverloadCandidateTypes(member, false)...)
		}
		return result
	}

	if t.flags&TypeFlagsIntersection != 0 {
		var result []*Type
		for _, member := range t.Types() {
			result = append(result, c.__tsover__collectOverloadCandidateTypes(member, expandTypeVariables)...)
		}
		return result
	}

	if expandTypeVariables && t.flags&TypeFlagsTypeVariable != 0 {
		constraint := c.getBaseConstraintOfType(t)
		if constraint != nil && constraint != t {
			return c.__tsover__collectOverloadCandidateTypes(constraint, expandTypeVariables)
		}
	}

	baseType := t
	if expandTypeVariables {
		baseType = c.getBaseConstraintOrType(t)
	}
	if baseType != t {
		return c.__tsover__collectOverloadCandidateTypes(baseType, expandTypeVariables)
	}
	return []*Type{t}
}

func (c *Checker) __tsover__hasOverloadProperty(left *ast.Node, right *ast.Node, leftType *Type, rightType *Type, knownSymbolName string) bool {
	leftType = c.__tsover__getOverloadOperandType(left, leftType)
	rightType = c.__tsover__getOverloadOperandType(right, rightType)
	typesToCheck := append(
		c.__tsover__collectOverloadCandidateTypes(leftType, true),
		c.__tsover__collectOverloadCandidateTypes(rightType, true)...,
	)
	propertyName := c.getPropertyNameForKnownSymbolName(knownSymbolName)
	for _, candidate := range typesToCheck {
		if c.getTypeOfPropertyOfType(candidate, propertyName) != nil {
			return true
		}
	}
	return false
}

func (c *Checker) __tsover__isPrimitiveLike(t *Type) bool {
	return c.isTypeAssignableToKindEx(t, TypeFlagsStringLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsNumberLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsBigIntLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsBooleanLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsESSymbolLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsNull, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsUndefined, true)
}

func (c *Checker) __tsover__isPrimitiveIntersection(t *Type) bool {
	if t.flags&TypeFlagsIntersection == 0 {
		return false
	}
	for _, member := range t.Types() {
		if c.getBaseConstraintOrType(member).flags&TypeFlagsPrimitive != 0 {
			return true
		}
	}
	return false
}

func (c *Checker) __tsover__builtinSupportsPrimitiveOperator(operator ast.Kind, leftType *Type, rightType *Type) bool {
	switch __tsover__baseOperator(operator) {
	case ast.KindPlusToken:
		return c.isTypeAssignableToKindEx(leftType, TypeFlagsNumberLike, true) && c.isTypeAssignableToKindEx(rightType, TypeFlagsNumberLike, true) ||
			c.isTypeAssignableToKindEx(leftType, TypeFlagsBigIntLike, true) && c.isTypeAssignableToKindEx(rightType, TypeFlagsBigIntLike, true) ||
			c.isTypeAssignableToKindEx(leftType, TypeFlagsStringLike, true) ||
			c.isTypeAssignableToKindEx(rightType, TypeFlagsStringLike, true) ||
			IsTypeAny(leftType) || IsTypeAny(rightType)
	case ast.KindMinusToken, ast.KindAsteriskToken, ast.KindSlashToken, ast.KindAsteriskAsteriskToken, ast.KindPercentToken:
		return c.isTypeAssignableToKindEx(leftType, TypeFlagsNumberLike, true) && c.isTypeAssignableToKindEx(rightType, TypeFlagsNumberLike, true) ||
			c.isTypeAssignableToKindEx(leftType, TypeFlagsBigIntLike, true) && c.isTypeAssignableToKindEx(rightType, TypeFlagsBigIntLike, true) ||
			IsTypeAny(leftType) || IsTypeAny(rightType)
	}
	return false
}

func (c *Checker) __tsover__shouldSuppressDisabledWarning(operator ast.Kind, leftType *Type, rightType *Type) bool {
	return (c.__tsover__isPrimitiveLike(leftType) || c.__tsover__isPrimitiveIntersection(leftType)) &&
		(c.__tsover__isPrimitiveLike(rightType) || c.__tsover__isPrimitiveIntersection(rightType)) &&
		c.__tsover__builtinSupportsPrimitiveOperator(operator, leftType, rightType)
}

func (c *Checker) __tsover__getOverloadReturnType(
	left *ast.Node,
	operator ast.Kind,
	right *ast.Node,
	originalLeftType *Type,
	originalRightType *Type,
	checkDeeper func(*Type, *Type) *Type,
) *Type {
	knownSymbolName, ok := __tsover__overloadedOperators[__tsover__baseOperator(operator)]
	if !ok || c.__tsover__isExplicitlyDisabled() || !c.__tsover__isInOverloadingScope(left) {
		return nil
	}

	leftType := c.__tsover__getOverloadOperandType(left, originalLeftType)
	rightType := c.__tsover__getOverloadOperandType(right, originalRightType)
	var combinations [][2]*Type
	if originalLeftType == originalRightType && originalLeftType != leftType {
		if leftType.flags&TypeFlagsUnion != 0 {
			for _, member := range leftType.Types() {
				combinations = append(combinations, [2]*Type{member, member})
			}
		} else {
			combinations = append(combinations, [2]*Type{leftType, leftType})
		}
	} else if leftType.flags&TypeFlagsUnion != 0 && rightType.flags&TypeFlagsUnion != 0 {
		for _, leftMember := range leftType.Types() {
			for _, rightMember := range rightType.Types() {
				combinations = append(combinations, [2]*Type{leftMember, rightMember})
			}
		}
	} else if leftType.flags&TypeFlagsUnion != 0 {
		for _, member := range leftType.Types() {
			combinations = append(combinations, [2]*Type{member, rightType})
		}
	} else if rightType.flags&TypeFlagsUnion != 0 {
		for _, member := range rightType.Types() {
			combinations = append(combinations, [2]*Type{leftType, member})
		}
	} else {
		combinations = append(combinations, [2]*Type{leftType, rightType})
	}

	deferOperationType := c.__tsover__getDeferOperationSymbolType()
	propertyName := c.getPropertyNameForKnownSymbolName(knownSymbolName)
	resultMembers := make([]*Type, 0, len(combinations))
	for _, combination := range combinations {
		leftType, rightType := combination[0], combination[1]
		leftOverload := c.getTypeOfPropertyOfType(leftType, propertyName)
		rightOverload := c.getTypeOfPropertyOfType(rightType, propertyName)

		var leftSignatures []*Signature
		if leftOverload != nil {
			leftSignatures = c.getSignaturesOfType(leftOverload, SignatureKindCall)
		}
		resultType := c.__tsover__findBinarySignature(leftSignatures, leftType, rightType)
		if len(leftSignatures) == 0 || resultType != nil && deferOperationType != nil && c.isTypeIdenticalTo(resultType, deferOperationType) {
			var rightSignatures []*Signature
			if rightOverload != nil {
				rightSignatures = c.getSignaturesOfType(rightOverload, SignatureKindCall)
			}
			resultType = c.__tsover__findBinarySignature(rightSignatures, leftType, rightType)
		}
		if resultType != nil && deferOperationType != nil && c.isTypeIdenticalTo(resultType, deferOperationType) {
			resultType = nil
		}
		if resultType == nil && len(combinations) > 1 {
			resultType = checkDeeper(leftType, rightType)
		}
		if resultType == nil {
			return nil
		}
		resultMembers = append(resultMembers, resultType)
	}
	if len(resultMembers) == 0 {
		return nil
	}
	return c.getUnionType(resultMembers)
}

`;

async function applyPatches(): Promise<void> {
  console.log(`Applying tsover Go patches to ${tag}...`);

  await patchFile('internal/checker/types.go', (source) =>
    replaceOnce(
      source,
      'type NodeLinks struct {\n\tflags',
      'type NodeLinks struct {\n\tuseTsoverScope                       core.Tristate // Whether the node is within a "use tsover" directive scope.\n\tuseGpuScope                          core.Tristate // Whether the node is within a "use gpu" directive scope.\n\tflags',
      'internal/checker/types.go',
    ),
  );

  await patchFile('internal/checker/checker.go', (source) => {
    source = replaceOnce(
      source,
      '\tglobalThisSymbol                            *ast.Symbol\n',
      '\tglobalThisSymbol                            *ast.Symbol\n\ttsoverExplicitlyDisabled                  core.Tristate\n',
      'internal/checker/checker.go',
    );
    source = replaceOnce(
      source,
      'func (c *Checker) checkBinaryExpression(node *ast.Node, checkMode CheckMode) *Type {',
      TSO_CHECKER_SUPPORT +
        'func (c *Checker) checkBinaryExpression(node *ast.Node, checkMode CheckMode) *Type {',
      'internal/checker/checker.go',
    );
    source = replaceOnce(
      source,
      '\tleftType := c.checkExpressionEx(left, checkMode)\n\trightType := c.checkExpressionEx(right, checkMode)\n\tif ast.IsLogicalOrCoalescingBinaryOperator(operator) {',
      `\tleftType := c.checkExpressionEx(left, checkMode)
\trightType := c.checkExpressionEx(right, checkMode)
\treturn c.checkBinaryLikeExpressionWorker(left, operatorToken, right, leftType, rightType, checkMode, errorNode)
}

func (c *Checker) checkBinaryLikeExpressionWorker(left *ast.Node, operatorToken *ast.Node, right *ast.Node, leftType *Type, rightType *Type, checkMode CheckMode, errorNode *ast.Node) *Type {
\toperator := operatorToken.Kind
\toverloadedType := c.__tsover__getOverloadReturnType(left, operator, right, leftType, rightType, func(deeperLeftType *Type, deeperRightType *Type) *Type {
\t\treturn c.checkBinaryLikeExpressionWorker(left, operatorToken, right, deeperLeftType, deeperRightType, checkMode, errorNode)
\t})
\tif overloadedType != nil {
\t\tif _, compound := __tsover__compoundOperators[operator]; compound {
\t\t\tc.checkAssignmentOperator(left, operator, right, leftType, overloadedType)
\t\t}
\t\treturn overloadedType
\t}

\tif knownSymbolName, ok := __tsover__overloadedOperators[__tsover__baseOperator(operator)]; ok &&
\t\t!c.__tsover__shouldSuppressDisabledWarning(operator, leftType, rightType) &&
\t\tc.__tsover__hasOverloadProperty(left, right, leftType, rightType, knownSymbolName) {
\t\tif c.__tsover__isExplicitlyDisabled() {
\t\t\tc.errorOrSuggestion(true, operatorToken, diagnostics.Operator_overloading_for_0_is_disabled_because_tsover_runtime_Slashdisable_has_been_imported_in_the_program, scanner.TokenToString(operator))
\t\t} else if !c.__tsover__isInOverloadingScope(left) {
\t\t\tc.errorOrSuggestion(true, operatorToken, diagnostics.Operator_overloading_for_0_is_disabled_outside_of_a_use_tsover_or_use_gpu_scope, scanner.TokenToString(operator))
\t\t}
\t}

\tif ast.IsLogicalOrCoalescingBinaryOperator(operator) {`,
      'internal/checker/checker.go',
    );
    return source;
  });

  await patchFile('internal/diagnostics/diagnostics_generated.go', (source) => {
    const anchor =
      "var X_0_is_not_a_valid_meta_property_for_keyword_import_Did_you_mean_meta_or_defer = &Message{code: 18061, category: CategoryError, key: \"_0_is_not_a_valid_meta_property_for_keyword_import_Did_you_mean_meta_or_defer_18061\", text: \"'{0}' is not a valid meta-property for keyword 'import'. Did you mean 'meta' or 'defer'?\"}\n";
    return replaceOnce(
      source,
      anchor,
      `${anchor}\nvar Operator_overloading_for_0_is_disabled_outside_of_a_use_tsover_or_use_gpu_scope = &Message{code: 19000, category: CategoryWarning, key: "Operator_overloading_for_0_is_disabled_outside_of_a_use_tsover_or_use_gpu_scope_19000", text: "Operator overloading for '{0}' is disabled outside of a 'use tsover' or 'use gpu' scope."}\n\nvar Operator_overloading_for_0_is_disabled_because_tsover_runtime_Slashdisable_has_been_imported_in_the_program = &Message{code: 19001, category: CategoryWarning, key: "Operator_overloading_for_0_is_disabled_because_tsover_runtime_Slashdisable_has_been_imported_in_the_program_19001", text: "Operator overloading for '{0}' is disabled because \\"tsover-runtime/disable\\" has been imported in the program."}\n`,
      'internal/diagnostics/diagnostics_generated.go',
    );
  });

  await patchFile('internal/tsoptions/enummaps.go', (source) =>
    replaceOnce(
      source,
      '\t{Key: "esnext.sharedmemory", Value: "lib.esnext.sharedmemory.d.ts"},\n',
      '\t{Key: "esnext.sharedmemory", Value: "lib.esnext.sharedmemory.d.ts"},\n\t{Key: "tsover", Value: "lib.tsover.d.ts"},\n',
      'internal/tsoptions/enummaps.go',
    ),
  );

  await patchFile('internal/compiler/fileloader.go', (source) =>
    replaceOnce(
      source,
      '\t\t}\n\t}\n\n\tif len(rootFiles) > 0 {\n\t\tloader.addAutomaticTypeDirectiveTasks()',
      '\t\t}\n\n\t\t// tsover is enabled by default and can be disabled program-wide by loading tsover-runtime/disable.\n\t\ttsoverLibFile := loader.pathForLibFile("lib.tsover.d.ts")\n\t\tloader.addRootTask(tsoverLibFile.path, tsoverLibFile, &FileIncludeReason{kind: fileIncludeKindLibFile})\n\t}\n\n\tif len(rootFiles) > 0 {\n\t\tloader.addAutomaticTypeDirectiveTasks()',
      'internal/compiler/fileloader.go',
    ),
  );

  await patchFile(
    'internal/compiler/program_test.go',
    (source) =>
      replaceOnce(
        source,
        '\t"lib.esnext.sharedmemory.d.ts",\n',
        '\t"lib.esnext.sharedmemory.d.ts",\n\t"lib.tsover.d.ts",\n',
        'internal/compiler/program_test.go',
      ),
    false,
  );

  const tsoverLibPath = resolve(typescriptTargetDir, 'internal/bundled/libs/lib.tsover.d.ts');
  await writeFile(tsoverLibPath, `${SWM_LICENSE}\ndeclare var __tsover__enabled: true;\n`);
  console.log('  ✓ internal/bundled/libs/lib.tsover.d.ts');

  await writeFile(
    resolve(typescriptTargetDir, '_packages/native-preview/typescript-package-readme.md'),
    PACKAGE_README,
  );
  console.log('  ✓ _packages/native-preview/typescript-package-readme.md');

  const noticePath = resolve(typescriptTargetDir, 'NOTICE.txt');
  const notice = await readFile(noticePath, 'utf8');
  await writeFile(
    noticePath,
    `${notice.trimEnd()}\n\n------------------- tsover --------------------\n` +
      'tsover modifications Copyright 2026 Software Mansion S.A.\n',
  );
  console.log('  ✓ NOTICE.txt');

  await patchFile(
    'internal/bundled/libs_generated.go',
    (source) =>
      replaceOnce(
        source,
        '\t"lib.scripthost.d.ts",\n',
        '\t"lib.scripthost.d.ts",\n\t"lib.tsover.d.ts",\n',
        'internal/bundled/libs_generated.go',
      ),
    false,
  );

  await patchFile(
    'internal/bundled/embed_generated.go',
    (source) => {
      source = replaceOnce(
        source,
        '\t//go:embed libs/lib.scripthost.d.ts\n\tlibs_lib_scripthost_d_ts string\n',
        '\t//go:embed libs/lib.scripthost.d.ts\n\tlibs_lib_scripthost_d_ts string\n\t//go:embed libs/lib.tsover.d.ts\n\tlibs_lib_tsover_d_ts string\n',
        'internal/bundled/embed_generated.go',
      );
      source = replaceOnce(
        source,
        '\t"libs/lib.scripthost.d.ts":              libs_lib_scripthost_d_ts,\n',
        '\t"libs/lib.scripthost.d.ts":              libs_lib_scripthost_d_ts,\n\t"libs/lib.tsover.d.ts":                  libs_lib_tsover_d_ts,\n',
        'internal/bundled/embed_generated.go',
      );
      source = replaceOnce(
        source,
        '\t&fileInfo{name: "lib.scripthost.d.ts", size: int64(len(libs_lib_scripthost_d_ts))},\n',
        '\t&fileInfo{name: "lib.scripthost.d.ts", size: int64(len(libs_lib_scripthost_d_ts))},\n\t&fileInfo{name: "lib.tsover.d.ts", size: int64(len(libs_lib_tsover_d_ts))},\n',
        'internal/bundled/embed_generated.go',
      );
      return source;
    },
    false,
  );

  // Rebrand the upstream native package builder. Its output is the publishable
  // tsover package plus the platform package containing the patched executable.
  await patchFile(
    '_packages/native-preview/lib/getExePath.js',
    (source) => {
      source = replaceOnce(
        source,
        'const expectedBinName = baseName === "typescript" ? "tsc" : "tsgo";',
        'const expectedBinName = baseName === "typescript" || baseName === "tsover" ? "tsc" : "tsgo";',
        '_packages/native-preview/lib/getExePath.js',
      );
      return replaceOnce(
        source,
        'const platformPackageName = "@typescript/" + expectedPackage;',
        'const platformPackageName = "@tsover/" + expectedPackage;',
        '_packages/native-preview/lib/getExePath.js',
      );
    },
    false,
  );

  await patchFile(
    'Herebyfile.mjs',
    (source) => {
      source = replaceOnce(
        source,
        'inputPackageJson.version = getVersion();',
        'inputPackageJson.version = getVersion();\n    inputPackageJson.author = "Software Mansion S.A.";',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'const packageBaseName = publishAsTypescript ? "typescript" : "native-preview";',
        'const packageBaseName = "tsover";',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'inputPackageJson.description = "TypeScript is a language for application scale JavaScript development";',
        'inputPackageJson.description = "A native TypeScript compiler with type-safe operator overloading";',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'inputPackageJson.homepage = "https://www.typescriptlang.org/";',
        'inputPackageJson.homepage = "https://tsover.swmansion.com";',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        '            "javascript",\r\n        ];',
        '            "javascript",\r\n            "operator-overloading",\r\n        ];',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'url: "https://github.com/microsoft/TypeScript/issues",',
        'url: "https://github.com/software-mansion/tsover/issues",',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'url: "https://github.com/microsoft/TypeScript.git",',
        'url: "git+https://github.com/software-mansion/tsover.git",\n            directory: "packages/tsover-go",',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'const npmPackageName = `@typescript/${npmDirName}`;',
        'const npmPackageName = `@tsover/${npmDirName}`;',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'npmPackageName: publishAsTypescript ? "typescript" : "@typescript/native-preview",',
        'npmPackageName: "tsover",',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'npmDir: path.join(builtNpm, publishAsTypescript ? "typescript" : "native-preview"),',
        'npmDir: path.join(builtNpm, "tsover"),',
        'Herebyfile.mjs',
      );
      source = replaceOnce(
        source,
        'npmTarball: path.join(builtNpm, publishAsTypescript ? "typescript.tgz" : "native-preview.tgz"),',
        'npmTarball: path.join(builtNpm, "tsover.tgz"),',
        'Herebyfile.mjs',
      );
      return source;
    },
    false,
  );

  console.log(`✓ Patched TypeScript Go ${version}`);
}

async function buildPackages(): Promise<void> {
  console.log('Installing TypeScript Go build dependencies...');
  await $`npm install`.cwd(typescriptTargetDir);
  console.log('Formatting patched Go files...');
  await $`go fmt ./internal/checker ./internal/compiler ./internal/tsoptions ./internal/diagnostics ./internal/bundled`.cwd(
    typescriptTargetDir,
  );
  console.log('Building native tsover npm packages...');
  await $`npx hereby native-preview:build-packages`.cwd(typescriptTargetDir);
  console.log(`✓ Packages are in ${resolve(typescriptTargetDir, 'built/npm')}`);
}

await prepareSource();
await applyPatches();

if (!patchOnly) {
  await buildPackages();
}
