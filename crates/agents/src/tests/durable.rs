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
async fn a_reply_observed_before_requester_commit_is_recovered_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([
        { "agent": "worker", "text": "The first terminal payload." },
        { "agent": "worker", "text": "A later unrelated answer." },
    ]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let mut root =
        root_agent().with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let first = life(provider, root.inbox(), &journal);
    first
        .agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let answer = first.agents.ask(ROOT, "worker", "first").unwrap();
    let id = answer.request();
    idle(&first.agents).await;
    first.agents.send(ROOT, "worker", "later").unwrap();
    idle(&first.agents).await;
    root.resume(root.records().to_vec()).unwrap();
    assert_eq!(root.inbox().pending_users(), ["[reply from worker to #2]\nA later unrelated answer."]);
    let observed = tokio::time::timeout(Duration::from_secs(30), answer)
        .await.expect("worker did not deliver the awaited payload").unwrap();
    assert_eq!(observed, "The first terminal payload.");
    first.agents.suspend(Duration::from_secs(5)).await;
    drop(first);
    drop(root);

    let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
    let mut root = root_agent().with_session(writer);
    root.recover(loaded.records).unwrap();
    let second = life(script(serde_json::json!([])), root.inbox(), &journal);
    let (reopened, failed) = second.agents.restore().await;
    assert_eq!(reopened, ["worker"], "{failed:?}");
    assert_eq!(
        root.inbox().pending_users(),
        [
            format!("[reply from worker to #{id}]\nThe first terminal payload."),
            "[reply from worker to #2]\nA later unrelated answer.".to_owned(),
        ]
    );
}

#[tokio::test]
async fn a_stage_without_a_sender_fact_still_advances_its_request_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([{ "agent": "worker", "text": "Handled next." }]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider), model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let root = root_agent().with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let first = life(provider.clone(), root.inbox(), &journal);
    first.agents.create(ROOT, create_request("worker")).await.unwrap();
    let worker = first.agents.entry("worker").unwrap().journal.unwrap();
    let stem = worker.file_stem().unwrap().to_str().unwrap();
    // Stop can withdraw an unread request, then stage its reply before the
    // sender appends Replied. There is deliberately no #41 in its journal.
    let inbox = root.inbox();
    inbox.stage_durable_reply(inbox.snapshot().generation, &format!("agent-reply:{stem}:41"),
        "[reply from worker to #41]\nworker was stopped".into()).unwrap();
    first.agents.suspend(Duration::from_secs(5)).await;
    drop(first);
    drop(root);
    let (mut child, _) = bruh_session_store::open_unlisted(&worker).unwrap();
    use bruh_core::durable::{Fact, Outcome};
    child.append_records(&[
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Durable(Fact::RequestAccepted { from: ROOT.into(), id: "40".into() }),
        SessionRecord::Item(Item::user("[request #40 from root]\nunfinished")),
    ]).unwrap();
    drop(child);
    let broken = journal.with_extension("jsonl.inbox").join("broken.json");
    std::fs::write(&broken, b"not json").unwrap();
    let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
    let mut root = root_agent().with_session(writer);
    root.recover(loaded.records).unwrap();
    let second = life(provider, root.inbox(), &journal);
    for _ in 0..3 {
        let (reopened, failed) = second.agents.restore().await;
        assert!(reopened.is_empty(), "{reopened:?}");
        assert!(format!("{failed:?}").contains("durable inbox could not be read"));
        assert!(second.agents.send(ROOT, "worker", "too soon").is_err());
        let fold = fold_at(&worker);
        assert!(fold.working);
        assert_eq!(fold.attempts, 0, "deferral is not a continuation attempt");
    }
    // Also model a finished reply that needs delivery after repair, without
    // completing or changing the sender through a live driver.
    let (mut child, _) = bruh_session_store::open_unlisted(&worker).unwrap();
    child.append_records(&[
        SessionRecord::Item(Item::assistant("The old finished reply.")),
        SessionRecord::Usage(bruh_core::Usage::default().into()),
        SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
    ]).unwrap();
    drop(child);
    std::fs::remove_file(broken).unwrap();
    root.resume(root.records().to_vec()).unwrap();
    let (reopened, failed) = second.agents.restore().await;
    assert_eq!(reopened, ["worker"], "{failed:?}");
    assert!(root.inbox().pending_users().iter().any(|text| text == "[reply from worker to #40]\nThe old finished reply."));
    assert!(matches!(second.agents.send(ROOT, "worker", "new").unwrap(), Sent::Request { id: 42 }));
    idle(&second.agents).await;
}

