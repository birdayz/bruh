//! Deterministic, conservative JSON Schema to TypeScript projection.
//!
//! Runtime validation is authoritative: TS cannot express numeric/string bounds,
//! exclusive unions, exact object types, or conditional/dependent constraints.
//! Unknown structural keywords, remote refs, cycles, and exhausted budgets widen
//! to `unknown`, never `any`. Local JSON Pointer refs are expanded; active cycles
//! widen only the recursive position. Object index signatures include declared
//! property types because TypeScript cannot exclude named keys from `string`.
//! No source names or documentation are interpolated as executable identifiers.

use serde_json::Value;
use std::collections::BTreeSet;

const MAX_DEPTH: usize = 48;
const MAX_NODES: usize = 4096;
const MAX_BYTES: usize = 262_144;

/// Render an input or output schema without accessing files or resolving URLs.
/// Unsupported schemas intentionally provide no static promise (`unknown`).
pub fn schema_type(schema: &Value) -> String {
    if !within_budget(schema) {
        return "unknown".into();
    }
    Renderer::new(schema, false, usize::MAX).render(schema, 0)
}

/// The same projection, printed for a model to read: identifier keys
/// unquoted, no parentheses around a union that needs none, no
/// `[key: string]: unknown` for an open object, and objects nested deeper
/// than `fold` shown as `{…}`. Used by `describe` and `search`.
pub fn compact_type(schema: &Value, fold: usize) -> String {
    if !within_budget(schema) {
        return "unknown".into();
    }
    Renderer::new(schema, true, fold).render(schema, 0)
}

