//! Explicit developer interoperability checks, never part of ordinary offline tests.
//! Requires the separately built, real official Go SDK fixture (see its README).
#![cfg(unix)]

use crate::{HttpConnector, Reconciler, StdioConnector, catalog, stdio::ListedTool};
use async_trait::async_trait;
use bruh_config::{Config, ConfigHub, HttpMcpServer, McpServer, MemoryLoader, StdioMcpServer};
use bruh_core::{Registry, Tool, ToolCtx, ToolOut, ToolSet};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, Peer, RoleClient,
    model::{CallToolRequestParams, ProtocolVersion},
    transport::StreamableHttpClientTransport,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::process::{Child, Command};

const DEADLINE: Duration = Duration::from_secs(10);

fn binary() -> PathBuf {
    let binary = std::env::var_os("BRUH_MCP_GO_SDK_FIXTURE")
        .expect("build the official Go SDK fixture and set BRUH_MCP_GO_SDK_FIXTURE; see tests/fixtures/official-go-sdk/README.md");
    let binary = PathBuf::from(binary);
    assert!(binary.is_absolute() && binary.is_file());
    binary
}

fn command(dir: &Path, http: bool) -> Command {
    let mut command = Command::new(binary());
    command.arg("-gates").arg(dir);
    if http {
        command.arg("-http");
    }
    command.kill_on_drop(true);
    command
}

