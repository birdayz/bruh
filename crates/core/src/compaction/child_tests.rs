use super::*;
use crate::item::{MessageOrigin, Usage};
use crate::plugin::PluginInput;
use crate::provider::{Provider, Request};
use crate::{Agent, EventTx, Registry, SessionRecord, ToolCtx};
use std::sync::{Arc, Mutex as StdMutex};

#[test]
fn retention_prefers_human_input_but_falls_back_when_none_exists() {
    let agent = Item::user_from("parent's request", Some(MessageOrigin::Agent));
    let runtime = Item::user_from("runtime feedback", Some(MessageOrigin::Runtime));
    let human = Item::user("human instruction");
    assert_eq!(
        latest_user(&[human, agent.clone(), runtime.clone()]),
        Some(0)
    );
    assert_eq!(latest_user(&[agent.clone(), runtime.clone()]), Some(1));
    assert_eq!(latest_user(&[runtime, agent]), Some(1));
}

#[test]
fn current_and_legacy_checkpoints_are_never_retention_input() {
    let checkpoints = [
        Item::user_from("generated checkpoint", Some(MessageOrigin::Compaction)),
        Item::user(format!("{SUMMARY_PREFIX}old")),
        Item::user(format!("{LEGACY_SUMMARY_PREFIX}old")),
    ];
    assert_eq!(latest_user(&checkpoints), None);
    assert_eq!(compaction_boundary(&checkpoints, &Shape::default()), None);
    for input in [
        Item::user("human instruction"),
        Item::user_from("parent's request", Some(MessageOrigin::Agent)),
        Item::user_from("runtime feedback", Some(MessageOrigin::Runtime)),
    ] {
        let mut history = vec![input];
        history.extend_from_slice(&checkpoints);
        assert_eq!(latest_user(&history), Some(0));
    }
    assert_eq!(latest_user(&[Item::assistant("no input")]), None);
}

#[derive(Default)]
struct RecordingProvider {
    requests: StdMutex<Vec<Vec<Item>>>,
}

#[async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &str {
        "fixture"
    }
    fn default_model(&self) -> &str {
        "fixture-model"
    }
    async fn context_window(&self, _: &str) -> Option<u64> {
        Some(100)
    }
    async fn stream(&self, request: Request<'_>, _: &EventTx) -> Result<Response> {
        assert!(crate::encode::is_sendable(request.items));
        self.requests.lock().unwrap().push(request.items.to_vec());
        Ok(Response {
            items: vec![Item::assistant(
                if request.output.tool_choice == ToolChoice::None {
                    "checkpoint"
                } else {
                    "done"
                },
            )],
            usage: Usage {
                input: 10,
                output: 1,
                ..Default::default()
            },
            ttft: None,
        })
    }
}

