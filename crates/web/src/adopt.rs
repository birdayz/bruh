//! The durable executor's adoption rule (RFC 0035).
//!
//! Level triggered: a startup scan and then one every [`RESCAN`] list the
//! journals the session store's index says may need work, and the server opens
//! each one it can through the same hub path a `Watch` uses. Opening recovers
//! the cut-off turn, and the conversation's driver runs it with no client
//! attached. Nothing here remembers what an earlier scan did: whatever is still
//! listed and not hosted is looked at again.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bruh_core::durable::Durable;
use futures_util::StreamExt;

use crate::Server;
use crate::proto::bruh::web::v1 as pb;

/// How often the index is looked at again.
pub(crate) const RESCAN: Duration = Duration::from_secs(30);
/// Work older than this is left alone: whoever wanted it has moved on.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Conversations opened at once.
const OPENING: usize = 4;
/// How long the first adoption waits for the host's MCP servers to apply.
const MCP_WAIT: Duration = Duration::from_secs(30);

#[cfg(test)]
type AfterSettledCheck = Box<dyn FnOnce(bool) + Send>;

/// What the scans have said already, so a journal that cannot be adopted is
/// reported once and not every [`RESCAN`].
#[derive(Default)]
pub(crate) struct Adoption {
    reported: Mutex<HashSet<PathBuf>>,
    ready: bool,
    #[cfg(test)]
    after_settled_check: Mutex<Option<AfterSettledCheck>>,
}

impl Adoption {
    #[cfg(test)]
    pub(crate) fn after_settled_check(&mut self, run: impl FnOnce(bool) + Send + 'static) {
        *self.after_settled_check.get_mut().unwrap() = Some(Box::new(run));
    }

    fn report(&self, path: &Path, message: impl FnOnce() -> String) {
        if self.reported.lock().unwrap().insert(path.to_owned()) {
            eprintln!("bruh: {}: {}", path.display(), message());
        }
    }
}

