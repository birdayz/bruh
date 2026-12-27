//! Durable execution (RFC 0035): what a turn writes ahead, what a host
//! shutdown leaves, and how a cut-off turn continues.

use std::time::Duration;

use super::*;
use crate::durable::{Durable, Fact, LOST, MAX_ATTEMPTS, Outcome};
use crate::session::{DurableInbox, StoredInput, StoredInputKind};
use crate::tool::Effect;

/// A tool that counts its runs and declares an effect class.
struct Counted {
    name: &'static str,
    effect: Effect,
    runs: Arc<AtomicUsize>,
    /// Never finishes, to be cut off.
    hang: bool,
}

impl Counted {
    fn register(
        tools: &Registry,
        name: &'static str,
        effect: Effect,
        hang: bool,
    ) -> Arc<AtomicUsize> {
        let runs = Arc::new(AtomicUsize::new(0));
        let tool = Arc::new(Counted {
            name,
            effect,
            runs: runs.clone(),
            hang,
        });
        tools
            .register(
                tool,
                ToolDef {
                    name: name.into(),
                    description: name.into(),
                    parameters: serde_json::json!({ "type": "object", "properties": {} }),
                    asyncness: Async::Never,
                    concurrency: Concurrency::Exclusive,
                },
            )
            .unwrap();
        runs
    }
}

#[async_trait]
impl Tool for Counted {
    fn effect(&self) -> Effect {
        self.effect
    }

    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            std::future::pending::<()>().await;
        }
        ToolOut::ok(format!("{} ran", self.name))
    }
}

fn facts(records: &[SessionRecord]) -> Vec<Fact> {
    records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Durable(fact) => Some(fact.clone()),
            _ => None,
        })
        .collect()
}

fn journal(session: &RecordingSession) -> Vec<SessionRecord> {
    session.0.lock().unwrap().records.clone()
}

#[tokio::test]
async fn a_turn_writes_its_start_its_calls_ahead_of_them_and_its_end() {
    let provider = Script::new(vec![
        vec![call("c1", "ping", "{}")],
        vec![Item::assistant("done")],
    ]);
    let session = RecordingSession::default();
    let mut agent = agent(provider).with_session(Box::new(session.clone()));
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();

    let records = journal(&session);
    assert_eq!(
        facts(&records),
        [
            Fact::TurnStarted,
            Fact::CallsStarted {
                ids: vec!["c1".into()]
            },
            Fact::TurnEnded(Outcome::Done),
        ]
    );
    let started = records
        .iter()
        .position(|r| matches!(r, SessionRecord::Durable(Fact::CallsStarted { .. })))
        .unwrap();
    let result = records
        .iter()
        .position(|r| matches!(r, SessionRecord::Item(Item::ToolResult { .. })))
        .unwrap();
    assert!(started < result, "the call is journaled before its result");
    assert!(matches!(
        records[0],
        SessionRecord::Durable(Fact::TurnStarted)
    ));
    assert!(!Durable::fold(&records).working);
    assert!(!agent.is_working());
}

/// Drive `agent` until its hanging tool runs, then end the loop with `end`.
async fn cut_off(
    agent: &mut Agent,
    runs: Arc<AtomicUsize>,
    end: impl FnOnce(crate::driver::Root, u64),
) {
    let inbox = agent.inbox();
    let (mut root, driver) = crate::driver::start(agent);
    let frontend = async move {
        inbox.push_user("go");
        let crate::driver::News::Started(n) = root.news.recv().await.unwrap() else {
            panic!("a turn starts with Started")
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        end(root, n);
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(frontend, driver)
    })
    .await
    .expect("the loop ended");
}

#[tokio::test]
async fn a_stopped_turn_ends_stopped() {
    let provider = Script::new(vec![vec![call("c1", "hang", "{}")]]);
    let session = RecordingSession::default();
    let tools = crate::mock::tools();
    let runs = Counted::register(&tools, "hang", Effect::Effectful, true);
    let mut agent = Agent::new(
        provider,
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(session.clone()));
    cut_off(&mut agent, runs, |root, n| {
        root.stop(n);
        drop(root);
    })
    .await;
    let records = journal(&session);
    assert_eq!(
        facts(&records).last(),
        Some(&Fact::TurnEnded(Outcome::Stopped))
    );
    assert!(!Durable::fold(&records).working);
}

#[tokio::test]
async fn a_suspended_turn_stays_running_and_records_only_suspended() {
    let provider = Script::new(vec![vec![call("c1", "hang", "{}")]]);
    let session = RecordingSession::default();
    let tools = crate::mock::tools();
    let runs = Counted::register(&tools, "hang", Effect::Effectful, true);
    let mut agent = Agent::new(
        provider,
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(session.clone()));
    cut_off(&mut agent, runs, |root, _| root.suspend()).await;
    let records = journal(&session);
    let fold = Durable::fold(&records);
    assert!(fold.working, "{:?}", facts(&records));
    assert!(fold.started.contains("c1"));
    assert!(
        !records
            .iter()
            .any(|r| matches!(r, SessionRecord::Item(Item::ToolResult { .. }))),
        "nothing repaired the cut-off call"
    );
    assert!(agent.is_suspended());
    assert_eq!(
        facts(&records).last(),
        Some(&Fact::Suspended),
        "a hand-off, not a crash"
    );
}

/// `Attached` rides at the end of the batch it joins, so the input a turn
/// starts with stays right after `TurnStarted`, where delivery points.
#[tokio::test]
async fn the_attachment_fact_leaves_the_inputs_record_in_place() {
    let tools = crate::mock::tools();
    tools
        .register(
            Arc::new(crate::mock::Attached),
            ToolDef {
                name: "routed".into(),
                description: "routed".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        )
        .unwrap();
    let session = RecordingSession::default();
    let mut agent = Agent::new(
        Script::new(vec![vec![Item::assistant("done")]]),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(session.clone()));
    let inbox = agent.inbox();
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    let records = journal(&session);
    assert!(records.iter().any(|r| matches!(r,
        SessionRecord::Durable(Fact::Attached { computer }) if computer == "remote")));
    let at = inbox.delivery().inputs[0].record.expect("accepted") as usize;
    assert!(
        matches!(&records[at], SessionRecord::Item(Item::Message { role: Role::User, text, .. }) if text == "go"),
        "{:?}",
        records[at]
    );
}

#[tokio::test]
async fn recovery_reruns_what_is_safe_and_reports_what_may_have_run() {
    let mut records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("look1", "look", "{}")),
        SessionRecord::Item(call("act1", "act", "{}")),
        SessionRecord::Item(call("act2", "act", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["look1".into(), "act1".into()],
        }),
    ];
    let provider = Script::new(vec![vec![Item::assistant("finished")]]);
    let tools = crate::mock::tools();
    let looks = Counted::register(&tools, "look", Effect::ReadOnly, false);
    let acts = Counted::register(&tools, "act", Effect::Effectful, false);
    let session = RecordingSession::default();
    let mut agent = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(session.clone()));

    let recovery = agent.recover(records.clone()).unwrap();
    assert!(recovery.resumed());
    assert_eq!(recovery.attempt, 1);
    let ids = |calls: &[crate::state::PendingCall]| {
        calls.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(ids(&recovery.rerun), ["look1", "act2"]);
    assert_eq!(ids(&recovery.lost), ["act1"]);
    assert!(agent.is_working());

    let (tx, _rx) = crate::event::channel();
    assert!(agent.run_pending(&tx).await.unwrap());
    assert_eq!(
        looks.load(Ordering::SeqCst),
        1,
        "a started read-only call runs again"
    );
    assert_eq!(
        acts.load(Ordering::SeqCst),
        1,
        "only the call that never started runs"
    );

    let sent = provider.request(0);
    assert!(sent.iter().any(|item| matches!(item,
        Item::ToolResult { id, output, .. } if id == "act1" && output == LOST)));
    assert!(sent.iter().any(|item| matches!(item,
        Item::Message { role: Role::User, text, origin: Some(crate::item::MessageOrigin::Runtime), .. }
            if text.starts_with("[bruh restarted]") && text.contains("act (act1)"))));

    records.extend(journal(&session));
    let written = facts(&journal(&session));
    assert_eq!(written.first(), Some(&Fact::Resumed { attempt: 1 }));
    assert_eq!(written.last(), Some(&Fact::TurnEnded(Outcome::Done)));
    assert!(!Durable::fold(&records).working);
}

#[test]
fn a_turn_that_keeps_failing_to_resume_is_failed_instead() {
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Durable(Fact::Resumed {
            attempt: MAX_ATTEMPTS,
        }),
    ];
    let session = RecordingSession::default();
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(session.clone()));
    let recovery = agent.recover(records).unwrap();
    assert!(!recovery.resumed());
    assert!(recovery.gave_up.is_some());
    assert!(matches!(
        facts(&journal(&session)).last(),
        Some(Fact::TurnEnded(Outcome::Failed { .. }))
    ));
    assert!(agent.inbox().is_empty());
    assert_eq!(agent.phase(), Phase::Idle);
}

#[test]
fn a_turn_cut_off_after_its_answer_just_ends() {
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(Item::assistant("answered")),
    ];
    let session = RecordingSession::default();
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(session.clone()));
    let recovery = agent.recover(records).unwrap();
    assert!(!recovery.resumed());
    assert_eq!(facts(&journal(&session)), [Fact::TurnEnded(Outcome::Done)]);
    assert!(agent.inbox().is_empty());
}