#[tokio::test]
async fn an_answer_still_pending_at_requester_reload_can_stage_in_the_same_journal() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let (provider, mut entered) = super::awaits::Gated::new(
        serde_json::json!([{ "agent": "worker", "text": "Exact after reload." }]),
        &["worker"],
    );
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider), model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let mut root = root_agent().with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let first = life(provider.clone(), root.inbox(), &journal);
    first.agents.create(ROOT, create_request("worker")).await.unwrap();
    let answer = first.agents.ask(ROOT, "worker", "work").unwrap();
    super::awaits::entered(&mut entered, "worker").await;
    root.resume(root.records().to_vec()).unwrap();
    provider.open("worker");
    let text = tokio::time::timeout(Duration::from_secs(30), answer).await.unwrap().unwrap();
    assert_eq!(text, "Exact after reload.");
    assert!(root.inbox().is_empty());
}

struct DiscardFactory {
    base: Fixture,
    reject_input: bool,
    fail_append: bool,
}

#[derive(Clone, Copy)]
enum PutFault {
    None,
    FailReply,
    FreezeManifest,
    NoInbox,
}

const FIRST_PUT_MANIFEST: &str = "manifest-at-first-put.json";

struct DiscardWriter(Box<dyn SessionWriter>, bool, PutFault);
struct DiscardInbox(Arc<dyn bruh_core::session::DurableInbox>, PathBuf, PutFault);

impl bruh_core::session::DurableInbox for DiscardInbox {
    fn put(&self, input: &bruh_core::session::StoredInput) -> Result<()> {
        match self.2 {
            PutFault::FailReply if input.id.starts_with("agent-reply:") => {
                anyhow::bail!("injected recipient put failure");
            }
            PutFault::FreezeManifest => {
                // No later manifest save can repair a partial commit. This
                // freezes the real on-disk manifest at the first transfer attempt.
                let dir = agents_dir(&self.1);
                let frozen = dir.join(FIRST_PUT_MANIFEST);
                if !frozen.exists() {
                    std::fs::copy(dir.join(MANIFEST), frozen).unwrap();
                }
                std::fs::create_dir_all(dir.join(".agents.json.tmp")).unwrap();
                anyhow::bail!("injected crash before recipient put");
            }
            _ => {}
        }
        self.0.put(input)
    }
    fn list(&self) -> Result<Vec<bruh_core::session::StoredInput>> { self.0.list() }
    fn remove(&self, ids: &[String]) -> Result<()> {
        let facts = fold_at(&self.1);
        if ids.iter().any(|id| facts.discarded_inputs.contains(id)) {
            anyhow::bail!("injected unlink failure after the exact fence");
        }
        self.0.remove(ids)
    }
}

impl SessionWriter for DiscardWriter {
    fn path(&self) -> &Path { self.0.path() }
    fn sync(&mut self) -> Result<()> { self.0.sync() }
    fn set_working(&mut self, working: bool) -> Result<()> { self.0.set_working(working) }
    fn prepare_working(&mut self) -> Result<()> { self.0.prepare_working() }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if self.1 && records.iter().any(|record| matches!(record,
            SessionRecord::Durable(bruh_core::durable::Fact::RequestDiscarded { .. })
        )) { anyhow::bail!("injected discard append failure"); }
        self.0.append_records(records)
    }
    fn durable_inbox(&self) -> Option<Arc<dyn bruh_core::session::DurableInbox>> {
        if matches!(self.2, PutFault::NoInbox) {
            return None;
        }
        Some(Arc::new(DiscardInbox(self.0.durable_inbox()?, self.0.path().into(), self.2)))
    }
}

