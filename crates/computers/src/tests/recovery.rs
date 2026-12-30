//! Recovery of an agent that was attached to a computer (issue #96): nothing
//! it meant for the computer runs on the controller in its place.

use super::*;
use bruh_core::durable::{Durable, Fact};
use bruh_core::session::{SessionRecord, SessionWriter};
use bruh_core::tool::Effect;

/// A computer whose command never returns, nor (with `.1`) a file write:
/// bruh dies while it runs there. Counts what it was asked to run or write.
struct Hanging(Arc<AtomicUsize>, bool);
#[async_trait]
impl Computer for Hanging {
    async fn read(&self, _: &Path) -> Result<Vec<u8>> {
        anyhow::bail!("not found")
    }
    async fn write(&self, _: &Path, _: &[u8]) -> Result<()> {
        if self.1 {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn create_dir_all(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    async fn exec(&self, _: ExecRequest) -> Result<ExecOutput> {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}
struct Connects(Arc<AtomicUsize>, bool);
#[async_trait]
impl Connector for Connects {
    async fn connect(&self) -> Result<Connected> {
        Ok(Connected {
            computer: Arc::new(Hanging(self.0.clone(), self.1)),
            cwd: "/remote".into(),
        })
    }
}

/// An in-memory journal at a path, as a session writer.
#[derive(Clone)]
struct Journal(Arc<Mutex<Vec<SessionRecord>>>, PathBuf);
impl SessionWriter for Journal {
    fn path(&self) -> &Path {
        &self.1
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.lock().unwrap().extend_from_slice(records);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

fn provider(steps: Value) -> Arc<bruh_core::mock::Mock> {
    Arc::new(bruh_core::mock::Mock::new(
        serde_json::from_value(json!({ "steps": steps })).unwrap(),
    ))
}

fn ids(calls: &[bruh_core::state::PendingCall]) -> Vec<String> {
    calls.iter().map(|c| c.id.clone()).collect()
}

#[tokio::test]
async fn a_call_cut_off_on_an_attached_computer_never_runs_on_the_controller() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let marker = work_dir.join("ran-on-the-controller");
    let written = work_dir.join("written-on-the-controller");
    let later = work_dir.join("later-on-the-controller");
    let touch = |path: &Path| {
        serde_json::to_string(&json!({ "command": format!("touch {}", path.display()) })).unwrap()
    };
    let write_args =
        serde_json::to_string(&json!({ "path": written.display().to_string(), "content": "x" }))
            .unwrap();
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();

    // ---- First process: the agent attaches a computer, runs bash there,
    // and has a write queued behind it.
    let (dir, registry, catalog) = fixture(true);
    let execs = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(
            &catalog.root(),
            "remote",
            ComputerConfig {
                endpoint: "fixture".into(),
                working_directory: "/remote".into(),
                identity: None,
                connector: Arc::new(Connects(execs.clone(), false)),
            },
        )
        .await
        .unwrap();
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "calls": [
            { "id": "c1", "name": "bash", "args": touch(&marker) },
            { "id": "c2", "name": "write", "args": write_args },
        ] }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    // bruh dies while the command runs on the computer.
    tokio::select! {
        result = agent.run("go", &tx) => panic!("the remote command never returns: {result:?}"),
        _ = async {
            while execs.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    drop(agent);
    drop(catalog);
    drop(dir);
    let records = journal.0.lock().unwrap().clone();
    assert!(
        records.iter().any(|r| matches!(r,
            SessionRecord::Durable(Fact::Attached { computer }) if computer == "remote")),
        "the journal says where the calls run"
    );
    let fold = Durable::fold(&records);
    assert!(fold.working && fold.started.contains("c1"));
    assert!(!fold.started.contains("c2"), "the write never started");

    // ---- Next process: nothing is connected, and on its own `bash` would
    // be a local, detached tool again.
    let (dir, registry, catalog) = fixture(true);
    assert_eq!(registry.snapshot().effect("bash"), Effect::Detached);
    let journal = Journal(Arc::default(), journal_path);
    let mut agent = bruh_core::Agent::new(
        provider(json!([
            { "calls": [{ "id": "c3", "name": "bash", "args": touch(&later) }] },
            { "text": "done" },
        ])),
        registry.clone(),
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    let recovery = agent.recover(records).unwrap();
    assert_eq!(
        ids(&recovery.lost),
        ["c1"],
        "it may have run on the computer"
    );
    assert_eq!(ids(&recovery.rerun), ["c2"]);
    assert_eq!(recovery.disconnected.as_deref(), Some("remote"));
    assert!(
        recovery
            .note()
            .contains("compute.attach({computer:'remote'})")
    );
    // Back attached, not connected; nothing connected on its own.
    assert_eq!(catalog.root().target(), "remote");
    assert!(!catalog.is_connected("remote"));
    assert_eq!(registry.snapshot().effect("bash"), Effect::Effectful);

    agent.run_pending(&tx).await.unwrap();
    let results: Vec<(String, bool, String)> = journal
        .0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Item(bruh_core::Item::ToolResult {
                id,
                output,
                is_error,
                ..
            }) => Some((id.clone(), *is_error, output.to_string())),
            _ => None,
        })
        .collect();
    for id in ["c2", "c3"] {
        let (_, is_error, output) = results
            .iter()
            .find(|(result, ..)| result == id)
            .unwrap_or_else(|| panic!("{id} has a result: {results:?}"));
        assert!(
            *is_error && output.contains("did not run") && output.contains("no local fallback"),
            "{id} is refused: {output}"
        );
    }
    assert!(
        !marker.exists(),
        "the cut-off command did not run on the controller"
    );
    assert!(!written.exists(), "nor the write that had not started");
    assert!(!later.exists(), "nor a later call");
    assert_eq!(execs.load(Ordering::SeqCst), 1);
    assert!(
        !journal
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, SessionRecord::Durable(Fact::Attached { .. }))),
        "a restored attachment is already journaled"
    );
    drop((agent, catalog, dir));
}

fn remote(connector: Arc<dyn Connector>) -> ComputerConfig {
    ComputerConfig {
        endpoint: "fixture".into(),
        working_directory: "/remote".into(),
        identity: None,
        connector,
    }
}

fn attachments(records: &[SessionRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|r| match r {
            SessionRecord::Durable(Fact::Attached { computer }) => Some(computer.clone()),
            _ => None,
        })
        .collect()
}

fn result_of(records: &[SessionRecord], id: &str) -> (bool, String) {
    records
        .iter()
        .find_map(|record| match record {
            SessionRecord::Item(bruh_core::Item::ToolResult {
                id: result,
                output,
                is_error,
                ..
            }) if result == id => Some((*is_error, output.to_string())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{id} has a result"))
}

/// A started `write` (idempotent on the controller) cut off on the computer
/// is lost: recovery restores the attachment before it classifies calls, so
/// it is never rerun, nor told it "did not run" when it may have.
#[tokio::test]
async fn a_write_cut_off_on_an_attached_computer_is_lost() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let written = work_dir.join("written");
    let args =
        serde_json::to_string(&json!({ "path": written.display().to_string(), "content": "x" }))
            .unwrap();
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();

    let (dir, registry, catalog) = fixture(true);
    let writes = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(
            &catalog.root(),
            "remote",
            remote(Arc::new(Connects(writes.clone(), true))),
        )
        .await
        .unwrap();
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "calls": [{ "id": "w1", "name": "write", "args": args }] }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    tokio::select! {
        result = agent.run("go", &tx) => panic!("the remote write never returns: {result:?}"),
        _ = async {
            while writes.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    drop((agent, catalog, dir));
    let records = journal.0.lock().unwrap().clone();
    assert!(Durable::fold(&records).started.contains("w1"));

    let (dir, registry, catalog) = fixture(true);
    assert_eq!(registry.snapshot().effect("write"), Effect::Idempotent);
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "text": "done" }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(Journal(Arc::default(), journal_path)));
    let recovery = agent.recover(records).unwrap();
    assert_eq!(ids(&recovery.lost), ["w1"]);
    assert!(recovery.rerun.is_empty());
    agent.run_pending(&tx).await.unwrap();
    assert!(!written.exists());
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    drop((agent, catalog, dir));
}

/// A plain resume of a session whose agent was attached puts it back there,
/// not connected: its next call is refused, not run on the controller.
#[tokio::test]
async fn a_resumed_session_comes_back_attached_and_not_connected() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let marker = work_dir.join("ran-on-the-controller");
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();

    let (dir, registry, catalog) = fixture(true);
    let connects = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(&catalog.root(), "remote", config(&Memory::new(), &connects))
        .await
        .unwrap();
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "text": "hi" }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    agent.run("go", &tx).await.unwrap();
    drop((agent, catalog, dir));
    let records = journal.0.lock().unwrap().clone();
    assert_eq!(attachments(&records), ["remote"]);
    assert!(!Durable::fold(&records).working);

    let (dir, registry, catalog) = fixture(true);
    let args = serde_json::to_string(&json!({ "command": format!("touch {}", marker.display()) }))
        .unwrap();
    let journal = Journal(Arc::default(), journal_path);
    let mut agent = bruh_core::Agent::new(
        provider(json!([
            { "calls": [{ "id": "c1", "name": "bash", "args": args }] },
            { "text": "done" },
        ])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    agent.resume(records).unwrap();
    assert_eq!(catalog.root().target(), "remote");
    assert!(!catalog.is_connected("remote"));
    agent.run("again", &tx).await.unwrap();
    let (is_error, output) = result_of(&journal.0.lock().unwrap(), "c1");
    assert!(is_error && output.contains("did not run"), "{output}");
    assert!(!marker.exists());
    assert_eq!(connects.load(Ordering::SeqCst), 1, "history never connects");
    drop((agent, catalog, dir));
}

/// A detach is journaled too, and a replay of that journal detaches an agent
/// this process had attached: the agent goes where its history ran.
#[tokio::test]
async fn a_detach_is_journaled_and_a_replay_returns_the_agent_to_local() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();

    let (dir, registry, catalog) = fixture(true);
    let connects = Arc::new(AtomicUsize::new(0));
    let computer = Memory::new();
    catalog
        .attach(&catalog.root(), "remote", config(&computer, &connects))
        .await
        .unwrap();
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "text": "one" }, { "text": "two" }])),
        registry.clone(),
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    agent.run("attached", &tx).await.unwrap();
    catalog.detach(&catalog.root()).unwrap();
    agent.run("detached", &tx).await.unwrap();
    let records = journal.0.lock().unwrap().clone();
    assert_eq!(attachments(&records), ["remote", "local"]);

    // The same process attaches again, then replays the journal.
    catalog
        .attach(&catalog.root(), "remote", config(&computer, &connects))
        .await
        .unwrap();
    let mut agent = bruh_core::Agent::new(
        provider(json!([])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(Journal(Arc::default(), journal_path)));
    agent.resume(records).unwrap();
    assert_eq!(catalog.root().target(), "local");
    drop((agent, catalog, dir));
}

