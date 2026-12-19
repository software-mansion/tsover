//! Where the rewrite of an operator expression would show through a node
//! query, and what answers for the user's node there instead.
//!
//! The rewrite keeps every node the user wrote, but not where the stock
//! checker would see it: operands become arguments of a call, the operator
//! token is gone, and the target of a compound assignment is copied to be
//! read. What a node of the user's tree stands for in the rewrite therefore
//! depends on what a request asks about it (its [`Role`]), and a few
//! questions are answered the way the stock checker answers them about the
//! user's text without asking it (see [`FilePair::contextual`]).

use super::*;
use encoded::*;

/// What a request asks about the node it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    /// The node itself.
    Node,
    /// The scope around it, where names are looked up and written out. A
    /// node the rewrite dropped (an operator token) has the scope of the
    /// nearest enclosing node it kept.
    Scope,
    /// The type of the value read there. The target of a compound
    /// assignment stays in write position in the rewrite, so it is read in
    /// the copy the rewrite made of it, where narrowing applies.
    Read,
    /// The signature of the call or declaration it is. An operator
    /// expression is neither, but its rewrite is a call to a helper.
    Signature,
}

/// Requests that write types, symbols and signatures out as they would be
/// named at `location`.
const NAMES_AT: &[&str] = &[
    "typeToTypeNode",
    "typeToString",
    "typeParameterToDeclaration",
    "typePredicateToString",
    "signatureToSignatureDeclaration",
    "signatureToString",
    "symbolToEntityName",
    "symbolToExpression",
    "symbolToParameterDeclaration",
    "symbolToTypeParameterDeclarations",
    "symbolToString",
    "indexInfoToIndexSignatureDeclaration",
];

/// The role of the node under `key` in a request to `method`.
pub(super) fn role(method: &str, key: &str) -> Role {
    if key != "location" && key != "locations" {
        return Role::Node;
    }
    match method {
        "getTypeAtLocation" | "getTypeAtLocations" | "getTypeOfSymbolAtLocation" => Role::Read,
        "getResolvedSignature" | "getSignatureFromDeclaration" | "getContextualTypeForArgument" => {
            Role::Signature
        }
        "resolveName"
        | "getSymbolsInScope"
        | "getJsxIntrinsicTagNamesAt"
        | "getPrivateIdentifierPropertyOfType" => Role::Scope,
        _ if NAMES_AT.contains(&method) => Role::Scope,
        _ => Role::Node,
    }
}

/// The contextual type of a node of the user's tree, as the stock checker
/// derives it (`getContextualType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Contextual {
    /// As in the rewrite, which has the same context there.
    Same,
    /// None: the node is (part of) an operand of a rewritten operator, and
    /// operands of arithmetic operators have no contextual type.
    Nothing,
    /// The type of this node: the left operand of an `||` or `??` whose
    /// right operand the node is part of, when the expression itself has no
    /// contextual type.
    TypeOf(u32),
}

/// Parents through which a node gets the contextual type of its parent,
/// or one derived from it and nothing else.
const PASSES_CONTEXT: &[u32] = &[
    KIND_PARENTHESIZED_EXPRESSION,
    KIND_NON_NULL_EXPRESSION,
    KIND_ARRAY_LITERAL_EXPRESSION,
    KIND_OBJECT_LITERAL_EXPRESSION,
    KIND_PROPERTY_ASSIGNMENT,
    KIND_SHORTHAND_PROPERTY_ASSIGNMENT,
    KIND_SPREAD_ELEMENT,
    KIND_SPREAD_ASSIGNMENT,
    KIND_AWAIT_EXPRESSION,
];

impl FilePair {
    /// The rewrite of the user's operator expression at `index`, if it is one.
    pub(super) fn rewrite_of(&self, index: u32) -> Option<&Rewrite> {
        let node = self.user.tree.nodes.get(index as usize)?;
        if node.kind != KIND_BINARY_EXPRESSION {
            return None;
        }
        let (start, end) = self.pairing.a_spans[index as usize];
        self.user
            .file
            .transformed
            .rewrites
            .iter()
            .find(|rewrite| rewrite.site.expression == (start..end))
    }