#[async_trait]
impl Factory for DiscardFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        struct Reject;
        impl bruh_core::plugin::SessionPlugin for Reject {
            fn on_record(&mut self, record: &SessionRecord, _: &mut bruh_core::plugin::SessionCx<'_>) -> Result<()> {
                if matches!(record, SessionRecord::Item(Item::Message { text, .. }) if text.ends_with("\nrefuse this")) {
                    return Err(bruh_core::diagnostics::attach(anyhow::anyhow!("private cause"), "request refused", "private report"));
                }
                Ok(())
            }
        }
        let agent = self.base.build(build).await?;
        if self.reject_input { agent.with_plugin("reject-request", |host| host.on_record(|| Reject)) } else { Ok(agent) }
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        Ok(Box::new(DiscardWriter(self.base.create_journal(path, meta)?, self.fail_append, PutFault::None)))
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.base.open_journal(path)
    }
}

#[tokio::test]
async fn live_preflight_rejection_is_model_safe_and_distinct_from_the_other_final() {
    let root = root_agent();
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let agents = Agents::new(Arc::new(DiscardFactory {
        base: Fixture { provider: script(serde_json::json!([{ "agent": "worker", "text": "Accepted answer." }])) },
        reject_input: true, fail_append: false,
    }), Registry::new(), Vec::new(), Limits::default());
    agents.attach_root(root.inbox(), Some(&journal));
    agents.create(ROOT, create_request("worker")).await.unwrap();
    agents.send(ROOT, "worker", "refuse this").unwrap();
    agents.send(ROOT, "worker", "accept this").unwrap();
    idle(&agents).await;
    assert_eq!(root.inbox().pending_users(), [
        "[reply from worker to #1]\nrequest #1 was not delivered: request refused",
        "[reply from worker to #2]\nAccepted answer.",
    ]);
}

#[tokio::test]
async fn unread_stop_fences_before_unlink_or_parks_if_append_fails() {
    for fail_append in [false, true] {
        let root = root_agent();
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("root.jsonl");
        let agents = Agents::new(Arc::new(DiscardFactory {
            base: Fixture { provider: script(serde_json::json!([])) },
            reject_input: false, fail_append,
        }), Registry::new(), Vec::new(), Limits::default());
        agents.attach_root(root.inbox(), Some(&journal));
        agents.create(ROOT, create_request("worker")).await.unwrap();
        agents.send(ROOT, "worker", "unread").unwrap();
        let receipt = agents.delivery("worker").unwrap().inputs[0].id;
        agents.stop(Some(ROOT), "worker").unwrap();
        idle(&agents).await;
        let worker = agents.entry("worker").unwrap().journal.unwrap();
        assert_eq!(std::fs::read_dir(worker.with_extension("jsonl.inbox")).unwrap().count(), 1);
        assert_eq!(fold_at(&worker).discarded_inputs.len(), usize::from(!fail_append));
        if fail_append {
            assert!(bruh_session_store::load(&worker).unwrap().records.iter().all(|record| !matches!(record, SessionRecord::Durable(bruh_core::durable::Fact::Replied { .. }))));
            let entry = agents.entry("worker").unwrap();
            assert!(entry.waiting.is_empty());
            let delivery = agents.delivery("worker").unwrap();
            let input = delivery.inputs.iter().find(|input| input.id == receipt).unwrap();
            assert_eq!(input.state, bruh_core::delivery::State::Discarded);
            assert_eq!(input.reason.as_deref(), Some("request parked until reopen: discard did not commit"));
        }
        assert_eq!(root.inbox().pending_users().len(), usize::from(!fail_append));
        agents.suspend(Duration::from_secs(5)).await;
        let second = life(script(serde_json::json!([{ "agent": "worker", "text": "Runnable only without a fence." }])), root.inbox(), &journal);
        let (reopened, failed) = second.agents.restore().await;
        assert_eq!(reopened, ["worker"], "{failed:?}");
        idle(&second.agents).await;
        let expected = if fail_append { "Runnable only without a fence." } else { "worker was stopped" };
        assert_eq!(root.inbox().pending_users(), [format!("[reply from worker to #1]\n{expected}")]);
    }
}

