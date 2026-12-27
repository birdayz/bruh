//! Local send/ask persistence does not own the agents table.
use super::*;
use bruh_core::session::{DurableInbox, StoredInput, StoredInputKind};

struct PutGate {
    entered: Notify,
    released: Mutex<std::sync::mpsc::Receiver<()>>,
    completed: Mutex<Vec<String>>,
    fail_cleanup: bool,
}

struct GatedInbox(Arc<dyn DurableInbox>, Arc<PutGate>);

impl DurableInbox for GatedInbox {
    fn put(&self, input: &StoredInput) -> Result<()> {
        self.0.put(input)?;
        let StoredInputKind::Message { text, .. } = &input.input else { return Ok(()) };
        let body = text.split_once('\n').map_or(text.as_str(), |(_, body)| body);
        if body == "held prepare" {
            self.1.entered.notify_one();
            self.1.released.lock().unwrap().recv_timeout(Duration::from_secs(15))?;
        }
        self.1.completed.lock().unwrap().push(body.to_owned());
        Ok(())
    }

    fn remove(&self, ids: &[String]) -> Result<()> {
        if self.1.fail_cleanup { bail!("injected prepared input cleanup failure"); }
        self.0.remove(ids)
    }

    fn list(&self) -> Result<Vec<StoredInput>> { self.0.list() }
}

struct GatedWriter(Box<dyn SessionWriter>, Arc<PutGate>);

impl SessionWriter for GatedWriter {
    fn path(&self) -> &Path { self.0.path() }
    fn sync(&mut self) -> Result<()> { self.0.sync() }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> { self.0.append_records(records) }
    fn set_working(&mut self, working: bool) -> Result<()> { self.0.set_working(working) }
    fn prepare_working(&mut self) -> Result<()> { self.0.prepare_working() }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        Some(Arc::new(GatedInbox(self.0.durable_inbox()?, self.1.clone())))
    }
}

struct GatedFactory(Fixture, Arc<PutGate>);

#[async_trait]
impl Factory for GatedFactory {
    async fn build(&self, build: Build) -> Result<Agent> { self.0.build(build).await }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        Ok(Box::new(GatedWriter(self.0.create_journal(path, meta)?, self.1.clone())))
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.0.open_journal(path)
    }
}

fn setup(path: &Path, fail_cleanup: bool) -> (Agents, Arc<PutGate>, std::sync::mpsc::Sender<()>) {
    let (release, released) = std::sync::mpsc::channel();
    let gate = Arc::new(PutGate {
        entered: Notify::new(), released: Mutex::new(released),
        completed: Mutex::default(), fail_cleanup,
    });
    let provider = script(serde_json::json!([
        {"agent":"worker", "text":"first"},
        {"agent":"worker", "text":"second"},
        {"agent":"other", "text":"independent"}
    ]));
    let root = Agent::new(provider.clone(), Registry::new(), ToolCtx { cwd: path.parent().unwrap().into() });
    let agents = Agents::new(Arc::new(GatedFactory(Fixture { provider }, gate.clone())),
        Registry::new(), Vec::new(), Limits::default());
    agents.attach_root(root.inbox(), Some(path));
    (agents, gate, release)
}

