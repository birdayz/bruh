use super::from_wire;
use anyhow::Result;
use async_trait::async_trait;
use bruh_agents::{Agents, Build, Create, Factory, Limits, ROOT, Unanswered};
use bruh_core::event::{Event, EventTx};
use bruh_core::provider::{Provider, Request, Response};
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::tool::ToolCtx;
use bruh_core::{Agent, Item, Registry};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

const REQUESTED_MODEL: &str = "requested-alias";
const SERVING_MODEL: &str = "gpt-5.6-sol";

struct Scripted {
    codex: crate::Codex,
    steps: Mutex<VecDeque<Step>>,
}

enum Step {
    Reply(Vec<Value>),
    Fail(&'static str),
    Blocked(oneshot::Sender<()>),
}

#[async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        crate::NAME
    }

    fn default_model(&self) -> &str {
        REQUESTED_MODEL
    }

    fn is_final_message(&self, model: &str, item: &Item) -> bool {
        self.codex.is_final_message(model, item)
    }

    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        assert_eq!(request.model, REQUESTED_MODEL);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("script exhausted");
        match step {
            Step::Reply(raw_items) => {
                let names = BTreeMap::new();
                let items = raw_items
                    .iter()
                    .filter_map(|raw| from_wire(raw, SERVING_MODEL, &names).transpose())
                    .collect::<Result<Vec<_>>>()?;
                Ok(Response {
                    items,
                    usage: Default::default(),
                    ttft: None,
                })
            }
            Step::Fail(message) => {
                let _ = tx.send(Event::TextDelta("Uncommitted failing attempt".into()));
                anyhow::bail!(message)
            }
            Step::Blocked(entered) => {
                let _ = entered.send(());
                std::future::pending().await
            }
        }
    }
}

struct Fixture(Arc<Scripted>);

#[async_trait]
impl Factory for Fixture {
    async fn build(&self, build: Build) -> Result<Agent> {
        Ok(Agent::new(
            self.0.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd,
            },
        )
        .with_system(build.preamble))
    }

    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }

    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}

struct Outcome {
    reply: Result<String, Unanswered>,
    last_reply: Option<String>,
}

async fn ask(steps: Vec<Step>) -> Outcome {
    run(steps, None).await
}

async fn run(steps: Vec<Step>, stop_after: Option<oneshot::Receiver<()>>) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(Scripted {
        codex: crate::Codex::new(),
        steps: Mutex::new(steps.into()),
    });
    let base = Registry::new();
    bruh_core::mock::register_tools(&base).unwrap();
    let agents = Agents::new(
        Arc::new(Fixture(provider.clone())),
        base.clone(),
        vec![],
        Limits::default(),
    );
    let root = Agent::new(
        provider.clone(),
        base,
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    agents.attach_root(root.inbox(), Some(&dir.path().join("root.jsonl")));
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        agents
            .create(
                ROOT,
                Create {
                    name: "helper".into(),
                    provider: None,
                    model: None,
                    effort: None,
                    cwd: dir.path().into(),
                    computer: None,
                    tools: None,
                },
            )
            .await
            .unwrap();
        let answer = agents.ask(ROOT, "helper", "question").unwrap();
        if let Some(entered) = stop_after {
            entered.await.expect("provider never reached the stop gate");
            agents.stop(Some(ROOT), "helper").unwrap();
        }
        let reply = answer.await;
        Outcome {
            reply,
            last_reply: agents.entry("helper").unwrap().last_reply,
        }
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        agents.shutdown(Duration::from_millis(100)),
    )
    .await
    .expect("test-owned agent drivers did not shut down");
    assert!(
        provider.steps.lock().unwrap().is_empty(),
        "unused script steps"
    );
    assert!(
        root.inbox().pending_users().is_empty(),
        "awaited reply was also delivered to the inbox"
    );
    outcome.expect("the awaited agent reply never arrived")
}