#[tokio::test]
async fn suspending_before_discard_settlement_does_not_publish_a_second_reply() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([]));
    let meta = Meta { provider: bruh_core::Provider::id(&*provider), model: "mock-1".into(), cwd: dir.path().display().to_string() };
    let root = root_agent().with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let agents = Agents::new(Arc::new(DiscardFactory {
        base: Fixture { provider: provider.clone() }, reject_input: true, fail_append: false,
    }), Registry::new(), Vec::new(), Limits::default());
    agents.attach_root(root.inbox(), Some(&journal));
    agents.create(ROOT, create_request("worker")).await.unwrap();
    let worker = agents.entry("worker").unwrap().journal.unwrap();
    let entered = Arc::new(Notify::new());
    *agents.shared.settlement_gate.lock().unwrap() = Some(SettlementGate {
        name: "worker".into(), entered: entered.clone(), release: Arc::new(Notify::new()),
    });
    let answer = agents.ask(ROOT, "worker", "refuse this").unwrap();
    tokio::time::timeout(Duration::from_secs(30), entered.notified()).await.unwrap();
    assert!(fold_at(&worker).discarded_replies.contains_key("1"));
    agents.suspend(Duration::from_millis(100)).await;
    drop(answer);
    assert!(root.inbox().is_empty(), "the retiring executor must not publish a substitute reply");
    let restored = life(provider, root.inbox(), &journal);
    assert_eq!(restored.agents.restore().await.0, ["worker"]);
    assert_eq!(root.inbox().pending_users(), ["[reply from worker to #1]\nrequest #1 was not delivered: request refused"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletion_before_suspend_close_retains_the_untaken_reply() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let root = root_agent();
    let setup = life(script(serde_json::json!([])), root.inbox(), &journal);
    let agents = setup.agents;
    agents.create(ROOT, create_request("worker")).await.unwrap();
    let entered = Arc::new(Notify::new());
    *agents.shared.settlement_gate.lock().unwrap() = Some(SettlementGate {
        name: "worker".into(),
        entered: entered.clone(),
        release: Arc::new(Notify::new()),
    });
    let answer = agents.ask(ROOT, "worker", "work").unwrap();
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *agents.shared.before_suspend_close_gate.lock().unwrap() = Some(SettlementGate {
        name: ROOT.into(),
        entered: entered.clone(),
        release: release.clone(),
    });
    let ending = tokio::spawn({
        let agents = agents.clone();
        async move { agents.suspend(Duration::from_millis(100)).await }
    });
    tokio::time::timeout(Duration::from_secs(10), entered.notified()).await.unwrap();
    assert_eq!(agents.delete(Some(ROOT), "worker").unwrap(), ["worker"]);
    release.notify_one();
    ending.await.unwrap();
    drop(answer);
    assert_eq!(root.inbox().pending_users(), ["[reply from worker to #1]\nworker was deleted"]);
}

#[tokio::test]
async fn recipient_put_failure_leaves_the_exact_rejection_owed_for_the_next_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([]));
    let meta = Meta { provider: bruh_core::Provider::id(&*provider), model: "mock-1".into(), cwd: dir.path().display().to_string() };
    let root = root_agent().with_session(Box::new(DiscardWriter(bruh_session_store::create_unlisted(&journal, &meta).unwrap(), false, PutFault::FailReply)));
    let first = Agents::new(Arc::new(DiscardFactory {
        base: Fixture { provider: provider.clone() }, reject_input: true, fail_append: false,
    }), Registry::new(), Vec::new(), Limits::default());
    first.attach_root(root.inbox(), Some(&journal));
    first.create(ROOT, create_request("worker")).await.unwrap();
    let worker = first.entry("worker").unwrap().journal.unwrap();
    let mut answer = Box::pin(first.ask(ROOT, "worker", "refuse this").unwrap());
    idle(&first).await;
    assert!(std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(answer.as_mut(), cx).is_pending())
    }).await, "a failed durable transfer must not substitute a different answer");
    assert!(root.inbox().is_empty());
    first.suspend(Duration::from_secs(5)).await;
    drop(answer);
    assert!(root.inbox().is_empty(), "retirement must not publish a second numbered reply");
    let second = life(provider.clone(), root.inbox(), &journal);
    assert_eq!(second.agents.restore().await.0, ["worker"]);
    assert!(root.inbox().is_empty());
    assert_eq!(fold_at(&worker).discarded_replies["1"], "request #1 was not delivered: request refused");
    second.agents.suspend(Duration::from_secs(5)).await;
    drop(second);
    drop(first);
    drop(root);
    let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
    let mut root = root_agent().with_session(writer);
    root.recover(loaded.records).unwrap();
    let third = life(provider, root.inbox(), &journal);
    assert_eq!(third.agents.restore().await.0, ["worker"]);
    assert_eq!(root.inbox().pending_users(), ["[reply from worker to #1]\nrequest #1 was not delivered: request refused"]);
    assert!(fold_at(&worker).owed.is_empty());
}

