//! Reproduction: a setup task that panics is dropped by the drive loop
//! (crates/mcp/src/lib.rs:840-852 handles only `Some(Ok(finished))`). The entry
//! keeps `setup: Some(..)` and its APPLYING status, no retry is scheduled, and
//! `Reconciler::settle` (lib.rs:661-676), the barrier a one-shot run waits on
//! before its first model step, never returns.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bruh_config::{Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
use bruh_core::Registry;
use bruh_mcp::{ApplyState, Cancellation, ConnectError, Connected, Connector, Reconciler};

struct PanickingConnector;

#[async_trait]
impl Connector for PanickingConnector {
    async fn connect(
        &self,
        _id: &str,
        _config: &McpServer,
        _generation: u64,
        _cancellation: Cancellation,
    ) -> Result<Connected, ConnectError> {
        panic!("a bug in a connector or in the SDK under it")
    }
}

#[tokio::test]
async fn a_panicking_setup_leaves_the_generation_applying_and_settle_never_returns() {
    let mut config = Config {
        version: 1,
        ..Config::default()
    };
    config.mcp.servers.insert(
        "docs".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "unused".into(),
                args: Vec::new(),
                cwd: None,
                env: BTreeMap::new(),
            }),
        },
    );
    let loader = MemoryLoader::new(config);
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let reconciler =
        Reconciler::start(hub.handle(), Registry::new(), Arc::new(PanickingConnector)).await;

    // Longer than any first retry delay (250 ms) and than the setup bound a
    // well-behaved connector honours in this test (none: it fails at once).
    let settled = tokio::time::timeout(Duration::from_secs(3), reconciler.settle()).await;
    let state = reconciler.runtime().current().servers[0].state.clone();
    eprintln!("after 3 s: settle returned = {}, state = {state:?}", settled.is_ok());
    assert!(settled.is_err(), "expected the hang; if this fails the panic is handled");
    assert_eq!(state, ApplyState::Applying);

    // Shutdown still works.
    tokio::time::timeout(Duration::from_secs(5), reconciler.close())
        .await
        .unwrap();
    hub.close().await;
}
