//! Session-name writes are metadata IO, never work for the agent's inbox.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use bruh_proto::pb;
use tokio::sync::mpsc;

use crate::link::Sessions;

#[derive(Clone)]
struct Request {
    id: u64,
    path: PathBuf,
    name: Option<String>,
}

/// The worker's queue: renames, and markers that report when every rename
/// queued before them has finished.
enum Job {
    Rename(Request),
    Barrier(tokio::sync::oneshot::Sender<()>),
}

/// The result of one metadata write, to be folded by the terminal.
pub struct Saved {
    request: Request,
    before: Option<Option<String>>,
    pub result: Result<Option<String>, String>,
    /// Metadata revision confirmed by a successful rename, including a clear.
    pub revision: Option<u64>,
}

impl Saved {
    pub fn path(&self) -> &Path {
        &self.request.path
    }
}

impl crate::Ui {
    pub(super) fn session_name_changed(
        &mut self,
        path: PathBuf,
        generation: u64,
        revision: u64,
        name: Option<String>,
    ) {
        let selected = self.inbox.snapshot();
        if crate::link::path(&selected.session_path).as_ref() != Some(&path)
            || selected.generation != generation
            || revision <= self.session_name_revision
            || self.name_saves.desired(&path).is_some()
        {
            return;
        }
        self.session_name = name;
        self.session_name_revision = revision;
        self.dirty = true;
    }
}

struct Pending {
    id: u64,
    desired: Option<String>,
    confirmed: Option<String>,
}

/// Ordered session-name writes and their optimistic labels.
pub struct Saves {
    tx: mpsc::UnboundedSender<Job>,
    pub rx: mpsc::UnboundedReceiver<Saved>,
    worker: Option<tokio::task::JoinHandle<()>>,
    next: u64,
    pending: HashMap<PathBuf, Pending>,
}

impl Saves {
    pub fn new(catalog: Option<Arc<dyn Sessions>>) -> Self {
        let (tx, mut requests) = mpsc::unbounded_channel::<Job>();
        let (results, rx) = mpsc::unbounded_channel();
        let worker = catalog.map(|catalog| {
            tokio::spawn(async move {
                while let Some(job) = requests.recv().await {
                    let request = match job {
                        Job::Rename(request) => request,
                        Job::Barrier(done) => {
                            let _ = done.send(());
                            continue;
                        }
                    };
                    let mut before = None;
                    let mut revision = None;
                    let result = async {
                        let current =
                            crate::sessions::metadata(catalog.as_ref(), &request.path).await?;
                        before = Some(crate::sessions::name(&current).map(str::to_owned));
                        // An empty title clears the name.
                        let saved = catalog
                            .rename(pb::RenameConversationRequest {
                                id: current.id.clone(),
                                title: request.name.clone().unwrap_or_default(),
                                revision: current.revision,
                                ..Default::default()
                            })
                            .await?;
                        revision = Some(saved.revision);
                        Ok::<_, anyhow::Error>((!saved.title.is_empty()).then_some(saved.title))
                    }
                    .await
                    .map_err(|error| format!("{error:#}"));
                    let _ = results.send(Saved {
                        request,
                        before,
                        result,
                        revision,
                    });
                }
            })
        });
        Self {
            tx,
            rx,
            worker,
            next: 0,
            pending: HashMap::new(),
        }
    }

    /// Validate and queue a manual name or a clear (`-`).
    pub fn rename(
        &mut self,
        path: PathBuf,
        input: &str,
        confirmed: Option<String>,
        root: Option<&crate::link::Root>,
    ) -> Result<Option<String>> {
        anyhow::ensure!(self.worker.is_some(), "session storage is disabled");
        let name = if input == "-" {
            None
        } else {
            Some(bruh_core::session_store::validate_name(input)?.to_owned())
        };
        if let Some(root) = root {
            root.cancel_maintenance();
        }
        self.push(path, name.clone(), confirmed)?;
        Ok(name)
    }

    fn push(
        &mut self,
        path: PathBuf,
        name: Option<String>,
        confirmed: Option<String>,
    ) -> Result<()> {
        self.next += 1;
        self.tx
            .send(Job::Rename(Request {
                id: self.next,
                path: path.clone(),
                name: name.clone(),
            }))
            .map_err(|_| anyhow::anyhow!("session name storage is unavailable"))?;
        let previous = self.pending.remove(&path);
        self.pending.insert(
            path,
            Pending {
                id: self.next,
                desired: name,
                confirmed: previous.map_or(confirmed, |pending| pending.confirmed),
            },
        );
        Ok(())
    }

