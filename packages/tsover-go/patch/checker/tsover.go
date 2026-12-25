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

// The runtime checks typeof globalThis for this literal property. Install it
// like the built-in undefined symbol, without changing program inputs or
// incremental builds. An explicit --lib tsover already declares the marker.
func (c *Checker) tsoverAddMarker() {
	const name = "__tsover__enabled"
	if c.compilerOptions.NoLib.IsTrue() || c.getGlobalSymbol(name, ast.SymbolFlagsValue, nil) != nil {
		return
	}
	marker := c.newSymbol(ast.SymbolFlagsProperty, name)
	c.valueSymbolLinks.Get(marker).resolvedType = c.regularTrueType
	c.mergeGlobalSymbol(marker)
}

func (c *Checker) tsoverIsExplicitlyDisabled() bool {
	if !c.tsoverExplicitlyDisabled.IsUnknown() {
		return c.tsoverExplicitlyDisabled.IsTrue()
	}
	disabled := c.getGlobalSymbol("__tsover__disabled", ast.SymbolFlagsValue, nil) != nil
	c.tsoverExplicitlyDisabled = core.BoolToTristate(disabled)
	return disabled
}

// Expose the union behind a generic operand, narrowed by control flow.
func (c *Checker) tsoverGetOverloadOperandType(reference *ast.Node, t *Type, hasMethod func(*Type) bool) *Type {
	constraint := t
	if t.flags&TypeFlagsTypeVariable != 0 {
		constraint = c.getBaseConstraintOfType(t)
	} else {
		constraint = c.mapType(t, func(member *Type) *Type { return c.tsoverExpandGenericMember(member, hasMethod) })
	}
	if constraint == nil || constraint == t {
		return t
	}
	target := c.getReferenceCandidate(ast.SkipOuterExpressions(reference, ast.OEKParentheses|ast.OEKNonNullAssertions))
	return c.getFlowTypeOfReferenceEx(target, constraint, constraint, c.tsoverGetFlowContainer(target), nil)
}

// Property lookup misses an overload that only some members of a constraint
// declare, as in T | 1 or NonNullable<T>.
func (c *Checker) tsoverExpandGenericMember(t *Type, hasMethod func(*Type) bool) *Type {
	if t.flags&(TypeFlagsInstantiableNonPrimitive|TypeFlagsIntersection) == 0 {
		return t
	}
	if t.flags&TypeFlagsIntersection != 0 {
		for _, part := range t.Types() {
			// Narrowing to T & number or T & Vector already selected a branch.
			// Expanding T would bring the others back as Vector & number.
			if part.flags&TypeFlagsInstantiable == 0 && (part.flags&TypeFlagsPrimitive != 0 || hasMethod(part)) {
				return t
			}
		}
	}
	constraint := c.getBaseConstraintOfType(t)
	if constraint == nil || !someType(constraint, hasMethod) || constraint.flags&TypeFlagsUnion == 0 && hasMethod(t) {
		return t
	}
	return constraint
}

// Mirrors checkIdentifier: outer narrowing applies inside a closure only when
// the variable can no longer be reassigned. Walking past the declaration is
// harmless because no reference to it exists there.
func (c *Checker) tsoverGetFlowContainer(target *ast.Node) *ast.Node {
	if !ast.IsIdentifier(target) {
		return nil
	}
	container := c.getControlFlowContainer(target)
	symbol := c.getExportSymbolOfValueSymbolIfExported(c.getResolvedSymbol(target))
	if !c.isConstantVariable(symbol) && !(c.isParameterOrMutableLocalVariable(symbol) && c.isPastLastAssignment(symbol, target)) {
		return container
	}
	for ast.IsFunctionExpressionOrArrowFunction(container) || ast.IsObjectLiteralOrClassExpressionMethodOrAccessor(container) {
		container = c.getControlFlowContainer(container)
	}
	return container
}

// A probe can trigger lazy checking of declarations inside an operand. Only
// intercept diagnostics that the operator itself reports on these nodes.
type tsoverProbe struct {
	file   *ast.SourceFile
	nodes  [4]*ast.Node
	failed bool
}

func (p *tsoverProbe) capture(d *ast.Diagnostic) bool {
	// Implicit any errors (70xx) on an anonymous function use its own range.
	if p == nil || d.File() != p.file || d.Code()/100 == 70 {
		return false
	}
	for _, node := range p.nodes {
		if d.Loc() == scanner.GetErrorRangeForNode(p.file, node) {
			p.failed = true
			return true
		}
	}
	return false
}

