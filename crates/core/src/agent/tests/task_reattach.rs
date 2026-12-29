//! Background tasks across a restart (`docs/specs/lifecycle.md`, background
//! tasks across a restart): a successor takes back what its journal recorded.

use super::*;
use crate::durable::{Durable, Fact, StartedTask};
use std::time::Duration;

type AppendProbe = Arc<dyn Fn(&[SessionRecord]) -> Result<()> + Send + Sync>;

/// A journal that keeps its batches, at a real path, so spools sit beside it,
/// and whether it is listed in the working index.
struct Kept {
    path: PathBuf,
    batches: Arc<Mutex<Vec<Vec<SessionRecord>>>>,
    listed: Arc<std::sync::atomic::AtomicBool>,
    parallel: Arc<Parallel>,
    fail_mark: Arc<std::sync::atomic::AtomicBool>,
    append_probe: Option<AppendProbe>,
}

impl SessionWriter for Kept {
    fn path(&self) -> &Path {
        &self.path
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if let Some(probe) = &self.append_probe {
            probe(records)?;
        }
        self.batches.lock().unwrap().push(records.to_vec());
        self.parallel.appended(records);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        anyhow::ensure!(
            !working || !self.fail_mark.load(Ordering::SeqCst),
            "index unavailable"
        );
        self.listed.store(working, Ordering::SeqCst);
        Ok(())
    }
}

/// Background work that only lives in this process and never ends, as a
/// script's may.
struct Hang;

#[async_trait]
impl Tool for Hang {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::deferred(std::future::pending())
    }
}

/// Background work that only lives in this process and ends at once.
struct Quick;

#[async_trait]
impl Tool for Quick {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::deferred(async { Done::ok("quick result") })
    }
}

/// A coordinator (as `script` is) that starts `hang` in the background and
/// returns its receipt.
struct Code;

#[async_trait]
impl crate::execution::Coordinator for Code {
    async fn execute(
        &self,
        _args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        host.call("hang", serde_json::json!({})).await
    }
}

#[async_trait]
impl Tool for Code {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

#[test]
fn replay_without_a_runtime_indexes_an_owed_task_notice() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![]);
    let records = vec![
        SessionRecord::Durable(Fact::TaskStarted(StartedTask {
            id: "task-1".into(),
            tool: "hang".into(),
            args: "{}".into(),
            call: None,
            nested_job: None,
            journal: session.path.to_string_lossy().into_owned(),
        })),
        SessionRecord::Durable(Fact::RequestAccepted {
            from: "root".into(),
            id: "7".into(),
        }),
    ];
    assert!(agent.recover(records).unwrap().finished);
    assert!(
        !agent.tasks.notice_owed(),
        "no live tasks without a runtime"
    );
    assert!(session.listed.load(Ordering::SeqCst));
    agent.record_fact(Fact::Replied { id: "7".into() }).unwrap();
    assert!(session.listed.load(Ordering::SeqCst));
    agent
        .record_fact(Fact::TaskNotified {
            ids: vec!["task-1".into()],
        })
        .unwrap();
    assert!(!session.listed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_failed_marker_does_not_consume_a_task_notice() {
    for with_user in [false, true] {
        let session = Session::new();
        session.fail_mark.store(true, Ordering::SeqCst);
        let (mut agent, _) = session.agent(vec![vec![Item::assistant("done")]]);
        let records = vec![SessionRecord::Durable(Fact::TaskStarted(StartedTask {
            id: "task-1".into(),
            tool: "hang".into(),
            args: "{}".into(),
            call: None,
            nested_job: None,
            journal: session.path.to_string_lossy().into_owned(),
        }))];
        assert!(agent.recover(records).unwrap().finished);
        if with_user {
            agent.inbox().push_user("later");
        }
        let (tx, mut rx) = crate::event::channel();
        assert!(agent.run_pending(&tx).await.is_err());
        assert!(session.records().is_empty());
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event,
            Event::Error(message) if message.contains("index unavailable")))
        );
        session.fail_mark.store(false, Ordering::SeqCst);
        assert!(agent.run_pending(&tx).await.unwrap());
        let notes = session.records().iter().filter(|record| matches!(record,
            SessionRecord::Item(Item::Message { text, .. }) if text.contains(crate::durable::TASK_LOST))).count();
        assert_eq!(notes, 1, "the restored notification was accepted once");
    }
}

fn definition(name: &str, asyncness: Async) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: serde_json::json!({ "type": "object", "properties": {} }),
        asyncness,
        concurrency: Concurrency::Parallel,
    }
}

/// One session's directory and journal.
struct Session {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    path: PathBuf,
    batches: Arc<Mutex<Vec<Vec<SessionRecord>>>>,
    listed: Arc<std::sync::atomic::AtomicBool>,
    parallel: Arc<Parallel>,
    fail_mark: Arc<std::sync::atomic::AtomicBool>,
    append_probe: Option<AppendProbe>,
}

impl Session {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        Session {
            path: cwd.join("session.jsonl"),
            cwd,
            batches: Arc::default(),
            listed: Arc::default(),
            parallel: Arc::default(),
            fail_mark: Arc::default(),
            append_probe: None,
            _dir: dir,
        }
    }

    /// An agent of this session (or of the journal at `path`) answering with
    /// `steps`.
    fn agent_at(&self, path: &Path, steps: Vec<Vec<Item>>) -> (Agent, Arc<Script>) {
        let tools = crate::tools::builtin();
        tools
            .register(Arc::new(Hang), definition("hang", Async::Always))
            .unwrap();
        tools
            .register(Arc::new(Quick), definition("quick", Async::Always))
            .unwrap();
        tools
            .register(Arc::new(Code), definition("code", Async::Never))
            .unwrap();
        let provider = Script::new(steps);
        let agent = Agent::new(
            provider.clone(),
            tools,
            ToolCtx {
                cwd: self.cwd.clone(),
            },
        )
        .with_session(Box::new(Kept {
            path: path.to_path_buf(),
            batches: self.batches.clone(),
            listed: self.listed.clone(),
            parallel: self.parallel.clone(),
            fail_mark: self.fail_mark.clone(),
            append_probe: self.append_probe.clone(),
        }));
        (agent, provider)
    }

    fn agent(&self, steps: Vec<Vec<Item>>) -> (Agent, Arc<Script>) {
        self.agent_at(&self.path, steps)
    }

    fn records(&self) -> Vec<SessionRecord> {
        self.batches.lock().unwrap().concat()
    }

    fn started(&self) -> Vec<StartedTask> {
        self.records()
            .into_iter()
            .filter_map(|record| match record {
                SessionRecord::Durable(Fact::TaskStarted(task)) => Some(task),
                _ => None,
            })
            .collect()
    }

    /// Whether the journal's fold still has the task `id` open.
    fn open(&self, id: &str) -> bool {
        Durable::fold(&self.records())
            .tasks
            .iter()
            .any(|open| open.task.id == id)
    }

    /// The spool of the background task call `call` started.
    fn spool(&self, call: &str) -> PathBuf {
        crate::spool::calls_dir(&self.path).join(crate::spool::task_dir_name(call))
    }

    /// The spool of call `call` itself.
    fn call_spool(&self, call: &str) -> PathBuf {
        crate::spool::calls_dir(&self.path).join(crate::spool::dir_name(call))
    }

    fn counter(&self) -> String {
        std::fs::read_to_string(self.cwd.join("counter")).unwrap_or_default()
    }

    fn release(&self) {
        std::fs::write(self.cwd.join("release"), "").unwrap();
    }

    /// The first run: a turn that makes `calls` and then answers. Returns the
    /// agent and the handles the model was given, in the order of the calls.
    async fn run_calls(&self, calls: Vec<Item>) -> (Agent, Vec<String>) {
        self.run_calls_then(calls, Vec::new()).await
    }

    /// [`Self::run_calls`], with `later` steps for the first agent's later turns.
    async fn run_calls_then(
        &self,
        calls: Vec<Item>,
        later: Vec<Vec<Item>>,
    ) -> (Agent, Vec<String>) {
        let mut steps = vec![calls, vec![Item::assistant("started")]];
        steps.extend(later);
        let (mut agent, _) = self.agent(steps);
        let (tx, _rx) = crate::event::channel();
        agent.run("go", &tx).await.unwrap();
        let started = self.started();
        // Each TaskStarted is in the very batch of the result that names it.
        for task in &started {
            let batches = self.batches.lock().unwrap();
            let batch = batches
                .iter()
                .find(|batch| {
                    batch.iter().any(|record| {
                        matches!(record, SessionRecord::Item(Item::ToolResult { output, .. }) if output.contains(&task.id))
                    })
                })
                .unwrap_or_else(|| panic!("no result names {}", task.id));
            assert!(
                batch.iter().any(|record| matches!(record, SessionRecord::Durable(Fact::TaskStarted(t)) if t.id == task.id)),
                "TaskStarted is not in the batch of its receipt: {batch:?}"
            );
        }
        (agent, started.into_iter().map(|task| task.id).collect())
    }

    /// A first run that starts a background command (call `c1`) and, with
    /// `hang`, in-process background work (call `c2`).
    async fn first_run(&self, command: &str, hang: bool) -> (Agent, Vec<String>) {
        self.first_run_then(command, hang, Vec::new()).await
    }

    async fn first_run_then(
        &self,
        command: &str,
        hang: bool,
        later: Vec<Vec<Item>>,
    ) -> (Agent, Vec<String>) {
        let mut calls = vec![bash_call("c1", command, true)];
        if hang {
            calls.push(call("c2", "hang", "{}"));
        }
        let (agent, ids) = self.run_calls_then(calls, later).await;
        let started = self.started();
        assert_eq!(started.len(), 1 + usize::from(hang), "{started:?}");
        assert_eq!(started[0].call.as_deref(), Some("c1"));
        assert_eq!(started[0].journal, self.path.to_string_lossy());
        (agent, ids)
    }
}

