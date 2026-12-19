//! tsover's helpers (`__tsover_add`, the `__tsover` namespace, ...) are
//! globals of every program, declared in the overlay's `lib.es5.d.ts`. No
//! answer about global names shows them: the user never wrote them.

use std::sync::OnceLock;

use super::*;

/// Methods whose answers can list or name global symbols.
pub(super) const SEES_GLOBALS: &[&str] = &[
    "getCompletionsAtPosition",
    "getSymbolsInScope",
    "resolveName",
    "getExportsOfModule",
    "getExportsOfSymbol",
    "getMembersOfSymbol",
    "getPropertiesOfType",
    "getApparentPropertiesOfType",
    "getPropertyOfType",
    "getMemberInModuleExports",
];

/// Methods that answer about a property by name without naming its symbol:
/// for a helper's name, whether `globalThis` has it is asked separately.
const ASKS_BY_NAME: &[(&str, &str)] = &[
    ("getTypeOfPropertyOfType", "name"),
    ("isValidPropertyAccess", "propertyName"),
];

/// The names `globals.d.ts` declares (`declare var|namespace|function`).
fn helper_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<String> = Vec::new();
        for line in crate::upstream::GLOBALS.lines() {
            let mut words = line.split_whitespace();
            if words.next() != Some("declare") {
                continue;
            }
            let Some(rest) = words.next().and_then(|_| words.next()) else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
                .collect();
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        names
    })
}

/// Whether a name is one of the helpers. Symbols carry escaped names, where
/// a leading `__` gains a third underscore.
pub(super) fn is_helper_name(name: &str) -> bool {
    let unescaped = name.strip_prefix('_').filter(|rest| rest.starts_with("__"));
    helper_names()
        .iter()
        .any(|helper| helper == name || Some(helper.as_str()) == unescaped)
}

/// The name a request about a property by name asks about, if it is a
/// helper's.
pub(super) fn asked_helper<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    let (_, key) = ASKS_BY_NAME.iter().find(|(name, _)| *name == method)?;
    params
        .get(*key)
        .and_then(Value::as_str)
        .filter(|name| is_helper_name(name))
}

/// Every meaning a name can have: completions list values, types and
/// namespaces.
const ANY_MEANING: u64 = 111551 | 788968 | 1920;

impl Core {
    /// Whether a symbol is one of the helpers: declared only in the part
    /// tsover appended to `lib.es5.d.ts`. A symbol of the user's named like
    /// one, or merged with one, is not.
    fn is_helper_symbol(&self, symbol: &Value) -> bool {
        let Some(declarations) = symbol.get("declarations").and_then(Value::as_array) else {
            return false;
        };
        !declarations.is_empty()
            && declarations.iter().all(|declaration| {
                declaration
                    .as_str()
                    .is_some_and(|handle| self.is_appended_node(handle))
            })
    }

    /// Drops the helpers from an answer to `request`, a request to `method`:
    /// an answer that is a helper becomes null, and lists of symbols or
    /// completions lose them.
    pub(super) fn hide_helpers(
        &self,
        up: &dyn Upstream,
        method: &str,
        request: &Value,
        value: &mut Value,
    ) -> Result<(), RpcError> {
        if method == "getCompletionsAtPosition" {
            return self.hide_helper_completions(up, request, value);
        }
        match value {
            Value::Array(items) => items.retain(|item| !self.is_helper_symbol(item)),
            Value::Object(_) if self.is_helper_symbol(value) => *value = Value::Null,
            _ => {}
        }
        Ok(())
    }

    /// Completions of the helpers. An entry names its symbol only when the
    /// client asks for symbols, which needs a snapshot prepared for
    /// auto-imports; otherwise an entry named like a helper is one if it is
    /// no import from a module and its name means the helper where the
    /// completions are asked for, among the globals (a list that has
    /// `globalThis`, which members of the user's objects do not).
    fn hide_helper_completions(
        &self,
        up: &dyn Upstream,
        request: &Value,
        value: &mut Value,
    ) -> Result<(), RpcError> {
        let Some(entries) = value.get_mut("entries").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        let globals = entries.iter().any(|entry| entry["name"] == "globalThis");
        let mut asked: Vec<String> = Vec::new();
        for entry in entries.iter() {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            let imported = entry.get("source").is_some()
                || entry.get("data").is_some()
                || entry.pointer("/labelDetails/description").is_some();
            if globals
                && entry.get("symbol").is_none()
                && !imported
                && is_helper_name(name)
                && !asked.iter().any(|known| known == name)
            {
                asked.push(name.to_string());
            }
        }
        let mut helpers: HashSet<String> = HashSet::new();
        if !asked.is_empty() {
            let requests = asked
                .iter()
                .map(|name| {
                    json!({ "method": "resolveName", "params": {
                        "snapshot": request.get("snapshot"),
                        "project": request.get("project"),
                        "name": name,
                        "meaning": ANY_MEANING,
                        "file": request.get("file"),
                        "position": request.get("position"),
                    } })
                })
                .collect();
            for (name, answer) in asked.iter().zip(batch_call(up, requests)?) {
                if self.is_helper_symbol(&answer["result"]) {
                    helpers.insert(name.clone());
                }
            }
        }
        entries.retain(|entry| match entry.get("symbol") {
            Some(symbol) => !self.is_helper_symbol(symbol),
            None => !entry
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| helpers.contains(name)),
        });
        Ok(())
    }

    /// The answer to a request about a helper's name as a property (see
    /// [`ASKS_BY_NAME`]) when the property is the global helper: no type,
    /// and not a valid access, as without tsover.
    pub(super) fn hidden_property(
        &self,
        up: &dyn Upstream,
        method: &str,
        params: &Value,
    ) -> Result<Option<Value>, RpcError> {
        let Some(name) = asked_helper(method, params) else {
            return Ok(None);
        };
        let scope = json!({ "snapshot": params.get("snapshot"), "project": params.get("project") });
        let owner = match method {
            "isValidPropertyAccess" => {
                // The object of the access: its first child, which comes
                // next in the tree's preorder.
                let Some(access) = params
                    .get("location")
                    .and_then(Value::as_str)
                    .and_then(parse_handle)
                else {
                    return Ok(None);
                };
                let mut request = scope.clone();
                request["location"] = json!(format!("{}.#{}", access.index + 1, access.file));
                json_result(self.handle(up, "getTypeAtLocation", request)?)
                    .get("id")
                    .cloned()
            }
            _ => params.get("type").cloned(),
        };
        let Some(owner) = owner else {
            return Ok(None);
        };
        let mut request = scope;
        request["type"] = owner;
        request["name"] = json!(name);
        let mut checked = request;
        if let Some(snap) = self.context("getPropertyOfType", &checked) {
            Self::to_checked(&snap, &mut checked);
        }
        let property = json_result(up.call("getPropertyOfType", &checked)?);
        if !self.is_helper_symbol(&property) {
            return Ok(None);
        }
        Ok(Some(match method {
            "isValidPropertyAccess" => json!(false),
            _ => Value::Null,
        }))
    }
}
