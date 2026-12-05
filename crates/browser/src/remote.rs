//! A BiDi `RemoteValue` as the plain JSON a caller of `eval` means.
//!
//! The protocol answers `{type: "object", value: [[key, {type, value}], …]}`.
//! Nobody who returned `{a: 1}` from a script wants that tree back, and making
//! every caller wrap its script in `JSON.stringify` only moves the conversion
//! somewhere it is easier to get wrong.
use std::collections::HashMap;

use serde_json::{Map, Value};

/// How deep `eval` asks the browser to serialize. Real data — a JSON API
/// response, a framework's state, a search engine's nested result arrays —
/// goes far deeper than the two levels the tool's own scripts need, and a
/// bound keeps a self-similar structure from becoming an unbounded message.
pub(crate) const DEPTH: u64 = 32;

/// Why a converted value is not the whole value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cut {
    /// Something nested deeper than [`DEPTH`] was not serialized.
    Depth,
    /// More nodes than the budget: the JSON is necessarily larger than it.
    Size,
}

pub(crate) struct Plain {
    pub(crate) value: Value,
    pub(crate) cut: Option<Cut>,
}

/// Convert, visiting at most `budget` nodes. Every JSON value serializes to at
/// least one byte, so a budget of `n` nodes only ever stops a value whose JSON
/// is already longer than `n` bytes — and it stops a repeated reference that
/// would otherwise expand exponentially before anything measures it.
pub(crate) fn plain(remote: &Value, budget: usize) -> Plain {
    let mut known = HashMap::new();
    collect(remote, &mut known);
    let mut walk = Walk {
        known,
        ancestors: Vec::new(),
        budget,
        deep: false,
        over: false,
    };
    let value = walk.convert(remote);
    let cut = if walk.over {
        Some(Cut::Size)
    } else if walk.deep {
        Some(Cut::Depth)
    } else {
        None
    };
    Plain { value, cut }
}

/// A repeated object is serialized once, with an `internalId`; every later
/// occurrence carries only the id. Index the full ones so references resolve.
fn collect<'a>(value: &'a Value, known: &mut HashMap<&'a str, &'a Value>) {
    if let (Some(id), Some(_)) = (value["internalId"].as_str(), value.get("value")) {
        known.entry(id).or_insert(value);
    }
    if let Some(Value::Array(items)) = value.get("value") {
        for item in items {
            match item {
                // A mapping entry: `[key, value]`, the key text or a value.
                Value::Array(pair) => pair.iter().for_each(|part| collect(part, known)),
                item => collect(item, known),
            }
        }
    }
}

struct Walk<'a> {
    known: HashMap<&'a str, &'a Value>,
    /// The containers being converted, by internal id: a reference to one of
    /// them is a cycle, not a repeat.
    ancestors: Vec<&'a str>,
    budget: usize,
    deep: bool,
    over: bool,
}

impl<'a> Walk<'a> {
    fn convert(&mut self, remote: &'a Value) -> Value {
        if self.budget == 0 {
            self.over = true;
            return Value::Null;
        }
        self.budget -= 1;
        let kind = remote["type"].as_str().unwrap_or_default();
        let inner = &remote["value"];
        match kind {
            "undefined" | "null" => Value::Null,
            "string" => Value::String(inner.as_str().unwrap_or_default().to_string()),
            "boolean" => Value::Bool(inner.as_bool().unwrap_or_default()),
            "number" => number(inner),
            // Lossless: past 2^53 a number would quietly be a different one.
            "bigint" => Value::String(inner.as_str().unwrap_or_default().to_string()),
            "date" => match inner {
                Value::String(date) => Value::String(date.clone()),
                _ => Value::String("[date]".into()),
            },
            "regexp" => Value::String(format!(
                "/{}/{}",
                inner["pattern"].as_str().unwrap_or_default(),
                inner["flags"].as_str().unwrap_or_default()
            )),
            "array" | "set" | "nodelist" | "htmlcollection" | "object" | "map" => {
                self.container(remote, kind)
            }
            "node" => Value::String(node(inner)),
            "" => Value::Null,
            // Functions, promises, symbols, errors, proxies, typed arrays,
            // windows: JSON has no word for them, and a name is what helps.
            other => Value::String(format!("[{other}]")),
        }
    }