fn bash_call(id: &str, command: &str, background: bool) -> Item {
    let mut args = serde_json::json!({ "command": command });
    if background {
        args["background"] = true.into();
    }
    call(id, "bash", &args.to_string())
}

fn collect_call(id: &str, handle: &str) -> Item {
    call(
        id,
        "tasks",
        &serde_json::json!({ "action": "collect", "id": handle }).to_string(),
    )
}

/// A command that waits for the test to release it, so it cannot end inside
/// the first turn and have its notice delivered there.
const HELD: &str =
    "echo ran >> counter; while [ ! -e release ]; do sleep 0.02; done; echo finished";

async fn eventually(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// What the last request sent, and the last message in it.
fn seen(provider: &Script) -> (String, String) {
    let request = provider.request(provider.requests() - 1);
    let last = request
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Message {
                role: Role::User,
                text,
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    (format!("{request:?}"), last)
}

/// Run test `name` alone in a fresh copy of the test binary with `env` set,
/// for process-wide state. True in that copy, where the test goes on.
fn in_own_process(name: &str, env: (&str, &str)) -> bool {
    const HELPER: &str = "BRUH_TEST_TASK_REATTACH";
    if std::env::var_os(HELPER).is_some() {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1"])
        .env(HELPER, "1")
        .env(env.0, env.1)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

const STATE_QUEUED_OR_RUNNING: [crate::task::State; 2] =
    [crate::task::State::Queued, crate::task::State::Running];

/// Process-wide state (`suspend_detached`): runs alone, as a daemon's
/// restart does.
#[tokio::test]
async fn a_running_background_command_is_adopted_after_a_restart() {
    if !in_own_process(
        "agent::tests::task_reattach::a_running_background_command_is_adopted_after_a_restart",
        ("BRUH_TEST_SUSPENDS", "1"),
    ) {
        return;
    }
    let session = Session::new();
    let (mut first, ids) = session.first_run(HELD, true).await;
    let (bash, hang) = (ids[0].clone(), ids[1].clone());
    let spool = session.spool("c1");
    eventually("the command never started", || session.counter() == "ran\n").await;
    assert!(
        session.listed.load(Ordering::SeqCst),
        "open tasks keep it listed"
    );

    // The daemon's shutdown: suspend, leave detached commands running, go.
    crate::process::suspend_detached();
    first.suspend();
    let tasks = first.tasks().clone();
    drop(first);
    tasks.shutdown(Duration::from_millis(500)).await;
    drop(tasks);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        matches!(crate::spool::found(&spool), crate::spool::Found::Alive(_)),
        "the suspend stopped the command"
    );

    // The successor takes the same journal back.
    let (mut next, provider) = session.agent(vec![
        vec![Item::assistant("noted the loss")],
        vec![collect_call("c3", &bash)],
        vec![Item::assistant("collected")],
    ]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).expect("the old handle");
    assert!(STATE_QUEUED_OR_RUNNING.contains(&next.tasks().state(id).unwrap()));
    let lost = next
        .tasks()
        .parse_public_id(&hang)
        .expect("the lost handle");
    assert_eq!(next.tasks().state(lost), Some(crate::task::State::Failed));

    // One notice names the lost task.
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());
    let (_, notice) = seen(&provider);
    assert!(notice.contains(&hang), "{notice}");
    assert!(notice.contains(crate::durable::TASK_LOST), "{notice}");
    assert!(!notice.contains(&bash), "{notice}");

    // The adopted command ends: the usual notice, and collect by the old id.
    session.release();
    eventually("the adopted command never finished", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    assert!(next.run_pending(&tx).await.unwrap());
    let (collected, _) = seen(&provider);
    assert!(
        collected.contains(&format!("Task {bash} (`bash`) finished")),
        "{collected}"
    );
    assert!(collected.contains("finished\\n"), "{collected}");
    assert_eq!(session.counter(), "ran\n", "it ran a second time");

    // Collected and reported, both are settled, the task's spool is gone, and
    // the journal is no longer listed.
    let fold = Durable::fold(&session.records());
    assert!(fold.tasks.is_empty(), "{:?}", fold.tasks);
    assert!(!spool.exists());
    assert!(!session.listed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_task_that_finished_while_bruh_was_down_is_delivered() {
    let session = Session::new();
    let (first, ids) = session.first_run(HELD, false).await;
    let bash = ids[0].clone();
    // It ends after the turn, with no notice delivered, and its bruh goes.
    session.release();
    let spool = session.spool("c1");
    eventually("the command never finished", || spool.join("exit").exists()).await;
    drop(first);

    let (mut next, provider) = session.agent(vec![
        vec![collect_call("c3", &bash)],
        vec![Item::assistant("collected")],
    ]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).unwrap();
    eventually("the recorded result never arrived", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());
    let (collected, _) = seen(&provider);
    assert!(
        collected.contains(&format!("Task {bash} (`bash`) finished")),
        "{collected}"
    );
    assert!(collected.contains("finished\\n"), "{collected}");
    assert_eq!(session.counter(), "ran\n", "it ran a second time");
    drop(next);

    // A later restart does not take a collected task back, and says why.
    let (mut third, _) = session.agent(vec![]);
    third.recover(session.records()).unwrap();
    let error = third.tasks().parse_public_id(&bash).unwrap_err();
    assert!(error.contains("predates a restart"), "{error}");
    assert!(third.tasks().listing().is_empty());
    assert!(!spool.exists());
}

#[tokio::test]
async fn a_handle_of_another_session_still_fails() {
    let session = Session::new();
    let (first, ids) = session.first_run(HELD, false).await;
    session.release();
    let spool = session.spool("c1");
    eventually("the command never finished", || spool.join("exit").exists()).await;
    drop(first);

    // A fork copies the history, facts included, into a journal of its own.
    let fork = session.cwd.join("fork.jsonl");
    let (mut forked, _) = session.agent_at(&fork, vec![]);
    forked.resume(session.records()).unwrap();
    let error = forked.tasks().parse_public_id(&ids[0]).unwrap_err();
    assert!(error.contains("different or expired"), "{error}");
    assert!(forked.tasks().listing().is_empty());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(session.counter(), "ran\n", "the fork ran its source's task");
    assert!(!crate::spool::calls_dir(&fork).exists());
    // Nor does the fork's copy count as work of the fork's journal.
    assert!(!Durable::fold(&session.records()).needs_work_at(&fork));
    assert!(Durable::fold(&session.records()).needs_work_at(&session.path));
}

/// An in-process frontend never suspends detached commands: its exit stops
/// them, and `--resume` reports the task cut off instead of an owner error.
#[tokio::test]
async fn a_command_stopped_by_an_in_process_exit_is_reported_cut_off() {
    let session = Session::new();
    let (first, ids) = session
        .first_run("echo ran >> counter; sleep 100", false)
        .await;
    let bash = ids[0].clone();
    let spool = session.spool("c1");
    eventually("the command never started", || session.counter() == "ran\n").await;
    let tasks = first.tasks().clone();
    drop(first);
    tasks.shutdown(Duration::from_millis(500)).await;
    drop(tasks);
    eventually("the exit left the command running", || {
        crate::spool::found(&spool) == crate::spool::Found::CutOff
    })
    .await;

    let (mut next, provider) = session.agent(vec![vec![Item::assistant("noted")]]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).unwrap();
    eventually("the task was not reported", || {
        next.tasks().state(id) == Some(crate::task::State::Failed)
    })
    .await;
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());
    let (_, notice) = seen(&provider);
    assert!(
        notice.contains(&format!("Task {bash} (`bash`) failed")),
        "{notice}"
    );
    let done = next.tasks().take(id).unwrap();
    assert!(done.text.contains("may have partly run"), "{}", done.text);
    assert_eq!(session.counter(), "ran\n", "it ran a second time");
}

/// A foreground command moved to the background keeps its call's spool. It
/// ends before the batch with its receipt is committed (a slower call of the
/// same response holds the batch), and a restart must still read its result
/// rather than run it again. Needs a short foreground wait: its own process.
#[tokio::test]
async fn a_command_moved_to_the_background_is_not_run_again_after_a_restart() {
    if !in_own_process(
        "agent::tests::task_reattach::a_command_moved_to_the_background_is_not_run_again_after_a_restart",
        (crate::tools::bash::FOREGROUND_WAIT_ENV, "100"),
    ) {
        return;
    }
    let session = Session::new();
    let spool = session.call_spool("moved");
    // Held until the moved command has recorded its exit, so the batch with
    // the receipt is committed after it ended, whatever the machine's load.
    let slow = call(
        "slow",
        "bash",
        &serde_json::json!({
            "command": format!(
                "while [ ! -e '{}/exit' ]; do sleep 0.02; done",
                spool.display()
            ),
            "timeout_ms": 60000,
        })
        .to_string(),
    );
    let (first, ids) = session
        .run_calls(vec![
            bash_call(
                "moved",
                "echo ran >> counter; sleep 0.4; echo moved-out",
                false,
            ),
            slow,
        ])
        .await;
    assert_eq!(ids.len(), 1, "only the moved call became a task");
    let moved = ids[0].clone();
    assert!(
        spool.join("exit").exists(),
        "the receipt's commit collected the spool of an unsettled task"
    );
    drop(first);

    let (mut next, _) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&moved).unwrap();
    eventually("the recorded result never arrived", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    let done = next.tasks().take(id).unwrap();
    assert!(done.text.contains("moved-out"), "{}", done.text);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(session.counter(), "ran\n", "it ran a second time");
}

/// Replaying its own history again on the live agent leaves its running
/// tasks alone: no second run, no second entry.
#[tokio::test]
async fn reloading_the_live_history_does_not_take_a_running_task_twice() {
    let session = Session::new();
    let (mut agent, ids) = session.first_run(HELD, false).await;
    eventually("the command never started", || session.counter() == "ran\n").await;
    let records = agent.records().to_vec();
    agent.resume(records).unwrap();
    assert_eq!(agent.tasks().listing().len(), 1);
    let id = agent.tasks().parse_public_id(&ids[0]).unwrap();
    session.release();
    let done = tokio::time::timeout(Duration::from_secs(20), agent.tasks().wait_result(id))
        .await
        .unwrap();
    assert!(done.text.contains("finished"), "{}", done.text);
    assert_eq!(agent.tasks().listing().len(), 1);
    assert_eq!(session.counter(), "ran\n", "it ran a second time");
}

/// Background work a script started is recorded without a call of its own
/// and is reported lost after a restart, not met with an owner error.
#[tokio::test]
async fn background_work_a_script_started_is_reported_lost() {
    let session = Session::new();
    // A parallel call ahead of the script commits its own batch first, while
    // the script's TaskStarted is already queued: it must wait for the
    // script's result, which holds the receipt (checked in `run_calls`).
    let (first, _) = session
        .run_calls(vec![
            bash_call("f1", "true", false),
            call("s1", "code", "{}"),
        ])
        .await;
    let fast = session
        .batches
        .lock()
        .unwrap()
        .iter()
        .find(|batch| {
            batch.iter().any(
                |record| matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "f1"),
            )
        })
        .cloned()
        .expect("the fast call's batch");
    assert!(
        !fast
            .iter()
            .any(|record| matches!(record, SessionRecord::Durable(Fact::TaskStarted(_)))),
        "TaskStarted went with another call's result: {fast:?}"
    );
    let started = session.started();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0].tool, "hang");
    assert_eq!(started[0].call, None);
    let handle = started[0].id.clone();
    drop(first);

    let (mut next, provider) = session.agent(vec![vec![Item::assistant("noted")]]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&handle).unwrap();
    assert_eq!(next.tasks().state(id), Some(crate::task::State::Failed));
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());
    let (_, notice) = seen(&provider);
    assert!(
        notice.contains(&format!(
            "Task {handle} (`hang`) {}",
            crate::durable::TASK_LOST
        )),
        "{notice}"
    );
    assert!(!session.open(&handle), "a reported loss is settled");
}

