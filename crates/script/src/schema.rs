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

const TASK_TYPES: &str = r#"  export type TaskTarget = string | { id: string } | { future_id: string };
  export type TaskWaitOptions = { now?: boolean; waitMs?: number; wait_ms?: number };
  export type PendingTask = { id: string; state: string; ready: false; reason?: string; hint?: string };
  export type TaskStatus = { id: string; tool: string; state: string; ready: boolean; collected: boolean; elapsed_ms: number; args: unknown; pid?: number; pgid?: number };
  export interface TaskHandle<O = unknown> {
    readonly id: string;
    status(): Promise<TaskStatus>;
    tail(lines?: number): Promise<string>;
    result(): Promise<O>;
    collect(): Promise<O>;
    collect(opts: TaskWaitOptions): Promise<O | PendingTask>;
    wait(): Promise<O>;
    wait(opts: TaskWaitOptions): Promise<O | PendingTask>;
    cancel(): Promise<{ id: string; cancelled: true; state: 'cancelled' }>;
  }
  export type BashResult = { exitCode: number; stdout: string; stderr: string; pid?: number; pgid?: number };
  export type BashServiceOptions = { timeoutMs?: number; timeout_ms?: number };
  export type BashJobOptions = BashServiceOptions & { computer?: string };
  type BackgroundBashOptions = BashJobOptions & { sudo?: false; background?: boolean; detach?: false; service?: boolean };
  export type BashOptions = BackgroundBashOptions | (BashJobOptions & { sudo?: boolean; background?: false; detach?: boolean; service?: false });
"#;

fn supports_background(op: &crate::Operation) -> bool {
    op.input_schema["x-bruh-background"] == true
}

// Matches bootstrap.js's normIdent.
fn normalized_member(name: &str) -> String {
    let mut alias = String::new();
    let mut separator = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$') {
            if alias.is_empty() && ch.is_ascii_digit() {
                alias.push('_');
            }
            alias.push(ch);
            separator = false;
        } else if !separator {
            alias.push('_');
            separator = true;
        }
    }
    alias
}

fn has_member(operations: &[&crate::Operation], op: &crate::Operation, member: &str) -> bool {
    op.mcp.is_none()
        && (op.input_schema["properties"]["action"]["enum"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == member))
            || operations.iter().any(|candidate| {
                candidate.mcp.is_none() && candidate.name == format!("{}.{member}", op.name)
            }))
}

