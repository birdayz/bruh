//! Host-owned live fork jobs. HTTP owns only a waiter, never the captured work.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};
use std::time::Duration;
use tokio::time::Instant;

use anyhow::{Context, Result, ensure};
use bruh_core::session::Meta;
use bruh_core::snapshot::SessionSnapshot;
use connectrpc::ConnectError;
use futures_util::FutureExt;
use tokio::sync::watch;

use crate::Server;
use crate::proto::bruh::web::v1 as pb;

const MAX_JOBS: usize = 128;
const RETENTION: Duration = Duration::from_secs(3600);

type Outcome = std::result::Result<pb::ForkConversationResponse, Failure>;

#[derive(Clone)]
struct Failure {
    message: String,
    in_use: bool,
}
impl Failure {
    fn from_error(error: anyhow::Error) -> Self {
        Self {
            in_use: error
                .chain()
                .any(|error| error.is::<bruh_core::session::InUse>()),
            message: format!("{error:#}"),
        }
    }
    fn connect(self) -> ConnectError {
        if self.in_use {
            ConnectError::aborted(
                "The source or fork is open in another bruh session. Close it there; retry the same key to recover an existing published fork, or start a separate request if none was published.",
            )
        } else {
            ConnectError::failed_precondition(self.message)
        }
    }
}

struct Job {
    source: String,
    started: Instant,
    result: watch::Sender<Option<Outcome>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}
impl Job {
    async fn wait(&self) -> Outcome {
        let mut result = self.result.subscribe();
        loop {
            if let Some(outcome) = result.borrow().clone() {
                return outcome;
            }
            // The job retains its sender until this waiter is gone.
            result.changed().await.expect("fork job sender retained");
        }
    }
}

enum Attempt {
    Capture(Option<SessionSnapshot>),
    /// A failed key is never a new capture. Only a durable published identity
    /// can recover it; absent that identity, require an explicit new request.
    Recover {
        expired: bool,
    },
}

#[derive(Default)]
pub(crate) struct Forks {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}
impl Forks {
    pub(crate) async fn fork(
        &self,
        server: &Arc<Server>,
        source: &str,
        key: &str,
    ) -> std::result::Result<pb::ForkConversationResponse, ConnectError> {
        crate::valid_id(source)
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
        let key = uuid::Uuid::parse_str(key)
            .map_err(|_| ConnectError::invalid_argument("The fork idempotency key must be a UUID"))?
            .to_string();
        let job = {
            let mut jobs = self.jobs.lock().unwrap();
            if server.shutdown.is_cancelled() {
                return Err(ConnectError::unavailable("The server is shutting down"));
            }
            // Successful keys have durable provenance and may leave memory.
            // Failed keys retain bounded, lightweight association tombstones:
            // expiry must never turn an unknown cutoff into a fresh capture.
            jobs.retain(|_, job| match job.result.borrow().as_ref() {
                Some(Ok(_)) => job.started.elapsed() < RETENTION,
                _ => true,
            });
            let previous = jobs.get(&key).cloned();
            if previous.as_ref().is_some_and(|job| job.source != source) {
                return Err(ConnectError::already_exists(
                    "This fork key belongs to another source conversation",
                ));
            }
            if let Some(job) = previous
                .as_ref()
                .filter(|job| !job.result.borrow().as_ref().is_some_and(Result::is_err))
            {
                job.clone()
            } else {
                if previous.is_none() && jobs.len() >= MAX_JOBS {
                    return Err(ConnectError::resource_exhausted(
                        "Too many retained fork requests; no more new fork keys can be admitted",
                    ));
                }
                let (started, attempt) = if let Some(previous) = previous {
                    (
                        previous.started,
                        Attempt::Recover {
                            expired: previous.started.elapsed() >= RETENTION,
                        },
                    )
                } else {
                    // The live linearization point is HERE, before filesystem
                    // I/O, setup or any await. Failed-key retries never get here.
                    let snapshot = server
                        .hub
                        .live(source)
                        .map(|source| source.capture())
                        .transpose()
                        .map_err(|error| Failure::from_error(error).connect())?;
                    (Instant::now(), Attempt::Capture(snapshot))
                };
                let (result, _) = watch::channel(None);
                let job = Arc::new(Job {
                    source: source.into(),
                    started,
                    result,
                    task: Mutex::new(None),
                });
                let owned = job.clone();
                let server = server.clone();
                let task_key = key.clone();
                let task = tokio::spawn(async move {
                    let outcome = std::panic::AssertUnwindSafe(run(
                        &server,
                        &owned.source,
                        &task_key,
                        attempt,
                    ))
                    .catch_unwind()
                    .await;
                    let outcome = match outcome {
                        Ok(outcome) => outcome.map_err(Failure::from_error),
                        Err(_) => Err(Failure { message: "Fork setup failed unexpectedly; retry the same request to recover its durable destination".into(), in_use: false }),
                    };
                    owned.result.send_replace(Some(outcome));
                });
                *job.task.lock().unwrap() = Some(task);
                jobs.insert(key, job.clone());
                job
            }
        };
        job.wait().await.map_err(Failure::connect)
    }

