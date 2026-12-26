use super::*;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use crate::item::MessageOrigin;
use crate::provider::{Provider, Request, Response};
use crate::session::{SessionRecord, SessionWriter};
use crate::tool::{Registry, ToolCtx};
use crate::{Agent, EventTx, Item, Usage};

#[derive(Default)]
struct Observed {
    accepted: Mutex<Vec<Acceptance>>,
    outcomes: Mutex<Vec<Outcome>>,
}

impl Observer for Observed {
    fn accepted(&self, acceptance: Acceptance) {
        self.accepted.lock().unwrap().push(acceptance);
    }

    fn finished(&self, outcome: Outcome) {
        self.outcomes.lock().unwrap().push(outcome);
    }
}

struct Script {
    steps: Mutex<VecDeque<anyhow::Result<Vec<Item>>>>,
    barrier: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl Provider for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn default_model(&self) -> &str {
        "test"
    }

    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        if let Some(barrier) = &self.barrier {
            barrier.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(Response {
            items: self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("script step")?,
            usage: Usage::default(),
            ttft: None,
        })
    }
}

fn agent(steps: Vec<anyhow::Result<Vec<Item>>>) -> Agent {
    Agent::new(
        Arc::new(Script {
            steps: Mutex::new(steps.into()),
            barrier: None,
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    )
}

fn envelope(id: &str, kind: Kind) -> Envelope {
    Envelope {
        request_id: id.into(),
        source: Source {
            identity: Inbox::new().recipient().identity().clone(),
            agent: "root".into(),
        },
        kind,
        message: ":quit\nThis is external input, not a command.".into(),
    }
}

fn admit(agent: &Agent, id: &str, kind: Kind, observed: &Arc<Observed>) -> Receipt {
    agent
        .inbox()
        .recipient()
        .admit(envelope(id, kind), observed.clone())
        .unwrap()
}

#[derive(Default)]
struct Memory {
    records: Mutex<Vec<SessionRecord>>,
    fail: bool,
}

struct Writer(Arc<Memory>);
impl SessionWriter for Writer {
    fn path(&self) -> &Path {
        Path::new("/test/session.jsonl")
    }

    fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
        anyhow::ensure!(!self.0.fail, "append refused");
        self.0.records.lock().unwrap().extend_from_slice(records);
        Ok(())
    }

    fn sync(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn notes_are_nonhuman_input_and_never_answered() {
    let mut agent = agent(vec![Ok(vec![Item::assistant("noted")])]);
    let observed = Arc::new(Observed::default());
    admit(&agent, "note", Kind::Note, &observed);
    assert!(observed.accepted.lock().unwrap().is_empty());
    agent.run_pending(&crate::event::channel().0).await.unwrap();
    assert_eq!(observed.accepted.lock().unwrap().len(), 1);
    assert!(observed.outcomes.lock().unwrap().is_empty());
    assert_eq!(agent.human_turns(), 0);
    assert!(matches!(&agent.items()[0], Item::Message {
        origin: Some(MessageOrigin::Agent), text, ..
    } if text.contains(":quit\n")));
}

#[tokio::test]
async fn accepted_requests_receive_the_same_committed_final_once() {
    let mut agent = agent(vec![
        Ok(vec![
            Item::assistant("commentary, not the answer"),
            Item::ToolCall {
                id: "call".into(),
                name: "absent".into(),
                args: "{}".into(),
                opaque: None,
            },
        ]),
        Ok(vec![Item::assistant("the final answer")]),
        Ok(vec![Item::assistant("unrelated later turn")]),
    ]);
    let memory = Arc::new(Memory::default());
    agent = agent.with_session(Box::new(Writer(memory.clone())));
    let observed = Arc::new(Observed::default());
    admit(&agent, "one", Kind::Request, &observed);
    admit(&agent, "two", Kind::Request, &observed);
    let (tx, mut rx) = crate::event::channel();
    agent.run_pending(&tx).await.unwrap();
    let final_responses: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            crate::Event::FinalResponse { text } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(final_responses, [Some("the final answer".into())]);
    {
        let accepted = observed.accepted.lock().unwrap();
        assert_eq!(accepted.len(), 2);
        let records = memory.records.lock().unwrap();
        for acceptance in accepted.iter() {
            assert!(matches!(
                records[acceptance.record as usize],
                SessionRecord::Item(Item::Message {
                    origin: Some(MessageOrigin::Agent),
                    ..
                })
            ));
        }
    }
    let outcomes = observed.outcomes.lock().unwrap().clone();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.status == OutcomeStatus::Completed
                && outcome.text == "the final answer")
    );
    agent
        .run("ordinary human turn", &crate::event::channel().0)
        .await
        .unwrap();
    assert_eq!(observed.outcomes.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn blank_final_never_promotes_commentary() {
    let mut agent = agent(vec![
        Ok(vec![
            Item::assistant("commentary"),
            Item::ToolCall {
                id: "call".into(),
                name: "absent".into(),
                args: "{}".into(),
                opaque: None,
            },
        ]),
        Ok(vec![Item::assistant("")]),
    ]);
    let observed = Arc::new(Observed::default());
    admit(&agent, "blank", Kind::Request, &observed);
    let (tx, mut rx) = crate::event::channel();
    agent.run_pending(&tx).await.unwrap();
    let final_responses: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            crate::Event::FinalResponse { text } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(final_responses, [Some(String::new())]);
    assert_eq!(observed.outcomes.lock().unwrap()[0].text, "(no reply)");
}

#[tokio::test]
async fn failed_commit_is_discarded_and_never_accepted_or_completed() {
    let mut agent = agent(vec![]).with_session(Box::new(Writer(Arc::new(Memory {
        fail: true,
        ..Default::default()
    }))));
    let observed = Arc::new(Observed::default());
    admit(&agent, "bad-commit", Kind::Request, &observed);
    assert!(agent.run_pending(&crate::event::channel().0).await.is_err());
    assert!(observed.accepted.lock().unwrap().is_empty());
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Discarded);
}

#[tokio::test]
async fn provider_failure_uses_failed_not_stopped_outcome() {
    let mut agent = agent(vec![Err(anyhow::anyhow!("provider failed"))]);
    let observed = Arc::new(Observed::default());
    admit(&agent, "failed", Kind::Request, &observed);
    assert!(agent.run_pending(&crate::event::channel().0).await.is_err());
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Failed);
}

#[tokio::test]
async fn stop_withdraws_unread_requests_but_preserves_notes() {
    let started = Arc::new(tokio::sync::Notify::new());
    let mut agent = Agent::new(
        Arc::new(Script {
            steps: Mutex::default(),
            barrier: Some(started.clone()),
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    );
    let observed = Arc::new(Observed::default());
    admit(&agent, "read", Kind::Request, &observed);
    let inbox = agent.inbox();
    {
        let tx = crate::event::channel().0;
        let run = agent.run_pending(&tx);
        tokio::pin!(run);
        tokio::select! {
            _ = started.notified() => {},
            result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
        }
    }
    admit(&agent, "unread", Kind::Request, &observed);
    admit(&agent, "keep-note", Kind::Note, &observed);
    agent.interrupt("stopped for test").unwrap();
    assert_eq!(observed.accepted.lock().unwrap().len(), 1);
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.status == OutcomeStatus::Stopped)
    );
    assert_eq!(inbox.pending_users().len(), 1);
    assert!(inbox.pending_users()[0].contains("keep-note"));
}

#[test]
fn replacement_and_owner_drop_revoke_both_authorities() {
    let mut agent = agent(vec![]);
    let inbox = agent.inbox();
    let sender = inbox.sender("root");
    let recipient = inbox.recipient();
    let observed = Arc::new(Observed::default());
    recipient
        .admit(envelope("old", Kind::Request), observed.clone())
        .unwrap();
    agent.resume(Vec::new()).unwrap();
    assert!(sender.source().is_err());
    assert!(
        recipient
            .admit(envelope("stale", Kind::Request), observed.clone())
            .is_err()
    );
    assert_eq!(
        observed.outcomes.lock().unwrap()[0].status,
        OutcomeStatus::Discarded
    );
    let refreshed = inbox.sender("root");
    let current = inbox.recipient();
    assert!(refreshed.source().is_ok());
    drop(agent);
    assert!(refreshed.source().is_err());
    assert!(
        current
            .admit(envelope("dead", Kind::Request), observed)
            .is_err()
    );
}

#[test]
fn owner_loss_settles_pending_requests_without_a_frontend_subscription() {
    let agent = agent(vec![]);
    let observed = Arc::new(Observed::default());
    admit(&agent, "lost", Kind::Request, &observed);
    drop(agent);
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Interrupted);
}

