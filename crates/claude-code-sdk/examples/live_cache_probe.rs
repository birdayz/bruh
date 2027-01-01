//! Opt-in prompt-cache probe against the live service. Never run by cargo test.
//! Measures cache reads when a conversation outlives its runtime: a provider
//! restart at a final answer and at a tool boundary, and the main turn after an
//! auxiliary branch. Eight small requests; one inert tool, no host tools.
use anyhow::{Context, Result, ensure};
use bruh_claude_code_sdk::ClaudeCodeSdk;
use bruh_core::event;
use bruh_core::item::Item;
use bruh_core::provider::{OutputOptions, Provider, Request, Response, ToolSpec};
use serde_json::json;
use std::time::{Duration, Instant};

const SYSTEM: &str = "You are bruh, running a bounded prompt-cache test. Follow the user literally and keep answers to one short line. No files, browsing or host tools are available.";

struct Probe {
    model: String,
    conversation: String,
    tools: Vec<ToolSpec>,
}

impl Probe {
    async fn step(
        &self,
        provider: &ClaudeCodeSdk,
        label: &str,
        items: &[Item],
        previous: Option<&Response>,
    ) -> Result<Response> {
        let (tx, _rx) = event::channel();
        let started = Instant::now();
        let response = tokio::time::timeout(
            Duration::from_secs(120),
            provider.stream(
                Request {
                    conversation_id: Some(&self.conversation),
                    model: &self.model,
                    effort: Some("low"),
                    system: SYSTEM,
                    items,
                    tools: &self.tools,
                    output: OutputOptions::default(),
                },
                &tx,
            ),
        )
        .await
        .context("live cache probe request timed out")??;
        let usage = &response.usage;
        // The previous request's whole input is the prefix this one can read.
        let expected = previous.map(|previous| previous.usage.input);
        println!(
            "{}",
            json!({"case":label, "elapsed_ms":started.elapsed().as_millis(),
                "input":usage.input, "cache_read":usage.cached_input, "cache_write":usage.cache_write,
                "output":usage.output, "previous_input":expected,
                "read_of_previous": expected.map(|input| usage.cached_input as f64 / input as f64)})
        );
        Ok(response)
    }
}

fn result(response: &Response, output: &str) -> Result<Item> {
    let id = response
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .context("expected the inert tool call")?;
    Ok(Item::ToolResult {
        output_kind: Default::default(),
        metadata: Default::default(),
        id,
        output: output.into(),
        elapsed: None,
        is_error: false,
        presentation: None,
        synthetic: None,
        images: vec![],
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        std::env::args().nth(1).as_deref() == Some("--live"),
        "Explicit opt-in required: cargo run -p bruh-claude-code-sdk --example live_cache_probe -- --live"
    );
    if std::env::args().any(|arg| arg == "--setup") {
        bruh_claude_code_sdk::setup().await?;
    }
    let probe = Probe {
        model: std::env::var("BRUH_SDK_PROBE_MODEL").unwrap_or_else(|_| "sonnet".into()),
        conversation: format!("live-cache-probe-{}", std::process::id()),
        tools: vec![ToolSpec {
            name: "probe_lookup".into(),
            description: "Look up the value for a key. This is an inert test tool.".into(),
            parameters: json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}),
        }],
    };
    // Enough distinct context that a miss is unmistakable in the counters.
    let reference: String = (0..1500)
        .map(|n| {
            format!(
                "Reference line {n}: the value of item {n} is {}.\n",
                n * 7919 % 10007
            )
        })
        .collect();
    let mut items = vec![Item::user(format!(
        "{reference}\nReply exactly READY. Do not call tools yet."
    ))];

    let provider = ClaudeCodeSdk::new();
    provider.ready()?;
    let cold = probe.step(&provider, "cold", &items, None).await?;
    items.extend(cold.items.clone());
    items.push(Item::user("Reply exactly SECOND."));
    let live = probe
        .step(&provider, "live-continuation", &items, Some(&cold))
        .await?;
    items.extend(live.items.clone());
    drop(provider);

    let provider = ClaudeCodeSdk::new();
    items.push(Item::user(
        "Call probe_lookup exactly once with key=alpha. Do not answer before its result.",
    ));
    let resumed = probe
        .step(&provider, "restart-at-final", &items, Some(&live))
        .await?;
    items.extend(resumed.items.clone());
    items.push(result(&resumed, "alpha=42")?);
    // A tool run outlasts the CLI's 100 ms transcript write interval.
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(provider);

    let provider = ClaudeCodeSdk::new();
    let results = probe
        .step(
            &provider,
            "restart-at-tool-boundary",
            &items,
            Some(&resumed),
        )
        .await?;
    items.extend(results.items.clone());
    let mut naming = items.clone();
    naming.push(Item::user(
        "Name this conversation. Return only {\"name\":\"...\"}. Do not call tools.",
    ));
    let named = probe
        .step(&provider, "auxiliary-branch", &naming, Some(&results))
        .await?;
    items.push(Item::user("Reply exactly AFTER-BRANCH."));
    probe
        .step(&provider, "main-after-branch", &items, Some(&results))
        .await?;
    let _ = named;
    Ok(())
}