#[test]
fn an_ordinary_resume_ends_a_cut_off_turn_as_stopped() {
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("act1", "ping", "{}")),
    ];
    let session = RecordingSession::default();
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(session.clone()));
    let repairs = agent.resume(records).unwrap();
    assert_eq!(repairs.len(), 1);
    assert_eq!(
        facts(&journal(&session)).last(),
        Some(&Fact::TurnEnded(Outcome::Stopped))
    );
    assert!(!agent.is_working());
}

#[derive(Default)]
struct MemoryInbox(Mutex<Vec<StoredInput>>);

impl DurableInbox for MemoryInbox {
    fn put(&self, input: &StoredInput) -> Result<()> {
        let mut entries = self.0.lock().unwrap();
        if !entries.iter().any(|e| e.id == input.id) {
            entries.push(input.clone());
        }
        Ok(())
    }
    fn remove(&self, ids: &[String]) -> Result<()> {
        self.0.lock().unwrap().retain(|e| !ids.contains(&e.id));
        Ok(())
    }
    fn list(&self) -> Result<Vec<StoredInput>> {
        let mut entries = self.0.lock().unwrap().clone();
        entries.sort_by(|a, b| (a.seq, &a.id).cmp(&(b.seq, &b.id)));
        Ok(entries)
    }
}

struct WithInbox(RecordingSession, Arc<dyn DurableInbox>);

impl SessionWriter for WithInbox {
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        Some(self.1.clone())
    }
}

#[tokio::test]
async fn queued_input_is_kept_until_accepted() {
    let store = Arc::new(MemoryInbox::default());
    let session = RecordingSession::default();
    let mut agent = agent(Script::new(vec![vec![Item::assistant("hi")]]))
        .with_session(Box::new(WithInbox(session.clone(), store.clone())));
    agent.inbox().push_user("hello");
    let kept = store.list().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        kept[0].input,
        StoredInputKind::User {
            text: "hello".into()
        }
    );
    let (tx, _rx) = crate::event::channel();
    agent.run_pending(&tx).await.unwrap();
    assert!(
        store.list().unwrap().is_empty(),
        "accepted input is forgotten"
    );
    assert!(facts(&journal(&session)).contains(&Fact::InputAccepted {
        ids: vec![kept[0].id.clone()]
    }));
}