    pub(crate) async fn close(&self) {
        let jobs: Vec<_> = self
            .jobs
            .lock()
            .unwrap()
            .drain()
            .map(|(_, job)| job)
            .collect();
        let mut tasks: Vec<_> = jobs
            .into_iter()
            .filter_map(|job| {
                let task = job.task.lock().unwrap().take()?;
                Some((job, task))
            })
            .collect();
        // One deadline for the whole construction set, not one grace period
        // per job. Aborting is a hard ownership boundary; joining observes Drop.
        let graceful = futures_util::future::join_all(tasks.iter_mut().map(|(_, task)| task));
        if tokio::time::timeout(bruh_core::process::GRACE, graceful)
            .await
            .is_err()
        {
            for (_, task) in &tasks {
                task.abort();
            }
            for (job, task) in tasks {
                let _ = task.await;
                if job.result.borrow().is_none() {
                    job.result.send_replace(Some(Err(Failure {
                        message: "The server stopped fork construction during shutdown. Retry the same key to recover any published destination.".into(),
                        in_use: false,
                    })));
                }
            }
        }
    }
}

const PENDING: u8 = 0;
const PUBLISHING: u8 = 1;
const CANCELLED: u8 = 2;

#[derive(Default)]
struct PublicationGate(Arc<AtomicU8>);
impl Drop for PublicationGate {
    fn drop(&mut self) {
        let _ = self
            .0
            .compare_exchange(PENDING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst);
    }
}
fn begin_publication(gate: &AtomicU8) -> Result<()> {
    gate.compare_exchange(PENDING, PUBLISHING, Ordering::SeqCst, Ordering::SeqCst)
        .map(|_| ())
        .map_err(|_| anyhow::anyhow!("Fork construction cancelled before publication"))
}

#[cfg(test)]
mod tests;

fn response(
    id: String,
    metadata: &bruh_session_store::ForkMetadata,
) -> pb::ForkConversationResponse {
    let source = &metadata.provenance;
    pb::ForkConversationResponse {
        id,
        source_incarnation: source.source_incarnation.clone(),
        source_generation: source.source_generation,
        source_publication: source.source_publication,
        record_count: source.record_count as u64,
        ..Default::default()
    }
}

