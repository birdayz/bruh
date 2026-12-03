//! Offline JSON Schema validation at execution capability boundaries.
//!
//! Supports the validator's standard dialects and assertions, including formats.
//! References are deliberately limited to acyclic document-local JSON pointers:
//! neither schema compilation nor validation may read files or use the network.
//! Limits apply before entering the recursive schema compiler/validator. They are
//! admission limits, not a claim that arbitrary schemas have constant-time cost.

use std::collections::HashSet;

use serde_json::Value;

const MAX_DEPTH: usize = 64;
const SCHEMA_NODES: usize = 16_384;
const INSTANCE_NODES: usize = 100_000;
const SCHEMA_BYTES: usize = 1024 * 1024;
const INSTANCE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub struct Validator(jsonschema::Validator);

impl Validator {
    /// Compile once for a published operation snapshot. Malformed or unsupported
    /// schemas fail closed rather than silently weakening the advertised contract.
    pub fn new(schema: &Value) -> Result<Self, String> {
        check_size(schema, "schema", SCHEMA_NODES, SCHEMA_BYTES)?;
        check_references(schema, schema, &mut HashSet::new(), 0, &mut 0)?;
        jsonschema::options()
            .with_retriever(Offline)
            .should_validate_formats(true)
            .with_pattern_options(jsonschema::PatternOptions::fancy_regex().backtrack_limit(10_000))
            .build(schema)
            .map(Self)
            .map_err(|error| {
                format!(
                    "invalid schema at {}: {}",
                    bounded(error.instance_path.as_str()),
                    bounded(&error.to_string())
                )
            })
    }

    pub fn validate(&self, instance: &Value) -> Result<(), String> {
        check_size(instance, "instance", INSTANCE_NODES, INSTANCE_BYTES)?;
        // Return the first error in the validator's deterministic traversal order;
        // do not enumerate potentially enormous sets of failing combinations.
        self.0.validate(instance).map_err(|error| {
            format!(
                "validation failed at {} (schema {}): {}",
                bounded(if error.instance_path.as_str().is_empty() {
                    "/"
                } else {
                    error.instance_path.as_str()
                }),
                bounded(error.schema_path.as_str()),
                bounded(&error.to_string())
            )
        })
    }
}

/// Convenience entry point for callers without a compiled snapshot.
pub fn validate(schema: &Value, instance: &Value) -> Result<(), String> {
    Validator::new(schema)?.validate(instance)
}

struct Offline;

impl jsonschema::Retrieve for Offline {
    fn retrieve(
        &self,
        _uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("external schema retrieval is disabled".into())
    }
}

