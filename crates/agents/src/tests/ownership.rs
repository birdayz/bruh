//! Every request gets exactly one reply, and an answered request never runs.
use super::*;
use bruh_core::event::EventTx;
use bruh_core::provider::{Request as ModelRequest, Response};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

#[derive(Clone, Copy)]
enum Mode {
    /// Commentary, then a blank final message.
    BlankFinal,
    /// The first call blocks until released, then fails.
    Fail,
    /// The first call blocks until the turn is stopped.
    Hold,
    /// Always answers.
    Answer,
    /// Says something and calls a tool, then fails on the next call.
    PartialThenFail,
}

struct Probe {
    mode: Mode,
    entered: Semaphore,
    release: Semaphore,
    calls: AtomicUsize,
    seen: Mutex<Vec<String>>,
}

impl Probe {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl bruh_core::Provider for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn default_model(&self) -> &str {
        "probe-1"
    }
    async fn stream(&self, req: ModelRequest<'_>, _: &EventTx) -> Result<Response> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .unwrap()
            .extend(req.items.iter().filter_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            }));
        let items = match self.mode {
            Mode::BlankFinal => vec![
                Item::assistant("commentary, not final"),
                Item::assistant(""),
            ],
            Mode::PartialThenFail if call == 0 => vec![
                Item::assistant("halfway there"),
                Item::ToolCall {
                    id: "c1".into(),
                    name: "missing".into(),
                    args: "{}".into(),
                    opaque: None,
                },
            ],
            Mode::PartialThenFail => anyhow::bail!("second call failed"),
            Mode::Fail | Mode::Hold if call == 0 => {
                self.entered.add_permits(1);
                self.release.acquire().await.unwrap().forget();
                anyhow::bail!("first request failed");
            }
            _ => vec![Item::assistant(format!("answer {call}"))],
        };
        Ok(Response {
            items,
            usage: Default::default(),
            ttft: None,
        })
    }
}