    /// The node of the rewritten tree that answers for the user's node at
    /// `index` in a request where it has `role`.
    pub(super) fn counterpart(&self, index: u32, role: Role) -> Option<u32> {
        match role {
            Role::Read => {
                if let Some(read) = self.read_copy(index).or_else(|| self.target_copy(index)) {
                    return Some(read);
                }
            }
            Role::Signature if self.has_unknown_signature(index) => return None,
            Role::Scope => return self.enclosing_counterpart(index),
            _ => {}
        }
        self.pairing
            .rewritten_of(index)
            .or_else(|| self.token_stand_in(index))
    }

    /// Whether the user's node at `index` is a binary expression the
    /// rewrite made something else of: an operator expression, now a call,
    /// or an assignment whose value it reads through one. The stock checker
    /// answers the unknown signature for a binary expression, which no node
    /// of the rewrite is sure to answer (see
    /// `Core::unknown_signature_stand_in`).
    pub(super) fn has_unknown_signature(&self, index: u32) -> bool {
        let is_binary = |tree: &Decoded, index: u32| {
            tree.nodes
                .get(index as usize)
                .is_some_and(|node| node.kind == KIND_BINARY_EXPRESSION)
        };
        is_binary(&self.user.tree, index)
            && (self.rewrite_of(index).is_some()
                || !self
                    .pairing
                    .rewritten_of(index)
                    .is_some_and(|rewritten| is_binary(&self.rewritten, rewritten)))
    }

    /// The node that answers for an operator token the rewrite dropped: the
    /// rewritten tree's end-of-file token, which the checker answers about
    /// as it does about any token.
    pub(super) fn token_stand_in(&self, index: u32) -> Option<u32> {
        let node = self.user.tree.nodes.get(index as usize)?;
        if is_token(node.kind) && self.pairing.rewritten_of(index).is_none() {
            self.rewritten.end_of_file()
        } else {
            None
        }
    }

    /// Whether the user's node at `index` is a token the rewrite dropped.
    pub(super) fn is_dropped_token(&self, index: u32) -> bool {
        self.user
            .tree
            .nodes
            .get(index as usize)
            .is_some_and(|node| is_token(node.kind))
            && self.pairing.rewritten_of(index).is_none()
    }

    /// The counterpart of the node at `index` or of the nearest node
    /// enclosing it that has one.
    fn enclosing_counterpart(&self, index: u32) -> Option<u32> {
        let mut current = index;
        loop {
            if let Some(found) = self.pairing.rewritten_of(current) {
                return Some(found);
            }
            current = self.user.tree.parent_of(current)?;
        }
    }

    /// The copy of the target of a compound assignment that the rewrite
    /// reads it from, for the target itself. Only the target is in write
    /// position where the user wrote it; the nodes inside it are read there
    /// as anywhere, and operator expressions among them are rewritten only
    /// there in some copies. The copy may differ in length from the user's
    /// text (a JSDoc cast in front, operators inside as rewritten), so it is
    /// the outermost node of the target's kind that ends where it does.
    fn read_copy(&self, index: u32) -> Option<u32> {
        let (start, end) = *self.pairing.a_spans.get(index as usize)?;
        let rewrite = self
            .user
            .file
            .transformed
            .rewrites
            .iter()
            .find(|rewrite| rewrite.site.compound && rewrite.site.left == (start..end))?;
        self.outermost_within(
            rewrite.read.as_ref()?,
            self.user.tree.nodes[index as usize].kind,
        )
    }

    /// The copy of the variable a plain assignment of an operator expression
    /// writes once more after it (`x = <call>, x = ...`), for the variable:
    /// that write is the compound-like one the stock checker sees, which
    /// reads the variable's base type.
    fn target_copy(&self, index: u32) -> Option<u32> {
        let (start, end) = *self.pairing.a_spans.get(index as usize)?;
        let rewrite = self.user.file.transformed.rewrites.iter().find(|rewrite| {
            rewrite.assigned
                && rewrite
                    .target
                    .as_ref()
                    .is_some_and(|target| target.original == (start..end))
        })?;
        let copy = &rewrite.target.as_ref()?.copy;
        self.outermost_within(copy, self.user.tree.nodes[index as usize].kind)
    }

