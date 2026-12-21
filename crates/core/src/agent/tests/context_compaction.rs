use super::*;
use futures_util::FutureExt;
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Clone, Copy)]
enum CompactionResult {
    Checkpoint,
    Noop,
    Fail,
}

struct RecordingCompactor {
    histories: Arc<Mutex<Vec<Vec<Item>>>>,
    result: CompactionResult,
}

#[async_trait]
impl Compactor for RecordingCompactor {
    async fn compact(
        &mut self,
        history: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        self.histories.lock().unwrap().push(history.to_vec());
        match self.result {
            CompactionResult::Checkpoint => {
                let latest = crate::compaction::latest_user(history).unwrap();
                let mut replacement = vec![Item::user_from(
                    "requested checkpoint",
                    Some(crate::item::MessageOrigin::Compaction),
                )];
                replacement.extend_from_slice(&history[latest..]);
                Ok(Some(replacement))
            }
            CompactionResult::Noop => Ok(None),
            CompactionResult::Fail => anyhow::bail!("requested summary failed"),
        }
    }
}

fn fixture(provider: Arc<Script>, result: CompactionResult) -> (Agent, Arc<Mutex<Vec<Vec<Item>>>>) {
    let histories = Arc::new(Mutex::new(Vec::new()));
    let mut agent = agent(provider)
        .with_plugin("compaction", |host| {
            host.compactor_at_percent(
                RecordingCompactor {
                    histories: histories.clone(),
                    result,
                },
                100,
            )
        })
        .unwrap();
    agent.seed_history(vec![
        Item::user("old instruction"),
        Item::assistant("old answer"),
    ]);
    (agent, histories)
}

struct RequestCompaction {
    inbox: Inbox,
    receipts: Arc<Mutex<Vec<u64>>>,
    queue_intents: bool,
}

#[async_trait]
impl Tool for RequestCompaction {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        if self.queue_intents {
            self.inbox.push_user("before settings");
            self.inbox.push_action(Action::Effort(None));
            self.inbox.push_action(Action::Compact);
            self.inbox.push_user("after settings");
        }
        let generation = self.inbox.snapshot().generation;
        let first = self.inbox.request_compaction_for(generation).unwrap();
        let second = self.inbox.request_compaction_for(generation).unwrap();
        self.receipts.lock().unwrap().extend([first, second]);
        ToolOut::ok("compaction request accepted")
    }
}

struct HeldSibling(Arc<Notify>);

#[async_trait]
impl Tool for HeldSibling {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.0.notified().await;
        ToolOut::ok("sibling completed")
    }
}

fn definition(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        asyncness: Async::Never,
        concurrency: Concurrency::Parallel,
        doc: None,
    }
}

fn register_request(agent: &Agent, queue_intents: bool) -> Arc<Mutex<Vec<u64>>> {
    let receipts = Arc::new(Mutex::new(Vec::new()));
    agent
        .tools
        .register(
            Arc::new(RequestCompaction {
                inbox: agent.inbox(),
                receipts: receipts.clone(),
                queue_intents,
            }),
            definition("request_compaction"),
        )
        .unwrap();
    receipts
}

