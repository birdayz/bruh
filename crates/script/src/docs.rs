//! A tool's documentation as script reads it: a JSDoc comment above each
//! TypeScript declaration (`docs/specs/tools.md#documentation-and-delivery`).
//! `describe()` and `search()` place what this renders; the pinned block in
//! the `script` description is rendered here, from the same catalog entries,
//! so both read the same.
use serde_json::{Value, json};

/// The comment that documents one function: `/** summary */` alone, or a block
/// with the body and `@example`s. Text cannot close the comment early.
pub(crate) fn jsdoc(summary: &str, body: &str, examples: &[String]) -> String {
    let mut lines: Vec<String> = summary.trim().lines().map(str::to_owned).collect();
    if !body.trim().is_empty() {
        lines.push(String::new());
        lines.extend(body.trim().lines().map(str::to_owned));
    }
    for example in examples {
        lines.push(String::new());
        lines.push("@example".into());
        lines.extend(example.trim().lines().map(str::to_owned));
    }
    comment(lines)
}

/// Lines as one comment: a single line inline, more as a block.
fn comment(lines: Vec<String>) -> String {
    let lines: Vec<String> = lines
        .into_iter()
        .map(|line| line.trim_end().replace("*/", "*\\/"))
        .collect();
    match lines.as_slice() {
        [] => String::new(),
        [one] => format!("/** {one} */"),
        _ => {
            let mut out = String::from("/**");
            for line in &lines {
                out.push_str("\n *");
                if !line.is_empty() {
                    out.push(' ');
                    out.push_str(line);
                }
            }
            out.push_str("\n */");
            out
        }
    }
}

/// A description-only tool's comment: its text as written, at most this long.
const DESCRIPTION_CHARS: usize = 2000;

/// The comment for a tool documented only by its description: its text
/// with the author's line breaks.
pub(crate) fn description_comment(description: &str) -> String {
    let text = clip(description.trim(), DESCRIPTION_CHARS);
    comment(text.lines().map(str::to_owned).collect())
}

/// The script functions of a tool with structured documentation and
/// bindings, for the guest catalog: path, signatures, one-line summary, the
/// full comment, and the text search matches.
pub(crate) fn bindings(doc: &bruh_core::tool::ToolDoc) -> Vec<Value> {
    doc.bindings
        .iter()
        .map(|binding| {
            let (summary, body, examples) = if binding.summary.is_empty() {
                (&doc.summary, &doc.body, &doc.examples)
            } else {
                (&binding.summary, &binding.body, &binding.examples)
            };
            json!({
                "path": binding.path,
                "sigs": binding.signatures,
                "summary": summary,
                "comment": jsdoc(summary, body, examples),
                "text": format!("{summary} {body}"),
            })
        })
        .collect()
}

/// The parameter list and return type scripts call a schema-declared
/// operation with, `full` or with long types clipped as listings show them.
pub(crate) fn schema_signature(entry: &Value, full: bool) -> String {
    const MAX_TYPE: usize = 600;
    let alias = entry["alias"].as_bool() == Some(true);
    let Some(input) = entry["ts_in"].as_str().filter(|_| !alias) else {
        let declaration = entry["declaration"]
            .as_str()
            .or_else(|| entry["signature"].as_str())
            .unwrap_or_default();
        let first = declaration.lines().next().unwrap_or_default();
        return match first.find('(') {
            Some(at) => first[at..].to_owned(),
            None => "(args: object): Promise<unknown>".into(),
        };
    };
    let callee = entry["callee"].as_str().unwrap_or_default();
    let output = match crate::discovery::sdk_return_type(callee) {
        Some(fixed) => fixed.to_owned(),
        None => {
            let out = if full {
                entry["ts_out"].as_str()
            } else {
                entry["ts_out1"].as_str()
            };
            format!("Promise<{}>", out.unwrap_or("unknown"))
        }
    };
    let output = if full {
        output
    } else {
        clip(&output, MAX_TYPE)
    };
    if input == "{}" {
        return format!("(): {output}");
    }
    let optional = if all_optional(input) { "?" } else { "" };
    let input = if full {
        input.to_owned()
    } else {
        clip(input, MAX_TYPE)
    };
    format!("(a{optional}: {input}): {output}")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

/// Whether every top-level property of a compact object type is optional.
fn all_optional(input: &str) -> bool {
    if !input.starts_with("{ ") {
        return false;
    }
    let bytes = input.as_bytes();
    let (mut depth, mut start, mut any) = (0i32, true, false);
    for i in 1..bytes.len().saturating_sub(1) {
        match bytes[i] {
            b'{' | b'[' | b'(' | b'<' => depth += 1,
            b'}' | b']' | b')' | b'>' => depth -= 1,
            b';' if depth == 0 => start = true,
            b':' if depth == 0 && start => {
                if bytes[i - 1] != b'?' {
                    return false;
                }
                any = true;
                start = false;
            }
            _ => {}
        }
    }
    any
}

/// One function as the pinned block and `describe()` declare it.
#[derive(Debug, Clone)]
pub(crate) struct Function {
    pub path: String,
    pub signatures: Vec<String>,
    pub summary: String,
    pub comment: String,
    /// `// a.key: …` lines for a schema-declared function.
    pub params: Vec<(String, String)>,
    /// A schema-declared function whose result has no declared type.
    pub untyped: bool,
}

/// Server members a tool name cannot shadow (`mcp.<server>.tools.<tool>`).
const SERVER_MEMBERS: [&str; 9] = [
    "name", "tools", "list", "describe", "search", "toJSON", "_ops", "then", "catch",
];

/// The bootstrap's `ident`: a property name usable after a dot.
fn ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !["__proto__", "constructor", "prototype"].contains(&name)
}