/// Replaying the same journal must not forget a durable tail merely because
/// a failed commit left it in the old queue projection.
#[tokio::test]
async fn replay_keeps_the_durable_tail_after_a_failed_input_commit() {
    struct FreshHandle(Arc<dyn DurableInbox>);
    impl DurableInbox for FreshHandle {
        fn put(&self, input: &crate::session::StoredInput) -> Result<()> {
            self.0.put(input)
        }
        fn remove(&self, ids: &[String]) -> Result<()> {
            self.0.remove(ids)
        }
        fn list(&self) -> Result<Vec<crate::session::StoredInput>> {
            self.0.list()
        }
    }

    struct RefuseTwice(WithInbox, usize);
    impl SessionWriter for RefuseTwice {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if self.1 != 0
                && records.iter().any(|record| {
                    matches!(
                        record,
                        SessionRecord::Item(Item::Message {
                            role: Role::User,
                            ..
                        })
                    )
                })
            {
                self.1 -= 1;
                anyhow::bail!("nothing appended");
            }
            self.0.append_records(records)
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
        fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
            self.0
                .durable_inbox()
                .map(|store| Arc::new(FreshHandle(store)) as Arc<dyn DurableInbox>)
        }
    }

    let store = Arc::new(MemoryInbox::default());
    let mut agent = agent(Script::new(vec![vec![Item::assistant("done")]])).with_session(Box::new(
        RefuseTwice(WithInbox(RecordingSession::default(), store.clone()), 2),
    ));
    let inbox = agent.inbox();
    inbox.push_user("failed input");
    inbox.push_action(crate::action::Action::Effort(None));
    inbox.push_user("durable human tail");
    for text in ["first agent tail", "second agent tail"] {
        let mut reply = crate::plugin::PluginInput::new(text, Vec::new());
        reply.origin = Some(crate::item::MessageOrigin::Agent);
        inbox.push_plugin(reply);
    }
    let tail_ids = || {
        inbox
            .delivery()
            .inputs
            .into_iter()
            .filter(|input| {
                input.state == crate::delivery::State::Queued && input.preview.ends_with("tail")
            })
            .map(|input| input.id)
            .collect::<Vec<_>>()
    };
    let expected_ids = tail_ids();
    assert_eq!(expected_ids.len(), 3);
    let (tx, _rx) = crate::event::channel();
    for _ in 0..2 {
        assert!(agent.run_pending(&tx).await.is_err());
        // A failed acceptance restores even entries which passed the
        // command to their original position in the live queue.
        assert_eq!(
            inbox.pending_users(),
            [
                "durable human tail",
                "first agent tail",
                "second agent tail"
            ]
        );
        assert_eq!(store.list().unwrap().len(), 4);
        agent.resume(agent.records().to_vec()).unwrap();
        assert_eq!(tail_ids(), expected_ids);
        assert_eq!(
            inbox.pending_users(),
            [
                "failed input",
                "durable human tail",
                "first agent tail",
                "second agent tail"
            ]
        );
    }
    agent.run_pending(&tx).await.unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_append_does_not_consume_task_facts_or_release_result_gates() {
    struct RejectResult(RecordingSession, Arc<AtomicUsize>);
    impl SessionWriter for RejectResult {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if records
                .iter()
                .any(|record| matches!(record, SessionRecord::Item(Item::ToolResult { .. })))
            {
                self.1.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("injected journal append failure");
            }
            self.0.append_records(records)
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
    }

    let journal = RecordingSession::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let mut agent = agent(Script::new(vec![]))
        .with_session(Box::new(RejectResult(journal.clone(), attempts.clone())));
    let (tx, _rx) = crate::event::channel();
    let mut waiting = agent.state.clone();
    waiting.begin_turn("run the build").unwrap();
    waiting
        .provider_returned(vec![call("c1", "script", "{}")])
        .unwrap();
    let prefix = waiting
        .items()
        .iter()
        .cloned()
        .map(SessionRecord::Item)
        .collect::<Vec<_>>();
    agent.commit_state(waiting, &prefix, &tx).unwrap();

    let gate = agent.tasks.begin_result("c1");
    let origin = crate::process::Journal::new(agent.session_path()).with_call("c1");
    let owner = origin.clone().with_result_gate(Some(gate.clone()));
    let first = agent.tasks.spawn_in(
        owner.clone(),
        "build",
        "{}",
        std::future::pending(),
        tokio::time::Instant::now(),
    );
    let receipt = agent.tasks.promote(first);
    assert!(!receipt.is_error);
    assert!(owner.enter(async { agent.tasks.cancel(first) }).await);
    let first_id = agent.tasks.public_id(first);

    let mut next = agent.state.clone();
    let at = next.tool_finished("c1", receipt).unwrap();
    let batch = [SessionRecord::Item(next.items()[at].clone())];
    let err = agent.commit_state(next, &batch, &tx).unwrap_err();
    assert!(err.to_string().contains("session append failed"), "{err:#}");
    let prematurely_released = gate.ready();

    let second = agent.tasks.spawn_in(
        origin,
        "build",
        "{}",
        std::future::pending(),
        tokio::time::Instant::now(),
    );
    assert!(!agent.tasks.promote(second).is_error);
    let second_id = agent.tasks.public_id(second);
    let err = agent
        .commit_state(agent.state.clone(), &[], &tx)
        .unwrap_err();
    assert!(err.to_string().contains("reopen/replay"), "{err:#}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let preserved = agent.tasks.take_facts(&["c1"]);
    assert_eq!((prematurely_released, preserved.facts.len()), (false, 3));
    assert!(
        matches!(preserved.facts.as_slice(), [Fact::TaskStarted(first), Fact::TaskStarted(second), Fact::TaskSettled { ids }] if first.id == first_id && second.id == second_id && ids == &[first_id])
    );
    assert_eq!(preserved.spools, crate::spool::task_spools("c1"));
}

#[tokio::test]
async fn a_written_task_batch_is_confirmed_even_if_catalog_and_projection_fail() {
    struct CatalogFailure(AtPath);
    impl SessionWriter for CatalogFailure {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            self.0.append_records(records)?;
            if records
                .iter()
                .any(|record| matches!(record, SessionRecord::Durable(Fact::TaskSettled { .. })))
            {
                return Err(
                    crate::session::PostCommitError("injected catalog failure".into()).into(),
                );
            }
            Ok(())
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
    }

    struct RejectTaskFact;
    impl crate::plugin::SessionPlugin for RejectTaskFact {
        fn on_record(
            &mut self,
            record: &SessionRecord,
            _: &mut crate::plugin::SessionCx<'_>,
        ) -> Result<()> {
            anyhow::ensure!(
                !matches!(record, SessionRecord::Durable(Fact::TaskStarted(_))),
                "injected projection failure"
            );
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.jsonl");
    let spool = crate::spool::calls_dir(&path).join(crate::spool::dir_name("c1"));
    std::fs::create_dir_all(&spool).unwrap();
    let recorded = RecordingSession::default();
    let mut agent = agent(Script::new(vec![]))
        .with_session(Box::new(CatalogFailure(AtPath(recorded.clone(), path))))
        .with_plugin("reject-task", |host| host.on_record(|| RejectTaskFact))
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    let mut waiting = agent.state.clone();
    waiting.begin_turn("run the build").unwrap();
    waiting
        .provider_returned(vec![call("c1", "script", "{}")])
        .unwrap();
    let prefix = waiting
        .items()
        .iter()
        .cloned()
        .map(SessionRecord::Item)
        .collect::<Vec<_>>();
    agent.commit_state(waiting, &prefix, &tx).unwrap();

    let gate = agent.tasks.begin_result("c1");
    let origin = crate::process::Journal::new(agent.session_path())
        .with_call("c1")
        .with_result_gate(Some(gate.clone()));
    let id = agent.tasks.spawn_in(
        origin.clone(),
        "build",
        "{}",
        std::future::pending(),
        tokio::time::Instant::now(),
    );
    let receipt = agent.tasks.promote(id);
    assert!(!receipt.is_error);
    assert!(origin.enter(async { agent.tasks.cancel(id) }).await);
    let mut next = agent.state.clone();
    let at = next.tool_finished("c1", receipt).unwrap();
    let batch = [SessionRecord::Item(next.items()[at].clone())];
    assert!(spool.exists());
    let err = agent.commit_state(next, &batch, &tx).unwrap_err();
    assert!(
        format!("{err:#}").contains("injected projection failure"),
        "{err:#}"
    );

    let committed = journal(&recorded);
    let handle = agent.tasks.public_id(id);
    assert!(matches!(committed.as_slice(), [.., result,
        SessionRecord::Durable(Fact::TaskStarted(task)),
        SessionRecord::Durable(Fact::TaskSettled { ids }),
    ] if result == &batch[0] && task.id == handle && ids == &[handle]));
    assert!(gate.ready());
    assert!(agent.tasks.prepare_facts(&["c1"]).facts.is_empty());
    assert!(!spool.exists(), "a committed settlement retires its spool");
}

#[tokio::test]
async fn a_failed_notice_batch_does_not_discard_the_unattempted_text() {
    struct RefuseNotices(RecordingSession);
    impl SessionWriter for RefuseNotices {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if records.iter().any(|record| {
                matches!(
                    record,
                    SessionRecord::Item(Item::Message {
                        role: Role::User,
                        ..
                    })
                )
            }) {
                anyhow::bail!("uncertain notice append");
            }
            self.0.append_records(records)
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
    }

    let mut a = agent(Script::new(vec![]))
        .with_session(Box::new(RefuseNotices(RecordingSession::default())));
    let inbox = a.inbox();
    let one = a.tasks().spawn("one", "{}", async { Done::ok("one") });
    let two = a.tasks().spawn("two", "{}", async { Done::ok("two") });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while inbox
            .delivery()
            .inputs
            .iter()
            .filter(|input| [Some(one), Some(two)].contains(&input.operation_id))
            .count()
            != 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    inbox.push_user("text was not attempted");
    inbox.push_user("unread tail");
    let (tx, _rx) = crate::event::channel();
    assert!(format!("{:#}", a.accept_inbox(&tx).unwrap_err()).contains("uncertain notice append"));
    let inputs = inbox.delivery().inputs;
    for id in [one, two] {
        assert!(inputs.iter().any(|input| input.operation_id == Some(id)
            && input.state == crate::delivery::State::Discarded));
    }
    assert!(
        inputs
            .iter()
            .any(|input| input.preview == "text was not attempted"
                && input.state == crate::delivery::State::Queued)
    );
    assert_eq!(
        inbox.pending_users(),
        ["text was not attempted", "unread tail"]
    );
}

#[test]
fn replay_splices_missing_inputs_without_reordering_task_feedback() {
    use crate::inbox::Entry;

    let store = Arc::new(MemoryInbox::default());
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
        RecordingSession::default(),
        store.clone(),
    )));
    let inbox = agent.inbox();
    let note = |text| {
        let mut input = crate::plugin::PluginInput::new(text, Vec::new());
        input.origin = Some(crate::item::MessageOrigin::Agent);
        inbox.push_plugin(input).unwrap()
    };
    let first = note("first note");
    inbox.push_task_finished(7);
    let last = note("last note");
    inbox.push_task_finished(8);
    let stored = store.list().unwrap();
    for (id, seq) in [
        ("prefix", 0),
        ("~middle", stored[1].seq - 1),
        ("suffix", stored[1].seq + 1),
    ] {
        store
            .put(&StoredInput {
                id: id.into(),
                seq,
                input: StoredInputKind::User { text: id.into() },
            })
            .unwrap();
    }
    agent.resume(agent.records().to_vec()).unwrap();
    let notes = inbox.delivery().inputs.into_iter().filter_map(|input| {
        (input.state == crate::delivery::State::Queued && input.preview.ends_with("note"))
            .then_some(input.id)
    });
    assert_eq!(notes.collect::<Vec<_>>(), [first, last]);
    // Leave the spliced middle and suffix unattempted when the prefix fails.
    let mut slice = inbox.drain_tracked();
    assert_eq!(slice.next().unwrap().entry, Entry::User("prefix".into()));
    drop(slice);
    let order = inbox
        .drain()
        .into_iter()
        .map(|entry| match entry {
            Entry::User(text) => text,
            Entry::Plugin { input, .. } => input.text.expect("text note"),
            Entry::TaskFinished(7) => "task marker".into(),
            Entry::TaskFinished(8) => "later task marker".into(),
            other => panic!("unexpected entry: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        order,
        [
            "first note",
            "task marker",
            "~middle",
            "last note",
            "later task marker",
            "suffix"
        ]
    );
}

#[test]
fn producer_feedback_is_kept_only_for_its_own_conversation() {
    let store = Arc::new(MemoryInbox::default());
    let agent = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
        RecordingSession::default(),
        store.clone(),
    )));
    let inbox = agent.inbox();
    let note = |text: &str| {
        let mut input = crate::plugin::PluginInput::new(text, Vec::new());
        input.origin = Some(crate::item::MessageOrigin::Agent);
        input
    };
    let current = inbox.generation();
    inbox.push_plugin_for(current, note("[reply from worker to #1]\ndone"));
    inbox.push_plugin_for(current + 1, note("for another conversation"));
    let kept: Vec<_> = store
        .list()
        .unwrap()
        .into_iter()
        .map(|entry| entry.input)
        .collect();
    assert_eq!(
        kept,
        [StoredInputKind::Message {
            text: "[reply from worker to #1]\ndone".into(),
            origin: Some(crate::item::MessageOrigin::Agent),
            answer_optional: false,
            request: None,
        }],
        "a reply to the current conversation waits in its durable inbox; one for \
         another conversation is never delivered here, so it is not kept"
    );

    // A switch changes the generation and the store together: a reply from
    // the replaced conversation lands in neither inbox.
    let replacement = Arc::new(MemoryInbox::default());
    inbox.new_session_at(None, Some(replacement.clone()));
    inbox.push_plugin_for(current, note("from the replaced conversation"));
    inbox.push_plugin_for(inbox.generation(), note("for the replacement"));
    assert_eq!(store.list().unwrap().len(), 1, "the old inbox is unchanged");
    let kept: Vec<_> = replacement
        .list()
        .unwrap()
        .into_iter()
        .map(|entry| entry.input)
        .collect();
    assert_eq!(
        kept,
        [StoredInputKind::Message {
            text: "for the replacement".into(),
            origin: Some(crate::item::MessageOrigin::Agent),
            answer_optional: false,
            request: None,
        }]
    );
}

