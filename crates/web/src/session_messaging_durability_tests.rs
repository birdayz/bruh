use super::*;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("session messaging durability operation timed out")
}

fn wait_request(
    directory: &Directory,
    registration: &Registration,
    id: &str,
) -> pb::WaitSessionMessageRequest {
    pb::WaitSessionMessageRequest {
        request_id: id.to_owned(),
        owner_token: registration.endpoint.owner.token.clone(),
        external_receipt_token: Some(directory.external_token(id, false).unwrap()),
        ..Default::default()
    }
}

async fn live_waits_reject(directory: &Directory, registration: &Registration, id: &str) {
    assert!(bounded(directory.external().wait(id)).await.is_err());
    let fresh = Directory::new(&directory.sessions).unwrap();
    assert!(bounded(fresh.external().wait(id)).await.is_err());
    let rpc = crate::socket::Channel::unix(registration.endpoint.owner.socket.clone()).client();
    assert!(
        bounded(rpc.wait_session_message(wait_request(directory, registration, id)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn outcome_rename_without_parent_sync_rejects_live_and_recovered_waits() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("visible but uncertain")]],
    );
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    bounded(
        directory
            .external()
            .send_with_id("outcome-sync", "target", "question", true),
    )
    .await
    .unwrap();
    let ledger = directory.path("ledger", "outcome-sync", "json");
    let failures = Arc::new(AtomicUsize::new(0));
    let observed = failures.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path == ledger
            && matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| entry.outcome.is_some() && !entry.storage_failed)
            && observed.fetch_add(1, Ordering::SeqCst) == 0
        {
            bail!("injected outcome parent sync failure");
        }
        Ok(())
    }));
    bounded(run(&mut target)).await;
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    let visible = directory.entry("outcome-sync").unwrap();
    assert_eq!(
        visible.outcome.as_ref().unwrap().status,
        OutcomeStatus::Completed
    );
    assert_eq!(
        visible.outcome.as_ref().unwrap().text,
        "visible but uncertain"
    );
    assert!(visible.storage_failed);
    live_waits_reject(&directory, &registration, "outcome-sync").await;
    *directory.storage_hook.lock().unwrap() = None;
    bounded(registration.close()).await;
    let fresh = Directory::new(temp.path()).unwrap();
    assert!(
        bounded(fresh.external().wait("outcome-sync"))
            .await
            .is_err()
    );
    assert!(fresh.entry("outcome-sync").unwrap().storage_failed);
    assert!(target.inbox().is_empty());
}

#[tokio::test]
async fn failed_acceptance_stays_sticky_after_a_successful_outcome_write() {
    assert_failed_acceptance_is_sticky(false).await;
}

#[tokio::test]
async fn failed_acceptance_without_persisted_marker_is_inherited_by_later_outcome() {
    assert_failed_acceptance_is_sticky(true).await;
}

async fn assert_failed_acceptance_is_sticky(block_marker: bool) {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("later outcome")]],
    );
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    bounded(
        directory
            .external()
            .send_with_id("acceptance-write", "target", "question", true),
    )
    .await
    .unwrap();
    let ledger = directory.path("ledger", "acceptance-write", "json");
    let failures = Arc::new(AtomicUsize::new(0));
    let outcomes = Arc::new(AtomicUsize::new(0));
    let markers = Arc::new(AtomicUsize::new(0));
    let raw_checks = Arc::new(AtomicUsize::new(0));
    let failed = failures.clone();
    let written = outcomes.clone();
    let blocked = markers.clone();
    let inspected = raw_checks.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path != ledger {
            return Ok(());
        }
        if matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| {
                entry.acceptance.is_some() && entry.outcome.is_none() && !entry.storage_failed
            })
            && failed.fetch_add(1, Ordering::SeqCst) == 0
        {
            bail!("injected acceptance write failure");
        }
        if block_marker
            && matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| entry.storage_failed && entry.outcome.is_none())
        {
            blocked.fetch_add(1, Ordering::SeqCst);
            bail!("injected acceptance failure marker write failure");
        }
        if block_marker
            && matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| entry.outcome.is_some())
        {
            let disk: Entry = read(path).unwrap();
            assert!(!disk.storage_failed);
            assert!(disk.outcome.is_none());
            inspected.fetch_add(1, Ordering::SeqCst);
        }
        if matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| entry.outcome.is_some())
        {
            written.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }));
    bounded(run(&mut target)).await;
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    assert_eq!(outcomes.load(Ordering::SeqCst), 1);
    assert_eq!(markers.load(Ordering::SeqCst), usize::from(block_marker));
    assert_eq!(raw_checks.load(Ordering::SeqCst), usize::from(block_marker));
    let visible = directory.entry("acceptance-write").unwrap();
    assert_eq!(
        visible.outcome.as_ref().unwrap().status,
        OutcomeStatus::Completed
    );
    assert_eq!(visible.outcome.as_ref().unwrap().text, "later outcome");
    assert!(visible.storage_failed);
    live_waits_reject(&directory, &registration, "acceptance-write").await;
    *directory.storage_hook.lock().unwrap() = None;
    bounded(registration.close()).await;
    let fresh = Directory::new(temp.path()).unwrap();
    assert!(
        bounded(fresh.external().wait("acceptance-write"))
            .await
            .is_err()
    );
    assert!(fresh.entry("acceptance-write").unwrap().storage_failed);
    assert!(target.inbox().is_empty());
}