async fn bounded<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future).await.expect("blocked agent admission")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepare_does_not_block_another_target_but_preserves_same_target_order() {
    let dir = tempfile::tempdir().unwrap();
    let (agents, gate, release) = setup(&dir.path().join("root.jsonl"), false);
    agents.create(ROOT, create_request("worker")).await.unwrap();
    agents.create(ROOT, create_request("other")).await.unwrap();
    let first = tokio::task::spawn_blocking({
        let agents = agents.clone();
        move || agents.send(ROOT, "worker", "held prepare")
    });
    bounded(gate.entered.notified()).await;
    assert!(agents.delivery("worker").unwrap().inputs.is_empty());
    let admission = Arc::new(Notify::new());
    let (release_admission, admitted) = std::sync::mpsc::channel();
    *agents.shared.before_message_admission.lock().unwrap() = Some(MessageAdmissionGate {
        name: "worker".into(), entered: admission.clone(), release: admitted,
    });
    let driver = Arc::new(Notify::new());
    let run = Arc::new(Notify::new());
    *agents.shared.before_running_gate.lock().unwrap() = Some(SettlementGate {
        name: "worker".into(), entered: driver.clone(), release: run.clone(),
    });
    let other = tokio::task::spawn_blocking({
        let agents = agents.clone();
        move || agents.send(ROOT, "other", "unrelated")
    });
    assert!(matches!(bounded(other).await.unwrap().unwrap(), Sent::Request { .. }));
    assert_eq!(*gate.completed.lock().unwrap(), ["unrelated"]);
    release.send(()).unwrap();
    bounded(admission.notified()).await;
    assert!(agents.delivery("worker").unwrap().inputs.is_empty());

    let waiting = Arc::new(Notify::new());
    *agents.shared.send_order_waiting.lock().unwrap() = Some(waiting.clone());
    let second = tokio::task::spawn_blocking({
        let agents = agents.clone();
        move || agents.ask(ROOT, "worker", "after prepare")
    });
    bounded(waiting.notified()).await;
    // The competing ask contended before touching storage, not after its put.
    assert_eq!(*gate.completed.lock().unwrap(), ["unrelated", "held prepare"]);
    release_admission.send(()).unwrap();
    assert!(matches!(bounded(first).await.unwrap().unwrap(), Sent::Request { id: 1 }));
    let answer = bounded(second).await.unwrap().unwrap();
    bounded(driver.notified()).await;
    let worker = inbox_of(&agents.shared.table.lock().unwrap(), "worker").unwrap();
    let inputs = worker.pending_users();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[0].ends_with("\nheld prepare"));
    assert!(inputs[1].ends_with("\nafter prepare"));
    run.notify_one();
    let _ = bounded(answer).await.unwrap();
    assert_eq!(*gate.completed.lock().unwrap(), ["unrelated", "held prepare", "after prepare"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletion_wins_against_prepare_and_failed_cleanup_is_uncertain() {
    for fail_cleanup in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (agents, gate, release) = setup(&dir.path().join("root.jsonl"), fail_cleanup);
        let worker = agents.create(ROOT, create_request("worker")).await.unwrap().journal.unwrap();
        let send = tokio::task::spawn_blocking({
            let agents = agents.clone();
            move || agents.ask(ROOT, "worker", "held prepare")
        });
        bounded(gate.entered.notified()).await;
        let deleting = tokio::task::spawn_blocking({
            let agents = agents.clone();
            move || {
                assert!(agents.entry("worker").unwrap().waiting.is_empty());
                assert!(agents.delivery("worker").unwrap().inputs.is_empty());
                agents.delete(Some(ROOT), "worker")
            }
        });
        assert_eq!(bounded(deleting).await.unwrap().unwrap(), ["worker"]);
        release.send(()).unwrap();
        let error = bounded(send).await.unwrap().err().expect("deleted target was admitted");
        let reason = model_error(&error);
        assert!(reason.contains("message admission is uncertain"), "{reason}");
        let cause = if fail_cleanup { "durable cleanup failed" } else { "target retired" };
        assert!(reason.contains(cause), "{reason}");
        let remaining = std::fs::read_dir(worker.with_extension("jsonl.inbox")).unwrap().count();
        assert_eq!(remaining, usize::from(fail_cleanup));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepare_does_not_authorize_a_deleted_sender_or_same_name_replacement() {
    for delete_sender in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (agents, gate, release) = setup(&dir.path().join("root.jsonl"), false);
        agents.create(ROOT, create_request("sender")).await.unwrap();
        let old_worker = agents.create(ROOT, create_request("worker")).await.unwrap().journal.unwrap();
        let sending = tokio::task::spawn_blocking({
            let agents = agents.clone();
            move || agents.send(if delete_sender { "sender" } else { ROOT }, "worker", "held prepare")
        });
        bounded(gate.entered.notified()).await;
        let deleted = if delete_sender { "sender" } else { "worker" };
        bounded(tokio::task::spawn_blocking({
            let agents = agents.clone();
            move || agents.delete(Some(ROOT), deleted)
        })).await.unwrap().unwrap();
        let replacement = agents.create(ROOT, create_request(deleted)).await.unwrap();
        assert_eq!(replacement.name, deleted);
        if !delete_sender {
            assert_ne!(replacement.journal.as_ref(), Some(&old_worker));
        }
        release.send(()).unwrap();
        let error = bounded(sending).await.unwrap().err().expect("fenced send was admitted");
        let why = model_error(&error);
        if delete_sender {
            assert!(why.contains("`sender` was deleted"), "{why}");
            assert!(!why.contains("uncertain"), "unchanged target makes cleanup definitive: {why}");
        } else {
            assert!(why.contains("target retired"), "{why}");
        }
        assert!(agents.delivery("worker").unwrap().inputs.is_empty());
        assert!(agents.entry("worker").unwrap().waiting.is_empty());
        assert_eq!(std::fs::read_dir(old_worker.with_extension("jsonl.inbox")).unwrap().count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_the_root_fences_a_note_prepared_for_its_prior_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("root.jsonl");
    let (agents, gate, release) = setup(&path, false);
    let root = || Agent::new(script(serde_json::json!([])), Registry::new(), ToolCtx { cwd: dir.path().into() });
    let old = root();
    let meta = Meta { provider: old.provider_id(), model: old.model().into(), cwd: dir.path().display().to_string() };
    let old = old.with_session(Box::new(GatedWriter(bruh_session_store::create_unlisted(&path, &meta).unwrap(), gate.clone())));
    agents.attach_root(old.inbox(), Some(&path));
    agents.create(ROOT, create_request("sender")).await.unwrap();
    let sending = tokio::task::spawn_blocking({
        let agents = agents.clone();
        move || agents.send("sender", ROOT, "held prepare")
    });
    bounded(gate.entered.notified()).await;
    let replacement = root();
    bounded(tokio::task::spawn_blocking({
        let agents = agents.clone();
        let inbox = replacement.inbox();
        move || agents.attach_root(inbox, None)
    })).await.unwrap();
    release.send(()).unwrap();
    let error = bounded(sending).await.unwrap().err().expect("fenced send was admitted");
    assert!(model_error(&error).contains("conversation changed"), "{error:#}");
    assert!(old.inbox().is_empty());
    assert!(replacement.inbox().is_empty());
    assert_eq!(std::fs::read_dir(path.with_extension("jsonl.inbox")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cutoffs_do_not_include_a_request_still_preparing() {
    for running in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (agents, gate, release) = setup(&dir.path().join("root.jsonl"), false);
        agents.create(ROOT, create_request("worker")).await.unwrap();
        let idle_entered = Arc::new(Notify::new());
        let idle_release = Arc::new(Notify::new());
        let running_entered = Arc::new(Notify::new());
        let running_release = Arc::new(Notify::new());
        *agents.shared.before_running_gate.lock().unwrap() = Some(SettlementGate {
            name: "worker".into(), entered: idle_entered.clone(), release: idle_release.clone(),
        });
        if running {
            *agents.shared.running_gate.lock().unwrap() = Some(SettlementGate {
                name: "worker".into(), entered: running_entered.clone(), release: running_release.clone(),
            });
        }
        let first = agents.ask(ROOT, "worker", "already admitted").unwrap();
        bounded(idle_entered.notified()).await;
        let later = tokio::task::spawn_blocking({
            let agents = agents.clone();
            move || agents.ask(ROOT, "worker", "held prepare")
        });
        bounded(gate.entered.notified()).await;
        if running {
            idle_release.notify_one();
            bounded(running_entered.notified()).await;
        }
        agents.stop(Some(ROOT), "worker").unwrap();
        release.send(()).unwrap();
        let later = bounded(later).await.unwrap().unwrap();
        if running { running_release.notify_one(); } else { idle_release.notify_one(); }
        let stopped = bounded(first).await.unwrap_err();
        assert!(stopped.0.contains("was stopped"), "{stopped}");
        assert_eq!(bounded(later).await.unwrap(), "first");
    }
}