#[tokio::test]
async fn revocation_is_idempotent_and_does_not_stop_the_agent() {
    let mut agent = agent(vec![Ok(vec![Item::assistant("still running")])]);
    let observed = Arc::new(Observed::default());
    let recipient = agent.inbox().recipient();
    let sender = agent.inbox().sender("root");
    admit(&agent, "revoked-request", Kind::Request, &observed);
    admit(&agent, "revoked-note", Kind::Note, &observed);
    recipient.revoke();
    recipient.revoke();
    assert!(recipient.validate().is_err());
    assert!(sender.source().is_err());
    assert!(agent.inbox().pending_users().is_empty());
    assert!(observed.accepted.lock().unwrap().is_empty());
    {
        let outcomes = observed.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.status == OutcomeStatus::Interrupted)
        );
    }
    agent
        .run("keep working", &crate::event::channel().0)
        .await
        .unwrap();
    assert_eq!(
        agent.items().last(),
        Some(&Item::assistant("still running"))
    );
    drop(agent);
    assert_eq!(observed.outcomes.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn stale_revocation_cannot_close_a_replacement_incarnation() {
    let mut agent = agent(vec![Ok(vec![Item::assistant("replacement reply")])]);
    let stale = agent.inbox().recipient();
    stale.revoke();
    agent.resume(Vec::new()).unwrap();
    let current = agent.inbox().recipient();
    let sender = agent.inbox().sender("root");
    let observed = Arc::new(Observed::default());
    current
        .admit(envelope("replacement", Kind::Request), observed.clone())
        .unwrap();
    stale.revoke();
    assert!(current.validate().is_ok());
    assert!(sender.source().is_ok());
    assert!(observed.outcomes.lock().unwrap().is_empty());
    agent.run_pending(&crate::event::channel().0).await.unwrap();
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Completed);
    assert_eq!(outcomes[0].text, "replacement reply");
}

#[test]
fn guarded_source_authorization_winner_fences_real_resume_and_revocation() {
    use crate::inbox::MessageSettlement;
    for replace in [false, true] {
        let mut agent = agent(vec![]).with_session(Box::new(Writer(Arc::new(Memory::default()))));
        let inbox = agent.inbox();
        let sender = inbox.sender("root");
        let frozen = sender.source().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let effect = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let authorized_effect = effect.clone();
        let authorized = sender.clone();
        let authorized = std::thread::spawn(move || {
            authorized.with_source(|source| {
                assert_eq!(authorized.source().unwrap(), *source);
                entered_tx.send(source.clone()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                assert_eq!(authorized.source().unwrap(), *source);
                authorized_effect.store(true, std::sync::atomic::Ordering::SeqCst);
                source.clone()
            })
        });
        assert_eq!(
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            frozen
        );
        let (settlement_tx, settlement_rx) = std::sync::mpsc::channel();
        inbox.observe_message_settlement(settlement_tx.clone());
        let changing = std::thread::spawn(move || {
            if replace {
                agent.resume(Vec::new()).unwrap();
            } else {
                agent.inbox().recipient().revoke();
            }
            settlement_tx.send(MessageSettlement::Returned).unwrap();
            agent
        });
        let reached = settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!effect.load(std::sync::atomic::Ordering::SeqCst));
        release_tx.send(()).unwrap();
        assert_eq!(authorized.join().unwrap(), Ok(frozen));
        let agent = changing.join().unwrap();
        assert_eq!(reached, MessageSettlement::Waiting);
        assert_eq!(
            settlement_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            MessageSettlement::Acquired
        );
        assert_eq!(
            settlement_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            MessageSettlement::Returned
        );
        assert!(effect.load(std::sync::atomic::Ordering::SeqCst));
        let mut stale_effect = false;
        assert!(sender.with_source(|_| stale_effect = true).is_err());
        assert!(!stale_effect);
        assert_eq!(agent.inbox().sender("root").source().is_ok(), replace);
    }
}

