use super::*;
use crate::{
    conversation::ConversationLease,
    session_messaging::{Client, Directory},
};
use bruh_core::messaging::{
    Acceptance, Envelope, Identity, Kind, Observer, Outcome, OutcomeStatus, SessionMessenger,
    Source,
};
use std::{
    fs::{File, OpenOptions, TryLockError},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::Mutex,
    time::Duration,
};
use tokio::{sync::oneshot, task::JoinSet};

use super::db::Run;

const CONCURRENCY: usize = 32;
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

/// The lock is held until all dispatcher tasks are joined and unsettled rows
/// are marked interrupted. A replacement never replays their messages.
pub(crate) async fn run(server: Arc<Server>) {
    let mut retry = tokio::time::interval(Duration::from_secs(5));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = server.shutdown.cancelled() => return,
            _ = retry.tick() => {},
        }
        let root = server.schedules.root().to_path_buf();
        let lock = tokio::task::spawn_blocking(move || try_worker_lock(&root)).await;
        let _lock = match lock {
            Ok(Ok(Some(lock))) => lock,
            Ok(Ok(None)) => continue,
            Ok(Err(error)) => {
                eprintln!("project scheduler lock failed: {error:#}");
                continue;
            }
            Err(error) => {
                eprintln!("project scheduler lock task failed: {error}");
                continue;
            }
        };
        if let Err(error) = drive(&server).await {
            eprintln!("project scheduler stopped: {error:#}");
        }
    }
}