fn agent(provider: Arc<RecordingProvider>, engine: Engine) -> Agent {
    Agent::new(
        provider,
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_plugin("compaction", |host| {
        install_with_config(
            host,
            Config {
                strategy: engine.into(),
                ..Default::default()
            },
        )
    })
    .unwrap()
}

fn long_tool_turn(input: Item) -> Vec<Item> {
    let mut history = vec![input];
    for step in 0..60 {
        history.extend([
            Item::Reasoning {
                text: "thinking".into(),
                opaque: None,
            },
            Item::ToolCall {
                id: step.to_string(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                id: step.to_string(),
                output: "contents".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                elapsed: None,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            },
        ]);
    }
    history
}

#[tokio::test]
async fn child_compaction_commits_and_replays_for_both_engines_and_paths() {
    for engine in [Engine::Default, Engine::Chunked] {
        for automatic in [false, true] {
            for origin in [MessageOrigin::Agent, MessageOrigin::Runtime] {
                let provider = Arc::new(RecordingProvider::default());
                let mut agent = agent(provider.clone(), engine);
                let initial = Item::user_from("parent's request", Some(origin));
                let history = long_tool_turn(initial.clone());
                let mut records: Vec<_> =
                    history.iter().cloned().map(SessionRecord::Item).collect();
                records.push(SessionRecord::Usage(
                    Usage {
                        input: 80,
                        ..Default::default()
                    }
                    .into(),
                ));
                agent.resume(records).unwrap();
                let (tx, _) = crate::event::channel();
                let retained = if automatic {
                    agent.inbox().push_plugin(PluginInput {
                        text: Some("continue the work".into()),
                        origin: Some(origin),
                        ..PluginInput::new("continue the work", Vec::new())
                    });
                    assert!(agent.run_pending(&tx).await.unwrap());
                    Item::user_from("continue the work", Some(origin))
                } else {
                    assert!(matches!(
                        agent.compact(&tx).await.unwrap(),
                        Outcome::Compacted { .. }
                    ));
                    assert!(agent.items().ends_with(&history[history.len() - 3..]));
                    initial
                };
                assert!(agent.items().contains(&retained));
                assert_eq!(agent.human_turns(), 0);
                assert!(agent.items().len() <= RECENT_ITEMS + 2);
                assert!(crate::encode::is_sendable(agent.items()));
                assert_eq!(
                    agent
                        .records()
                        .iter()
                        .filter(|record| matches!(record, SessionRecord::Compacted(_)))
                        .count(),
                    1
                );
                {
                    let requests = provider.requests.lock().unwrap();
                    assert_eq!(requests.len(), 1 + usize::from(automatic));
                    if automatic {
                        assert!(requests[1].contains(&retained));
                        assert!(requests[1].len() < history.len());
                    }
                }
                let compacted = agent.items().to_vec();
                agent.resume(agent.records().to_vec()).unwrap();
                assert_eq!(agent.items(), compacted);
                assert_eq!(agent.human_turns(), 0);
                assert_eq!(agent.compact(&tx).await.unwrap(), Outcome::NothingToCompact);
            }
        }
    }
}

#[tokio::test]
async fn child_tool_loops_can_checkpoint_repeatedly_after_resume() {
    for engine in [Engine::Default, Engine::Chunked] {
        let mut agent = agent(Arc::new(RecordingProvider::default()), engine);
        let input = Item::user_from("parent's request", Some(MessageOrigin::Agent));
        let turn = long_tool_turn(input.clone());
        let (tx, _) = crate::event::channel();
        let mut records = vec![SessionRecord::Item(input.clone())];
        for round in 0..3 {
            records.extend(turn[1..].iter().cloned().map(SessionRecord::Item));
            agent.resume(records).unwrap();
            assert!(matches!(
                agent.compact(&tx).await.unwrap(),
                Outcome::Compacted { .. }
            ));
            assert_eq!(agent.items()[1], input);
            assert!(agent.items().ends_with(&turn[turn.len() - 3..]));
            assert!(agent.items().len() <= RECENT_ITEMS + 2);
            assert_eq!(agent.human_turns(), 0);
            records = agent.records().to_vec();
            assert_eq!(
                records
                    .iter()
                    .filter(|record| matches!(record, SessionRecord::Compacted(_)))
                    .count(),
                round + 1
            );
        }
    }
}

struct Replacement(Vec<Item>);

#[async_trait]
impl Compactor for Replacement {
    async fn compact(
        &mut self,
        _: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        Ok(Some(self.0.clone()))
    }
}

#[tokio::test]
async fn compaction_commit_validates_the_fallback_input_and_newest_exchange() {
    let input = Item::user_from("parent's request", Some(MessageOrigin::Agent));
    let history = long_tool_turn(input.clone());
    let checkpoint = Item::user_from("checkpoint", Some(MessageOrigin::Compaction));
    let mut changed_input = vec![
        checkpoint.clone(),
        Item::user_from("changed request", Some(MessageOrigin::Agent)),
    ];
    changed_input.extend_from_slice(&history[history.len() - 3..]);
    for (replacement, expected) in [
        (changed_input, "latest user input"),
        (vec![checkpoint, input], "newest complete exchange"),
    ] {
        let mut agent = Agent::new(
            Arc::new(RecordingProvider::default()),
            Registry::new(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_plugin("compaction", |host| {
            host.compactor(Replacement(replacement))
        })
        .unwrap();
        agent
            .resume(history.iter().cloned().map(SessionRecord::Item).collect())
            .unwrap();
        let (tx, _) = crate::event::channel();
        assert!(
            agent
                .compact(&tx)
                .await
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert_eq!(agent.items(), history);
        assert!(
            !agent
                .records()
                .iter()
                .any(|record| matches!(record, SessionRecord::Compacted(_)))
        );
    }
}
