//! A child agent's MCP tools follow the host's servers (issue #104): a child
//! mounts the hub itself rather than copying the executors of the connection
//! that existed when it was created. See `docs/specs/mcp.md`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use bruh_agents::{Agents, Build, Create, Factory, Limits, ROOT};
use bruh_config::{Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
use bruh_core::mock::{Mock, Script};
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::{Agent, Registry, ToolCtx, ToolOut};

use crate::{ApplyState, Reconciler, StdioConnector};

/// Answers with its own pid, as tool `$NAME` (default `pid`); also offers
/// `added` once `$FIXTURE/more` exists.
const SERVER: &str = r#"
reply() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}
while read -r request; do
    id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    [ -n "$id" ] || continue
    case "$request" in
        *'"method":"initialize"'*)
            reply "$id" '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"pid","version":"1"}}' ;;
        *'"method":"tools/list"'*)
            if [ -f "$FIXTURE/more" ]; then
                reply "$id" "{\"tools\":[{\"name\":\"${NAME:-pid}\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"added\",\"inputSchema\":{\"type\":\"object\"}}]}"
            else
                reply "$id" "{\"tools\":[{\"name\":\"${NAME:-pid}\",\"inputSchema\":{\"type\":\"object\"}}]}"
            fi ;;
        *'"method":"tools/call"'*)
            reply "$id" "{\"content\":[{\"type\":\"text\",\"text\":\"$$\"}]}" ;;
        *) reply "$id" '{}' ;;
    esac
done
"#;

/// Stands in for `script`: with a coordinator in the catalog, every agent
/// registers its own nested tools (`agents.list`, ...).
struct Coordinator;

#[async_trait]
impl bruh_core::execution::Coordinator for Coordinator {
    async fn execute(
        &self,
        _: serde_json::Value,
        _: Arc<dyn bruh_core::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        Err("not used".into())
    }
}

#[async_trait]
impl bruh_core::Tool for Coordinator {
    fn coordinator(&self) -> Option<&dyn bruh_core::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::err("not used")
    }
}

/// Builds agents as a frontend does, and keeps each one's registry.
struct Recording {
    provider: Arc<dyn bruh_core::Provider>,
    built: Mutex<BTreeMap<String, Registry>>,
    journals: Journals,
}

#[async_trait]
impl Factory for Recording {
    async fn build(&self, build: Build) -> Result<Agent> {
        self.built
            .lock()
            .unwrap()
            .insert(build.spec.name.clone(), build.tools.clone());
        Ok(Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
            },
        ))
    }
    fn create_journal(&self, path: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.journals
            .lock()
            .unwrap()
            .insert(path.to_owned(), Vec::new());
        Ok(Box::new(Journal {
            path: path.to_owned(),
            journals: self.journals.clone(),
        }))
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let records = self.journals.lock().unwrap()[path].clone();
        Ok((
            Box::new(Journal {
                path: path.to_owned(),
                journals: self.journals.clone(),
            }),
            records,
        ))
    }
}

type Journals = Arc<Mutex<BTreeMap<PathBuf, Vec<SessionRecord>>>>;

/// An agent's journal, kept in memory across the test's two "processes".
struct Journal {
    path: PathBuf,
    journals: Journals,
}

