//! Background tasks across a restart (`docs/specs/lifecycle.md`, background
//! tasks across a restart): a successor takes back what its journal recorded.

use super::*;
use crate::durable::{Durable, Fact, StartedTask};
use std::time::Duration;

/// A journal that keeps its records, at a real path, so spools sit beside it.
struct Kept {
    path: PathBuf,
    records: Arc<Mutex<Vec<SessionRecord>>>,
}

impl SessionWriter for Kept {
    fn path(&self) -> &Path {
        &self.path
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.records.lock().unwrap().extend_from_slice(records);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Background work that only lives in this process, as a script's does.
struct Hang;

#[async_trait]
impl Tool for Hang {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::deferred(std::future::pending())
    }
}

/// One session's directory and journal.
struct Session {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    path: PathBuf,
    records: Arc<Mutex<Vec<SessionRecord>>>,
}

impl Session {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        Session {
            path: cwd.join("session.jsonl"),
            cwd,
            records: Arc::default(),
            _dir: dir,
        }
    }

    /// An agent of this session (or of the journal at `path`) answering with
    /// `steps`.
    fn agent_at(&self, path: &Path, steps: Vec<Vec<Item>>) -> (Agent, Arc<Script>) {
        let tools = crate::tools::builtin();
        tools
            .register(
                Arc::new(Hang),
                ToolDef {
                    name: "hang".into(),
                    description: "hang".into(),
                    parameters: serde_json::json!({ "type": "object", "properties": {} }),
                    asyncness: Async::Always,
                    concurrency: Concurrency::Parallel,
                },
            )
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
            records: self.records.clone(),
        }));
        (agent, provider)
    }

    fn agent(&self, steps: Vec<Vec<Item>>) -> (Agent, Arc<Script>) {
        self.agent_at(&self.path, steps)
    }

    fn records(&self) -> Vec<SessionRecord> {
        self.records.lock().unwrap().clone()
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

    /// The spool of the background task call `call` started.
    fn spool(&self, call: &str) -> PathBuf {
        crate::spool::calls_dir(&self.path)
            .join(crate::spool::dir_name(&crate::spool::task_call(call)))
    }

    fn counter(&self) -> String {
        std::fs::read_to_string(self.cwd.join("counter")).unwrap_or_default()
    }

    /// The first run: a turn that starts a background command (call `c1`) and,
    /// with `hang`, in-process background work (call `c2`). Returns the agent
    /// and the handles the model was given.
    async fn first_run(&self, command: &str, hang: bool) -> (Agent, Vec<String>) {
        let mut calls = vec![call(
            "c1",
            "bash",
            &serde_json::json!({ "command": command, "background": true }).to_string(),
        )];
        if hang {
            calls.push(call("c2", "hang", "{}"));
        }
        let (mut agent, _) = self.agent(vec![calls, vec![Item::assistant("started")]]);
        let (tx, _rx) = crate::event::channel();
        agent.run("go", &tx).await.unwrap();
        let started = self.started();
        assert_eq!(started.len(), 1 + usize::from(hang), "{started:?}");
        assert_eq!(started[0].call.as_deref(), Some("c1"));
        assert_eq!(started[0].journal, self.path.to_string_lossy());
        // Each handle is journaled with the receipt that names it.
        let results = format!("{:?}", agent.records());
        for task in &started {
            assert!(results.contains(&task.id), "{results}");
        }
        (agent, started.into_iter().map(|task| task.id).collect())
    }
}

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

/// Process-wide state (`suspend_detached`): runs alone, in a fresh copy of
/// the test binary, as a daemon's restart does.
#[tokio::test]
async fn a_running_background_command_is_adopted_after_a_restart() {
    const HELPER: &str = "BRUH_TEST_TASK_REATTACH";
    if std::env::var_os(HELPER).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agent::tests::task_reattach::a_running_background_command_is_adopted_after_a_restart",
                "--test-threads=1",
            ])
            .env(HELPER, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let session = Session::new();
    let (mut first, ids) = session
        .first_run(
            "echo ran >> counter; while [ ! -e release ]; do sleep 0.02; done; echo finished",
            true,
        )
        .await;
    let (bash, hang) = (ids[0].clone(), ids[1].clone());
    let spool = session.spool("c1");
    eventually("the command never started", || session.counter() == "ran\n").await;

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
        vec![call(
            "c3",
            "tasks",
            &serde_json::json!({ "action": "collect", "id": bash }).to_string(),
        )],
        vec![Item::assistant("collected")],
    ]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).expect("the old handle");
    assert!(matches!(
        next.tasks().state(id),
        Some(crate::task::State::Queued | crate::task::State::Running)
    ));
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
    assert!(notice.contains("was lost when bruh restarted"), "{notice}");
    assert!(!notice.contains(&bash), "{notice}");

    // The adopted command ends: the usual notice, and collect by the old id.
    std::fs::write(session.cwd.join("release"), "").unwrap();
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

    // Collected and reported, both are settled, and the task's spool is gone.
    let fold = Durable::fold(&session.records());
    assert!(fold.tasks.is_empty(), "{:?}", fold.tasks);
    assert!(!spool.exists());
}

#[tokio::test]
async fn a_task_that_finished_while_bruh_was_down_is_delivered() {
    let session = Session::new();
    let (first, ids) = session
        .first_run("echo ran >> counter; echo finished", false)
        .await;
    let bash = ids[0].clone();
    // It ends while no notice was delivered, and then its bruh goes.
    let spool = session.spool("c1");
    eventually("the command never finished", || spool.join("exit").exists()).await;
    drop(first);

    let (mut next, provider) = session.agent(vec![
        vec![call(
            "c3",
            "tasks",
            &serde_json::json!({ "action": "collect", "id": bash }).to_string(),
        )],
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
    let (third, _) = session.agent(vec![]);
    let mut third = third;
    third.recover(session.records()).unwrap();
    let error = third.tasks().parse_public_id(&bash).unwrap_err();
    assert!(error.contains("predates a restart"), "{error}");
    assert!(third.tasks().listing().is_empty());
    assert!(!spool.exists());
}

#[tokio::test]
async fn a_handle_of_another_session_still_fails() {
    let session = Session::new();
    let (first, ids) = session
        .first_run("echo ran >> counter; echo finished", false)
        .await;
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