async fn http_fixture(dir: &Path, stateless: bool) -> (Child, String) {
    let mut command = command(dir, true);
    if stateless {
        command.arg("-stateless");
    }
    let child = command.spawn().unwrap();
    let endpoint = tokio::time::timeout(DEADLINE, async {
        loop {
            if let Ok(endpoint) = std::fs::read_to_string(dir.join("endpoint")) {
                break endpoint;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("SDK HTTP fixture did not become ready");
    (child, endpoint)
}

async fn names(registry: &Registry, expected: &[&str]) {
    tokio::time::timeout(DEADLINE, async {
        while registry.names() != expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {expected:?}, got {:?}", registry.names()));
}

fn trace(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("trace.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn count(events: &[Value], method: &str) -> usize {
    events
        .iter()
        .filter(|event| event["direction"] == "receive" && event["method"] == method)
        .count()
}

fn preserve_trace(dir: &Path, name: &str) {
    if let Some(destination) = std::env::var_os("BRUH_MCP_CONTRACT_TRACE_DIR") {
        let destination = PathBuf::from(destination);
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::copy(
            dir.join("trace.jsonl"),
            destination.join(format!("{name}.jsonl")),
        )
        .unwrap();
    }
}

async fn call(tool: Arc<dyn Tool>, dir: &Path) -> bruh_core::tool::Done {
    let ToolOut::Done(done) =
        tokio::time::timeout(DEADLINE, tool.run(json!({}), &ToolCtx { cwd: dir.into() }))
            .await
            .unwrap()
    else {
        panic!("contract tool deferred")
    };
    done
}

#[tokio::test]
#[ignore = "explicit official Go SDK developer contract; requires locally built fixture"]
async fn official_go_sdk_legacy_stdio_live_registry() {
    legacy(false).await;
}

#[tokio::test]
#[ignore = "explicit official Go SDK developer contract; opens loopback HTTP only"]
async fn official_go_sdk_legacy_http_live_registry() {
    legacy(true).await;
}

async fn legacy(http: bool) {
    let temp = tempfile::tempdir().unwrap();
    let mut http_child = None;
    let server = if http {
        let (child, url) = http_fixture(temp.path(), false).await;
        http_child = Some(child);
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: Some(HttpMcpServer {
                url,
                headers: BTreeMap::new(),
                transport: bruh_config::HttpMcpTransport::Auto,
                allow_insecure_http: false,
            }),
            stdio: None,
        }
    } else {
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: binary().to_string_lossy().into_owned(),
                args: vec!["-gates".into(), temp.path().to_string_lossy().into_owned()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        }
    };
    let mut desired = Config {
        version: 1,
        ..Config::default()
    };
    desired.mcp.servers.insert("sdk".into(), server);
    let loader = MemoryLoader::new(desired);
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let registry = Registry::new();
    let connector: Arc<dyn crate::Connector> = if http {
        Arc::new(HttpConnector::new(temp.path().join("auth")).unwrap())
    } else {
        Arc::new(StdioConnector)
    };
    let reconciler = Reconciler::start(hub.handle(), registry.clone(), connector).await;
    tokio::time::timeout(DEADLINE, reconciler.settle())
        .await
        .unwrap();
    names(&registry, &["sdk.authenticate"]).await;
    let before = trace(temp.path());
    assert_eq!(count(&before, "tools/call"), 0);
    assert_eq!(count(&before, "tools/list"), 1);

    // The model and client are idle: only the SDK's own server push can
    // cause either registry publication, without reconnecting or polling.
    std::fs::write(temp.path().join("expand"), "").unwrap();
    names(&registry, &["sdk.authenticate", "sdk.device_query"]).await;
    let pinned = registry.get("sdk.device_query").unwrap();
    assert_eq!(count(&trace(temp.path()), "tools/call"), 0);
    let done = call(pinned.clone(), temp.path()).await;
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(done.text, "official SDK result");
    std::fs::write(temp.path().join("retract"), "").unwrap();
    names(&registry, &["sdk.authenticate"]).await;
    assert!(registry.get("sdk.device_query").is_none());
    let events = trace(temp.path());
    assert_eq!(count(&events, "initialize"), 1);
    assert_eq!(
        count(&events, "subscriptions/listen"),
        0,
        "legacy must not subscribe"
    );
    assert_eq!(count(&events, "tools/list"), 3, "no polling or reconnect");
    assert_eq!(count(&events, "tools/call"), 1);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "start")
            .count(),
        1
    );
    let initialization = events
        .iter()
        .find(|event| event["event"] == "negotiated")
        .unwrap();
    assert_eq!(initialization["result"]["protocolVersion"], "2025-11-25");

    loader.publish(Config {
        version: 1,
        ..Config::default()
    });
    names(&registry, &[]).await;
    let done = call(pinned, temp.path()).await;
    assert!(
        done.is_error,
        "a pinned executor must be fenced on server removal"
    );
    assert!(
        done.text.contains("removed or reconfigured"),
        "{}",
        done.text
    );
    reconciler.close().await;
    hub.close().await;
    preserve_trace(
        temp.path(),
        if http { "legacy-http" } else { "legacy-stdio" },
    );
    if let Some(mut child) = http_child {
        child.kill().await.unwrap();
        let _ = child.wait().await;
    }
}

struct ContractTool {
    peer: Peer<RoleClient>,
    name: String,
}
#[async_trait]
impl Tool for ContractTool {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let result = self
            .peer
            .call_tool(
                CallToolRequestParams::new(self.name.clone())
                    .with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        ToolOut::Done(crate::stdio::translate_result(
            serde_json::to_value(result).unwrap(),
        ))
    }
}

fn tool_set(peer: &Peer<RoleClient>, definitions: Vec<ListedTool>) -> ToolSet {
    let mut tools = ToolSet::new();
    for definition in definitions {
        tools.push(
            Arc::new(ContractTool {
                peer: peer.clone(),
                name: definition.remote_name,
            }),
            definition.def,
        );
    }
    tools
}

#[tokio::test]
#[ignore = "explicit official Go SDK developer contract; modern low-level lifecycle only"]
async fn official_go_sdk_modern_stdio_shared_refresh_registry() {
    modern(false).await;
}

#[tokio::test]
#[ignore = "explicit official Go SDK developer contract; modern low-level lifecycle and loopback HTTP"]
async fn official_go_sdk_modern_http_shared_refresh_registry() {
    modern(true).await;
}

async fn modern(http: bool) {
    let temp = tempfile::tempdir().unwrap();
    let (handler, mut changes) = catalog::Handler::new();
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    let mut child;
    // Same shared catalog code as production. Only lifecycle selection and
    // tiny test tool executors differ: production startup remains initialize.
    let service = if http {
        let (http_child, endpoint) = http_fixture(temp.path(), true).await;
        child = http_child;
        let _ = rustls::crypto::ring::default_provider().install_default();
        tokio::time::timeout(
            DEADLINE,
            handler
                .serve_with_lifecycle(StreamableHttpClientTransport::from_uri(endpoint), lifecycle),
        )
        .await
        .expect("official SDK modern HTTP discovery timed out")
        .unwrap()
    } else {
        child = command(temp.path(), false)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        tokio::time::timeout(
            DEADLINE,
            handler.serve_with_lifecycle((stdout, stdin), lifecycle),
        )
        .await
        .expect("official SDK modern stdio discovery timed out")
        .unwrap()
    };
    let peer = service.peer().clone();
    assert_eq!(
        peer.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2026_07_28
    );
    let refresh = catalog::Refresh::default();
    tokio::time::timeout(DEADLINE, refresh.listen(&peer, &mut changes, None))
        .await
        .unwrap()
        .unwrap();
    let definitions = tokio::time::timeout(DEADLINE, crate::http::list("sdk", &peer))
        .await
        .expect("official SDK initial tools/list timed out")
        .unwrap();
    changes.check().unwrap();
    let registry = Registry::new();
    let source = registry
        .register_set(tool_set(&peer, definitions.tools.clone()))
        .unwrap();
    let build_peer = peer.clone();
    let mut updates = refresh.start(
        "sdk".into(),
        peer,
        changes,
        None,
        definitions.tools,
        move |definitions| Some(tool_set(&build_peer, definitions)),
        |error| panic!("SDK contract refresh failed: {error}"),
    );
    let publisher = tokio::spawn(async move {
        while let Some(catalog) = updates.recv().await {
            if let Some(tools) = catalog.tools {
                source.set(tools).unwrap();
            }
        }
    });
    names(&registry, &["sdk.authenticate"]).await;
    let before = trace(temp.path());
    assert_eq!(count(&before, "subscriptions/listen"), 1);
    assert_eq!(count(&before, "tools/call"), 0);
    let methods: Vec<_> = before
        .iter()
        .filter(|event| event["direction"] == "receive")
        .map(|event| event["method"].as_str().unwrap())
        .collect();
    assert!(
        methods
            .iter()
            .position(|&method| method == "subscriptions/listen")
            .unwrap()
            < methods
                .iter()
                .position(|&method| method == "tools/list")
                .unwrap()
    );
    std::fs::write(temp.path().join("expand"), "").unwrap();
    names(&registry, &["sdk.authenticate", "sdk.device_query"]).await;
    assert_eq!(count(&trace(temp.path()), "tools/call"), 0);
    let done = call(registry.get("sdk.device_query").unwrap(), temp.path()).await;
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(done.text, "official SDK result");
    std::fs::write(temp.path().join("retract"), "").unwrap();
    names(&registry, &["sdk.authenticate"]).await;
    let events = trace(temp.path());
    assert_eq!(count(&events, "initialize"), 0);
    assert_eq!(count(&events, "server/discover"), 1);
    assert_eq!(count(&events, "tools/list"), 3);
    assert_eq!(count(&events, "subscriptions/listen"), 1);
    let notifications: Vec<_> = events
        .iter()
        .filter(|event| {
            event["direction"] == "send" && event["method"] == "notifications/tools/list_changed"
        })
        .collect();
    assert_eq!(notifications.len(), 2);
    for notification in notifications {
        assert!(
            !notification["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"].is_null(),
            "modern SDK must tag every change with its actual subscription: {notification}"
        );
    }
    refresh.close().await;
    publisher.await.unwrap();
    let _ = service.cancel().await;
    preserve_trace(
        temp.path(),
        if http { "modern-http" } else { "modern-stdio" },
    );
    child.kill().await.unwrap();
    let _ = child.wait().await;
}
