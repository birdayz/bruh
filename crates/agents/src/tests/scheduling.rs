//! Inbox-driven clarification: neither participant waits on an agent task.
use super::*;
use bruh_core::provider::{Request as ModelRequest, Response};
use bruh_core::tool::{Async, Tool, ToolOut};
use std::collections::BTreeMap;
use std::sync::Mutex;

const QUESTION: &str = "Should the interface use owned or borrowed strings?\n\n\
- **Smoke:** `ActualNode22.16/safeSMOKE`\n\
- Keep  double spaces and\n  indentation.";
const DECISION: &str = "Use borrowed strings.";
const CHILD_REPLY: &str = "Implemented borrowed strings.";

struct Clarification {
    start: Notify,
    decision: Notify,
    rounds: Mutex<BTreeMap<String, usize>>,
}

fn tool_call(id: &str, args: serde_json::Value) -> Item {
    super::call(id, args)
        .as_object()
        .map(|obj| Item::ToolCall {
            id: obj["id"].as_str().unwrap().into(),
            name: obj["name"].as_str().unwrap().into(),
            args: obj["args"].as_str().unwrap().into(),
            opaque: None,
        })
        .unwrap()
}

fn messages<'a>(items: &'a [Item], prefix: &str) -> Vec<&'a str> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Message {
                text,
                origin: Some(MessageOrigin::Agent),
                ..
            } if text.starts_with(prefix) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[async_trait]
impl bruh_core::Provider for Clarification {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(&self, req: ModelRequest<'_>, _: &bruh_core::EventTx) -> Result<Response> {
        let child = req.system.contains("You are the agent `helper`");
        let who = if child { "helper" } else { ROOT };
        let round = {
            let mut rounds = self.rounds.lock().unwrap();
            let round = rounds.entry(who.into()).or_default();
            *round += 1;
            *round
        };
        let items = match (child, round) {
            (false, 1) => vec![tool_call(
                "create",
                serde_json::json!({"action":"create", "name":"helper", "task":"Implement the interface."}),
            )],
            (false, 2) => {
                assert!(req.items.iter().any(|item| matches!(item, Item::ToolResult { id, output, is_error: false, .. } if id == "create" && output.contains("queued"))));
                vec![Item::assistant(
                    "Delegated; idle until the helper writes back.",
                )]
            }
            (true, 1) => {
                self.start.notified().await;
                vec![tool_call(
                    "question",
                    serde_json::json!({"action":"send", "to":ROOT, "message":QUESTION}),
                )]
            }
            (true, 2) => {
                self.decision.notified().await;
                if messages(req.items, "[request #").len() == 3 {
                    vec![Item::assistant(CHILD_REPLY)]
                } else {
                    vec![Item::assistant("Checking the decision.")]
                }
            }
            (false, 3) => {
                assert_eq!(
                    messages(req.items, "[note from helper]"),
                    [format!("[note from helper]\n{QUESTION}")]
                );
                assert!(messages(req.items, "[reply").is_empty());
                vec![
                    tool_call(
                        "decision",
                        serde_json::json!({"action":"send", "to":"helper", "message":DECISION}),
                    ),
                    tool_call(
                        "extra",
                        serde_json::json!({"action":"send", "to":"helper", "message":"Add tests too."}),
                    ),
                ]
            }
            (false, 4) => {
                self.decision.notify_one();
                vec![Item::assistant("Decision sent.")]
            }
            (true, 3) => {
                let requests = messages(req.items, "[request #");
                assert_eq!(
                    requests.len(),
                    3,
                    "all requests consumed in one turn: {requests:?}"
                );
                assert!(requests.iter().any(|text| text.ends_with(DECISION)));
                vec![Item::assistant(CHILD_REPLY)]
            }
            (false, 5) => {
                assert_eq!(
                    messages(req.items, "[reply"),
                    [format!("[reply from helper to #1, #2, #3]\n{CHILD_REPLY}")]
                );
                vec![Item::assistant("Finished.")]
            }
            _ => panic!("unexpected {who} round {round}"),
        };
        Ok(Response {
            items,
            usage: Default::default(),
            ttft: None,
        })
    }
}

/// Bound on a whole event-driven scenario. Nothing here waits on the clock, so
/// this only turns a hang into a failure; under load the scenarios themselves
/// take seconds of wall time, which a tight bound would report as a hang.
const HANG: Duration = Duration::from_secs(60);