    /// The outermost node of the rewritten tree of a kind that ends where
    /// `range` does and starts in it.
    fn outermost_within(&self, range: &std::ops::Range<u32>, kind: u32) -> Option<u32> {
        let found = self
            .pairing
            .b_spans
            .iter()
            .enumerate()
            .filter(|(at, (start, end))| {
                *end == range.end && range.start <= *start && self.rewritten.nodes[*at].kind == kind
            })
            .min_by_key(|(_, (start, _))| *start)?;
        Some(found.0 as u32)
    }

    /// The value of the write [`Self::target_copy`] finds, if it is a plain
    /// assignment, for the operator expression a plain assignment assigns:
    /// there, the checker gives it the contextual type the stock checker
    /// gives the user's.
    pub(super) fn assigned_value_copy(&self, index: u32) -> Option<u32> {
        let rewrite = self.rewrite_of(index).filter(|rewrite| rewrite.assigned)?;
        let target = &rewrite.target.as_ref()?.original;
        let user_target = (1..self.user.tree.nodes.len() as u32)
            .find(|at| self.pairing.a_spans[*at as usize] == (target.start, target.end))?;
        let copy = self.target_copy(user_target)?;
        let write = self.rewritten.parent_of(copy)?;
        match self.rewritten.children(write)[..] {
            [_, operator, value]
                if self.rewritten.nodes[operator as usize].kind == KIND_EQUALS_TOKEN =>
            {
                Some(value)
            }
            _ => None,
        }
    }

    /// The contextual return type of a function (`getContextualReturnType`):
    /// its annotation, or the return type of its contextual signature,
    /// which a function called where it is written has from the call.
    fn return_context(&self, function: u32) -> Contextual {
        if self.declares_return_type(function) {
            return Contextual::Same;
        }
        match self.contextual(function) {
            Contextual::Same => match self.invoked_by(function) {
                Some(call) => self.contextual(call),
                None => Contextual::Same,
            },
            Contextual::Nothing => Contextual::Nothing,
            // A signature of the left operand's type: the rewrite has the
            // same one.
            Contextual::TypeOf(_) => Contextual::Same,
        }
    }

    /// The function-like node a node is in.
    fn containing_function(&self, index: u32) -> Option<u32> {
        let tree = &self.user.tree;
        let mut current = tree.parent_of(index)?;
        loop {
            let kind = tree.nodes[current as usize].kind;
            if matches!(
                kind,
                KIND_FUNCTION_EXPRESSION | KIND_ARROW_FUNCTION | KIND_FUNCTION_DECLARATION
            ) || KINDS_METHOD_LIKE.contains(&kind)
            {
                return Some(current);
            }
            current = tree.parent_of(current)?;
        }
    }

    /// Whether a function has a return type annotation: a type among its
    /// own children rather than in one of its lists.
    fn declares_return_type(&self, function: u32) -> bool {
        let tree = &self.user.tree;
        tree.children(function).iter().any(|child| {
            let node = tree.nodes[*child as usize];
            node.parent == function
                && (TYPE_NODES.contains(&node.kind) || TYPE_KEYWORDS.contains(&node.kind))
        })
    }

    /// The call that calls a function where it is written, if one does.
    fn invoked_by(&self, function: u32) -> Option<u32> {
        let tree = &self.user.tree;
        let mut callee = function;
        loop {
            let parent = tree.parent_of(callee)?;
            match tree.nodes[parent as usize].kind {
                KIND_PARENTHESIZED_EXPRESSION => callee = parent,
                KIND_CALL_EXPRESSION if tree.children(parent).first() == Some(&callee) => {
                    return Some(parent);
                }
                _ => return None,
            }
        }
    }

