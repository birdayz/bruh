//! `describe()` and `search()`: the SDK read as compact TypeScript.
use crate::{Host, Limits, Operation, execute};
use bruh_core::execution::McpTool;
use serde_json::{Value, json};
use std::sync::Arc;

struct Catalog(Vec<Operation>);

#[async_trait::async_trait]
impl Host for Catalog {
    fn operations(&self) -> Vec<Operation> {
        self.0.clone()
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        if name == "zigbee.set_light" {
            return Ok(json!({ "device": { "name": args["device"] }, "changed": true }));
        }
        Ok(json!({ "called": name, "args": args }))
    }
}

fn op(name: &str, description: &str, input: Value, output: Option<Value>) -> Operation {
    Operation {
        name: name.into(),
        description: description.into(),
        input_schema: input,
        output_schema: output,
        mcp: None,
    }
}

fn mcp(
    server: &str,
    tool: &str,
    description: &str,
    input: Value,
    output: Option<Value>,
) -> Operation {
    Operation {
        mcp: Some(McpTool {
            server: server.into(),
            tool: tool.into(),
        }),
        ..op(&format!("{server}.{tool}"), description, input, output)
    }
}

fn catalog() -> Arc<Catalog> {
    let object = |props: Value, required: Value| json!({"type": "object", "properties": props, "required": required});
    Arc::new(Catalog(vec![
        op(
            "read",
            "Read a file.",
            object(json!({"path": {"type": "string"}}), json!(["path"])),
            None,
        ),
        op(
            "bash",
            "Run a command.",
            object(json!({"command": {"type": "string"}}), json!(["command"])),
            None,
        ),
        op(
            "tasks",
            "Background tasks.",
            object(json!({"action": {"type": "string"}}), json!(["action"])),
            None,
        ),
        op(
            "sessions.search",
            "Search saved sessions by text. Returns ids.",
            object(
                json!({"query": {"type": "string", "description": "Words to match."}, "limit": {"type": "integer"}}),
                json!([]),
            ),
            Some(object(
                json!({"sessions": {"type": "array", "items": object(json!({"id": {"type": "string"}, "title": {"type": "string"}}), json!(["id"]))}}),
                json!(["sessions"]),
            )),
        ),
        mcp(
            "zigbee",
            "set_light",
            "Set a Zigbee light's state. Brightness is 0-254.",
            object(
                json!({"device": {"type": "string", "description": "Light name or IEEE address."}, "on": {"type": "boolean"}, "brightness": {"type": ["integer", "null"]}}),
                json!(["device"]),
            ),
            Some(object(
                json!({"device": object(json!({"name": {"type": "string"}, "state": object(json!({"on": {"type": "boolean"}}), json!([]))}), json!(["name"])), "changed": {"type": "boolean"}}),
                json!(["device", "changed"]),
            )),
        ),
        mcp(
            "zigbee",
            "list",
            "List Zigbee devices.",
            object(json!({}), json!([])),
            None,
        ),
        mcp(
            "order-hub",
            "list-orders",
            "List orders by cursor.",
            object(json!({"cursor": {"type": "string"}}), json!([])),
            None,
        ),
    ]))
}

async fn run(source: &str) -> Value {
    execute(source, catalog(), Limits::default())
        .await
        .unwrap()
        .value
}

#[tokio::test]
async fn root_outline_lists_functions_namespaces_and_mcp_servers() {
    let value = run("return describe();").await;
    let text = value.as_str().expect("a string");
    eprintln!("{text}");
    assert!(text.contains("function read(path: string"), "{text}");
    assert!(
        text.contains("namespace tasks { /* list, status, collect, cancel, start */ }"),
        "{text}"
    );
    assert!(
        text.contains("namespace sessions { /* search */ }"),
        "{text}"
    );
    assert!(
        text.contains("namespace mcp { /* 2 servers, 3 functions: zigbee(2), order_hub(1) */ }"),
        "{text}"
    );
    assert!(!text.contains("namespace zigbee"), "{text}");
}

