#![cfg(unix)]
//! A script calling the browser's `eval` receives the value, end to end: the
//! real agent loop admits the real `script` tool, whose nested call reaches the
//! real browser tool, driving a stand-in Firefox. What core hands code is the
//! tool's explicit value (`docs/specs/tools.md#results`), not the model-facing
//! `result: …` line with `url:` and `title:` after it, nor that line's
//! 4,000-byte cut.
use std::sync::Arc;

use bruh_browser::testing::FakeFirefox;
use bruh_core::agent::Agent;
use bruh_core::item::Item;
use bruh_core::mock::Mock;
use bruh_core::tool::{Registry, ToolCtx};
use serde_json::{Value, json};

fn rows(count: usize) -> Value {
    let rows: Vec<Value> = (0..count)
        .map(|n| {
            json!({ "type": "object", "value": [
                ["price", { "type": "string", "value": format!("{n}\u{a0}€") }],
                ["stops", { "type": "number", "value": n % 3 }],
            ]})
        })
        .collect();
    json!({ "type": "object", "value": [["rows", { "type": "array", "value": rows }]] })
}

#[tokio::test]
async fn a_script_receives_the_eval_value_as_an_object() {
    let fake = FakeFirefox::start().await;
    fake.set_page("tab-1", "https://flights.example/", "Flights");
    // Far longer than the model's 4,000-byte line.
    fake.answer("extract()", rows(300));

    let tools = Registry::new();
    let browser = Arc::new(fake.browser());
    tools
        .register(browser.clone(), browser.definition())
        .unwrap();
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    tools.register(script.clone(), script.definition()).unwrap();

    let source = r#"
        const called = await tools.call('browser', {action: 'eval', script: 'extract()'});
        const aliased = await tools.browser({action: 'eval', script: 'extract()'});
        // The SDK's own call resolves to the value itself.
        const native = await browser.eval('extract()');
        if (native.rows.length !== 300) throw new Error('browser.eval: ' + native.rows.length + ' rows');
        return [called, aliased].map(r => ({
            kind: typeof r,
            rows: r.value.rows.length,
            last: r.value.rows[r.value.rows.length - 1],
            type: r.type,
            truncated: r.truncated,
            url: r.url,
            title: r.title,
        }));
    "#;
    let provider = Arc::new(Mock::new(
        serde_json::from_value(json!({ "steps": [
            { "calls": [{
                "id": "s1",
                "name": "script",
                "args": json!({ "source": source }).to_string(),
            }] },
            { "text": "done" },
        ]}))
        .unwrap(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(
        provider,
        tools,
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    let (tx, _rx) = bruh_core::event::channel();
    agent.run("go", &tx).await.unwrap();

    let (output, is_error) = agent
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == "s1" => Some((output.clone(), *is_error)),
            _ => None,
        })
        .expect("the script's result");
    assert!(!is_error, "{output}");
    let value: Value = serde_json::from_str(&output).unwrap_or_else(|_| panic!("{output}"));
    let expected = json!({
        "kind": "object",
        "rows": 300,
        // Eval returns what the page holds; only `text` normalizes spaces.
        "last": { "price": "299\u{a0}€", "stops": 2 },
        "type": "object",
        "truncated": false,
        "url": "https://flights.example/",
        "title": "Flights",
    });
    assert_eq!(value, json!([expected, expected]), "{output}");
}