#[tokio::test]
async fn unpersisted_failure_marker_requires_an_owner_loss_recovery_barrier() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("repaired only later")]],
    );
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    bounded(
        directory
            .external()
            .send_with_id("marker-write", "target", "question", true),
    )
    .await
    .unwrap();
    let ledger = directory.path("ledger", "marker-write", "json");
    let failures = Arc::new(AtomicUsize::new(0));
    let markers = Arc::new(AtomicUsize::new(0));
    let failed = failures.clone();
    let blocked = markers.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path != ledger {
            return Ok(());
        }
        if matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| entry.outcome.is_some() && !entry.storage_failed)
            && failed.fetch_add(1, Ordering::SeqCst) == 0
        {
            bail!("injected outcome parent sync failure");
        }
        if matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| entry.storage_failed)
        {
            blocked.fetch_add(1, Ordering::SeqCst);
            bail!("injected failure marker write failure");
        }
        Ok(())
    }));
    bounded(run(&mut target)).await;
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    assert_eq!(markers.load(Ordering::SeqCst), 1);
    let visible = directory.entry("marker-write").unwrap();
    assert!(!visible.storage_failed);
    let expected = visible.outcome.unwrap();
    assert_eq!(expected.status, OutcomeStatus::Completed);
    assert_eq!(expected.text, "repaired only later");
    live_waits_reject(&directory, &registration, "marker-write").await;
    *directory.storage_hook.lock().unwrap() = None;
    bounded(registration.close()).await;
    let fresh = Directory::new(temp.path()).unwrap();
    let ledger = fresh.path("ledger", "marker-write", "json");
    let barriers = Arc::new(AtomicUsize::new(0));
    let observed = barriers.clone();
    *fresh.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, _| {
        if path == ledger && matches!(stage, StorageStage::BeforeBarrier) {
            observed.fetch_add(1, Ordering::SeqCst);
            bail!("injected recovery barrier failure");
        }
        Ok(())
    }));
    assert!(
        bounded(fresh.external().wait("marker-write"))
            .await
            .is_err()
    );
    assert_eq!(barriers.load(Ordering::SeqCst), 1);
    let still_visible = fresh.entry("marker-write").unwrap();
    assert!(!still_visible.storage_failed);
    assert_eq!(still_visible.outcome, Some(expected.clone()));
    *fresh.storage_hook.lock().unwrap() = None;
    assert_eq!(
        bounded(fresh.external().wait("marker-write"))
            .await
            .unwrap(),
        expected
    );
    let reopened = Directory::new(temp.path()).unwrap();
    assert_eq!(
        bounded(reopened.external().wait("marker-write"))
            .await
            .unwrap(),
        expected
    );
    assert!(target.inbox().is_empty());
}

