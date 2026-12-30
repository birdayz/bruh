//! What `tools.search` and `tools.describe` return. Both feed a model context,
//! so neither repeats schemas or descriptions an answer does not need.
use crate::{Operation, schema};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Declarations over this are widened to `unknown` with a pointer to the schemas.
pub(crate) const DECLARATION_BYTES: usize = 8 * 1024;
const SUMMARY_CHARS: usize = 160;

/// Alias name → (parent operation, action), as published by `Aliases`.
pub(crate) type Routes = BTreeMap<String, (String, String)>;

/// One catalog entry for the guest: everything search and describe may return,
/// computed once per execution.
pub(crate) fn catalog(
    operations: &[Operation],
    routes: &Routes,
    namespaces: &BTreeSet<String>,
) -> Vec<Value> {
    let tasks = operations
        .iter()
        .any(|op| op.name == "tasks" && op.mcp.is_none());
    let mut actions: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (parent, action) in routes.values() {
        actions.entry(parent).or_default().push(action);
    }
    operations
        .iter()
        .map(|operation| {
            let callee = operation_callee(operation, namespaces);
            let mut entry = json!({
                "name": operation.name,
                "callee": callee,
                "input_schema": operation.input_schema,
                "output_schema": operation.output_schema,
                "ts_in": schema::compact_type(&operation.input_schema, usize::MAX),
            });
            if let Some(mcp) = &operation.mcp {
                entry["mcp"] = json!({
                    "server": mcp.server,
                    "tool": mcp.tool,
                    "path": format!("mcp.{}.tools.{}", mcp.server, mcp.tool),
                });
            }
            if let Some((parent, action)) = routes.get(&operation.name) {
                let parent_op = operations.iter().find(|op| &op.name == parent);
                entry["alias"] = Value::Bool(true);
                entry["description"] = Value::String(format!(
                    "`{action}` action of `{parent}`; tools.describe({}) has the shared description.",
                    serde_json::to_string(parent).expect("strings serialize")
                ));
                entry["declaration"] = Value::String(alias_declaration(
                    operation,
                    parent_op,
                    action,
                    &callee,
                    tasks,
                ));
            } else {
                let own = actions.get(operation.name.as_str());
                entry["alias"] = Value::Bool(false);
                entry["description"] = Value::String(operation.description.clone());
                entry["summary"] = Value::String(summary(&operation.description));
                entry["signature"] = Value::String(search_signature(operation, &callee, tasks));
                entry["properties"] = json!(properties(&operation.input_schema));
                if own.is_some() {
                    // Every action, including any whose name cannot be an alias.
                    entry["actions"] = json!(action_names(&operation.input_schema));
                }
                entry["declaration"] = Value::String(declaration(operation, &callee, own, tasks));
                if operation.output_schema.is_some() || operation.input_schema["x-bruh-background"] == true {
                    for (field, depth) in [("ts_out", usize::MAX), ("ts_out1", 1)] {
                        entry[field] = Value::String(output_type(operation, tasks, |schema| {
                            schema::compact_type(schema, depth)
                        }));
                    }
                }
                entry["param_docs"] = param_docs(&operation.input_schema);
                if let Some((signature, declaration)) = native(operation) {
                    entry["signature"] = Value::String(signature.into());
                    entry["declaration"] = Value::String(declaration.into());
                }
            }
            entry
        })
        .collect()
}