struct SourceLifecycleGate {
    entered: std::sync::mpsc::Sender<OutcomeStatus>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Observer for SourceLifecycleGate {
    fn accepted(&self, _: Acceptance) {}
    fn finished(&self, outcome: Outcome) {
        self.entered.send(outcome.status).unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }
}

#[test]
fn real_resume_and_revocation_winners_reject_guarded_source_without_effect() {
    use crate::inbox::MessageSettlement;
    for replace in [false, true] {
        let mut agent = agent(vec![]).with_session(Box::new(Writer(Arc::new(Memory::default()))));
        let inbox = agent.inbox();
        let sender = inbox.sender("root");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        inbox
            .recipient()
            .admit(
                envelope("lifecycle-first", Kind::Request),
                Arc::new(SourceLifecycleGate {
                    entered: entered_tx,
                    release: Mutex::new(release_rx),
                }),
            )
            .unwrap();
        let changing = std::thread::spawn(move || {
            if replace {
                agent.resume(Vec::new()).unwrap();
            } else {
                agent.inbox().recipient().revoke();
            }
            agent
        });
        assert_eq!(
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            if replace {
                OutcomeStatus::Discarded
            } else {
                OutcomeStatus::Interrupted
            }
        );
        assert!(sender.source().is_err());
        let (settlement_tx, settlement_rx) = std::sync::mpsc::channel();
        inbox.observe_message_settlement(settlement_tx.clone());
        let effect = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let authorized_effect = effect.clone();
        let authorized = std::thread::spawn(move || {
            let result = sender.with_source(|_| {
                authorized_effect.store(true, std::sync::atomic::Ordering::SeqCst)
            });
            settlement_tx.send(MessageSettlement::Returned).unwrap();
            result
        });
        let reached = settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        release_tx.send(()).unwrap();
        assert!(authorized.join().unwrap().is_err());
        let agent = changing.join().unwrap();
        assert_eq!(reached, MessageSettlement::Waiting);
        assert_eq!(
            settlement_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            MessageSettlement::Acquired
        );
        assert_eq!(
            settlement_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            MessageSettlement::Returned
        );
        assert!(!effect.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(agent.inbox().sender("root").source().is_ok(), replace);
    }
}

#[test]
fn guarded_source_fences_path_changes_and_allows_unchanged_agent_inbox_reads() {
    use crate::inbox::MessageSettlement;
    let agent = agent(vec![]).with_session(Box::new(Writer(Arc::new(Memory::default()))));
    let inbox = agent.inbox();
    let sender = inbox.sender("root");
    let frozen = sender.source().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let authorized = sender.clone();
    let authorized = std::thread::spawn(move || {
        let result = authorized.with_source(|source| {
            assert_eq!(agent.inbox().recipient().identity(), &source.identity);
            entered_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_eq!(agent.inbox().recipient().identity(), &source.identity);
            source.clone()
        });
        (agent, result)
    });
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let (settlement_tx, settlement_rx) = std::sync::mpsc::channel();
    inbox.observe_message_settlement(settlement_tx.clone());
    let changed = inbox.clone();
    let changing = std::thread::spawn(move || {
        changed.set_session_path(Some("/test/changed-source.jsonl".into()));
        settlement_tx.send(MessageSettlement::Returned).unwrap();
    });
    let reached = settlement_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    release_tx.send(()).unwrap();
    let (agent, result) = authorized.join().unwrap();
    assert_eq!(result, Ok(frozen));
    changing.join().unwrap();
    assert_eq!(reached, MessageSettlement::Waiting);
    assert_eq!(
        settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        MessageSettlement::Acquired
    );
    assert_eq!(
        settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        MessageSettlement::Returned
    );
    let mut stale_effect = false;
    assert!(sender.with_source(|_| stale_effect = true).is_err());
    assert!(!stale_effect);
    assert_eq!(
        inbox.sender("root").source().unwrap().identity.session,
        Some("/test/changed-source.jsonl".into())
    );
    drop(agent);
}

struct PartialThenHeld {
    entered: Arc<tokio::sync::Notify>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Provider for PartialThenHeld {
    fn name(&self) -> &str {
        "partial-then-held"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(Response {
            items: vec![
                Item::assistant("committed partial work"),
                Item::ToolCall {
                    id: "call".into(),
                    name: "absent".into(),
                    args: "{}".into(),
                    opaque: None,
                },
            ],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn revocation_preserves_committed_partial_output_before_transport_closes() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let memory = Arc::new(Memory::default());
    let mut agent = Agent::new(
        Arc::new(PartialThenHeld {
            entered: entered.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    )
    .with_session(Box::new(Writer(memory.clone())));
    let observed = Arc::new(Observed::default());
    let recipient = agent.inbox().recipient();
    admit(&agent, "partial", Kind::Request, &observed);
    {
        let tx = crate::event::channel().0;
        let run = agent.run_pending(&tx);
        tokio::pin!(run);
        tokio::select! {
            _ = entered.notified() => {},
            result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
        }
        recipient.revoke();
        recipient.revoke();
        {
            let outcomes = observed.outcomes.lock().unwrap();
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].status, OutcomeStatus::Interrupted);
            assert!(outcomes[0].text.contains("committed partial work"));
            assert!(memory.records.lock().unwrap().iter().any(|record| {
                matches!(record, SessionRecord::Item(Item::Message {
                    role: crate::Role::Assistant, text, ..
                }) if text == "committed partial work")
            }));
        }
        tokio::select! {
            biased;
            result = &mut run => panic!("revocation stopped the agent: {result:?}"),
            _ = tokio::task::yield_now() => {},
        }
    }
    agent.interrupt("test cleanup").unwrap();
    drop(agent);
    assert_eq!(observed.outcomes.lock().unwrap().len(), 1);
}

struct BlockingPublication {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    stored: Arc<std::sync::atomic::AtomicBool>,
    inbox: Inbox,
}

impl Observer for BlockingPublication {
    fn accepted(&self, _: Acceptance) {}

    fn finished(&self, _: Outcome) {
        let _ = self.inbox.delivery();
        assert!(self.inbox.recipient().validate().is_err());
        self.entered.send(()).unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        self.stored.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn repeated_revocation_waits_for_in_progress_outcome_publication() {
    let agent = agent(vec![]);
    let recipient = agent.inbox().recipient();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let stored = Arc::new(std::sync::atomic::AtomicBool::new(false));
    recipient
        .admit(
            envelope("publication", Kind::Request),
            Arc::new(BlockingPublication {
                entered: entered_tx,
                release: Mutex::new(release_rx),
                stored: stored.clone(),
                inbox: agent.inbox(),
            }),
        )
        .unwrap();
    let first = recipient.clone();
    let first = std::thread::spawn(move || first.revoke());
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    use crate::inbox::MessageSettlement;
    let (settlement_tx, settlement_rx) = std::sync::mpsc::channel();
    agent
        .inbox()
        .observe_message_settlement(settlement_tx.clone());
    let second = std::thread::spawn(move || {
        recipient.revoke();
        settlement_tx.send(MessageSettlement::Returned).unwrap();
    });
    let reached = settlement_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(!stored.load(std::sync::atomic::Ordering::SeqCst));
    release_tx.send(()).unwrap();
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(reached, MessageSettlement::Waiting);
    assert_eq!(
        settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        MessageSettlement::Acquired,
    );
    assert!(stored.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        MessageSettlement::Returned,
    );
}

#[tokio::test]
async fn detach_withdraws_messages_and_reattach_mints_a_new_recipient() {
    let old_memory = Arc::new(Memory::default());
    let mut agent = agent(vec![Ok(vec![Item::assistant("new owner reply")])])
        .with_session(Box::new(Writer(old_memory)));
    let old = agent.inbox().recipient();
    let old_source = agent.inbox().sender("root");
    let observed = Arc::new(Observed::default());
    admit(&agent, "detached-request", Kind::Request, &observed);
    admit(&agent, "detached-note", Kind::Note, &observed);
    let writer = agent.take_session().unwrap().unwrap();
    assert!(agent.inbox().pending_users().is_empty());
    assert!(old.validate().is_err());
    assert!(old_source.source().is_err());
    assert!(!agent.run_pending(&crate::event::channel().0).await.unwrap());
    {
        let outcomes = observed.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.status == OutcomeStatus::Interrupted)
        );
    }
    let new_memory = Arc::new(Memory::default());
    agent = agent.with_session(Box::new(Writer(new_memory.clone())));
    let current = agent.inbox().recipient();
    assert!(current.validate().is_ok());
    assert!(current.identity().generation > old.identity().generation);
    assert!(old_source.source().is_err());
    admit(&agent, "attached-request", Kind::Request, &observed);
    agent.run_pending(&crate::event::channel().0).await.unwrap();
    let records = new_memory.records.lock().unwrap();
    assert!(!records.iter().any(|record| matches!(record,
        SessionRecord::Item(Item::Message { text, .. }) if text.contains("detached-"))));
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[2].status, OutcomeStatus::Completed);
    assert_eq!(outcomes[2].text, "new owner reply");
    drop(writer);
}

#[tokio::test]
async fn replacing_a_writer_fences_and_discards_its_queued_messages() {
    let mut agent = agent(vec![Ok(vec![Item::assistant("replacement answer")])])
        .with_session(Box::new(Writer(Arc::new(Memory::default()))));
    let old = agent.inbox().recipient();
    let old_source = agent.inbox().sender("root");
    assert_eq!(old.identity().generation, 0);
    let observed = Arc::new(Observed::default());
    admit(&agent, "outgoing-request", Kind::Request, &observed);
    let replacement = Arc::new(Memory::default());
    agent = agent.with_session(Box::new(Writer(replacement.clone())));
    let current = agent.inbox().recipient();
    assert!(current.identity().generation > old.identity().generation);
    assert!(current.validate().is_ok());
    assert!(old.validate().is_err());
    assert!(old_source.source().is_err());
    assert!(agent.inbox().pending_users().is_empty());
    {
        let outcomes = observed.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, OutcomeStatus::Discarded);
    }
    admit(&agent, "replacement-request", Kind::Request, &observed);
    agent.run_pending(&crate::event::channel().0).await.unwrap();
    let records = replacement.records.lock().unwrap();
    assert!(!records.iter().any(|record| matches!(record,
        SessionRecord::Item(Item::Message { text, .. }) if text.contains("outgoing-request"))));
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[1].status, OutcomeStatus::Completed);
    assert_eq!(outcomes[1].text, "replacement answer");
}

struct RejectRepair(Arc<Memory>);
impl SessionWriter for RejectRepair {
    fn path(&self) -> &Path {
        Path::new("/test/rejected-repair.jsonl")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
        anyhow::ensure!(
            !records
                .iter()
                .any(|record| matches!(record, SessionRecord::Item(Item::ToolResult { .. }))),
            "repair append refused"
        );
        self.0.records.lock().unwrap().extend_from_slice(records);
        Ok(())
    }
    fn sync(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn failed_interruption_repair_reports_failure_with_committed_partial_work() {
    let provider = crate::mock::Mock::new(serde_json::from_str(
        r#"{"steps":[{"text":"committed partial","calls":[{"id":"wait","name":"sleep","args":"{\"ms\":60000}"}]}]}"#,
    ).unwrap());
    let mut agent = Agent::new(
        Arc::new(provider),
        crate::mock::tools(),
        ToolCtx { cwd: "/".into() },
    )
    .with_session(Box::new(RejectRepair(Arc::new(Memory::default()))));
    let observed = Arc::new(Observed::default());
    admit(&agent, "failed-repair", Kind::Request, &observed);
    let (tx, mut rx) = crate::event::channel();
    {
        let run = agent.run_pending(&tx);
        tokio::pin!(run);
        loop {
            tokio::select! {
                event = rx.recv() => if matches!(event, Some(crate::Event::ToolStart { .. })) { break; },
                result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
            }
        }
    }
    assert!(agent.interrupt("stop requested").is_err());
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Failed);
    assert!(outcomes[0].text.contains("interruption repair failed"));
    assert!(outcomes[0].text.contains("committed partial"));
}

struct Classified {
    items: Vec<Item>,
}

#[async_trait]
impl Provider for Classified {
    fn name(&self) -> &str {
        "classified"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    fn is_final_message(&self, _: &str, item: &Item) -> bool {
        matches!(item, Item::Message { role: crate::Role::Assistant, text, .. } if text == "final")
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        Ok(Response {
            items: self.items.clone(),
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn provider_classification_excludes_commentary_through_named_instances() {
    for (items, expected) in [
        (vec![Item::assistant("commentary only")], "(no reply)"),
        (
            vec![
                Item::assistant("final"),
                Item::assistant("later commentary"),
            ],
            "final",
        ),
    ] {
        let provider =
            crate::provider::Instance::new("named".into(), Arc::new(Classified { items }));
        let mut agent = Agent::new(
            Arc::new(provider),
            Registry::new(),
            ToolCtx { cwd: "/".into() },
        );
        let observed = Arc::new(Observed::default());
        admit(&agent, "classified", Kind::Request, &observed);
        let (tx, mut rx) = crate::event::channel();
        agent.run_pending(&tx).await.unwrap();
        let final_responses: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                crate::Event::FinalResponse { text } => Some(text),
                _ => None,
            })
            .collect();
        let final_text = (expected != "(no reply)").then(|| expected.to_string());
        assert_eq!(final_responses, [final_text]);
        let outcomes = observed.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].status, OutcomeStatus::Completed);
        assert_eq!(outcomes[0].text, expected);
    }
}

struct ResponseCommitGate {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

struct GatedResponseWriter {
    memory: Arc<Memory>,
    gate: Option<ResponseCommitGate>,
    reject_response: bool,
}

impl SessionWriter for GatedResponseWriter {
    fn path(&self) -> &Path {
        Path::new("/test/response-commit.jsonl")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
        let response = records.iter().any(|record| {
            matches!(
                record,
                SessionRecord::Item(Item::Message {
                    role: crate::Role::Assistant,
                    ..
                })
            )
        });
        anyhow::ensure!(
            !(response && self.reject_response),
            "response append refused"
        );
        self.memory
            .records
            .lock()
            .unwrap()
            .extend_from_slice(records);
        if response && let Some(gate) = self.gate.take() {
            gate.entered.send(()).unwrap();
            gate.release
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        Ok(())
    }
    fn sync(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn revocation_waits_for_committed_response_transfer_and_retains_its_text() {
    use crate::inbox::MessageSettlement;
    let memory = Arc::new(Memory::default());
    let (committed_tx, committed_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut agent = Agent::new(
        Arc::new(PartialThenHeld {
            entered: Arc::new(tokio::sync::Notify::new()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    )
    .with_session(Box::new(GatedResponseWriter {
        memory: memory.clone(),
        gate: Some(ResponseCommitGate {
            entered: committed_tx,
            release: Mutex::new(release_rx),
        }),
        reject_response: false,
    }));
    let inbox = agent.inbox();
    let recipient = inbox.recipient();
    let observed = Arc::new(Observed::default());
    admit(&agent, "commit-race", Kind::Request, &observed);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let runner = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let tx = crate::event::channel().0;
            tokio::select! {
                result = agent.run_pending(&tx) => panic!("turn unexpectedly ended: {result:?}"),
                _ = cancel_rx => {},
            }
        });
        agent.interrupt("test cleanup after revocation").unwrap();
        agent
    });
    committed_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(
        memory
            .records
            .lock()
            .unwrap()
            .iter()
            .any(|record| matches!(record,
        SessionRecord::Item(Item::Message { role: crate::Role::Assistant, text, .. })
            if text == "committed partial work"))
    );
    assert_eq!(observed.accepted.lock().unwrap().len(), 1);
    let (settlement_tx, settlement_rx) = std::sync::mpsc::channel();
    inbox.observe_message_settlement(settlement_tx.clone());
    let revoker = std::thread::spawn(move || {
        recipient.revoke();
        settlement_tx.send(MessageSettlement::Returned).unwrap();
    });
    let reached = settlement_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    release_tx.send(()).unwrap();
    revoker.join().unwrap();
    cancel_tx.send(()).unwrap();
    drop(runner.join().unwrap());
    assert_eq!(reached, MessageSettlement::Waiting);
    assert_eq!(
        settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        MessageSettlement::Acquired
    );
    assert_eq!(
        settlement_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        MessageSettlement::Returned
    );
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Interrupted);
    assert!(outcomes[0].text.contains("committed partial work"));
}

#[tokio::test]
async fn rejected_response_commit_never_transfers_proposed_text() {
    let memory = Arc::new(Memory::default());
    let mut agent = agent(vec![Ok(vec![Item::assistant("uncommitted response text")])])
        .with_session(Box::new(GatedResponseWriter {
            memory: memory.clone(),
            gate: None,
            reject_response: true,
        }));
    let observed = Arc::new(Observed::default());
    admit(&agent, "rejected-response", Kind::Request, &observed);
    let (tx, mut rx) = crate::event::channel();
    assert!(agent.run_pending(&tx).await.is_err());
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
            event,
            crate::Event::FinalResponse { .. }
                | crate::Event::Item(Item::Message {
                    role: crate::Role::Assistant,
                    ..
                })
        ))
    );
    assert!(agent.ensure_ready_for_input().is_err());
    assert!(
        !memory.records.lock().unwrap().iter().any(|record| matches!(
            record,
            SessionRecord::Item(Item::Message {
                role: crate::Role::Assistant,
                ..
            })
        ))
    );
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Failed);
    assert!(!outcomes[0].text.contains("uncommitted response text"));
}

struct FailingTurn {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Provider for FailingTurn {
    fn name(&self) -> &str {
        "failing-turn"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        self.entered.notify_one();
        self.release.notified().await;
        anyhow::bail!("the holding turn failed")
    }
}

#[tokio::test]
async fn failed_turn_settles_held_unread_requests_but_keeps_notes_and_human_input() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut agent = Agent::new(
        Arc::new(FailingTurn {
            entered: entered.clone(),
            release: release.clone(),
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    );
    let inbox = agent.inbox();
    let recipient = inbox.recipient();
    let observed = Arc::new(Observed::default());
    inbox.push_user("unrelated current human turn");
    {
        let tx = crate::event::channel().0;
        let run = agent.run_pending(&tx);
        tokio::pin!(run);
        tokio::select! {
            _ = entered.notified() => {},
            result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
        }
        recipient
            .admit(envelope("unread-request", Kind::Request), observed.clone())
            .unwrap();
        recipient
            .admit(envelope("kept-note", Kind::Note), observed.clone())
            .unwrap();
        inbox.push_user("kept human input");
        release.notify_one();
        assert!(run.await.is_err());
    }
    assert!(observed.accepted.lock().unwrap().is_empty());
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].receipt.request_id, "unread-request");
    assert_eq!(outcomes[0].status, OutcomeStatus::Failed);
    let pending = inbox.pending_users();
    assert_eq!(pending.len(), 2);
    assert!(pending[0].contains("kept-note"));
    assert_eq!(pending[1], "kept human input");
}

struct JoiningPartial {
    calls: std::sync::atomic::AtomicUsize,
    partial_committed: tokio::sync::Notify,
    release_partial: tokio::sync::Notify,
    joining_accepted: tokio::sync::Notify,
    release_failure: tokio::sync::Notify,
}

impl JoiningPartial {
    fn missing_call(id: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: "absent".into(),
            args: "{}".into(),
            opaque: None,
        }
    }
}

#[async_trait]
impl Provider for JoiningPartial {
    fn name(&self) -> &str {
        "joining-partial"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        let items = match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => vec![
                Item::assistant("committed turn partial"),
                Self::missing_call("first-call"),
            ],
            1 => {
                self.partial_committed.notify_one();
                self.release_partial.notified().await;
                vec![Self::missing_call("joining-boundary")]
            }
            2 => {
                self.joining_accepted.notify_one();
                self.release_failure.notified().await;
                anyhow::bail!("joined turn failed")
            }
            _ => anyhow::bail!("later turn failed before any assistant output"),
        };
        Ok(Response {
            items,
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum PartialStart {
    Request,
    Human,
    Note,
}

async fn joined_partial_outcome(start: PartialStart, status: OutcomeStatus) {
    let provider = Arc::new(JoiningPartial {
        calls: std::sync::atomic::AtomicUsize::new(0),
        partial_committed: tokio::sync::Notify::new(),
        release_partial: tokio::sync::Notify::new(),
        joining_accepted: tokio::sync::Notify::new(),
        release_failure: tokio::sync::Notify::new(),
    });
    let memory = Arc::new(Memory::default());
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    )
    .with_session(Box::new(Writer(memory.clone())));
    let recipient = agent.inbox().recipient();
    let observed = Arc::new(Observed::default());
    match start {
        PartialStart::Request => {
            admit(&agent, "first", Kind::Request, &observed);
        }
        PartialStart::Human => agent.inbox().push_user("human started this turn"),
        PartialStart::Note => {
            admit(&agent, "first", Kind::Note, &observed);
        }
    }
    {
        let tx = crate::event::channel().0;
        let run = agent.run_pending(&tx);
        tokio::pin!(run);
        tokio::select! {
            _ = provider.partial_committed.notified() => {},
            result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
        }
        assert!(
            memory
                .records
                .lock()
                .unwrap()
                .iter()
                .any(|record| matches!(record,
            SessionRecord::Item(Item::Message { role: crate::Role::Assistant, text, .. })
                if text == "committed turn partial"))
        );
        recipient
            .admit(envelope("joining", Kind::Request), observed.clone())
            .unwrap();
        provider.release_partial.notify_one();
        tokio::select! {
            _ = provider.joining_accepted.notified() => {},
            result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
        }
        {
            let accepted = observed.accepted.lock().unwrap();
            let joining = accepted
                .iter()
                .find(|accepted| accepted.receipt.request_id == "joining")
                .expect("the real inbox must accept the joining request before settlement");
            let records = memory.records.lock().unwrap();
            assert!(matches!(&records[joining.record as usize],
                SessionRecord::Item(Item::Message { origin: Some(MessageOrigin::Agent), text, .. })
                    if text.contains("joining")));
            let partial = records
                .iter()
                .position(|record| {
                    matches!(record,
                SessionRecord::Item(Item::Message { role: crate::Role::Assistant, text, .. })
                    if text == "committed turn partial")
                })
                .unwrap();
            assert!(partial < joining.record as usize);
        }
        assert!(observed.outcomes.lock().unwrap().is_empty());
        if status == OutcomeStatus::Failed {
            provider.release_failure.notify_one();
            assert!(run.await.is_err());
        } else if status == OutcomeStatus::Interrupted {
            recipient.revoke();
        }
    }
    if status == OutcomeStatus::Stopped {
        agent.interrupt("joined turn stopped").unwrap();
    } else if status == OutcomeStatus::Interrupted {
        agent.interrupt("test cleanup after owner loss").unwrap();
    }
    let count = if matches!(start, PartialStart::Request) {
        2
    } else {
        1
    };
    {
        let outcomes = observed.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), count, "{start:?} {status:?}");
        assert!(
            outcomes.iter().all(|outcome| outcome.status == status
                && outcome.text.contains("committed turn partial")),
            "{start:?} {status:?}: {outcomes:?}"
        );
    }
    if status == OutcomeStatus::Interrupted {
        let records = agent.records().to_vec();
        agent.resume(records).unwrap();
    }
    admit(&agent, "later-turn", Kind::Request, &observed);
    assert!(agent.run_pending(&crate::event::channel().0).await.is_err());
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), count + 1);
    assert_eq!(outcomes[count].status, OutcomeStatus::Failed);
    assert!(!outcomes[count].text.contains("committed turn partial"));
}

#[tokio::test]
async fn joining_requests_preserve_turn_partial_for_failure_stop_and_revocation() {
    for start in [
        PartialStart::Request,
        PartialStart::Human,
        PartialStart::Note,
    ] {
        for status in [
            OutcomeStatus::Failed,
            OutcomeStatus::Stopped,
            OutcomeStatus::Interrupted,
        ] {
            joined_partial_outcome(start, status).await;
        }
    }
}

struct InputCommitWriter {
    memory: Arc<Memory>,
    gate: Option<ResponseCommitGate>,
}

impl SessionWriter for InputCommitWriter {
    fn path(&self) -> &Path {
        Path::new("/test/input-commit.jsonl")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
        self.memory
            .records
            .lock()
            .unwrap()
            .extend_from_slice(records);
        if records.iter().any(|record| {
            matches!(
                record,
                SessionRecord::Item(Item::Message {
                    role: crate::Role::User,
                    origin: Some(MessageOrigin::Agent),
                    ..
                })
            )
        }) && let Some(gate) = self.gate.take()
        {
            gate.entered.send(()).unwrap();
            gate.release
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        Ok(())
    }
    fn sync(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct InputCommitHolding {
    entered: std::sync::mpsc::Sender<()>,
}

#[async_trait]
impl Provider for InputCommitHolding {
    fn name(&self) -> &str {
        "input-commit-holding"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        self.entered.send(()).unwrap();
        std::future::pending().await
    }
}

struct BlockingAcceptance {
    entered: std::sync::mpsc::Sender<Acceptance>,
    release: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
    events: Arc<Mutex<Vec<&'static str>>>,
    observed: Arc<Observed>,
    inbox: Inbox,
}

impl Observer for BlockingAcceptance {
    fn accepted(&self, acceptance: Acceptance) {
        let _ = self.inbox.delivery();
        self.entered.send(acceptance.clone()).unwrap();
        if let Some(release) = &self.release {
            release
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        self.observed.accepted(acceptance);
        self.events.lock().unwrap().push("accepted");
    }
    fn finished(&self, outcome: Outcome) {
        let _ = self.inbox.delivery();
        self.observed.finished(outcome);
        self.events.lock().unwrap().push("finished");
    }
}

fn committed_input_revocation_ordering(acceptance_first: bool) {
    use crate::inbox::MessageSettlement;
    let memory = Arc::new(Memory::default());
    let (committed_tx, committed_rx) = std::sync::mpsc::channel();
    let (writer_release_tx, writer_release_rx) = std::sync::mpsc::channel();
    let (provider_tx, provider_rx) = std::sync::mpsc::channel();
    let mut agent = Agent::new(
        Arc::new(InputCommitHolding {
            entered: provider_tx,
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    )
    .with_session(Box::new(InputCommitWriter {
        memory: memory.clone(),
        gate: Some(ResponseCommitGate {
            entered: committed_tx,
            release: Mutex::new(writer_release_rx),
        }),
    }));
    let inbox = agent.inbox();
    let recipient = inbox.recipient();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let (accepted_release_tx, accepted_release_rx) = std::sync::mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Observed::default());
    let receipt = recipient
        .admit(
            envelope("input-commit-race", Kind::Request),
            Arc::new(BlockingAcceptance {
                entered: accepted_tx,
                release: acceptance_first.then(|| Mutex::new(accepted_release_rx)),
                events: events.clone(),
                observed: observed.clone(),
                inbox: inbox.clone(),
            }),
        )
        .unwrap();
    let input_id = inbox.delivery().inputs[0].id;
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let runner = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let tx = crate::event::channel().0;
            tokio::select! {
                result = agent.run_pending(&tx) => panic!("turn unexpectedly ended: {result:?}"),
                _ = cancel_rx => {},
            }
        });
        agent
            .interrupt("test cleanup after input revocation")
            .unwrap();
        agent
    });
    committed_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let journal_record = memory.records.lock().unwrap().iter().position(|record| matches!(record,
        SessionRecord::Item(Item::Message { role: crate::Role::User, origin: Some(MessageOrigin::Agent), text, .. })
            if text.contains("input-commit-race"))).expect("the real writer committed the request item");
    assert!(observed.accepted.lock().unwrap().is_empty());
    assert!(observed.outcomes.lock().unwrap().is_empty());
    if acceptance_first {
        writer_release_tx.send(()).unwrap();
        let acceptance = accepted_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(acceptance.receipt, receipt);
        assert_eq!(acceptance.input_id, input_id);
        assert_eq!(acceptance.record, journal_record as u64);
    }
    let (settlement_tx, settlement_rx) = std::sync::mpsc::channel();
    inbox.observe_message_settlement(settlement_tx.clone());
    let revoking = std::thread::spawn(move || {
        recipient.revoke();
        settlement_tx.send(MessageSettlement::Returned).unwrap();
    });
    let reached = settlement_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    if acceptance_first {
        accepted_release_tx.send(()).unwrap();
    } else {
        writer_release_tx.send(()).unwrap();
    }
    revoking.join().unwrap();
    provider_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    cancel_tx.send(()).unwrap();
    drop(runner.join().unwrap());
    assert_eq!(
        reached,
        if acceptance_first {
            MessageSettlement::Waiting
        } else {
            MessageSettlement::Returned
        }
    );
    if acceptance_first {
        assert_eq!(
            settlement_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            MessageSettlement::Acquired
        );
        assert_eq!(
            settlement_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            MessageSettlement::Returned
        );
        let accepted = observed.accepted.lock().unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].record, journal_record as u64);
        assert_eq!(*events.lock().unwrap(), ["accepted", "finished"]);
    } else {
        assert!(observed.accepted.lock().unwrap().is_empty());
        assert!(accepted_rx.try_recv().is_err());
        assert_eq!(*events.lock().unwrap(), ["finished"]);
    }
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].receipt, receipt);
    assert_eq!(outcomes[0].status, OutcomeStatus::Interrupted);
    assert!(inbox.is_empty());
    assert!(inbox.pending_users().is_empty());
    let delivery = inbox.delivery();
    let input = delivery
        .inputs
        .iter()
        .find(|input| input.id == input_id)
        .unwrap();
    assert_eq!(
        input.state,
        if acceptance_first {
            crate::delivery::State::Submitted
        } else {
            crate::delivery::State::Discarded
        }
    );
    assert_eq!(
        input.record,
        acceptance_first.then_some(journal_record as u64)
    );
    assert!(matches!(&memory.records.lock().unwrap()[journal_record],
        SessionRecord::Item(Item::Message { origin: Some(MessageOrigin::Agent), text, .. })
            if text.contains("input-commit-race")));
}

