//! Durable execution (RFC 0035): what a turn writes ahead, what a host
//! shutdown leaves, and how a cut-off turn continues.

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
async fn a_suspended_turn_stays_running_and_records_nothing_more() {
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

struct WithInbox(RecordingSession, Arc<MemoryInbox>);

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
