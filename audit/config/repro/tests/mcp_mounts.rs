//! Reproduction: `shared::Source::set` (crates/mcp/src/shared.rs:160-171, 201-229)
//! is not all-or-nothing across mounts, and the reconciler treats the partial
//! result as a failed generation (crates/mcp/src/lib.rs:1285, 1363-1380 and
//! 768-778, 1484-1534).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bruh_config::{Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
use bruh_core::tool::{Async, Concurrency};
use bruh_core::{Registry, Tool, ToolCtx, ToolDef, ToolOut, ToolSet};
use bruh_mcp::{
    ApplyState, Cancellation, Catalog, ConnectError, Connected, Connection, Connector, Reconciler,
    Status,
};
use tokio::sync::{broadcast, mpsc, oneshot};

struct Stub;

#[async_trait]
impl Tool for Stub {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::ok("ok")
    }
}

fn def(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "remote".into(),
        parameters: serde_json::json!({"type": "object"}),
        asyncness: Async::Never,
        concurrency: Concurrency::Exclusive,
    }
}

fn tools(name: &str) -> ToolSet {
    ToolSet::one(Arc::new(Stub), def(name))
}

fn server(command: &str) -> McpServer {
    McpServer {
        enabled: true,
        catalog_ttl_seconds: None,
        http: None,
        stdio: Some(StdioMcpServer {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
        }),
    }
}

fn configured(entries: &[(&str, &str)]) -> Config {
    let mut config = Config {
        version: 1,
        ..Config::default()
    };
    for (id, command) in entries {
        config.mcp.servers.insert((*id).into(), server(command));
    }
    config
}

struct FakeConnection {
    revoked: Arc<AtomicBool>,
    closes: Arc<AtomicUsize>,
}

#[async_trait]
impl Connection for FakeConnection {
    fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
    }
    async fn close(&self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

struct Request {
    generation: u64,
    answer: oneshot::Sender<Result<Connected, ConnectError>>,
}

struct FakeConnector {
    requests: mpsc::UnboundedSender<Request>,
}

#[async_trait]
impl Connector for FakeConnector {
    async fn connect(
        &self,
        _id: &str,
        _config: &McpServer,
        generation: u64,
        mut cancellation: Cancellation,
    ) -> Result<Connected, ConnectError> {
        let (answer, result) = oneshot::channel();
        self.requests.send(Request { generation, answer }).unwrap();
        tokio::select! {
            result = result => result.unwrap(),
            _ = cancellation.cancelled() => Err(ConnectError::new("MCP initialization cancelled")),
        }
    }
}

async fn next_state(
    statuses: &mut broadcast::Receiver<Status>,
    id: &str,
    wanted: fn(&ApplyState) -> bool,
) -> Status {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = statuses.recv().await.unwrap();
            if status.id == id && wanted(&status.state) {
                return status;
            }
        }
    })
    .await
    .expect("reconciler did not reach expected state")
}

/// A conversation whose registry already owns the name `docs.query` is mounted
/// beside an ordinary one. Spec (mcp.md, tools.md): a publication is
/// all-or-nothing; a failed setup publishes no tools. shared.rs:133-134 says a
/// collision "keeps the server out of this registry only".
///
/// Observed: the ordinary registry receives the tools, the connection behind
/// them is revoked, the generation is DEGRADED and retries forever.
#[tokio::test]
async fn one_colliding_mount_fails_the_generation_and_leaves_revoked_tools_published() {
    let loader = MemoryLoader::new(configured(&[]));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let plain = Registry::new();
    let (requests, mut request_rx) = mpsc::unbounded_channel();
    let reconciler =
        Reconciler::start(hub.handle(), plain.clone(), Arc::new(FakeConnector { requests })).await;
    let mut statuses = reconciler.statuses();

    // Another conversation of the same host, with its own tool of that name.
    let colliding = Registry::new();
    colliding.register(Arc::new(Stub), def("docs.query")).unwrap();
    let _mount = reconciler.mount(&colliding, None);

    loader.publish(configured(&[("docs", "one")]));
    hub.handle().settle().await.unwrap();
    let request = request_rx.recv().await.unwrap();
    let first_generation = request.generation;
    let revoked = Arc::new(AtomicBool::new(false));
    let closes = Arc::new(AtomicUsize::new(0));
    request
        .answer
        .send(Ok(Connected::new(
            tools("docs.query"),
            Arc::new(FakeConnection {
                revoked: revoked.clone(),
                closes: closes.clone(),
            }),
        )))
        .ok()
        .unwrap();
    let status = next_state(&mut statuses, "docs", |state| {
        matches!(state, ApplyState::Ready { .. } | ApplyState::Degraded { .. })
    })
    .await;
    eprintln!("status after first setup: {:?}", status.state);
    eprintln!("plain registry: {:?}", plain.names());
    eprintln!("colliding registry: {:?}", colliding.names());
    eprintln!("connection revoked: {}", revoked.load(Ordering::SeqCst));

    // The generation failed ...
    assert!(matches!(status.state, ApplyState::Degraded { .. }));
    assert!(revoked.load(Ordering::SeqCst), "the connection was revoked");
    // ... yet its tools are published in the other conversation's registry,
    // bound to the connection that was just revoked.
    assert_eq!(plain.names(), ["docs.query"]);

    // And it never converges: the same generation is set up again and again.
    let retry = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
        .await
        .expect("no retry")
        .unwrap();
    assert_eq!(retry.generation, first_generation);
    let revoked2 = Arc::new(AtomicBool::new(false));
    retry
        .answer
        .send(Ok(Connected::new(
            tools("docs.query"),
            Arc::new(FakeConnection {
                revoked: revoked2.clone(),
                closes: closes.clone(),
            }),
        )))
        .ok()
        .unwrap();
    let status = next_state(&mut statuses, "docs", |state| {
        matches!(state, ApplyState::Ready { .. } | ApplyState::Degraded { .. })
    })
    .await;
    eprintln!("status after second setup: {:?}", status.state);
    assert!(matches!(status.state, ApplyState::Degraded { .. }));
    assert!(revoked2.load(Ordering::SeqCst));
    assert_eq!(plain.names(), ["docs.query"]);

    reconciler.close().await;
    hub.close().await;
}