#[tokio::test]
async fn context_compaction_waits_for_all_results_and_precedes_the_next_provider_request() {
    let provider = Script::new(vec![
        vec![
            call("request", "request_compaction", "{}"),
            call("sibling", "held_sibling", "{}"),
        ],
        vec![Item::assistant("finished current loop")],
        vec![Item::assistant("answered later input")],
    ]);
    let (mut agent, histories) = fixture(provider.clone(), CompactionResult::Checkpoint);
    let receipts = register_request(&agent, true);
    let release = Arc::new(Notify::new());
    agent
        .tools
        .register(
            Arc::new(HeldSibling(release.clone())),
            definition("held_sibling"),
        )
        .unwrap();
    let inbox = agent.inbox();
    let (tx, mut rx) = crate::event::channel();
    let mut run = Box::pin(agent.run("latest instruction", &tx));
    let mut events = Vec::new();
    loop {
        tokio::select! {
            result = &mut run => panic!("sibling was not held: {result:?}"),
            event = rx.recv() => {
                let event = event.unwrap();
                let accepted = matches!(&event, Event::ToolEnd { id, .. } if id == "request");
                events.push(event);
                if accepted {
                    break;
                }
            },
        }
    }
    let ids = receipts.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
    assert!(histories.lock().unwrap().is_empty());
    assert_eq!(provider.requests(), 1);
    assert!(
        inbox
            .snapshot()
            .actions
            .iter()
            .all(|action| !action.running)
    );
    release.notify_one();
    run.await.unwrap();
    events.extend(drain(rx));

    let seen = histories.lock().unwrap();
    assert_eq!(seen.len(), 1, "duplicate requests compacted more than once");
    assert!(encode(&seen[0]).is_unchanged());
    assert!(seen[0].contains(&Item::user("latest instruction")));
    for id in ["request", "sibling"] {
        assert!(seen[0].iter().any(|item| matches!(item,
            Item::ToolResult { id: result, .. } if result == id
        )));
    }
    assert!(!seen[0].contains(&Item::user("before settings")));
    let next = provider.request(1);
    assert!(next.contains(&Item::user_from(
        "requested checkpoint",
        Some(crate::item::MessageOrigin::Compaction),
    )));
    assert!(next.contains(&Item::user("latest instruction")));
    assert!(!next.contains(&Item::user("old instruction")));
    assert!(next.contains(&Item::user("before settings")));
    assert!(!next.contains(&Item::user("after settings")));
    assert!(provider.request(2).contains(&Item::user("after settings")));
    assert_eq!(provider.requests(), 3);
    assert_eq!(*provider.efforts.lock().unwrap(), [None, None, None]);
    let finished: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::ActionFinished { action, result, .. } => {
                assert!(result.is_ok(), "{result:?}");
                Some(action.action.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(finished, [Action::Compact, Action::Effort(None)]);
    assert_eq!(
        agent
            .records()
            .iter()
            .filter(|record| matches!(record, SessionRecord::Compacted(_)))
            .count(),
        1
    );
    let history = agent.items().to_vec();
    agent.resume(agent.records().to_vec()).unwrap();
    assert_eq!(agent.items(), history);
    assert!(inbox.snapshot().actions.is_empty());
}

#[tokio::test]
async fn failed_context_compaction_reports_an_action_result_and_keeps_the_tool_loop() {
    let provider = Script::new(vec![
        vec![call("request", "request_compaction", "{}")],
        vec![Item::assistant("continued after failed compaction")],
    ]);
    let (mut agent, histories) = fixture(provider.clone(), CompactionResult::Fail);
    register_request(&agent, false);
    let (tx, rx) = crate::event::channel();
    agent.run("latest instruction", &tx).await.unwrap();
    assert_eq!(histories.lock().unwrap().len(), 1);
    assert_eq!(provider.requests(), 2);
    let next = provider.request(1);
    assert!(encode(&next).is_unchanged());
    assert!(next.contains(&Item::user("old instruction")));
    assert!(next.iter().any(|item| matches!(item,
        Item::ToolResult { id, .. } if id == "request"
    )));
    assert!(drain(rx).iter().any(|event| matches!(event,
        Event::ActionFinished { action, result: Err(error), .. }
            if action.action == Action::Compact && error.contains("requested summary failed")
    )));
    assert!(
        !agent
            .records()
            .iter()
            .any(|record| matches!(record, SessionRecord::Compacted(_)))
    );
    assert_eq!(agent.phase(), Phase::Idle);
}

#[tokio::test]
async fn idle_context_compaction_noops_and_errors_never_create_a_main_request() {
    for result in [CompactionResult::Noop, CompactionResult::Fail] {
        let provider = Script::new(vec![]);
        let (mut agent, histories) = fixture(provider.clone(), result);
        let history = agent.items().to_vec();
        let inbox = agent.inbox();
        let id = inbox
            .request_compaction_for(inbox.snapshot().generation)
            .unwrap();
        let (tx, rx) = crate::event::channel();
        assert!(!agent.run_pending(&tx).await.unwrap());
        assert_eq!(provider.requests(), 0);
        assert_eq!(histories.lock().unwrap().len(), 1);
        assert_eq!(agent.items(), history);
        assert!(inbox.is_empty());
        let events = drain(rx);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Item(_) | Event::TurnEnd))
        );
        let finished: Vec<_> = events
            .into_iter()
            .filter_map(|event| match event {
                Event::ActionFinished { action, result, .. } if action.id == id => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(finished.len(), 1);
        match result {
            CompactionResult::Noop => assert!(matches!(
                &finished[0],
                Ok(ActionOutcome::Compact(CompactionOutcome::NothingToCompact))
            )),
            CompactionResult::Fail => assert!(
                finished[0]
                    .as_ref()
                    .unwrap_err()
                    .contains("requested summary failed")
            ),
            CompactionResult::Checkpoint => unreachable!(),
        }
    }

    let provider = Script::new(vec![]);
    let mut agent = agent(provider.clone());
    let inbox = agent.inbox();
    inbox
        .request_compaction_for(inbox.snapshot().generation)
        .unwrap();
    let (tx, rx) = crate::event::channel();
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert_eq!(provider.requests(), 0);
    assert!(drain(rx).iter().any(|event| matches!(event,
        Event::ActionFinished { result: Err(error), .. } if error == "no compactor configured"
    )));
}

#[tokio::test]
async fn cancelling_context_compaction_in_a_tool_loop_settles_once_and_preserves_history() {
    let provider = Script::new(vec![vec![call("request", "request_compaction", "{}")]]);
    let release = Arc::new(Notify::new());
    let mut agent = agent(provider.clone())
        .with_plugin("compaction", |host| {
            host.compactor_at_percent(ControlledCompactor(release), 100)
        })
        .unwrap();
    agent.seed_history(vec![Item::user("old"), Item::assistant("answer")]);
    let receipts = register_request(&agent, false);
    let inbox = agent.inbox();
    let (tx, mut rx) = crate::event::channel();
    let mut run = Box::pin(agent.run("latest instruction", &tx));
    loop {
        tokio::select! {
            result = &mut run => panic!("compaction was not held: {result:?}"),
            event = rx.recv() => if matches!(event, Some(Event::ActionStarted(_))) {
                break;
            },
        }
    }
    let id = receipts.lock().unwrap()[0];
    assert_eq!(
        inbox.request_compaction_for(inbox.snapshot().generation),
        Some(id)
    );
    inbox.push_user("unstarted input");
    let later = inbox.push_action(Action::Effort(None));
    assert!(run.as_mut().now_or_never().is_none());
    drop(run);

    assert_eq!(provider.requests(), 1);
    assert_eq!(agent.phase(), Phase::AwaitingProvider);
    assert!(encode(agent.items()).is_unchanged());
    assert!(agent.items().contains(&Item::user("old")));
    assert!(agent.items().iter().any(|item| matches!(item,
        Item::ToolResult { id, .. } if id == "request"
    )));
    assert!(
        agent
            .compact(&tx)
            .await
            .unwrap_err()
            .to_string()
            .contains("while awaiting provider")
    );
    assert_eq!(inbox.pending_users(), ["unstarted input"]);
    assert_eq!(inbox.snapshot().actions[0].id, later);
    let finished: Vec<_> = drain(rx)
        .into_iter()
        .filter_map(|event| match event {
            Event::ActionFinished { action, result, .. } if action.id == id => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].as_ref().unwrap_err(), "action cancelled");
    agent.interrupt("cancelled").unwrap();
    assert_eq!(agent.phase(), Phase::Idle);
}
