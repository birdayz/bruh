//! Durable agents (RFC 0035): a host shutdown leaves turns running, a restart
//! continues them, and a request is answered exactly once however many
//! executors it takes.
use super::*;
use bruh_core::durable::Durable;

struct Life {
    agents: Agents,
    root: Inbox,
}

fn life(provider: Arc<dyn bruh_core::Provider>, root: Inbox, journal: &Path) -> Life {
    let agents = Agents::new(
        Arc::new(Fixture { provider }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    agents.attach_root(root.clone(), Some(journal));
    Life { agents, root }
}

/// A root with a model, whose inbox is where replies arrive.
fn root_agent() -> Agent {
    Agent::new(
        script(serde_json::json!([])),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
}

fn fold(entry: &Entry) -> Durable {
    let journal = entry.journal.as_ref().expect("agents have journals");
    Durable::fold(&bruh_session_store::load(journal).unwrap().records)
}

fn fold_at(journal: &Path) -> Durable {
    Durable::fold(&bruh_session_store::load(journal).unwrap().records)
}

/// Poll until `condition`; only a hang becomes a failure.
async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// A reply and a note queued for a root that is mid-turn wait in its durable
/// inbox: the host exits before the root reads them, and the root reopened
/// from its journal (fresh memory, not the same `Inbox`) still has them,
/// while the child's journal says its reply was delivered.
#[tokio::test]
async fn replies_and_notes_to_a_busy_root_survive_reopening_it_from_its_journal() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let provider = script(serde_json::json!([{ "agent": "worker", "text": "the answer" }]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let tool_ctx = || ToolCtx {
        cwd: dir.path().into(),
    };

    // First life. Nobody drives the root: it stands for one in a long turn.
    let root = Agent::new(provider.clone(), Registry::new(), tool_ctx())
        .with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let first = life(provider.clone(), root.inbox(), &journal);
    first
        .agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    root.inbox().push_user("typed while the root is busy");
    first.agents.send(ROOT, "worker", "question").unwrap();
    idle(&first.agents).await;
    assert!(matches!(
        first.agents.send("worker", ROOT, "fyi: halfway").unwrap(),
        Sent::Note
    ));
    let child_journal = first.agents.entry("worker").unwrap().journal.unwrap();
    until("the child records Replied", || {
        fold_at(&child_journal).owed.is_empty()
    })
    .await;
    let queued = root.inbox().pending_users();
    assert_eq!(queued.len(), 3, "{queued:?}");
    first.agents.suspend(Duration::from_secs(5)).await;
    drop(first);
    drop(root);

    // Second life: fresh memory, the same journals.
    let provider = script(serde_json::json!([]));
    let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
    let mut root = Agent::new(provider.clone(), Registry::new(), tool_ctx()).with_session(writer);
    root.recover(loaded.records).unwrap();
    let second = life(provider, root.inbox(), &journal);
    let (restored, failed) = second.agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    idle(&second.agents).await;
    assert!(
        fold_at(&child_journal).owed.is_empty(),
        "the child's journal says its reply was delivered"
    );
    assert_eq!(
        root.inbox().pending_users(),
        queued,
        "everything queued for the root survives, in order, exactly once"
    );
}

#[tokio::test]
async fn a_suspended_child_continues_after_restart_and_replies_once() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root_agent = root_agent();
    let root = root_agent.inbox();

    // First life: the worker is in its provider request when the host exits.
    let first = life(
        script(serde_json::json!([
            { "agent": "worker", "delay_ms": 600_000, "text": "never delivered" },
        ])),
        root.clone(),
        &journal,
    );
    first
        .agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    first.agents.send(ROOT, "worker", "build it").unwrap();
    let entry = first.agents.entry("worker").unwrap();
    until("the worker's turn is journaled", || {
        let fold = fold(&entry);
        fold.working && fold.owed.contains_key("1")
    })
    .await;
    first.agents.suspend(Duration::from_secs(5)).await;
    assert!(
        first.root.pending_users().is_empty(),
        "a suspension answers nobody: {:?}",
        first.root.pending_users()
    );
    let before = fold(&entry);
    assert!(before.working, "the journal still says the turn is running");
    assert_eq!(before.owed.get("1").map(String::as_str), Some(ROOT));

    // Second life: the same journals, a provider that answers.
    let second = life(
        script(serde_json::json!([{ "agent": "worker", "text": "all done" }])),
        root.clone(),
        &journal,
    );
    let (restored, failed) = second.agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    idle(&second.agents).await;
    until("the reply is recorded", || fold(&entry).owed.is_empty()).await;
    assert_eq!(
        second.root.pending_users(),
        ["[reply from worker to #1]\nall done"]
    );
    let after = fold(&entry);
    assert!(!after.working);
    assert_eq!(after.last, Some(bruh_core::durable::Outcome::Done));
    assert!(second.agents.entry("worker").unwrap().waiting.is_empty());
    assert_eq!(
        second.agents.entry("worker").unwrap().last_reply.as_deref(),
        Some("all done")
    );

    // A third life finds nothing owed and says nothing more.
    second.agents.suspend(Duration::from_secs(5)).await;
    let third = life(script(serde_json::json!([])), Inbox::new(), &journal);
    let (restored, failed) = third.agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(third.root.pending_users().is_empty());
    assert_eq!(
        second.root.pending_users().len(),
        1,
        "delivered exactly once"
    );
}

#[tokio::test]
async fn a_child_that_finished_but_owes_its_reply_delivers_it_on_restore() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root_agent = root_agent();
    let first = life(
        script(serde_json::json!([{ "agent": "worker", "text": "the answer" }])),
        root_agent.inbox(),
        &journal,
    );
    first
        .agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    first.agents.send(ROOT, "worker", "question").unwrap();
    idle(&first.agents).await;
    let entry = first.agents.entry("worker").unwrap();
    let path = entry.journal.clone().unwrap();
    until("the reply is recorded", || fold(&entry).owed.is_empty()).await;
    assert_eq!(
        first.root.pending_users(),
        ["[reply from worker to #1]\nthe answer"]
    );
    first.agents.suspend(Duration::from_secs(5)).await;

    // The host died after the turn ended and before it recorded the reply:
    // the journal has everything but the `replied` fact.
    let text = std::fs::read_to_string(&path).unwrap();
    let kept: Vec<_> = text
        .lines()
        .filter(|line| !line.contains("\"replied\""))
        .collect();
    assert!(
        kept.len() < text.lines().count(),
        "found the fact to remove"
    );
    std::fs::write(&path, kept.join("\n") + "\n").unwrap();
    let owed = fold_at(&path);
    assert!(!owed.working);
    assert_eq!(owed.owed.get("1").map(String::as_str), Some(ROOT));

    let second = life(script(serde_json::json!([])), Inbox::new(), &journal);
    let (restored, failed) = second.agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    assert_eq!(
        second.root.pending_users(),
        ["[reply from worker to #1]\nthe answer"],
        "the last final response is delivered again"
    );
    assert!(fold_at(&path).owed.is_empty(), "and recorded");
}

#[tokio::test]
async fn stopping_an_agent_still_answers_its_requester_and_records_it() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root_agent = root_agent();
    let s = life(
        script(serde_json::json!([
            { "agent": "worker", "delay_ms": 600_000, "text": "never" },
        ])),
        root_agent.inbox(),
        &journal,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    s.agents.send(ROOT, "worker", "build it").unwrap();
    let entry = s.agents.entry("worker").unwrap();
    until("the worker runs", || {
        s.agents.entry("worker").unwrap().state == State::Running && fold(&entry).working
    })
    .await;
    s.agents.stop(None, "worker").unwrap();
    until("the stop is answered", || {
        !s.root.pending_users().is_empty()
    })
    .await;
    assert_eq!(
        s.root.pending_users(),
        ["[reply from worker to #1]\nworker was stopped"]
    );
    until("the reply is recorded", || fold(&entry).owed.is_empty()).await;
    assert_eq!(
        fold(&entry).last,
        Some(bruh_core::durable::Outcome::Stopped)
    );
}

#[tokio::test]
async fn deleting_an_agent_still_answers_its_requester() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root_agent = root_agent();
    let s = life(
        script(serde_json::json!([
            { "agent": "worker", "delay_ms": 600_000, "text": "never" },
        ])),
        root_agent.inbox(),
        &journal,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    s.agents.send(ROOT, "worker", "build it").unwrap();
    let entry = s.agents.entry("worker").unwrap();
    until("the worker runs", || fold(&entry).working).await;
    s.agents.delete(None, "worker").unwrap();
    assert_eq!(
        s.root.pending_users(),
        ["[reply from worker to #1]\nworker was deleted"]
    );
}

/// #110: an answer that resolved an `Answer` lives only in memory until it is
/// taken, so the child records `Replied` only then. A host exit before that
/// delivers it to the requester's inbox after the restart.
#[tokio::test]
async fn an_awaited_answer_is_recorded_only_once_taken_and_otherwise_redelivered() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root_agent = root_agent();
    let first = life(
        script(serde_json::json!([
            { "agent": "worker", "text": "the answer" },
            { "agent": "worker", "text": "the second answer" },
        ])),
        root_agent.inbox(),
        &journal,
    );
    first
        .agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let entry = first.agents.entry("worker").unwrap();
    let path = entry.journal.clone().unwrap();

    // Taken: recorded once the holder has it.
    let awaited = first.agents.ask(ROOT, "worker", "question").unwrap();
    idle(&first.agents).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fold_at(&path).owed.get("1").map(String::as_str),
        Some(ROOT),
        "an answer nobody has taken yet is still owed"
    );
    assert_eq!(awaited.await.unwrap(), "the answer");
    until("the taken answer is recorded", || {
        fold_at(&path).owed.is_empty()
    })
    .await;

    // Not taken when the host exits: delivered to the inbox after a restart.
    let awaited = first.agents.ask(ROOT, "worker", "again").unwrap();
    idle(&first.agents).await;
    first.agents.suspend(Duration::from_secs(5)).await;
    assert_eq!(fold_at(&path).owed.get("2").map(String::as_str), Some(ROOT));
    // The process is gone: nothing of its memory runs again.
    std::mem::forget(awaited);
    let second = life(script(serde_json::json!([])), Inbox::new(), &journal);
    let (restored, failed) = second.agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    assert_eq!(
        second.root.pending_users(),
        ["[reply from worker to #2]\nthe second answer"]
    );
    assert!(fold_at(&path).owed.is_empty(), "and recorded");
}