#[tokio::test]
async fn queued_rename_without_parent_sync_rejects_duplicate_receipts_without_reenqueue() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("ran once")]],
    );
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    let ledger = directory.path("ledger", "queued-sync", "json");
    let failures = Arc::new(AtomicUsize::new(0));
    let observed = failures.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path == ledger
            && matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| {
                entry.queued
                    && entry.acceptance.is_none()
                    && entry.outcome.is_none()
                    && !entry.storage_failed
            })
            && observed.fetch_add(1, Ordering::SeqCst) == 0
        {
            bail!("injected queued parent sync failure");
        }
        Ok(())
    }));
    let client = directory.external();
    assert!(
        bounded(client.send_with_id("queued-sync", "target", "question", true))
            .await
            .is_err()
    );
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    let visible = directory.entry("queued-sync").unwrap();
    assert!(visible.queued);
    assert!(visible.storage_failed);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    assert!(
        bounded(client.send_with_id("queued-sync", "target", "question", true))
            .await
            .is_err()
    );
    let fresh = Directory::new(temp.path()).unwrap();
    assert!(
        bounded(
            fresh
                .external()
                .send_with_id("queued-sync", "target", "question", true)
        )
        .await
        .is_err()
    );
    let rpc = crate::socket::Channel::unix(registration.endpoint.owner.socket.clone()).client();
    let duplicate = pb::SendSessionMessageRequest {
        request_id: "queued-sync".into(),
        target: "target".into(),
        owner_token: registration.endpoint.owner.token.clone(),
        external_receipt_token: Some(directory.external_token("queued-sync", false).unwrap()),
        message: "question".into(),
        request: true,
        ..Default::default()
    };
    assert!(bounded(rpc.send_session_message(duplicate)).await.is_err());
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    *directory.storage_hook.lock().unwrap() = None;
    bounded(run(&mut target)).await;
    let visible = directory.entry("queued-sync").unwrap();
    assert!(visible.storage_failed);
    assert_eq!(visible.outcome.as_ref().unwrap().text, "ran once");
    live_waits_reject(&directory, &registration, "queued-sync").await;
    bounded(registration.close()).await;
    assert!(bounded(fresh.external().wait("queued-sync")).await.is_err());
    assert!(target.inbox().is_empty());
}

#[tokio::test]
async fn visible_external_credential_is_barrier_checked_before_explicit_retry() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("credential repaired")]],
    );
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    let credential = directory.path("external", "credential-sync", "json");
    let renames = Arc::new(AtomicUsize::new(0));
    let barriers = Arc::new(AtomicUsize::new(0));
    let block_barrier = Arc::new(AtomicBool::new(true));
    let written = renames.clone();
    let checked = barriers.clone();
    let blocked = block_barrier.clone();
    let credential_path = credential.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path != credential_path || entry.is_some() {
            return Ok(());
        }
        if matches!(stage, StorageStage::AfterRename) && written.fetch_add(1, Ordering::SeqCst) == 0
        {
            bail!("injected credential parent sync failure");
        }
        if matches!(stage, StorageStage::BeforeBarrier) {
            checked.fetch_add(1, Ordering::SeqCst);
            if blocked.load(Ordering::SeqCst) {
                bail!("injected credential recovery barrier failure");
            }
        }
        Ok(())
    }));
    let client = directory.external();
    assert!(
        bounded(client.send_with_id("credential-sync", "target", "question", true))
            .await
            .is_err()
    );
    assert_eq!(renames.load(Ordering::SeqCst), 1);
    let token = read::<ExternalReceipt>(&credential).unwrap().token;
    assert!(!directory.path("ledger", "credential-sync", "json").exists());
    assert!(target.inbox().is_empty());
    let before_retry = barriers.load(Ordering::SeqCst);
    assert!(
        bounded(client.send_with_id("credential-sync", "target", "question", true))
            .await
            .is_err()
    );
    assert_eq!(barriers.load(Ordering::SeqCst), before_retry + 1);
    assert!(!directory.path("ledger", "credential-sync", "json").exists());
    assert!(target.inbox().is_empty());
    block_barrier.store(false, Ordering::SeqCst);
    let before_repair = barriers.load(Ordering::SeqCst);
    let receipt = bounded(client.send_with_id("credential-sync", "target", "question", true))
        .await
        .unwrap();
    assert!(barriers.load(Ordering::SeqCst) > before_repair);
    assert_eq!(renames.load(Ordering::SeqCst), 1);
    assert_eq!(read::<ExternalReceipt>(&credential).unwrap().token, token);
    assert_eq!(
        directory.entry("credential-sync").unwrap().external_token,
        Some(token)
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    *directory.storage_hook.lock().unwrap() = None;
    bounded(run(&mut target)).await;
    let outcome = bounded(client.wait("credential-sync")).await.unwrap();
    assert_eq!(outcome.receipt, receipt);
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "credential repaired");
    bounded(registration.close()).await;
}

