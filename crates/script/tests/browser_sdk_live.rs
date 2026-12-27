#![cfg(unix)]
//! The browser's script SDK against a real Firefox: a script navigates, reads
//! refs, clicks, types, fills a form and evaluates functions through
//! \`browser.*\`, end to end through the agent loop.
//!
//! \`#[ignore]\`d: it needs Firefox. Run it with
//! \`cargo test -p bruh-script --test browser_sdk_live -- --ignored\`.
use std::sync::Arc;

use bruh_browser::Browser;
use bruh_core::agent::Agent;
use bruh_core::item::Item;
use bruh_core::mock::Mock;
use bruh_core::tool::{Registry, ToolCtx};
use serde_json::{Value, json};

const PAGE: &str = r#"<!doctype html>
<html><head><title>sdk page</title></head><body>
  <h1>sdk-marker</h1>
  <button id="hit" onclick="document.getElementById('state').textContent = 'clicked'">press me</button>
  <input id="field" aria-label="name">
  <select id="pick" aria-label="country"><option>Austria</option><option>Belgium</option></select>
  <label><input type="checkbox" id="agree"> agree</label>
  <div id="state">untouched</div>
</body></html>"#;

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn a_script_drives_a_real_firefox_through_the_page_api() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("page.html");
    std::fs::write(&page, PAGE).unwrap();
    let browser = Arc::new(
        Browser::detect()
            .expect("no firefox found; set BRUH_FIREFOX")
            .with_profile(dir.path().join("profile"))
            .with_headless(true),
    );
    let tools = Registry::new();
    tools
        .register(browser.clone(), browser.definition())
        .unwrap();
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    tools.register(script.clone(), script.definition()).unwrap();

    let source = format!(
        r#"
        const ref = (lines, label) => lines.find(line => line.includes(label)).match(/\[(ref_[^\]]+)\]/)[1];
        const nav = await browser.navigate({url});
        const {{ elements }} = await browser.readPage();
        const clicked = await browser.click(ref(elements, 'press me'));
        const state = await browser.eval(() => document.getElementById('state').textContent);
        await browser.type(ref(elements, '"name"'), 'Ada');
        await browser.formFill({{ [ref(elements, '"country"')]: 'Belgium', [ref(elements, '"agree"')]: true }});
        const form = await browser.eval((ids) => ids.map(id => {{
            const el = document.getElementById(id);
            return el.type === 'checkbox' ? el.checked : el.value;
        }}), ['field', 'pick', 'agree']);
        const ready = await browser.waitFor({{ text: 'clicked' }}, {{ timeoutMs: 3000 }});
        const text = await browser.text();
        const tabs = await browser.tabs();
        const title = await browser.tab(0).eval('document.title');
        await browser.close();
        return {{
            title: nav.title, clicked: clicked.result, hasElements: clicked.elements.length > 0,
            state, form, ready: ready.state, text: text.includes('sdk-marker'), tabs: tabs.length, tabTitle: title,
        }};
        "#,
        url = serde_json::to_string(&format!("file://{}", page.display())).unwrap(),
    );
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
            } if id == "s1" => Some((output.to_string(), *is_error)),
            _ => None,
        })
        .expect("the script's result");
    assert!(!is_error, "{output}");
    let value: Value = serde_json::from_str(&output).unwrap_or_else(|_| panic!("{output}"));
    assert_eq!(
        value,
        json!({
            "title": "sdk page",
            "clicked": value["clicked"],
            "hasElements": true,
            "state": "clicked",
            "form": ["Ada", "Belgium", true],
            "ready": "ready",
            "text": true,
            "tabs": 1,
            "tabTitle": "sdk page",
        }),
        "{output}"
    );
    assert!(
        value["clicked"].as_str().unwrap().contains("press me"),
        "{output}"
    );
}