/// Generate virtual module declarations from the unexpanded [`crate::Host::operations`]
/// catalog. Pass original operations, not synthetic action aliases: [`crate::Operation`]
/// carries no alias provenance, so every supplied name is treated as explicit.
/// Runtime discovery handles alias-expanded catalogs separately.
/// Operation output schemas describe the settled value, not a launch receipt. Absent output
/// schemas remain `unknown`; no payload is guessed from a name or example.
/// Explicit SDK answer bindings return strings; `Outputs` and `tools.call`
/// still describe the raw host values.
pub fn declarations(operations: &[crate::Operation]) -> String {
    let mut operations: Vec<_> = operations.iter().collect();
    operations.sort_by(|a, b| a.name.cmp(&b.name));
    let tasks = operations
        .iter()
        .any(|op| op.name == "tasks" && op.mcp.is_none());
    let bash = operations
        .iter()
        .find(|op| op.name == "bash" && op.mcp.is_none())
        .copied();
    let can_start = |op: &crate::Operation| {
        tasks && supports_background(op) && !has_member(&operations, op, "start")
    };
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
    out.push_str("  }\n");
    out.push_str(TASK_TYPES);
    out.push_str(if tasks {
        "  export type TaskReceipt<O = unknown> = TaskHandle<O> & { readonly future_id: string };\n"
    } else {
        "  export type TaskReceipt<O = unknown> = { readonly future_id: string };\n"
    });
    for (name, keys) in [
        (
            "BackgroundTools",
            operations
                .iter()
                .filter(|op| supports_background(op))
                .map(|op| quoted(&op.name))
                .collect::<Vec<_>>(),
        ),
        (
            "StartableTools",
            operations
                .iter()
                .filter(|op| can_start(op))
                .map(|op| quoted(&op.name))
                .collect::<Vec<_>>(),
        ),
    ] {
        let union = if keys.is_empty() {
            "never".into()
        } else {
            keys.join(" | ")
        };
        out.push_str(&format!("  type {name} = {union};\n"));
    }
    out.push_str(r#"  type ToolCall<I, O, Background extends boolean> = Background extends true ? {
    (args: I & { background: true }): Promise<TaskReceipt<O>>;
    (args: I & { background?: false }): Promise<O>;
    (args: I): Promise<O | TaskReceipt<O>>;
  } : (args: I) => Promise<O>;
  type NamedTool<N extends keyof Inputs> = ToolHandle<Inputs[N], Outputs[N], N extends StartableTools ? true : false, N extends BackgroundTools ? true : false>;
  export type ToolHandle<I = unknown, O = unknown, Start extends boolean = boolean, Background extends boolean = Start> = ToolCall<I, O, Background> & {
    readonly name: string;
    readonly path: string;
    readonly signature: string;
    readonly summary: string;
    describe(options?: { format?: "ts" | "schema" }): { name: string; description: string; catalog_revision: string; declaration?: string; input_schema?: unknown; output_schema?: unknown } | null;
    schema(): { name: string; description: string; catalog_revision: string; input_schema?: unknown; output_schema?: unknown } | null;
    invoke: ToolCall<I, O, Background>;
  } & (boolean extends Start ? { start?: (args: I) => Promise<TaskReceipt<O>> } : Start extends true ? { start(args: I): Promise<TaskReceipt<O>> } : {});
  export const tools: {
    call<N extends BackgroundTools>(name: N, args: Inputs[N] & { background: true }): Promise<TaskReceipt<Outputs[N]>>;
    call<N extends BackgroundTools>(name: N, args: Inputs[N] & { background?: false }): Promise<Outputs[N]>;
    call<N extends keyof Inputs>(name: N, args: Inputs[N]): Promise<N extends BackgroundTools ? Outputs[N] | TaskReceipt<Outputs[N]> : Outputs[N]>;
    get<N extends keyof Inputs>(name: N): NamedTool<N>;
    search(query?: string, options?: { limit?: number }): { results: ToolHandle[]; total: number; truncated: boolean } & Iterable<ToolHandle>;
    describe(name: string | ToolHandle<any, any>, options?: { format?: "ts" | "schema" }): { name: string; description: string; catalog_revision: string; declaration?: string; input_schema?: unknown; output_schema?: unknown } | null;
"#);
    for op in &operations {
        if op.name == "bash" && bash.is_some() || op.name == "tasks" && tasks {
            out.push_str(&format!("    {}: typeof {};\n", quoted(&op.name), op.name));
        } else if alias_name(&op.name)
            && !["call", "search", "describe", "get"].contains(&op.name.as_str())
        {
            out.push_str(&format!(
                "    {}: NamedTool<{}>;\n",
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
            let server_alias = normalized_member(server);
            if server_alias != *server
                && identifier(&server_alias)
                && ![
                    "search",
                    "servers",
                    "list",
                    "get",
                    "describe",
                    "__proto__",
                    "constructor",
                    "prototype",
                ]
                .contains(&server_alias.as_str())
                && mcp_servers
                    .keys()
                    .filter(|name| normalized_member(name) == server_alias)
                    .count()
                    == 1
            {
                out.push_str(&format!(
                    "    {}: typeof mcp[{}];\n",
                    quoted(&server_alias),
                    quoted(server)
                ));
            }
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
                        "        {}: NamedTool<{}>;\n",
                        quoted(&mcp.tool),
                        quoted(&op.name)
                    ));
                    let tool_alias = normalized_member(&mcp.tool);
                    if tool_alias != mcp.tool
                        && identifier(&tool_alias)
                        && !["__proto__", "constructor", "prototype"].contains(&tool_alias.as_str())
                        && server_ops
                            .iter()
                            .filter(|op| {
                                op.mcp
                                    .as_ref()
                                    .is_some_and(|mcp| normalized_member(&mcp.tool) == tool_alias)
                            })
                            .count()
                            == 1
                    {
                        out.push_str(&format!(
                            "        {}: NamedTool<{}>;\n",
                            quoted(&tool_alias),
                            quoted(&op.name)
                        ));
                    }
                }
            }
            out.push_str("      };\n    };\n");
        }
    }
    out.push_str("  };\n");
    if let Some(op) = bash {
        let receipt = if tasks {
            "TaskReceipt<BashResult>"
        } else {
            "{ future_id: string }"
        };
        out.push_str(&format!(r#"  export const bash: {{
    (command: string, opts?: BashJobOptions & {{ sudo?: boolean; background?: false; detach?: false }}): Promise<BashResult>;
    (command: string, opts: BashOptions & {{ background: true }}): Promise<{receipt}>;
    (command: string, opts: BashOptions & {{ detach: true }}): Promise<{{ pgid: number }}>;
    (command: string, opts: BashOptions): Promise<BashResult | {receipt} | {{ pgid: number }}>;
    (args: Inputs["bash"]): Promise<BashResult | {receipt} | {{ pgid: number }}>;
    (template: TemplateStringsArray, ...values: unknown[]): Promise<BashResult>;
    bg(command: string | (BackgroundBashOptions & {{ command: string }}), opts?: BackgroundBashOptions): Promise<{receipt}>;
"#));
        if can_start(op) {
            out.push_str("    start(command: string | (BashJobOptions & { command: string }), opts?: BashJobOptions): Promise<TaskReceipt<BashResult>>;\n");
        }
        if tasks
            && supports_background(op)
            && !has_member(&operations, op, "service")
            && op.input_schema["properties"]["service"]["type"] == "boolean"
        {
            out.push_str("    service(command: string | (BashServiceOptions & { command: string }), opts?: BashServiceOptions): Promise<TaskReceipt<BashResult>>;\n");
        }
        out.push_str("  };\n");
    }
    if tasks {
        out.push_str(r#"  export const tasks: {
    (args: Inputs["tasks"]): Promise<Outputs["tasks"]>;
    get<O>(target: TaskHandle<O>): TaskHandle<O>;
    get(target: TaskTarget): TaskHandle;
    handle<O>(target: TaskHandle<O>): TaskHandle<O>;
    handle(target: TaskTarget): TaskHandle;
    list(): Promise<(TaskHandle & TaskStatus)[]>;
    status(target: TaskTarget): Promise<TaskStatus>;
    collect<O = unknown>(target: TaskTarget & Partial<TaskHandle<O>>, opts?: TaskWaitOptions): Promise<O | PendingTask>;
    collect(target: TaskTarget & TaskWaitOptions, opts?: TaskWaitOptions): Promise<unknown>;
    wait: typeof tasks.collect;
    cancel(target: TaskTarget): ReturnType<TaskHandle['cancel']>;
    start<N extends BackgroundTools>(target: N, args: Inputs[N]): Promise<TaskReceipt<Outputs[N]>>;
    start<I, O>(target: ToolHandle<I, O, boolean, true>, args: I): Promise<TaskReceipt<O>>;
"#);
        if bash.is_some_and(supports_background) {
            out.push_str("    start(target: typeof bash, args: Inputs[\"bash\"]): Promise<TaskReceipt<BashResult>>;\n");
        }
        if operations
            .iter()
            .any(|op| op.name == "tasks" && has_member(&operations, op, "tail"))
        {
            out.push_str("    tail(args: { id: string; lines?: number }): Promise<string>;\n");
        }
        out.push_str("  };\n");
    }
    let mut namespaces = BTreeSet::from(["models", "context", "sessions", "agents", "self"]);
    for op in &operations {
        if op.mcp.is_none()
            && let Some((namespace, _)) = op.name.split_once('.')
            && crate::aliases::identifier(namespace)
            && !(namespace == "bash" && bash.is_some()
                || namespace == "tasks" && tasks
                || namespace == "mcp")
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
                let ty = match crate::discovery::sdk_return_type(&op.name) {
                    Some(output) => format!("(args: Inputs[{}]) => {output}", quoted(&op.name)),
                    None => format!("NamedTool<{}>", quoted(&op.name)),
                };
                out.push_str(&format!("    {}: {ty};\n", quoted(name)));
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
                .map(|p| if p.contains(" | ") { format!("({p})") } else { p })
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
            "x-bruh-background",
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
                    return if empty { "object".into() } else { "{…}".into() };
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
                    fields.push(format!("{name}{}: {ty}{end}", if optional { "?" } else { "" }));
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
                    if self.compact { "{}".into() } else { "Record<string, never>".into() }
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
            "call<N extends keyof Inputs>(name: N, args: Inputs[N]): Promise<N extends BackgroundTools ? Outputs[N] | TaskReceipt<Outputs[N]> : Outputs[N]>;"
        ));
    }

    fn task_operations() -> Vec<crate::Operation> {
        let mut ops = Vec::new();
        let mut bash = operation("bash");
        bash.input_schema = json!({"type":"object","x-bruh-background":true,"properties":{
            "command":{"type":"string"}, "service":{"type":"boolean"}, "background":{"type":"boolean"}
        }, "required":["command"], "additionalProperties":false});
        ops.push(bash);
        let mut tasks = operation("tasks");
        tasks.input_schema = json!({"type":"object","properties":{"action":{"enum":["tail"]}}});
        ops.push(tasks);
        let mut worker = operation("worker");
        worker.input_schema = json!({"type":"object","x-bruh-background":true,"properties":{
            "action":{"enum":["start"]}, "background":{"type":"boolean"}
        }});
        worker.output_schema = Some(json!({"type":"number"}));
        ops.push(worker);
        for (tool, background) in [("request--job", true), ("start", false)] {
            let mut op = operation(&format!("my--mcp.{tool}"));
            op.mcp = Some(bruh_core::execution::McpTool {
                server: "my--mcp".into(),
                tool: tool.into(),
            });
            op.input_schema = json!({"type":"object","x-bruh-background":background,"properties":{
                "background":{"type":"boolean"}, "name":{"type":"string"}
            }, "required":["name"], "additionalProperties":false});
            op.output_schema = Some(json!({"type":"number"}));
            ops.push(op);
        }
        ops
    }

    #[test]
    fn task_handles_and_normalized_aliases_are_declared() {
        let mut operations = task_operations();
        let sdk = declarations(&operations);
        operations.retain(|op| op.name != "tasks");
        let bare = declarations(&operations);
        assert!(bare.contains("type TaskReceipt<O = unknown> = { readonly future_id: string }"));
        for signature in [
            "BashJobOptions = BashServiceOptions & { computer?: string };",
            "opts?: BashJobOptions & { sudo?: boolean; background?: false;",
            "opts?: BashJobOptions): Promise<TaskReceipt<BashResult>>",
            "call<N extends BackgroundTools>(name: N, args: Inputs[N] & { background: true })",
            "invoke: ToolCall<I, O, Background>",
            "bg(command: string | (BackgroundBashOptions",
            "type BackgroundBashOptions = BashJobOptions & { sudo?: false;",
            "result(): Promise<O>",
            "tail(lines?: number): Promise<string>",
            "start(command: string | (BashJobOptions",
            "service(command: string | (BashServiceOptions",
            "tail(args: { id: string; lines?: number })",
            "my_mcp",
            "request_job",
        ] {
            assert!(sdk.contains(signature), "missing {signature} in {sdk}");
        }
        assert!(!sdk.contains("request__job"));
    }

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
        ops.extend(task_operations());
        let file = dir.join("bruh.d.ts");
        std::fs::write(&file, declarations(&ops)).unwrap();
        let client = dir.join("client.ts");
        std::fs::write(
            &client,
            r#"
import { bash, tasks, mcp, tools, models, agents, custom_namespace } from "bruh";
async function check() {
    const finite = await bash.start('exit 7', {timeoutMs: 200});
    const service = await bash.service({command: 'run-service'});
    // @ts-expect-error native elevation is foreground-only
    await bash.start('job', {sudo: true});
    // @ts-expect-error elevation is also unavailable on legacy launches
    await bash.bg('job', {sudo: true});
    // @ts-expect-error a background command cannot request elevation
    await bash('job', {sudo: true, background: true});
    const worker = tools.get('my--mcp.request--job');
    const raw = await tools.call('my--mcp.request--job', {name: 'job', background: true});
    const rawValue: number = await raw.result();
    const collision = tools.get('worker');
    const viaHelper: number = await (await tasks.start(collision, {action:'start'})).result();
    // @ts-expect-error the action occupies .start, not the SDK helper
    await collision.start({});
    // @ts-expect-error the receipt is not the eventual number
    raw.toFixed();
    const callable: number = await (await worker({name: 'job', background: true})).result();
    const invoked: number = await (await worker.invoke({name: 'job', background: true})).result();
    const inline: number = await worker({name: 'job'});
    const ordinary: number = await tools.call('my--mcp.request--job', {name: 'job', background: false});
    const dynamic = await worker({name: 'job', background: Math.random() > 0.5});
    const settled: number = typeof dynamic === 'number' ? dynamic : await dynamic.result();
    const exit: number = (await tasks.get(finite).result()).exitCode;
    const tail: string = await service.tail(2);
    const sameTail: string = await tasks.tail({id: service.id, lines: 2});
    const started: number = await (await mcp.my_mcp.tools.request_job.start({name: 'job'})).result();
    const byName: number = await (await tools.get('my--mcp.request--job').start({name: 'job'})).result();
    // @ts-expect-error a separator run collapses to one underscore
    await mcp.my__mcp.tools.request__job.start({name: 'job'});
    const direct: number = await mcp.my_mcp.tools.start({name: 'unrelated', background: true});
    // @ts-expect-error a tool argument named background does not grant SDK start
    await mcp.my_mcp.tools.start.start({name: 'unrelated'});
    // @ts-expect-error starting work still requires the tool's arguments
    await mcp.my_mcp.tools.request_job.start({});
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