struct AgentWriter {
    release: Option<std::sync::mpsc::Sender<()>>,
    finished: std::sync::mpsc::Receiver<()>,
    worker: Option<std::thread::JoinHandle<Agent>>,
}

impl AgentWriter {
    fn start(mut target: Agent, release: std::sync::mpsc::Sender<()>) -> Self {
        let (finished, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(bounded(run(&mut target)));
            let _ = finished.send(());
            target
        });
        Self {
            release: Some(release),
            finished: done,
            worker: Some(worker),
        }
    }

    fn finish(mut self) -> Agent {
        let _ = self.release.take().unwrap().send(());
        self.finished
            .recv_timeout(Duration::from_secs(30))
            .expect("agent writer did not finish after release");
        self.worker.take().unwrap().join().unwrap()
    }
}

impl Drop for AgentWriter {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_fences_and_drains_a_note_blocked_on_ledger_flock() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(temp.path(), "target", vec![vec![Item::assistant("done")]]);
    let recipient = target.inbox().recipient();
    let registration = bounded(directory.register(recipient.clone())).await.unwrap();
    let client = directory.external();
    bounded(client.send_with_id("ordered", "target", "note", false)).await.unwrap();
    let lock = Lock(secure_file(&directory.path("ledger", "ordered", "lock")).unwrap());
    lock.0.lock().unwrap();
    let ledger = directory.path("ledger", "ordered", "json");
    let blocked = Arc::new(tokio::sync::Notify::new());
    let entered = blocked.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, _| {
        if path == ledger && matches!(stage, StorageStage::LockWaiting) {
            entered.notify_one();
        }
        Ok(())
    }));
    let running = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(run(&mut target));
    });
    bounded(blocked.notified()).await;
    let mut closing = tokio::task::spawn_blocking(move || drop(registration));
    tokio::time::timeout(Duration::from_secs(5), async {
        while recipient.validate().is_ok() { tokio::task::yield_now().await; }
    }).await.expect("waiting for ledger flock held the core settlement mutex");
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut closing).await.is_err());
    assert!(directory.live_owner("target").unwrap().is_some(), "owner withdrew before draining its acceptance");
    assert!(directory.entry("ordered").unwrap().acceptance.is_none());
    drop(lock);
    bounded(running).await.unwrap();
    bounded(closing).await.unwrap();
    assert_eq!(bounded(client.wait("ordered")).await.unwrap().status, OutcomeStatus::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_cannot_overtake_an_acceptance_later_in_the_handed_off_batch() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let recipient = target.inbox().recipient();
    let registration = bounded(directory.register(recipient.clone())).await.unwrap();
    let client = directory.external();
    let request = bounded(client.send_with_id("request", "target", "question", true)).await.unwrap();
    // Seed a note already removed from core's pending set. It occupies the
    // front of the adapter batch, without adding a note flock to revocation.
    let mut first = directory.entry("request").unwrap();
    first.envelope.request_id = "first".into();
    first.envelope.kind = Kind::Note;
    first.receipt.request_id = "first".into();
    first.receipt.kind = Kind::Note;
    directory.transaction("first", |path| directory.store(path, &first, Some(&first))).unwrap();
    let lock = Lock(secure_file(&directory.path("ledger", "first", "lock")).unwrap());
    lock.0.lock().unwrap();
    let ledger = directory.path("ledger", "first", "json");
    let blocked = Arc::new(tokio::sync::Notify::new());
    let entered = blocked.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, _| {
        if path == ledger && matches!(stage, StorageStage::LockWaiting) {
            entered.notify_one();
        }
        Ok(())
    }));
    let writer = registration.endpoint.ledger.clone();
    writer.accepted(Acceptance { receipt: first.receipt, input_id: 1, record: 1 });
    writer.accepted(Acceptance { receipt: request, input_id: 2, record: 2 });
    let draining = tokio::task::spawn_blocking(move || writer.flush());
    bounded(blocked.notified()).await;
    let fencing = recipient.clone();
    let mut revoked = tokio::task::spawn_blocking(move || fencing.revoke());
    bounded(async {
        while recipient.validate().is_ok() { tokio::task::yield_now().await; }
    }).await;
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut revoked).await.is_err());
    assert!(directory.entry("request").unwrap().outcome.is_none());
    drop(lock);
    bounded(draining).await.unwrap();
    bounded(revoked).await.unwrap();
    let saved = directory.entry("request").unwrap();
    assert!(saved.acceptance.is_some(), "revocation must not overtake acceptance");
    assert_eq!(saved.outcome.unwrap().status, OutcomeStatus::Interrupted);
    bounded(registration.close()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_wait_serializes_with_real_agent_outcome_rename_and_failure_publication() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("racing outcome")]],
    );
    let sender = target.inbox().sender("root");
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    bounded(
        directory
            .external()
            .send_with_id("outcome-race", "target", "question", true),
    )
    .await
    .unwrap();
    let request = wait_request(&directory, &registration, "outcome-race");
    let ledger = directory.path("ledger", "outcome-race", "json");
    let (entered, renamed) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let waiting = Arc::new(tokio::sync::Notify::new());
    let contended = waiting.clone();
    let failures = Arc::new(AtomicUsize::new(0));
    let failed = failures.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path != ledger {
            return Ok(());
        }
        if matches!(stage, StorageStage::LockWaiting) {
            contended.notify_one();
        }
        if matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| entry.outcome.is_some() && !entry.storage_failed)
            && failed.fetch_add(1, Ordering::SeqCst) == 0
        {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("outcome writer was not released");
            bail!("injected racing parent sync failure");
        }
        Ok(())
    }));
    let writer = AgentWriter::start(target, release);
    renamed
        .recv_timeout(Duration::from_secs(30))
        .expect("agent did not rename its outcome");
    tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(move || {
        sender.with_source(|_| ())
    }))
    .await.expect("blocked ledger fsync held the core settlement mutex")
    .unwrap().unwrap();
    let visible = directory.entry("outcome-race").unwrap();
    assert!(!visible.storage_failed);
    assert_eq!(
        visible.outcome.as_ref().unwrap().status,
        OutcomeStatus::Completed
    );
    assert_eq!(visible.outcome.as_ref().unwrap().text, "racing outcome");
    let socket = registration.endpoint.owner.socket.clone();
    let mut waiter = tokio::spawn(async move {
        crate::socket::Channel::unix(socket)
            .client()
            .wait_session_message(request)
            .await
            .is_err()
    });
    tokio::select! {
        biased;
        _ = &mut waiter => panic!("live waiter returned before the outcome writer published its storage error"),
        _ = bounded(waiting.notified()) => {},
    }
    let target = writer.finish();
    assert!(bounded(waiter).await.unwrap());
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    assert!(directory.entry("outcome-race").unwrap().storage_failed);
    live_waits_reject(&directory, &registration, "outcome-race").await;
    *directory.storage_hook.lock().unwrap() = None;
    bounded(registration.close()).await;
    let fresh = Directory::new(temp.path()).unwrap();
    assert!(
        bounded(fresh.external().wait("outcome-race"))
            .await
            .is_err()
    );
    assert!(target.inbox().is_empty());
}

