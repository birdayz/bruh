use super::*;
use crate::{Host, Limits, Operation, execute};
use bruh_core::execution::{Coordinator, McpTool};
use bruh_core::tool::ToolDef;
use std::sync::Arc;

fn operation(definition: ToolDef) -> Operation {
    Operation {
        name: definition.name,
        description: definition.description,
        input_schema: definition.parameters,
        output_schema: None,
        mcp: None,
        doc: definition.doc,
    }
}

fn set_light() -> Operation {
    Operation {
        name: "zigbee.set_light".into(),
        description: "Set a Zigbee light's state. Brightness is 0-254.".into(),
        input_schema: json!({"type": "object", "properties": {
            "device": {"type": "string", "description": "Light name or IEEE address."},
            "on": {"type": "boolean"}
        }, "required": ["device"]}),
        output_schema: None,
        mcp: Some(McpTool {
            server: "zigbee".into(),
            tool: "set_light".into(),
        }),
        doc: None,
    }
}

/// The real built-ins' definitions, documentation included, and one MCP tool.
fn operations() -> Vec<Operation> {
    vec![
        operation(bruh_core::tools::Read.definition()),
        operation(bruh_core::tools::Write::default().definition()),
        operation(bruh_core::tools::Edit::default().definition()),
        operation(bruh_core::tools::Bash::default().definition()),
        operation(bruh_core::tools::TasksTool(bruh_core::task::Tasks::new()).definition()),
        set_light(),
    ]
}

struct Catalog(Vec<Operation>);
#[async_trait::async_trait]
impl Host for Catalog {
    fn operations(&self) -> Vec<Operation> {
        self.0.clone()
    }
    async fn call(&self, name: &str, _: Value) -> Result<Value, String> {
        Ok(json!({ "called": name }))
    }
}

async fn guest(source: &str) -> String {
    let value = execute(source, Arc::new(Catalog(operations())), Limits::default())
        .await
        .unwrap()
        .value;
    value.as_str().expect("a string").to_owned()
}

fn pinned(pins: &[&str]) -> bruh_core::execution::Pinned {
    let pins: Vec<String> = pins.iter().map(|pin| (*pin).to_owned()).collect();
    crate::TypeScriptEngine::default().describe_pinned(&operations(), &pins)
}

#[test]
fn a_comment_is_one_line_or_a_block_and_never_closes_early() {
    assert_eq!(jsdoc("Stop a task.", "", &[]), "/** Stop a task. */");
    assert_eq!(
        jsdoc(
            "Replace text.",
            "Throws on a miss.\nAll or none.",
            &["await edit('a', 'b', 'c');".into()]
        ),
        "/**\n * Replace text.\n *\n * Throws on a miss.\n * All or none.\n *\n * @example\n * await edit('a', 'b', 'c');\n */"
    );
    assert_eq!(jsdoc("a */ b", "", &[]), "/** a *\\/ b */");
    assert_eq!(
        description_comment("One.\nTwo."),
        "/**\n * One.\n * Two.\n */"
    );
}

#[test]
fn bindings_declare_their_signatures_with_the_documentation() {
    let text = pinned(&["edit"]).text;
    let doc = bruh_core::tools::Edit::default().definition().doc.unwrap();
    let binding = &doc.bindings[0];
    // Both overloads, under one comment made of the binding's documentation.
    assert!(
        text.contains(&format!("declare function edit{};", binding.signatures[0])),
        "{text}"
    );
    assert!(
        text.contains(&format!("declare function edit{};", binding.signatures[1])),
        "{text}"
    );
    assert!(text.contains(&format!(" * {}", binding.summary)), "{text}");
    assert!(text.contains(" * @example\n * await edit("), "{text}");
    assert!(text.find("/**").unwrap() < text.find("declare function edit").unwrap());
}

