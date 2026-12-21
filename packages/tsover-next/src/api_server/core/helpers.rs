//! tsover's helpers (`__tsover_add`, the `__tsover` namespace, ...) are
//! globals of the checked programs, declared in the helper file (see
//! [`super::helper_file`]). Hide their symbols and omit the reserved prefix
//! from completion lists. Explicit references use the checker's types.

use super::*;

/// Methods whose answer is a list of symbols, rather than one per item a
/// request asks about: a helper leaves the list. In an answer of one symbol
/// per item, a helper's slot becomes null.
const LISTS_SYMBOLS: &[&str] = &[
    "getSymbolsInScope",
    "getExportsOfModule",
    "getExportsOfSymbol",
    "getMembersOfSymbol",
    "getPropertiesOfType",
    "getApparentPropertiesOfType",
];

/// Every meaning a name can have: completions list values, types and
/// namespaces.
pub(super) const ANY_MEANING: u64 = 111551 | 788968 | 1920;

impl Core {
    /// Whether a symbol is one of the helpers: declared only in the helper
    /// file. A symbol of the user's named like one, or merged with one, is
    /// not.
    fn is_helper_symbol(&self, symbol: &Value) -> bool {
        let Some(declarations) = symbol.get("declarations").and_then(Value::as_array) else {
            return false;
        };
        !declarations.is_empty()
            && declarations.iter().all(|declaration| {
                declaration
                    .as_str()
                    .and_then(parse_handle)
                    .and_then(|handle| handle.path)
                    .is_some_and(|path| self.is_helper_file(path))
            })
    }

    /// Hide internal declarations, keeping the slots in positional answers.
    pub(super) fn hide_helpers(&self, method: &str, value: &mut Value) {
        if method == "getCompletionsAtPosition" {
            if let Some(entries) = value.get_mut("entries").and_then(Value::as_array_mut) {
                entries.retain(|entry| {
                    !entry["name"]
                        .as_str()
                        .is_some_and(crate::transform::is_scaffolding_name)
                });
            }
            return;
        }
        match value {
            Value::Array(items) if LISTS_SYMBOLS.contains(&method) => {
                items.retain(|item| !self.is_helper_symbol(item));
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    if self.is_helper_symbol(item) {
                        *item = Value::Null;
                    }
                }
            }
            Value::Object(_) if self.is_helper_symbol(value) => *value = Value::Null,
            _ => {}
        }
    }
}