fn bounded(message: &str) -> String {
    const LIMIT: usize = 1024;
    let mut chars = message.chars();
    let mut result: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

// Iterative, so hostile in-memory Values are rejected without recursively
// walking their full depth. Byte accounting includes string/key bytes and a
// conservative fixed overhead per value, rather than allocating serialized JSON.
fn check_size(
    value: &Value,
    label: &str,
    max_nodes: usize,
    max_bytes: usize,
) -> Result<(), String> {
    let mut pending = vec![(value, 0)];
    let mut nodes = 0usize;
    let mut bytes = 0usize;
    while let Some((value, depth)) = pending.pop() {
        nodes += 1;
        bytes = bytes.saturating_add(32);
        if depth > MAX_DEPTH {
            return Err(format!("{label} exceeds maximum depth {MAX_DEPTH}"));
        }
        match value {
            Value::String(text) => bytes = bytes.saturating_add(text.len()),
            Value::Object(object) => {
                if object.len() > max_nodes.saturating_sub(nodes) {
                    return Err(format!("{label} exceeds node limit {max_nodes}"));
                }
                for (key, value) in object {
                    bytes = bytes.saturating_add(key.len());
                    pending.push((value, depth + 1));
                }
            }
            Value::Array(array) => {
                if array.len() > max_nodes.saturating_sub(nodes) {
                    return Err(format!("{label} exceeds node limit {max_nodes}"));
                }
                pending.extend(array.iter().map(|value| (value, depth + 1)));
            }
            _ => {}
        }
        if nodes > max_nodes {
            return Err(format!("{label} exceeds node limit {max_nodes}"));
        }
        if bytes > max_bytes {
            return Err(format!("{label} exceeds size limit {max_bytes}"));
        }
    }
    Ok(())
}

// Walk only schema-valued keywords: `$ref` inside const/enum/default/examples
// is ordinary user data and must not be treated as a resource request.
fn check_references<'a>(
    root: &'a Value,
    schema: &'a Value,
    active: &mut HashSet<*const Value>,
    depth: usize,
    work: &mut usize,
) -> Result<(), String> {
    *work += 1;
    if depth > MAX_DEPTH || *work > SCHEMA_NODES {
        return Err("schema reference expansion exceeds resource limits".into());
    }
    if !active.insert(schema as *const Value) {
        return Err("cyclic schema references are not supported".into());
    }
    if let Some(object) = schema.as_object() {
        // Nested resource identifiers change the base used to resolve even a
        // fragment-only reference. Keep preflight and compiler resolution equal.
        if !std::ptr::eq(root, schema) && (object.contains_key("$id") || object.contains_key("id"))
        {
            return Err("nested schema resource identifiers are not supported".into());
        }
        for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
            if let Some(reference) = object.get(keyword) {
                let reference = reference
                    .as_str()
                    .ok_or_else(|| format!("{keyword} must be a string"))?;
                let pointer = reference
                    .strip_prefix('#')
                    .ok_or_else(|| "external schema references are disabled".to_string())?;
                if !pointer.is_empty() && !pointer.starts_with('/') {
                    return Err("schema references must be document-local JSON pointers".into());
                }
                // URI percent escapes would need decoding before pointer lookup.
                // Reject rather than resolving a different target than preflight.
                if pointer.contains('%') || keyword != "$ref" {
                    return Err("only plain document-local $ref JSON pointers are supported".into());
                }
                let target = root.pointer(pointer).ok_or_else(|| {
                    format!("unresolved schema reference: {}", bounded(reference))
                })?;
                check_references(root, target, active, depth + 1, work)?;
            }
        }
        for (keyword, value) in object {
            match keyword.as_str() {
                "properties" | "patternProperties" | "$defs" | "definitions"
                | "dependentSchemas" => {
                    if let Some(map) = value.as_object() {
                        for child in map.values() {
                            check_references(root, child, active, depth + 1, work)?;
                        }
                    }
                }
                "dependencies" => {
                    if let Some(map) = value.as_object() {
                        for child in map.values().filter(|child| !child.is_array()) {
                            check_references(root, child, active, depth + 1, work)?;
                        }
                    }
                }
                "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                    if let Some(array) = value.as_array() {
                        for child in array {
                            check_references(root, child, active, depth + 1, work)?;
                        }
                    }
                }
                "items" if value.is_array() => {
                    for child in value.as_array().expect("array checked") {
                        check_references(root, child, active, depth + 1, work)?;
                    }
                }
                "items"
                | "additionalItems"
                | "additionalProperties"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "contains"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else" => {
                    check_references(root, value, active, depth + 1, work)?;
                }
                _ => {}
            }
        }
    }
    active.remove(&(schema as *const Value));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numeric_and_string_refinements() {
        let schema = json!({"type":"object","properties":{
            "count":{"type":"integer","exclusiveMinimum":0,"maximum":10,"multipleOf":2},
            "name":{"type":"string","minLength":2,"maxLength":4,"pattern":"^[A-Z]+$"}
        },"required":["count","name"],"additionalProperties":false});
        let validator = Validator::new(&schema).unwrap();
        validator.validate(&json!({"count":4,"name":"AB"})).unwrap();
        for invalid in [
            json!({"count":0,"name":"AB"}),
            json!({"count":3,"name":"AB"}),
            json!({"count":12,"name":"AB"}),
            json!({"count":2.5,"name":"AB"}),
            json!({"count":2,"name":"a"}),
            json!({"count":2,"name":"ABCDE"}),
            json!({"count":2}),
            json!({"count":2,"name":"AB","extra":true}),
        ] {
            assert!(validator.validate(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn arrays_and_nested_closed_objects() {
        let schema = json!({"type":"array","minItems":1,"maxItems":2,"uniqueItems":true,
            "items":{"type":"object","properties":{"x":{"type":"boolean"}},"required":["x"],"additionalProperties":false}});
        validate(&schema, &json!([{"x":true}])).unwrap();
        for invalid in [
            json!([]),
            json!([{"x":true},{"x":true}]),
            json!([{"x":true,"y":0}]),
            json!([{"x":1}]),
        ] {
            assert!(validate(&schema, &invalid).is_err());
        }
    }

    #[test]
    fn unions_intersections_enum_const_and_not() {
        for (schema, good, bad) in [
            (
                json!({"anyOf":[{"type":"null"},{"type":"integer"}]}),
                json!(null),
                json!("1"),
            ),
            (
                json!({"oneOf":[{"type":"number"},{"type":"integer"}]}),
                json!(1.5),
                json!(1),
            ),
            (
                json!({"allOf":[{"minimum":1},{"maximum":3}]}),
                json!(2),
                json!(4),
            ),
            (json!({"enum":["a","b"]}), json!("a"), json!("c")),
            (json!({"const":{"x":1}}), json!({"x":1}), json!({"x":2})),
            (json!({"not":{"type":"string"}}), json!(2), json!("a")),
            (json!({"type":["string","null"]}), json!(null), json!(true)),
        ] {
            validate(&schema, &good).unwrap();
            assert!(validate(&schema, &bad).is_err());
        }
    }

    #[test]
    fn local_definitions_and_escaped_pointers() {
        for key in ["$defs", "definitions"] {
            let schema = json!({key:{"a/b~c":{"type":"integer","minimum":2}},"type":"array",
                "items":{"$ref":format!("#/{key}/a~1b~0c")}});
            validate(&schema, &json!([2, 3])).unwrap();
            assert!(validate(&schema, &json!([1])).is_err());
        }
    }

    #[test]
    fn conditionals_dependencies_and_formats() {
        let schema = json!({"if":{"required":["credit"]},"then":{"required":["billing"]},
            "dependentRequired":{"name":["email"]},"properties":{"email":{"type":"string","format":"email"}}});
        validate(&schema, &json!({"credit":true,"billing":"here"})).unwrap();
        for bad in [
            json!({"credit":true}),
            json!({"name":"A"}),
            json!({"email":"not email"}),
        ] {
            assert!(validate(&schema, &bad).is_err());
        }
    }

    #[test]
    fn malformed_schemas_fail_closed() {
        for schema in [
            json!(null),
            json!(42),
            json!({"type":"wat"}),
            json!({"required":"x"}),
            json!({"minimum":"zero"}),
            json!({"pattern":"["}),
            json!({"$ref":7}),
            json!({"$ref":"#/$defs/missing"}),
        ] {
            assert!(Validator::new(&schema).is_err(), "{schema}");
        }
        validate(&json!(true), &json!({"anything":true})).unwrap();
        assert!(validate(&json!(false), &json!(null)).is_err());
    }

    #[test]
    fn external_resources_are_never_retrieved() {
        for uri in [
            "https://127.0.0.1:9/schema",
            "file:///etc/passwd",
            "other.json",
            "urn:secret",
        ] {
            let schema = json!({"$ref":uri});
            assert!(Validator::new(&schema).unwrap_err().contains("external"));
            let unused = json!({"$defs":{"unused":schema}});
            assert!(Validator::new(&unused).is_err());
        }
        assert!(Validator::new(&json!({"$schema":"https://127.0.0.1:9/meta"})).is_err());
        validate(
            &json!({"const":{"$ref":"https://example.com"}}),
            &json!({"$ref":"https://example.com"}),
        )
        .unwrap();
    }

    #[test]
    fn cyclic_references_and_reference_depth_are_rejected() {
        for schema in [
            json!({"$ref":"#"}),
            json!({"$defs":{"a":{"$ref":"#/$defs/b"},"b":{"$ref":"#/$defs/a"}},"$ref":"#/$defs/a"}),
        ] {
            assert!(Validator::new(&schema).unwrap_err().contains("cyclic"));
        }
        let mut definitions = serde_json::Map::new();
        for n in 0..100 {
            definitions.insert(n.to_string(), json!({"$ref":format!("#/$defs/{}",n+1)}));
        }
        definitions.insert("100".into(), json!({"type":"null"}));
        assert!(Validator::new(&json!({"$defs":definitions,"$ref":"#/$defs/0"})).is_err());
    }

    #[test]
    fn resource_caps_apply_even_to_unconstrained_schemas() {
        let mut deep = json!(null);
        for _ in 0..100 {
            deep = json!([deep]);
        }
        assert!(validate(&json!(true), &deep).unwrap_err().contains("depth"));
        assert!(Validator::new(&deep).unwrap_err().contains("depth"));
        assert!(
            validate(&json!(true), &json!("x".repeat(INSTANCE_BYTES)))
                .unwrap_err()
                .contains("size")
        );
        assert!(
            Validator::new(&json!({"description":"x".repeat(SCHEMA_BYTES)}))
                .unwrap_err()
                .contains("size")
        );
        assert!(
            validate(
                &json!(true),
                &Value::Array(vec![Value::Null; INSTANCE_NODES + 1])
            )
            .unwrap_err()
            .contains("node")
        );
    }

    #[test]
    fn draft7_tuples_and_2020_evaluation_keywords() {
        let tuple = json!({"$schema":"http://json-schema.org/draft-07/schema#",
            "type":"array","items":[{"type":"string"},{"type":"integer"}],
            "additionalItems":false,"minItems":2});
        validate(&tuple, &json!(["a", 1])).unwrap();
        for bad in [json!(["a"]), json!(["a", 1, 2]), json!([1, "a"])] {
            assert!(validate(&tuple, &bad).is_err());
        }
        let object = json!({"$schema":"https://json-schema.org/draft/2020-12/schema",
            "allOf":[{"properties":{"x":{"type":"integer"}}}],"unevaluatedProperties":false});
        validate(&object, &json!({"x":1})).unwrap();
        assert!(validate(&object, &json!({"x":1,"y":2})).is_err());
        let array = json!({"type":"array","contains":{"const":1},"minContains":2,"maxContains":2});
        validate(&array, &json!([1, 2, 1])).unwrap();
        for bad in [json!([1]), json!([1, 1, 1])] {
            assert!(validate(&array, &bad).is_err());
        }
    }

    #[test]
    fn object_key_constraints_and_unicode_lengths() {
        let object = json!({"type":"object","minProperties":1,"maxProperties":2,
            "propertyNames":{"pattern":"^[a-z]+$"},"patternProperties":{"^x":{"type":"integer"}},
            "additionalProperties":{"type":"boolean"}});
        validate(&object, &json!({"x":1,"other":true})).unwrap();
        for bad in [
            json!({}),
            json!({"X":true}),
            json!({"x":false}),
            json!({"other":1}),
            json!({"a":true,"b":true,"c":true}),
        ] {
            assert!(validate(&object, &bad).is_err());
        }
        validate(
            &json!({"type":"string","minLength":1,"maxLength":1}),
            &json!("é"),
        )
        .unwrap();
    }

    #[test]
    fn unsupported_reference_forms_fail_closed() {
        for schema in [
            json!({"$ref":"#anchor","$anchor":"anchor"}),
            json!({"$ref":"#/%61","a":true}),
            json!({"$dynamicRef":"#"}),
            json!({"$recursiveRef":"#"}),
            json!({"$defs":{"x":{"$id":"other","$ref":"#"}}}),
        ] {
            assert!(Validator::new(&schema).is_err(), "{schema}");
        }
        // A root identifier does not change local JSON pointer resolution.
        validate(&json!({"$id":"https://example.com/schema","$defs":{"x":{"type":"integer"}},"$ref":"#/$defs/x"}),&json!(1)).unwrap();
    }

    #[test]
    fn diagnostic_strings_are_bounded_and_utf8_safe() {
        let message = validate(&json!({"type":"integer"}), &json!("é".repeat(10_000))).unwrap_err();
        assert!(message.chars().count() < 1200);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn errors_are_deterministic_and_point_to_instance() {
        let schema = json!({"properties":{"nested":{"type":"array","items":{"type":"integer"}}}});
        let value = json!({"nested":[1,"wrong"]});
        let first = validate(&schema, &value).unwrap_err();
        assert!(first.contains("/nested/1"), "{first}");
        assert_eq!(first, validate(&schema, &value).unwrap_err());
    }
}