#[tokio::test]
async fn offline_duplicate_receipt_requires_a_barrier_when_queued_failure_marker_was_not_persisted()
{
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let mut registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    let ledger = directory.path("ledger", "offline-queued-sync", "json");
    let failures = Arc::new(AtomicUsize::new(0));
    let observed = failures.clone();
    let markers = Arc::new(AtomicUsize::new(0));
    let blocked = markers.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path != ledger {
            return Ok(());
        }
        if matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| {
                entry.queued
                    && entry.acceptance.is_none()
                    && entry.outcome.is_none()
                    && !entry.storage_failed
            })
            && observed.fetch_add(1, Ordering::SeqCst) == 0
        {
            bail!("injected offline queued parent sync failure");
        }
        if matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| entry.storage_failed)
        {
            blocked.fetch_add(1, Ordering::SeqCst);
            bail!("injected offline queued failure marker write failure");
        }
        Ok(())
    }));
    assert!(
        bounded(directory.external().send_with_id(
            "offline-queued-sync",
            "target",
            "question",
            true,
        ))
        .await
        .is_err()
    );
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    assert_eq!(markers.load(Ordering::SeqCst), 1);
    let visible = directory.entry("offline-queued-sync").unwrap();
    assert!(visible.queued);
    assert!(!visible.storage_failed);
    assert!(visible.acceptance.is_none());
    assert!(visible.outcome.is_none());
    let receipt = visible.receipt;
    assert!(
        registration
            .endpoint
            .errors
            .lock()
            .unwrap()
            .contains("offline-queued-sync")
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    let serving = registration.task.take().unwrap();
    serving.abort();
    assert!(bounded(serving).await.unwrap_err().is_cancelled());
    let lease = registration.lease.take().unwrap();
    lease.unlock().unwrap();
    drop(lease);
    *directory.storage_hook.lock().unwrap() = None;
    assert!(target.inbox().recipient().validate().is_ok());
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    let fresh = Directory::new(temp.path()).unwrap();
    assert!(fresh.live_owner("target").unwrap().is_none());
    let ledger = fresh.path("ledger", "offline-queued-sync", "json");
    let barriers = Arc::new(AtomicUsize::new(0));
    let checked = barriers.clone();
    let allow_barrier = Arc::new(AtomicBool::new(false));
    let allowed = allow_barrier.clone();
    *fresh.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, _| {
        if path == ledger && matches!(stage, StorageStage::BeforeBarrier) {
            checked.fetch_add(1, Ordering::SeqCst);
            if !allowed.load(Ordering::SeqCst) {
                bail!("injected offline duplicate receipt barrier failure");
            }
        }
        Ok(())
    }));
    let client = fresh.external();
    assert!(
        bounded(client.send_with_id("offline-queued-sync", "target", "question", true))
            .await
            .is_err()
    );
    assert_eq!(barriers.load(Ordering::SeqCst), 1);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    let visible = fresh.entry("offline-queued-sync").unwrap();
    assert!(visible.queued);
    assert!(!visible.storage_failed);
    assert!(visible.outcome.is_none());
    allow_barrier.store(true, Ordering::SeqCst);
    assert_eq!(
        bounded(client.send_with_id("offline-queued-sync", "target", "question", true))
            .await
            .unwrap(),
        receipt
    );
    assert!(barriers.load(Ordering::SeqCst) >= 2);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    assert!(target.inbox().recipient().validate().is_ok());
    let visible = fresh.entry("offline-queued-sync").unwrap();
    assert_eq!(visible.receipt, receipt);
    assert!(visible.queued);
    assert!(!visible.storage_failed);
    assert!(visible.acceptance.is_none());
    assert!(visible.outcome.is_none());
    *fresh.storage_hook.lock().unwrap() = None;
    drop(registration);
}