/// Attaches the agent's computer from inside a call, as `compute.attach` in
/// a script does.
struct AttachNow(Arc<Catalog>, ComputerConfig);
#[async_trait]
impl Tool for AttachNow {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.0
            .attach(&self.0.root(), "remote", self.1.clone())
            .await
            .unwrap();
        ToolOut::ok("attached")
    }
}

fn position(records: &[SessionRecord], what: impl Fn(&SessionRecord) -> bool) -> usize {
    records.iter().position(what).expect("journaled")
}

/// An attach in the middle of a turn is journaled with the result of the
/// call that attached, ahead of the calls the model issues after it: a bash
/// cut off on the computer after that is lost, never run on the controller.
#[tokio::test]
async fn an_attach_mid_turn_is_journaled_before_the_calls_that_follow_it() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let marker = work_dir.join("ran-on-the-controller");
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();

    let (dir, registry, catalog) = fixture(true);
    let execs = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            Arc::new(AttachNow(
                catalog.clone(),
                remote(Arc::new(Connects(execs.clone(), false))),
            )),
            ToolDef {
                name: "attach_now".into(),
                description: "attach".into(),
                parameters: json!({ "type": "object", "properties": {} }),
                asyncness: bruh_core::tool::Async::Never,
                concurrency: bruh_core::tool::Concurrency::Exclusive,
            },
        )
        .unwrap();
    let args = serde_json::to_string(&json!({ "command": format!("touch {}", marker.display()) }))
        .unwrap();
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([
            { "calls": [{ "id": "a1", "name": "attach_now", "args": "{}" }] },
            { "calls": [{ "id": "c1", "name": "bash", "args": args }] },
        ])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    tokio::select! {
        result = agent.run("go", &tx) => panic!("the remote command never returns: {result:?}"),
        _ = async {
            while execs.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    drop((agent, catalog, dir));
    let records = journal.0.lock().unwrap().clone();
    let started = |id: &'static str| move |r: &SessionRecord| matches!(r, SessionRecord::Durable(Fact::CallsStarted { ids }) if ids == &[id.to_string()]);
    let attached = position(
        &records,
        |r| matches!(r, SessionRecord::Durable(Fact::Attached { computer }) if computer == "remote"),
    );
    let result = position(
        &records,
        |r| matches!(r, SessionRecord::Item(bruh_core::Item::ToolResult { id, .. }) if id == "a1"),
    );
    assert!(position(&records, started("a1")) < attached);
    assert!(
        result < attached,
        "at the end of the batch of the attaching call's result"
    );
    assert!(attached < position(&records, started("c1")));

    let (dir, registry, catalog) = fixture(true);
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "text": "done" }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(Journal(Arc::default(), journal_path)));
    let recovery = agent.recover(records).unwrap();
    assert_eq!(ids(&recovery.lost), ["c1"]);
    agent.run_pending(&tx).await.unwrap();
    assert!(!marker.exists());
    assert_eq!(execs.load(Ordering::SeqCst), 1);
    drop((agent, catalog, dir));
}

