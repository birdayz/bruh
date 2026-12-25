//! Reproduction: normal close of a stdio MCP server leaves a grandchild that
//! ignores SIGTERM running when the direct child exits within two seconds
//! (crates/mcp/src/stdio.rs:688-731, `Session::terminate`).

#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bruh_config::{Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
use bruh_core::{Registry, ToolCtx, ToolOut};
use bruh_mcp::{ApplyState, Reconciler, StdioConnector};

fn process_exists(pid: u32) -> bool {
    (unsafe { libc::kill(pid as i32, 0) == 0 })
        && std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.to_string()))
            .is_some_and(|rest| !rest.starts_with('Z'))
}

fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(") ")?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Same fixture as `hot_removal_revokes_calls_and_reaps_the_stdio_process_group`
/// (crates/mcp/src/lib.rs:2885), except that the worker ignores SIGTERM, as a
/// server doing a slow graceful shutdown would for a while.
#[tokio::test]
async fn a_grandchild_that_ignores_sigterm_survives_hot_removal_and_shutdown() {
    let script = r#"
(trap '' TERM; exec sleep 1000) & worker=$!
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"pids","inputSchema":{"type":"object"}}]}}'
read call
echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$$:$worker\"}]}}"
wait
"#;
    let mut initial = Config {
        version: 1,
        ..Config::default()
    };
    initial.mcp.servers.insert(
        "demo".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        },
    );
    let loader = MemoryLoader::new(initial);
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let registry = Registry::new();
    let reconciler =
        Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
    reconciler.settle().await;
    assert_eq!(registry.names(), vec!["demo.pids"]);
    let pinned = registry.get("demo.pids").unwrap();
    let ToolOut::Done(done) = pinned
        .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
        .await
    else {
        panic!("stdio tool deferred")
    };
    let pids: Vec<u32> = done.text.split(':').map(|pid| pid.parse().unwrap()).collect();
    let (leader, worker) = (pids[0], pids[1]);
    assert!(process_exists(leader) && process_exists(worker));
    let mut statuses = reconciler.statuses();

    // Hot removal, then the whole application-shutdown path: both are
    // documented to wait for process teardown (mcp.md, "Process ownership").
    let mut config = Config {
        version: 1,
        ..Config::default()
    };
    config.mcp.servers.clear();
    loader.publish(config);
    hub.handle().settle().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = statuses.recv().await.unwrap();
            if status.id == "demo" && matches!(status.state, ApplyState::Closed) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let started = std::time::Instant::now();
    reconciler.close().await;
    hub.close().await;
    eprintln!("teardown returned after {:?}", started.elapsed());

    // Give a late SIGKILL every chance to arrive.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let leader_alive = process_exists(leader);
    let worker_alive = process_exists(worker);
    eprintln!(
        "leader {leader} alive: {leader_alive}; worker {worker} alive: {worker_alive}; worker parent: {:?}",
        parent_of(worker)
    );
    // Clean up before asserting, whatever happened.
    unsafe {
        libc::kill(worker as i32, libc::SIGKILL);
    }
    assert!(!leader_alive, "the direct child is reaped");
    assert!(
        worker_alive,
        "expected the orphan this reproduction demonstrates; if this fails the bug is fixed"
    );
}