#[test]
fn input_left_behind_is_restored_once() {
    let store = Arc::new(MemoryInbox::default());
    for (id, seq, text) in [("accepted", 1, "old"), ("waiting", 2, "new")] {
        store
            .put(&StoredInput {
                id: id.into(),
                seq,
                input: StoredInputKind::User { text: text.into() },
            })
            .unwrap();
    }
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("old")),
        SessionRecord::Durable(Fact::InputAccepted {
            ids: vec!["accepted".into()],
        }),
        SessionRecord::Item(Item::assistant("answered")),
        SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
    ];
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
        RecordingSession::default(),
        store.clone(),
    )));
    agent.recover(records).unwrap();
    assert_eq!(agent.inbox().pending_users(), ["new"]);
    assert_eq!(
        store
            .list()
            .unwrap()
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["waiting"],
        "the accepted entry is forgotten, the waiting one kept until accepted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_snapshot_cannot_enqueue_a_preparation_cancelled_after_listing() {
    struct GatedList {
        disk: MemoryInbox,
        listed: tokio::sync::Notify,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl DurableInbox for GatedList {
        fn put(&self, input: &StoredInput) -> Result<()> { self.disk.put(input) }
        fn remove(&self, ids: &[String]) -> Result<()> { self.disk.remove(ids) }
        fn list(&self) -> Result<Vec<StoredInput>> {
            let snapshot = self.disk.list()?;
            if !snapshot.is_empty() {
                self.listed.notify_one();
                self.release.lock().unwrap().recv_timeout(Duration::from_secs(10))?;
            }
            Ok(snapshot)
        }
    }

    let (release, receiving) = std::sync::mpsc::channel();
    let store = Arc::new(GatedList {
        disk: MemoryInbox::default(), listed: tokio::sync::Notify::new(), release: Mutex::new(receiving),
    });
    let agent = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
        RecordingSession::default(), store.clone(),
    )));
    let inbox = agent.inbox();
    let mut prepared = inbox.prepare_agent_message(inbox.generation(), "prepared note".into(), None).unwrap();
    assert!(inbox.is_empty());
    let reload = tokio::task::spawn_blocking(move || {
        let mut agent = agent;
        agent.resume(Vec::new()).unwrap();
    });
    tokio::time::timeout(Duration::from_secs(5), store.listed.notified()).await.unwrap();
    assert!(prepared.enqueue().is_none(), "generation changed before the snapshot");
    let contended = Arc::new(tokio::sync::Notify::new());
    inbox.observe_prepared_cancel(contended.clone());
    let mut rollback = tokio::task::spawn_blocking(move || prepared.cancel());
    tokio::select! {
        biased;
        result = &mut rollback => panic!("rollback bypassed the restore snapshot: {result:?}"),
        waiting = tokio::time::timeout(Duration::from_secs(5), contended.notified()) => waiting.unwrap(),
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), reload).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), rollback).await.unwrap().unwrap().unwrap();
    assert!(inbox.is_empty(), "the stale snapshot never publishes the prepared note");
    assert!(store.disk.list().unwrap().is_empty());
}

#[tokio::test]
async fn a_preflight_discard_fences_the_exact_request_even_when_unlink_fails() {
    struct CannotUnlink(MemoryInbox);
    impl DurableInbox for CannotUnlink {
        fn put(&self, input: &StoredInput) -> Result<()> { self.0.put(input) }
        fn remove(&self, _: &[String]) -> Result<()> { anyhow::bail!("injected unlink failure") }
        fn list(&self) -> Result<Vec<StoredInput>> { self.0.list() }
    }
    struct RejectRequest;
    impl crate::plugin::SessionPlugin for RejectRequest {
        fn on_record(&mut self, record: &SessionRecord, _: &mut crate::plugin::SessionCx<'_>) -> Result<()> {
            if matches!(record, SessionRecord::Item(Item::Message { text, .. }) if text == "[request #4 from root]\nrefuse") {
                anyhow::bail!("refused before provider delivery");
            }
            Ok(())
        }
    }
    let store = Arc::new(CannotUnlink(MemoryInbox::default()));
    let writer = RecordingSession::default();
    let mut first = agent(Script::new(vec![])).with_session(Box::new(WithInbox(writer.clone(), store.clone())))
        .with_plugin("reject-request", |host| host.on_record(|| RejectRequest)).unwrap();
    first.inbox().push_request(crate::plugin::PluginInput::new("[request #4 from root]\nrefuse", Vec::new()), crate::session::StoredRequest {
        id: "4".into(), from: "root".into(),
    });
    let exact = store.list().unwrap()[0].id.clone();
    let (tx, _) = crate::event::channel();
    assert!(!first.run_pending(&tx).await.unwrap());
    assert_eq!(store.list().unwrap().len(), 1, "the unlink really failed");
    assert!(matches!(facts(&journal(&writer)).as_slice(), [Fact::RequestDiscarded { input, id, reason, .. }] if input == &exact && id == "4" && reason.contains("refused before provider delivery")));
    // Even a later numeric acknowledgement must not erase the exact fence.
    first.record_fact(Fact::Replied { id: "4".into() }).unwrap();
    let mut restored = agent(Script::new(vec![])).with_session(Box::new(WithInbox(RecordingSession::default(), store)));
    restored.recover(journal(&writer)).unwrap();
    assert!(restored.inbox().stored_requests().is_empty());
}

#[tokio::test]
async fn failed_or_vetoed_preflight_discard_never_unlinks_or_publishes_the_request() {
    struct RejectDiscard(WithInbox, bool);
    impl SessionWriter for RejectDiscard {
        fn path(&self) -> &Path { self.0.path() }
        fn sync(&mut self) -> Result<()> { self.0.sync() }
        fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> { self.0.durable_inbox() }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if self.1 && records.iter().any(|r| matches!(r, SessionRecord::Durable(Fact::RequestDiscarded { .. }))) {
                anyhow::bail!("injected append failure");
            }
            self.0.append_records(records)
        }
    }
    struct RejectInput(bool);
    impl crate::plugin::SessionPlugin for RejectInput {
        fn on_record(&mut self, record: &SessionRecord, _: &mut crate::plugin::SessionCx<'_>) -> Result<()> {
            if matches!(record, SessionRecord::Item(Item::Message { text, .. }) if text == "refuse")
                || (self.0 && matches!(record, SessionRecord::Durable(Fact::RequestDiscarded { .. })))
            { anyhow::bail!("plugin veto"); }
            Ok(())
        }
    }
    for fail_append in [false, true] {
        let store = Arc::new(MemoryInbox::default());
        let writer = RecordingSession::default();
        let mut first = agent(Script::new(vec![])).with_session(Box::new(RejectDiscard(WithInbox(writer.clone(), store.clone()), fail_append)))
            .with_plugin("reject-request", move |host| host.on_record(move || RejectInput(!fail_append))).unwrap();
        let delivery = first.inbox().push_request(crate::plugin::PluginInput::new("refuse", Vec::new()), crate::session::StoredRequest {
            id: "4".into(), from: "root".into(),
        }).unwrap();
        let (tx, _) = crate::event::channel();
        assert!(first.run_pending(&tx).await.is_err());
        assert!(first.inbox().request_discard_blocked(delivery));
        assert!(first.inbox().is_empty());
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(facts(&journal(&writer)).is_empty());
        let mut restored = agent(Script::new(vec![])).with_session(Box::new(WithInbox(RecordingSession::default(), store)))
            .with_plugin("reject-request", move |host| host.on_record(move || RejectInput(!fail_append))).unwrap();
        restored.recover(journal(&writer)).unwrap();
        assert_eq!(restored.inbox().stored_requests().len(), 1);
    }
}

#[tokio::test]
async fn restored_awaited_reply_refusal_accepts_the_key_or_keeps_the_body_for_reopen() {
    const KEY: &str = "agent-reply:worker-1:4";
    const REPLY: &str = "[reply from worker to #4]\nThe exact awaited result.";
    const REFUSAL: &str = "Saved reply worker-1:4 was rejected by a session plugin.";

    struct RejectReply(bool);
    impl crate::plugin::SessionPlugin for RejectReply {
        fn on_record(
            &mut self,
            record: &SessionRecord,
            cx: &mut crate::plugin::SessionCx<'_>,
        ) -> Result<()> {
            let starts = cx.log().iter().any(|r| matches!(r, SessionRecord::Durable(Fact::TurnStarted)));
            if matches!(record, SessionRecord::Item(Item::Message { text, .. }) if starts && (text == REPLY || (self.0 && text == REFUSAL))) {
                anyhow::bail!("plugin veto");
            }
            Ok(())
        }
    }

    struct CheckRefusalBatch(WithInbox, bool);
    impl SessionWriter for CheckRefusalBatch {
        fn path(&self) -> &Path { self.0.path() }
        fn sync(&mut self) -> Result<()> { self.0.sync() }
        fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> { self.0.durable_inbox() }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if records.iter().any(|r| matches!(r, SessionRecord::Item(Item::Message { text, .. }) if text == REFUSAL)) {
                assert!(records.iter().any(|r| matches!(r, SessionRecord::Durable(Fact::InputAccepted { ids }) if ids == &[KEY])));
                if self.1 { anyhow::bail!("injected refusal append failure"); }
            }
            self.0.append_records(records)
        }
    }

    for (reject_refusal, fail_append) in [(false, false), (true, false), (false, true)] {
        let store = Arc::new(MemoryInbox::default());
        let producer = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
            RecordingSession::default(),
            store.clone(),
        )));
        let inbox = producer.inbox();
        inbox.stage_durable_reply(inbox.generation(), KEY, REPLY.into()).unwrap();
        let staged = store.list().unwrap().pop().unwrap();
        assert!(inbox.is_empty(), "the stage was never delivered live");
        drop(producer);

        let writer = RecordingSession::default();
        let mut restored = agent(Script::new(vec![vec![Item::assistant("seen")]]))
            .with_session(Box::new(CheckRefusalBatch(WithInbox(writer.clone(), store.clone()), fail_append)))
            .with_plugin("reject-reply", move |host| host.on_record(move || RejectReply(reject_refusal)))
            .unwrap();
        restored.recover(vec![]).unwrap();
        assert_eq!(restored.inbox().pending_users(), [REPLY]);
        if reject_refusal {
            restored.inbox().push_request(
                crate::plugin::PluginInput::new("[request #5 from root]\nOther work", Vec::new()),
                crate::session::StoredRequest { from: "root".into(), id: "5".into() },
            ).unwrap();
        }
        let (tx, _) = crate::event::channel();
        let delivered = restored.run_pending(&tx).await;
        let records = journal(&writer);
        if reject_refusal {
            assert!(delivered.unwrap(), "veto must not prevent the following request from running");
            let committed = facts(&records);
            assert!(committed.iter().any(|f| matches!(f, Fact::RequestAccepted { id, .. } if id == "5")));
            assert!(!committed.iter().any(|f| matches!(f, Fact::InputAccepted { ids } if ids.iter().any(|id| id == KEY))));
            assert_eq!(store.list().unwrap().iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), [KEY]);
        } else if fail_append {
            let error = delivered.unwrap_err();
            assert!(format!("{error:#}").contains("injected refusal append failure"));
            assert!(records.is_empty());
            assert_eq!(store.list().unwrap().len(), 1);
        } else {
            assert!(delivered.unwrap());
            assert!(records.windows(2).any(|pair| matches!(pair,
                [SessionRecord::Item(Item::Message { text, .. }), SessionRecord::Durable(Fact::InputAccepted { ids })]
                    if text == REFUSAL && ids == &[KEY]
            )));
            assert!(!records.iter().any(|r| matches!(r, SessionRecord::Item(Item::Message { text, .. }) if text == REPLY)));
            assert!(store.list().unwrap().is_empty());
            // Simulate reopening after the batch committed but before unlink.
            store.put(&staged).unwrap();
        }
        drop(restored);

        let mut reopened = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
            RecordingSession::default(),
            store,
        )))
        .with_plugin("reject-reply", move |host| host.on_record(move || RejectReply(reject_refusal)))
        .unwrap();
        reopened.recover(records).unwrap();
        if reject_refusal || fail_append {
            assert_eq!(reopened.inbox().pending_users(), [REPLY]);
        } else {
            assert!(reopened.inbox().is_empty());
        }
    }
}