impl SessionWriter for Journal {
    fn path(&self) -> &Path {
        &self.path
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.journals
            .lock()
            .unwrap()
            .entry(self.path.clone())
            .or_default()
            .extend_from_slice(records);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Recording {
    fn registry(&self, name: &str) -> Registry {
        self.built.lock().unwrap()[name].clone()
    }
}

/// Call `name` through `registry` as a model step would: refresh, snapshot,
/// run. Returns the server's pid, or the failure.
async fn call(registry: &Registry, name: &str) -> Result<String, String> {
    registry.refresh().await;
    let tool = registry
        .snapshot()
        .get(name)
        .ok_or_else(|| format!("`{name}` is not in the catalog"))?;
    let ToolOut::Done(done) = tool
        .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
        .await
    else {
        panic!("MCP tool deferred")
    };
    if done.is_error {
        Err(done.text)
    } else {
        Ok(done.text)
    }
}

fn create(name: &str, tools: Option<Vec<String>>) -> Create {
    Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: std::env::temp_dir(),
        computer: None,
        tools,
    }
}

/// Kill the server and wait until the reconciler has reconnected it.
async fn crash(reconciler: &Reconciler, pid: &str) {
    let mut statuses = reconciler.statuses();
    // SAFETY: signalling a pid our own server process reported.
    unsafe {
        libc::kill(pid.parse::<i32>().unwrap(), libc::SIGKILL);
    }
    let mut degraded = false;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = statuses.recv().await.unwrap();
            match status.state {
                ApplyState::Degraded { .. } => degraded = true,
                ApplyState::Ready { .. } if degraded => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the server did not come back");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_agents_mcp_tools_follow_reconnects_and_later_tools() {
    let temp = tempfile::tempdir().unwrap();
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
                command: "/bin/sh".into(),
                args: vec!["-c".into(), SERVER.into()],
                cwd: None,
                env: BTreeMap::from([(
                    "FIXTURE".into(),
                    temp.path().to_string_lossy().into_owned(),
                )]),
            }),
        },
    );
    let demo = config.mcp.servers["demo"].clone();
    // A second server whose tool takes the name of an agent's own tool
    // (`agents.list`): refused in each child's mount, never failing a spawn.
    let mut colliding = demo.clone();
    colliding
        .stdio
        .as_mut()
        .unwrap()
        .env
        .insert("NAME".into(), "list".into());
    config.mcp.servers.insert("agents".into(), colliding);
    let loader = MemoryLoader::new(config.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let root_registry = Registry::new();
    root_registry
        .register(
            Arc::new(Coordinator),
            bruh_core::ToolDef {
                name: "script".into(),
                description: "coordinator".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Default::default(),
                concurrency: Default::default(),
            },
        )
        .unwrap();
    let reconciler = Reconciler::start(
        hub.handle(),
        root_registry.clone(),
        Arc::new(StdioConnector),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), reconciler.settle())
        .await
        .expect("the server did not start");
    assert!(root_registry.get("agents.list").is_some());
    assert!(root_registry.get("demo.pid").is_some());

    let script: Script = serde_json::from_value(serde_json::json!({ "steps": [] })).unwrap();
    let provider: Arc<dyn bruh_core::Provider> = Arc::new(Mock::new(script));
    let factory = Arc::new(Recording {
        provider: provider.clone(),
        built: Mutex::new(BTreeMap::new()),
        journals: Journals::default(),
    });
    let agents = Agents::new(
        factory.clone(),
        root_registry.clone(),
        vec![],
        Limits::default(),
    );
    let root = Agent::new(provider, root_registry.clone(), ToolCtx { cwd: ".".into() });
    agents.attach_root(root.inbox(), None);
    agents.create(ROOT, create("worker", None)).await.unwrap();
    agents
        .create(ROOT, create("narrow", Some(vec!["demo.pid".into()])))
        .await
        .unwrap();
    agents
        .create("worker", create("grandchild", None))
        .await
        .unwrap();
    // A grandchild under a narrowed creator, with `tools` left out, gets
    // only its creator's selection: never an MCP tool its creator lacks.
    agents
        .create("narrow", create("under-narrow", None))
        .await
        .unwrap();
    let under_narrow = factory.registry("under-narrow");
    let worker = factory.registry("worker");
    let narrow = factory.registry("narrow");
    let grandchild = factory.registry("grandchild");

    let first = call(&root_registry, "demo.pid").await.unwrap();
    for registry in [&worker, &narrow, &grandchild] {
        assert_eq!(call(registry, "demo.pid").await.unwrap(), first);
    }

    // The server crashes and the reconciler reconnects it, now offering one
    // more tool. Every agent follows the new connection.
    std::fs::write(temp.path().join("more"), "").unwrap();
    crash(&reconciler, &first).await;
    let second = call(&root_registry, "demo.pid").await.unwrap();
    assert_ne!(second, first);
    for registry in [&worker, &narrow, &grandchild] {
        assert_eq!(call(registry, "demo.pid").await, Ok(second.clone()));
    }
    // A tool added later reaches every child, except one whose selection
    // leaves it out.
    assert_eq!(call(&worker, "demo.added").await, Ok(second.clone()));
    assert_eq!(call(&grandchild, "demo.added").await, Ok(second.clone()));
    assert!(!narrow.names().contains(&"demo.added".to_string()));
    assert_eq!(call(&under_narrow, "demo.pid").await, Ok(second.clone()));
    assert!(!under_narrow.names().contains(&"demo.added".to_string()));
    assert!(
        under_narrow
            .get("agents.list")
            .is_none_or(|tool| tool.mcp_origin().is_none())
    );
    // A child created after the reconnect, from a creator whose catalog no
    // longer holds the old generation, gets the new one and nothing else.
    agents.create(ROOT, create("late", None)).await.unwrap();
    let late = factory.registry("late");
    let mcp: Vec<String> = late
        .names()
        .into_iter()
        .filter(|name| name.starts_with("demo."))
        .collect();
    assert_eq!(mcp, vec!["demo.added", "demo.pid"]);
    assert_eq!(call(&late, "demo.pid").await, Ok(second.clone()));

    // The agent's own `agents.list` kept its name in every child.
    for registry in [&worker, &grandchild, &late] {
        assert!(registry.get("agents.list").unwrap().mcp_origin().is_none());
    }

    // Removing the server from the config revokes it in every child; adding
    // it back reaches them again.
    let has_demo = |registry: &Registry| {
        registry
            .names()
            .iter()
            .any(|name| name.starts_with("demo."))
    };
    config.mcp.servers.remove("demo");
    loader.publish(config.clone());
    tokio::time::timeout(Duration::from_secs(10), async {
        while has_demo(&worker) || has_demo(&grandchild) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a removed server lingered in a child");
    config.mcp.servers.insert("demo".into(), demo);
    loader.publish(config.clone());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !worker.names().contains(&"demo.pid".to_string()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a server added back did not reach the child");
    let second = call(&root_registry, "demo.pid").await.unwrap();
    assert_eq!(call(&worker, "demo.pid").await, Ok(second.clone()));

    // Deleting an agent drops its mount: its registry stops offering them.
    agents.delete(None, "narrow").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while narrow.names().contains(&"demo.pid".to_string()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a deleted agent kept its MCP mount");
    assert_eq!(call(&worker, "demo.pid").await, Ok(second));

    agents.shutdown(Duration::from_secs(1)).await;
    reconciler.close().await;
    hub.close().await;
}

/// A child restored from its journal (a reopened session) mounts the hub as a
/// created one does: it reaches the server and follows a reconnect.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_child_agent_mounts_the_hub_and_follows_reconnects() {
    let temp = tempfile::tempdir().unwrap();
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
                command: "/bin/sh".into(),
                args: vec!["-c".into(), SERVER.into()],
                cwd: None,
                env: BTreeMap::from([(
                    "FIXTURE".into(),
                    temp.path().to_string_lossy().into_owned(),
                )]),
            }),
        },
    );
    let hub = ConfigHub::start(MemoryLoader::new(config)).await.unwrap();
    let root_registry = Registry::new();
    let reconciler = Reconciler::start(
        hub.handle(),
        root_registry.clone(),
        Arc::new(StdioConnector),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), reconciler.settle())
        .await
        .expect("the server did not start");

    let script: Script = serde_json::from_value(serde_json::json!({ "steps": [] })).unwrap();
    let provider: Arc<dyn bruh_core::Provider> = Arc::new(Mock::new(script));
    let factory = Arc::new(Recording {
        provider: provider.clone(),
        built: Mutex::new(BTreeMap::new()),
        journals: Journals::default(),
    });
    let journal = temp.path().join("sessions").join("root.jsonl");
    let first = Agents::new(
        factory.clone(),
        root_registry.clone(),
        vec![],
        Limits::default(),
    );
    let root = Agent::new(
        provider.clone(),
        root_registry.clone(),
        ToolCtx { cwd: ".".into() },
    );
    first.attach_root(root.inbox(), Some(&journal));
    first.create(ROOT, create("worker", None)).await.unwrap();
    let created = factory.registry("worker");
    let pid = call(&created, "demo.pid").await.unwrap();

    // A second process: a fresh table for the same root journal.
    let again = Agents::new(
        factory.clone(),
        root_registry.clone(),
        vec![],
        Limits::default(),
    );
    first.attach_root(bruh_core::inbox::Inbox::new(), None);
    first.shutdown(Duration::from_secs(1)).await;
    let root = Agent::new(provider, root_registry.clone(), ToolCtx { cwd: ".".into() });
    again.attach_root(root.inbox(), Some(&journal));
    let (restored, failed) = again.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    let restored = factory.registry("worker");
    assert_eq!(call(&restored, "demo.pid").await, Ok(pid.clone()));

    crash(&reconciler, &pid).await;
    let second = call(&root_registry, "demo.pid").await.unwrap();
    assert_ne!(second, pid);
    assert_eq!(call(&restored, "demo.pid").await, Ok(second));

    again.shutdown(Duration::from_secs(1)).await;
    reconciler.close().await;
    hub.close().await;
}