/// #110, #112: a script's handoff acknowledges a taken answer when the script
/// returns; a script that fails, hits its wall time or is cancelled after
/// taking it sends it to the requester's inbox, so it is never lost with it.
#[tokio::test]
async fn a_script_that_took_an_answer_and_failed_leaves_it_in_the_inbox() {
    use bruh_core::execution::Handoffs;
    for end in ["return", "fail", "cancel"] {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("sessions").join("root.jsonl");
        let root_agent = root_agent();
        let s = life(
            script(serde_json::json!([{ "agent": "worker", "text": "the answer" }])),
            root_agent.inbox(),
            &journal,
        );
        s.agents
            .create(ROOT, create_request("worker"))
            .await
            .unwrap();
        let path = s.agents.entry("worker").unwrap().journal.unwrap();
        let handoffs = Handoffs::new();
        let awaited = s.agents.ask(ROOT, "worker", "question").unwrap();
        let ticket = crate::script::hand_over(&handoffs, awaited).unwrap();
        let taken = tokio::time::timeout(
            Duration::from_secs(10),
            std::future::poll_fn(|cx| handoffs.poll(ticket, cx)),
        )
        .await
        .unwrap();
        assert_eq!(taken, Some(Ok(serde_json::Value::from("the answer"))));
        idle(&s.agents).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            fold_at(&path).owed.get("1").map(String::as_str),
            Some(ROOT),
            "{end}: a script holding the answer in memory has not made it durable"
        );
        match end {
            "return" => handoffs.finish(),
            "fail" => handoffs.fail(),
            _ => handoffs.cancel(),
        }
        until("the answer is recorded", || fold_at(&path).owed.is_empty()).await;
        let expected: &[&str] = if end == "return" {
            &[]
        } else {
            &["[reply from worker to #1]\nthe answer"]
        };
        assert_eq!(s.root.pending_users(), expected, "{end}");
    }
}