/// The description's first sentence, whitespace collapsed, at most 160 characters.
pub(crate) fn summary(description: &str) -> String {
    let text = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = description
        .trim()
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut end = first.len();
    for (index, _) in first.match_indices(['.', '!', '?']) {
        let before = &first[..index];
        let open = before.matches('(').count() > before.matches(')').count();
        let word = before.rsplit([' ', '(']).next().unwrap_or_default();
        let abbreviation = ["e.g", "i.e", "etc", "vs", "cf"]
            .iter()
            .any(|known| word.eq_ignore_ascii_case(known));
        if first[index + 1..].starts_with(' ') && !open && !abbreviation {
            end = index + 1;
            break;
        }
    }
    let sentence = if first.is_empty() {
        &text
    } else {
        &first[..end]
    };
    if sentence.chars().count() <= SUMMARY_CHARS {
        return sentence.to_owned();
    }
    let mut cut: String = sentence.chars().take(SUMMARY_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// The script tool's pointer to tools callable only from script code. It
/// names script-native built-ins when built-ins are nested, MCP servers under
/// `mcp.<server>.tools.<tool>`, and remaining namespaces, never enumerating
/// large tool catalogs.
pub(crate) fn nested_pointer(operations: &[Operation]) -> String {
    if operations.is_empty() {
        return String::new();
    }
    let core_builtins = ["read", "write", "edit", "bash", "tasks"];
    let has_nested_core = operations
        .iter()
        .any(|op| op.mcp.is_none() && core_builtins.contains(&op.name.as_str()));
    let mcp_servers: BTreeSet<&str> = operations
        .iter()
        .filter_map(|op| op.mcp.as_ref().map(|m| m.server.as_str()))
        .collect();
    if !has_nested_core && mcp_servers.is_empty() {
        let namespaces: BTreeSet<&str> = operations
            .iter()
            .map(|op| op.name.split_once('.').map_or("", |(ns, _)| ns))
            .filter(|ns| !ns.is_empty())
            .collect();
        let importable = crate::sdk_namespaces(operations);
        let example = namespaces
            .iter()
            .find(|ns| importable.contains(**ns))
            .map(|ns| format!("tools.search('{ns}'), then tools.call(name, args)"))
            .unwrap_or_else(|| "tools.search(query), then tools.call(name, args)".into());
        let scope = if namespaces.is_empty() {
            format!("{} more tools", operations.len())
        } else {
            format!(
                "{} more tools, in {}",
                operations.len(),
                namespaces.into_iter().collect::<Vec<_>>().join(", ")
            )
        };
        return format!(
            "{scope}, are not direct tools: find them inside a script, e.g. {example}. \
             tools.describe(name) gives a tool's exact arguments and result."
        );
    }

    let mut sections = Vec::new();
    if has_nested_core {
        sections.push(
            "Script-only mode (`script` is your only direct tool): combine related reads, \
             searches, edits, commands and writes into one `script` call instead of separate \
             round trips, using `Promise.all` for independent work."
                .to_owned(),
        );
    }
    if let Some(edit) = operations
        .iter()
        .find(|op| op.mcp.is_none() && op.name == "edit")
    {
        sections.push(edit_line(edit));
    }
    if !mcp_servers.is_empty() {
        let mcp_count = operations.iter().filter(|op| op.mcp.is_some()).count();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for op in operations {
            if let Some(mcp) = &op.mcp {
                *counts.entry(mcp.server.as_str()).or_default() += 1;
            }
        }
        let names: Vec<String> = counts
            .iter()
            .map(|(server, n)| format!("{}({n})", js_name(server)))
            .collect();
        sections.push(format!(
            "MCP ({mcp_count} functions across {}): call `mcp.<server>.<function>(args)` \
             (a `-` in a name becomes `_`); describe('mcp.<server>') declares a server's functions.",
            names.join(", ")
        ));
    }
    let other_ops: Vec<&Operation> = operations
        .iter()
        .filter(|op| op.mcp.is_none() && !core_builtins.contains(&op.name.as_str()))
        .collect();
    if !other_ops.is_empty() {
        let mut groups: BTreeSet<&str> = BTreeSet::new();
        for op in &other_ops {
            let group = op
                .name
                .split_once('.')
                .map_or(op.name.as_str(), |(ns, _)| ns);
            if !group.is_empty() {
                groups.insert(group);
            }
        }
        let shown: Vec<&str> = groups.iter().copied().take(16).collect();
        sections.push(format!(
            "More SDK namespaces: {}.",
            shown.join(", ")
        ));
    }
    sections.join("\n\n")
}

/// `edit` as its strategy documents it (`tools.edit.strategy`): the summary,
/// and the patch forms when the strategy takes a `patch`.
fn edit_line(edit: &Operation) -> String {
    let mut line = format!("edit(): {}", summary(&edit.description));
    if edit.input_schema["properties"].get("patch").is_some() {
        line.push_str(
            " Also edit(path, patch) and edit(patch) for a Codex apply_patch body \
             (*** Begin Patch … *** End Patch, any number of files) or SEARCH/REPLACE blocks.",
        );
    }
    line
}

/// A name as a JavaScript property: the SDK's `_` alias for `-` and other
/// characters an identifier cannot hold.
fn js_name(name: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
            out.push(c);
            gap = false;
        } else if !gap {
            out.push('_');
            gap = true;
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

fn mcp_callee(server: &str, tool: &str) -> String {
    let server_part = if crate::aliases::identifier(server)
        && !["search", "servers", "list", "get", "describe"].contains(&server)
    {
        format!("mcp.{server}")
    } else {
        format!(
            "mcp[{}]",
            serde_json::to_string(server).expect("strings serialize")
        )
    };
    if crate::aliases::identifier(tool) {
        format!("{server_part}.tools.{tool}")
    } else {
        format!(
            "{server_part}.tools[{}]",
            serde_json::to_string(tool).expect("strings serialize")
        )
    }
}

fn operation_callee(operation: &Operation, namespaces: &BTreeSet<String>) -> String {
    if let Some(mcp) = &operation.mcp {
        return mcp_callee(&mcp.server, &mcp.tool);
    }
    callee(&operation.name, namespaces)
}

/// How the guest calls an operation, following the SDK bootstrap's bindings.
fn callee(name: &str, namespaces: &BTreeSet<String>) -> String {
    let reserved = [
        "call",
        "search",
        "describe",
        "__proto__",
        "constructor",
        "prototype",
    ];
    let identifier = |name: &str| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    };
    let quoted = serde_json::to_string(name).expect("strings serialize");
    let parts: Vec<&str> = name.split('.').collect();
    if let [namespace, member] = parts.as_slice()
        && namespaces.contains(*namespace)
        && *namespace != "tools"
        && identifier(member)
        && !["__proto__", "constructor", "prototype"].contains(member)
    {
        return format!("{namespace}.{member}");
    }
    if namespaces.contains(name) {
        return name.to_owned();
    }
    if identifier(name) && !reserved.contains(&name) {
        format!("tools.{name}")
    } else {
        format!("tools.call({quoted}, args)")
    }
}

fn signature(callee: &str, input: &str, output: &str) -> String {
    match callee.strip_suffix(", args)") {
        Some(call) => format!("{call}, args: {input}): {output}"),
        None => format!("{callee}(args: {input}): {output}"),
    }
}

/// Explicit SDK bindings consume the handoff instead of returning the raw tool
/// value. Action aliases and `tools.call` keep the operation's schemas.
pub(crate) fn sdk_return_type(callee: &str) -> Option<&'static str> {
    match callee {
        "agents.spawn" | "agents.ask" => Some("Promise<string>"),
        _ => None,
    }
}

/// A script-native binding that replaces a tool's call shape declares itself,
/// from a declaration written beside its code (`docs/specs/scripting.md#the-browser`):
/// its search signature and its declaration.
fn native(operation: &Operation) -> Option<(&'static str, &'static str)> {
    match operation.name.as_str() {
        "browser" if operation.mcp.is_none() => {
            Some((BROWSER_SIGNATURE, include_str!("browser.d.ts").trim_end()))
        }
        _ => None,
    }
}

const BROWSER_SIGNATURE: &str = "browser.navigate(url) · browser.readPage() · \
     browser.click(ref | {x, y}) · browser.type(ref, text) · browser.formFill({[ref]: value}) · \
     browser.eval(fn, arg?) · browser.text() · browser.screenshot() · browser.tab(i): \
     a Firefox page API; tools.describe('browser') declares it";

/// A search result's one-line call signature, at most this long.
pub(crate) const SIGNATURE_CHARS: usize = 400;

/// How to call an operation and what it returns, on one line: enough to call
/// it without a describe round trip. A long output type gives way first.
fn search_signature(operation: &Operation, callee: &str, tasks: bool) -> String {
    let input = schema::schema_type(&operation.input_schema);
    let sdk_output = sdk_return_type(callee);
    let output = sdk_output
        .map(str::to_owned)
        .unwrap_or_else(|| promise_type(operation, tasks));
    let full = signature(callee, &input, &output);
    let line = if full.chars().count() <= SIGNATURE_CHARS {
        full
    } else if sdk_output.is_some() {
        // These fixed return types are more useful than a clipped input shape.
        signature(callee, "unknown", &output)
    } else {
        signature(callee, &input, "Promise<…>")
    };
    let line = line.replace('\n', " ");
    if line.chars().count() <= SIGNATURE_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(SIGNATURE_CHARS - 1).collect();
    cut.push('…');
    cut
}

fn promise_type(operation: &Operation, tasks: bool) -> String {
    format!(
        "Promise<{}>",
        output_type(operation, tasks, schema::schema_type)
    )
}

fn output_type(
    operation: &Operation,
    tasks: bool,
    render: impl FnOnce(&Value) -> String,
) -> String {
    let output = operation
        .output_schema
        .as_ref()
        .map(render)
        .unwrap_or_else(|| "unknown".into());
    if operation.input_schema["x-bruh-background"] != true {
        output
    } else if tasks {
        format!("{output} | TaskReceipt<{output}>")
    } else {
        format!("{output} | {{ future_id: string }}")
    }
}

fn widened(callee: &str, name: &str, output: &str) -> String {
    format!(
        "{}\n// The declaration exceeds 8 KiB; tools.describe({}, {{ format: 'schema' }}) has the exact schemas.",
        signature(callee, "unknown", output),
        serde_json::to_string(name).expect("strings serialize")
    )
}

fn capped(declaration: String, callee: &str, name: &str, output: &str) -> String {
    if declaration.len() <= DECLARATION_BYTES {
        declaration
    } else {
        widened(callee, name, output)
    }
}

/// The signature, then for a parent with actions one compact line per action.
fn declaration(
    operation: &Operation,
    callee: &str,
    actions: Option<&Vec<&str>>,
    tasks: bool,
) -> String {
    let sdk_output = sdk_return_type(callee);
    let output = sdk_output
        .map(str::to_owned)
        .unwrap_or_else(|| promise_type(operation, tasks));
    let mut out = signature(
        callee,
        &schema::schema_type(&operation.input_schema),
        &output,
    );
    if let Some(actions) = actions {
        let attribution = attribute(&operation.input_schema);
        let namespace = callee.strip_prefix("tools.").unwrap_or(callee);
        out.push_str(&format!(
            "\n// Actions; each is also {namespace}.<action>(args) without `action`:"
        ));
        for action in action_names(&operation.input_schema) {
            let own: Vec<&str> = attribution
                .iter()
                .filter(|(_, owners)| owners.iter().any(|owner| owner == action))
                .map(|(property, _)| property.as_str())
                .collect();
            let callable = if actions.contains(&action) {
                ""
            } else {
                " (no alias)"
            };
            if own.is_empty() {
                out.push_str(&format!("\n//   {action}{callable}"));
            } else {
                out.push_str(&format!(
                    "\n//   {action}{callable}: {}",
                    narrowed_type(&operation.input_schema, &own)
                ));
            }
        }
        let shared = shared_properties(&operation.input_schema, &attribution);
        if !shared.is_empty() {
            out.push_str(&format!(
                "\n// Any action: {}",
                narrowed_type(&operation.input_schema, &shared)
            ));
        }
    }
    capped(
        out,
        callee,
        &operation.name,
        sdk_output.unwrap_or("Promise<unknown>"),
    )
}

/// An alias declares its own call only, narrowed to the arguments attributed to
/// its action plus the shared ones.
fn alias_declaration(
    operation: &Operation,
    parent: Option<&Operation>,
    action: &str,
    callee: &str,
    tasks: bool,
) -> String {
    let attribution = parent
        .map(|parent| attribute(&parent.input_schema))
        .unwrap_or_default();
    let mut keep: Vec<&str> = attribution
        .iter()
        .filter(|(_, owners)| owners.iter().any(|owner| owner == action))
        .map(|(property, _)| property.as_str())
        .collect();
    keep.extend(shared_properties(&operation.input_schema, &attribution));
    let all = properties(&operation.input_schema);
    let narrowed = !attribution.is_empty() && keep.len() < all.len();
    let input = if narrowed {
        narrowed_type(&operation.input_schema, &keep)
    } else {
        schema::schema_type(&operation.input_schema)
    };
    let mut out = signature(callee, &input, &promise_type(operation, tasks));
    if narrowed {
        out.push_str(&format!(
            "\n// Narrowed to `{action}` by property descriptions; tools.describe({}, {{ format: 'schema' }}) lists every accepted property.",
            serde_json::to_string(&operation.name).expect("strings serialize")
        ));
    }
    capped(out, callee, &operation.name, "Promise<unknown>")
}

/// Each documented input property's first sentence, for `describe` of one function.
fn param_docs(schema: &Value) -> Value {
    let mut docs = serde_json::Map::new();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            if let Some(text) = property.get("description").and_then(Value::as_str) {
                let line = summary(text);
                if !line.is_empty() {
                    docs.insert(name.clone(), Value::String(line));
                }
            }
        }
    }
    Value::Object(docs)
}