#[tokio::test]
async fn describe_a_namespace_a_server_and_a_function() {
    let value = run(r#"
        import { describe as d } from 'bruh';
        return [describe('mcp'), describe('mcp.zigbee'), describe(mcp.zigbee), describe('mcp.zigbee.tools.set_light'),
          describe(mcp.zigbee.set_light), describe('sessions'), describe('tasks.collect'), d('order-hub.list-orders'), describe('mcp.zigbee.list')].join('\n----\n');
    "#).await;
    let text = value.as_str().expect("a string");
    eprintln!("{text}");
    assert!(text.contains("declare namespace mcp.zigbee {\n  /** Set a Zigbee light's state. */\n  function set_light(a: { brightness?: number | null; device: string; on?: boolean }): Promise<{ changed: boolean; device: {…} }>;"), "{text}");
    assert!(
        text.contains("// a.device: Light name or IEEE address."),
        "{text}"
    );
    assert!(
        text.contains(
            "Promise<{ changed: boolean; device: { name: string; state?: { on?: boolean } } }>"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "function search(a?: { limit?: number; query?: string }): Promise<{ sessions: {…}[] }>"
        ),
        "{text}"
    );
    assert!(text.contains("declare namespace mcp.order_hub {"), "{text}");
    assert!(
        text.contains("declare namespace mcp.zigbee.tools {"),
        "{text}"
    );
}

#[tokio::test]
async fn search_returns_declarations_grouped_by_namespace() {
    let value = run("return search('light brightness');").await;
    let text = value.as_str().expect("a string");
    eprintln!("{text}");
    assert!(text.starts_with("// 1 of 1 matches"), "{text}");
    assert!(text.ends_with("}\n"), "{text}");
    assert!(text.contains("declare namespace mcp.zigbee {"), "{text}");
    let none = run("return search('spaceship');").await;
    assert!(
        none.as_str().unwrap().contains("No function matches"),
        "{none}"
    );
}

#[tokio::test]
async fn short_mcp_paths_call_the_tool() {
    let value = run("return [await mcp.zigbee.set_light({device: 'a'}), await mcp.order_hub['list-orders']({}), await mcp.zigbee.tools.list({})];").await;
    assert_eq!(value[0]["device"]["name"], "a");
    assert_eq!(value[1]["called"], "order-hub.list-orders");
    assert_eq!(value[2]["called"], "zigbee.list");
}

#[tokio::test]
async fn an_unknown_path_names_what_exists() {
    let err = execute(
        "return describe('mcp.zigbee.set_lights');",
        catalog(),
        Limits::default(),
    )
    .await;
    let text = format!("{err:?}");
    assert!(
        text.contains("Did you mean 'mcp.zigbee.set_light'"),
        "{text}"
    );
}

#[test]
fn compact_types_are_printed_for_reading() {
    let schema = json!({
        "type": "object",
        "properties": {
            "state": {"type": "string", "enum": ["ON", "OFF"]},
            "tags": {"type": "array", "items": {"type": "string"}},
            "my-key": {"type": ["integer", "null"]},
            "meta": {"type": "object", "properties": {"a": {"type": "string"}}}
        },
        "required": ["state"]
    });
    assert_eq!(
        crate::schema::compact_type(&schema, usize::MAX),
        r#"{ meta?: { a?: string }; "my-key"?: number | null; state: "ON" | "OFF"; tags?: string[] }"#
    );
    assert_eq!(
        crate::schema::compact_type(&schema, 1),
        r#"{ meta?: {…}; "my-key"?: number | null; state: "ON" | "OFF"; tags?: string[] }"#
    );
}

#[tokio::test]
async fn namespaces_enumerate_their_functions() {
    let value = run("return { zigbee: Object.keys(mcp.zigbee), tasks: Object.keys(tasks), read: Object.keys(read) };").await;
    assert_eq!(value["zigbee"], json!(["name", "tools", "set_light"]));
    assert_eq!(
        value["tasks"],
        json!([
            "name", "handle", "list", "status", "collect", "wait", "cancel", "start"
        ])
    );
    assert_eq!(value["read"], json!(["name", "text", "json", "lines"]));
}