#[tokio::test]
async fn a_host_can_commit_a_fact_unless_suspended() {
    let session = RecordingSession::default();
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(session.clone()));
    agent.record_fact(Fact::Replied { id: "7".into() }).unwrap();
    assert_eq!(
        facts(&journal(&session)),
        [Fact::Replied { id: "7".into() }]
    );
    agent.suspend();
    assert!(agent.record_fact(Fact::Replied { id: "8".into() }).is_err());
    assert_eq!(facts(&journal(&session)).len(), 1);
}

#[test]
fn queued_requests_are_listed_with_their_requesters() {
    let store = Arc::new(MemoryInbox::default());
    let request = crate::session::StoredRequest {
        from: "root".into(),
        id: "4".into(),
    };
    store
        .put(&StoredInput {
            id: "r".into(),
            seq: 1,
            input: StoredInputKind::Message {
                text: "[request #4 from root]\nwork".into(),
                origin: Some(crate::item::MessageOrigin::Agent),
                answer_optional: false,
                request: Some(request.clone()),
            },
        })
        .unwrap();
    store
        .put(&StoredInput {
            id: "n".into(),
            seq: 2,
            input: StoredInputKind::User { text: "hi".into() },
        })
        .unwrap();
    let mut agent = agent(Script::new(vec![]))
        .with_session(Box::new(WithInbox(RecordingSession::default(), store)));
    agent.recover(Vec::new()).unwrap();
    let queued = agent.inbox().stored_requests();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].1, request);
    assert!(queued[0].0.is_some());
}

/// A journal that remembers what the working index was told.
struct Indexed(RecordingSession, Arc<std::sync::Mutex<Vec<bool>>>);

impl SessionWriter for Indexed {
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        self.0.sync()
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        self.1.lock().unwrap().push(working);
        Ok(())
    }
}

#[tokio::test]
async fn a_turn_is_listed_in_the_working_index_unless_the_agent_opts_out() {
    for (listed, expected) in [(true, vec![true, false]), (false, vec![])] {
        let provider = Script::new(vec![vec![Item::assistant("done")]]);
        let index = Arc::new(std::sync::Mutex::new(Vec::new()));
        let session = RecordingSession::default();
        let mut agent =
            agent(provider).with_session(Box::new(Indexed(session.clone(), index.clone())));
        agent.set_working_index(listed);
        let (tx, _rx) = crate::event::channel();
        agent.run("go", &tx).await.unwrap();
        assert_eq!(*index.lock().unwrap(), expected, "listed: {listed}");
        // Either way the turn is journaled as usual.
        assert!(facts(&journal(&session)).contains(&Fact::TurnEnded(Outcome::Done)));
    }
}

/// A frontend settles idle maintenance before it drives a recovered turn; that
/// must not take the turn's resting place for damage.
#[tokio::test]
async fn a_recovered_turn_waiting_for_its_driver_is_ready() {
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("c1", "ping", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["c1".into()],
        }),
    ];
    let provider = Script::new(vec![vec![Item::assistant("done")]]);
    let mut agent = agent(provider).with_session(Box::new(RecordingSession::default()));
    assert!(agent.recover(records).unwrap().resumed());
    agent.ensure_ready_for_input().unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.settle_automatic_names(&tx).unwrap();
    assert!(agent.run_pending(&tx).await.unwrap());
    assert!(!agent.is_working());
}

/// Issue #97: a host that dies every time it reruns a call that is safe to
/// repeat runs out of attempts like any other crash loop. Rerunning the call
/// commits `CallsStarted` again, which is not progress.
#[tokio::test]
async fn a_crash_loop_in_a_rerun_call_is_bounded() {
    let mut records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("look1", "look", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["look1".into()],
        }),
    ];
    let mut attempts = Vec::new();
    let mut total_runs = 0;
    for round in 1..=10 {
        let tools = crate::mock::tools();
        // The tool never returns: the host "dies" while it runs.
        let runs = Counted::register(&tools, "look", Effect::ReadOnly, true);
        let session = RecordingSession::default();
        let mut agent = Agent::new(
            Script::new(vec![]),
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_session(Box::new(session.clone()));
        let recovery = agent.recover(records.clone()).unwrap();
        records.extend(journal(&session));
        if !recovery.resumed() {
            assert!(recovery.gave_up.is_some(), "round {round}");
            break;
        }
        attempts.push(recovery.attempt);
        crash_in_the_call(&mut agent, runs.clone()).await;
        total_runs += runs.load(Ordering::SeqCst);
        records.extend(journal(&session));
    }
    assert_eq!(attempts, (1..=MAX_ATTEMPTS).collect::<Vec<_>>());
    assert_eq!(total_runs, MAX_ATTEMPTS as usize, "once per resume");
    let fold = Durable::fold(&records);
    assert!(!fold.working, "{:?}", facts(&records));
    assert!(matches!(fold.last, Some(Outcome::Failed { .. })));
}

/// The control for the crash loop above: a host that dies in the provider
/// request every time was always bounded, and still is.
/// Drive `agent` until its hanging tool runs, then crash: the loop is
/// dropped mid-call and nothing more is recorded, not even `Suspended`.
async fn crash_in_the_call(agent: &mut Agent, runs: Arc<AtomicUsize>) {
    let (_root, driver) = crate::driver::start(agent);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            _ = driver => panic!("the call never returns"),
            _ = async {
                while runs.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            } => {}
        }
    })
    .await
    .expect("the call ran");
}

/// A graceful hand-off is not a crash: a long detached command survives
/// more daemon restarts than the crash bound allows, each one resuming as
/// attempt 1, because each suspend records `Suspended`.
#[tokio::test]
async fn graceful_restarts_during_one_long_call_never_exhaust_the_attempts() {
    let mut records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("build", "build", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["build".into()],
        }),
    ];
    for round in 1..=(MAX_ATTEMPTS + 3) {
        let tools = crate::mock::tools();
        let runs = Counted::register(&tools, "build", Effect::ReadOnly, true);
        let session = RecordingSession::default();
        let mut agent = Agent::new(
            Script::new(vec![]),
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_session(Box::new(session.clone()));
        let recovery = agent.recover(records.clone()).unwrap();
        assert!(recovery.resumed(), "round {round}: {:?}", recovery.gave_up);
        assert_eq!(recovery.attempt, 1, "round {round}");
        let (root, driver) = crate::driver::start(&mut agent);
        let frontend = async move {
            while runs.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            root.suspend();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(frontend, driver)
        })
        .await
        .expect("the loop ended");
        let written = journal(&session);
        assert_eq!(facts(&written).last(), Some(&Fact::Suspended));
        records.extend(written);
    }
    assert!(Durable::fold(&records).may_resume());
}

#[test]
fn a_crash_loop_in_the_provider_request_is_bounded() {
    let mut records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
    ];
    let mut attempts = Vec::new();
    for round in 1..=10 {
        let session = RecordingSession::default();
        let mut agent = agent(Script::new(vec![])).with_session(Box::new(session.clone()));
        let recovery = agent.recover(records.clone()).unwrap();
        records.extend(journal(&session));
        if !recovery.resumed() {
            assert!(recovery.gave_up.is_some(), "round {round}");
            break;
        }
        attempts.push(recovery.attempt);
        // The host dies before anything else is written.
    }
    assert_eq!(attempts, (1..=MAX_ATTEMPTS).collect::<Vec<_>>());
    assert!(!Durable::fold(&records).working);
}