/// Switching a live agent to another journal: a new one leaves it where it
/// is (and records that), one that records `local` detaches it.
#[tokio::test]
async fn a_session_switch_follows_the_journal_it_switches_to() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    let (dir, registry, catalog) = fixture(true);
    let connects = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(&catalog.root(), "remote", config(&Memory::new(), &connects))
        .await
        .unwrap();
    let first = Journal(Arc::default(), work_dir.join("a.jsonl"));
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "text": "one" }, { "text": "two" }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(first.clone()));
    agent.run("go", &tx).await.unwrap();
    assert_eq!(attachments(&first.0.lock().unwrap()), ["remote"]);

    let second = Journal(Arc::default(), work_dir.join("b.jsonl"));
    agent
        .switch_session(Vec::new(), Box::new(second.clone()))
        .unwrap();
    assert_eq!(catalog.root().target(), "remote");
    agent.run("go", &tx).await.unwrap();
    assert_eq!(attachments(&second.0.lock().unwrap()), ["remote"]);

    let mut records = first.0.lock().unwrap().clone();
    records.push(SessionRecord::Durable(Fact::Attached {
        computer: "local".into(),
    }));
    agent
        .switch_session(
            records,
            Box::new(Journal(Arc::default(), work_dir.join("a.jsonl"))),
        )
        .unwrap();
    assert_eq!(catalog.root().target(), "local");

    // Back to a journal that records the computer, while this process holds
    // a live connection to it: the agent keeps that connection.
    catalog
        .attach(&catalog.root(), "remote", config(&Memory::new(), &connects))
        .await
        .unwrap();
    agent
        .switch_session(
            first.0.lock().unwrap().clone(),
            Box::new(Journal(Arc::default(), work_dir.join("a.jsonl"))),
        )
        .unwrap();
    assert_eq!(catalog.root().target(), "remote");
    assert!(catalog.is_connected("remote"));
    drop((agent, catalog, dir));
}