fn properties(schema: &Value) -> Vec<&str> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

fn action_names(schema: &Value) -> Vec<&str> {
    schema
        .pointer("/properties/action/enum")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Properties whose description opens by naming actions — "For click. …",
/// "For drag: …", "create/delete_snapshot: …" — belong to those actions. This
/// reads documentation the schema already carries; it narrows declarations,
/// never validation.
fn attribute(schema: &Value) -> BTreeMap<String, Vec<String>> {
    let actions: BTreeSet<&str> = action_names(schema).into_iter().collect();
    let mut owned = BTreeMap::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return owned;
    };
    for (name, property) in properties {
        if name == "action" {
            continue;
        }
        let Some(description) = property.get("description").and_then(Value::as_str) else {
            continue;
        };
        let lead = description.trim_start();
        let lead = lead
            .strip_prefix("For ")
            .or_else(|| lead.strip_prefix("for "))
            .unwrap_or(lead);
        let Some(end) = lead.find([':', '.', ';', '\n']) else {
            continue;
        };
        let clause = &lead[..end];
        if clause.len() > 120 {
            continue;
        }
        let tokens: Vec<&str> = clause
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|token| !token.is_empty() && !matches!(*token, "and" | "or"))
            .collect();
        if !tokens.is_empty() && tokens.iter().all(|token| actions.contains(token)) {
            owned.insert(
                name.clone(),
                tokens.into_iter().map(str::to_owned).collect(),
            );
        }
    }
    owned
}

fn shared_properties<'a>(
    schema: &'a Value,
    attribution: &BTreeMap<String, Vec<String>>,
) -> Vec<&'a str> {
    properties(schema)
        .into_iter()
        .filter(|name| *name != "action" && !attribution.contains_key(*name))
        .collect()
}

/// The object type of `keep` only, required-ness preserved.
fn narrowed_type(schema: &Value, keep: &[&str]) -> String {
    let mut narrowed = schema.clone();
    if let Some(properties) = narrowed
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        properties.retain(|name, _| keep.contains(&name.as_str()));
    }
    if let Some(required) = narrowed.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| name.as_str().is_some_and(|name| keep.contains(&name)));
    }
    if let Some(object) = narrowed.as_object_mut() {
        // Documentation, not shape: keeps the projection compact.
        object.remove("description");
        object.insert("additionalProperties".into(), Value::Bool(false));
    }
    schema::schema_type(&narrowed)
}

#[cfg(test)]
mod tests;
