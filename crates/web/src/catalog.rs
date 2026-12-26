//! The conversation list, live. Every process writing the session store
//! records its activity in the store's catalog, so the catalog is what is
//! watched: one poller per server, running only while someone watches, keeps
//! the latest list; each `WatchConversations` stream sends what changed since
//! it last sent. A stream that falls behind skips intermediate lists, never a
//! change: it compares against what its client already has.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bruh_core::session_store::{SessionInfo, SessionQuery};
use tokio::sync::{Notify, watch};

use crate::Server;
use crate::proto::bruh::web::v1 as pb;

/// How often the catalog is read while someone watches the list.
pub(crate) const POLL: Duration = Duration::from_secs(1);

pub(crate) type List = Arc<Vec<pb::ConversationSummary>>;

pub(crate) struct Catalog {
    latest: watch::Sender<List>,
    /// Asks the poller to read the catalog now: this server just changed it.
    nudge: Arc<Notify>,
    pub(crate) poller: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            latest: watch::Sender::new(List::default()),
            nudge: Arc::new(Notify::new()),
            poller: Mutex::new(None),
        }
    }
}

impl Catalog {
    /// Follow the latest list, starting the poller if nobody did yet.
    pub(crate) fn subscribe(&self, server: &Arc<Server>) -> watch::Receiver<List> {
        let mut poller = self.poller.lock().unwrap();
        let changes = self.latest.subscribe();
        if poller.as_ref().is_none_or(|task| task.is_finished()) {
            *poller = Some(tokio::spawn(poll(server.clone())));
        }
        changes
    }

    /// A list read just now, for everyone following.
    pub(crate) fn publish(&self, list: Vec<pb::ConversationSummary>) {
        self.latest.send_if_modified(|latest| {
            if **latest == list {
                return false;
            }
            *latest = Arc::new(list);
            true
        });
    }

    /// This server changed the catalog: read it again without waiting.
    pub(crate) fn nudge(&self) {
        self.nudge.notify_one();
    }
}

/// Reads the catalog every [`POLL`] (or when nudged) until shutdown or until
/// nobody follows the list.
async fn poll(server: Arc<Server>) {
    let catalog = &server.catalog;
    loop {
        tokio::select! {
            _ = server.shutdown.cancelled() => return,
            _ = tokio::time::sleep(POLL) => {}
            _ = catalog.nudge.notified() => {}
        }
        {
            // Under the lock `subscribe` takes: a new follower either finds
            // this poller running or starts the next one.
            let mut poller = catalog.poller.lock().unwrap();
            if catalog.latest.receiver_count() == 0 {
                *poller = None;
                return;
            }
        }
        let reading = server.clone();
        // A failed read is tried again next time; followers keep what they have.
        if let Ok(Ok(list)) = tokio::task::spawn_blocking(move || summaries(&reading)).await {
            catalog.publish(list);
        }
    }
}

/// Every conversation the store lists in the server's session directory,
/// most recent activity first.
pub(crate) fn summaries(server: &Server) -> anyhow::Result<Vec<pb::ConversationSummary>> {
    let mut query = SessionQuery {
        limit: 200,
        ..Default::default()
    };
    let mut out = vec![];
    loop {
        let page = server.store.list(&query)?;
        for entry in page.sessions {
            if entry.path.parent() != Some(server.options.directory.as_path()) {
                continue;
            }
            let Some(stem) = entry.path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let id = stem.strip_prefix("web-").unwrap_or(stem);
            if crate::valid_id(id).is_err() {
                continue;
            }
            out.push(summary(id.to_owned(), entry));
        }
        query.after = page.next;
        if query.after.is_none() {
            break;
        }
    }
    Ok(out)
}

fn summary(id: String, entry: SessionInfo) -> pb::ConversationSummary {
    let title = entry.name.clone().unwrap_or_else(|| {
        let project = std::path::Path::new(&entry.meta.cwd)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&entry.meta.cwd);
        format!("{project} conversation")
    });
    pb::ConversationSummary {
        id,
        title,
        name: entry.name,
        model: entry.meta.model,
        activity: entry.activity,
        revision: entry.revision,
        cwd: entry.meta.cwd,
        provider: crate::provider_identity::to_proto(&entry.meta.provider).into(),
        path: Some(entry.path.display().to_string()),
        ..Default::default()
    }
}

/// The ordinary socket picker can reopen known external journals even after
/// an idle owner closes. It can also join a hosted deferred journal.
pub(crate) fn add_socket_entries(server: &Server, list: &mut Vec<pb::ConversationSummary>) {
    // A read-only resume may have a durable row but no writable conversation
    // to join or park a draft in. Do not select its ephemeral owner.
    let ephemeral = |id: &str| server.hub.live(id).is_some_and(|c| c.is_ephemeral());
    list.retain_mut(|row| {
        let Some(id) = row
            .path
            .as_deref()
            .and_then(|path| server.id_for(std::path::Path::new(path)).ok())
        else {
            return true;
        };
        row.id = id;
        !ephemeral(&row.id)
    });
    let external = server.external.lock().unwrap().clone();
    let mut listed: HashSet<_> = list.iter().filter_map(|s| s.path.clone()).collect();
    for (id, path) in external {
        if !ephemeral(&id)
            && !listed.contains(path.to_string_lossy().as_ref())
            && path.is_file()
            && let Ok(mut entry) = server.store.metadata(&path)
        {
            // Use the host's registered path, not the storage backend's
            // canonical path: the terminal saves the draft by that path.
            entry.path = path;
            let row = summary(id, entry);
            listed.extend(row.path.clone());
            list.push(row);
        }
    }
    list.extend(server.hub.catalog_entries().into_iter().filter(|row| {
        row.path
            .as_ref()
            .is_some_and(|path| listed.insert(path.clone()))
    }));
    list.sort_by_key(|row| std::cmp::Reverse(row.activity));
}

/// What a client holding `sent` lacks to hold `list`; `None` if nothing.
/// `sent` becomes `list`.
pub(crate) fn changes(
    sent: &mut HashMap<String, pb::ConversationSummary>,
    list: &[pb::ConversationSummary],
) -> Option<pb::ConversationsChanged> {
    let upserted: Vec<_> = list
        .iter()
        .filter(|summary| sent.get(&summary.id) != Some(summary))
        .cloned()
        .collect();
    let listed: std::collections::HashSet<&str> = list.iter().map(|s| s.id.as_str()).collect();
    let mut removed: Vec<String> = sent
        .keys()
        .filter(|id| !listed.contains(id.as_str()))
        .cloned()
        .collect();
    if upserted.is_empty() && removed.is_empty() {
        return None;
    }
    removed.sort();
    *sent = list.iter().map(|s| (s.id.clone(), s.clone())).collect();
    Some(pb::ConversationsChanged {
        upserted,
        removed,
        ..Default::default()
    })
}
