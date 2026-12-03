//! A stdio MCP server that exposes bruh's `browser` tool, so that harnesses
//! other than bruh (Claude Code in this eval) drive the same headless Firefox
//! engine through the same tool definition.
//!
//! Flags: `--firefox <path>`, `--profile <dir>`, `--call-log <file>` (one JSON
//! line per tool call, for grading).

use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use bruh_browser::Browser;
use bruh_core::tool::{Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut firefox = PathBuf::from("/usr/bin/firefox");
    let mut profile: Option<PathBuf> = None;
    let mut call_log: Option<PathBuf> = None;

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--firefox" => firefox = PathBuf::from(args.next().context("--firefox value")?),
            "--profile" => profile = Some(PathBuf::from(args.next().context("--profile value")?)),
            "--call-log" => call_log = Some(PathBuf::from(args.next().context("--call-log value")?)),
            other => bail!("unknown flag `{other}`"),
        }
    }

    let mut browser = Browser::at(firefox).with_headless(true).with_viewport(960, 720);
    if let Some(p) = profile {
        browser = browser.with_profile(p);
    }
    let def = browser.definition();
    let ctx = ToolCtx {
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(&line)?;
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let msg_id = msg.get("id").cloned();

        let reply = match method {
            "initialize" => Some(json!({
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "browser", "version": "0.1.0" }
                }
            })),
            "notifications/initialized" => None,
            "tools/list" => {
                let mut schema = def.parameters.clone();
                if let Some(obj) = schema.as_object_mut() {
                    obj.remove("$schema");
                    if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
                        if props.contains_key("value") {
                            props.insert(
                                "value".into(),
                                json!({ "type": "string", "description": "For form_input: value to set." }),
                            );
                        }
                        if props.contains_key("fields") {
                            props.insert(
                                "fields".into(),
                                json!({
                                    "type": "array",
                                    "description": "For form_fill: every field of a form in one call.",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "ref": { "type": "string" },
                                            "value": { "type": "string" }
                                        },
                                        "required": ["ref", "value"]
                                    }
                                }),
                            );
                        }
                    }
                }
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "tools": [{
                            "name": "browser",
                            "description": def.description,
                            "inputSchema": schema,
                        }]
                    }
                }))
            }
            "tools/call" => {
                let arguments = msg
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let done = match browser.run(arguments.clone(), &ctx).await {
                    ToolOut::Done(d) => d,
                    ToolOut::Deferred(f) => f.await,
                };
                if let Some(log_path) = &call_log {
                    let mut f = OpenOptions::new().create(true).append(true).open(log_path)?;
                    writeln!(
                        f,
                        "{}",
                        json!({
                            "tool": "browser",
                            "arguments": arguments,
                            "is_error": done.is_error,
                        })
                    )?;
                }
                let mut content = vec![json!({ "type": "text", "text": done.text })];
                for img in done.images {
                    content.push(json!({
                        "type": "image",
                        "data": img.data,
                        "mimeType": img.media_type,
                    }));
                }
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": content,
                        "isError": done.is_error,
                    }
                }))
            }
            _ => msg_id.map(|id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("unknown method {method}") }
                })
            }),
        };

        if let Some(reply) = reply {
            writeln!(stdout, "{}", serde_json::to_string(&reply)?)?;
            stdout.flush()?;
        }
    }
    let _ = browser.run(json!({ "action": "close" }), &ctx).await;
    drop(browser);
    Ok(())
}
