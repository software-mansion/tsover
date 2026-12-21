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

package checker

import (
	"github.com/microsoft/TypeScript/tsc/internal/ast"
	"github.com/microsoft/TypeScript/tsc/internal/core"
	"github.com/microsoft/TypeScript/tsc/internal/diagnostics"
	"github.com/microsoft/TypeScript/tsc/internal/scanner"
)

// Check each union pair using TypeScript's own binary operator rules when
// overload resolution fails. Never re-check the original operand expressions.
func (c *Checker) checkBinaryLikeExpressionWorker(left, operatorToken, right *ast.Node, leftType, rightType *Type, checkMode CheckMode, errorNode *ast.Node) *Type {
	operator := operatorToken.Kind
	overloadedType := c.tsoverGetOverloadReturnType(left, operator, right, leftType, rightType, func(deeperLeftType *Type, deeperRightType *Type) *Type {
		return c.checkBinaryLikeExpressionWorker(left, operatorToken, right, deeperLeftType, deeperRightType, checkMode, errorNode)
	})
	if overloadedType != nil {
		if _, compound := tsoverCompoundOperators[operator]; compound {
			c.checkAssignmentOperator(left, operator, right, leftType, overloadedType)
		}
		return overloadedType
	}

	if knownSymbolName, ok := tsoverOverloadedOperators[tsoverBaseOperator(operator)]; ok &&
		(c.tsoverIsExplicitlyDisabled() || !c.tsoverIsInOverloadingScope(left)) &&
		!c.tsoverShouldSuppressDisabledWarning(operator, leftType, rightType) &&
		c.tsoverHasOverloadProperty(left, right, leftType, rightType, knownSymbolName) {
		if c.tsoverIsExplicitlyDisabled() {
			c.errorOrSuggestion(true, operatorToken, diagnostics.TsoverDisabled, scanner.TokenToString(operator))
		} else {
			c.errorOrSuggestion(true, operatorToken, diagnostics.TsoverOutsideScope, scanner.TokenToString(operator))
		}
	}

	return c.checkBuiltinBinaryExpression(left, operatorToken, right, leftType, rightType, checkMode, errorNode)
}

var tsoverOverloadedOperators = map[ast.Kind]string{
	ast.KindPlusToken:             "operatorPlus",
	ast.KindMinusToken:            "operatorMinus",
	ast.KindAsteriskToken:         "operatorStar",
	ast.KindSlashToken:            "operatorSlash",
	ast.KindAsteriskAsteriskToken: "operatorStarStar",
	ast.KindPercentToken:          "operatorPercent",
}

var tsoverCompoundOperators = map[ast.Kind]ast.Kind{
	ast.KindPlusEqualsToken:             ast.KindPlusToken,
	ast.KindMinusEqualsToken:            ast.KindMinusToken,
	ast.KindAsteriskEqualsToken:         ast.KindAsteriskToken,
	ast.KindSlashEqualsToken:            ast.KindSlashToken,
	ast.KindAsteriskAsteriskEqualsToken: ast.KindAsteriskAsteriskToken,
	ast.KindPercentEqualsToken:          ast.KindPercentToken,
}

func tsoverBaseOperator(operator ast.Kind) ast.Kind {
	if base, ok := tsoverCompoundOperators[operator]; ok {
		return base
	}
	return operator
}

func (c *Checker) tsoverFindBinarySignature(signatures []*Signature, lhs *Type, rhs *Type) *Type {
	for _, signature := range signatures {
		parameter1 := c.getTypeAtPosition(signature, 0)
		parameter2 := c.getTypeAtPosition(signature, 1)
		if c.isTypeAssignableTo(lhs, parameter1) && c.isTypeAssignableTo(rhs, parameter2) {
			return c.getReturnTypeOfSignature(signature)
		}
	}
	return nil
}

func (c *Checker) tsoverGetDeferOperationSymbolType() *Type {
	constructor := c.getGlobalESSymbolConstructorSymbolOrNil()
	if constructor == nil {
		return nil
	}
	return c.getTypeOfPropertyOfType(c.getTypeOfSymbol(constructor), "deferOperation")
}

