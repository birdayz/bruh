//! Opt-in, bounded native-auth smoke test. Never run by cargo test.
//! It advertises only inert arithmetic and executes no host tools. The default
//! uses four small requests; --text-only uses three identical text requests.
//! Usage counters are measured, not monetary estimates.
use anyhow::{Context, Result, ensure};
use bruh_claude_code_sdk::ClaudeCodeSdk;
use bruh_core::event;
use bruh_core::item::{Item, Role};
use bruh_core::provider::{OutputOptions, Provider, Request, ToolSpec};
use serde_json::json;
use std::time::Instant;

fn text(items: &[Item]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        std::env::args().nth(1).as_deref() == Some("--live"),
        "Explicit opt-in required: cargo run -p bruh-claude-code-sdk --example live_probe -- --live"
    );
    if std::env::args().any(|arg| arg == "--setup") {
        bruh_claude_code_sdk::setup().await?;
    }
    let provider = ClaudeCodeSdk::new();
    provider.ready()?;
    let model = std::env::var("BRUH_SDK_PROBE_MODEL").unwrap_or_else(|_| "sonnet".into());
    let catalog_started = Instant::now();
    let capacity = tokio::time::timeout(
        std::time::Duration::from_secs(35),
        provider.context_window(&model),
    )
    .await
    .context("live catalog discovery timed out")?;
    ensure!(
        capacity.is_some(),
        "live catalog did not discover model capacity"
    );
    println!(
        "{}",
        json!({"case":"early-context", "elapsed_ms":catalog_started.elapsed().as_millis(),
            "observed_context_window":capacity})
    );
    let tools = [ToolSpec {
        name: "probe_add".into(),
        description: "Add two integers. This is an inert test tool.".into(),
        parameters: json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"],"additionalProperties":false}),
    }];
    let (tx, _rx) = event::channel();
    let mut history = vec![Item::user(
        "Use probe_add exactly once with a=2 and b=3. After receiving its result, answer exactly SUM=5. Do not answer without calling the tool.",
    )];
    let system = "You are bruh, running a bounded provider integration test. Follow the user literally. No files, browsing, or host tools are available.";
    let steps: &[usize] = if std::env::args().any(|arg| arg == "--text-only") {
        &[3, 3, 3]
    } else {
        &[0, 1, 2, 3]
    };
    for &step in steps {
        let label = [
            "cold-tool",
            "parked-continuation",
            "reconstructed-results",
            "fresh-text",
        ][step];
        if step == 3 {
            history = vec![Item::user("Reply exactly SDK_OK.")];
        }
        let started = Instant::now();
        let response = tokio::time::timeout(std::time::Duration::from_secs(120), provider.stream(Request {
            conversation_id: Some("bounded-live-probe"), model: &model, effort: Some("low"),
            system: if step == 2 { "You are bruh, running a reconstructed-history test. Follow the preceding user request exactly." } else { system },
            items: &history, tools: if step == 3 { &[] } else { &tools }, output: OutputOptions::default(),
        }, &tx)).await.context("live probe request timed out")??;
        let answer = text(&response.items);
        println!(
            "{}",
            json!({"case":label,"elapsed_ms":started.elapsed().as_millis(),
            "ttft_ms":response.ttft.map(|d|d.as_millis()),"usage":response.usage,"answer":answer,
            "tool_calls":response.items.iter().filter(|item|matches!(item, Item::ToolCall{..})).count(),
            "observed_context_window":provider.context_window(&model).await})
        );
        if step == 0 {
            let calls: Vec<_> = response
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::ToolCall { id, name, args, .. } => Some((id, name, args)),
                    _ => None,
                })
                .collect();
            ensure!(
                calls.len() == 1,
                "expected exactly one inert arithmetic call"
            );
            let (id, name, args) = calls[0];
            ensure!(
                name == "probe_add"
                    && serde_json::from_str::<serde_json::Value>(args)? == json!({"a":2,"b":3}),
                "unexpected inert tool request"
            );
            let result = Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: id.clone(),
                output: "5".into(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: vec![],
            };
            history.extend(response.items);
            history.push(result);
        } else {
            ensure!(
                answer.trim() == if step == 3 { "SDK_OK" } else { "SUM=5" },
                "unexpected probe answer"
            );
            // Deliberately omit the final answer so step 2's history diverges
            // from the retained actor and reconstructs the result-ended history.
        }
    }
    Ok(())
}