async fn assert_restored_reply(steps: Vec<Step>, turns: &[(Result<&str, &str>, Option<&str>)]) {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let provider = Arc::new(Scripted {
        codex: crate::Codex::new(),
        steps: Mutex::new(steps.into()),
    });
    let base = Registry::new();
    bruh_core::mock::register_tools(&base).unwrap();
    let agents = Agents::new(
        Arc::new(Fixture(provider.clone())),
        base.clone(),
        vec![],
        Limits::default(),
    );
    let root = Agent::new(
        provider.clone(),
        base.clone(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    agents.attach_root(root.inbox(), Some(&journal));
    agents
        .create(
            ROOT,
            Create {
                name: "helper".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: dir.path().into(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        for (expected, last_reply) in turns {
            let reply = agents.ask(ROOT, "helper", "question").unwrap().await;
            match expected {
                Ok(text) => assert_eq!(reply.unwrap(), *text),
                Err(text) => {
                    let error = reply.unwrap_err();
                    assert!(error.0.contains(*text), "{error}");
                }
            }
            assert_eq!(
                agents.entry("helper").unwrap().last_reply.as_deref(),
                *last_reply,
            );
        }
    })
    .await
    .expect("the awaited agent reply never arrived");
    let before = agents.entry("helper").unwrap();
    let child_journal = before.journal.clone().unwrap();
    assert!(provider.steps.lock().unwrap().is_empty());
    assert!(root.inbox().pending_users().is_empty());
    tokio::time::timeout(
        Duration::from_secs(2),
        agents.shutdown(Duration::from_millis(100)),
    )
    .await
    .expect("test-owned agent drivers did not shut down");
    drop(agents);
    drop(root);
    drop(provider);

    let saved = bruh_session_store::load(&child_journal).unwrap();
    assert!(saved.records.iter().any(|record| matches!(
        record,
        SessionRecord::Item(Item::Message {
            opaque: Some(_),
            ..
        })
    )));
    assert!(
        saved
            .records
            .iter()
            .any(|record| matches!(record, SessionRecord::Usage(_)))
    );
    let provider = Arc::new(Scripted {
        codex: crate::Codex::new(),
        steps: Mutex::new(VecDeque::new()),
    });
    let restored = Agents::new(Arc::new(Fixture(provider)), base, vec![], Limits::default());
    restored.attach_root(bruh_core::Inbox::new(), Some(&journal));
    let (names, failed) = tokio::time::timeout(Duration::from_secs(10), restored.restore())
        .await
        .expect("saved agent did not restore");
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(names, ["helper"]);
    let after = restored.entry("helper").unwrap();
    assert_eq!(after.last_reply, before.last_reply);
    assert_eq!(after.turns, before.turns);
    assert_eq!(after.model, REQUESTED_MODEL);
    assert_eq!(after.provider, before.provider);
    assert_eq!(after.journal, Some(child_journal));
    assert_eq!(after.cost.steps, before.cost.steps);
    tokio::time::timeout(
        Duration::from_secs(2),
        restored.shutdown(Duration::from_millis(100)),
    )
    .await
    .expect("restored agent drivers did not shut down");
}

fn message(phase: &str, text: &str) -> Value {
    json!({
        "type": "message", "role": "assistant", "status": "completed",
        "phase": phase,
        "content": [{"type": "output_text", "text": text}],
    })
}

fn tool_call() -> Value {
    json!({
        "type": "function_call", "call_id": "call_sleep", "name": "sleep",
        "arguments": "{\"ms\":0}", "status": "completed",
    })
}

#[tokio::test]
async fn commentary_only_is_not_an_awaited_agent_answer() {
    let outcome = ask(vec![Step::Reply(vec![message(
        "commentary",
        "Still working",
    )])])
    .await;
    assert_eq!(outcome.reply.unwrap(), "(no reply)");
    assert_eq!(outcome.last_reply, None);
}

#[tokio::test]
async fn partial_answer_only_is_not_an_awaited_agent_answer() {
    let outcome = ask(vec![Step::Reply(vec![message(
        "partial_answer",
        "Not finished",
    )])])
    .await;
    assert_eq!(outcome.reply.unwrap(), "(no reply)");
    assert_eq!(outcome.last_reply, None);
}

#[tokio::test]
async fn final_answer_is_the_exact_awaited_agent_answer() {
    let text = "  The final answer.\nSecond line.\n";
    let outcome = ask(vec![Step::Reply(vec![message("final_answer", text)])]).await;
    assert_eq!(outcome.reply.unwrap(), text);
    assert_eq!(outcome.last_reply.as_deref(), Some(text));
}

#[tokio::test]
async fn commentary_followed_by_a_blank_final_answer_has_no_reply() {
    for blank in ["", " \t\n "] {
        let outcome = ask(vec![Step::Reply(vec![
            message("commentary", "Not the answer"),
            message("final_answer", blank),
        ])])
        .await;
        assert_eq!(outcome.reply.unwrap(), "(no reply)", "blank {blank:?}");
        assert_eq!(outcome.last_reply, None, "blank {blank:?}");
    }
}

#[tokio::test]
async fn commentary_after_a_final_answer_in_the_same_response_does_not_replace_it() {
    let outcome = ask(vec![Step::Reply(vec![
        message("final_answer", "The answer"),
        message("commentary", "Trailing commentary"),
    ])])
    .await;
    assert_eq!(outcome.reply.unwrap(), "The answer");
    assert_eq!(outcome.last_reply.as_deref(), Some("The answer"));
}

#[tokio::test]
async fn final_answer_beside_a_tool_is_not_reused_after_terminal_commentary() {
    let outcome = ask(vec![
        Step::Reply(vec![
            message("final_answer", "Premature answer"),
            tool_call(),
        ]),
        Step::Reply(vec![message("commentary", "Only commentary at the end")]),
    ])
    .await;
    assert_eq!(outcome.reply.unwrap(), "(no reply)");
    assert_eq!(outcome.last_reply, None);
}

#[tokio::test]
async fn failure_after_committed_commentary_retains_it_as_partial_output() {
    let partial = "Committed commentary before the failure";
    let outcome = ask(vec![
        Step::Reply(vec![message("commentary", partial), tool_call()]),
        Step::Fail("deliberate failure"),
    ])
    .await;
    let error = outcome.reply.unwrap_err();
    assert!(error.0.starts_with("helper failed:"), "{error}");
    assert!(error.0.contains("deliberate failure"), "{error}");
    assert!(
        error
            .0
            .ends_with(&format!("Its last message before that:\n{partial}")),
        "{error}"
    );
    assert!(!error.0.contains("Uncommitted failing attempt"), "{error}");
    assert_eq!(outcome.last_reply, None);
}

#[tokio::test]
async fn stop_after_committed_commentary_retains_it_as_partial_output() {
    let partial = "Committed commentary before the stop";
    let (entered, gate) = oneshot::channel();
    let outcome = run(
        vec![
            Step::Reply(vec![message("commentary", partial), tool_call()]),
            Step::Blocked(entered),
        ],
        Some(gate),
    )
    .await;
    assert_eq!(
        outcome.reply.unwrap_err().0,
        format!("helper was stopped\n\nIts last message before that:\n{partial}"),
    );
    assert_eq!(outcome.last_reply, None);
}

#[tokio::test]
async fn restored_commentary_only_agent_has_no_last_reply() {
    assert_restored_reply(
        vec![Step::Reply(vec![message("commentary", "Still working")])],
        &[(Ok("(no reply)"), None)],
    )
    .await;
}

#[tokio::test]
async fn restored_commentary_turn_keeps_the_previous_final_reply() {
    let text = "  The previous answer.\nSecond line.\n";
    assert_restored_reply(
        vec![
            Step::Reply(vec![message("final_answer", text)]),
            Step::Reply(vec![message("commentary", "Still working")]),
        ],
        &[(Ok(text), Some(text)), (Ok("(no reply)"), Some(text))],
    )
    .await;
}

#[tokio::test]
async fn restored_blank_final_keeps_the_previous_reply() {
    for blank in ["", " \t\n "] {
        let preamble = if blank.is_empty() {
            message("commentary", "Not an answer")
        } else {
            message("final_answer", "Superseded within this response")
        };
        assert_restored_reply(
            vec![
                Step::Reply(vec![message("final_answer", "Previous answer")]),
                Step::Reply(vec![preamble, message("final_answer", blank)]),
            ],
            &[
                (Ok("Previous answer"), Some("Previous answer")),
                (Ok("(no reply)"), Some("Previous answer")),
            ],
        )
        .await;
    }
}

#[tokio::test]
async fn restored_final_beside_a_tool_is_not_reused_after_terminal_commentary() {
    for prior in [None, Some("Previous answer")] {
        let mut steps = Vec::new();
        let mut turns = Vec::new();
        if let Some(text) = prior {
            steps.push(Step::Reply(vec![message("final_answer", text)]));
            turns.push((Ok(text), prior));
        }
        steps.extend([
            Step::Reply(vec![
                message("final_answer", "Premature answer"),
                tool_call(),
            ]),
            Step::Reply(vec![message("commentary", "Only commentary at the end")]),
        ]);
        turns.push((Ok("(no reply)"), prior));
        assert_restored_reply(steps, &turns).await;
    }
}

#[tokio::test]
async fn restored_final_is_not_replaced_by_same_response_commentary() {
    let text = "The answer";
    assert_restored_reply(
        vec![Step::Reply(vec![
            message("final_answer", text),
            message("commentary", "Trailing commentary"),
        ])],
        &[(Ok(text), Some(text))],
    )
    .await;
}

#[tokio::test]
async fn restored_failure_after_partial_work_keeps_the_previous_final_reply() {
    assert_restored_reply(
        vec![
            Step::Reply(vec![message("final_answer", "Previous answer")]),
            Step::Reply(vec![
                message("final_answer", "Premature answer"),
                message("commentary", "Partial work before the failure"),
                tool_call(),
            ]),
            Step::Fail("deliberate failure"),
        ],
        &[
            (Ok("Previous answer"), Some("Previous answer")),
            (
                Err("Its last message before that:\nPartial work before the failure"),
                Some("Previous answer"),
            ),
        ],
    )
    .await;
}
