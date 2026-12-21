use super::*;
use crate::{Host, Limits, execute};
use std::sync::Arc;

/// The real browser tool's definition: 22 actions, a long shared description.
fn browser() -> Operation {
    let definition = bruh_browser::Browser::at("/nonexistent/firefox".into()).definition();
    Operation {
        name: definition.name,
        description: definition.description,
        input_schema: definition.parameters,
        output_schema: Some(
            json!({"type":"object","properties":{"text":{"type":"string"},"is_error":{"type":"boolean"}},"required":["text","is_error"],"additionalProperties":false}),
        ),
        mcp: None,
        doc: None,
    }
}

struct Catalog(Vec<Operation>);
#[async_trait::async_trait]
impl Host for Catalog {
    fn operations(&self) -> Vec<Operation> {
        self.0.clone()
    }
    async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
        Ok(args)
    }
}

fn read() -> Operation {
    Operation {
        name: "read".into(),
        description:
            "Read a text file or inspect an image. Text lines are prefixed with line numbers."
                .into(),
        input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}),
        output_schema: None,
        mcp: None,
        doc: None,
    }
}

const SPAWN_RETURN: &str = "Promise<string>";

fn agent_operations() -> Vec<Operation> {
    vec![
        Operation {
            name: "agents.spawn".into(),
            description: "Create an agent and queue its first request.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "task": {"type": "string"}},
                "required": ["name"],
                "additionalProperties": false
            }),
            output_schema: Some(json!({
                "type": "object",
                "properties": {"created": {"type": "string"}, "handoff": {"type": "integer"}},
                "required": ["created"],
                "additionalProperties": false
            })),
            mcp: None,
            doc: None,
        },
        Operation {
            name: "agents.ask".into(),
            description: "Ask a descendant and await its answer.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "message": {"type": "string"}},
                "required": ["name", "message"],
                "additionalProperties": false
            }),
            output_schema: Some(json!({
                "type": "object",
                "properties": {"handoff": {"type": "integer"}, "request": {"type": "integer"}},
                "required": ["handoff", "request"],
                "additionalProperties": false
            })),
            mcp: None,
            doc: None,
        },
    ]
}

/// What `tools.search('browser')` returned before: every matching operation,
/// aliases included, each with schemas and a full module declaration.
fn old_search_bytes(operations: &[Operation]) -> usize {
    let matching: Vec<Value> = operations
        .iter()
        .filter(|op| {
            (op.name.clone() + " " + &op.description)
                .to_lowercase()
                .contains("browser")
        })
        .map(|op| {
            let mut value = serde_json::to_value(op).unwrap();
            value["declaration"] =
                Value::String(crate::schema::declarations(std::slice::from_ref(op)));
            value["catalog_revision"] = Value::String("0".repeat(64));
            value
        })
        .collect();
    serde_json::to_string(&matching).unwrap().len()
}