    /// Resolves once every save queued so far has been written (or failed),
    /// so a catalog read made after it sees them. Without storage, at once.
    pub fn written(&self) -> impl std::future::Future<Output = ()> + Send + 'static + use<> {
        let (done, wait) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(Job::Barrier(done));
        async move {
            let _ = wait.await;
        }
    }

    /// Preserve an optimistic label when returning to a session whose save is
    /// still in flight. Some(None) is a pending clear, not a missing update.
    pub fn desired(&self, path: &Path) -> Option<Option<String>> {
        self.pending.get(path).map(|p| p.desired.clone())
    }

    /// Results are ordered. Older writes may advance the confirmed rollback
    /// value, but must not replace a more recently requested label.
    pub fn apply(&mut self, saved: &Saved) -> Option<(PathBuf, Option<String>)> {
        let pending = self.pending.get_mut(&saved.request.path)?;
        match &saved.result {
            Ok(name) => pending.confirmed = name.clone(),
            Err(_) => {
                if let Some(before) = &saved.before {
                    pending.confirmed = before.clone();
                }
            }
        }
        if saved.request.id != pending.id {
            return None;
        }
        let pending = self.pending.remove(&saved.request.path).unwrap();
        Some((saved.request.path.clone(), pending.confirmed))
    }

    pub async fn finish(mut self) -> Vec<String> {
        drop(self.tx);
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
        let mut errors = Vec::new();
        while let Ok(saved) = self.rx.try_recv() {
            if let Err(error) = saved.result {
                errors.push(error);
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::session::Meta;
    use bruh_core::session_store::SessionStore;
    use bruh_session_store::LocalStore;

    mod projection;

    #[tokio::test]
    async fn ordered_saves_keep_the_latest_label_and_roll_back_to_confirmed_metadata() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(LocalStore::new(dir.path()).unwrap());
        let path = dir.path().join("sessions/test.jsonl");
        let _writer = store
            .create(
                &path,
                &Meta {
                    provider: bruh_core::provider::ProviderId::default_instance("mock"),
                    model: "mock-1".into(),
                    cwd: "/project".into(),
                },
            )
            .unwrap();
        let mut saves = Saves::new(Some(crate::tests::LocalSessions::of(store.clone())));
        saves
            .push(path.clone(), Some("first".into()), None)
            .unwrap();
        saves
            .push(
                path.clone(),
                Some("invalid\nname".into()),
                Some("first".into()),
            )
            .unwrap();
        assert_eq!(saves.desired(&path), Some(Some("invalid\nname".into())));
        let first = saves.rx.recv().await.unwrap();
        assert!(first.result.is_ok());
        assert_eq!(first.revision, Some(1));
        assert_eq!(
            saves.apply(&first),
            None,
            "older completion replaced the requested label"
        );
        let second = saves.rx.recv().await.unwrap();
        assert!(second.result.is_err());
        assert_eq!(second.revision, None);
        assert_eq!(
            saves.apply(&second),
            Some((path.clone(), Some("first".into())))
        );
        assert_eq!(saves.desired(&path), None);
        assert_eq!(
            store.metadata(&path).unwrap().name.as_deref(),
            Some("first")
        );
        saves
            .push(path.clone(), None, Some("first".into()))
            .unwrap();
        assert_eq!(saves.desired(&path), Some(None));
        assert!(saves.finish().await.is_empty());
        assert!(store.metadata(&path).unwrap().name.is_none());
    }

    #[tokio::test]
    async fn a_failed_metadata_read_restores_the_cached_confirmed_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(LocalStore::new(dir.path()).unwrap());
        let path = dir.path().join("sessions/missing.jsonl");
        let mut saves = Saves::new(Some(crate::tests::LocalSessions::of(store)));
        saves
            .push(path.clone(), Some("new".into()), Some("confirmed".into()))
            .unwrap();
        let failed = saves.rx.recv().await.unwrap();
        assert!(failed.result.is_err());
        assert_eq!(failed.revision, None);
        assert_eq!(saves.apply(&failed), Some((path, Some("confirmed".into()))));
    }
}