#[test]
fn acceptance_publication_blocks_revocation_until_the_observer_returns() {
    committed_input_revocation_ordering(true);
}

#[test]
fn revocation_before_acceptance_publication_cannot_emit_late_accepted_or_resurrect_input() {
    committed_input_revocation_ordering(false);
}

struct Gated {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Provider for Gated {
    fn name(&self) -> &str {
        "gated"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        if first {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(Response {
            items: vec![Item::assistant(if first {
                "earlier response"
            } else {
                "shared final"
            })],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn a_midturn_request_joins_the_consuming_turn_not_the_previous_final() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut agent = Agent::new(
        Arc::new(Gated {
            entered: entered.clone(),
            release: release.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    );
    let observed = Arc::new(Observed::default());
    admit(&agent, "first", Kind::Request, &observed);
    let recipient = agent.inbox().recipient();
    let tx = crate::event::channel().0;
    let run = agent.run_pending(&tx);
    tokio::pin!(run);
    tokio::select! {
        _ = entered.notified() => {},
        result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
    }
    recipient
        .admit(envelope("second", Kind::Request), observed.clone())
        .unwrap();
    assert!(observed.outcomes.lock().unwrap().is_empty());
    release.notify_one();
    run.await.unwrap();
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.text == "shared final")
    );
}

struct Checking {
    memory: Arc<Memory>,
    inbox: Inbox,
    completed: Mutex<bool>,
}

impl Observer for Checking {
    fn accepted(&self, acceptance: Acceptance) {
        let _ = self.inbox.delivery();
        assert!(matches!(
            self.memory.records.lock().unwrap()[acceptance.record as usize],
            SessionRecord::Item(Item::Message {
                origin: Some(MessageOrigin::Agent),
                ..
            })
        ));
    }

    fn finished(&self, outcome: Outcome) {
        let _ = self.inbox.delivery();
        let recipient = self.inbox.recipient();
        assert!(recipient.validate().is_ok());
        recipient
            .admit(
                envelope("observer-note", Kind::Note),
                Arc::new(Observed::default()),
            )
            .unwrap();
        assert_eq!(outcome.status, OutcomeStatus::Completed);
        assert!(self.memory.records.lock().unwrap().iter().any(|record| {
            matches!(record, SessionRecord::Item(Item::Message { role: crate::Role::Assistant, text, .. }) if text == &outcome.text)
        }));
        *self.completed.lock().unwrap() = true;
    }
}

#[tokio::test]
async fn observers_see_committed_facts_without_holding_the_inbox_lock() {
    let memory = Arc::new(Memory::default());
    let mut agent = agent(vec![Ok(vec![Item::assistant("durable final")])])
        .with_session(Box::new(Writer(memory.clone())));
    let checking = Arc::new(Checking {
        memory,
        inbox: agent.inbox(),
        completed: Mutex::new(false),
    });
    agent
        .inbox()
        .recipient()
        .admit(envelope("checked", Kind::Request), checking.clone())
        .unwrap();
    agent.run_pending(&crate::event::channel().0).await.unwrap();
    assert!(*checking.completed.lock().unwrap());
}

#[test]
fn compaction_records_cannot_rewrite_request_correlation_or_final() {
    let mut ledger = Ledger::default();
    let observed = Arc::new(Observed::default());
    let receipt = Receipt {
        request_id: "typed-id".into(),
        recipient: Inbox::new().recipient().identity().clone(),
        kind: Kind::Request,
    };
    ledger.insert(42, receipt.clone(), observed.clone());
    for notice in ledger.accept(&[42], 9) {
        notice.publish();
    }
    let final_records = [SessionRecord::Item(Item::assistant("committed answer"))];
    ledger.record(&final_records);
    ledger.response(Some("committed answer".into()));
    ledger.record(&[SessionRecord::Compacted(vec![Item::assistant(
        "rewritten summary",
    )])]);
    let (_, notices) = ledger.settle(OutcomeStatus::Completed, "", false, false);
    for notice in notices {
        notice.publish();
    }
    assert_eq!(
        observed.outcomes.lock().unwrap()[0],
        Outcome {
            receipt,
            status: OutcomeStatus::Completed,
            text: "committed answer".into(),
        }
    );
}

/// Admits a session note into the agent's own inbox while the response that
/// answers a session request is in flight, then says nothing to the note.
struct NoteDuringFirst {
    inbox: Mutex<Option<Inbox>>,
    observed: Arc<Observed>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Provider for NoteDuringFirst {
    fn name(&self) -> &str {
        "script"
    }

    fn default_model(&self) -> &str {
        "test"
    }

    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => {
                let inbox = self.inbox.lock().unwrap().clone().expect("inbox installed");
                inbox
                    .recipient()
                    .admit(envelope("note", Kind::Note), self.observed.clone())
                    .unwrap();
                Ok(Response {
                    items: vec![Item::assistant("the final answer")],
                    usage: Usage::default(),
                    ttft: None,
                })
            }
            _ => Err(crate::provider::ResponseFailure::silent(
                "completed without usable output",
                Usage::default(),
                None,
            )
            .into()),
        }
    }
}

/// #108: silence to a note that joined the turn does not erase the answer a
/// session request already has.
#[tokio::test]
async fn silence_to_a_joined_note_keeps_a_session_requests_answer() {
    let observed = Arc::new(Observed::default());
    let provider = Arc::new(NoteDuringFirst {
        inbox: Mutex::new(None),
        observed: observed.clone(),
        calls: Default::default(),
    });
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    );
    *provider.inbox.lock().unwrap() = Some(agent.inbox());
    admit(&agent, "req", Kind::Request, &observed);
    let (tx, _rx) = crate::event::channel();
    agent.run_pending(&tx).await.unwrap();
    *provider.inbox.lock().unwrap() = None;
    let outcomes = observed.outcomes.lock().unwrap().clone();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0].status, OutcomeStatus::Completed);
    assert_eq!(outcomes[0].text, "the final answer");
}

/// Admit a message while the driver's repair of a non-idle failure commits.
/// The provider's first repair is refused by preflight, leaving the driver
/// to repair the running turn. The message arrives after core's first failure
/// settlement, so the driver's repair determines its outcome.
#[tokio::test]
async fn interrupting_a_failed_turn_reports_its_requests_failed() {
    use crate::durable::{Fact, Outcome as TurnOutcome};
    use crate::plugin::{SessionCx, SessionPlugin};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct RefuseFirstEnd(Arc<AtomicBool>);
    impl SessionPlugin for RefuseFirstEnd {
        fn on_record(
            &mut self,
            record: &SessionRecord,
            _: &mut SessionCx<'_>,
        ) -> anyhow::Result<()> {
            if matches!(record, SessionRecord::Durable(Fact::TurnEnded(_)))
                && !self.0.swap(true, Ordering::SeqCst)
            {
                anyhow::bail!("first repair refused");
            }
            Ok(())
        }
    }

    struct AdmitOnEnd(Option<(Inbox, Arc<Observed>)>);
    impl SessionWriter for AdmitOnEnd {
        fn path(&self) -> &Path {
            Path::new("repairing-turn")
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
            if records.iter().any(|record| {
                matches!(
                    record,
                    SessionRecord::Durable(Fact::TurnEnded(TurnOutcome::Failed { .. }))
                )
            }) && let Some((inbox, seen)) = self.0.take()
            {
                inbox
                    .recipient()
                    .admit(envelope("during-repair", Kind::Request), seen)
                    .map_err(anyhow::Error::msg)?;
            }
            Ok(())
        }
        fn sync(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let refused = Arc::new(AtomicBool::new(false));
    let agent = agent(vec![Err(anyhow::anyhow!("provider failed"))])
        .with_plugin("repair-test", move |host| {
            host.on_record(move || RefuseFirstEnd(refused.clone()))
        })
        .unwrap();
    let observed = Arc::new(Observed::default());
    let inbox = agent.inbox();
    let agent = agent.with_session(Box::new(AdmitOnEnd(Some((
        inbox.clone(),
        observed.clone(),
    )))));
    inbox.push_user("start the turn");
    let (mut driver, run) = crate::driver::start_owned(agent);
    let task = tokio::spawn(run);
    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let crate::driver::News::Ended(ended) =
                driver.news.recv().await.expect("driver closed")
            {
                break ended;
            }
        }
    })
    .await
    .expect("turn did not end");
    assert_eq!(ended.phase, crate::state::Phase::Idle);
    assert!(ended.error.is_some());
    drop(driver);
    task.await.unwrap();
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0].status, OutcomeStatus::Failed);
    assert_eq!(outcomes[0].text, "the turn failed");
}