fn try_worker_lock(root: &Path) -> Result<Option<File>> {
    let path = root.join("worker.lock");
    crate::socket::prepare_socket_dir(&path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

async fn drive(server: &Arc<Server>) -> Result<()> {
    let db = &server.schedules;
    db.access(|db| db.interrupt(now())).await?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tasks = JoinSet::new();
    let result: Result<()> = async {
        loop {
            tokio::select! {
                biased;
                _ = server.shutdown.cancelled() => break,
                Some(joined) = tasks.join_next() => {
                    let (run, result): (Run, RunResult) = joined?;
                    db.access(move |db| db.finish(&run, result, now())).await?;
                }
                _ = tick.tick(), if tasks.len() < CONCURRENCY => {
                    let available = CONCURRENCY - tasks.len();
                    for run in db.access(move |db| db.claim(now(), available)).await? {
                        if server.shutdown.is_cancelled() { break; }
                        let server = server.clone();
                        tasks.spawn(async move {
                            let result = dispatch(&server, &run).await;
                            (run, result)
                        });
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    tasks.shutdown().await;
    let interrupted = db.access(|db| db.interrupt(now())).await;
    result.and(interrupted)
}

pub(super) struct RunResult {
    pub status: &'static str,
    pub conversation_id: Option<String>,
    pub error: Option<&'static str>,
}
impl RunResult {
    fn failed(error: &'static str) -> Self {
        Self {
            status: "failed",
            conversation_id: None,
            error: Some(error),
        }
    }

    fn outcome(conversation_id: Option<String>, outcome: OutcomeStatus) -> Self {
        let (status, error) = match outcome {
            OutcomeStatus::Completed => ("completed", None),
            OutcomeStatus::Stopped => ("stopped", Some("The conversation turn was stopped")),
            OutcomeStatus::Failed => ("failed", Some("The conversation turn failed")),
            OutcomeStatus::Discarded => ("discarded", Some("The scheduled message was discarded")),
            OutcomeStatus::Interrupted => (
                "interrupted",
                Some("The conversation closed before the request finished"),
            ),
        };
        Self {
            status,
            error,
            conversation_id,
        }
    }
}

struct Completion(Mutex<Option<oneshot::Sender<OutcomeStatus>>>);
impl Observer for Completion {
    fn accepted(&self, _: Acceptance) {}
    fn finished(&self, outcome: Outcome) {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(outcome.status);
        }
    }
}

enum Destination {
    Local(ConversationLease),
    Remote { client: Client, journal: PathBuf },
}

async fn target(server: &Arc<Server>, run: &Run) -> Result<Destination, &'static str> {
    let project = Path::new(&run.job.project);
    if !project.is_absolute() || !project.is_dir() {
        return Err("The project directory no longer exists");
    }
    let lease = if let Some(stem) = &run.job.definition.journal {
        let path = journal_path(&server.options.directory, stem);
        let id = server
            .id_for(&path)
            .map_err(|_| "Invalid target conversation")?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && server.hub.live(&id).is_some() => {}
            _ => return Err("The target journal is missing or is not a regular file"),
        }
        if server.hub.live_any(&id).is_none() {
            // A standalone owner can consume the request through the same
            // fenced transport as a CLI sender; never resume behind it.
            let journal = path.clone();
            let directory = server.options.directory.clone();
            let store = server.store.clone();
            let project = run.job.project.clone();
            if let Some(client) = tokio::task::spawn_blocking(move || {
                let directory =
                    Directory::new(directory).map_err(|_| "Could not open session messaging")?;
                if !directory
                    .has_live_journal(&journal)
                    .map_err(|_| "Could not look up the target session owner")?
                {
                    return Ok(None);
                }
                if !store
                    .metadata(&journal)
                    .is_ok_and(|info| info.meta.cwd == project)
                {
                    return Err("The target conversation is missing or no longer in this project");
                }
                Ok(Some(directory.external()))
            })
            .await
            .map_err(|_| "Could not check the target session owner")??
            {
                return Ok(Destination::Remote {
                    client,
                    journal: path,
                });
            }
        }
        let lease = server.hub.acquire(server, &id).await.map_err(|error| {
            eprintln!("schedule run {} could not open target: {error:#}", run.id);
            "Could not open the target conversation; it may be in use by another process"
        })?;
        if !lease
            .conversation()
            .messaging_recipient()
            .identity()
            .session
            .as_deref()
            .is_some_and(|target| bruh_core::switching::same_file(target, &path))
        {
            return Err("The target conversation changed");
        }
        lease
    } else {
        server
            .hub
            .create_scheduled(server, run.id.clone(), project.to_owned())
            .await
            .map_err(|error| {
                eprintln!(
                    "schedule run {} could not create conversation: {error:#}",
                    run.id
                );
                "Could not open a new project conversation"
            })?
    };
    if lease.conversation().schedule_project != run.job.project {
        return Err("The target conversation is no longer in this project");
    }
    Ok(Destination::Local(lease))
}

async fn dispatch(server: &Arc<Server>, run: &Run) -> RunResult {
    let lease = match tokio::time::timeout(OPEN_TIMEOUT, target(server, run)).await {
        Ok(Ok(Destination::Local(lease))) => lease,
        Ok(Ok(Destination::Remote { client, journal })) => {
            if server.shutdown.is_cancelled() {
                return RunResult::outcome(None, OutcomeStatus::Interrupted);
            }
            let Some(journal) = journal.to_str() else {
                return RunResult::failed("Invalid target conversation");
            };
            let message = format!("[Scheduled request]\n{}", run.job.definition.message);
            if client
                .send_with_id(&run.id, journal, &message, true)
                .await
                .is_err()
            {
                return RunResult {
                    status: "interrupted",
                    conversation_id: None,
                    error: Some(
                        "Remote delivery was refused or could not be confirmed; it was not retried",
                    ),
                };
            }
            return match client.wait(&run.id).await {
                Ok(outcome) => RunResult::outcome(None, outcome.status),
                Err(_) => RunResult {
                    status: "interrupted",
                    conversation_id: None,
                    error: Some("Could not confirm the remote conversation outcome"),
                },
            };
        }
        Ok(Err(error)) => return RunResult::failed(error),
        Err(_) => return RunResult::failed("Opening the conversation timed out"),
    };
    let conversation = lease.conversation();
    let id = Some(conversation.id.clone());
    let recipient = conversation.messaging_recipient();
    if server.shutdown.is_cancelled() || conversation.is_closing() || conversation.is_switching() {
        return RunResult::outcome(id, OutcomeStatus::Interrupted);
    }
    let (tx, rx) = oneshot::channel();
    let envelope = Envelope {
        request_id: run.id.clone(),
        source: Source {
            identity: Identity {
                owner: "scheduler".into(),
                generation: 0,
                session: None,
            },
            agent: "schedule".into(),
        },
        kind: Kind::Request,
        message: run.job.definition.message.clone(),
    };
    if recipient
        .admit(envelope, Arc::new(Completion(Mutex::new(Some(tx)))))
        .is_err()
    {
        return RunResult::outcome(id, OutcomeStatus::Interrupted);
    }
    server.catalog.nudge();
    let outcome = rx.await.unwrap_or(OutcomeStatus::Interrupted);
    server.catalog.nudge();
    RunResult::outcome(id, outcome)
}
