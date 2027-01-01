//! Three opt-in native-auth requests checking the failed-tool image adaptation.
//! No host tool runs. The diagnostic image is a synthetic 64x64 red PNG.
use anyhow::{Context, Result, ensure};
use bruh_claude_code_sdk::ClaudeCodeSdk;
use bruh_core::event;
use bruh_core::item::{Image, Item, Role};
use bruh_core::provider::{OutputOptions, Provider, Request, ToolSpec};
use serde_json::json;
use std::time::{Duration, Instant};

const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAb0lEQVR4nO3PAQkAAAyEwO9feoshgnABdLep8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3IPanc8OLDQitxAAAAAElFTkSuQmCC";

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        std::env::args().nth(1).as_deref() == Some("--live"),
        "This probe spends native account usage; pass --live explicitly"
    );
    let provider = ClaudeCodeSdk::new();
    provider.ready()?;
    let model = std::env::var("BRUH_SDK_PROBE_MODEL").unwrap_or_else(|_| "sonnet".into());
    let tools = [ToolSpec {
        name: "probe_image".into(),
        description: "Return a synthetic diagnostic image for this test.".into(),
        parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
    }];
    let mut history = vec![Item::user(
        "Call probe_image exactly once. Inspect the returned diagnostic image, even if the tool reports an error. Then answer with only its dominant color's single uppercase English name. Do not guess before receiving the image.",
    )];
    let (tx, _rx) = event::channel();
    for label in ["image-tool", "parked-failed-image", "rebuilt-failed-image"] {
        let started = Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(120), provider.stream(Request {
            conversation_id:Some("bounded-media-probe"),model:&model,effort:Some("low"),
            system:"You are bruh, running a bounded image-transport test. Follow the user's output format precisely. Only the inert diagnostic tool is available.",
            items:&history,tools:&tools,output:OutputOptions::default(),
        }, &tx)).await.context("live media request timed out")??;
        let answer = response
            .items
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
            .join("");
        println!(
            "{}",
            json!({"case":label,"elapsed_ms":started.elapsed().as_millis(),"ttft_ms":response.ttft.map(|t|t.as_millis()),"usage":response.usage,"answer":answer})
        );
        if label == "image-tool" {
            let calls: Vec<_> = response
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::ToolCall { id, name, args, .. } => Some((id, name, args)),
                    _ => None,
                })
                .collect();
            ensure!(calls.len() == 1, "expected one diagnostic tool call");
            let (id, name, args) = calls[0];
            ensure!(
                name == "probe_image"
                    && (args.is_empty()
                        || serde_json::from_str::<serde_json::Value>(args)? == json!({})),
                "unexpected diagnostic tool call"
            );
            let result = Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: id.clone(),
                output: "Recoverable diagnostic error. The attached image is still valid.".into(),
                elapsed: None,
                is_error: true,
                presentation: None,
                synthetic: None,
                images: vec![Image {
                    media_type: "image/png".into(),
                    data: RED_PNG.into(),
                }],
            };
            history.extend(response.items);
            history.push(result);
        } else {
            ensure!(
                answer.trim() == "RED",
                "diagnostic image was not identified correctly"
            );
            // Omitting the final answer makes the next request's history
            // diverge from the retained actor, forcing reconstruction.
        }
    }
    Ok(())
}