#[tokio::test]
async fn closing_an_active_conversation_stops_the_turn_and_closes_admission() {
    let started = Arc::new(tokio::sync::Notify::new());
    let memory = Arc::new(Memory::default());
    let mut agent = Agent::new(
        Arc::new(Script {
            steps: Mutex::default(),
            barrier: Some(started.clone()),
        }),
        Registry::new(),
        ToolCtx { cwd: "/".into() },
    )
    .with_session(Box::new(Writer(memory.clone())));
    let observed = Arc::new(Observed::default());
    admit(&agent, "read", Kind::Request, &observed);
    let recipient = agent.inbox().recipient();
    {
        let tx = crate::event::channel().0;
        let run = agent.run_pending(&tx);
        tokio::pin!(run);
        tokio::select! {
            _ = started.notified() => {},
            result = &mut run => panic!("turn unexpectedly ended: {result:?}"),
        }
    }
    assert!(agent.is_working());
    agent.close_conversation("closed").unwrap();
    assert!(memory.records.lock().unwrap().iter().any(|record| matches!(
        record,
        SessionRecord::Durable(crate::durable::Fact::TurnEnded(
            crate::durable::Outcome::Stopped
        ))
    )));
    assert!(
        recipient
            .admit(envelope("late", Kind::Request), observed.clone())
            .is_err()
    );
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Stopped);
}

