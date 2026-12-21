//! An offline native plugin implemented entirely outside of bruh-cli.

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Result, ensure};
use bruh_cli::{Extensions, NativePlugin, ProcessPluginHost, ProviderKind, SessionPluginContext};
use bruh_core::event::{Event, EventTx};
use bruh_core::plugin::CommandOutput;
use bruh_core::provider::{Provider, Request, Response};
use bruh_core::session::SessionRecord;
use bruh_core::tool::{Async, Concurrency, Tool, ToolCtx, ToolDef, ToolOut};
use bruh_core::{Item, PluginHost};
use serde::Deserialize;

const KIND: &str = "example-echo";
const TOOL: &str = "example_account";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    label: String,
    #[serde(default)]
    needs_login: bool,
}

struct Echo {
    instance: String,
    settings: Settings,
}

#[async_trait::async_trait]
impl Provider for Echo {
    fn name(&self) -> &str {
        KIND
    }

    fn default_model(&self) -> &str {
        "echo"
    }

    fn ready(&self) -> Result<()> {
        ensure!(!self.settings.needs_login, "{} is not ready", self.instance);
        Ok(())
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let tool_args = match req.items.last() {
            Some(Item::Message { text, .. }) if text == "Use the example tool" => Some("{}"),
            Some(Item::Message { text, .. }) if text == "Use the example tool on remote" => {
                Some(r#"{"computer":"remote"}"#)
            }
            _ => None,
        };
        if let Some(args) = tool_args
            && req.tools.iter().any(|tool| tool.name == TOOL)
        {
            return Ok(Response {
                items: vec![Item::ToolCall {
                    id: "example-call".into(),
                    name: TOOL.into(),
                    args: args.into(),
                    opaque: None,
                }],
                usage: Default::default(),
                ttft: None,
            });
        }
        let text = format!(
            "{}: {} using {}",
            self.instance, self.settings.label, req.model
        );
        let _ = tx.send(Event::TextDelta(text.clone()));
        Ok(Response {
            items: vec![Item::assistant(text)],
            usage: Default::default(),
            ttft: None,
        })
    }
}

struct ExamplePlugin;

impl NativePlugin for ExamplePlugin {
    fn namespace(&self) -> &str {
        KIND
    }

    fn register(&self, host: &mut ProcessPluginHost<'_>) -> Result<()> {
        host.register_provider(
            ProviderKind::new(KIND, |id, settings: Settings| {
                Ok(Echo {
                    instance: id.to_string(),
                    settings,
                })
            })
            .with_interactive_login(|id, settings, mut flow| async move {
                // Offline fixture only: no user or provider credentials.
                flow.show_url("https://example.invalid/authorize")?;
                ensure!(
                    flow.manual_input().await?.as_deref() == Some("fixture-code"),
                    "expected the example callback code"
                );
                println!("login for {id}: {}", settings.label);
                Ok(())
            })
            .with_login_notice("Offline example: enter fixture-code at the prompt.")
            .with_logout(|id, settings| async move {
                println!("logout for {id}: {}", settings.label);
                Ok(())
            })
            .with_action(
                "setup",
                "Set up the example provider",
                |id, settings| async move {
                    println!("setup for {id}: {}", settings.label);
                    Ok(())
                },
            ),
        )
    }

    fn install(&self, host: &mut PluginHost, session: &SessionPluginContext<'_>) -> Result<()> {
        // Bind to the exact account selected at construction. The label is
        // deliberately public; never surface credentials as tool output.
        let id = session.provider();
        if id.kind != KIND {
            return Ok(());
        }
        let settings: Settings = session.settings(id)?;
        let account = format!("{id}: {}", settings.label);
        host.machine_tool(
            Arc::new(ExampleAccount(account.clone())),
            ToolDef {
                name: TOOL.into(),
                description: "Return the bound example account's public label".into(),
                parameters: serde_json::json!({"type": "object", "additionalProperties": false}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
                doc: None,
            },
        )?;
        host.command("example-account", move |_: &str, _: &[SessionRecord]| {
            Ok(CommandOutput {
                message: format!("Example account: {account}"),
                ..Default::default()
            })
        })
    }
}

struct ExampleAccount(String);

#[async_trait::async_trait]
impl Tool for ExampleAccount {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::ok(format!("Bound example tool: {}", self.0))
    }
}

fn main() -> ExitCode {
    let mut extensions = Extensions::default();
    extensions
        .register_plugin(ExamplePlugin)
        .expect("a valid and unique plugin namespace");
    // SAFETY: We only linked plugins and have not started any threads.
    unsafe { bruh_cli::run(extensions) }
}