/// The server is READY and serving one conversation. A second conversation,
/// whose registry owns the same name, is opened afterwards: mounting ignores
/// the collision (shared.rs:133-135). The next catalog publication of the
/// server (a `list_changed` refresh, a TTL rediscovery) is then rejected by
/// that one mount, and the reconciler revokes the healthy connection for
/// everyone.
#[tokio::test]
async fn a_later_colliding_mount_takes_a_ready_server_down_at_its_next_catalog() {
    let loader = MemoryLoader::new(configured(&[]));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let plain = Registry::new();
    let (requests, mut request_rx) = mpsc::unbounded_channel();
    let reconciler =
        Reconciler::start(hub.handle(), plain.clone(), Arc::new(FakeConnector { requests })).await;
    let mut statuses = reconciler.statuses();

    loader.publish(configured(&[("docs", "one")]));
    hub.handle().settle().await.unwrap();
    let request = request_rx.recv().await.unwrap();
    let revoked = Arc::new(AtomicBool::new(false));
    let closes = Arc::new(AtomicUsize::new(0));
    let (updates, catalogs) = mpsc::channel::<Catalog>(1);
    request
        .answer
        .send(Ok(Connected::new(
            tools("docs.query"),
            Arc::new(FakeConnection {
                revoked: revoked.clone(),
                closes: closes.clone(),
            }),
        )
        .with_catalogs(catalogs)))
        .ok()
        .unwrap();
    next_state(&mut statuses, "docs", |state| {
        matches!(state, ApplyState::Ready { .. })
    })
    .await;
    assert_eq!(plain.names(), ["docs.query"]);
    assert!(!revoked.load(Ordering::SeqCst));

    // A new conversation with a tool of the same name is opened.
    let colliding = Registry::new();
    colliding.register(Arc::new(Stub), def("docs.query")).unwrap();
    let _mount = reconciler.mount(&colliding, None);
    assert_eq!(plain.names(), ["docs.query"], "mounting alone changes nothing");
    assert!(!revoked.load(Ordering::SeqCst));

    // The server republishes the very same catalog.
    updates.send(Catalog::from(tools("docs.query"))).await.unwrap();
    let status = next_state(&mut statuses, "docs", |state| {
        matches!(state, ApplyState::Degraded { .. })
    })
    .await;
    eprintln!("status after refresh: {:?}", status.state);
    eprintln!("plain registry: {:?}", plain.names());
    assert!(revoked.load(Ordering::SeqCst), "the healthy connection was revoked");
    assert!(plain.names().is_empty(), "the first conversation lost the server's tools");

    reconciler.close().await;
    hub.close().await;
}

/// After a rejected publication the hub keeps the rejected set
/// (shared.rs:169 runs before `publish_all`), so a conversation opened later is
/// handed the tools of the connection that was revoked.
#[tokio::test]
async fn a_registry_mounted_after_the_rejection_receives_the_revoked_tools() {
    let loader = MemoryLoader::new(configured(&[]));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let plain = Registry::new();
    let (requests, mut request_rx) = mpsc::unbounded_channel();
    let reconciler =
        Reconciler::start(hub.handle(), plain.clone(), Arc::new(FakeConnector { requests })).await;
    let mut statuses = reconciler.statuses();
    let colliding = Registry::new();
    colliding.register(Arc::new(Stub), def("docs.query")).unwrap();
    let _mount = reconciler.mount(&colliding, None);

    loader.publish(configured(&[("docs", "one")]));
    hub.handle().settle().await.unwrap();
    let request = request_rx.recv().await.unwrap();
    let revoked = Arc::new(AtomicBool::new(false));
    request
        .answer
        .send(Ok(Connected::new(
            tools("docs.query"),
            Arc::new(FakeConnection {
                revoked: revoked.clone(),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
        )))
        .ok()
        .unwrap();
    next_state(&mut statuses, "docs", |state| {
        matches!(state, ApplyState::Degraded { .. })
    })
    .await;
    assert!(revoked.load(Ordering::SeqCst));

    // A third conversation is opened while the server is DEGRADED.
    let late = Registry::new();
    let _late_mount = reconciler.mount(&late, None);
    eprintln!("registry mounted after the rejection: {:?}", late.names());
    assert_eq!(late.names(), ["docs.query"], "it advertises the revoked connection's tools");

    reconciler.close().await;
    hub.close().await;
}