/// Issue #96: a started detached call whose spool is not in this journal's
/// `.calls` did not provably run here, under a supervisor to reattach to: it
/// may have run on a computer. It is answered as lost, not run again.
#[test]
fn a_started_detached_call_without_a_local_spool_is_lost() {
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("sh1", "sh", "{}")),
        SessionRecord::Item(call("sh2", "sh", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["sh1".into()],
        }),
    ];
    let tools = crate::mock::tools();
    Counted::register(&tools, "sh", Effect::Detached, false);
    let session = RecordingSession::default();
    let mut agent = Agent::new(
        Script::new(vec![]),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(session.clone()));
    let recovery = agent.recover(records).unwrap();
    let ids = |calls: &[crate::state::PendingCall]| {
        calls.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(ids(&recovery.lost), ["sh1"]);
    assert_eq!(ids(&recovery.rerun), ["sh2"], "one that never started runs");
}

/// A session writer at a real path, so a test can lay out spools beside it.
struct AtPath(RecordingSession, std::path::PathBuf);

impl SessionWriter for AtPath {
    fn path(&self) -> &Path {
        &self.1
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

/// A started `background: true` command keeps its spool at
/// `<call dir>.task`, and its receipt may not be journaled yet (it waits for
/// the rest of its group): that spool proves it ran here, so the call runs
/// again and reattaches; it is not answered as lost and left unowned.
#[test]
fn a_started_detached_call_with_only_its_task_spool_runs_again() {
    a_started_detached_call_with_a_spool_runs_again(crate::spool::task_dir_name("sh1"));
}

/// A foreground command cut off here keeps its own spool, `<call dir>`: it
/// runs again and reattaches.
#[test]
fn a_started_detached_call_with_its_own_spool_runs_again() {
    a_started_detached_call_with_a_spool_runs_again(crate::spool::dir_name("sh1"));
}

fn a_started_detached_call_with_a_spool_runs_again(spool: String) {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("session.jsonl");
    std::fs::create_dir_all(crate::spool::calls_dir(&journal).join(spool)).unwrap();
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("sh1", "sh", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["sh1".into()],
        }),
    ];
    let tools = crate::mock::tools();
    Counted::register(&tools, "sh", Effect::Detached, false);
    let mut agent = Agent::new(
        Script::new(vec![]),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(AtPath(RecordingSession::default(), journal)));
    let recovery = agent.recover(records).unwrap();
    assert!(recovery.lost.is_empty());
    assert_eq!(recovery.rerun.len(), 1);
}

/// A durable inbox that records removals made before journaled acceptance.
struct Checked {
    inner: MemoryInbox,
    session: RecordingSession,
    early: Mutex<Vec<String>>,
}

impl DurableInbox for Checked {
    fn put(&self, input: &StoredInput) -> Result<()> {
        self.inner.put(input)
    }
    fn remove(&self, ids: &[String]) -> Result<()> {
        let accepted = Durable::fold(&journal(&self.session)).accepted;
        self.early
            .lock()
            .unwrap()
            .extend(ids.iter().filter(|id| !accepted.contains(*id)).cloned());
        self.inner.remove(ids)
    }
    fn list(&self) -> Result<Vec<StoredInput>> {
        self.inner.list()
    }
}

struct WithChecked(PathBuf, Arc<Checked>);

impl SessionWriter for WithChecked {
    fn path(&self) -> &Path {
        &self.0
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.1.session.clone().append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        Some(self.1.clone())
    }
}

#[tokio::test]
async fn recovering_the_live_journal_keeps_queued_input_until_accepted() {
    reload_keeps_queued_input(false).await;
}

#[tokio::test]
async fn resuming_the_current_path_keeps_queued_input_until_accepted() {
    reload_keeps_queued_input(true).await;
}

async fn reload_keeps_queued_input(use_picker: bool) {
    let session = RecordingSession::default();
    let store = Arc::new(Checked {
        inner: MemoryInbox::default(),
        session: session.clone(),
        early: Mutex::default(),
    });
    let mut agent = agent(Script::new(vec![vec![Item::assistant("hi")]]))
        .with_session(Box::new(WithChecked("recording".into(), store.clone())));
    let inbox = agent.inbox();
    let resume = use_picker.then(|| {
        agent.set_session_store(Some(Arc::new(NameStore::default())));
        inbox.push_action(Action::Resume("recording".into()))
    });
    let mut message = crate::plugin::PluginInput::new("[note from worker]\nhello", Vec::new());
    message.origin = Some(crate::item::MessageOrigin::Agent);
    inbox.push_plugin(message);
    inbox.push_user("and you?");
    assert_eq!(store.list().unwrap().len(), 2);

    let original_ids: Vec<_> = inbox.delivery().inputs.iter().map(|input| input.id).collect();
    let (tx, mut rx) = crate::event::channel();
    if !use_picker {
        agent.recover(journal(&session)).unwrap();
    }
    agent.run_pending(&tx).await.unwrap();
    let mut discarded = false;
    let mut resumed = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::ActionFinished { action, result: Ok(ActionOutcome::Resumed(_)), .. }
                if Some(action.id) == resume => resumed = true,
            Event::Notice { message, .. } => discarded |= message.contains("discarded"),
            _ => {}
        }
    }
    assert_eq!(resumed, use_picker, "the queued picker action must succeed");
    let users: Vec<_> = journal(&session)
        .into_iter()
        .filter_map(|record| match record {
            SessionRecord::Item(Item::Message {
                role: crate::item::Role::User,
                text,
                ..
            }) => Some(text),
            _ => None,
        })
        .collect();
    let removed_early = store.early.lock().unwrap().clone();
    assert!(
        removed_early.is_empty(),
        "forgotten before acceptance: {removed_early:?}"
    );
    assert_eq!(users, ["[note from worker]\nhello", "and you?"]);
    assert!(store.list().unwrap().is_empty());
    assert!(!discarded, "delivered input was announced as discarded");
    let delivery = inbox.delivery();
    assert_eq!(delivery.inputs.len(), 2);
    for (input, original) in delivery.inputs.iter().zip(original_ids) {
        assert_eq!(input.id, original);
        assert_eq!(input.generation, delivery.generation);
        assert_eq!(input.state, crate::delivery::State::Submitted);
    }
}

#[tokio::test]
async fn reloading_after_a_switch_does_not_restore_stale_notes_in_the_old_journal() {
    let source = Arc::new(Checked {
        inner: MemoryInbox::default(),
        session: RecordingSession::default(),
        early: Mutex::default(),
    });
    let destination = Arc::new(Checked {
        inner: MemoryInbox::default(),
        session: RecordingSession::default(),
        early: Mutex::default(),
    });
    let mut agent = agent(Script::new(vec![]))
        .with_session(Box::new(WithChecked("source".into(), source.clone())));
    let mut note = crate::plugin::PluginInput::new("for the source", Vec::new());
    note.origin = Some(crate::item::MessageOrigin::Agent);
    agent.inbox().push_plugin(note);
    assert_eq!(source.list().unwrap().len(), 1);

    agent
        .switch_session(vec![], Box::new(WithChecked("destination".into(), destination)))
        .unwrap();
    agent.recover(vec![]).unwrap();
    let (tx, _rx) = crate::event::channel();
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert!(source.list().unwrap().is_empty());

    agent
        .switch_session(vec![], Box::new(WithChecked("source".into(), source)))
        .unwrap();
    assert!(!agent.run_pending(&tx).await.unwrap());
}

struct PausedPut {
    inner: MemoryInbox,
    paused: std::sync::atomic::AtomicBool,
    pause_after_write: bool,
    fail_after_pause: bool,
    entered: tokio::sync::Notify,
    resume: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl DurableInbox for PausedPut {
    fn put(&self, input: &StoredInput) -> Result<()> {
        if self.paused.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return self.inner.put(input);
        }
        if self.pause_after_write {
            self.inner.put(input)?;
        }
        self.entered.notify_one();
        self.resume
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(10))?;
        anyhow::ensure!(!self.fail_after_pause, "directory sync failed");
        if !self.pause_after_write {
            self.inner.put(input)?;
        }
        Ok(())
    }
    fn remove(&self, ids: &[String]) -> Result<()> {
        self.inner.remove(ids)
    }
    fn list(&self) -> Result<Vec<StoredInput>> {
        self.inner.list()
    }
}