    /// The contextual type of the user's node at `index`, where the rewrite
    /// would give it another one.
    pub(super) fn contextual(&self, index: u32) -> Contextual {
        let tree = &self.user.tree;
        let mut node = index;
        loop {
            let Some(parent) = tree.parent_of(node) else {
                return Contextual::Same;
            };
            let kind = tree.nodes[parent as usize].kind;
            if PASSES_CONTEXT.contains(&kind) {
                node = parent;
                continue;
            }
            let children = tree.children(parent);
            if kind == KIND_CONDITIONAL_EXPRESSION {
                // The condition has no contextual type, the branches have
                // that of the whole.
                if children.first() == Some(&node) {
                    return Contextual::Same;
                }
                node = parent;
                continue;
            }
            // What a function returns has the return type of its
            // contextual signature.
            if kind == KIND_ARROW_FUNCTION {
                return self.return_context(parent);
            }
            if kind == KIND_RETURN_STATEMENT {
                return match self.containing_function(parent) {
                    Some(function) => self.return_context(function),
                    None => Contextual::Same,
                };
            }
            if kind != KIND_BINARY_EXPRESSION {
                return Contextual::Same;
            }
            if self.rewrite_of(parent).is_some() {
                return Contextual::Nothing;
            }
            let [left, operator, right] = children[..] else {
                return Contextual::Same;
            };
            let outer = || self.contextual(parent);
            return match tree.nodes[operator as usize].kind {
                KIND_BAR_BAR_TOKEN | KIND_QUESTION_QUESTION_TOKEN => match outer() {
                    Contextual::Nothing if node == right => Contextual::TypeOf(left),
                    found => found,
                },
                KIND_AMPERSAND_AMPERSAND_TOKEN | KIND_COMMA_TOKEN if node == right => outer(),
                _ => Contextual::Same,
            };
        }
    }
}

impl Core {
    /// The answer to a request about a node of a rewritten file that the
    /// rewritten tree would answer otherwise than the stock checker answers
    /// about the user's: the contextual type of (part of) an operand, and
    /// what only a node answers about a token, the end-of-file token aside.
    pub(super) fn operator_answer(
        &self,
        up: &dyn Upstream,
        snap: &Arc<Snap>,
        project: Option<&Value>,
        method: &str,
        params: &Value,
    ) -> Result<Option<Value>, RpcError> {
        if !matches!(
            method,
            "getContextualType"
                | "getTypeFromTypeNode"
                | "getPropertySymbolOfDestructuringAssignment"
        ) {
            return Ok(None);
        }
        let Some(handle) = params
            .get("location")
            .and_then(Value::as_str)
            .and_then(parse_handle)
        else {
            return Ok(None);
        };
        let Some(pair) = self.pair_of_user_tree(up, snap, handle.file, project)? else {
            return Ok(None);
        };
        let ask = |method: &str, location: String| -> Result<Option<Value>, RpcError> {
            let mut request = params.clone();
            request["location"] = json!(location);
            Ok(Some(json_result(self.handle(up, method, request)?)))
        };
        match method {
            "getContextualType" if pair.assigned_value_copy(handle.index).is_some() => {
                let copy = pair.assigned_value_copy(handle.index).unwrap_or_default();
                let mut request = params.clone();
                request["location"] = json!(format!("{copy}.#{}", pair.rewritten.node_id));
                Self::to_checked(snap, &mut request);
                let value = json_result(up.call(method, &request)?);
                let fix = Fix::Walk(snap.clone(), project.cloned());
                Ok(Some(self.finish(up, method, &request, &fix, value)?))
            }
            "getContextualType" => match pair.contextual(handle.index) {
                Contextual::Same => Ok(None),
                Contextual::Nothing => Ok(Some(Value::Null)),
                Contextual::TypeOf(left) => {
                    ask("getTypeAtLocation", format!("{left}.#{}", handle.file))
                }
            },
            // The checker types a token as a type node as it types any
            // token, but fails on the end-of-file token.
            "getTypeFromTypeNode" if pair.is_dropped_token(handle.index) => ask(
                "getTypeAtLocation",
                format!("{}.#{}", handle.index, handle.file),
            ),
            // The same: no symbol.
            "getPropertySymbolOfDestructuringAssignment" if pair.is_dropped_token(handle.index) => {
                Ok(Some(Value::Null))
            }
            _ => Ok(None),
        }
    }
}

/// What the stock checker asks about for a position of the user's text
/// (`GetTouchingPropertyName`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Touch {
    /// A node of the user's tree.
    Node(u32),
    /// A token the tree has no node for, such as a parenthesis or a keyword
    /// of an expression.
    Token,
}

