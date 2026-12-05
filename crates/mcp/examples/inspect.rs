//! Explicit live interoperability check; never run by cargo test.
//! cargo run -p bruh-mcp --example inspect -- URL AUTH_DIRECTORY [TOOL JSON_ARGS]
use anyhow::{Context, Result, bail};
use bruh_config::{Config, ConfigHub, HttpMcpServer, McpServer, MemoryLoader};
use bruh_core::{Registry, ToolCtx, ToolOut};
use bruh_mcp::{ApplyState, HttpConnector, Reconciler};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        bail!("usage: inspect URL AUTH_DIRECTORY [TOOL JSON_ARGS]");
    }
    let mut config = Config::default();
    config.mcp.servers.insert(
        "check".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            stdio: None,
            http: Some(HttpMcpServer {
                url: args[0].clone(),
                headers: BTreeMap::new(),
                transport: bruh_config::HttpMcpTransport::Auto,
                allow_insecure_http: false,
            }),
        },
    );
    let hub = ConfigHub::start(MemoryLoader::new(config)).await?;
    let registry = Registry::new();
    let mcp = Reconciler::start(
        hub.handle(),
        registry.clone(),
        Arc::new(HttpConnector::new(PathBuf::from(&args[1]))?),
    )
    .await;
    mcp.settle().await;
    let result = async {
        let runtime = mcp.runtime().current();
        println!("{:?}", runtime.servers[0].state);
        if !matches!(runtime.servers[0].state, ApplyState::Ready { .. }) {
            bail!("MCP not ready; authenticate through Ctrl-M first");
        }
        if let Some(name) = args.get(2) {
            let tool = registry
                .get(&format!("check.{name}"))
                .context("unknown tool")?;
            let arguments = serde_json::from_str(args.get(3).map(String::as_str).unwrap_or("{}"))?;
            let ToolOut::Done(done) = tool
                .run(
                    arguments,
                    &ToolCtx {
                        cwd: std::env::current_dir()?,
                    },
                )
                .await
            else {
                bail!("MCP unexpectedly deferred")
            };
            println!("{}", done.text);
            if done.is_error {
                bail!("MCP tool returned failure");
            }
        } else {
            for spec in registry.specs() {
                println!("{}\n{}\n{}\n", spec.name, spec.description, spec.parameters);
            }
        }
        Ok(())
    }
    .await;
    mcp.close().await;
    hub.close().await;
    result
}