async fn run(
    server: &Arc<Server>,
    source: &str,
    key: &str,
    attempt: Attempt,
) -> Result<pb::ForkConversationResponse> {
    let id = format!("fork-{key}");
    let destination = server.path(&id)?;
    let path = destination.clone();
    let persisted =
        tokio::task::spawn_blocking(move || bruh_session_store::fork_metadata(&path)).await??;
    if let Some(metadata) = persisted {
        ensure!(
            metadata.provenance.source_id == source
                && metadata.provenance.request_id.as_deref() == Some(key),
            "This fork key belongs to another source conversation"
        );
        ensure!(
            destination.is_file(),
            "The fork was reserved but its journal was not published. Its original cutoff cannot be recaptured; use a new key for a new fork."
        );
        let conversation = server.hub.get(server, &id).await?;
        if server.shutdown.is_cancelled() {
            conversation.close().await;
        }
        return Ok(response(id, &metadata));
    }
    ensure!(
        !destination.exists(),
        "The fork destination already exists without fork provenance"
    );
    let snapshot = match attempt {
        Attempt::Recover { expired } => {
            let disposition = if expired {
                "expired"
            } else {
                "failed before publication"
            };
            anyhow::bail!(
                "This fork request {disposition} without a published destination. Its original cutoff cannot be recaptured; start a separate fork with a new key."
            );
        }
        Attempt::Capture(Some(snapshot)) => snapshot,
        Attempt::Capture(None) => {
            // Saved replay is explicitly not a published live cutoff. A shared
            // read lease rejects every active writer, even in another process;
            // no source Agent, writer, tool owner or repair is constructed.
            let path = server.path(source)?;
            tokio::task::spawn_blocking(move || -> Result<SessionSnapshot> {
                let loaded = bruh_session_store::load_inactive(&path)?;
                let saved = match std::fs::read(path.with_extension("settings.json")) {
                    Ok(bytes) => {
                        Some(serde_json::from_slice::<crate::conversation::SavedSettings>(&bytes)?)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                let fork = bruh_session_store::fork_metadata(&path)?;
                let settings = bruh_core::action::Settings {
                    provider: saved
                        .as_ref()
                        .and_then(|settings| settings.provider.clone())
                        .unwrap_or(loaded.meta.provider),
                    model: saved
                        .as_ref()
                        .map(|settings| settings.model.clone())
                        .unwrap_or(loaded.meta.model),
                    effort: saved
                        .map(|settings| settings.effort)
                        .unwrap_or_else(|| fork.and_then(|metadata| metadata.provenance.effort)),
                };
                Ok(SessionSnapshot {
                    cwd: loaded.meta.cwd.into(),
                    records: Arc::new(loaded.records),
                    settings,
                    session_path: Some(path),
                    generation: 0,
                    incarnation: format!("saved-{}", uuid::Uuid::new_v4()),
                    publication: 0,
                })
            })
            .await??
        }
    };
    let meta = Meta {
        provider: snapshot.settings.provider.clone(),
        model: snapshot.settings.model.clone(),
        cwd: snapshot.cwd.display().to_string(),
    };
    let provenance = bruh_session_store::ForkProvenance {
        source_id: source.into(),
        source_agent: Some(bruh_agents::ROOT.into()),
        source_incarnation: snapshot.incarnation,
        source_generation: snapshot.generation,
        source_publication: snapshot.publication,
        record_count: snapshot.records.len(),
        request_id: Some(key.into()),
        effort: snapshot.settings.effort,
    };
    let store = server.store.clone();
    // spawn_blocking cannot be aborted. Its owned staging may finish, but Drop
    // of this task must win or lose one explicit prepublication boundary.
    let publication = PublicationGate::default();
    let gate = publication.0.clone();
    let source = snapshot.session_path.clone();
    let diagnostics = server.clone();
    let forked = tokio::task::spawn_blocking(move || {
        let forked = bruh_session_store::fork_with_prepublication(
            store.as_ref(),
            &destination,
            &meta,
            &snapshot.records,
            &provenance,
            || begin_publication(&gate),
        )?;
        // The calls of the copied executions come along. The fork is
        // published either way: without them it only cannot page those calls.
        if let Some(source) = source
            && let Err(error) =
                bruh_session_store::copy_calls(&source, forked.writer.path(), &snapshot.records)
        {
            diagnostics.diagnostic(format!(
                "fork {}: {error:#}",
                forked.writer.path().display()
            ));
        }
        anyhow::Ok(forked)
    })
    .await??;
    drop(publication);
    let reply = response(id.clone(), &forked.metadata);
    let conversation = server
        .hub
        .install_fork(server, id, forked)
        .await
        .context("Open the published fork (retry the same key to recover)")?;
    if server.shutdown.is_cancelled() {
        conversation.close().await;
    }
    Ok(reply)
}