    fn container(&mut self, remote: &'a Value, kind: &str) -> Value {
        let id = remote["internalId"].as_str();
        if remote.get("value").is_some_and(Value::is_array) {
            return self.convert_container(remote, kind, id);
        }
        // Only a reference, or past the serialization depth.
        match id {
            Some(id) if self.ancestors.contains(&id) => Value::String("[circular]".into()),
            Some(id) => match self.known.get(id).copied() {
                Some(full) => self.convert_container(full, kind, Some(id)),
                None => self.too_deep(kind),
            },
            None => self.too_deep(kind),
        }
    }

    fn convert_container(&mut self, remote: &'a Value, kind: &str, id: Option<&'a str>) -> Value {
        let items = remote["value"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if let Some(id) = id {
            self.ancestors.push(id);
        }
        let value = if matches!(kind, "object" | "map") {
            let mut object = Map::new();
            for entry in items {
                let Some([key, item]) = entry.as_array().map(Vec::as_slice) else {
                    continue;
                };
                // `JSON.stringify` drops an undefined property rather than
                // inventing a null for it.
                if item["type"] == "undefined" {
                    continue;
                }
                let key = self.key(key);
                let item = self.convert(item);
                object.insert(key, item);
            }
            Value::Object(object)
        } else {
            Value::Array(items.iter().map(|item| self.convert(item)).collect())
        };
        if id.is_some() {
            self.ancestors.pop();
        }
        value
    }

    /// An object's key is text; a `Map`'s can be any value, and a JSON key
    /// cannot, so it becomes what `String(key)` would be for a primitive.
    fn key(&mut self, key: &'a Value) -> String {
        match key {
            Value::String(text) => text.clone(),
            key => match self.convert(key) {
                Value::String(text) => text,
                other => other.to_string(),
            },
        }
    }

    fn too_deep(&mut self, kind: &str) -> Value {
        self.deep = true;
        Value::String(format!("[{kind}]"))
    }
}

/// JSON numbers cannot be NaN or infinite. `JSON.stringify` writes `null` for
/// them, which is a different value; the name is what the page computed.
fn number(value: &Value) -> Value {
    match value {
        Value::Number(_) => value.clone(),
        Value::String(special) if special == "-0" => Value::from(0),
        Value::String(special) => Value::String(special.clone()),
        _ => Value::Null,
    }
}

/// An element as a selector a reader recognizes, anything else by kind.
fn node(properties: &Value) -> String {
    match properties["nodeType"].as_u64() {
        Some(1) => {
            let mut name = properties["localName"]
                .as_str()
                .unwrap_or("element")
                .to_string();
            let attributes = &properties["attributes"];
            if let Some(id) = attributes["id"].as_str().filter(|id| !id.is_empty()) {
                name.push('#');
                name.push_str(id);
            }
            if let Some(classes) = attributes["class"].as_str() {
                for class in classes.split_whitespace() {
                    name.push('.');
                    name.push_str(class);
                }
            }
            format!("[element {name}]")
        }
        Some(3) => {
            let text = properties["nodeValue"].as_str().unwrap_or_default();
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut shown: String = text.chars().take(60).collect();
            if shown.len() < text.len() {
                shown.push('…');
            }
            format!("[text {}]", Value::String(shown))
        }
        Some(8) => "[comment]".into(),
        Some(9) => "[document]".into(),
        Some(10) => "[doctype]".into(),
        Some(11) if properties["mode"].is_string() => format!(
            "[shadow-root {}]",
            properties["mode"].as_str().unwrap_or_default()
        ),
        Some(11) => "[document-fragment]".into(),
        _ => "[node]".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn convert(remote: Value) -> Value {
        let plain = plain(&remote, 1 << 20);
        assert_eq!(plain.cut, None, "{remote}");
        plain.value
    }

    fn n(value: impl Into<Value>) -> Value {
        json!({"type": "number", "value": value.into()})
    }

    fn s(value: &str) -> Value {
        json!({"type": "string", "value": value})
    }

    #[test]
    fn primitives_are_themselves() {
        assert_eq!(convert(s("hi")), json!("hi"));
        assert_eq!(convert(n(42)), json!(42));
        assert_eq!(convert(n(1.5)), json!(1.5));
        assert_eq!(
            convert(json!({"type": "boolean", "value": true})),
            json!(true)
        );
        assert_eq!(convert(json!({"type": "null"})), Value::Null);
        assert_eq!(convert(json!({"type": "undefined"})), Value::Null);
        assert_eq!(
            convert(json!({"type": "bigint", "value": "12345678901234567890"})),
            json!("12345678901234567890")
        );
    }

    #[test]
    fn special_numbers_are_named_and_negative_zero_is_zero() {
        assert_eq!(convert(n("NaN")), json!("NaN"));
        assert_eq!(convert(n("Infinity")), json!("Infinity"));
        assert_eq!(convert(n("-Infinity")), json!("-Infinity"));
        assert_eq!(convert(n("-0")), json!(0));
    }

    #[test]
    fn objects_arrays_maps_and_sets_nest_as_json() {
        let remote = json!({"type": "object", "value": [
            ["price", n(2459)],
            ["airline", s("LH")],
            ["missing", {"type": "undefined"}],
            ["stops", {"type": "array", "value": [s("FRA"), {"type": "undefined"}]}],
            ["seen", {"type": "set", "value": [n(1), n(2)]}],
            ["by", {"type": "map", "value": [
                [s("a"), n(1)],
                [n(2), s("two")],
                [{"type": "boolean", "value": true}, s("yes")],
            ]}],
        ]});
        assert_eq!(
            convert(remote),
            json!({
                "price": 2459,
                "airline": "LH",
                "stops": ["FRA", null],
                "seen": [1, 2],
                "by": {"a": 1, "2": "two", "true": "yes"},
            })
        );
    }

    #[test]
    fn dates_regexps_and_opaque_values_are_short_strings() {
        assert_eq!(
            convert(json!({"type": "date", "value": "2026-07-27T08:00:00.000Z"})),
            json!("2026-07-27T08:00:00.000Z")
        );
        assert_eq!(
            convert(json!({"type": "regexp", "value": {"pattern": "a+b", "flags": "gi"}})),
            json!("/a+b/gi")
        );
        assert_eq!(
            convert(json!({"type": "window", "value": {"context": "abc"}})),
            json!("[window]")
        );
        for kind in ["function", "promise", "symbol", "error", "weakmap"] {
            assert_eq!(
                convert(json!({"type": kind, "handle": "h"})),
                json!(format!("[{kind}]"))
            );
        }
    }

    #[test]
    fn nodes_are_described_by_what_a_reader_recognizes() {
        let element = json!({"type": "node", "sharedId": "x", "value": {
            "nodeType": 1, "localName": "a", "childNodeCount": 1,
            "attributes": {"id": "home", "class": " nav  main ", "href": "/"},
        }});
        assert_eq!(convert(element), json!("[element a#home.nav.main]"));
        let text =
            json!({"type": "node", "value": {"nodeType": 3, "nodeValue": "  Hello\n world "}});
        assert_eq!(convert(text), json!("[text \"Hello world\"]"));
        let document = json!({"type": "node", "value": {"nodeType": 9}});
        assert_eq!(convert(document), json!("[document]"));
        let shadow = json!({"type": "node", "value": {"nodeType": 11, "mode": "open"}});
        assert_eq!(convert(shadow), json!("[shadow-root open]"));
        let list = json!({"type": "nodelist", "value": [
            {"type": "node", "value": {"nodeType": 1, "localName": "li", "attributes": {}}},
        ]});
        assert_eq!(convert(list), json!(["[element li]"]));
    }

    #[test]
    fn repeated_references_are_written_out_and_cycles_are_named() {
        // `const a = {x: 1}; [a, a]`, and `const o = {}; o.self = o; o`.
        let repeated = json!({"type": "array", "value": [
            {"type": "object", "internalId": "1", "value": [["x", n(1)]]},
            {"type": "object", "internalId": "1"},
        ]});
        assert_eq!(convert(repeated), json!([{"x": 1}, {"x": 1}]));
        let cycle = json!({"type": "object", "internalId": "2", "value": [
            ["self", {"type": "object", "internalId": "2"}],
            ["n", n(1)],
        ]});
        assert_eq!(convert(cycle), json!({"self": "[circular]", "n": 1}));
    }

    #[test]
    fn what_the_browser_did_not_serialize_is_marked() {
        let deep = json!({"type": "array", "value": [{"type": "object"}, {"type": "array"}]});
        let plain = plain(&deep, 100);
        assert_eq!(plain.value, json!(["[object]", "[array]"]));
        assert_eq!(plain.cut, Some(Cut::Depth));
    }

    #[test]
    fn a_node_budget_stops_exponential_repeats() {
        // Thirty levels of `[x, x]` is a billion leaves once written out.
        let mut remote = json!({"type": "array", "internalId": "0", "value": [n(1), n(1)]});
        for level in 1..30 {
            let id = level.to_string();
            let reference = json!({"type": "array", "internalId": (level - 1).to_string()});
            remote = json!({"type": "array", "internalId": id, "value": [remote, reference]});
        }
        let plain = plain(&remote, 10_000);
        assert_eq!(plain.cut, Some(Cut::Size));
    }
}
