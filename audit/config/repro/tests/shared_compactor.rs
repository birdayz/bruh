//! Reproduction (finding 5, effect): agents that are given clones of one
//! `Managed<compaction::Instance>` share one engine and its mutex
//! (crates/core/src/compaction.rs:279-282, 317-324, 556-564). The frontends hand
//! the same handle to the root and to the factory of every child agent
//! (crates/cli/src/daemon.rs:719 and 754, crates/cli/src/lib.rs:1662 and 1686,
//! crates/cli/src/agents.rs:120 and 144), while docs/specs/configuration.md says
//! "Each agent owns its own managed compactor generations".

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use bruh_core::compaction::{Instance, Trigger, Triggers};
use bruh_core::interceptor::InterceptorCx;
use bruh_core::managed::Managed;
use bruh_core::mock::{Mock, Script};
use bruh_core::{Agent, Compactor, Item, Registry, ToolCtx};
use tokio::sync::Notify;

/// An engine whose compaction takes a while, like a multi-request summary.
struct Slow {
    log: Arc<Mutex<Vec<&'static str>>>,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Compactor for Slow {
    async fn compact(
        &mut self,
        _history: &[Item],
        _cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        self.log.lock().unwrap().push("start");
        self.started.notify_one();
        self.release.notified().await;
        self.log.lock().unwrap().push("end");
        Ok(None)
    }
}

fn agent(shared: &Managed<Instance>) -> Agent {
    let script: Script = serde_json::from_value(serde_json::json!({ "steps": [] })).unwrap();
    let provider: Arc<dyn bruh_core::Provider> = Arc::new(Mock::new(script));
    let handle = shared.clone();
    Agent::new(provider, Registry::new(), ToolCtx { cwd: ".".into() })
        .with_system("BASE")
        // What crates/cli/src/agents.rs:144 and crates/cli/src/daemon.rs:753-755 do.
        .with_plugin("compaction", move |host| host.managed_compactor(handle))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_sharing_the_handle_serialize_on_one_engine() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let shared = Managed::fixed(Instance::new(
        Slow {
            log: log.clone(),
            started: started.clone(),
            release: release.clone(),
        },
        Triggers::fixed(Trigger::default()),
    ));
    let mut root = agent(&shared);
    let mut child = agent(&shared);

    let root_task = tokio::spawn(async move {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        root.compact(&tx).await.map(|_| ())
    });
    started.notified().await;

    // The child needs to compact while the root's compaction is under way.
    let child_task = tokio::spawn(async move {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        child.compact(&tx).await.map(|_| ())
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let while_root_runs = log.lock().unwrap().clone();
    eprintln!("while the root's compaction runs: {while_root_runs:?}");
    assert_eq!(
        while_root_runs,
        ["start"],
        "the child's compaction waits for the root's: one engine, one mutex"
    );

    release.notify_one();
    root_task.await.unwrap().unwrap();
    started.notified().await;
    release.notify_one();
    child_task.await.unwrap().unwrap();
    assert_eq!(*log.lock().unwrap(), ["start", "end", "start", "end"]);
}