func (c *Checker) tsoverCheckOperator(left, token, right *ast.Node, lhs, rhs *Type, mode CheckMode, location *ast.Node) *Type {
	base := tsoverBaseOperator(token.Kind)
	name, ok := tsoverOverloadedOperators[base]
	if !ok || c.tsoverIsExplicitlyDisabled() || !c.tsoverIsInOverloadingScope(left) {
		return nil
	}

	property := c.getPropertyNameForKnownSymbolName(name)
	hasMethod := func(t *Type) bool { return c.getTypeOfPropertyOfType(t, property) != nil }
	lt := c.tsoverGetOverloadOperandType(left, lhs, hasMethod)
	rt := c.tsoverGetOverloadOperandType(right, rhs, hasMethod)
	// Builtins must see the original operands, including whole unions.
	if !someType(lt, hasMethod) && !someType(rt, hasMethod) {
		return nil
	}

	if location == nil {
		location = token
	}
	union := (lt.flags|rt.flags)&TypeFlagsUnion != 0
	invalid := func(a, b *Type) *Type {
		if !union {
			c.reportOperatorError(lhs, token.Kind, rhs, location, nil)
		} else {
			x, y := c.getTypeNamesForErrorDisplay(a, b)
			detail := NewDiagnosticForNode(location, diagnostics.TsoverInvalidPair, x, y)
			l, r := c.getTypeNamesForErrorDisplay(lhs, rhs)
			c.addDiagnostic(NewDiagnosticChainForNode(detail, location, diagnostics.Operator_0_cannot_be_applied_to_types_1_and_2, scanner.TokenToString(token.Kind), l, r))
		}
		return c.errorType
	}
	sentinel := c.tsoverGetDeferOperationSymbolType()
	// An expanded constraint is not assignable to a parameter of type T, but
	// the operand itself may be.
	accepts := func(member, operand, parameter *Type) bool {
		return c.isTypeAssignableTo(member, parameter) || c.isTypeAssignableTo(operand, parameter)
	}
	// Only absence or explicit deferral allows dispatch to continue.
	dispatch := func(receiver, a, b *Type) *Type {
		method := c.getTypeOfPropertyOfType(receiver, property)
		if method == nil {
			return nil
		}
		signatures := c.getSignaturesOfType(method, SignatureKindCall)
		allGeneric := len(signatures) > 0
		for _, sig := range signatures {
			if len(sig.TypeParameters()) > 0 {
				continue
			}
			allGeneric = false
			if c.getMinArgumentCount(sig) > 2 {
				continue
			}
			first, second := c.tryGetTypeAtPosition(sig, 0), c.tryGetTypeAtPosition(sig, 1)
			self := c.getThisTypeOfSignature(sig)
			if first == nil || second == nil || (self != nil && !c.isTypeAssignableTo(receiver, self)) ||
				!accepts(a, lhs, first) || !accepts(b, rhs, second) {
				continue
			}
			result := c.getReturnTypeOfSignature(sig)
			if sentinel != nil {
				if c.isTypeIdenticalTo(result, sentinel) {
					return nil
				}
				if someType(result, func(t *Type) bool { return c.isTypeIdenticalTo(t, sentinel) }) {
					c.error(token, diagnostics.TsoverMixedDeferral)
					return c.errorType
				}
			}
			return result
		}
		if allGeneric {
			c.error(token, diagnostics.TsoverGenericMethod)
			return c.errorType
		}
		return invalid(a, b)
	}
	pair := func(a, b *Type) *Type {
		if result := dispatch(a, a, b); result != nil {
			return result
		}
		return dispatch(b, a, b)
	}
	if !union {
		return pair(lt, rt)
	}

	// Adjacent identifier reads agree. Independent values of T need not.
	l, r := ast.SkipParentheses(left), ast.SkipParentheses(right)
	same := lt == rt && ast.IsIdentifier(l) && ast.IsIdentifier(r) && c.isMatchingReference(l, r)
	if !same && !c.checkCrossProductUnion([]*Type{lt, rt}) {
		return c.errorType
	}
	members := func(t *Type) []*Type {
		if t.flags&TypeFlagsUnion != 0 {
			return t.Types()
		}
		return []*Type{t}
	}
	probeBuiltin := func(a, b *Type) (*Type, bool) {
		probe := tsoverProbe{file: ast.GetSourceFileOfNode(left), nodes: [4]*ast.Node{left, right, token, location}}
		saved := c.tsoverProbe
		c.tsoverProbe = &probe
		defer func() { c.tsoverProbe = saved }()
		result := c.checkBuiltinBinaryExpression(left, token, right, a, b, mode, location, base)
		return result, probe.failed
	}
	var results []*Type
	seen := make(map[*Type]bool)
	rights := members(rt)
	for _, a := range members(lt) {
		if same {
			rights = []*Type{a}
		}
		for _, b := range rights {
			result := pair(a, b)
			if result == nil {
				// Builtins can recover with any or number after an error.
				// Probe the base operator and check assignment once on the final union.
				var failed bool
				result, failed = probeBuiltin(a, b)
				if failed {
					return invalid(a, b)
				}
			}
			if result == c.errorType {
				return result
			}
			if !seen[result] {
				seen[result] = true
				results = append(results, result)
			}
		}
	}
	return c.getUnionType(results)
}