/// Whether a position at the end of a token of a kind still touches it:
/// names, literals that can be names, and keywords.
fn touches_at_end(kind: u32) -> bool {
    matches!(
        kind,
        KIND_IDENTIFIER
            | KIND_PRIVATE_IDENTIFIER
            | KIND_NUMERIC_LITERAL
            | KIND_STRING_LITERAL
            | KIND_NO_SUBSTITUTION_TEMPLATE_LITERAL
    ) || KEYWORDS.contains(&kind)
}

pub(super) fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

impl FilePair {
    /// What the stock checker asks about for the UTF-8 offset `at` of the
    /// user's text: going down from the source file, the child that has
    /// `at` in its text (leading trivia excluded) or ends at it with a name,
    /// literal or keyword; the node whose own token or trivia has `at`
    /// when no child does.
    pub(super) fn touching(&self, at: u32) -> Touch {
        let tree = &self.user.tree;
        let spans = &self.pairing.a_spans;
        let mut current = 1u32;
        'down: loop {
            let children: Vec<u32> = tree
                .children(current)
                .into_iter()
                .filter(|child| !is_jsdoc(tree.nodes[*child as usize].kind))
                .collect();
            for &child in &children {
                let (start, end) = spans[child as usize];
                if start <= at && at < end {
                    current = child;
                    continue 'down;
                }
                if start <= at && at == end {
                    match self.last_token(child) {
                        Some(Touch::Node(last))
                            if touches_at_end(tree.nodes[last as usize].kind) =>
                        {
                            return Touch::Node(last);
                        }
                        Some(Touch::Token) => return Touch::Token,
                        _ => {}
                    }
                }
            }
            // A token, literal or name is a node of its own; other nodes
            // have tokens of their own between their children.
            let leaf = tree.nodes[current as usize].kind <= *KEYWORDS.end();
            return if !leaf && self.on_own_token(current, &children, at) {
                Touch::Token
            } else {
                Touch::Node(current)
            };
        }
    }

    /// The last token of a node: a node of the tree, or one of its own
    /// tokens. `None` for punctuation, which a position at its end does not
    /// touch; `Token` for a keyword.
    fn last_token(&self, index: u32) -> Option<Touch> {
        let tree = &self.user.tree;
        let spans = &self.pairing.a_spans;
        let mut current = index;
        loop {
            let end = spans[current as usize].1;
            let last = tree
                .children(current)
                .into_iter()
                .rfind(|child| !is_jsdoc(tree.nodes[*child as usize].kind));
            match last {
                None => return Some(Touch::Node(current)),
                Some(last) if spans[last as usize].1 == end => current = last,
                Some(_) => {
                    let text = self.user.file.original.as_bytes();
                    let keyword =
                        end > 0 && text.get(end as usize - 1).copied().is_some_and(is_word);
                    return keyword.then_some(Touch::Token);
                }
            }
        }
    }

    /// Whether `at` is on a token of a node between its children (or at the
    /// end of a keyword there), rather than in trivia.
    fn on_own_token(&self, index: u32, children: &[u32], at: u32) -> bool {
        let text = &self.user.file.original;
        let bytes = text.as_bytes();
        let spans = &self.pairing.a_spans;
        let (start, end) = spans[index as usize];
        // The gap between children that holds `at`.
        let mut from = start;
        for child in children {
            let (child_start, child_end) = spans[*child as usize];
            if child_start > at {
                break;
            }
            from = from.max(child_end);
        }
        let until = children
            .iter()
            .map(|child| spans[*child as usize].0)
            .find(|child_start| *child_start > at)
            .unwrap_or(end)
            .min(bytes.len() as u32);
        let mut cursor = from as usize;
        while cursor < until as usize {
            let token = skip_trivia(text, cursor).min(until as usize);
            if token > at as usize || token >= until as usize {
                return false;
            }
            let word = is_word(bytes[token]);
            let mut token_end = token + 1;
            if word {
                while token_end < until as usize && is_word(bytes[token_end]) {
                    token_end += 1;
                }
            }
            if (at as usize) < token_end || (word && at as usize == token_end) {
                return true;
            }
            cursor = token_end;
        }
        false
    }
}