/// Rejects every assistant message, so a turn reads its input, then fails
/// to commit its answer and leaves the journal poisoned.
struct RejectAnswers(PathBuf);
impl SessionWriter for RejectAnswers {
    fn path(&self) -> &Path {
        &self.0
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if records.iter().any(|record| {
            matches!(
                record,
                SessionRecord::Item(Item::Message {
                    role: Role::Assistant,
                    ..
                })
            )
        }) {
            anyhow::bail!("disk full");
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

struct Host {
    provider: Arc<Probe>,
    poisoned: bool,
}

#[async_trait]
impl Factory for Host {
    async fn build(&self, build: Build) -> Result<Agent> {
        Ok(Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
            },
        )
        .with_system(build.preamble))
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        if self.poisoned {
            Ok(Box::new(RejectAnswers(path.into())))
        } else {
            bruh_session_store::create_unlisted(path, meta)
        }
    }
    fn open_journal(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        anyhow::bail!("unused")
    }
}

struct Run {
    agents: Agents,
    root: Agent,
    probe: Arc<Probe>,
    _dir: tempfile::TempDir,
}

async fn start(mode: Mode, poisoned: bool) -> Run {
    let probe = Probe::new(mode);
    let dir = tempfile::tempdir().unwrap();
    let root = Agent::new(
        probe.clone(),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    let agents = Agents::new(
        Arc::new(Host {
            provider: probe.clone(),
            poisoned,
        }),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    agents.attach_root(root.inbox(), Some(&dir.path().join("root.jsonl")));
    agents.create(ROOT, create_request("helper")).await.unwrap();
    Run {
        agents,
        root,
        probe,
        _dir: dir,
    }
}

impl Run {
    async fn settled(&self, turns: u32) -> Entry {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let entry = self.agents.entry("helper").unwrap();
                if entry.turns >= turns && entry.state != State::Running {
                    return entry;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("helper never settled")
    }
    fn queued(&self) -> bool {
        !inbox_of(&self.agents.shared.table.lock().unwrap(), "helper")
            .unwrap()
            .is_empty()
    }
}

#[tokio::test]
async fn a_blank_final_answers_no_reply_not_earlier_commentary() {
    let run = start(Mode::BlankFinal, false).await;
    run.agents.send(ROOT, "helper", "work").unwrap();
    run.settled(1).await;
    assert_eq!(
        run.root.inbox().pending_users(),
        ["[reply from helper to #1]\n(no reply)"]
    );
}

#[tokio::test]
async fn a_failed_turn_answers_and_withdraws_requests_it_never_read() {
    let run = start(Mode::Fail, false).await;
    run.agents.send(ROOT, "helper", "FIRST").unwrap();
    run.probe.entered.acquire().await.unwrap().forget();
    run.agents.send(ROOT, "helper", "SECOND").unwrap();
    run.probe.release.add_permits(1);
    idle(&run.agents).await;
    assert_eq!(
        run.root.inbox().pending_users(),
        ["[reply from helper to #1, #2]\nhelper failed: first request failed"]
    );
    assert_eq!(run.probe.calls.load(Ordering::SeqCst), 1);
    assert!(
        !run.probe
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|text| text.contains("SECOND"))
    );
    let entry = run.agents.entry("helper").unwrap();
    assert!(entry.waiting.is_empty());
    assert!(!run.queued(), "the unread request left the queue");
    assert_eq!(entry.turns, 1);
}

#[tokio::test]
async fn stop_preserves_an_unread_request_queued_after_turn_publication() {
    let run = start(Mode::Hold, false).await;
    run.agents.send(ROOT, "helper", "FIRST").unwrap();
    run.probe.entered.acquire().await.unwrap().forget();
    run.agents.send(ROOT, "helper", "SECOND").unwrap();
    run.agents.stop(Some(ROOT), "helper").unwrap();
    idle(&run.agents).await;
    assert_eq!(
        run.root.inbox().pending_users(),
        [
            "[reply from helper to #1]\nhelper was stopped",
            "[reply from helper to #2]\nanswer 1",
        ]
    );
    assert_eq!(run.probe.calls.load(Ordering::SeqCst), 2);
    assert_eq!(run.agents.entry("helper").unwrap().turns, 2);
}

#[tokio::test]
async fn requests_arriving_after_a_finished_turn_still_run_and_are_answered() {
    let run = start(Mode::Answer, false).await;
    run.agents.send(ROOT, "helper", "one").unwrap();
    run.settled(1).await;
    run.agents.send(ROOT, "helper", "two").unwrap();
    run.settled(2).await;
    assert_eq!(
        run.root.inbox().pending_users(),
        [
            "[reply from helper to #1]\nanswer 0",
            "[reply from helper to #2]\nanswer 1"
        ]
    );
}

#[tokio::test]
async fn a_poisoned_journal_pauses_instead_of_retrying_queued_input() {
    let run = start(Mode::Answer, true).await;
    run.agents.send(ROOT, "helper", "one").unwrap();
    run.settled(1).await;
    run.agents.send(ROOT, "helper", "two").unwrap();
    let entry = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let entry = run.agents.entry("helper").unwrap();
            if matches!(entry.state, State::Paused(_)) {
                return entry;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("helper never paused");
    let State::Paused(reason) = &entry.state else {
        unreachable!()
    };
    assert!(reason.contains("failure"), "{reason}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(run.probe.calls.load(Ordering::SeqCst), 1);
    let replies = run.root.inbox().pending_users();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert!(
        replies[0].starts_with("[reply from helper to #1]\nhelper failed: "),
        "{replies:?}"
    );
    assert!(
        replies[1].starts_with("[reply from helper to #2]\nhelper paused after a failure: "),
        "{replies:?}"
    );
    assert!(entry.waiting.is_empty());
    assert!(!run.queued());
    // The human speaking lets it try again on new input: it pauses again
    // without calling the provider, rather than looping.
    run.agents.from_human("helper", "three").unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(
        run.agents.entry("helper").unwrap().state,
        State::Paused(_)
    ));
    assert_eq!(run.probe.calls.load(Ordering::SeqCst), 1);
}

fn done(out: bruh_core::tool::ToolOut) -> bruh_core::tool::Done {
    match out {
        bruh_core::tool::ToolOut::Done(done) => done,
        _ => panic!("agents actions never defer"),
    }
}

#[tokio::test]
async fn direct_stop_tool_explains_which_unread_requests_stay_queued() {
    let s = session(script(serde_json::json!([])));
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    let out = done(
        bruh_core::Tool::run(
            &s.agents.tool(ROOT),
            serde_json::json!({"action":"stop", "name":"lead"}),
            &ctx,
        )
        .await,
    );
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("Unread requests queued after the turn was marked Running (or after Stop if it came first) stay queued."), "{}", out.text);
}

#[tokio::test]
async fn a_tool_from_a_replaced_tree_cannot_act_in_the_new_one() {
    let s = session(script(serde_json::json!([])));
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    let old = s.agents.tool("lead");
    s.agents.attach_root(s.root.inbox(), None);
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents
        .create(ROOT, create_request("victim"))
        .await
        .unwrap();
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    for args in [
        serde_json::json!({"action":"send", "to":ROOT, "message":"stale"}),
        serde_json::json!({"action":"create", "name":"intruder"}),
        serde_json::json!({"action":"stop", "name":"victim"}),
        serde_json::json!({"action":"delete", "name":"victim"}),
    ] {
        let out = done(bruh_core::Tool::run(&old, args.clone(), &ctx).await);
        assert!(
            out.is_error && out.text.contains("replaced"),
            "{args}: {}",
            out.text
        );
    }
    assert!(s.agents.entry("intruder").is_none());
    assert!(s.agents.entry("victim").is_some());
    assert!(s.root.inbox().pending_users().is_empty());
}

#[tokio::test]
async fn a_deleted_agents_tool_cannot_act_even_if_its_name_is_reused() {
    let s = session(script(serde_json::json!([])));
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    let old = s.agents.tool("lead");
    s.agents.delete(None, "lead").unwrap();
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    let ctx = ToolCtx {
        cwd: std::env::temp_dir(),
    };
    let out = done(
        bruh_core::Tool::run(
            &old,
            serde_json::json!({"action":"send", "to":ROOT, "message":"after deletion"}),
            &ctx,
        )
        .await,
    );
    assert!(
        out.is_error && out.text.contains("was deleted"),
        "{}",
        out.text
    );
    assert!(s.root.inbox().pending_users().is_empty());
    // The new agent of that name has its own, working tool.
    let new = s.agents.tool("lead");
    let out = done(
        bruh_core::Tool::run(
            &new,
            serde_json::json!({"action":"send", "to":ROOT, "message":"current"}),
            &ctx,
        )
        .await,
    );
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[note from lead]\ncurrent"]
    );
}

#[tokio::test]
async fn a_failure_reports_the_work_done_before_it() {
    let run = start(Mode::PartialThenFail, false).await;
    run.agents.send(ROOT, "helper", "work").unwrap();
    run.settled(1).await;
    assert_eq!(
        run.root.inbox().pending_users(),
        [
            "[reply from helper to #1]\nhelper failed: second call failed\n\nIts last message before that:\nhalfway there"
        ]
    );
}