fn identifier(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn within_budget(value: &Value) -> bool {
    let mut stack = vec![(value, 0)];
    let mut nodes = 0;
    let mut bytes = 0usize;
    while let Some((v, depth)) = stack.pop() {
        nodes += 1;
        if nodes > MAX_NODES || depth > MAX_DEPTH {
            return false;
        }
        match v {
            Value::String(s) => bytes = bytes.saturating_add(s.len()),
            Value::Array(a) => {
                if a.len() + stack.len() + nodes > MAX_NODES {
                    return false;
                }
                stack.extend(a.iter().map(|v| (v, depth + 1)));
            }
            Value::Object(o) => {
                if o.len() + stack.len() + nodes > MAX_NODES {
                    return false;
                }
                for (k, v) in o {
                    bytes = bytes.saturating_add(k.len());
                    stack.push((v, depth + 1));
                }
            }
            _ => {}
        }
        if bytes > MAX_BYTES {
            return false;
        }
    }
    true
}

fn quoted(s: &str) -> String {
    // Also escape JS line separators for consumers with older TS parsers.
    serde_json::to_string(s)
        .expect("strings serialize")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn combine(parts: Vec<String>, separator: &str, empty: &str) -> String {
    if parts.is_empty() {
        return empty.into();
    }
    if parts.len() == 1 {
        return parts[0].clone();
    }
    format!("({})", parts.join(separator))
}

/// Generate virtual module declarations from the unexpanded [`crate::Host::operations`]
/// catalog. Pass original operations, not synthetic action aliases: [`crate::Operation`]
/// carries no alias provenance, so every supplied name is treated as explicit.
/// Runtime discovery handles alias-expanded catalogs separately.
/// Operation output schemas describe the entire host return value. Absent output
/// schemas remain `unknown`; no payload is guessed from a name or example.
/// Explicit SDK answer bindings return strings; `Outputs` and `tools.call`
/// still describe the raw host values.
pub fn declarations(operations: &[crate::Operation]) -> String {
    let mut operations: Vec<_> = operations.iter().collect();
    operations.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = String::from(
        "declare module \"bruh\" {\n  export interface Operation { name: string; description: string; input_schema: unknown; output_schema?: unknown; }\n  export interface Inputs {\n",
    );
    for op in &operations {
        // Quoted JSON on a single comment line cannot terminate the comment.
        out.push_str(&format!(
            "    // {}\n    {}: {};\n",
            quoted(&op.description),
            quoted(&op.name),
            schema_type(&op.input_schema)
        ));
    }
    out.push_str("  }\n  export interface Outputs {\n");
    for op in &operations {
        let ty = op
            .output_schema
            .as_ref()
            .map(schema_type)
            .unwrap_or_else(|| "unknown".into());
        out.push_str(&format!("    {}: {ty};\n", quoted(&op.name)));
    }
    out.push_str("  }\n  export type ToolHandle<I = unknown, O = unknown> = ((args: I) => Promise<O>) & {\n    readonly name: string;\n    readonly path: string;\n    readonly signature: string;\n    readonly summary: string;\n    describe(options?: { format?: \"ts\" | \"schema\" }): { name: string; description: string; catalog_revision: string; declaration?: string; input_schema?: unknown; output_schema?: unknown } | null;\n    schema(): { name: string; description: string; catalog_revision: string; input_schema?: unknown; output_schema?: unknown } | null;\n    invoke(args: I): Promise<O>;\n  };\n  export const tools: {\n    call<N extends keyof Inputs>(name: N, args: Inputs[N]): Promise<Outputs[N]>;\n    get<N extends keyof Inputs>(name: N): ToolHandle<Inputs[N], Outputs[N]>;\n    search(query?: string, options?: { limit?: number }): { results: ToolHandle[]; total: number; truncated: boolean } & Iterable<ToolHandle>;\n    describe(name: string | ToolHandle<any, any>, options?: { format?: \"ts\" | \"schema\" }): { name: string; description: string; catalog_revision: string; declaration?: string; input_schema?: unknown; output_schema?: unknown } | null;\n");
    for op in &operations {
        if alias_name(&op.name) && !["call", "search", "describe"].contains(&op.name.as_str()) {
            out.push_str(&format!(
                "    {}: (args: Inputs[{}]) => Promise<Outputs[{}]>;\n",
                quoted(&op.name),
                quoted(&op.name),
                quoted(&op.name)
            ));
        }
    }
    out.push_str("  };\n");
    let mut mcp_servers: std::collections::BTreeMap<&str, Vec<&crate::Operation>> =
        std::collections::BTreeMap::new();
    for op in &operations {
        if let Some(mcp) = &op.mcp {
            mcp_servers.entry(mcp.server.as_str()).or_default().push(op);
        }
    }
    out.push_str("  export const mcp: {\n    search(query?: string, options?: { limit?: number }): ToolHandle[] & { results: ToolHandle[]; total: number; truncated: boolean };\n    servers(): { name: string; tools: Record<string, ToolHandle> }[];\n    list(): string[];\n");
    for (server, server_ops) in &mcp_servers {
        if ![
            "search",
            "servers",
            "list",
            "get",
            "describe",
            "__proto__",
            "constructor",
            "prototype",
        ]
        .contains(server)
        {
            out.push_str(&format!(
                "    {}: {{\n      readonly name: {};\n      search(query?: string, options?: {{ limit?: number }}): ToolHandle[] & {{ results: ToolHandle[]; total: number; truncated: boolean }};\n      readonly tools: {{\n",
                quoted(server),
                quoted(server)
            ));
            for op in server_ops {
                if let Some(mcp) = &op.mcp
                    && !["__proto__", "constructor", "prototype"].contains(&mcp.tool.as_str())
                {
                    out.push_str(&format!(
                        "        {}: ToolHandle<Inputs[{}], Outputs[{}]>;\n",
                        quoted(&mcp.tool),
                        quoted(&op.name),
                        quoted(&op.name)
                    ));
                }
            }
            out.push_str("      };\n    };\n");
        }
    }
    out.push_str("  };\n");
    let mut namespaces = BTreeSet::from(["models", "context", "sessions", "agents", "self"]);
    for op in &operations {
        if let Some((namespace, _)) = op.name.split_once('.')
            && crate::aliases::identifier(namespace)
        {
            namespaces.insert(namespace);
        }
    }
    for namespace in namespaces {
        out.push_str(&format!("  export const {namespace}: {{\n"));
        for op in &operations {
            if let Some(name) = op.name.strip_prefix(&format!("{namespace}."))
                && alias_name(name)
            {
                let output = crate::discovery::sdk_return_type(&op.name)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Promise<Outputs[{}]>", quoted(&op.name)));
                out.push_str(&format!(
                    "    {}: (args: Inputs[{}]) => {output};\n",
                    quoted(name),
                    quoted(&op.name)
                ));
            }
        }
        out.push_str("  };\n");
    }
    out.push_str("}\n");
    out
}

fn alias_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !["__proto__", "constructor", "prototype"].contains(&name)
}

struct Renderer<'a> {
    root: &'a Value,
    remaining: usize,
    bytes: usize,
    active: BTreeSet<String>,
    compact: bool,
    fold: usize,
    nesting: usize,
}