impl Server {
    /// Start the adoption job, unless `--no-resume` turned it off.
    pub(crate) fn start_adoption(self: &Arc<Self>) {
        if !self.options.adopt {
            return;
        }
        let mut adopter = self.adopter.lock().unwrap();
        if adopter.is_some() || self.shutdown.is_cancelled() {
            return;
        }
        let server = self.clone();
        *adopter = Some(tokio::spawn(async move {
            let mut adoption = Adoption::default();
            let mut tick = tokio::time::interval(RESCAN);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = server.shutdown.cancelled() => return,
                }
                server.adopt(&mut adoption).await;
            }
        }));
    }

    /// One scan: open every journal the index lists that nobody hosts.
    /// Returns how many conversations it opened.
    pub(crate) async fn adopt(self: &Arc<Self>, adoption: &mut Adoption) -> usize {
        let candidates = match self.adoptable(adoption).await {
            Ok(candidates) => candidates,
            Err(error) => {
                eprintln!("bruh: cannot list journals that need work: {error:#}");
                return 0;
            }
        };
        if candidates.is_empty() {
            return 0;
        }
        if !adoption.ready {
            self.mcp_applied().await;
            adoption.ready = true;
        }
        let adoption = &*adoption;
        futures_util::stream::iter(candidates)
            .map(|(root, listed)| async move { self.adopt_one(adoption, root, listed).await })
            .buffer_unordered(OPENING)
            .filter(|opened| std::future::ready(*opened))
            .count()
            .await
    }

    /// The roots with a journal that may need work, each with the listed
    /// journals (itself, its agents') that say so.
    async fn adoptable(
        &self,
        adoption: &Adoption,
    ) -> anyhow::Result<BTreeMap<PathBuf, Vec<PathBuf>>> {
        let store = self.store.clone();
        let listed = tokio::task::spawn_blocking(move || store.working()).await??;
        let mut roots: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for path in listed {
            let Some(root) = self.root_of(&path) else {
                continue;
            };
            let modified = std::fs::metadata(&path).and_then(|meta| meta.modified());
            let age = modified.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
            if age.is_ok_and(|age| age > MAX_AGE) {
                adoption.report(&path, || "left alone: older than 24 hours".into());
                continue;
            }
            roots.entry(root).or_default().push(path);
        }
        // Hosted here already: its own driver is the executor.
        roots.retain(|root, _| {
            self.id_for(root)
                .is_ok_and(|id| self.hub.live_any(&id).is_none())
        });
        Ok(roots)
    }

    /// The root journal of `path`: itself, or the root an agent's journal
    /// under `<sessions>/agents/<root stem>/` belongs to. `None` for a
    /// journal outside this server's directory.
    fn root_of(&self, path: &Path) -> Option<PathBuf> {
        let directory = self.options.directory.as_path();
        if path.parent() == Some(directory) {
            return Some(path.to_owned());
        }
        let agents = path.parent()?;
        let kind = agents.parent()?;
        if kind.file_name()? != "agents" || kind.parent()? != directory {
            return None;
        }
        Some(directory.join(format!("{}.jsonl", agents.file_name()?.to_str()?)))
    }

    /// Open one root. Whether it was opened.
    async fn adopt_one(&self, adoption: &Adoption, root: PathBuf, listed: Vec<PathBuf>) -> bool {
        let Some(server) = self.me.upgrade() else {
            return false;
        };
        let Ok(id) = self.id_for(&root) else {
            return false;
        };
        if self.shutdown.is_cancelled() {
            return false;
        }
        if !root.exists() {
            adoption.report(&root, || "an agent's journal has no root journal".into());
            return false;
        }
        // A journal that folds to no work (and has nothing queued) was a stale
        // entry: no need to build a whole conversation to find out. The store
        // decides again under each journal's lease before it forgets one: a
        // turn may start between this look and the forget.
        let settled = self.settled(&listed).await;
        #[cfg(test)]
        {
            let run = adoption.after_settled_check.lock().unwrap().take();
            if let Some(run) = run {
                run(settled);
            }
        }
        if settled {
            self.forget(&listed).await;
            return false;
        }
        let lease = match self.hub.acquire(&server, &id).await {
            Ok(lease) => lease,
            // Another process holds its writer lease and is its executor.
            Err(error) if error.chain().any(|e| e.is::<bruh_core::session::InUse>()) => {
                return false;
            }
            Err(error) => {
                adoption.report(&root, || format!("not adopted: {error:#}"));
                return false;
            }
        };
        // The conversation's agents replayed their journals under their
        // leases and reconciled their markers with what they found; nobody
        // else can remove one while they hold them.
        drop(lease);
        true
    }

    /// No journal in `journals` has a turn to drive, a reply owed, a
    /// background task open in it whose notice is still owed, or input
    /// waiting. A journal that cannot be read is not settled.
    async fn settled(&self, journals: &[PathBuf]) -> bool {
        let store = self.store.clone();
        let journals = journals.to_vec();
        tokio::task::spawn_blocking(move || {
            journals.iter().all(|path| {
                let Ok(loaded) = store.load(path) else {
                    return false;
                };
                let queued = store
                    .durable_inbox(path)
                    .is_some_and(|inbox| inbox.list().map_or(true, |list| !list.is_empty()));
                !Durable::fold(&loaded.records).needs_work_at(path) && !queued
            })
        })
        .await
        .unwrap_or(false)
    }

    /// Drop `journals` from the index.
    async fn forget(&self, journals: &[PathBuf]) {
        let store = self.store.clone();
        let journals = journals.to_vec();
        let _ = tokio::task::spawn_blocking(move || {
            for path in journals {
                if let Err(error) = store.forget_working(&path) {
                    eprintln!("bruh: {}: cannot forget: {error:#}", path.display());
                }
            }
        })
        .await;
    }

    /// Wait until the host's MCP servers have each been applied once (ready,
    /// failed or waiting for authorization), at most [`MCP_WAIT`]: a resumed
    /// turn that starts before them runs without tools it relied on.
    async fn mcp_applied(&self) {
        let Some(mcp) = self.factory.mcp() else {
            return;
        };
        let mut servers = mcp.subscribe();
        let applied = servers.wait_for(|servers| {
            servers
                .iter()
                .all(|s| s.state.as_known() != Some(pb::McpServerState::MCP_SERVER_STATE_APPLYING))
        });
        tokio::select! {
            _ = tokio::time::timeout(MCP_WAIT, applied) => {}
            _ = self.shutdown.cancelled() => {}
        }
    }
}