struct HeldFinal {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl Provider for HeldFinal {
    fn name(&self) -> &str {
        "held-final"
    }

    fn default_model(&self) -> &str {
        "test"
    }

    async fn stream(&self, _: Request<'_>, _: &bruh_core::EventTx) -> Result<Response> {
        self.entered.send(()).unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .expect("final response provider was not released");
        Ok(Response {
            items: vec![Item::assistant("cancelled wait visible outcome")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);

impl ReleaseOnDrop {
    fn release(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.send(());
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_wait_rpc_preserves_owner_storage_error_when_failure_marker_cannot_be_written() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let (provider_entered, provider_running) = std::sync::mpsc::channel();
    let (provider_release, provider_released) = std::sync::mpsc::channel();
    let provider = Arc::new(HeldFinal {
        entered: provider_entered,
        release: Mutex::new(provider_released),
    });
    let target = Agent::new(
        provider,
        Registry::new(),
        ToolCtx {
            cwd: temp.path().to_owned(),
        },
    );
    let meta = Meta {
        provider: target.provider_id(),
        model: target.model().to_owned(),
        cwd: temp.path().to_string_lossy().into_owned(),
    };
    let target = target.with_session(
        bruh_session_store::create_unlisted(&temp.path().join("target.jsonl"), &meta).unwrap(),
    );
    let registration = bounded(directory.register(target.inbox().recipient()))
        .await
        .unwrap();
    bounded(
        directory
            .external()
            .send_with_id("cancelled-outcome", "target", "question", true),
    )
    .await
    .unwrap();
    let request = wait_request(&directory, &registration, "cancelled-outcome");
    let ledger = directory.path("ledger", "cancelled-outcome", "json");
    let (entered, renamed) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let initial_read = Arc::new(tokio::sync::Notify::new());
    let pending_read = initial_read.clone();
    let waiting = Arc::new(tokio::sync::Notify::new());
    let contended = waiting.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelling = cancelled.clone();
    let failures = Arc::new(AtomicUsize::new(0));
    let failed = failures.clone();
    let markers = Arc::new(AtomicUsize::new(0));
    let blocked = markers.clone();
    let initial_reads = Arc::new(AtomicUsize::new(0));
    let reads = initial_reads.clone();
    let lock_waits = Arc::new(AtomicUsize::new(0));
    let locks = lock_waits.clone();
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path != ledger {
            return Ok(());
        }
        if matches!(stage, StorageStage::BeforeBarrier) && !cancelling.load(Ordering::SeqCst) {
            reads.fetch_add(1, Ordering::SeqCst);
            pending_read.notify_one();
        }
        if matches!(stage, StorageStage::LockWaiting) && cancelling.load(Ordering::SeqCst) {
            locks.fetch_add(1, Ordering::SeqCst);
            contended.notify_one();
        }
        if matches!(stage, StorageStage::AfterRename)
            && entry.is_some_and(|entry| entry.outcome.is_some() && !entry.storage_failed)
            && failed.fetch_add(1, Ordering::SeqCst) == 0
        {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("cancelled wait outcome writer was not released");
            bail!("injected cancelled wait parent sync failure");
        }
        if matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| entry.storage_failed)
        {
            blocked.fetch_add(1, Ordering::SeqCst);
            bail!("injected cancelled wait failure marker write failure");
        }
        Ok(())
    }));
    let writer = AgentWriter::start(target, release);
    let mut provider_release = ReleaseOnDrop(Some(provider_release));
    provider_running
        .recv_timeout(Duration::from_secs(30))
        .expect("provider did not enter after acceptance");
    let accepted = directory.entry("cancelled-outcome").unwrap();
    assert!(accepted.acceptance.is_some());
    assert!(accepted.outcome.is_none());
    let socket = registration.endpoint.owner.socket.clone();
    let mut waiter = tokio::spawn(async move {
        crate::socket::Channel::unix(socket)
            .client()
            .wait_session_message(request)
            .await
    });
    tokio::select! {
        biased;
        _ = &mut waiter => panic!("wait RPC returned before reading its pending record"),
        _ = bounded(initial_read.notified()) => {},
    }
    assert_eq!(initial_reads.load(Ordering::SeqCst), 1);
    provider_release.release();
    renamed
        .recv_timeout(Duration::from_secs(30))
        .expect("agent did not rename the cancelled wait outcome");
    let visible = directory.entry("cancelled-outcome").unwrap();
    assert!(!visible.storage_failed);
    assert_eq!(
        visible.outcome.as_ref().unwrap().status,
        OutcomeStatus::Completed
    );
    assert_eq!(
        visible.outcome.as_ref().unwrap().text,
        "cancelled wait visible outcome"
    );
    assert!(
        !registration
            .endpoint
            .errors
            .lock()
            .unwrap()
            .contains("cancelled-outcome")
    );
    cancelled.store(true, Ordering::SeqCst);
    registration.endpoint.closed.cancel();
    tokio::select! {
        biased;
        _ = &mut waiter => panic!("cancelled wait RPC returned before serializing with its outcome writer"),
        _ = bounded(waiting.notified()) => {},
    }
    assert_eq!(lock_waits.load(Ordering::SeqCst), 1);
    let target = writer.finish();
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    assert_eq!(markers.load(Ordering::SeqCst), 1);
    let visible = directory.entry("cancelled-outcome").unwrap();
    assert!(!visible.storage_failed);
    assert_eq!(
        visible.outcome.as_ref().unwrap().status,
        OutcomeStatus::Completed
    );
    assert!(
        registration
            .endpoint
            .errors
            .lock()
            .unwrap()
            .contains("cancelled-outcome")
    );
    let error = bounded(waiter).await.unwrap().unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::FailedPrecondition);
    assert_eq!(
        error.message.as_deref(),
        Some("durable session message storage failed; the outcome is uncertain")
    );
    *directory.storage_hook.lock().unwrap() = None;
    bounded(registration.close()).await;
    assert!(target.inbox().is_empty());
}