func tsoverHasDirective(statements []*ast.Node) bool {
	for _, statement := range statements {
		if !ast.IsPrologueDirective(statement) {
			break
		}
		switch statement.Expression().Text() {
		case "use tsover", "use gpu":
			return true
		}
	}
	return false
}

func (c *Checker) tsoverIsInOverloadingScope(node *ast.Node) bool {
	links := c.nodeLinks.Get(node)
	if links.useTsoverScope.IsUnknown() {
		links.useTsoverScope = core.BoolToTristate(tsoverInScope(node))
	}
	return links.useTsoverScope.IsTrue()
}

func tsoverInScope(node *ast.Node) bool {
	for current := node; current != nil; current = current.Parent {
		if ast.IsSourceFile(current) {
			return tsoverHasDirective(current.AsSourceFile().Statements.Nodes)
		}
		if ast.IsFunctionLikeDeclaration(current) {
			body := current.Body()
			if body != nil && ast.IsBlock(body) && tsoverHasDirective(body.Statements()) {
				return true
			}
		}
	}
	return false
}

func (c *Checker) tsoverIsExplicitlyDisabled() bool {
	if !c.tsoverExplicitlyDisabled.IsUnknown() {
		return c.tsoverExplicitlyDisabled.IsTrue()
	}
	disabled := c.getGlobalSymbol("__tsover__disabled", ast.SymbolFlagsValue, nil) != nil
	c.tsoverExplicitlyDisabled = core.BoolToTristate(disabled)
	return disabled
}

func (c *Checker) tsoverGetOverloadOperandType(reference *ast.Node, t *Type) *Type {
	if t.flags&TypeFlagsTypeVariable != 0 {
		constraint := c.getBaseConstraintOfType(t)
		if constraint != nil {
			target := c.getReferenceCandidate(ast.SkipParentheses(reference))
			return c.getFlowTypeOfReferenceEx(target, constraint, constraint, nil, nil)
		}
	}
	return t
}

func (c *Checker) tsoverPrimitiveStrippedIntersectionTypes(t *Type) []*Type {
	if t.flags&TypeFlagsIntersection == 0 {
		return nil
	}
	stripped := make([]*Type, 0, len(t.Types()))
	for _, candidate := range t.Types() {
		if !c.tsoverIsPrimitiveLike(c.getBaseConstraintOrType(candidate)) {
			stripped = append(stripped, candidate)
		}
	}
	if len(stripped) == 0 || len(stripped) == len(t.Types()) {
		return nil
	}
	return stripped
}

func (c *Checker) tsoverCollectOverloadCandidateTypes(t *Type, expandTypeVariables bool) []*Type {
	if t.flags&TypeFlagsUnion != 0 {
		var result []*Type
		for _, member := range t.Types() {
			result = append(result, c.tsoverCollectOverloadCandidateTypes(member, expandTypeVariables)...)
		}
		return result
	}

	if stripped := c.tsoverPrimitiveStrippedIntersectionTypes(t); stripped != nil {
		var result []*Type
		for _, member := range stripped {
			result = append(result, c.tsoverCollectOverloadCandidateTypes(member, false)...)
		}
		return result
	}

	if t.flags&TypeFlagsIntersection != 0 {
		var result []*Type
		for _, member := range t.Types() {
			result = append(result, c.tsoverCollectOverloadCandidateTypes(member, expandTypeVariables)...)
		}
		return result
	}

	if expandTypeVariables && t.flags&TypeFlagsTypeVariable != 0 {
		constraint := c.getBaseConstraintOfType(t)
		if constraint != nil && constraint != t {
			return c.tsoverCollectOverloadCandidateTypes(constraint, expandTypeVariables)
		}
	}

	baseType := t
	if expandTypeVariables {
		baseType = c.getBaseConstraintOrType(t)
	}
	if baseType != t {
		return c.tsoverCollectOverloadCandidateTypes(baseType, expandTypeVariables)
	}
	return []*Type{t}
}

