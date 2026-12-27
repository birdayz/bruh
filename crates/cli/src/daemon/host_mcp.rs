//! The daemon's MCP servers: one reconciler for every conversation it hosts.
//! See "One set of servers per host" in `docs/specs/mcp.md`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use bruh_config::runtime::{Retirement, Runtime};
use bruh_config::{Config, ConfigHandle};

use super::Notice;

pub(crate) struct HostMcp {
    /// `None` once closed: later conversations get no MCP tools.
    reconciler: Mutex<Option<bruh_mcp::Reconciler>>,
    runtime: bruh_mcp::RuntimeHandle,
    pub(super) view: Arc<dyn bruh_web::McpServers>,
    elicitation: Arc<bruh_mcp::ElicitationRouter>,
    owner: Mutex<Option<Runtime<Config>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl HostMcp {
    /// Start every configured server. Returns once each has its first setup
    /// attempt under way, never waiting for one to finish.
    pub(crate) async fn start(
        config: &ConfigHandle<Config>,
        cwd: PathBuf,
        notice: Notice,
    ) -> Result<Self> {
        let mut owner = Runtime::new((*config.current().value).clone(), ["mcp", "featureflags"]);
        let section = owner.try_reconciled(
            "mcp",
            move |config| super::session_mcp(config, &cwd),
            Retirement::Revoke,
        )?;
        let exposure = owner.project(
            "featureflags",
            |config| config.featureflags.tools_mcp_only,
            bruh_mcp::exposure,
        )?;
        let config_notice = notice.clone();
        let diagnostics = crate::configuration::diagnostics(&owner, move |message| {
            config_notice(message);
        });
        owner.attach(config.clone())?;
        owner.settle(config).await?;
        let elicitation = Arc::new(bruh_mcp::ElicitationRouter::new(None));
        let mcp_notice = notice.clone();
        let connector = Arc::new(
            bruh_mcp::HttpConnector::new(bruh_mcp::HttpConnector::default_auth_directory())?
                .with_diagnostics(move |message| mcp_notice(message))
                .with_elicitation(elicitation.clone()),
        );
        let reconciler =
            bruh_mcp::Reconciler::start_shared(section, connector, exposure, elicitation.clone())
                .await;
        let runtime = reconciler.runtime();
        let log = tokio::spawn(log_states(runtime.subscribe(), notice));
        let view = Arc::new(super::DaemonMcp::new(runtime.clone(), config.clone()));
        Ok(Self {
            reconciler: Mutex::new(Some(reconciler)),
            runtime,
            view,
            elicitation,
            owner: Mutex::new(Some(owner)),
            tasks: Mutex::new(vec![diagnostics, log]),
        })
    }

    /// Publish the servers' tools into a conversation's registry, wrapped for
    /// its secrets, until the mount is dropped.
    pub(crate) fn mount(
        &self,
        registry: &bruh_core::Registry,
        secrets: Option<Arc<bruh_secrets::SecretBroker>>,
    ) -> Option<bruh_mcp::Mount> {
        self.reconciler
            .lock()
            .unwrap()
            .as_ref()
            .map(|reconciler| reconciler.mount(registry, secrets))
    }

    pub(crate) fn runtime(&self) -> bruh_mcp::RuntimeHandle {
        self.runtime.clone()
    }

    pub(crate) fn elicitation(&self) -> Arc<bruh_mcp::ElicitationRouter> {
        self.elicitation.clone()
    }

    /// After every conversation has closed: stop every server and wait for it.
    pub(crate) async fn close(&self) {
        let reconciler = self.reconciler.lock().unwrap().take();
        if let Some(reconciler) = reconciler {
            reconciler.close().await;
        }
        let owner = self.owner.lock().unwrap().take();
        if let Some(owner) = owner {
            owner.close().await;
        }
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
    }
}

impl Drop for HostMcp {
    fn drop(&mut self) {
        for task in self.tasks.get_mut().unwrap().drain(..) {
            task.abort();
        }
    }
}

/// Each server's state changes, once for the whole daemon.
async fn log_states(
    mut snapshots: tokio::sync::watch::Receiver<Arc<bruh_mcp::RuntimeSnapshot>>,
    notice: Notice,
) {
    let mut shown = std::collections::BTreeMap::new();
    loop {
        let snapshot = snapshots.borrow_and_update().clone();
        for server in &snapshot.servers {
            let state = (server.generation, server.state.clone());
            if shown.get(&server.id) != Some(&state) {
                notice(format!("MCP {}: {:?}", server.id, server.state));
                shown.insert(server.id.clone(), state);
            }
        }
        shown.retain(|id, _| snapshot.servers.iter().any(|server| &server.id == id));
        if snapshots.changed().await.is_err() {
            return;
        }
    }
}