#[tokio::test]
async fn browser_discovery_is_small_and_never_repeats_schemas() {
    let host: Arc<dyn Host> = Arc::new(Catalog(vec![browser(), read()]));
    let expanded = crate::aliases::Aliases::new(host.clone()).operations();
    // `eval` cannot be an alias name; it stays an action of the parent.
    assert_eq!(expanded.len(), 2 + 21);
    let before = old_search_bytes(&expanded);
    let old_describe = {
        let op = expanded.iter().find(|op| op.name == "browser").unwrap();
        let mut value = serde_json::to_value(op).unwrap();
        value["declaration"] = Value::String(crate::schema::declarations(std::slice::from_ref(op)));
        serde_json::to_string(&value).unwrap().len()
    };
    let value = execute(
        r#"
        import { tools } from 'bruh';
        export default {
            search: tools.search('browser'),
            clickSearch: tools.search('CLICK'),
            all: tools.search(),
            limited: tools.search('', { limit: 1 }),
            describe: tools.describe('browser'),
            click: tools.describe('browser.click'),
            schema: tools.describe('browser.click', { format: 'schema' }),
            missing: tools.describe('nope'),
        };
    "#,
        host,
        Limits::default(),
    )
    .await
    .unwrap()
    .value;
    let size = |key: &str| serde_json::to_string(&value[key]).unwrap().len();
    eprintln!(
        "tools.search('browser'): {before} -> {} bytes; tools.describe('browser'): {old_describe} -> {} bytes; tools.describe('browser.click'): {} bytes",
        size("search"),
        size("describe"),
        size("click")
    );

    let search = &value["search"];
    assert!(size("search") < 8 * 1024);
    assert_eq!(search["total"], 1);
    assert_eq!(search["truncated"], false);
    let hit = &search["results"][0];
    assert_eq!(hit["name"], "browser");
    assert_eq!(
        hit["summary"],
        "Drive a real Firefox: look at a page, click, type, scroll, read its text, run JS."
    );
    assert_eq!(hit["actions"].as_array().unwrap().len(), 22);
    // As a set: key order depends on whether serde_json's `preserve_order`
    // feature is unified in by another crate of the build.
    let mut keys: Vec<_> = hit.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["actions", "name", "signature", "summary"]);
    // The browser declares its own SDK, not its schema.
    let signature = hit["signature"].as_str().unwrap();
    assert!(
        signature.starts_with("browser.navigate(url)"),
        "{signature}"
    );
    assert!(signature.chars().count() <= SIGNATURE_CHARS && !signature.contains('\n'));
    // Action names match, but aliases are never hits of their own.
    assert_eq!(value["clickSearch"]["results"][0]["name"], "browser");
    assert_eq!(value["clickSearch"]["total"], 1);
    assert_eq!(value["all"]["total"], 2);
    assert_eq!(value["limited"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(value["limited"]["truncated"], true);

    let describe = &value["describe"];
    assert!(size("describe") < 12 * 1024, "{}", size("describe"));
    assert!(describe.get("input_schema").is_none());
    let declaration = describe["declaration"].as_str().unwrap();
    assert!(declaration.len() <= DECLARATION_BYTES);
    assert_eq!(declaration, include_str!("../browser.d.ts").trim_end());
    assert!(
        !declaration.contains("Drive a real Firefox"),
        "description is a separate field"
    );
    assert_eq!(describe["catalog_revision"].as_str().unwrap().len(), 64);

    let click = &value["click"];
    assert!(size("click") < 2 * 1024, "{}", size("click"));
    assert!(
        click["description"]
            .as_str()
            .unwrap()
            .contains("tools.describe(\"browser\")")
    );
    let declaration = click["declaration"].as_str().unwrap();
    assert!(
        declaration.starts_with("browser.click(args: { "),
        "{declaration}"
    );
    assert!(declaration.contains("\"count\"?: number"), "{declaration}");
    assert!(declaration.contains("\"ref\"?: string"), "{declaration}");
    assert!(!declaration.contains("\"url\""), "{declaration}");
    assert!(declaration.contains("format: 'schema'"), "{declaration}");

    let schema = &value["schema"];
    assert!(schema.get("declaration").is_none());
    assert!(schema["input_schema"]["properties"].get("url").is_some());
    assert!(schema["input_schema"]["properties"].get("action").is_none());
    assert!(value["missing"].is_null());
}

/// A tool whose actions are an enum, without an SDK of its own, declares its
/// call and one line per action.
#[tokio::test]
async fn an_action_parent_declares_each_action_on_a_line() {
    let mut web = browser();
    web.name = "web".into();
    let host: Arc<dyn Host> = Arc::new(Catalog(vec![web]));
    let value = execute(
        "export default tools.describe('web');",
        host,
        Limits::default(),
    )
    .await
    .unwrap()
    .value;
    let declaration = value["declaration"].as_str().unwrap();
    assert!(declaration.len() <= DECLARATION_BYTES);
    assert!(
        declaration.starts_with("tools.web(args: { \"action\": "),
        "{declaration}"
    );
    assert!(
        declaration.contains("\n//   navigate: { \"url\"?: string; }"),
        "{declaration}"
    );
    assert!(
        declaration.contains("\n//   click: { \"button\"?: "),
        "{declaration}"
    );
    assert!(declaration.contains("\n//   back\n"), "{declaration}");
    assert!(
        declaration.contains("\n//   eval (no alias): { \"script\"?: string; }"),
        "{declaration}"
    );
    assert!(declaration.contains("\n// Any action: { "), "{declaration}");
}

#[tokio::test]
async fn search_results_stay_under_eight_kib_and_describe_widens_large_declarations() {
    let long = "word ".repeat(400);
    let mut operations: Vec<Operation> = (0..50)
        .map(|n| Operation {
            name: format!("tool_{n}_{}", "x".repeat(60)),
            description: long.clone(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            mcp: None,
            doc: None,
        })
        .collect();
    let mut properties = serde_json::Map::new();
    for n in 0..400 {
        properties.insert(
            format!("property_number_{n}"),
            json!({"type":"string","enum":["alpha","beta","gamma"]}),
        );
    }
    operations.push(Operation {
        name: "huge".into(),
        description: "Huge.".into(),
        input_schema: json!({"type":"object","properties":properties}),
        output_schema: None,
        mcp: None,
        doc: None,
    });
    let value = execute(
        "import { tools } from 'bruh'; export default { search: tools.search('', { limit: 50 }), ts: tools.describe('huge'), bad: (() => { try { tools.describe('huge', { format: 'yaml' }); } catch (e) { return e instanceof TypeError; } })() };",
        Arc::new(Catalog(operations)),
        Limits::default(),
    )
    .await
    .unwrap()
    .value;
    let search = &value["search"];
    assert!(serde_json::to_string(search).unwrap().len() < 8 * 1024);
    assert_eq!(search["total"], 51);
    assert_eq!(search["truncated"], true);
    let shown = search["results"].as_array().unwrap();
    assert!(!shown.is_empty() && shown.len() < 50);
    assert!(
        shown
            .iter()
            .all(|hit| hit["summary"].as_str().unwrap().chars().count() <= 160)
    );
    let declaration = value["ts"]["declaration"].as_str().unwrap();
    assert!(
        declaration.starts_with("tools.huge(args: unknown): Promise<unknown>"),
        "{declaration}"
    );
    assert!(declaration.contains("format: 'schema'"));
    assert_eq!(value["bad"], true);
}

#[tokio::test]
async fn agent_discovery_exposes_sdk_answers_but_preserves_raw_tool_schemas_and_calls() {
    struct AgentCalls;
    #[async_trait::async_trait]
    impl Host for AgentCalls {
        fn operations(&self) -> Vec<Operation> {
            agent_operations()
        }
        async fn call(&self, name: &str, _: Value) -> Result<Value, String> {
            Ok(match name {
                "agents.spawn" => json!({"created": "Created helper.", "handoff": 1}),
                "agents.ask" => json!({"handoff": 2, "request": 1}),
                _ => unreachable!("unexpected operation: {name}"),
            })
        }
    }
    let value = execute(
        "return {
            entries: ['agents.spawn', 'agents.ask'].map(name => ({
                found: tools.search(name).results[0],
                described: tools.describe(name),
                schema: tools.describe(name, {format: 'schema'}),
            })),
            rawSpawn: await tools.call('agents.spawn', {name: 'helper', task: 'Work.'}),
            rawAsk: await tools.call('agents.ask', {name: 'helper', message: 'Again.'}),
        };",
        Arc::new(AgentCalls),
        Limits::default(),
    )
    .await
    .unwrap()
    .value;
    for ((entry, operation), output) in value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .zip(agent_operations())
        .zip([SPAWN_RETURN, "Promise<string>"])
    {
        assert_eq!(entry["found"]["name"], operation.name);
        for declaration in [
            entry["found"]["signature"].as_str().unwrap(),
            entry["described"]["declaration"].as_str().unwrap(),
        ] {
            assert!(declaration.ends_with(output), "{declaration}");
            assert!(!declaration.contains("handoff"), "{declaration}");
            assert!(!declaration.contains("created"), "{declaration}");
        }
        assert_eq!(entry["schema"]["input_schema"], operation.input_schema);
        assert_eq!(
            entry["schema"]["output_schema"],
            operation.output_schema.unwrap()
        );
        assert!(entry["schema"].get("declaration").is_none());
    }
    assert_eq!(
        value["rawSpawn"],
        json!({"created": "Created helper.", "handoff": 1})
    );
    assert_eq!(value["rawAsk"], json!({"handoff": 2, "request": 1}));
}

#[test]
fn agent_signatures_keep_sdk_returns_when_inputs_are_widened() {
    for length in [SIGNATURE_CHARS, DECLARATION_BYTES] {
        for (mut operation, output) in agent_operations()
            .into_iter()
            .zip([SPAWN_RETURN, "Promise<string>"])
        {
            operation.input_schema["properties"]["name"]["enum"] = json!(["x".repeat(length)]);
            let signature = search_signature(&operation, &operation.name);
            assert_eq!(
                signature,
                format!("{}(args: unknown): {output}", operation.name)
            );
            assert!(signature.chars().count() <= SIGNATURE_CHARS);
            let declaration = declaration(&operation, &operation.name, None);
            assert!(declaration.len() <= DECLARATION_BYTES);
            assert!(!declaration.contains("handoff"), "{declaration}");
            if length == DECLARATION_BYTES {
                assert!(declaration.starts_with(&signature), "{declaration}");
                assert!(declaration.contains("format: 'schema'"), "{declaration}");
            } else {
                assert!(declaration.ends_with(output), "{declaration}");
            }
        }
    }
}

#[test]
fn raw_signatures_keep_output_first_truncation_and_alias_return_types() {
    let mut operation = read();
    operation.output_schema =
        Some(json!({"type": "string", "enum": ["x".repeat(SIGNATURE_CHARS)]}));
    let signature = search_signature(&operation, "tools.read");
    assert_eq!(
        signature,
        format!(
            "tools.read(args: {}): Promise<…>",
            schema::schema_type(&operation.input_schema)
        )
    );
    operation.input_schema["properties"]["path"]["enum"] = json!(["é".repeat(SIGNATURE_CHARS)]);
    let signature = search_signature(&operation, "tools.read");
    assert_eq!(signature.chars().count(), SIGNATURE_CHARS);
    assert!(signature.ends_with('…'));
    for operation in agent_operations() {
        let declaration = alias_declaration(&operation, None, "spawn", &operation.name);
        assert!(declaration.contains("handoff"), "{declaration}");
        assert!(declaration.contains("Promise<{"), "{declaration}");
        assert!(!declaration.ends_with("Promise<string>"), "{declaration}");
    }
}

#[test]
fn summaries_are_one_sentence_and_bounded() {
    assert_eq!(summary("Run a command. Then more."), "Run a command.");
    assert_eq!(
        summary("No period here\n\nSecond paragraph."),
        "No period here"
    );
    assert_eq!(
        summary("Version 1.2 is fine. Next."),
        "Version 1.2 is fine."
    );
    let long = summary(&"a".repeat(500));
    assert_eq!(long.chars().count(), 160);
    assert!(long.ends_with('…'));
}

#[test]
fn attribution_reads_leading_action_names_only() {
    let schema = json!({"type":"object","properties":{
        "action":{"type":"string","enum":["create","delete_snapshot","send"]},
        "a":{"type":"string","description":"For create. Something."},
        "b":{"type":"string","description":"create/delete_snapshot: shared by two."},
        "c":{"type":"string","description":"For send and create: both."},
        "d":{"type":"string","description":"Optional, used by create: not leading."},
        "e":{"type":"string"}
    }});
    let owned = attribute(&schema);
    assert_eq!(owned["a"], ["create"]);
    assert_eq!(owned["b"], ["create", "delete_snapshot"]);
    assert_eq!(owned["c"], ["send", "create"]);
    assert!(!owned.contains_key("d") && !owned.contains_key("e"));
}

fn mcp(name: &str, description: &str, properties: Value, required: &[&str]) -> Operation {
    Operation {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type":"object","properties":properties,"required":required}),
        output_schema: None,
        mcp: None,
        doc: None,
    }
}

#[test]
fn the_nested_pointer_names_namespaces_and_discovery_never_tools() {
    let operations = [
        mcp(
            "calendar.get_holidays",
            "Get school holidays in a date range.",
            json!({"end_date":{"type":"string"},"start_date":{"type":"string"}}),
            &["start_date", "end_date"],
        ),
        mcp(
            "calendar.list_messages",
            "List inbox messages.",
            json!({}),
            &[],
        ),
        mcp("device-demo.status", "Device status.", json!({}), &[]),
    ];
    assert_eq!(
        nested_pointer(&operations),
        "3 more tools, in calendar, device-demo, are not direct tools: find them inside a script, \
         e.g. tools.search('calendar'), then tools.call(name, args). \
         tools.describe(name) gives a tool's exact arguments and result."
    );
    // Its size does not grow with the catalog.
    let many: Vec<Operation> = (0..500)
        .map(|i| {
            mcp(
                &format!("calendar.tool_{i}"),
                "A long description. ".repeat(20).as_str(),
                json!({}),
                &[],
            )
        })
        .collect();
    assert!(nested_pointer(&many).len() < 300);
    assert!(nested_pointer(&[]).is_empty());
    let unimportable = [mcp("device-demo.status", "Device status.", json!({}), &[])];
    assert!(
        nested_pointer(&unimportable).contains("tools.search(query), then tools.call(name, args)"),
        "{}",
        nested_pointer(&unimportable)
    );
}

#[tokio::test]
async fn nested_tools_are_found_described_and_called_as_the_pointer_says() {
    let operations = vec![
        mcp(
            "calendar.get_holidays",
            "Get school holidays in a date range.",
            json!({"start_date":{"type":"string"}}),
            &["start_date"],
        ),
        mcp("obs.get_status", "Get OBS status.", json!({}), &[]),
    ];
    let result = execute(
        "import { tools, calendar } from 'bruh';
         const found = tools.search('calendar').results.map(r => r.name);
         const declaration = tools.describe(found[0]).declaration;
         const value = await calendar.get_holidays({start_date: '2026-10-16'});
         const same = await tools.calendar.get_holidays({start_date: '2026-10-16'});
         export default { found, declaration, value, same, obs: typeof tools.obs.get_status }",
        Arc::new(Catalog(operations)),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.value["found"], json!(["calendar.get_holidays"]));
    assert!(
        result.value["declaration"]
            .as_str()
            .unwrap()
            .starts_with("calendar.get_holidays(args: { \"start_date\": string;"),
        "{}",
        result.value
    );
    assert_eq!(result.value["value"], json!({"start_date":"2026-10-16"}));
    assert_eq!(result.value["same"], result.value["value"]);
    assert_eq!(result.value["obs"], "function");
}

#[test]
fn summaries_do_not_end_inside_parentheses_or_after_abbreviations() {
    assert_eq!(
        summary("Move a device to another profile (e.g. a child's profile). Applies immediately."),
        "Move a device to another profile (e.g. a child's profile)."
    );
    assert_eq!(
        summary("Compare files, i.e. by content. Slow."),
        "Compare files, i.e. by content."
    );
}

#[tokio::test]
async fn search_matches_words_separately_and_returns_callable_signatures() {
    let operations = vec![
        mcp(
            "crm.get_customer",
            "Get one customer's full record: contact email, plan and account manager.",
            json!({"customer_id":{"type":"integer"}}),
            &["customer_id"],
        ),
        mcp(
            "crm.list_customers",
            "List customers, 10 per page.",
            json!({"cursor":{"type":"string"}}),
            &[],
        ),
        mcp(
            "billing.list_invoices",
            "List a customer's invoices.",
            json!({"customer_id":{"type":"integer"}}),
            &["customer_id"],
        ),
        mcp(
            "chat.post_message",
            "Post a message to a channel.",
            json!({"channel":{"type":"string"}}),
            &["channel"],
        ),
    ];
    let result = execute(
        "return {
           multi: tools.search('crm customer contact email').results.map(r => r.name),
           exact: tools.search('billing.list_invoices').results.map(r => r.name),
           property: tools.search('cursor').results.map(r => r.name),
           none: tools.search('weather forecast').total,
           first: tools.search('customer email').results[0],
         }",
        Arc::new(Catalog(operations)),
        Limits::default(),
    )
    .await
    .unwrap();
    // Every word counts on its own; name matches rank first.
    assert_eq!(result.value["multi"][0], "crm.get_customer");
    assert_eq!(result.value["multi"].as_array().unwrap().len(), 3);
    assert_eq!(result.value["exact"], json!(["billing.list_invoices"]));
    assert_eq!(result.value["property"], json!(["crm.list_customers"]));
    assert_eq!(result.value["none"], 0);
    let first = &result.value["first"];
    assert_eq!(first["name"], "crm.get_customer");
    assert!(
        first["signature"]
            .as_str()
            .unwrap()
            .starts_with("crm.get_customer(args: { \"customer_id\": number;"),
        "{first}"
    );
}