func (c *Checker) tsoverHasOverloadProperty(left *ast.Node, right *ast.Node, leftType *Type, rightType *Type, knownSymbolName string) bool {
	leftType = c.tsoverGetOverloadOperandType(left, leftType)
	rightType = c.tsoverGetOverloadOperandType(right, rightType)
	typesToCheck := append(
		c.tsoverCollectOverloadCandidateTypes(leftType, true),
		c.tsoverCollectOverloadCandidateTypes(rightType, true)...,
	)
	propertyName := c.getPropertyNameForKnownSymbolName(knownSymbolName)
	for _, candidate := range typesToCheck {
		if c.getTypeOfPropertyOfType(candidate, propertyName) != nil {
			return true
		}
	}
	return false
}

func (c *Checker) tsoverIsPrimitiveLike(t *Type) bool {
	return c.isTypeAssignableToKindEx(t, TypeFlagsStringLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsNumberLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsBigIntLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsBooleanLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsESSymbolLike, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsNull, true) ||
		c.isTypeAssignableToKindEx(t, TypeFlagsUndefined, true)
}

func (c *Checker) tsoverIsPrimitiveIntersection(t *Type) bool {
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

func (c *Checker) tsoverBuiltinSupportsPrimitiveOperator(operator ast.Kind, leftType *Type, rightType *Type) bool {
	switch tsoverBaseOperator(operator) {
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

func (c *Checker) tsoverShouldSuppressDisabledWarning(operator ast.Kind, leftType *Type, rightType *Type) bool {
	return (c.tsoverIsPrimitiveLike(leftType) || c.tsoverIsPrimitiveIntersection(leftType)) &&
		(c.tsoverIsPrimitiveLike(rightType) || c.tsoverIsPrimitiveIntersection(rightType)) &&
		c.tsoverBuiltinSupportsPrimitiveOperator(operator, leftType, rightType)
}

func (c *Checker) tsoverGetOverloadReturnType(
	left *ast.Node,
	operator ast.Kind,
	right *ast.Node,
	originalLeftType *Type,
	originalRightType *Type,
	checkDeeper func(*Type, *Type) *Type,
) *Type {
	knownSymbolName, ok := tsoverOverloadedOperators[tsoverBaseOperator(operator)]
	if !ok || c.tsoverIsExplicitlyDisabled() || !c.tsoverIsInOverloadingScope(left) {
		return nil
	}

	leftType := c.tsoverGetOverloadOperandType(left, originalLeftType)
	rightType := c.tsoverGetOverloadOperandType(right, originalRightType)
	// Distributing a builtin operation over a union changes TypeScript's
	// narrowing, diagnostics and result type. Only split actual overloads.
	propertyName := c.getPropertyNameForKnownSymbolName(knownSymbolName)
	if (leftType.flags|rightType.flags)&TypeFlagsUnion != 0 &&
		!c.tsoverUnionHasProperty(leftType, propertyName) && !c.tsoverUnionHasProperty(rightType, propertyName) {
		return nil
	}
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

	deferOperationType := c.tsoverGetDeferOperationSymbolType()
	resultMembers := make([]*Type, 0, len(combinations))
	for _, combination := range combinations {
		leftType, rightType := combination[0], combination[1]
		leftOverload := c.getTypeOfPropertyOfType(leftType, propertyName)
		rightOverload := c.getTypeOfPropertyOfType(rightType, propertyName)

		var leftSignatures []*Signature
		if leftOverload != nil {
			leftSignatures = c.getSignaturesOfType(leftOverload, SignatureKindCall)
		}
		resultType := c.tsoverFindBinarySignature(leftSignatures, leftType, rightType)
		if len(leftSignatures) == 0 || resultType != nil && deferOperationType != nil && c.isTypeIdenticalTo(resultType, deferOperationType) {
			var rightSignatures []*Signature
			if rightOverload != nil {
				rightSignatures = c.getSignaturesOfType(rightOverload, SignatureKindCall)
			}
			resultType = c.tsoverFindBinarySignature(rightSignatures, leftType, rightType)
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

func (c *Checker) tsoverUnionHasProperty(t *Type, name string) bool {
	if t.flags&TypeFlagsUnion == 0 {
		return c.getTypeOfPropertyOfType(t, name) != nil
	}
	for _, member := range t.Types() {
		if c.getTypeOfPropertyOfType(member, name) != nil {
			return true
		}
	}
	return false
}