#[test]
fn pins_render_in_pin_order_and_a_namespace_pins_its_functions() {
    let pinned = pinned(&[
        "tasks",
        "edit",
        "mcp.zigbee.tools.set_light",
        "read.text",
        "nope",
        "edit",
    ]);
    let text = &pinned.text;
    assert!(text.starts_with("Pinned SDK functions"), "{text}");
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle} in {text}"))
    };
    assert!(at("declare namespace tasks {") < at("declare function edit"));
    assert!(at("declare function edit") < at("declare namespace mcp.zigbee {"));
    assert!(at("declare namespace mcp.zigbee {") < at("declare namespace read {"));
    for function in ["list", "status", "collect", "cancel", "start"] {
        assert!(
            text.contains(&format!("  function {function}(")),
            "{function} in {text}"
        );
    }
    // A schema-declared function: its description as the comment, its
    // parameters' descriptions, and the note that its result is untyped.
    assert!(text.contains("  /** Set a Zigbee light's state. Brightness is 0-254. */\n  function set_light(a: { device: string; on?: boolean }): Promise<unknown>;"), "{text}");
    assert!(
        text.contains("  // a.device: Light name or IEEE address."),
        "{text}"
    );
    let overloads = bruh_core::tools::Edit::default()
        .definition()
        .doc
        .unwrap()
        .bindings[0]
        .signatures
        .len();
    assert_eq!(
        text.matches("declare function edit(").count(),
        overloads,
        "pinned twice, declared once: {text}"
    );
    assert_eq!(pinned.unknown, ["nope"]);
}

#[test]
fn a_function_lists_its_members_and_a_member_can_be_pinned_alone() {
    let bash = pinned(&["bash"]).text;
    // Both call shapes, then bash.bg by its summary.
    assert!(
        bash.contains("declare function bash(command: string"),
        "{bash}"
    );
    assert!(
        bash.contains("declare function bash(strings: TemplateStringsArray"),
        "{bash}"
    );
    assert!(
        bash.contains("declare namespace bash {\n  /** Start a command as a background task"),
        "{bash}"
    );
    assert!(bash.contains("function bg(command: string"), "{bash}");
    let bg = pinned(&["bash.bg"]).text;
    assert!(
        bg.contains("declare namespace bash {\n  /** Start a command"),
        "{bg}"
    );
    assert!(!bg.contains("declare function bash("), "{bg}");
}

#[test]
fn the_natives_are_pinned_in_their_positional_form() {
    let text = pinned(&["read", "write", "edit", "bash"]).text;
    let declared: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("declare function "))
        .collect();
    for (name, first) in [
        ("read", "declare function read(path: string, opts?"),
        (
            "write",
            "declare function write(path: string, content: string)",
        ),
        (
            "edit",
            "declare function edit(path: string, oldText: string, newText: string",
        ),
        ("bash", "declare function bash(command: string, opts?"),
    ] {
        let own = declared
            .iter()
            .find(|line| line.starts_with(&format!("declare function {name}(")))
            .unwrap_or_else(|| panic!("{name} in {text}"));
        assert!(own.starts_with(first), "{own}");
    }
    assert!(!text.contains("(a: {"), "no argument-object form: {text}");
    assert!(!text.contains("(a?: {"), "no argument-object form: {text}");
}

#[test]
fn nothing_pinned_adds_nothing() {
    assert_eq!(pinned(&[]), bruh_core::execution::Pinned::default());
    let none = pinned(&["absent"]);
    assert!(none.text.is_empty());
    assert_eq!(none.unknown, ["absent"]);
}

#[tokio::test]
async fn describe_shows_a_function_as_its_pin_declares_it() {
    for (path, pin) in [
        ("read", "read"),
        ("tasks.collect", "tasks.collect"),
        ("mcp.zigbee.set_light", "mcp.zigbee.set_light"),
    ] {
        let described = guest(&format!("return describe('{path}');")).await;
        let text = pinned(&[pin]).text;
        let block = text.split_once('\n').unwrap().1;
        assert_eq!(described.trim_end(), block, "{path}");
    }
    let read = guest("return describe('read');").await;
    assert!(
        read.starts_with("/**\n * Read a text file, or look at an image."),
        "{read}"
    );
    assert!(
        read.contains("declare namespace read {\n  /** The whole file as a string;"),
        "{read}"
    );
}

#[tokio::test]
async fn search_finds_natives_by_their_documentation() {
    let text = guest("return search('lines endings');").await;
    assert!(text.contains("declare namespace read {"), "{text}");
    assert!(text.contains("/** The file as lines, without line endings. */\n  function lines(path: string): Promise<string[]>;"), "{text}");
    let mcp = guest("return search('zigbee light');").await;
    assert!(mcp.contains("/** Set a Zigbee light's state. */"), "{mcp}");
}
