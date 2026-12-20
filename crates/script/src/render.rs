//! How a script's returned value reads to the model when it is not a string.
//!
//! Indented JSON quotes every key and escapes every newline and quote inside
//! strings, so a returned `{ output }` of a 200-line command costs the model
//! the text plus an escape per line, on one unreadable line. This writes the
//! same value as YAML-like text instead: keys bare, nested values indented,
//! multi-line strings as `|` blocks with their lines verbatim. Strings that
//! would read as another type (`"42"`, `"true"`, `""`) or carry characters
//! that would change the structure keep their JSON quotes, so the text stays
//! unambiguous. It is for reading, not for parsing back.
use serde_json::Value;

/// The value as text: scalars as JSON, containers as indented lines.
pub fn value_text(value: &Value) -> String {
    let mut out = String::new();
    match value {
        Value::Object(map) if !map.is_empty() => write_map(&mut out, map, 0),
        Value::Array(items) if !items.is_empty() => write_list(&mut out, items, 0),
        scalar => out.push_str(&inline(scalar).unwrap_or_else(|| block_inline(scalar))),
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

fn write_map(out: &mut String, map: &serde_json::Map<String, Value>, indent: usize) {
    for (key, value) in map {
        push_indent(out, indent);
        out.push_str(&key_text(key));
        out.push(':');
        write_value(out, value, indent);
    }
}

fn write_list(out: &mut String, items: &[Value], indent: usize) {
    for item in items {
        push_indent(out, indent);
        out.push('-');
        match item {
            // A map's first entry shares the dash's line, the rest align with it.
            Value::Object(map) if !map.is_empty() => {
                let mut first = true;
                for (key, value) in map {
                    if first {
                        out.push(' ');
                        first = false;
                    } else {
                        push_indent(out, indent + 2);
                    }
                    out.push_str(&key_text(key));
                    out.push(':');
                    write_value(out, value, indent + 2);
                }
            }
            value => write_value(out, value, indent),
        }
    }
}

/// After `key:` or `-`: a scalar on the same line, a container or a
/// multi-line string on the following ones.
fn write_value(out: &mut String, value: &Value, indent: usize) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            out.push('\n');
            write_map(out, map, indent + 2);
        }
        Value::Array(items) if !items.is_empty() => {
            out.push('\n');
            write_list(out, items, indent + 2);
        }
        Value::String(text) if text.contains('\n') => {
            out.push_str(" |\n");
            for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
                if !line.is_empty() {
                    push_indent(out, indent + 2);
                    out.push_str(line);
                }
                out.push('\n');
            }
        }
        scalar => {
            out.push(' ');
            out.push_str(&inline(scalar).unwrap_or_else(|| block_inline(scalar)));
            out.push('\n');
        }
    }
}

/// A scalar on one line: bare when that cannot be misread, JSON otherwise.
fn inline(value: &Value) -> Option<String> {
    Some(match value {
        Value::String(text) if plain(text) => text.clone(),
        Value::Object(_) => "{}".into(),
        Value::Array(_) => "[]".into(),
        other => serde_json::to_string(other).ok()?,
    })
}

fn block_inline(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn key_text(key: &str) -> String {
    if plain(key) && !key.contains(':') {
        key.to_owned()
    } else {
        serde_json::to_string(key).unwrap_or_default()
    }
}

/// Whether a string can stand bare: not empty, no surrounding space, no
/// control characters, nothing that reads as a number, boolean or null, and
/// no leading character or `: `/` #` that would start other structure.
fn plain(text: &str) -> bool {
    let Some(first) = text.chars().next() else {
        return false;
    };
    if text.trim() != text || text.chars().any(char::is_control) {
        return false;
    }
    if "-?:,[]{}#&*!|>'\"%@`".contains(first) {
        return false;
    }
    if text.contains(": ") || text.contains(" #") || text.ends_with(':') {
        return false;
    }
    if matches!(text, "true" | "false" | "null" | "~" | "yes" | "no") {
        return false;
    }
    text.parse::<f64>().is_err()
}

fn push_indent(out: &mut String, indent: usize) {
    out.extend(std::iter::repeat_n(' ', indent));
}

#[cfg(test)]
mod tests {
    use super::value_text;
    use serde_json::json;

    #[test]
    fn a_command_result_reads_as_its_lines() {
        let value = json!({"ok": true, "exitCode": 0, "output": "a.rs\nb.rs\n"});
        assert_eq!(
            value_text(&value),
            "ok: true\nexitCode: 0\noutput: |\n  a.rs\n  b.rs"
        );
    }

    #[test]
    fn nesting_lists_and_maps_indent() {
        let value = json!({"files": [{"path": "src/lib.rs", "lines": 12}, "plain"], "empty": [], "none": null});
        assert_eq!(
            value_text(&value),
            "files:\n  - path: src/lib.rs\n    lines: 12\n  - plain\nempty: []\nnone: null"
        );
    }

    #[test]
    fn strings_that_would_read_as_something_else_stay_quoted() {
        let value = json!([
            "42",
            "true",
            "",
            " padded",
            "a: b",
            "- dash",
            "tab\there",
            "ok"
        ]);
        assert_eq!(
            value_text(&value),
            "- \"42\"\n- \"true\"\n- \"\"\n- \" padded\"\n- \"a: b\"\n- \"- dash\"\n- \"tab\\there\"\n- ok"
        );
    }

    #[test]
    fn scalars_and_empty_containers_are_json() {
        assert_eq!(value_text(&json!(3.5)), "3.5");
        assert_eq!(value_text(&json!(null)), "null");
        assert_eq!(value_text(&json!({})), "{}");
        assert_eq!(value_text(&json!([])), "[]");
    }

    #[test]
    fn blank_lines_inside_a_block_stay_blank() {
        let value = json!({"text": "one\n\nthree"});
        assert_eq!(value_text(&value), "text: |\n  one\n\n  three");
    }
}