#[cfg(target_os = "linux")]
mod nested {
    use super::*;

    struct NestedCommands(Option<Arc<tokio::sync::Notify>>, Option<bool>);

    fn nested_starts(records: &[SessionRecord]) -> impl Iterator<Item = &StartedTask> {
        records.iter().filter_map(|record| match record {
            SessionRecord::Durable(Fact::TaskStarted(start)) if start.nested_job.is_some() => {
                Some(start)
            }
            _ => None,
        })
    }

    fn spool_of(path: &Path, start: &StartedTask) -> PathBuf {
        crate::spool::calls_dir(path).join(&start.spool_dirs()[0])
    }

    #[async_trait]
    impl crate::execution::Coordinator for NestedCommands {
        async fn execute(
            &self,
            _args: serde_json::Value,
            host: Arc<dyn crate::execution::Host>,
        ) -> Result<serde_json::Value, String> {
            if let Some(release) = &self.0 {
                release.notified().await;
            }
            if let Some(background) = self.1 {
                return host
                    .call(
                        "bash",
                        serde_json::json!({
                            "command": "echo ran >> counter; echo finished",
                            "background": background,
                        }),
                    )
                    .await;
            }
            let started = host.call(
                "bash",
                serde_json::json!({"command": HELD, "background": true}),
            );
            let awaited = host.call(
                "bash",
                serde_json::json!({"command": HELD.replace("counter", "awaited")}),
            );
            let (receipt, result) = tokio::join!(started, awaited);
            Ok(serde_json::json!([receipt?, result?]))
        }
    }