#[tokio::test]
async fn legacy_numeric_replied_does_not_suppress_a_distinct_queued_request() {
    reopen_unread_request(false).await;
}

#[tokio::test]
async fn restore_delivers_the_saved_rejection_without_running_the_leftover_input() {
    reopen_unread_request(true).await;
}

async fn reopen_unread_request(discarded: bool) {
    use bruh_core::session::{StoredInput, StoredInputKind, StoredRequest};
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let root = root_agent();
    let first = life(script(serde_json::json!([])), root.inbox(), &journal);
    first.agents.create(ROOT, create_request("worker")).await.unwrap();
    let worker = first.agents.entry("worker").unwrap().journal.unwrap();
    first.agents.suspend(Duration::from_secs(5)).await;
    let (mut writer, _) = bruh_session_store::open_unlisted(&worker).unwrap();
    use bruh_core::durable::Fact;
    let disposition = if discarded {
        Fact::RequestDiscarded { input: "unrelated-legacy-uuid".into(), from: ROOT.into(), id: "41".into(), reason: "The request was not delivered.".into() }
    } else {
        Fact::Replied { id: "41".into() }
    };
    writer.append_records(&[SessionRecord::Durable(disposition)]).unwrap();
    writer.durable_inbox().unwrap().put(&StoredInput {
        id: "unrelated-legacy-uuid".into(), seq: 1,
        input: StoredInputKind::Message {
            text: "[request #41 from root]\nA distinct queued request".into(),
            origin: Some(MessageOrigin::Agent), answer_optional: false,
            request: Some(StoredRequest { id: "41".into(), from: ROOT.into() }),
        },
    }).unwrap();
    drop(writer);
    let second = life(script(serde_json::json!([{ "agent": "worker", "text": "The distinct request ran." }])), root.inbox(), &journal);
    let (reopened, failed) = second.agents.restore().await;
    assert_eq!(reopened, ["worker"], "{failed:?}");
    idle(&second.agents).await;
    if discarded {
        assert_eq!(root.inbox().pending_users(), ["[reply from worker to #41]\nThe request was not delivered."]);
        assert_eq!(second.agents.entry("worker").unwrap().turns, 0);
        assert!(fold_at(&worker).owed.is_empty());
    } else {
        assert_eq!(root.inbox().pending_users(), ["[reply from worker to #41]\nThe distinct request ran."]);
    }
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

/// The temp path is unwritable, so a crash here can only see the old manifest.
/// Deletion must leave the request live, with no contradictory reply in either
/// the waiter's cell or the requester's durable inbox.
#[tokio::test]
async fn failed_tombstone_does_not_publish_an_awaited_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([{ "agent": "worker", "text": "The unread request ran." }]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let root = root_agent().with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let first = life(provider.clone(), root.inbox(), &journal);
    first.agents.create(ROOT, create_request("worker")).await.unwrap();
    let answer = hold_unread_request(&first.agents, ROOT, "worker").await;
    let id = answer.request();
    let worker = first.agents.entry("worker").unwrap().journal.unwrap();
    let tmp = agents_dir(&journal).join(".agents.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    let deletion = first.agents.delete(None, "worker");
    let still_waiting = first.agents.entry("worker").is_some_and(|entry| entry.waiting == [ROOT]);
    drop(answer);
    // Dropping the owner deliberately cannot save over the injected error.
    drop(first);
    drop(root);
    std::fs::remove_dir(&tmp).unwrap();
    until("the old worker closes its journal", || {
        bruh_session_store::open_unlisted(&worker).is_ok()
    })
    .await;

    let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
    let mut root = root_agent().with_session(writer);
    root.recover(loaded.records).unwrap();
    let second = life(provider, root.inbox(), &journal);
    assert_eq!(second.agents.restore().await.0, ["worker"]);
    idle(&second.agents).await;
    assert_eq!(
        root.inbox().pending_users(),
        [format!("[reply from worker to #{id}]\nThe unread request ran.")],
        "the old manifest allowed the request to run; deletion must not have published a reply"
    );
    assert!(deletion.is_err(), "delete succeeded despite the failed tombstone write");
    assert!(still_waiting, "a failed delete must leave the live worker and request intact");
}

#[tokio::test]
async fn committed_tombstone_recovers_a_reply_whose_recipient_put_failed() {
    reopen_after_awaited_deletion(true).await;
}

#[tokio::test]
async fn observed_awaited_deletion_replays_until_accepted() {
    reopen_after_awaited_deletion(false).await;
}

async fn reopen_after_awaited_deletion(fail_put: bool) {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([{ "text": "Deletion noted." }]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let writer = bruh_session_store::create_unlisted(&journal, &meta).unwrap();
    let fault = if fail_put { PutFault::FreezeManifest } else { PutFault::None };
    let root = root_agent().with_session(Box::new(DiscardWriter(writer, false, fault)));
    let first = life(provider.clone(), root.inbox(), &journal);
    first.agents.create(ROOT, create_request("worker")).await.unwrap();
    let answer = hold_unread_request(&first.agents, ROOT, "worker").await;
    let settle = answer.settle();
    let id = answer.request();
    let worker = first.agents.entry("worker").unwrap().journal.unwrap();
    let mut names = vec!["worker"];
    let mut bodies = vec![format!("[reply from worker to #{id}]\nworker was deleted")];
    if fail_put {
        // The first put must already see the whole subtree retired with all
        // replies saved, including requests nobody is waiting on.
        first.agents.create("worker", create_request("leaf")).await.unwrap();
        let released = hold_unread_request(&first.agents, ROOT, "leaf").await;
        let released_id = released.request();
        drop(released);
        let Sent::Request { id } = first.agents.send(ROOT, "leaf", "ordinary").unwrap() else {
            panic!("a message down the tree is a request");
        };
        bodies.push(format!("[reply from leaf to #{released_id}, #{id}]\nleaf was deleted"));
        names.push("leaf");
    }
    assert_eq!(first.agents.delete(None, "worker").unwrap(), names);
    let outcome = tokio::time::timeout(Duration::from_secs(30), answer)
        .await.unwrap().unwrap_err().0;
    if fail_put {
        assert!(outcome.contains("for recovery on reopen"), "{outcome}");
    } else {
        assert_eq!(outcome, "worker was deleted");
        let stem = worker.file_stem().unwrap().to_str().unwrap();
        assert_eq!(bruh_core::execution::Settle::durable_reply_key(&settle),
            Some(format!("agent-reply:{stem}:{id}")));
    }
    assert!(root.inbox().is_empty(), "the live waiter has no duplicate inbox reply");
    assert!(!fold_at(&worker).working, "the worker never read the request");

    bodies.sort();
    let agents_dir = agents_dir(&journal);
    let tmp = agents_dir.join(".agents.json.tmp");
    if fail_put {
        assert!(tmp.is_dir(), "the first recipient put froze the manifest");
        let saved: Vec<ManifestEntry> = serde_json::from_slice(
            &std::fs::read(agents_dir.join(FIRST_PUT_MANIFEST)).unwrap(),
        ).unwrap();
        assert_eq!(saved.iter().filter(|entry| entry.spec.deleted).count(), names.len());
        let mut saved_bodies: Vec<_> = saved.iter().flat_map(|entry| {
            entry.deletion_replies.iter().map(|reply| reply.body.clone())
        }).collect();
        saved_bodies.sort();
        assert_eq!(saved_bodies, bodies, "the first rename already owns every reply");
    } else {
        // Preserve the saved intent across restarts even after accepting its key.
        std::fs::create_dir(&tmp).unwrap();
    }
    drop(first);
    drop(root);
    for accepted in [false, true] {
        let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
        let mut root = Agent::new(provider.clone(), Registry::new(), ToolCtx { cwd: dir.path().into() })
            .with_session(writer);
        root.recover(loaded.records).unwrap();
        if !accepted && fail_put {
            assert!(root.inbox().is_empty(), "the failed put created no recipient copy");
        }
        let start = life(provider.clone(), root.inbox(), &journal);
        for _ in 0..2 {
            assert_eq!(start.agents.restore().await, (Vec::new(), Vec::new()));
            assert_eq!(start.agents.deleted().len(), names.len());
            if accepted {
                assert!(root.inbox().is_empty(), "the journal already accepted the stable keys");
            } else {
                let mut pending = root.inbox().pending_users();
                pending.sort();
                assert_eq!(pending, bodies);
            }
        }
        if !accepted {
            let (tx, _rx) = bruh_core::event::channel();
            assert!(root.run_pending(&tx).await.unwrap());
        }
    }
}

#[tokio::test]
async fn a_requester_with_a_journal_but_no_durable_inbox_gets_the_live_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    let writer = bruh_session_store::create_unlisted(&journal, &meta).unwrap();
    let root = root_agent().with_session(Box::new(DiscardWriter(writer, false, PutFault::NoInbox)));
    let first = life(provider, root.inbox(), &journal);
    first.agents.create(ROOT, create_request("worker")).await.unwrap();
    let answer = hold_unread_request(&first.agents, ROOT, "worker").await;
    assert_eq!(first.agents.delete(None, "worker").unwrap(), ["worker"]);
    let outcome = tokio::time::timeout(Duration::from_secs(30), answer)
        .await.unwrap().unwrap_err().0;
    assert_eq!(outcome, "worker was deleted");
    assert!(root.inbox().is_empty());
}

#[tokio::test]
async fn a_deletion_reply_waits_for_its_original_requester_to_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = script(serde_json::json!([]));
    let root = root_agent();
    let first = life(provider.clone(), root.inbox(), &journal);
    first.agents.create(ROOT, create_request("lead")).await.unwrap();
    first.agents.create("lead", create_request("worker")).await.unwrap();
    let answer = hold_unread_request(&first.agents, "lead", "worker").await;
    let id = answer.request();
    let lead = first.agents.entry("lead").unwrap().journal.unwrap();
    let inbox_dir = lead.with_extension("jsonl.inbox");
    if inbox_dir.is_dir() {
        std::fs::remove_dir(&inbox_dir).unwrap();
    }
    std::fs::write(&inbox_dir, b"block the requester inbox directory").unwrap();
    first.agents.delete(None, "worker").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), answer)
        .await.unwrap().unwrap_err().0;
    assert!(outcome.contains("for recovery on reopen"), "{outcome}");
    std::fs::remove_file(inbox_dir).unwrap();
    first.agents.suspend(bruh_core::process::GRACE).await;
    drop(first);

    // Keep the original requester unavailable just for the initial restore,
    // then save the manifest while that reply still has nowhere to go.
    let lease = bruh_session_store::open_unlisted(&lead).unwrap();
    let second = life(provider, root.inbox(), &journal);
    let (restored, failed) = second.agents.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].starts_with("lead:"), "{failed:?}");
    second.agents.save();
    drop(lease);

    let entered = Arc::new(Notify::new());
    *second.agents.shared.before_running_gate.lock().unwrap() = Some(SettlementGate {
        name: "lead".into(),
        entered: entered.clone(),
        release: Arc::new(Notify::new()),
    });
    second.agents.revive("lead").await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), entered.notified()).await.unwrap();
    let table = second.agents.shared.table.lock().unwrap();
    let inbox = inbox_of(&table, "lead").unwrap();
    assert_eq!(inbox.pending_users(), [format!("[reply from worker to #{id}]\nworker was deleted")]);
    assert!(root.inbox().is_empty(), "the root is not the requester");
}

async fn hold_unread_request(agents: &Agents, requester: &str, name: &str) -> Answer {
    let entered = Arc::new(Notify::new());
    *agents.shared.before_running_gate.lock().unwrap() = Some(SettlementGate {
        name: name.into(),
        entered: entered.clone(),
        release: Arc::new(Notify::new()),
    });
    let answer = agents.ask(requester, name, "question").unwrap();
    tokio::time::timeout(Duration::from_secs(30), entered.notified()).await.unwrap();
    answer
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
