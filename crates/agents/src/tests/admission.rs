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
    let started = Arc::new(Notify::new());
    let mut second = tokio::task::spawn_blocking({
        let agents = agents.clone();
        let started = started.clone();
        move || {
            started.notify_one();
            agents.ask(ROOT, "worker", "after prepare")
        }
    });
    bounded(started.notified()).await;
    let other = tokio::task::spawn_blocking({
        let agents = agents.clone();
        move || agents.send(ROOT, "other", "unrelated")
    });
    assert!(matches!(bounded(other).await.unwrap().unwrap(), Sent::Request { .. }));
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut second).await.is_err());
    assert_eq!(*gate.completed.lock().unwrap(), ["unrelated"]);
    release.send(()).unwrap();
    assert!(matches!(bounded(first).await.unwrap().unwrap(), Sent::Request { id: 1 }));
    let answer = bounded(second).await.unwrap().unwrap();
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
                agents.delete(Some(ROOT), "worker")
            }
        });
        assert_eq!(bounded(deleting).await.unwrap().unwrap(), ["worker"]);
        release.send(()).unwrap();
        let error = bounded(send).await.unwrap().err().expect("deleted target was admitted");
        let reason = model_error(&error);
        if fail_cleanup {
            assert!(reason.contains("message admission is uncertain"), "{reason}");
        } else {
            assert!(reason.contains("message not queued: target changed"), "{reason}");
        }
        let remaining = std::fs::read_dir(worker.with_extension("jsonl.inbox")).unwrap().count();
        assert_eq!(remaining, usize::from(fail_cleanup));
    }
}