    #[async_trait]
    impl Tool for NestedCommands {
        fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
            Some(self)
        }
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            unreachable!("a coordinator runs through its host")
        }
    }

    fn register(agent: &Agent, name: &str, gate: Option<Arc<tokio::sync::Notify>>) {
        agent
            .tool_registry()
            .register(
                Arc::new(NestedCommands(gate, None)),
                definition(name, Async::Sometimes),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn nested_bash_jobs_survive_without_their_scripts_result() {
        if !in_own_process(
            "agent::tests::task_reattach::nested::nested_bash_jobs_survive_without_their_scripts_result",
            ("BRUH_TEST_SUSPENDS", "1"),
        ) {
            return;
        }
        let session = Session::new();
        let (mut first, _) = session.agent(vec![vec![call("s1", "nested_commands", "{}")]]);
        register(&first, "nested_commands", None);
        let (tx, _rx) = crate::event::channel();
        {
            let run = first.run("go", &tx);
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => panic!("the script finished before release: {result:?}"),
                _ = eventually("both nested commands must run", || {
                    session.counter() == "ran\n" && session.cwd.join("awaited").exists()
                }) => {}
            }
            crate::process::suspend_detached();
        }
        first.suspend();
        let tasks = first.tasks().clone();
        drop(first);
        tasks.shutdown(Duration::from_millis(500)).await;
        drop(tasks);

        let mut records = session.records();
        assert!(!records.iter().any(|record| matches!(record,
            SessionRecord::Item(Item::ToolResult { id, .. }) if id == "s1")));
        let starts = session.started();
        assert_eq!(starts.len(), 2);
        let mut keys = std::collections::BTreeSet::new();
        let mut live_groups = Vec::new();
        for start in &starts {
            assert_eq!(start.call, None);
            assert!(keys.insert(start.nested_job.as_deref().unwrap()));
            let spool = crate::spool::calls_dir(&session.path).join(&start.spool_dirs()[0]);
            let crate::spool::Found::Alive(pgid) = crate::spool::found(&spool) else {
                panic!("the supervisor was not preserved");
            };
            live_groups.push(pgid);
        }
        assert!(!session.call_spool("s1").exists());

        // Model the router's saved explicit selector: execution used local Bash,
        // but the ledger retains the original arguments, including the selector.
        for record in &mut records {
            if let SessionRecord::Durable(Fact::TaskStarted(start)) = record {
                let mut args: serde_json::Value = serde_json::from_str(&start.args).unwrap();
                if args["background"] == true {
                    args["computer"] = "local".into();
                    start.args = args.to_string();
                }
            }
        }
        let (mut next, _) = session.agent(vec![vec![Item::assistant("recovered")]]);
        register(&next, "nested_commands", None);
        let blockers = (0..crate::task::MAX_RUNNING)
            .map(|_| next.tasks().spawn("blocker", "{}", std::future::pending()))
            .collect::<Vec<_>>();
        eventually("the background pool must be full", || {
            blockers
                .iter()
                .all(|id| next.tasks().state(*id) == Some(crate::task::State::Running))
        })
        .await;
        let recovery = next.recover(records).unwrap();
        let groups = next.tasks().scope().groups();
        assert!(
            live_groups.iter().all(|pgid| groups.contains(pgid)),
            "recovery did not immediately adopt its supervisors: {groups:?}"
        );
        assert!(recovery.lost.iter().any(|call| call.id == "s1"));
        assert!(!recovery.rerun.iter().any(|call| call.id == "s1"));
        assert!(next.run_pending(&tx).await.unwrap());
        assert_eq!(session.records().iter().filter(|record| matches!(record,
            SessionRecord::Item(Item::ToolResult { id, synthetic: Some(_), .. }) if id == "s1"
        )).count(), 1);
        session.release();
        for start in &starts {
            let id = next
                .tasks()
                .parse_public_id(&start.id)
                .expect("the original handle");
            let done = tokio::time::timeout(Duration::from_secs(20), next.tasks().wait_result(id))
                .await
                .unwrap();
            assert!(done.text.contains("finished"), "{}", done.text);
        }
        assert_eq!(session.counter(), "ran\n");
        assert_eq!(
            std::fs::read_to_string(session.cwd.join("awaited")).unwrap(),
            "ran\n"
        );
    }

    #[tokio::test]
    async fn an_idle_agent_acknowledges_late_nested_job_starts() {
        let session = Session::new();
        let release = Arc::new(tokio::sync::Notify::new());
        let (mut agent, provider) = session.agent(vec![
            vec![call("s1", "nested_late", r#"{"background":true}"#)],
            vec![Item::assistant("started")],
        ]);
        agent
            .tool_registry()
            .register(
                Arc::new(NestedCommands(Some(release.clone()), None)),
                definition("nested_late", Async::Sometimes),
            )
            .unwrap();
        // Like a one-shot, drive pending inbox work but do not add a working marker.
        agent.set_working_index(false);
        let (tx, _rx) = crate::event::channel();
        agent.run("go", &tx).await.unwrap();
        let inbox = agent.inbox();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(20), async {
            while session
                .started()
                .iter()
                .filter(|start| start.nested_job.is_some())
                .count()
                < 2
            {
                inbox.notified().await;
                if !inbox.is_empty() {
                    assert!(!agent.run_pending(&tx).await.unwrap());
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            provider.requests(),
            2,
            "acknowledging a start does not ask the model again"
        );
        assert!(!session.listed.load(Ordering::SeqCst));
        let tasks = agent.tasks().clone();
        drop(agent);
        tasks.shutdown(Duration::from_millis(500)).await;
    }

    fn register_one(agent: &Agent, gate: Option<Arc<tokio::sync::Notify>>, background: bool) {
        agent
            .tool_registry()
            .register(
                Arc::new(NestedCommands(gate, Some(background))),
                definition("nested_commands", Async::Sometimes),
            )
            .unwrap();
    }

    fn assert_not_launched(session: &Session, parent_has_receipt: bool) {
        assert!(session.counter().is_empty());
        assert!(!crate::spool::calls_dir(&session.path).exists());
        assert!(
            session
                .started()
                .iter()
                .all(|start| start.nested_job.is_none())
        );
        if !parent_has_receipt {
            assert!(!session.records().iter().any(|record| matches!(record,
                SessionRecord::Item(Item::ToolResult { id, output, .. }) if id == "s1" && output.contains("future_id")
            )));
        }
    }

    #[tokio::test]
    async fn a_refused_nested_start_append_cannot_launch_bash() {
        for background in [false, true] {
            let mut session = Session::new();
            let rejected = Arc::new(Mutex::new(None));
            let captured = rejected.clone();
            session.append_probe = Some(Arc::new(move |records| {
                if let Some(start) = nested_starts(records).next() {
                    *captured.lock().unwrap() = Some(start.id.clone());
                    anyhow::bail!("injected nested start refusal");
                }
                Ok(())
            }));
            let (mut agent, _) = session.agent(vec![vec![call("s1", "nested_commands", "{}")]]);
            register_one(&agent, None, background);
            let (tx, _rx) = crate::event::channel();
            let error = tokio::time::timeout(Duration::from_secs(10), agent.run("go", &tx))
                .await
                .unwrap()
                .unwrap_err();
            assert!(format!("{error:#}").contains("injected nested start refusal"));
            let handle = rejected.lock().unwrap().clone().expect("attempted start");
            let id = handle.rsplit_once(':').unwrap().1.parse().unwrap();
            eventually("the unused reservation must be removed", || {
                agent.tasks().state(id).is_none()
            })
            .await;
            assert_not_launched(&session, false);
        }
    }

    #[tokio::test]
    async fn a_late_start_with_a_refused_working_marker_does_not_launch_bash() {
        for background in [false, true] {
            let session = Session::new();
            let gate = Arc::new(tokio::sync::Notify::new());
            let (mut agent, _) = session.agent(vec![
                vec![call("s1", "nested_commands", r#"{"background":true}"#)],
                vec![Item::assistant("started")],
            ]);
            register_one(&agent, Some(gate.clone()), background);
            let (tx, _rx) = crate::event::channel();
            agent.run("go", &tx).await.unwrap();
            let parent = agent
                .tasks()
                .parse_public_id(&session.started()[0].id)
                .unwrap();
            // A live background coordinator itself normally keeps the marker.
            // Simulate the unlisted idle state so this start must make it durable again.
            agent.set_listed(false).unwrap();
            session.fail_mark.store(true, Ordering::SeqCst);
            let inbox = agent.inbox();
            gate.notify_one();
            eventually("the start must reach the idle inbox", || !inbox.is_empty()).await;
            let error = agent.run_pending(&tx).await.unwrap_err();
            assert!(format!("{error:#}").contains("index unavailable"));
            let done =
                tokio::time::timeout(Duration::from_secs(10), agent.tasks().wait_result(parent))
                    .await
                    .unwrap();
            assert!(
                done.is_error && done.text.contains("working marker failed"),
                "{}",
                done.text
            );
            assert_eq!(agent.tasks().listing().len(), 1);
            assert!(
                agent.tasks().state(parent + 1).is_none(),
                "unused nested reservation survived"
            );
            assert_not_launched(&session, true);
        }
    }

    #[tokio::test]
    async fn an_awaited_job_settles_only_with_its_parent_result() {
        for refuse_result in [false, true] {
            let mut session = Session::new();
            let slot = Arc::new(Mutex::new(None));
            let path = session.path.clone();
            let captured = slot.clone();
            session.append_probe = Some(Arc::new(move |records| {
                if let Some(start) = nested_starts(records).next() {
                    assert!(
                        !spool_of(&path, start).exists(),
                        "Bash ran before the journal accepted its start"
                    );
                    *captured.lock().unwrap() = Some(start.clone());
                }
                if records.iter().any(|record| {
                    matches!(record,
                        SessionRecord::Item(Item::ToolResult { id, .. }) if id == "s1"
                    )
                }) {
                    let start = captured
                        .lock()
                        .unwrap()
                        .clone()
                        .expect("start before parent result");
                    assert!(spool_of(&path, &start).join("exit").exists());
                    assert!(records.iter().any(|record| matches!(record,
                        SessionRecord::Durable(Fact::TaskSettled { ids }) if ids.contains(&start.id)
                    )));
                    anyhow::ensure!(!refuse_result, "injected parent result refusal");
                }
                Ok(())
            }));
            let (mut agent, _) = session.agent(vec![
                vec![call("s1", "nested_commands", "{}")],
                vec![Item::assistant("done")],
            ]);
            register_one(&agent, None, false);
            let (tx, _rx) = crate::event::channel();
            let result = tokio::time::timeout(Duration::from_secs(10), agent.run("go", &tx))
                .await
                .unwrap();
            if refuse_result {
                assert!(
                    format!("{:#}", result.unwrap_err()).contains("injected parent result refusal")
                );
            } else {
                result.unwrap();
            }
            let start = slot.lock().unwrap().clone().unwrap();
            assert_eq!(session.open(&start.id), refuse_result);
            let spool = spool_of(&session.path, &start);
            assert_eq!(spool.exists(), refuse_result);
            drop(agent);
            session.append_probe = None;
            let (mut next, _) = session.agent(vec![]);
            register_one(&next, None, false);
            next.recover(session.records()).unwrap();
            if refuse_result {
                let id = next.tasks().parse_public_id(&start.id).unwrap();
                let done =
                    tokio::time::timeout(Duration::from_secs(10), next.tasks().wait_result(id))
                        .await
                        .unwrap();
                assert!(done.text.contains("finished"));
            } else {
                assert!(next.tasks().parse_public_id(&start.id).is_err());
                assert!(next.tasks().listing().is_empty());
            }
            assert_eq!(session.counter(), "ran\n");
        }
    }

    #[tokio::test]
    async fn a_command_cancelled_during_start_append_is_settled_without_running() {
        let mut session = Session::new();
        let slot: Arc<Mutex<Option<crate::task::Tasks>>> = Arc::default();
        let captured = slot.clone();
        session.append_probe = Some(Arc::new(move |records| {
            if let Some(start) = nested_starts(records).next() {
                let tasks = captured.lock().unwrap().take().expect("only one start");
                let id = start.id.rsplit_once(':').unwrap().1.parse().unwrap();
                assert!(tasks.cancel(id));
            }
            Ok(())
        }));
        let (mut agent, _) = session.agent(vec![
            vec![call("s1", "nested_commands", "{}")],
            vec![Item::assistant("done")],
        ]);
        register_one(&agent, None, false);
        *slot.lock().unwrap() = Some(agent.tasks().clone());
        let (tx, _rx) = crate::event::channel();
        tokio::time::timeout(Duration::from_secs(10), agent.run("go", &tx))
            .await
            .unwrap()
            .unwrap();
        let start = session.started().pop().unwrap();
        assert!(!session.open(&start.id));
        assert!(session.counter().is_empty());
        assert!(!spool_of(&session.path, &start).exists());
        assert!(agent.tasks().listing().is_empty());
    }

    #[tokio::test]
    async fn cancelling_an_acknowledged_hidden_job_settles_it_even_after_completion() {
        for finished in [false, true] {
            let session = Session::new();
            let (mut agent, _) = session.agent(vec![vec![Item::assistant("done")]]);
            let (finish, release) = tokio::sync::oneshot::channel();
            let journal =
                crate::process::Journal::new(Some(&session.path)).with_nested_job("hidden");
            let id = agent.tasks().reserve_nested(
                journal,
                "bash",
                r#"{"command":"true"}"#,
                async move {
                    release.await.unwrap();
                    Done::ok("unconsumed output")
                },
                tokio::time::Instant::now(),
                None,
            );
            let start = agent.tasks().nested_start(id).unwrap();
            let spool = spool_of(&session.path, &start.fact);
            agent
                .record_fact(Fact::TaskStarted(start.fact.clone()))
                .unwrap();
            start.confirm();
            std::fs::create_dir_all(&spool).unwrap();
            let state = if finished {
                finish.send(()).unwrap();
                std::fs::write(spool.join("exit"), "0\n").unwrap();
                crate::task::State::Finished
            } else {
                crate::task::State::Running
            };
            eventually("the confirmed job must reach the requested state", || {
                agent.tasks().state(id) == Some(state)
            })
            .await;
            assert!(
                agent.tasks().listing().is_empty(),
                "the job must still be hidden"
            );
            agent.tasks().cancel_attached(id);
            assert!(agent.tasks().state(id).is_none());
            assert!(
                session.open(&start.fact.id) && spool.exists(),
                "settlement must wait for append"
            );

            let (tx, _rx) = crate::event::channel();
            agent.run("commit the cancellation", &tx).await.unwrap();
            assert!(!session.open(&start.fact.id));
            assert!(!spool.exists());
            let (mut next, _) = session.agent(vec![]);
            next.recover(session.records()).unwrap();
            assert!(next.tasks().parse_public_id(&start.fact.id).is_err());
            assert!(next.tasks().listing().is_empty());
        }
    }

    #[test]
    fn a_matching_spool_requires_an_exact_argument_on_the_group_leader() {
        use std::{
            io::Read,
            os::unix::process::CommandExt,
            process::{Child, Command, Stdio},
        };

        struct Reap(Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let spool = tmp.path().join("job");
        std::fs::create_dir(&spool).unwrap();
        for (leader, arg) in [(true, tmp.path().join("job-other")), (false, spool.clone())] {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "printf r; read -r line", "fake-supervisor"])
                .arg(arg)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            if leader {
                command.process_group(0);
            }
            let mut child = Reap(command.spawn().unwrap());
            let mut ready = [0];
            child
                .0
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut ready)
                .unwrap();
            assert_eq!(ready, [b'r']);
            std::fs::write(spool.join("pid"), child.0.id().to_string()).unwrap();
            assert_eq!(
                crate::spool::found(&spool),
                crate::spool::Found::CutOff,
                "spool accepted a partial path or a nonleader (leader={leader})"
            );
        }
    }

    #[tokio::test]
    async fn replay_of_a_nested_start_without_a_spool_does_not_run_the_command() {
        let session = Session::new();
        let (mut agent, _) = session.agent(vec![]);
        let id = format!("{}:1", uuid::Uuid::new_v4());
        let start = StartedTask {
            id: id.clone(),
            tool: "bash".into(),
            args: serde_json::json!({"command": "echo ran >> counter", "background": true})
                .to_string(),
            call: None,
            nested_job: Some(uuid::Uuid::new_v4().to_string()),
            journal: session.path.to_string_lossy().into_owned(),
        };
        let spool = crate::spool::calls_dir(&session.path).join(&start.spool_dirs()[0]);
        std::fs::create_dir_all(&spool).unwrap();
        agent
            .recover(vec![SessionRecord::Durable(Fact::TaskStarted(start))])
            .unwrap();
        // Current-thread runtime: recovery selected the local executor but its
        // worker has not been polled yet.
        std::fs::remove_dir(&spool).unwrap();
        let id = agent.tasks().parse_public_id(&id).unwrap();
        let done = tokio::time::timeout(Duration::from_secs(10), agent.tasks().wait_result(id))
            .await
            .unwrap();
        assert!(
            done.text.contains("the command was not restarted"),
            "{}",
            done.text
        );
        assert!(session.counter().is_empty());
        assert!(!spool.exists());
    }
}

/// A notice delivered before the restart is not delivered again; the result
/// is still there to collect by the old id.
#[tokio::test]
async fn a_notice_delivered_before_the_restart_is_not_repeated() {
    let session = Session::new();
    let (mut first, ids) = session
        .first_run_then(HELD, false, vec![vec![Item::assistant("noted")]])
        .await;
    let bash = ids[0].clone();
    session.release();
    let id = first.tasks().parse_public_id(&bash).unwrap();
    eventually("the command never finished", || {
        first.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    // The model hears of it, and does not collect it.
    let (tx, _rx) = crate::event::channel();
    assert!(first.run_pending(&tx).await.unwrap());
    assert!(
        Durable::fold(&session.records())
            .tasks
            .iter()
            .any(|open| open.task.id == bash && open.notified)
    );
    drop(first);

    let (mut next, provider) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).unwrap();
    eventually("the result never arrived", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    assert!(!next.run_pending(&tx).await.unwrap(), "a second notice");
    assert_eq!(provider.requests(), 0);
    let done = next.tasks().take(id).unwrap();
    assert!(done.text.contains("finished"), "{}", done.text);
    assert_eq!(session.counter(), "ran\n", "it ran a second time");
}

/// In-process work that finished and was reported before a restart is not
/// announced again as stopped; collecting it says its result was not kept.
#[tokio::test]
async fn in_process_work_reported_before_a_restart_is_not_called_stopped() {
    let session = Session::new();
    let (mut first, ids) = session
        .run_calls_then(
            vec![call("q1", "quick", "{}")],
            vec![vec![Item::assistant("noted")]],
        )
        .await;
    let handle = ids[0].clone();
    let id = first.tasks().parse_public_id(&handle).unwrap();
    eventually("it never finished", || {
        first.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    // Its notice, unless the first turn already delivered it.
    let (tx, _rx) = crate::event::channel();
    let _ = first.run_pending(&tx).await.unwrap();
    assert!(
        Durable::fold(&session.records())
            .tasks
            .iter()
            .any(|open| open.task.id == handle && open.notified)
    );
    drop(first);

    let (mut next, provider) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&handle).unwrap();
    assert!(!next.run_pending(&tx).await.unwrap(), "announced again");
    assert_eq!(provider.requests(), 0);
    let done = next.tasks().take(id).unwrap();
    assert_eq!(done.text, crate::durable::TASK_NOT_KEPT);
}

/// Cancelling a recorded task settles it in the journal with the next batch;
/// its spool goes once that is journaled, with a later batch if its command
/// was still being stopped.
#[tokio::test]
async fn cancelling_a_task_settles_it_and_removes_its_spool() {
    let session = Session::new();
    let (mut agent, ids) = session
        .first_run_then(
            HELD,
            false,
            vec![vec![Item::assistant("one")], vec![Item::assistant("two")]],
        )
        .await;
    let bash = ids[0].clone();
    let spool = session.spool("c1");
    eventually("the command never started", || session.counter() == "ran\n").await;
    let id = agent.tasks().parse_public_id(&bash).unwrap();
    assert!(agent.tasks().cancel(id));
    let (tx, _rx) = crate::event::channel();
    agent.run("anything", &tx).await.unwrap();
    assert!(!session.open(&bash), "cancel did not settle it");
    eventually("the cancelled command kept running", || {
        !matches!(crate::spool::found(&spool), crate::spool::Found::Alive(_))
    })
    .await;
    agent.run("more", &tx).await.unwrap();
    assert!(!spool.exists(), "the spool of a settled task stayed");
    assert!(!session.listed.load(Ordering::SeqCst));
}

/// A live process whose command line names `dir`, which is how a spool's
/// supervisor is recognised: the spool at `dir` then reads as still running.
fn fake_supervisor(dir: &Path) -> std::process::Child {
    std::fs::create_dir_all(dir).unwrap();
    use std::os::unix::process::CommandExt;
    // Its own group, so stopping it takes its `sleep` too.
    let child = std::process::Command::new("sh")
        .args(["-c", "sleep 100; :", "fake-supervisor"])
        .arg(dir)
        .process_group(0)
        .spawn()
        .unwrap();
    std::fs::write(dir.join("pid"), format!("{}\n", child.id())).unwrap();
    // Until it has exec'd, its command line is still its parent's.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !matches!(crate::spool::found(dir), crate::spool::Found::Alive(_)) {
        assert!(
            std::time::Instant::now() < deadline,
            "the fake supervisor never ran"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child
}

/// Stop a [`fake_supervisor`] and everything in its group.
fn stop(mut supervisor: std::process::Child) {
    let pgid = i32::try_from(supervisor.id()).unwrap();
    // SAFETY: a signal to a process group this test created.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    supervisor.wait().unwrap();
}

/// Settle task `q1` while its spool's supervisor still runs: the batch that
/// journals `TaskSettled` must leave the spool. Returns the agent, the spool
/// and its supervisor.
async fn settle_while_alive(session: &Session) -> (Agent, PathBuf, std::process::Child) {
    let (mut agent, ids) = session
        .run_calls_then(
            vec![call("q1", "quick", "{}")],
            vec![vec![Item::assistant("one")], vec![Item::assistant("two")]],
        )
        .await;
    let spool = session.spool("q1");
    let supervisor = fake_supervisor(&spool);
    let id = agent.tasks().parse_public_id(&ids[0]).unwrap();
    eventually("it never finished", || {
        agent.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    assert!(agent.tasks().take(id).is_some());
    let (tx, _rx) = crate::event::channel();
    agent.run("anything", &tx).await.unwrap();
    assert!(!session.open(&ids[0]), "collect did not settle it");
    assert!(spool.exists(), "a running supervisor's spool was removed");
    (agent, spool, supervisor)
}

/// A settled task's spool its command still held goes with a later batch.
#[tokio::test]
async fn a_settled_spool_still_alive_is_removed_with_a_later_batch() {
    let session = Session::new();
    let (mut agent, spool, supervisor) = settle_while_alive(&session).await;
    stop(supervisor);
    let (tx, _rx) = crate::event::channel();
    agent.run("more", &tx).await.unwrap();
    assert!(!spool.exists(), "the retry did not remove it");
}

/// A settled task's spool its command still held when its bruh went is
/// removed when the journal is next replayed.
#[tokio::test]
async fn a_settled_spool_still_alive_is_removed_on_the_next_replay() {
    let session = Session::new();
    let (agent, spool, supervisor) = settle_while_alive(&session).await;
    drop(agent);
    stop(supervisor);
    assert!(spool.exists());
    let (mut next, _) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    assert!(!spool.exists(), "the replay did not remove it");
}

/// A task with no spool in this journal's `.calls` (it ran on a computer the
/// agent was attached to, or never started) cannot be proven unstarted: it is
/// reported lost after a restart and its call is never run again, even though
/// `bash` is local and detached now.
#[tokio::test]
async fn a_task_without_a_local_spool_is_reported_lost_not_run_again() {
    let session = Session::new();
    let (first, ids) = session.first_run(HELD, false).await;
    let bash = ids[0].clone();
    session.release();
    let spool = session.spool("c1");
    eventually("the command never finished", || spool.join("exit").exists()).await;
    drop(first);
    // As if it had run elsewhere: nothing of it here.
    std::fs::remove_dir_all(&spool).unwrap();
    std::fs::remove_file(session.cwd.join("counter")).unwrap();

    let (mut next, provider) = session.agent(vec![vec![Item::assistant("noted")]]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).unwrap();
    assert_eq!(next.tasks().state(id), Some(crate::task::State::Failed));
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());
    let (_, notice) = seen(&provider);
    assert!(
        notice.contains(&format!(
            "Task {bash} (`bash`) {}",
            crate::durable::TASK_LOST
        )),
        "{notice}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(session.counter(), "", "the call was run again");
    assert!(!spool.exists());
}

/// A task whose completion notice was delivered only waits for the model to
/// collect it: its journal leaves the working index and needs no executor.
#[tokio::test]
async fn a_notified_task_does_not_keep_its_journal_listed() {
    let session = Session::new();
    let (mut first, ids) = session
        .first_run_then(HELD, false, vec![vec![Item::assistant("noted")]])
        .await;
    let bash = ids[0].clone();
    assert!(session.listed.load(Ordering::SeqCst));
    assert!(Durable::fold(&session.records()).needs_work_at(&session.path));
    session.release();
    let id = first.tasks().parse_public_id(&bash).unwrap();
    eventually("the command never finished", || {
        first.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    let (tx, _rx) = crate::event::channel();
    assert!(first.run_pending(&tx).await.unwrap());
    assert!(session.open(&bash), "the notice settled it");
    assert!(
        !session.listed.load(Ordering::SeqCst),
        "a notified task kept the journal listed"
    );
    assert!(!Durable::fold(&session.records()).needs_work_at(&session.path));
    drop(first);

    // Opening the session still takes it back to collect.
    let (mut next, _) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    assert!(!session.listed.load(Ordering::SeqCst));
    let id = next.tasks().parse_public_id(&bash).unwrap();
    eventually("the result never arrived", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    assert!(next.tasks().take(id).unwrap().text.contains("finished"));
}

// ---- In which batch a task's facts ride (#102, #103, #114) ----
//
// Adapt the audit's G1–G3 traces to check the release rules specified by
// `Bruh.Lifecycle.TaskFacts.applyFixed` against the Rust agent.

#[derive(Default)]
struct Parallel {
    script_action_done: tokio::sync::Notify,
    sibling_committed: tokio::sync::Notify,
}

impl Parallel {
    fn appended(&self, records: &[SessionRecord]) {
        if records.iter().any(|record| {
            matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "n1")
        }) {
            self.sibling_committed.notify_one();
        }
    }
}

/// Answer only after `Scripted` has queued its task facts, so `n1` commits
/// while those facts are waiting for `s2`.
struct Now(Arc<Parallel>);

#[async_trait]
impl Tool for Now {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        self.0.script_action_done.notified().await;
        ToolOut::Done(Done::ok("now"))
    }
}

fn receipt_id(receipt: &serde_json::Value) -> String {
    let object = match receipt {
        serde_json::Value::String(text) => serde_json::from_str(text).unwrap(),
        other => other.clone(),
    };
    object["future_id"].as_str().expect("a receipt").to_owned()
}

/// Queue task facts, then let `n1` commit before returning `s2`.
struct Scripted(Arc<Parallel>);

#[async_trait]
impl crate::execution::Coordinator for Scripted {
    async fn execute(
        &self,
        args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        let mut collected = serde_json::Value::Null;
        if args["start_cancel"].as_bool() == Some(true) {
            let receipt = host.call("hang", serde_json::json!({})).await?;
            let id = receipt_id(&receipt);
            host.call("tasks", serde_json::json!({"action": "cancel", "id": id}))
                .await?;
        }
        if let Some(handle) = args["collect"].as_str() {
            let args = serde_json::json!({"action": "collect", "id": handle});
            // A real script host request arrives on a spawned task, which
            // does not inherit the parent's task-local journal.
            collected = tokio::spawn(async move { host.call("tasks", args).await })
                .await
                .unwrap()?;
        }
        self.0.script_action_done.notify_one();
        self.0.sibling_committed.notified().await;
        Ok(serde_json::json!({ "collected": collected }))
    }
}

#[async_trait]
impl Tool for Scripted {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

fn register_scripted(tools: &Registry, parallel: &Arc<Parallel>) {
    tools
        .register(Arc::new(Now(parallel.clone())), definition("now", Async::Never))
        .unwrap();
    tools
        .register(
            Arc::new(Scripted(parallel.clone())),
            definition("scripted", Async::Never),
        )
        .unwrap();
}

fn result_of(records: &[SessionRecord], call: &str) -> String {
    records
        .iter()
        .find_map(|record| match record {
            SessionRecord::Item(Item::ToolResult { id, output, .. }) if id == call => {
                Some(output.to_string())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result of {call}"))
}

/// #114: the results of a parallel group are committed as each call
/// returns, not once the whole group has: a call that returned is durable
/// while a slower one of its group still runs.
#[tokio::test]
async fn a_result_is_committed_when_its_call_returns_not_with_its_group() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![
        vec![
            call("n1", "now", "{}"),
            call("s2", "scripted", "{}"),
        ],
        vec![Item::assistant("done")],
    ]);
    register_scripted(agent.tool_registry(), &session.parallel);
    let (tx, _rx) = crate::event::channel();
    tokio::time::timeout(Duration::from_secs(10), agent.run("go", &tx))
        .await
        .expect("n1's result must be journaled while s2 waits for it")
        .unwrap();
}

/// A coordinator that waits to be released, then starts `hang` in the
/// background: after its own receipt was committed.
struct LateCode(Arc<tokio::sync::Notify>);

#[async_trait]
impl crate::execution::Coordinator for LateCode {
    async fn execute(
        &self,
        _args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        self.0.notified().await;
        host.call("hang", serde_json::json!({})).await
    }
}

#[async_trait]
impl Tool for LateCode {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

/// #102: background work a *background* script starts after its own receipt
/// was committed is journaled with the next batch, and so is reported lost
/// after a restart rather than forgotten.
#[tokio::test]
async fn a_task_a_background_script_starts_later_is_journaled() {
    let session = Session::new();
    let release = Arc::new(tokio::sync::Notify::new());
    let (mut agent, _) = session.agent(vec![
        vec![call("s1", "late", r#"{"background":true}"#)],
        vec![Item::assistant("started")],
        vec![Item::assistant("noted")],
    ]);
    agent
        .tool_registry()
        .register(
            Arc::new(LateCode(release.clone())),
            definition("late", Async::Sometimes),
        )
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    assert_eq!(session.started().len(), 1);

    release.notify_one();
    eventually("the nested background task never appeared", || {
        agent.tasks().listing().len() == 2
    })
    .await;
    let listing = agent.tasks().listing();
    let hang = listing.iter().find(|t| t.tool == "hang").unwrap();
    let handle = agent.tasks().public_id(hang.id);
    // The script's completion notice is the next batch.
    assert!(agent.run_pending(&tx).await.unwrap());
    let started = session.started();
    assert!(
        started.iter().any(|task| task.id == handle),
        "the nested task was never journaled: {started:?}"
    );
    assert!(session.open(&handle));

    drop(agent);
    let (mut next, _) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    let id = next
        .tasks()
        .parse_public_id(&handle)
        .expect("the nested task is taken back after a restart");
    assert_eq!(next.tasks().state(id), Some(crate::task::State::Failed));
}

/// #103: a task started and cancelled inside one call, while another call of
/// its group is committed first, has its `TaskSettled` journaled after its
/// `TaskStarted`, and the fold closes it.
#[tokio::test]
async fn a_task_is_never_settled_in_the_journal_before_it_is_started() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![
        vec![
            call("n1", "now", "{}"),
            call("s2", "scripted", r#"{"start_cancel":true}"#),
        ],
        vec![Item::assistant("done")],
    ]);
    register_scripted(agent.tool_registry(), &session.parallel);
    let (tx, _rx) = crate::event::channel();
    tokio::time::timeout(Duration::from_secs(10), agent.run("go", &tx))
        .await
        .expect("the sibling must commit while the script waits")
        .unwrap();
    let records = session.records();
    let order: Vec<String> = records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Durable(Fact::TaskStarted(_)) => Some("TaskStarted".to_owned()),
            SessionRecord::Durable(Fact::TaskSettled { .. }) => Some("TaskSettled".to_owned()),
            SessionRecord::Item(Item::ToolResult { id, .. }) => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["n1", "s2", "TaskStarted", "TaskSettled"]);
    let started = session.started();
    assert_eq!(started.len(), 1);
    assert!(
        !session.open(&started[0].id),
        "the cancelled task folds open"
    );
    assert!(!Durable::fold(&records).needs_work_at(&session.path));
}

/// A journal that also notes, at each batch, whether a spool still exists.
struct Probed {
    path: PathBuf,
    batches: Arc<Mutex<Vec<Vec<SessionRecord>>>>,
    spool: PathBuf,
    seen: Arc<Mutex<Vec<bool>>>,
    parallel: Arc<Parallel>,
    refuse_collect_result: bool,
}

impl SessionWriter for Probed {
    fn path(&self) -> &Path {
        &self.path
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        anyhow::ensure!(
            !self.refuse_collect_result || !records.iter().any(|record| {
                matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "s2")
            }),
            "injected collecting result append failure"
        );
        self.seen.lock().unwrap().push(self.spool.exists());
        self.batches.lock().unwrap().push(records.to_vec());
        self.parallel.appended(records);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn set_working(&mut self, _working: bool) -> Result<()> {
        Ok(())
    }
}

/// #114 (G3): a script collects a finished command's task while another call
/// of its group is committed. The task's `TaskSettled`, and the removal of its
/// spool, wait for the script's result, which holds the collected output: a
/// crash in between loses nothing.
#[tokio::test]
async fn a_collected_task_is_settled_with_the_result_that_collected_it() {
    check_collect_boundary(false).await;
}

#[tokio::test]
async fn recovery_can_collect_again_when_the_collecting_append_failed() {
    check_collect_boundary(true).await;
}

async fn check_collect_boundary(refuse_collect_result: bool) {
    let session = Session::new();
    let (first, ids) = session.first_run("echo ran >> counter; echo precious-output", false).await;
    let handle = ids[0].clone();
    let spool = session.spool("c1");
    eventually("the command never finished", || spool.join("exit").exists()).await;
    drop(first);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let tools = crate::tools::builtin();
    register_scripted(&tools, &session.parallel);
    let collect = serde_json::json!({ "collect": handle }).to_string();
    let provider = Script::new(vec![
        vec![call("n1", "now", "{}"), call("s2", "scripted", &collect)],
        vec![Item::assistant("collected")],
    ]);
    let before = session.batches.lock().unwrap().len();
    let mut next = Agent::new(
        provider,
        tools,
        ToolCtx {
            cwd: session.cwd.clone(),
        },
    )
    .with_session(Box::new(Probed {
        path: session.path.clone(),
        batches: session.batches.clone(),
        spool: spool.clone(),
        seen: seen.clone(),
        parallel: session.parallel.clone(),
        refuse_collect_result,
    }));
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&handle).unwrap();
    eventually("the recorded result never arrived", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    let (tx, _rx) = crate::event::channel();
    let ran = tokio::time::timeout(Duration::from_secs(10), next.run_pending(&tx))
        .await
        .expect("the sibling must commit while the script waits");
    if refuse_collect_result {
        let error = ran.unwrap_err();
        assert!(format!("{error:#}").contains("injected collecting result append failure"));
        drop(next);
        assert!(spool.exists(), "a refused collect may not remove the spool");
        let (mut recovered, _) = session.agent(vec![]);
        recovered.recover(session.records()).unwrap();
        let original = recovered.tasks().parse_public_id(&handle).unwrap();
        eventually("the recovered output did not arrive", || {
            recovered.tasks().state(original) == Some(crate::task::State::Finished)
        }).await;
        assert!(recovered.tasks().collect_now(original).text.contains("precious-output"));
        assert_eq!(session.counter(), "ran\n");
        return;
    }
    assert!(ran.unwrap());

    let batches = session.batches.lock().unwrap().clone();
    let seen = seen.lock().unwrap().clone();
    let has = |batch: &Vec<SessionRecord>, call: &str| {
        batch.iter().any(
            |record| matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == call),
        )
    };
    let settled = |batch: &Vec<SessionRecord>| {
        batch
            .iter()
            .any(|record| matches!(record, SessionRecord::Durable(Fact::TaskSettled { .. })))
    };
    let n1 = batches
        .iter()
        .position(|b| has(b, "n1"))
        .expect("n1's batch");
    let s2 = batches
        .iter()
        .position(|b| has(b, "s2"))
        .expect("s2's batch");
    assert!(n1 < s2, "the script waits for n1");
    assert!(result_of(&batches[s2], "s2").contains("precious-output"));
    assert!(
        !settled(&batches[n1]),
        "TaskSettled rode another call's batch"
    );
    assert!(settled(&batches[s2]), "TaskSettled is not with the collect");
    assert!(
        seen[s2 - before],
        "the spool went before the collect's result"
    );
    assert!(!spool.exists(), "the settled task's spool is removed");

    // The journal prefix before the collecting result still has the task open.
    assert!(seen[n1 - before], "the spool must exist at the sibling's append");
    let crashed: Vec<SessionRecord> = batches[..=n1].concat();
    assert!(
        Durable::fold(&crashed)
            .tasks
            .iter()
            .any(|open| open.task.id == handle)
    );
}

struct RefusesResult(PathBuf);

impl SessionWriter for RefusesResult {
    fn path(&self) -> &Path {
        &self.0
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        anyhow::ensure!(
            !records.iter().any(|record| matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "fast")),
            "injected result append failure"
        );
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_result_is_not_reported_if_its_append_failed() {
    let session = Session::new();
    let mut agent = Agent::new(
        Script::new(vec![vec![call("fast", "sleep", r#"{"ms":1}"#)]]),
        crate::mock::tools(),
        ToolCtx { cwd: session.cwd.clone() },
    )
    .with_session(Box::new(RefusesResult(session.path.clone())));
    let (tx, mut rx) = crate::event::channel();
    let error = agent.run("go", &tx).await.unwrap_err();
    assert!(format!("{error:#}").contains("injected result append failure"));
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::ToolEnd { id, .. } if id == "fast"));
    }
}

#[tokio::test]
async fn duplicate_call_ids_in_one_response_are_rejected_before_starting_any_call() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![vec![
        call("same", "hang", "{}"),
        call("same", "quick", "{}"),
    ]]);
    let (tx, _rx) = crate::event::channel();
    let error = agent.run("go", &tx).await.unwrap_err();
    assert!(format!("{error:#}").contains("tool call ID \"same\" appears more than once"));
    assert!(agent.tasks().listing().is_empty());
    assert!(session.records().iter().all(|record| !matches!(
        record,
        SessionRecord::Item(Item::ToolCall { .. }) | SessionRecord::Durable(Fact::CallsStarted { .. })
    )));
}

#[tokio::test]
async fn recovery_does_not_dispatch_older_journals_with_ambiguous_open_calls() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![]);
    agent.recover(vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("same", "hang", "{}")),
        SessionRecord::Item(call("same", "quick", "{}")),
    ]).unwrap();
    let (tx, _rx) = crate::event::channel();
    let error = agent.run_pending(&tx).await.unwrap_err();
    assert!(format!("{error:#}").contains("tool call ID \"same\" appears more than once"));
    assert!(agent.tasks().listing().is_empty());
    let records = session.records();
    assert!(records.iter().all(|record| !matches!(record, SessionRecord::Durable(Fact::CallsStarted { .. }))));
    assert!(records.iter().any(|record| matches!(record, SessionRecord::Durable(Fact::TurnEnded(crate::durable::Outcome::Failed { .. })))));
}

struct StartsAProcess {
    in_run: bool,
    table: crate::process::Scope,
    seen: Arc<Mutex<Vec<(bool, bool, bool)>>>,
}

async fn start_and_look(
    table: crate::process::Scope,
    seen: Arc<Mutex<Vec<(bool, bool, bool)>>>,
    in_run: bool,
) -> Done {
    let mut cmd = tokio::process::Command::new("sleep");
    cmd.arg("5");
    crate::process::isolate(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let group = crate::process::Group::adopt(child.id());
    let pgid = group.pgid().unwrap();
    seen.lock().unwrap().push((
        in_run,
        table.groups().contains(&pgid),
        crate::process::Scope::root().groups().contains(&pgid),
    ));
    drop(group);
    let _ = child.wait().await;
    Done::ok("looked")
}

#[async_trait]
impl Tool for StartsAProcess {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        if self.in_run {
            ToolOut::Done(start_and_look(self.table.clone(), self.seen.clone(), true).await)
        } else {
            ToolOut::foreground(start_and_look(self.table.clone(), self.seen.clone(), false))
        }
    }
}

/// A process a tool starts inside `Tool::run` is in the agent's scope, as
/// one started by the work it hands back is (#117): ending the agent ends both.
#[tokio::test]
async fn a_process_started_inside_run_is_in_the_agents_scope() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![
        vec![call("p1", "inrun", "{}"), call("p2", "deferred", "{}")],
        vec![Item::assistant("looked")],
    ]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let table = agent.tasks().scope().clone();
    for (name, in_run) in [("inrun", true), ("deferred", false)] {
        agent
            .tool_registry()
            .register(
                Arc::new(StartsAProcess {
                    in_run,
                    table: table.clone(),
                    seen: seen.clone(),
                }),
                definition(name, Async::Never),
            )
            .unwrap();
    }
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen, vec![(false, true, true), (true, true, true)]);
}

// Issue #129, reproduced by the correctness initiative (#95, audit-lifecycle).

/// A foreground tool that never ends: a server, a watcher. It counts the
/// commands that started.
struct Serve(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait]
impl Tool for Serve {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        let started = self.0.clone();
        ToolOut::foreground(async move {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending().await
        })
    }
}

/// A foreground tool that ends at once.
struct Ping;

#[async_trait]
impl Tool for Ping {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::foreground(async { Done::ok("pong") })
    }
}

/// A coordinator (as `script` is) that awaits one nested foreground call.
struct Awaits(&'static str);

#[async_trait]
impl crate::execution::Coordinator for Awaits {
    async fn execute(
        &self,
        _args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        host.call(self.0, serde_json::json!({})).await
    }
}

#[async_trait]
impl Tool for Awaits {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

/// `scripts` background scripts, each awaiting a nested foreground command
/// that does not end; then one more foreground call, direct or nested in a
/// script. Whether that call's turn finished within thirty seconds, and how many
/// of the scripts are listed as background tasks.
async fn background_scripts_then_a_foreground_call(scripts: usize, nested: bool) -> (bool, usize) {
    let session = Session::new();
    let services: Vec<Item> = (0..scripts)
        .map(|i| call(&format!("s{i}"), "svc", r#"{"background":true}"#))
        .collect();
    let probe = if nested {
        call("p", "probe", "{}")
    } else {
        call("p", "ping", "{}")
    };
    let steps = vec![
        services,
        vec![Item::assistant("started")],
        vec![probe],
        vec![Item::assistant("answered")],
    ];
    let (mut agent, _provider) = session.agent(steps);
    let registry = agent.tool_registry();
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    registry
        .register(
            Arc::new(Serve(started.clone())),
            definition("serve", Async::Never),
        )
        .unwrap();
    registry
        .register(Arc::new(Ping), definition("ping", Async::Never))
        .unwrap();
    registry
        .register(
            Arc::new(Awaits("serve")),
            definition("svc", Async::Sometimes),
        )
        .unwrap();
    registry
        .register(Arc::new(Awaits("ping")), definition("probe", Async::Never))
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.run("start the services", &tx).await.unwrap();
    eventually("the scripts never became background tasks", || {
        agent
            .tasks()
            .listing()
            .iter()
            .filter(|t| t.tool == "svc")
            .count()
            == scripts
    })
    .await;
    eventually("the scripts' commands never started", || {
        started.load(std::sync::atomic::Ordering::SeqCst) == scripts
    })
    .await;
    let background = agent
        .tasks()
        .listing()
        .iter()
        .filter(|t| t.tool == "svc")
        .count();
    let finished =
        match tokio::time::timeout(Duration::from_secs(30), agent.run("is it up?", &tx)).await {
            Ok(turn) => {
                turn.expect("the turn ended with an error, which is not what is measured here");
                true
            }
            Err(_) => false,
        };
    (finished, background)
}

/// Issue #129: a script handed off or started in the background is a
/// background task, and so are the calls it awaits: a full set of background
/// scripts, each awaiting a command that never ends, must leave the
/// foreground pool to later foreground calls, direct or nested.
#[tokio::test]
async fn background_scripts_awaiting_endless_commands_leave_foreground_calls_free() {
    let max = crate::task::MAX_RUNNING;
    for nested in [false, true] {
        let kind = if nested {
            "nested in a script"
        } else {
            "direct"
        };
        let (finished, background) = background_scripts_then_a_foreground_call(max, nested).await;
        assert_eq!(background, max);
        assert!(
            finished,
            "{max} background scripts' nested calls starved a foreground call, {kind}"
        );
    }
}