/// The recoverable reply must not acquire another turn's text. The next turn
/// retires the previous in-memory reply, and its own blank final stays blank.
#[tokio::test]
async fn restart_after_a_new_turn_does_not_substitute_another_turns_answer() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root = root_agent();
    let first = life(
        script(serde_json::json!([
            {"agent": "worker", "text": "first answer only"},
            {"agent": "worker", "text": " "},
        ])),
        root.inbox(),
        &journal,
    );
    first
        .agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let earlier = first.agents.ask(ROOT, "worker", "first question").unwrap();
    idle(&first.agents).await;
    let latest = first.agents.ask(ROOT, "worker", "second question").unwrap();
    idle(&first.agents).await;
    first.agents.suspend(Duration::from_secs(5)).await;
    let owed = fold(&first.agents.entry("worker").unwrap()).owed;
    assert!(
        !owed.contains_key("1"),
        "an older turn cannot supply the latest answer"
    );
    assert!(owed.contains_key("2"), "the blank answer is still owed");

    let second = life(script(serde_json::json!([])), Inbox::new(), &journal);
    let (restored, failed) = second.agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    assert_eq!(
        second.root.pending_users(),
        ["[reply from worker to #2]\n(no reply)"]
    );
    drop(first);
    drop((earlier, latest));
}