#[tokio::test]
async fn a_put_overlapping_a_live_reload_is_accepted_once() {
    for (kind, pause_after_write, fail_after_pause) in [
        ("user", true, false),
        ("note", true, false),
        ("note", true, true),
        ("request", true, false),
        ("request", true, true),
        ("request", false, true),
        ("scoped request", true, false),
    ] {
        let (release, resume) = std::sync::mpsc::channel();
        let store = Arc::new(PausedPut {
            inner: MemoryInbox::default(),
            paused: Default::default(),
            pause_after_write,
            fail_after_pause,
            entered: tokio::sync::Notify::new(),
            resume: Mutex::new(resume),
        });
        let session = RecordingSession::default();
        let mut agent = agent(Script::new(vec![vec![Item::assistant("answer")]]))
            .with_session(Box::new(WithInbox(session.clone(), store.clone())));
        let inbox = agent.inbox();
        let put = tokio::task::spawn_blocking(move || {
            let mut input = crate::plugin::PluginInput::new(kind, Vec::new());
            input.origin = Some(crate::item::MessageOrigin::Agent);
            let generation = inbox.generation();
            match kind {
                "user" => {
                    inbox.push_user(kind);
                    None
                }
                "note" => {
                    input.answer_optional = true;
                    inbox.push_plugin_for(generation, input)
                }
                "request" | "scoped request" => {
                    input.generation = (kind == "scoped request").then_some(generation);
                    inbox.push_request(
                        input,
                        crate::session::StoredRequest {
                            from: "root".into(),
                            id: "1".into(),
                        },
                    )
                }
                _ => unreachable!(),
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), store.entered.notified())
            .await
            .unwrap();
        // Let a later producer finish first: replay must neither duplicate
        // the reserved input nor move it ahead of the already queued message.
        let stored = store.list().unwrap().pop();
        assert_eq!(stored.is_some(), pause_after_write);
        agent.inbox().push_user("already queued");
        let later = store.list().unwrap().pop().unwrap();
        agent.recover(journal(&session)).unwrap();
        let restored = agent.inbox().pending_users();
        release.send(()).unwrap();
        let producer_id = put.await.unwrap();
        let queued = agent.inbox().delivery().inputs;
        let (tx, _rx) = crate::event::channel();
        agent.run_pending(&tx).await.unwrap();
        let records = journal(&session);
        let users: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                SessionRecord::Item(Item::Message {
                    role: crate::item::Role::User,
                    text,
                    ..
                }) if text == kind || text == "already queued" => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let accepted: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                SessionRecord::Durable(Fact::InputAccepted { ids }) => Some(ids.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(restored, ["already queued"], "{kind}");
        assert_eq!(queued.len(), 2, "{kind}");
        assert_eq!(users, ["already queued", kind]);
        assert_eq!(accepted.len(), 2, "{kind}");
        assert_eq!(accepted[0], [later.id]);
        assert_eq!(accepted[1].len(), 1, "{kind}");
        if let Some(stored) = stored {
            assert_eq!(accepted[1], [stored.id]);
        }
        if kind != "user" {
            assert_eq!(producer_id, Some(queued[1].id), "{kind}");
        }
        assert_eq!(
            Durable::fold(&records).owed.contains_key("1"),
            kind.ends_with("request")
        );
        assert!(store.list().unwrap().is_empty(), "{kind}");
        agent.recover(records).unwrap();
        assert!(
            agent.inbox().is_empty(),
            "replayed already accepted input: {kind}"
        );
    }
}

#[tokio::test]
async fn reloading_does_not_retarget_a_put_that_crossed_a_switch() {
    let (release, resume) = std::sync::mpsc::channel();
    let old = Arc::new(PausedPut {
        inner: MemoryInbox::default(),
        paused: Default::default(),
        pause_after_write: false,
        fail_after_pause: false,
        entered: tokio::sync::Notify::new(),
        resume: Mutex::new(resume),
    });
    let mut agent = agent(Script::new(vec![vec![Item::assistant("unexpected")]]))
        .with_session(Box::new(WithInbox(RecordingSession::default(), old.clone())));
    let inbox = agent.inbox();
    let put = tokio::task::spawn_blocking(move || inbox.push_user("for the old journal"));
    tokio::time::timeout(std::time::Duration::from_secs(10), old.entered.notified()).await.unwrap();

    let current = RecordingSession::default();
    agent.switch_session(vec![], Box::new(WithInbox(current.clone(), Arc::new(MemoryInbox::default())))).unwrap();
    release.send(()).unwrap();
    put.await.unwrap();
    assert_eq!(old.list().unwrap().len(), 1);

    agent.recover(journal(&current)).unwrap();
    let (tx, _rx) = crate::event::channel();
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert!(old.list().unwrap().is_empty(), "the invalidated input is discarded");
    assert!(!agent.items().iter().any(|item| matches!(item, Item::Message { text, .. } if text == "for the old journal")));
}

#[tokio::test]
async fn reopening_the_original_journal_can_claim_an_invalidated_put() {
    let (release, resume) = std::sync::mpsc::channel();
    let old = Arc::new(PausedPut {
        inner: MemoryInbox::default(),
        paused: Default::default(),
        pause_after_write: true,
        fail_after_pause: false,
        entered: tokio::sync::Notify::new(),
        resume: Mutex::new(resume),
    });
    let original = RecordingSession::default();
    let mut agent = agent(Script::new(vec![vec![Item::assistant("answer")]]))
        .with_session(Box::new(WithInbox(original.clone(), old.clone())));
    let inbox = agent.inbox();
    let put = tokio::task::spawn_blocking(move || {
        let mut note = crate::plugin::PluginInput::new("for the original", Vec::new());
        note.origin = Some(crate::item::MessageOrigin::Agent);
        inbox.push_plugin_for(inbox.generation(), note)
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), old.entered.notified())
        .await
        .unwrap();
    let other = Arc::new(MemoryInbox::default());
    agent
        .switch_session(
            vec![],
            Box::new(WithInbox(RecordingSession::default(), other.clone())),
        )
        .unwrap();
    assert!(agent.inbox().is_empty());
    assert!(other.list().unwrap().is_empty());
    agent
        .switch_session(
            journal(&original),
            Box::new(WithInbox(original.clone(), old.clone())),
        )
        .unwrap();
    let restored = agent.inbox().delivery().inputs;
    assert_eq!(
        restored.len(),
        1,
        "reopening replays the original journal's input"
    );
    let (tx, _rx) = crate::event::channel();
    assert!(agent.run_pending(&tx).await.unwrap());
    release.send(()).unwrap();
    assert_eq!(put.await.unwrap(), Some(restored[0].id));
    assert!(agent.inbox().is_empty());
    assert!(old.list().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_for_a_stale_generation_is_not_kept_in_the_replacement_journal() {
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
        RecordingSession::default(),
        Arc::new(MemoryInbox::default()),
    )));
    let stale = agent.inbox().generation();
    let replacement = RecordingSession::default();
    let store = Arc::new(MemoryInbox::default());
    agent
        .switch_session(
            vec![],
            Box::new(WithInbox(replacement.clone(), store.clone())),
        )
        .unwrap();
    let mut request = crate::plugin::PluginInput::new("for the old journal", Vec::new());
    request.origin = Some(crate::item::MessageOrigin::Agent);
    request.generation = Some(stale);
    agent.inbox().push_request(
        request,
        crate::session::StoredRequest {
            from: "root".into(),
            id: "1".into(),
        },
    );
    assert!(store.list().unwrap().is_empty());
    agent.recover(journal(&replacement)).unwrap();
    let (tx, _rx) = crate::event::channel();
    assert!(!agent.run_pending(&tx).await.unwrap());
    let fold = Durable::fold(&journal(&replacement));
    assert!(fold.owed.is_empty() && fold.accepted.is_empty());
}

#[tokio::test]
async fn reloading_leaves_an_already_accepted_input_out_of_the_live_queue() {
    let store = Arc::new(MemoryInbox::default());
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(WithInbox(
        RecordingSession::default(), store.clone(),
    )));
    agent.inbox().push_user("already accepted");
    let id = store.list().unwrap().pop().unwrap().id;
    agent.recover(vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("already accepted")),
        SessionRecord::Durable(Fact::InputAccepted { ids: vec![id] }),
        SessionRecord::Item(Item::assistant("answered")),
        SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
    ]).unwrap();
    assert!(agent.inbox().delivery().inputs.is_empty());
    assert!(store.list().unwrap().is_empty());
    let (tx, _rx) = crate::event::channel();
    assert!(!agent.run_pending(&tx).await.unwrap());
}

#[test]
fn a_late_opened_inbox_is_not_visible_to_producers_during_restore() {
    struct PushDuringList {
        inbox: Mutex<Option<crate::inbox::Inbox>>,
        inner: MemoryInbox,
    }

    impl DurableInbox for PushDuringList {
        fn put(&self, input: &StoredInput) -> Result<()> {
            self.inner.put(input)
        }
        fn remove(&self, ids: &[String]) -> Result<()> {
            self.inner.remove(ids)
        }
        fn list(&self) -> Result<Vec<StoredInput>> {
            if let Some(inbox) = self.inbox.lock().unwrap().take() {
                inbox.push_user("arrived during restore");
            }
            self.inner.list()
        }
    }

    let agent = agent(Script::new(vec![]));
    let inbox = agent.inbox();
    let store = Arc::new(PushDuringList {
        inbox: Mutex::new(Some(inbox.clone())),
        inner: MemoryInbox::default(),
    });
    assert_eq!(inbox.restore_durable(store.clone(), &Default::default()).unwrap(), 0);
    assert!(store.inner.list().unwrap().is_empty(), "the store should not be published during the listing");
    inbox.push_user("arrived after restore");
    assert_eq!(store.inner.list().unwrap().len(), 1, "the store is available after restoration");
    assert_eq!(inbox.pending_users(), ["arrived during restore", "arrived after restore"]);
}

/// A journal that logs, in order, what it commits and what the working index
/// is told.
struct Ordered(RecordingSession, Arc<std::sync::Mutex<Vec<String>>>);

impl SessionWriter for Ordered {
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        for record in records {
            if let SessionRecord::Durable(fact) = record {
                self.1.lock().unwrap().push(format!("{fact:?}"));
            }
        }
        self.0.append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        self.0.sync()
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        self.1
            .lock()
            .unwrap()
            .push(if working { "mark" } else { "unmark" }.into());
        Ok(())
    }
}