async fn wake(inbox: &Inbox) {
    tokio::time::timeout(HANG, async {
        loop {
            let notified = inbox.notified();
            if !inbox.is_empty() {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("inbox did not wake");
}

async fn clarification() {
    let provider = Arc::new(Clarification {
        start: Notify::new(),
        decision: Notify::new(),
        rounds: Mutex::new(BTreeMap::new()),
    });
    let mut s = session(provider.clone());
    assert_eq!(s.agents.tool(ROOT).definition().asyncness, Async::Never);
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    assert!(
        s.root.inbox().is_empty(),
        "root returned while child was still working"
    );
    provider.start.notify_one();
    wake(&s.root.inbox()).await;
    s.root.run_pending(&tx).await.unwrap();
    idle(&s.agents).await;
    // The reply can arrive during the decision's turn or after it went idle.
    if provider.rounds.lock().unwrap().get(ROOT).copied().unwrap() < 5 {
        wake(&s.root.inbox()).await;
        s.root.run_pending(&tx).await.unwrap();
    }
    assert_eq!(messages(s.root.items(), "[reply").len(), 1);
    assert!(!s.root.run_pending(&tx).await.unwrap());
    let entry = s.agents.entry("helper").unwrap();
    assert_eq!(entry.turns, 1);
    assert!(entry.waiting.is_empty());
    assert_eq!(entry.last_reply.as_deref(), Some(CHILD_REPLY));
    assert!(
        !s.root
            .items()
            .iter()
            .any(|item| matches!(item, Item::ToolCall { name, .. } if name == "tasks"))
    );
}

#[tokio::test]
async fn idle_root_answers_clarification_and_receives_one_final_reply_without_tasks() {
    tokio::time::timeout(HANG, clarification()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stress_clarification_handshakes_across_threads() {
    for _ in 0..32 {
        tokio::time::timeout(HANG, clarification()).await.unwrap();
    }
}

#[test]
fn agent_prompt_explains_idle_resumption_and_upward_synthesis() {
    let prompt = preamble("helper", ROOT);
    assert!(prompt.contains("[reply from X]`) is a result, not a request to answer X"));
    assert!(prompt.contains("end your turn after delegating"));
    assert!(
        prompt.contains(
            "your final message goes to your creator, not back to the replying descendant"
        )
    );
    assert!(prompt.contains("Replies to X with the same outcome"));
}

#[tokio::test]
async fn agent_requests_have_no_task_controls() {
    let s = session(script(serde_json::json!([])));
    let tool = s.agents.tool(ROOT);
    let definition = tool.definition();
    assert_eq!(definition.asyncness, Async::Never);
    for obsolete in ["background", "timeout_ms"] {
        assert!(definition.parameters["properties"].get(obsolete).is_none());
        let mut args = serde_json::json!({"action":"list"});
        args[obsolete] = serde_json::json!(true);
        let ToolOut::Done(done) = tool
            .run(
                args,
                &ToolCtx {
                    cwd: s._dir.path().into(),
                },
            )
            .await
        else {
            panic!("agent tools never create asynchronous operations");
        };
        assert!(
            done.is_error && done.text.contains("unknown field"),
            "{}",
            done.text
        );
    }
}

struct BackgroundOperation;
#[async_trait]
impl Tool for BackgroundOperation {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::deferred(std::future::pending())
    }
}

#[tokio::test]
async fn background_work_does_not_exclude_agent_send_list_or_stop() {
    let provider = script(serde_json::json!([
        {"calls":[{"id":"background","name":"background","args":"{}"}]},
        {"calls":[
            call("list", serde_json::json!({"action":"list"})),
            call("send", serde_json::json!({"action":"send","to":"helper","message":"work"})),
            call("stop", serde_json::json!({"action":"stop","name":"helper"}))
        ]},
        {"text":"Controls completed."},
        {"text":"Handled stop reply."},
        {"agent":"helper","delay_ms":60000,"text":"Should be stopped or deleted."}
    ]));
    let registry = Registry::new();
    registry
        .register(
            Arc::new(BackgroundOperation),
            bruh_core::ToolDef {
                name: "background".into(),
                description: "Never finishes until cancelled".into(),
                parameters: serde_json::json!({"type":"object"}),
                asyncness: Async::Always,
                concurrency: bruh_core::tool::Concurrency::Exclusive,
            },
        )
        .unwrap();
    let mut s = session_with_registry(provider, registry);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    tokio::time::timeout(HANG, s.root.run("go", &tx))
        .await
        .expect("agent controls must not wait for background execution")
        .unwrap();
    for control in ["list", "send", "stop"] {
        assert!(s.root.items().iter().any(|item| matches!(
            item,
            Item::ToolResult { id, is_error: false, .. } if id == control
        )));
    }
    assert!(s.root.items().iter().any(|item| matches!(
        item,
        Item::ToolResult { id, output, is_error: false, .. }
            if id == "stop" && output.contains("Unread requests queued after the turn was marked Running")
    )));
    tokio::time::timeout(Duration::from_secs(2), async {
        while s.root.tasks().running() > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("foreground scripts finished");
    assert_eq!(s.root.tasks().running(), 1);
    assert!(s.root.tasks().cancel(1));
    s.agents.delete(None, "helper").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_as_soon_as_running_is_visible_never_loses_the_signal() {
    for _ in 0..32 {
        let s = session(script(serde_json::json!([
            {"agent":"helper", "delay_ms":60000, "text":"should be stopped"}
        ])));
        s.agents
            .create(ROOT, create_request("helper"))
            .await
            .unwrap();
        let mut changed = s.agents.subscribe();
        s.agents.send(ROOT, "helper", "work").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if s.agents.entry("helper").unwrap().state == State::Running {
                    break;
                }
                changed.changed().await.unwrap();
            }
            s.agents.stop(Some(ROOT), "helper").unwrap();
            wake(&s.root.inbox()).await;
        })
        .await
        .expect("stop signal lost");
        assert_eq!(
            s.root.inbox().pending_users(),
            ["[reply from helper to #1]\nhelper was stopped"]
        );
        s.agents.delete(None, "helper").unwrap();
    }
}

#[tokio::test]
async fn an_old_child_tool_cannot_deliver_notes_into_a_replacement_tree() {
    let s = session(script(serde_json::json!([])));
    let old_tool = s.agents.tool("helper");
    let replacement = Inbox::new();
    s.agents.attach_root(replacement.clone(), None);
    let out = old_tool
        .run(
            serde_json::json!({"action":"send", "to":ROOT, "message":"old conversation"}),
            &ToolCtx {
                cwd: s._dir.path().into(),
            },
        )
        .await;
    let ToolOut::Done(done) = out else {
        panic!("a note cannot create an observer")
    };
    assert!(done.is_error && done.text.contains("conversation was replaced"));
    assert!(replacement.is_empty());
}