#[tokio::test]
async fn a_running_stop_records_rejection_without_waiting_for_the_holder() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    let root = root_agent();
    let (provider, mut rounds) = awaits::Gated::new(
        serde_json::json!([{"agent": "worker", "text": "never runs"}]),
        &["worker"],
    );
    let s = life(provider, root.inbox(), &journal);
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let answer = s.agents.ask(ROOT, "worker", "question").unwrap();
    awaits::entered(&mut rounds, "worker").await;
    let worker = s.agents.entry("worker").unwrap();
    assert!(fold(&worker).owed.contains_key("1"));
    s.agents.stop(None, "worker").unwrap();
    idle(&s.agents).await;
    s.agents.suspend(Duration::from_secs(5)).await;
    assert!(
        fold(&worker).owed.is_empty(),
        "the stopped turn did not defer Replied"
    );
    assert!(answer.await.unwrap_err().0.contains("was stopped"));
}
/// A durable inbox whose writes wait until the test lets them through.
struct SlowStore {
    entered: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    kept: std::sync::Mutex<Vec<bruh_core::session::StoredInput>>,
}

impl SlowStore {
    fn new() -> (
        Arc<Self>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release, release_rx) = std::sync::mpsc::channel();
        let store = Arc::new(SlowStore {
            entered,
            release: std::sync::Mutex::new(release_rx),
            kept: Default::default(),
        });
        (store, entered_rx, release)
    }
}

impl bruh_core::session::DurableInbox for SlowStore {
    fn put(&self, input: &bruh_core::session::StoredInput) -> Result<()> {
        let _ = self.entered.send(());
        let _ = self.release.lock().unwrap().recv();
        self.kept.lock().unwrap().push(input.clone());
        Ok(())
    }
    fn remove(&self, ids: &[String]) -> Result<()> {
        self.kept
            .lock()
            .unwrap()
            .retain(|input| !ids.contains(&input.id));
        Ok(())
    }
    fn list(&self) -> Result<Vec<bruh_core::session::StoredInput>> {
        Ok(self.kept.lock().unwrap().clone())
    }
}

/// #112: a request's durable copy is written outside the session's agents
/// table lock, so a slow disk under one send does not stall every other agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_durable_inbox_does_not_hold_the_agents_table() {
    let s = session(script(
        serde_json::json!([{ "agent": "worker", "text": "done" }]),
    ));
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let (store, entered_rx, release) = SlowStore::new();
    {
        let table = s.agents.shared.table.lock().unwrap();
        let slot = table
            .slots
            .iter()
            .find(|slot| slot.spec.name == "worker")
            .unwrap();
        slot.inbox.set_durable_inbox(Some(store.clone()));
    }
    let agents = s.agents.clone();
    let sending = std::thread::spawn(move || agents.send(ROOT, "worker", "question"));
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the send writes its durable copy");
    // The table is free while the copy is written.
    let (looked, looked_rx) = std::sync::mpsc::channel();
    let agents = s.agents.clone();
    std::thread::spawn(move || {
        let _ = looked.send(agents.entry("worker").is_some());
    });
    let free = looked_rx.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    assert_eq!(free, Ok(true), "the agents table waited for the disk");
    assert!(matches!(
        sending.join().unwrap().unwrap(),
        Sent::Request { id: 1 }
    ));
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from worker to #1]\ndone"]
    );
}

/// A send refused after its durable copy was written (here: its target paused
/// meanwhile) removes that copy, so a restore cannot deliver it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_refused_after_its_durable_write_removes_the_copy() {
    let s = session(script(serde_json::json!([])));
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let (store, entered, release) = SlowStore::new();
    {
        let table = s.agents.shared.table.lock().unwrap();
        let slot = table
            .slots
            .iter()
            .find(|slot| slot.spec.name == "worker")
            .unwrap();
        slot.inbox.set_durable_inbox(Some(store.clone()));
    }
    let agents = s.agents.clone();
    let sending = std::thread::spawn(move || agents.send(ROOT, "worker", "question"));
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the send writes its durable copy");
    {
        let mut table = s.agents.shared.table.lock().unwrap();
        slot_mut(&mut table, "worker").unwrap().state = State::Paused("a test".into());
    }
    release.send(()).unwrap();
    let refused = sending.join().unwrap();
    assert!(refused.is_err(), "the send was refused");
    assert!(
        bruh_core::session::DurableInbox::list(&*store)
            .unwrap()
            .is_empty(),
        "the refused copy was removed"
    );
    assert!(s.agents.entry("worker").unwrap().waiting.is_empty());
}