/// The bootstrap's `normIdent`: runs of other characters as one `_`.
fn norm_ident(name: &str) -> String {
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

/// A path segment as the SDK spells it (the bootstrap's `segment`).
fn segment(name: &str) -> String {
    if ident(name) {
        name.to_owned()
    } else if ident(&norm_ident(name)) {
        norm_ident(name)
    } else {
        format!(
            "[{}]",
            serde_json::to_string(name).expect("strings serialize")
        )
    }
}

/// Where a function came from in the guest catalog: its entry, and its
/// binding within that entry when the tool declares bindings.
pub(crate) type Origin = (usize, Option<usize>);

/// Every function in a guest catalog, in catalog order.
pub(crate) fn functions(catalog: &[Value]) -> Vec<(Origin, Function)> {
    let mut out = Vec::new();
    for (index, entry) in catalog.iter().enumerate() {
        if let Some(bindings) = entry["functions"].as_array() {
            for (at, binding) in bindings.iter().enumerate() {
                out.push((
                    (index, Some(at)),
                    Function {
                        path: binding["path"].as_str().unwrap_or_default().to_owned(),
                        signatures: binding["sigs"]
                            .as_array()
                            .map(|sigs| {
                                sigs.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        summary: binding["summary"].as_str().unwrap_or_default().to_owned(),
                        comment: binding["comment"].as_str().unwrap_or_default().to_owned(),
                        params: Vec::new(),
                        untyped: false,
                    },
                ));
            }
            continue;
        }
        let name = entry["name"].as_str().unwrap_or_default();
        let alias = entry["alias"].as_bool() == Some(true);
        if name == "browser" && entry.get("mcp").is_none() {
            continue;
        }
        let path = match entry.get("mcp") {
            Some(_) if alias => continue,
            Some(mcp) => {
                let server = mcp["server"].as_str().unwrap_or_default();
                let tool = mcp["tool"].as_str().unwrap_or_default();
                let base = format!("mcp.{}", segment(server));
                let base = if SERVER_MEMBERS.contains(&tool) {
                    format!("{base}.tools")
                } else {
                    base
                };
                let leaf = segment(tool);
                if leaf.starts_with('[') {
                    format!("{base}{leaf}")
                } else {
                    format!("{base}.{leaf}")
                }
            }
            None => name.to_owned(),
        };
        let params = entry["param_docs"]
            .as_object()
            .map(|docs| {
                docs.iter()
                    .filter_map(|(key, line)| Some((key.clone(), line.as_str()?.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        let callee = entry["callee"].as_str().unwrap_or_default();
        out.push((
            (index, None),
            Function {
                path,
                signatures: vec![schema_signature(entry, true)],
                summary: entry["summary"].as_str().unwrap_or_default().to_owned(),
                comment: entry["comment"].as_str().unwrap_or_default().to_owned(),
                params,
                untyped: !alias
                    && entry.get("ts_out").is_none()
                    && crate::discovery::sdk_return_type(callee).is_none(),
            },
        ));
    }
    out
}

/// Each function's full declaration, as `describe(path)` shows it, written
/// into the catalog entry the guest reads.
pub(crate) fn attach_declarations(catalog: &mut [Value]) {
    let all: Vec<(Origin, Function)> = functions(catalog);
    let plain: Vec<Function> = all.iter().map(|(_, function)| function.clone()).collect();
    for ((index, binding), function) in &all {
        let text = declarations(&[function], &plain);
        let target = match binding {
            Some(at) => &mut catalog[*index]["functions"][*at],
            None => &mut catalog[*index],
        };
        target["path"] = Value::String(function.path.clone());
        target["described"] = Value::String(text);
    }
}

fn parent_and_leaf(path: &str) -> (&str, &str) {
    match path.rfind('.') {
        Some(dot) => (&path[..dot], &path[dot + 1..]),
        None => ("", path),
    }
}

fn indented(text: &str, indent: &str) -> String {
    text.lines()
        .map(|line| format!("{indent}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One function in full: its comment, every overload, its parameters'
/// descriptions, and its members by summary. `declare` at the root.
fn declare(function: &Function, all: &[Function], indent: &str) -> Vec<String> {
    let (_, leaf) = parent_and_leaf(&function.path);
    let keyword = if indent.is_empty() {
        "declare function "
    } else {
        "function "
    };
    let mut lines = Vec::new();
    if !function.comment.is_empty() {
        lines.push(indented(&function.comment, indent));
    }
    for signature in &function.signatures {
        lines.push(format!("{indent}{keyword}{leaf}{signature};"));
    }
    for (key, line) in &function.params {
        lines.push(format!("{indent}// a.{key}: {line}"));
    }
    if function.untyped {
        lines.push(format!(
            "{indent}// The result has no declared type: return or log it once to see its shape."
        ));
    }
    let members: Vec<&Function> = all
        .iter()
        .filter(|other| parent_and_leaf(&other.path).0 == function.path)
        .collect();
    if !members.is_empty() {
        let inner = format!("{indent}  ");
        let keyword = if indent.is_empty() {
            "declare namespace"
        } else {
            "namespace"
        };
        lines.push(format!("{indent}{keyword} {leaf} {{"));
        for member in members {
            let (_, name) = parent_and_leaf(&member.path);
            if !member.summary.is_empty() {
                lines.push(format!(
                    "{inner}/** {} */",
                    member.summary.replace("*/", "*\\/")
                ));
            }
            for signature in &member.signatures {
                lines.push(format!("{inner}function {name}{signature};"));
            }
        }
        lines.push(format!("{indent}}}"));
    }
    lines
}

/// Functions in full, each namespace once around its consecutive members.
pub(crate) fn declarations(chosen: &[&Function], all: &[Function]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut open: Option<&str> = None;
    for function in chosen {
        let (parent, _) = parent_and_leaf(&function.path);
        if open != Some(parent) {
            if open.is_some_and(|open| !open.is_empty()) {
                out.push("}".into());
            }
            if !parent.is_empty() {
                out.push(format!("declare namespace {parent} {{"));
            }
            open = Some(parent);
        }
        let indent = if parent.is_empty() { "" } else { "  " };
        out.extend(declare(function, all, indent));
    }
    if open.is_some_and(|open| !open.is_empty()) {
        out.push("}".into());
    }
    out.join("\n")
}

/// The form a pin and a path are compared in: `mcp.x.tools.y` as `mcp.x.y`,
/// any character an identifier cannot hold as `_`.
fn normalized(path: &str) -> String {
    let path = path
        .trim()
        .trim_start_matches("bruh.")
        .trim_end_matches("()");
    let mut parts: Vec<String> = path
        .split('.')
        .map(|part| {
            part.trim_matches(|c| c == '[' || c == ']' || c == '"' || c == '\'')
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        })
        .collect();
    if parts.len() >= 3 && parts[0] == "mcp" && parts[2] == "tools" {
        parts.remove(2);
    }
    parts.join(".")
}

/// The pinned block: each pin's functions in pin order (a namespace pins
/// every function under it), declared in full, and the pins that matched
/// nothing.
pub(crate) fn pinned(catalog: &[Value], pins: &[String]) -> bruh_core::execution::Pinned {
    let all: Vec<Function> = functions(catalog).into_iter().map(|(_, f)| f).collect();
    let mut chosen: Vec<&Function> = Vec::new();
    let mut unknown = Vec::new();
    for pin in pins {
        let wanted = normalized(pin);
        let exact: Vec<&Function> = all
            .iter()
            .filter(|function| normalized(&function.path) == wanted)
            .collect();
        let matched = if exact.is_empty() {
            let prefix = format!("{wanted}.");
            all.iter()
                .filter(|function| normalized(&function.path).starts_with(&prefix))
                .collect()
        } else {
            exact
        };
        if matched.is_empty() {
            unknown.push(pin.clone());
        }
        for function in matched {
            if !chosen.iter().any(|seen| seen.path == function.path) {
                chosen.push(function);
            }
        }
    }
    if chosen.is_empty() {
        return bruh_core::execution::Pinned {
            text: String::new(),
            unknown,
        };
    }
    bruh_core::execution::Pinned {
        text: format!(
            "Pinned SDK functions (globals and `bruh` exports):\n{}",
            declarations(&chosen, &all)
        ),
        unknown,
    }
}

#[cfg(test)]
mod tests;