struct NestedBash;

#[async_trait]
impl bruh_core::execution::Coordinator for NestedBash {
    async fn execute(
        &self,
        _: Value,
        host: Arc<dyn bruh_core::execution::Host>,
    ) -> Result<Value, String> {
        host.call(
            "bash",
            json!({"command": "echo ran >> counter; exec sleep 60", "background": true}),
        )
        .await
    }
}

#[async_trait]
impl Tool for NestedBash {
    fn coordinator(&self) -> Option<&dyn bruh_core::execution::Coordinator> {
        Some(self)
    }

    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

struct WithheldBash(bruh_core::tools::Bash);

#[async_trait]
impl Tool for WithheldBash {
    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        // Withhold after admission, when local Bash has already granted supervision.
        match self.0.run(args, ctx).await {
            ToolOut::Deferred(work) => ToolOut::Deferred(work.withhold_output()),
            done => done,
        }
    }
}

#[tokio::test]
async fn nested_withheld_bash_is_not_adopted_after_a_restart() {
    let registry = Registry::new();
    let bash = bruh_core::tools::Bash::default();
    let def = bash.definition();
    registry
        .register(Arc::new(WithheldBash(bash)), def)
        .unwrap();
    check_nested_loss(registry, None).await;
}

#[tokio::test]
async fn nested_remote_bash_is_not_adopted_after_a_restart() {
    let (_dir, registry, catalog) = fixture(true);
    let execs = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(
            &catalog.root(),
            "remote",
            remote(Arc::new(Connects(execs.clone(), false))),
        )
        .await
        .unwrap();
    check_nested_loss(registry, Some(&execs)).await;
}