#[test]
fn closing_an_idle_conversation_commits_its_repair_before_settlement() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Pause;
    impl crate::plugin::SessionPlugin for Pause {
        fn on_record(
            &mut self,
            _: &SessionRecord,
            _: &mut crate::plugin::SessionCx<'_>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }
    #[async_trait::async_trait]
    impl crate::stop::StopPolicy for Pause {
        fn enabled(&self, _: &[SessionRecord]) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn check(
            &mut self,
            _: crate::stop::StopSnapshot,
            _: &mut dyn crate::InterceptorCx,
        ) -> anyhow::Result<crate::stop::StopProposal> {
            unreachable!("idle close does not call the model")
        }
        fn pause(&self, _: &[SessionRecord], _: &str) -> anyhow::Result<Vec<crate::PluginRecord>> {
            Ok(vec![crate::PluginRecord::new(
                "repair-test",
                1,
                serde_json::json!("paused"),
            )])
        }
    }

    struct CheckWriter(Writer, Arc<Mutex<Option<Recipient>>>);
    impl SessionWriter for CheckWriter {
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
            if records
                .iter()
                .any(|record| matches!(record, SessionRecord::Plugin(_)))
            {
                anyhow::ensure!(
                    self.1.lock().unwrap().as_ref().unwrap().validate().is_ok(),
                    "admission closed before repair"
                );
            }
            self.0.append_records(records)
        }
        fn sync(&mut self) -> anyhow::Result<()> {
            self.0.sync()
        }
    }
    struct CheckOutcome(Arc<Memory>, Arc<Observed>, Arc<AtomicBool>);
    impl Observer for CheckOutcome {
        fn accepted(&self, accepted: Acceptance) {
            self.1.accepted(accepted);
        }
        fn finished(&self, outcome: Outcome) {
            let committed = self.0.records.lock().unwrap().iter().any(|record| {
                matches!(record, SessionRecord::Plugin(record) if record.payload == "paused")
            });
            self.2.store(committed, Ordering::SeqCst);
            self.1.finished(outcome);
        }
    }

    let agent = agent(vec![])
        .with_plugin("repair-test", |host| {
            host.on_record(|| Pause)?;
            host.stop_policy(Pause)
        })
        .unwrap();
    let watched_recipient = Arc::new(Mutex::new(None));
    let memory = Arc::new(Memory::default());
    let mut agent = agent.with_session(Box::new(CheckWriter(
        Writer(memory.clone()),
        watched_recipient.clone(),
    )));
    let recipient = agent.inbox().recipient();
    *watched_recipient.lock().unwrap() = Some(recipient.clone());
    let observed = Arc::new(Observed::default());
    let committed_before_outcome = Arc::new(AtomicBool::new(false));
    recipient
        .admit(
            envelope("unread", Kind::Request),
            Arc::new(CheckOutcome(
                memory,
                observed.clone(),
                committed_before_outcome.clone(),
            )),
        )
        .unwrap();
    agent.close_conversation("closed").unwrap();
    assert!(recipient.validate().is_err());
    assert!(observed.accepted.lock().unwrap().is_empty());
    assert!(
        committed_before_outcome.load(Ordering::SeqCst),
        "repair must commit before outcome publication"
    );
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Interrupted);
}

#[tokio::test]
async fn closing_an_idle_conversation_with_a_poisoned_journal_reports_failure() {
    let mut agent = agent(vec![]).with_session(Box::new(Writer(Arc::new(Memory {
        fail: true,
        ..Default::default()
    }))));
    assert!(agent.record_fact(crate::durable::Fact::Suspended).is_err());
    assert_eq!(agent.phase(), crate::state::Phase::Idle);
    let observed = Arc::new(Observed::default());
    admit(&agent, "unread", Kind::Request, &observed);
    let recipient = agent.inbox().recipient();
    assert!(agent.close_conversation("closed").is_err());
    let outcomes = observed.outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(outcomes[0].status, OutcomeStatus::Failed);
    assert!(
        recipient
            .admit(envelope("after-close", Kind::Request), observed.clone())
            .is_err()
    );
}