impl<'a> Renderer<'a> {
    fn new(root: &'a Value, compact: bool, fold: usize) -> Self {
        Renderer {
            root,
            remaining: MAX_NODES,
            bytes: MAX_BYTES,
            active: BTreeSet::new(),
            compact,
            fold,
            nesting: 0,
        }
    }

    fn combine(&self, parts: Vec<String>, separator: &str, empty: &str) -> String {
        if !self.compact {
            return combine(parts, separator, empty);
        }
        if parts.is_empty() {
            return empty.into();
        }
        let mut parts = parts;
        parts.dedup();
        if parts.len() == 1 {
            return parts.pop().expect("one part");
        }
        if separator == " & " {
            let wrapped: Vec<String> = parts
                .into_iter()
                .map(|p| {
                    if p.contains(" | ") {
                        format!("({p})")
                    } else {
                        p
                    }
                })
                .collect();
            return wrapped.join(separator);
        }
        parts.join(separator)
    }

    fn render(&mut self, schema: &Value, depth: usize) -> String {
        if depth > MAX_DEPTH || self.remaining == 0 {
            return "unknown".into();
        }
        self.remaining -= 1;
        match schema {
            Value::Bool(true) => return "unknown".into(),
            Value::Bool(false) => return "never".into(),
            _ => {}
        }
        let Some(o) = schema.as_object() else {
            return "unknown".into();
        };
        // Annotation and validation-only keywords do not change the TS shape.
        const SUPPORTED: &[&str] = &[
            "$schema",
            "$id",
            "$anchor",
            "$comment",
            "$defs",
            "definitions",
            "$ref",
            "title",
            "description",
            "default",
            "examples",
            "deprecated",
            "readOnly",
            "writeOnly",
            "type",
            "enum",
            "const",
            "allOf",
            "anyOf",
            "oneOf",
            "nullable",
            "properties",
            "required",
            "additionalProperties",
            "items",
            "prefixItems",
            "additionalItems",
            "minItems",
            "maxItems",
            "uniqueItems",
            "contains",
            "minContains",
            "maxContains",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
            "minLength",
            "maxLength",
            "pattern",
            "format",
            "minProperties",
            "maxProperties",
            "contentEncoding",
            "contentMediaType",
            "contentSchema",
        ];
        if o.keys().any(|k| !SUPPORTED.contains(&k.as_str())) {
            return "unknown".into();
        }
        let mut parts = Vec::new();
        if let Some(reference) = o.get("$ref") {
            let Some(reference) = reference.as_str() else {
                return "unknown".into();
            };
            if !(reference == "#" || reference.starts_with("#/")) {
                return "unknown".into();
            }
            if !self.active.insert(reference.into()) {
                return "unknown".into();
            }
            let resolved = self.root.pointer(&reference[1..]);
            let ty = match resolved {
                Some(v) => self.render(v, depth + 1),
                None => "unknown".into(),
            };
            self.active.remove(reference);
            parts.push(ty);
        }
        if let Some(v) = o.get("const") {
            parts.push(self.literal(v, depth + 1));
        }
        if let Some(v) = o.get("enum") {
            let Some(values) = v.as_array() else {
                return "unknown".into();
            };
            let types = values.iter().map(|v| self.literal(v, depth + 1)).collect();
            parts.push(self.combine(types, " | ", "never"));
        }
        for (key, separator, empty) in [
            ("allOf", " & ", "unknown"),
            ("anyOf", " | ", "never"),
            ("oneOf", " | ", "never"),
        ] {
            if let Some(v) = o.get(key) {
                let Some(values) = v.as_array() else {
                    return "unknown".into();
                };
                let types = values.iter().map(|v| self.render(v, depth + 1)).collect();
                parts.push(self.combine(types, separator, empty));
            }
        }
        // An enum or const already says the type; `("a" | "b") & string` only
        // repeats it.
        let literal = o.contains_key("enum") || o.contains_key("const");
        if let Some(v) = o.get("type").filter(|_| !(self.compact && literal)) {
            let types: Vec<&str> = match v {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) => {
                    let Some(types) = a.iter().map(Value::as_str).collect::<Option<Vec<_>>>()
                    else {
                        return "unknown".into();
                    };
                    types
                }
                _ => return "unknown".into(),
            };
            let mapped = types
                .iter()
                .map(|t| self.typed(t, schema, depth + 1))
                .collect();
            parts.push(self.combine(mapped, " | ", "never"));
        }
        let ty = self.combine(parts, " & ", "unknown");
        if o.get("nullable") == Some(&Value::Bool(true)) {
            if self.compact {
                return format!("{ty} | null");
            }
            format!("({ty} | null)")
        } else {
            ty
        }
    }

    fn typed(&mut self, ty: &str, schema: &Value, depth: usize) -> String {
        match ty {
            "null" => "null".into(),
            "boolean" => "boolean".into(),
            "integer" | "number" => "number".into(),
            "string" => "string".into(),
            "object" => {
                if self.compact && self.nesting >= self.fold {
                    let empty = schema
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_none_or(|p| p.is_empty());
                    return if empty {
                        "object".into()
                    } else {
                        "{…}".into()
                    };
                }
                self.nesting += 1;
                let ty = self.object(schema, depth);
                self.nesting -= 1;
                ty
            }
            "array" => self.array(schema, depth),
            _ => "unknown".into(),
        }
    }

    fn object(&mut self, schema: &Value, depth: usize) -> String {
        {
            {
                let mut fields = Vec::new();
                let mut index_types = BTreeSet::new();
                let required: BTreeSet<&str> = schema
                    .get("required")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let properties = schema.get("properties").and_then(Value::as_object);
                let mut keys: BTreeSet<&str> = properties
                    .into_iter()
                    .flat_map(|p| p.keys().map(String::as_str))
                    .collect();
                keys.extend(required.iter().copied());
                for key in keys {
                    if key.len() > self.bytes {
                        return "unknown".into();
                    }
                    self.bytes -= key.len();
                    let ty = match properties.and_then(|p| p.get(key)) {
                        Some(v) => self.render(v, depth + 1),
                        None => "unknown".into(),
                    };
                    let optional = !required.contains(key);
                    index_types.insert(ty.clone());
                    if optional {
                        index_types.insert("undefined".into());
                    }
                    let name = if self.compact && identifier(key) {
                        key.to_owned()
                    } else {
                        quoted(key)
                    };
                    let end = if self.compact { "" } else { ";" };
                    fields.push(format!(
                        "{name}{}: {ty}{end}",
                        if optional { "?" } else { "" }
                    ));
                }
                match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => {}
                    Some(v) if self.compact => {
                        let ty = self.render(v, depth + 1);
                        if fields.is_empty() {
                            return format!("Record<string, {ty}>");
                        }
                        if ty != "unknown" {
                            fields.push(format!("[key: string]: {ty}"));
                        }
                    }
                    Some(v) => {
                        index_types.insert(self.render(v, depth + 1));
                        fields.push(format!(
                            "[key: string]: {};",
                            combine(index_types.into_iter().collect(), " | ", "unknown")
                        ));
                    }
                    None if self.compact => {}
                    None => fields.push("[key: string]: unknown;".into()),
                }
                if fields.is_empty() {
                    if self.compact {
                        "{}".into()
                    } else {
                        "Record<string, never>".into()
                    }
                } else if self.compact {
                    format!("{{ {} }}", fields.join("; "))
                } else {
                    format!("{{ {} }}", fields.join(" "))
                }
            }
        }
    }

    fn array(&mut self, schema: &Value, depth: usize) -> String {
        {
            {
                let tuple = schema
                    .get("prefixItems")
                    .and_then(Value::as_array)
                    .or_else(|| schema.get("items").and_then(Value::as_array));
                if let Some(tuple) = tuple {
                    let min = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0);
                    let max = schema
                        .get("maxItems")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX);
                    if min > max {
                        return "never".into();
                    }
                    let mut fields = Vec::new();
                    for (i, v) in tuple
                        .iter()
                        .enumerate()
                        .take(max.min(usize::MAX as u64) as usize)
                    {
                        let ty = self.render(v, depth + 1);
                        fields.push(if (i as u64) < min {
                            ty
                        } else {
                            format!("({ty})?")
                        });
                    }
                    let rest = if schema.get("prefixItems").is_some() {
                        schema.get("items")
                    } else {
                        schema.get("additionalItems")
                    };
                    if max > tuple.len() as u64 && rest != Some(&Value::Bool(false)) {
                        let ty = rest
                            .map(|v| self.render(v, depth + 1))
                            .unwrap_or_else(|| "unknown".into());
                        fields.push(format!("...({ty})[]"));
                    } else if min > fields.len() as u64 {
                        return "never".into();
                    }
                    format!("[{}]", fields.join(", "))
                } else {
                    let ty = schema
                        .get("items")
                        .map(|v| self.render(v, depth + 1))
                        .unwrap_or_else(|| "unknown".into());
                    if self.compact && !ty.contains(['|', '&', ' ']) {
                        format!("{ty}[]")
                    } else {
                        format!("Array<{ty}>")
                    }
                }
            }
        }
    }

    fn literal(&mut self, v: &Value, depth: usize) -> String {
        if depth > MAX_DEPTH || self.remaining == 0 {
            return "unknown".into();
        }
        self.remaining -= 1;
        match v {
            Value::Null => "null".into(),
            Value::Bool(v) => v.to_string(),
            Value::Number(v) => v.to_string(),
            Value::String(v) => {
                if v.len() > self.bytes {
                    return "unknown".into();
                }
                self.bytes -= v.len();
                quoted(v)
            }
            Value::Array(a) => format!(
                "[{}]",
                a.iter()
                    .map(|v| self.literal(v, depth + 1))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Object(o) => {
                let size: usize = o.keys().map(String::len).sum();
                if size > self.bytes {
                    return "unknown".into();
                }
                self.bytes -= size;
                let mut keys: Vec<_> = o.keys().collect();
                keys.sort();
                format!(
                    "{{ {} }}",
                    keys.into_iter()
                        .map(|k| format!("{}: {};", quoted(k), self.literal(&o[k], depth + 1)))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn primitives_boolean_schemas_and_nullable() {
        for (schema, expected) in [
            (json!(true), "unknown"),
            (json!(false), "never"),
            (json!({"type":"integer"}), "number"),
            (json!({"type":"boolean"}), "boolean"),
            (json!({"type":["string","null"]}), "(string | null)"),
            (json!({"type":"string","nullable":true}), "(string | null)"),
        ] {
            assert_eq!(schema_type(&schema), expected);
        }
    }

    #[test]
    fn enums_constants_and_compositions() {
        assert_eq!(
            schema_type(&json!({"enum":["x",2,null]})),
            "(\"x\" | 2 | null)"
        );
        assert_eq!(
            schema_type(&json!({"const":{"x":[true,"y"]}})),
            "{ \"x\": [true, \"y\"]; }"
        );
        assert_eq!(
            schema_type(&json!({"anyOf":[{"type":"string"},{"type":"number"}]})),
            "(string | number)"
        );
        assert_eq!(
            schema_type(&json!({"oneOf":[{"const":1},{"const":2}]})),
            "(1 | 2)"
        );
        assert_eq!(
            schema_type(&json!({"allOf":[{"type":"string"},{"enum":["x"]}]})),
            "(string & \"x\")"
        );
    }

    #[test]
    fn objects_required_open_closed_and_typed_additional_properties() {
        let schema = json!({"type":"object","properties":{"z":{"type":"number"},"a":{"type":"string"}},"required":["a"],"additionalProperties":false});
        assert_eq!(schema_type(&schema), "{ \"a\": string; \"z\"?: number; }");
        assert_eq!(
            schema_type(&json!({"type":"object","additionalProperties":false})),
            "Record<string, never>"
        );
        assert_eq!(
            schema_type(&json!({"type":"object"})),
            "{ [key: string]: unknown; }"
        );
        assert_eq!(
            schema_type(&json!({"type":"object","required":["missing"]})),
            "{ \"missing\": unknown; [key: string]: unknown; }"
        );
        assert_eq!(
            schema_type(
                &json!({"type":"object","properties":{"x":{"type":"string"}},"additionalProperties":{"type":"number"}})
            ),
            "{ \"x\"?: string; [key: string]: (number | string | undefined); }"
        );
    }

    #[test]
    fn arrays_and_both_tuple_dialects() {
        assert_eq!(
            schema_type(&json!({"type":"array","items":{"type":"string"}})),
            "Array<string>"
        );
        for schema in [
            json!({"type":"array","items":[{"type":"string"},{"type":"number"}],"minItems":1,"additionalItems":false}),
            json!({"type":"array","prefixItems":[{"type":"string"},{"type":"number"}],"minItems":1,"items":false}),
        ] {
            assert_eq!(schema_type(&schema), "[string, (number)?]");
        }
        assert_eq!(
            schema_type(
                &json!({"type":"array","prefixItems":[{"type":"string"}],"items":{"type":"number"}})
            ),
            "[(string)?, ...(number)[]]"
        );
        assert_eq!(
            schema_type(&json!({"type":"array","prefixItems":[],"items":false,"minItems":1})),
            "never"
        );
    }

    #[test]
    fn local_references_pointer_escapes_and_cycles() {
        assert_eq!(
            schema_type(&json!({"$defs":{"a/b~c":{"type":"string"}},"$ref":"#/$defs/a~1b~0c"})),
            "string"
        );
        assert_eq!(
            schema_type(&json!({"definitions":{"x":{"type":"number"}},"$ref":"#/definitions/x"})),
            "number"
        );
        assert_eq!(schema_type(&json!({"$ref":"#"})), "unknown");
        let recursive = json!({"$defs":{"node":{"type":"object","properties":{"next":{"$ref":"#/$defs/node"}},"additionalProperties":false}},"$ref":"#/$defs/node"});
        assert_eq!(schema_type(&recursive), "{ \"next\"?: unknown; }");
        for reference in ["https://example.org/schema", "#anchor", "#/missing"] {
            assert_eq!(schema_type(&json!({"$ref":reference})), "unknown");
        }
    }

    #[test]
    fn unsupported_and_untyped_schemas_remain_unknown() {
        for schema in [
            json!({"if":{},"then":{},"type":"string"}),
            json!({"not":{"type":"string"}}),
            json!({"type":"object","patternProperties":{}}),
            json!({"type":"object","unevaluatedProperties":false}),
            json!({"properties":{"x":{"type":"string"}}}),
            json!(17),
        ] {
            assert_eq!(schema_type(&schema), "unknown");
        }
        assert_eq!(
            schema_type(&json!({"type":"string","pattern":"^x","minLength":1})),
            "string"
        );
    }

    #[test]
    fn resource_budgets_are_conservative() {
        let mut deep = json!({"type":"string"});
        for _ in 0..100 {
            deep = json!({"type":"array","items":deep});
        }
        assert_eq!(schema_type(&deep), "unknown");
        assert_eq!(
            schema_type(&json!({"enum":vec![0; MAX_NODES+1]})),
            "unknown"
        );
        assert_eq!(
            schema_type(&json!({"const":"x".repeat(MAX_BYTES+1)})),
            "unknown"
        );
    }

    fn operation(name: &str) -> crate::Operation {
        crate::Operation {
            name: name.into(),
            description: "*/\nexport const evil: any; //\u{2028}".into(),
            input_schema: json!({"type":"object","properties":{"\"\n}; evil": {"type":"string"}},"additionalProperties":false}),
            output_schema: None,
            mcp: None,
        }
    }

    #[test]
    fn deterministic_catalog_metadata_and_no_name_specific_payloads() {
        let a = operation("a-server/tool");
        let mut b = operation("bash");
        b.output_schema = Some(json!({"const":"done"}));
        assert_eq!(
            declarations(&[a.clone(), b.clone()]),
            declarations(&[b.clone(), a.clone()])
        );
        let before = declarations(&[b.clone()]);
        b.input_schema = json!({"type":"number"});
        assert_ne!(before, declarations(&[b.clone()]));
        b.description.push('!');
        assert_ne!(before, declarations(&[b]));
        let text = declarations(&[a, operation("call")]);
        assert!(text.contains("\"a-server/tool\": unknown;"));
        assert!(!text.contains("\"call\": (args:"));
        assert!(!text.contains("\nexport const evil"));
    }

    #[test]
    fn sdk_agent_answers_do_not_change_raw_tool_output_types() {
        let mut spawn = operation("agents.spawn");
        spawn.output_schema = Some(json!({
            "type": "object",
            "properties": {"created": {"type": "string"}, "handoff": {"type": "integer"}},
            "required": ["created"],
            "additionalProperties": false
        }));
        let mut ask = operation("agents.ask");
        ask.output_schema = Some(json!({
            "type": "object",
            "properties": {"handoff": {"type": "integer"}, "request": {"type": "integer"}},
            "required": ["handoff", "request"],
            "additionalProperties": false
        }));
        let text = declarations(&[spawn, ask]);
        for name in ["spawn", "ask"] {
            assert!(
                text.contains(&format!(
                    "\"{name}\": (args: Inputs[\"agents.{name}\"]) => Promise<string>;"
                )),
                "{text}"
            );
        }
        assert!(
            text.contains("\"agents.spawn\": { \"created\": string; \"handoff\"?: number; };"),
            "{text}"
        );
        assert!(
            text.contains("\"agents.ask\": { \"handoff\": number; \"request\": number; };"),
            "{text}"
        );
        assert!(text.contains(
            "call<N extends keyof Inputs>(name: N, args: Inputs[N]): Promise<Outputs[N]>;"
        ));
    }

    /// Explicit offline integration check; no compiler dependency for cargo test.
    #[test]
    #[ignore = "requires locally installed TypeScript tsc; run explicitly offline"]
    fn generated_declarations_compile_with_tsc() {
        let dir = std::env::temp_dir().join(format!("bruh-schema-tsc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ops = vec![
            operation("call"),
            operation("a-server/tool\"\n"),
            operation("models.search"),
            operation("custom_namespace.send"),
            operation("__proto__"),
        ];
        for (i, schema) in [json!({"type":"array","prefixItems":[{"type":"string"}],"items":{"type":"number"}}),json!({"type":"object","properties":{"x":{"type":"string"}},"additionalProperties":{"type":"number"}}),json!({"const":{"x":[1,true]}})].into_iter().enumerate() {
            let mut op = operation(&format!("case{i}"));
            op.input_schema = schema;
            ops.push(op);
        }
        let mut typed = operation("typed");
        typed.input_schema = json!({"type":"object","properties":{"name":{"type":"string"},"mode":{"enum":["a","b"]}},"required":["name"],"additionalProperties":false});
        typed.output_schema = Some(
            json!({"type":"object","properties":{"value":{"type":"number"}},"required":["value"],"additionalProperties":false}),
        );
        ops.push(typed);
        for name in ["agents.spawn", "agents.ask"] {
            let mut op = operation(name);
            op.input_schema = json!({"type":"object","properties":{"name":{"type":"string"},"task":{"type":"string"},"message":{"type":"string"}},"required":["name"],"additionalProperties":false});
            op.output_schema = Some(
                json!({"type":"object","properties":{"created":{"type":"string"},"handoff":{"type":"integer"}},"required":["created"],"additionalProperties":false}),
            );
            ops.push(op);
        }
        let file = dir.join("bruh.d.ts");
        std::fs::write(&file, declarations(&ops)).unwrap();
        let client = dir.join("client.ts");
        std::fs::write(
            &client,
            r#"
import { tools, models, agents, custom_namespace } from "bruh";
async function check() {
    const work: Promise<string> = agents.spawn({name: "worker", task: "Work."});
    const answer: string = await work;
    const together: string[] = await Promise.all([work, work.then(value => value)]);
    const recovered: string = await work.catch(error => String(error)).finally(() => {});
    const again: string = await agents.ask({name: "worker", message: "Again."});
    const receipt = await tools.call("agents.spawn", {name: "raw"});
    const created: string = receipt.created;
    // @ts-expect-error raw tools.call returns its receipt, not the SDK answer
    const rawAnswer: string = receipt;
    // @ts-expect-error the SDK answer does not expose internal handoff tickets
    answer.handoff;
    const result = await tools.typed({name: "valid", mode: "a"});
    const n: number = result.value;
    // @ts-expect-error required property
    await tools.typed({});
    // @ts-expect-error closed object excess property
    await tools.typed({name: "valid", extra: 1});
    // @ts-expect-error enum member
    await tools.call("typed", {name: "valid", mode: "c"});
    // @ts-expect-error wrong structured output type
    const s: string = result.value;
    const opaque = await tools.call("call", {});
    // @ts-expect-error absent output schema is unknown, not invented data
    opaque.data;
    // @ts-expect-error reserved helper is not overwritten by operation
    await tools.call({});
    await models.search({});
    await custom_namespace.send({});
}
"#,
        )
        .unwrap();
        let output = std::process::Command::new("tsc")
            .args([
                "--noEmit",
                "--strict",
                "--skipLibCheck",
                "false",
                "--lib",
                "es2020",
            ])
            .arg(&file)
            .arg(&client)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
