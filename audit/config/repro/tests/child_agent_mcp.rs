//! Reproduction (finding 7): a child agent's tool catalog is a copy taken when
//! the child is created (crates/agents/src/lib.rs:1761-1832, `tools_for`). It is
//! not mounted on the MCP hub (crates/mcp/src/shared.rs), so it keeps the
//! executors of the connection that existed at that moment. After the server
//! reconnects, the creator's catalog gets executors of the new connection; the
//! child keeps advertising tools whose every call fails.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use bruh_agents::{Agents, Build, Create, Factory, Limits, ROOT};
use bruh_config::{Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
use bruh_core::mock::{Mock, Script};
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::{Agent, Registry, ToolCtx, ToolOut};
use bruh_mcp::{ApplyState, Reconciler, StdioConnector};

const SERVER: &str = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        res = {"protocolVersion": msg["params"].get("protocolVersion", "2025-06-18"),
               "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list":
        res = {"tools": [{"name": "pid", "description": "server pid", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        res = {"content": [{"type": "text", "text": str(os.getpid())}]}
    elif mid is None:
        continue
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": res}) + "\n")
    sys.stdout.flush()
"#;

/// Builds children the way a frontend does, and keeps the registry each got.
struct RecordingFactory {
    provider: Arc<dyn bruh_core::Provider>,
    built: Mutex<Vec<(String, Registry)>>,
}

#[async_trait]
impl Factory for RecordingFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        self.built
            .lock()
            .unwrap()
            .push((build.spec.name.clone(), build.tools.clone()));
        Ok(Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
            },
        )
        .with_system(format!("base prompt\n\n{}", build.preamble)))
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}

/// Call `demo.pid` through `registry`, as an agent whose catalog it is would.
async fn call(registry: &Registry) -> (bool, String) {
    let tool = registry.snapshot().get("demo.pid").expect("demo.pid is in the catalog");
    let ToolOut::Done(done) = tool
        .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
        .await
    else {
        panic!("MCP tool deferred")
    };
    (done.is_error, done.text)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_agents_mcp_tools_fail_forever_after_the_server_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().join("server.py");
    std::fs::write(&server, SERVER).unwrap();

    let mut config = Config {
        version: 1,
        ..Config::default()
    };
    config.mcp.servers.insert(
        "demo".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "python3".into(),
                args: vec![server.to_string_lossy().into_owned()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        },
    );
    let loader = MemoryLoader::new(config);
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    // The conversation's registry, with the host's MCP servers mounted.
    let root_registry = Registry::new();
    let reconciler =
        Reconciler::start(hub.handle(), root_registry.clone(), Arc::new(StdioConnector)).await;
    reconciler.settle().await;
    assert_eq!(root_registry.names(), vec!["demo.pid"]);

    // The root spawns a child agent (what `agents.spawn` does).
    let script: Script = serde_json::from_value(serde_json::json!({ "steps": [] })).unwrap();
    let provider: Arc<dyn bruh_core::Provider> = Arc::new(Mock::new(script));
    let factory = Arc::new(RecordingFactory {
        provider: provider.clone(),
        built: Mutex::new(Vec::new()),
    });
    let agents = Agents::new(factory.clone(), root_registry.clone(), vec![], Limits::default());
    let root = Agent::new(provider.clone(), root_registry.clone(), ToolCtx { cwd: ".".into() });
    agents.attach_root(root.inbox(), None);
    agents
        .create(
            ROOT,
            Create {
                name: "worker".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: std::env::temp_dir(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    let child_registry = factory.built.lock().unwrap()[0].1.clone();
    assert!(child_registry.names().contains(&"demo.pid".to_string()));

    // Both reach the server.
    let (root_error, first_pid) = call(&root_registry).await;
    assert!(!root_error, "{first_pid}");
    let (child_error, child_pid) = call(&child_registry).await;
    assert!(!child_error, "{child_pid}");
    assert_eq!(first_pid, child_pid);
    eprintln!("before: root -> pid {first_pid}, child -> pid {child_pid}");

    // The server crashes. The reconciler notices and reconnects on its own.
    let mut statuses = reconciler.statuses();
    unsafe {
        libc::kill(first_pid.parse::<i32>().unwrap(), libc::SIGKILL);
    }
    let mut degraded = false;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = statuses.recv().await.unwrap();
            if status.id != "demo" {
                continue;
            }
            match status.state {
                ApplyState::Degraded { .. } => degraded = true,
                ApplyState::Ready { .. } if degraded => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the server did not come back");

    // The conversation's own catalog follows the new connection ...
    let (root_error, second_pid) = call(&root_registry).await;
    assert!(!root_error, "{second_pid}");
    assert_ne!(second_pid, first_pid);
    eprintln!("after reconnect: root -> pid {second_pid}");

    // ... the child's does not. What core does before each of the child's
    // model steps (refresh, then snapshot) changes nothing: it has no mount.
    for attempt in 0..3 {
        let notices = child_registry.refresh().await;
        assert!(notices.is_empty());
        assert!(child_registry.names().contains(&"demo.pid".to_string()), "still advertised");
        let (child_error, text) = call(&child_registry).await;
        eprintln!("after reconnect: child attempt {attempt} -> error={child_error}: {text}");
        assert!(child_error, "expected the stale executor to fail: {text}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    // A child created now works, which is what makes the failure look random.
    agents
        .create(
            ROOT,
            Create {
                name: "later".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: std::env::temp_dir(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    let later_registry = factory.built.lock().unwrap()[1].1.clone();
    let (later_error, later_pid) = call(&later_registry).await;
    assert!(!later_error, "{later_pid}");
    assert_eq!(later_pid, second_pid);

    agents.shutdown(Duration::from_secs(1)).await;
    reconciler.close().await;
    hub.close().await;
}