async fn check_nested_loss(registry: Registry, remote_execs: Option<&AtomicUsize>) {
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().canonicalize().unwrap();
    let journal = Journal(Arc::default(), cwd.join("session.jsonl"));
    let spools = bruh_core::spool::calls_dir(journal.path());
    let counter = cwd.join("counter");
    let (tx, _rx) = bruh_core::event::channel();
    registry
        .register(
            Arc::new(NestedBash),
            ToolDef {
                name: "code".into(),
                description: "start nested bash".into(),
                parameters: json!({ "type": "object", "properties": {} }),
                asyncness: bruh_core::tool::Async::Never,
                concurrency: bruh_core::tool::Concurrency::Parallel,
            },
        )
        .unwrap();
    let mut first = bruh_core::Agent::new(
        provider(json!([
            { "calls": [{ "id": "s1", "name": "code", "args": "{}" }] },
            { "text": "started" },
        ])),
        registry,
        ToolCtx { cwd: cwd.clone() },
    )
    .with_session(Box::new(journal.clone()));
    first.run("go", &tx).await.unwrap();
    let records = journal.0.lock().unwrap().clone();
    let (error, receipt) = result_of(&records, "s1");
    assert!(!error, "{receipt}");
    let open = Durable::fold(&records).tasks_of(journal.path());
    let [open] = open.as_slice() else {
        panic!("expected one open task: {open:?}");
    };
    let task = &open.task;
    assert_eq!(task.tool, "bash");
    assert!(receipt.contains(&task.id), "{receipt}");
    assert_eq!(task.call, None);
    assert_eq!(task.nested_job, None);

    // Observe the actual executor before checking for a spool and cutting it off.
    let remote_runs = || remote_execs.map_or(0, |n| n.load(Ordering::SeqCst));
    let local_runs = || std::fs::read_to_string(&counter).unwrap_or_default();
    tokio::time::timeout(Duration::from_secs(10), async {
        while remote_runs() == 0 && local_runs().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nested bash never started");
    let check_runs = || {
        assert_eq!(remote_runs(), usize::from(remote_execs.is_some()));
        assert_eq!(
            local_runs(),
            if remote_execs.is_some() { "" } else { "ran\n" }
        );
        assert!(!spools.exists(), "unexpected durable command spool");
    };
    check_runs();
    first.tasks().shutdown(Duration::from_millis(500)).await;
    drop(first);

    // The successor has an ordinary, unwrapped local Bash under the same name.
    let local = bruh_core::tools::builtin();
    assert_eq!(local.snapshot().effect("bash"), Effect::Detached);
    let mut next = bruh_core::Agent::new(
        provider(json!([{ "text": "noted" }])),
        local,
        ToolCtx { cwd },
    )
    .with_session(Box::new(journal));
    next.recover(records).unwrap();
    let id = next.tasks().parse_public_id(&task.id).unwrap();
    assert_eq!(next.tasks().state(id), Some(bruh_core::task::State::Failed));
    assert!(next.run_pending(&tx).await.unwrap());
    assert!(next.records().iter().any(|record| matches!(record,
        SessionRecord::Item(bruh_core::Item::Message { text, .. })
            if text.contains(&task.id) && text.contains(bruh_core::durable::TASK_LOST))));
    check_runs();
}

/// A local background command started before the agent attached a computer
/// ran on the controller (its spool is here): after a restart it is
/// reattached here, not reported lost because the agent is restored to a
/// computer that is not connected.
#[tokio::test]
async fn a_local_background_task_is_reattached_after_the_agent_attached() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();
    let release = work_dir.join("release");
    let command = format!(
        "while [ ! -e {} ]; do sleep 0.02; done; echo finished",
        release.display()
    );
    let args = serde_json::to_string(&json!({ "command": command, "background": true })).unwrap();

    let (dir, registry, catalog) = fixture(true);
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([
            { "calls": [{ "id": "c1", "name": "bash", "args": args }] },
            { "text": "started" },
            { "text": "attached" },
        ])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    agent.run("go", &tx).await.unwrap();
    let connects = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(&catalog.root(), "remote", config(&Memory::new(), &connects))
        .await
        .unwrap();
    agent.run("next", &tx).await.unwrap();
    let task = journal
        .0
        .lock()
        .unwrap()
        .iter()
        .find_map(|r| match r {
            SessionRecord::Durable(Fact::TaskStarted(task)) => Some(task.id.clone()),
            _ => None,
        })
        .expect("a background task");
    // It ends while bruh is down.
    std::fs::write(&release, "").unwrap();
    let spool =
        bruh_core::spool::calls_dir(&journal_path).join(bruh_core::spool::task_dir_name("c1"));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !spool.join("exit").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the command never ended"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop((agent, catalog, dir));
    let records = journal.0.lock().unwrap().clone();
    assert_eq!(attachments(&records), ["remote"]);

    let (dir, registry, catalog) = fixture(true);
    let mut agent = bruh_core::Agent::new(
        provider(json!([])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(Journal(Arc::default(), journal_path)));
    agent.recover(records).unwrap();
    assert_eq!(catalog.root().target(), "remote");
    let id = agent.tasks().parse_public_id(&task).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while agent.tasks().state(id) != Some(bruh_core::task::State::Finished) {
        assert!(
            std::time::Instant::now() < deadline,
            "not reattached: {:?}",
            agent.tasks().state(id)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop((agent, catalog, dir));
}

/// A live agent attached to a computer that continues a cut-off turn of a
/// journal that records no target: that turn was issued on `local`, so it
/// continues there, not on the computer this process attached.
#[tokio::test]
async fn a_continued_turn_without_a_recorded_target_runs_where_it_was_issued() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let (dir, registry, catalog) = fixture(true);
    let connects = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(&catalog.root(), "remote", config(&Memory::new(), &connects))
        .await
        .unwrap();
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(bruh_core::Item::user("go")),
        SessionRecord::Item(bruh_core::Item::ToolCall {
            id: "r1".into(),
            name: "read".into(),
            args: "{\"path\":\"x\"}".into(),
            opaque: None,
        }),
    ];
    let mut agent = bruh_core::Agent::new(
        provider(json!([])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(Journal(Arc::default(), work_dir.join("s.jsonl"))));
    let recovery = agent.recover(records).unwrap();
    assert_eq!(catalog.root().target(), "local");
    assert_eq!(ids(&recovery.rerun), ["r1"]);
    assert_eq!(recovery.disconnected, None);
    drop((agent, catalog, dir));
}

/// A spawn-pinned agent stays on its pin whatever its journal records: a
/// replay neither detaches it nor moves it, and reports it not connected
/// only on its own computer.
#[test]
fn a_pinned_agent_stays_on_its_pin() {
    let agent = Attachment::new("child");
    *agent.pin.lock().unwrap() = Some("remote".into());
    assert!(agent.restore("remote"), "on its pin, with no connection");
    assert!(!agent.restore("local"));
    assert_eq!(
        agent.target(),
        "remote",
        "a journal's local does not detach it"
    );
    assert!(!agent.restore("other"));
    assert_eq!(agent.target(), "remote", "nor move it");
    assert!(
        agent.link.lock().unwrap().is_none(),
        "nothing was installed"
    );
}