/// #98 (b): a turn that starts from input no durable inbox keeps (no `put`
/// marked first) is in the working index before its `TurnStarted` is durable.
#[tokio::test]
async fn the_working_marker_is_written_before_the_turn_starts() {
    let provider = Script::new(vec![vec![Item::assistant("done")]]);
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let session = RecordingSession::default();
    let mut agent = agent(provider).with_session(Box::new(Ordered(session, log.clone())));
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    let log = log.lock().unwrap().clone();
    assert_eq!(log.first().map(String::as_str), Some("mark"), "{log:?}");
    assert_eq!(
        log.get(1).map(String::as_str),
        Some("TurnStarted"),
        "{log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("unmark"), "{log:?}");
}

#[tokio::test]
async fn failing_to_mark_leaves_the_turn_unstarted() {
    struct CannotMark(RecordingSession, Arc<std::sync::atomic::AtomicBool>);
    impl SessionWriter for CannotMark {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            self.0.append_records(records)
        }
        fn sync(&mut self) -> Result<()> {
            self.0.sync()
        }
        fn set_working(&mut self, working: bool) -> Result<()> {
            anyhow::ensure!(
                !working || !self.1.load(Ordering::SeqCst),
                "marker write failed"
            );
            Ok(())
        }
    }

    let provider = Script::new(vec![vec![Item::assistant("done")]]);
    let session = RecordingSession::default();
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut agent =
        agent(provider).with_session(Box::new(CannotMark(session.clone(), failing.clone())));
    let request = Fact::RequestAccepted {
        from: "root".into(),
        id: "7".into(),
    };
    assert!(agent.record_fact(request.clone()).is_err());
    let (tx, _rx) = crate::event::channel();
    agent.inbox().push_user("go");
    let later = agent
        .inbox()
        .push_plugin(crate::plugin::PluginInput::runtime("later", Vec::new()))
        .unwrap();
    let revision = agent.inbox().input_revision();
    assert!(agent.run_pending(&tx).await.is_err());
    assert_eq!(
        agent.inbox().input_revision(),
        revision,
        "no new input for the driver to retry"
    );
    assert_eq!(agent.inbox().pending_users(), ["go", "later"]);
    assert_eq!(
        agent
            .inbox()
            .delivery()
            .inputs
            .iter()
            .find(|input| input.id == later)
            .unwrap()
            .state,
        crate::delivery::State::Queued
    );
    let saved = journal(&session);
    assert!(!facts(&saved).contains(&Fact::TurnStarted));
    assert!(!facts(&saved).contains(&request));
    failing.store(false, Ordering::SeqCst);
    assert!(agent.run_pending(&tx).await.unwrap());
    let users: Vec<_> = journal(&session)
        .into_iter()
        .filter_map(|record| match record {
            SessionRecord::Item(Item::Message {
                role: crate::item::Role::User,
                text,
                ..
            }) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["go", "later"]);
}

/// A journal that remembers what the working index was told and has a
/// durable inbox.
struct IndexedInbox(
    RecordingSession,
    Arc<MemoryInbox>,
    Arc<std::sync::Mutex<Vec<bool>>>,
);

impl SessionWriter for IndexedInbox {
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if records
            .iter()
            .any(|record| matches!(record, SessionRecord::Durable(Fact::Replied { .. })))
        {
            assert_eq!(
                self.2.lock().unwrap().last(),
                Some(&true),
                "listed until Replied commits"
            );
        }
        self.0.append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        self.0.sync()
    }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        Some(self.1.clone())
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        self.2.lock().unwrap().push(working);
        Ok(())
    }
}

/// #98 (c): a turn that accepted a request ends before the agents host
/// delivers the reply and records `Replied`. Until then the journal needs an
/// executor, so it stays in the working index; `Replied` takes it out.
#[tokio::test]
async fn a_reply_still_owed_keeps_the_journal_in_the_working_index() {
    let provider = Script::new(vec![vec![Item::assistant("the answer")]]);
    let index = Arc::new(std::sync::Mutex::new(Vec::new()));
    let store = Arc::new(MemoryInbox::default());
    let session = RecordingSession::default();
    let mut agent = agent(provider).with_session(Box::new(IndexedInbox(
        session.clone(),
        store.clone(),
        index.clone(),
    )));
    let mut input =
        crate::plugin::PluginInput::new("[request #7 from root]\nwork".to_string(), Vec::new());
    input.origin = Some(crate::item::MessageOrigin::Agent);
    agent.inbox().push_request(
        input,
        crate::session::StoredRequest {
            from: "root".into(),
            id: "7".into(),
        },
    );
    let (tx, _rx) = crate::event::channel();
    assert!(agent.run_pending(&tx).await.unwrap());
    let fold = Durable::fold(&journal(&session));
    assert!(!fold.working);
    assert!(fold.needs_work(), "a reply is owed");
    assert_eq!(index.lock().unwrap().last(), Some(&true), "still listed");

    agent.record_fact(Fact::Replied { id: "7".into() }).unwrap();
    assert!(!Durable::fold(&journal(&session)).needs_work());
    assert_eq!(
        index.lock().unwrap().last(),
        Some(&false),
        "replied: unlisted"
    );
}

/// #98 (a): an agent that replays a journal reconciles the working index with
/// it under its own lease: a marker a crash left behind for a journal that
/// needs nothing is removed, and one a journal that owes a reply needs is
/// written, whatever the index held.
#[tokio::test]
async fn replaying_a_journal_reconciles_its_working_marker() {
    let ended = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(Item::assistant("done")),
        SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
    ];
    let mut owing = ended.clone();
    owing.insert(
        2,
        SessionRecord::Durable(Fact::RequestAccepted {
            from: "root".into(),
            id: "7".into(),
        }),
    );
    let running = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
    ];
    for (records, expected) in [(ended, false), (owing, true), (running, true)] {
        let index = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut agent = agent(Script::new(vec![])).with_session(Box::new(Indexed(
            RecordingSession::default(),
            index.clone(),
        )));
        agent.recover(records).unwrap();
        assert_eq!(index.lock().unwrap().last(), Some(&expected));
    }
}

#[tokio::test]
async fn a_one_shot_repair_clears_an_inherited_marker_without_marking_its_turn() {
    let index = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut agent = agent(Script::new(vec![vec![Item::assistant("done")]])).with_session(Box::new(
        Indexed(RecordingSession::default(), index.clone()),
    ));
    agent.set_working_index(false);
    agent
        .resume(vec![
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(Item::user("earlier")),
            SessionRecord::Item(Item::assistant("done")),
            SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
        ])
        .unwrap();
    // The writer had a marker before the one-shot took over, so replay
    // must actually request removal (not merely skip writing a new mark).
    assert_eq!(*index.lock().unwrap(), [false]);
    agent.run("go", &crate::event::channel().0).await.unwrap();
    assert_eq!(*index.lock().unwrap(), [false]);
}

#[test]
fn a_one_shot_does_not_remove_an_inherited_marker_for_an_owed_reply() {
    let index = Arc::new(std::sync::Mutex::new(vec![true]));
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(Indexed(
        RecordingSession::default(),
        index.clone(),
    )));
    agent.set_working_index(false);
    agent
        .resume(vec![
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(Item::user("interrupted")),
            SessionRecord::Durable(Fact::RequestAccepted {
                from: "root".into(),
                id: "7".into(),
            }),
        ])
        .unwrap();
    assert!(!agent.is_working());
    assert_eq!(*index.lock().unwrap(), [true]);
}

#[test]
fn standalone_request_is_marked_before_acceptance() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut agent = agent(Script::new(vec![]))
        .with_session(Box::new(Ordered(RecordingSession::default(), log.clone())));
    agent
        .record_fact(Fact::RequestAccepted {
            from: "root".into(),
            id: "7".into(),
        })
        .unwrap();
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0], "mark");
    assert!(log[1].starts_with("RequestAccepted"));
}

#[test]
fn replay_that_ends_a_turn_never_unlists_a_reply_it_still_owes() {
    let records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Durable(Fact::RequestAccepted {
            from: "root".into(),
            id: "7".into(),
        }),
    ];
    let index = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut agent = agent(Script::new(vec![])).with_session(Box::new(Indexed(
        RecordingSession::default(),
        index.clone(),
    )));
    agent.resume(records).unwrap();
    assert!(!agent.is_working());
    assert_eq!(*index.lock().unwrap(), [true]);
}

#[test]
fn switching_journals_uses_only_the_destinations_owed_replies() {
    let owing = |id: &str| {
        SessionRecord::Durable(Fact::RequestAccepted {
            from: "root".into(),
            id: id.into(),
        })
    };
    let mut agent = agent(Script::new(vec![]));
    agent.resume(vec![owing("old")]).unwrap();
    let index = Arc::new(std::sync::Mutex::new(Vec::new()));
    agent
        .switch_session(
            vec![owing("new")],
            Box::new(Indexed(RecordingSession::default(), index.clone())),
        )
        .unwrap();
    assert_eq!(*index.lock().unwrap(), [true]);
    agent
        .record_fact(Fact::Replied { id: "new".into() })
        .unwrap();
    assert_eq!(*index.lock().unwrap(), [true, false]);
}
