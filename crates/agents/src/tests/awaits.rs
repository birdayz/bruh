//! Awaiting answers: one delivery, failure rejects, ownership.
use super::*;
use bruh_core::event::EventTx;
use bruh_core::provider::{Request as ModelRequest, Response};
use bruh_core::tool::Exposure;
use std::collections::BTreeMap;
use std::sync::Mutex;
use tokio::sync::{Semaphore, mpsc};

/// The scripted provider, except that each round trip of a gated agent waits
/// for the test to open it, and every round trip says whose it is first.
pub(super) struct Gated {
    mock: Arc<Mock>,
    gates: Mutex<BTreeMap<String, Arc<Semaphore>>>,
    entered: mpsc::UnboundedSender<String>,
}

impl Gated {
    pub(super) fn new(
        steps: serde_json::Value,
        gated: &[&str],
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
        let (entered, rx) = mpsc::unbounded_channel();
        let gates = gated
            .iter()
            .map(|name| (name.to_string(), Arc::new(Semaphore::new(0))))
            .collect();
        (
            Arc::new(Gated {
                mock: script(steps),
                gates: Mutex::new(gates),
                entered,
            }),
            rx,
        )
    }

    /// Let `name`'s next round trip through.
    pub(super) fn open(&self, name: &str) {
        self.gates.lock().unwrap()[name].add_permits(1);
    }
}

fn agent_of(system: &str) -> String {
    system
        .split("You are the agent `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
        .unwrap_or(ROOT)
        .to_string()
}

#[async_trait]
impl bruh_core::Provider for Gated {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(&self, request: ModelRequest<'_>, tx: &EventTx) -> Result<Response> {
        let who = agent_of(request.system);
        let _ = self.entered.send(who.clone());
        let gate = self.gates.lock().unwrap().get(&who).cloned();
        if let Some(gate) = gate {
            gate.acquire().await.unwrap().forget();
        }
        self.mock.stream(request, tx).await
    }
}

/// Wait until `name` has started a round trip.
pub(super) async fn entered(rx: &mut mpsc::UnboundedReceiver<String>, name: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while rx.recv().await.expect("provider alive") != name {}
    })
    .await
    .unwrap_or_else(|_| panic!("{name} never started a round trip"));
}

fn replies(s: &Session) -> Vec<String> {
    s.root.inbox().pending_users()
}

async fn answer(answer: Answer) -> Result<String, Unanswered> {
    tokio::time::timeout(Duration::from_secs(10), answer)
        .await
        .expect("the answer never came")
}

#[tokio::test]
async fn an_awaited_answer_resolves_once_and_never_reaches_the_inbox() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([{ "agent": "helper", "text": "the answer" }]),
        &[],
    );
    let s = session(provider);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let awaited = s.agents.ask(ROOT, "helper", "question").unwrap();
    assert_eq!(awaited.agent(), "helper");
    assert_eq!(answer(awaited).await.unwrap(), "the answer");
    idle(&s.agents).await;
    assert!(replies(&s).is_empty(), "{:?}", replies(&s));
    let entry = s.agents.entry("helper").unwrap();
    assert!(entry.waiting.is_empty());
    assert_eq!(entry.last_reply.as_deref(), Some("the answer"));
}

#[tokio::test]
async fn requests_nobody_awaits_in_the_same_turn_still_get_one_inbox_reply() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([{ "agent": "helper", "text": "both done" }]),
        &[],
    );
    let s = session(provider);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    // No await between them: one turn consumes all three.
    let awaited = s.agents.ask(ROOT, "helper", "awaited").unwrap();
    s.agents.send(ROOT, "helper", "plain").unwrap();
    s.agents.send(ROOT, "helper", "plain again").unwrap();
    assert_eq!(answer(awaited).await.unwrap(), "both done");
    idle(&s.agents).await;
    assert_eq!(replies(&s), ["[reply from helper to #2, #3]\nboth done"]);
}

#[tokio::test]
async fn a_released_answer_reaches_the_inbox_once_whether_it_came_before_or_after() {
    for arrived_first in [false, true] {
        let (provider, _entered) = Gated::new(
            serde_json::json!([{ "agent": "helper", "text": "late answer" }]),
            &["helper"],
        );
        let s = session(provider.clone());
        s.agents
            .create(ROOT, create_request("helper"))
            .await
            .unwrap();
        let awaited = s.agents.ask(ROOT, "helper", "question").unwrap();
        if arrived_first {
            provider.open("helper");
            idle(&s.agents).await;
            assert!(replies(&s).is_empty(), "held, so not in the inbox yet");
            drop(awaited);
        } else {
            drop(awaited);
            provider.open("helper");
            idle(&s.agents).await;
        }
        assert_eq!(
            replies(&s),
            ["[reply from helper to #1]\nlate answer"],
            "arrived first: {arrived_first}"
        );
    }
}

#[tokio::test]
async fn a_failed_turn_rejects_with_the_reason_the_inbox_would_get() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([{ "agent": "helper", "error": "deliberate failure" }]),
        &[],
    );
    let s = session(provider);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let error = answer(s.agents.ask(ROOT, "helper", "question").unwrap())
        .await
        .unwrap_err();
    assert!(error.0.starts_with("helper failed:"), "{error}");
    assert!(error.0.contains("deliberate failure"), "{error}");
    idle(&s.agents).await;
    assert!(replies(&s).is_empty(), "{:?}", replies(&s));
}

#[tokio::test]
async fn stopping_deleting_and_ending_the_session_reject() {
    for ending in ["stop", "delete", "session"] {
        let (provider, mut entered_rx) = Gated::new(serde_json::json!([]), &["helper"]);
        let s = session(provider);
        s.agents
            .create(ROOT, create_request("helper"))
            .await
            .unwrap();
        let awaited = s.agents.ask(ROOT, "helper", "question").unwrap();
        entered(&mut entered_rx, "helper").await;
        let expected = match ending {
            "stop" => {
                s.agents.stop(Some(ROOT), "helper").unwrap();
                "helper was stopped"
            }
            "delete" => {
                s.agents.delete(Some(ROOT), "helper").unwrap();
                "helper was deleted"
            }
            _ => {
                s.agents.attach_root(Inbox::new(), None);
                "helper ended with its session before answering"
            }
        };
        let error = answer(awaited).await.unwrap_err();
        assert_eq!(error.0, expected);
        assert!(replies(&s).is_empty(), "{ending}: {:?}", replies(&s));
    }
}

#[tokio::test]
async fn only_a_descendant_can_be_asked() {
    let (provider, _entered) = Gated::new(serde_json::json!([]), &["helper"]);
    let s = session(provider);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let error = s.agents.ask("helper", ROOT, "a note").err().unwrap();
    assert!(error.to_string().contains("nothing answers"), "{error}");
    assert!(s.agents.ask(ROOT, "nobody", "hello").is_err());
    assert!(s.agents.ask(ROOT, ROOT, "hello").is_err());
    assert!(replies(&s).is_empty());
}

#[tokio::test]
async fn owned_stops_the_turn_when_dropped_but_not_once_released() {
    for (release, started) in [(false, true), (false, false), (true, true)] {
        let (provider, mut entered_rx) = Gated::new(
            serde_json::json!([{ "agent": "helper", "text": "finished" }]),
            &["helper"],
        );
        let s = session(provider.clone());
        let created = s
            .agents
            .create_with_task(ROOT, create_request("helper"), "the task")
            .await
            .unwrap();
        assert_eq!(created.agent.name, "helper");
        assert_eq!(created.owned.name(), "helper");
        // Not started: no await since the request was queued, so the turn has
        // not begun and must be stopped as it starts.
        if started {
            entered(&mut entered_rx, "helper").await;
        }
        if release {
            created.owned.release();
            provider.open("helper");
            assert_eq!(answer(created.answer).await.unwrap(), "finished");
        } else {
            drop(created.owned);
            let error = answer(created.answer).await.unwrap_err();
            assert_eq!(error.0, "helper was stopped", "started: {started}");
        }
        idle(&s.agents).await;
        assert!(replies(&s).is_empty(), "{:?}", replies(&s));
        assert!(s.agents.entry("helper").is_some(), "never deleted");
    }
}

#[tokio::test]
async fn owning_an_idle_agent_and_dropping_it_leaves_its_next_turn_alone() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([{ "agent": "helper", "text": "later work" }]),
        &[],
    );
    let s = session(provider);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    drop(s.agents.own(ROOT, "helper").unwrap());
    assert!(s.agents.own("helper", ROOT).is_err());
    assert_eq!(
        answer(s.agents.ask(ROOT, "helper", "work").unwrap())
            .await
            .unwrap(),
        "later work"
    );
}

#[tokio::test]
async fn script_operations_need_a_coordinator_and_are_never_copied_from_the_creator() {
    let base = Registry::new();
    let script_tool = Arc::new(bruh_script::TypeScriptTool::default());
    base.register(script_tool.clone(), script_tool.definition())
        .unwrap();
    let s = session_with_registry(script(serde_json::json!([])), base.clone());
    assert_eq!(
        base.snapshot().exposure("agents.ask"),
        Some(Exposure::Nested)
    );
    let spec = |tools: Option<Vec<String>>| Spec {
        name: "child".into(),
        parent: ROOT.into(),
        provider: ProviderId::default_instance("mock"),
        model: "mock".into(),
        effort: None,
        cwd: s._dir.path().to_path_buf(),
        computer: None,
        tools,
        plugin_tools: None,
        journal: None,
        deleted: false,
        created: 0,
    };
    // A child with `script` gets a pair of its own (the root's would collide).
    let child = s
        .agents
        .tools_for(&spec(None), s.agents.new_life(), &base.snapshot())
        .unwrap();
    for name in script::NAMES {
        assert_eq!(child.snapshot().exposure(name), Some(Exposure::Nested));
    }
    // One without a coordinator could never await, so it gets none.
    let narrow = s
        .agents
        .tools_for(&spec(Some(vec![])), s.agents.new_life(), &base.snapshot())
        .unwrap();
    assert!(narrow.names().is_empty());
    // Registering for the root, with no coordinator, adds nothing.
    let plain = Registry::new();
    s.agents.register_tools(&plain, ROOT).unwrap();
    assert!(plain.names().is_empty());
}

/// Records which agent each instance acts as.
struct Recording(Arc<Mutex<Vec<String>>>);

struct Whose(Caller);

#[async_trait]
impl bruh_core::Tool for Whose {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> bruh_core::tool::ToolOut {
        bruh_core::tool::ToolOut::ok(self.0.name())
    }
}

impl AgentTools for Recording {
    fn names(&self) -> Vec<String> {
        vec!["native.whose".into()]
    }
    fn tools(&self, caller: Caller) -> bruh_core::tool::ToolSet {
        self.0.lock().unwrap().push(caller.name().to_string());
        let def = bruh_core::ToolDef {
            name: "native.whose".into(),
            description: "Whose tool this is.".into(),
            parameters: serde_json::json!({"type": "object"}),
            asyncness: Default::default(),
            concurrency: Default::default(),
            doc: None,
        };
        bruh_core::tool::ToolSet::one(Arc::new(Whose(caller)), def)
    }
}

#[tokio::test]
async fn native_tools_act_as_their_own_agent_and_are_never_copied() {
    let base = Registry::new();
    let s = session_with_registry(script(serde_json::json!([])), base.clone());
    let built = Arc::new(Mutex::new(Vec::new()));
    s.agents.add_agent_tools(Arc::new(Recording(built.clone())));
    // Register theRecording tool on root now that it was added.
    let caller = crate::Caller::new(s.agents.clone(), ROOT, None);
    for tools in s.agents.shared.agent_tools.lock().unwrap().clone() {
        base.register_set(tools.tools(caller.clone()))
            .unwrap()
            .set_exposure(Exposure::Nested)
            .unwrap();
    }
    assert_eq!(
        base.snapshot().exposure("native.whose"),
        Some(Exposure::Nested)
    );
    s.agents
        .create(ROOT, create_request("child"))
        .await
        .unwrap();
    // The root's and the child's own, each from its own authority.
    assert_eq!(*built.lock().unwrap(), [ROOT, "child"]);
    let spec = Spec {
        name: "narrow".into(),
        parent: ROOT.into(),
        provider: ProviderId::default_instance("mock"),
        model: "mock".into(),
        effort: None,
        cwd: s._dir.path().to_path_buf(),
        computer: None,
        tools: Some(vec![]),
        plugin_tools: None,
        journal: None,
        deleted: false,
        created: 0,
    };
    // Without a coordinator it gets none, and never its creator's.
    let narrow = s
        .agents
        .tools_for(&spec, s.agents.new_life(), &s.agents.shared.base.snapshot())
        .unwrap();
    assert!(narrow.names().is_empty());
}

#[tokio::test]
async fn a_caller_acts_as_its_agent_and_only_while_it_lives() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            { "agent": "lead", "text": "lead's answer" },
            { "agent": "digger", "text": "dug" },
        ]),
        &[],
    );
    let s = session(provider);
    let root = s.agents.caller(ROOT);
    assert_eq!(root.name(), ROOT);
    let settings = root.settings().expect("the root has a model");
    assert_eq!(settings.provider, ProviderId::default_instance("mock"));
    let lead = root
        .create_with_task(create_request("lead"), "work")
        .await
        .unwrap();
    assert_eq!(answer(lead.answer).await.unwrap(), "lead's answer");
    lead.owned.release();
    // The lead's own authority: below it, not above.
    let as_lead = s.agents.caller("lead");
    let digger = as_lead
        .create_with_task(create_request("digger"), "dig")
        .await
        .unwrap();
    assert_eq!(answer(digger.answer).await.unwrap(), "dug");
    digger.owned.release();
    assert!(as_lead.ask(ROOT, "hello").is_err());
    assert!(as_lead.cost("digger").is_some_and(|cost| cost.steps == 1));
    assert_eq!(root.agent_names(), ["lead", "digger"]);
    assert_eq!(root.delete("lead").unwrap(), ["lead", "digger"]);
    // Gone: its authority is refused, even under a reused name.
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    let refused = as_lead.create(create_request("again")).await.unwrap_err();
    assert!(refused.to_string().contains("deleted"), "{refused}");
    assert!(replies(&s).is_empty(), "{:?}", replies(&s));
}

#[tokio::test]
async fn a_silent_child_fails_a_request_after_retries_but_answers_a_note_quietly() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            { "agent": "helper", "usage": { "input": 100, "output": 2 } },
            { "agent": "helper", "usage": { "input": 100, "output": 2 } },
            { "agent": "helper", "usage": { "input": 100, "output": 2 } },
            { "agent": "helper", "text": "initial reply" },
            { "agent": "lead", "text": "sent note" },
            { "agent": "helper", "usage": { "input": 120, "output": 2 } },
        ]),
        &[],
    );
    let s = session(provider);
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.create(ROOT, create_request("lead")).await.unwrap();

    let failed = answer(s.agents.ask(ROOT, "helper", "review this").unwrap())
        .await
        .unwrap_err();
    assert!(
        failed.to_string().contains("without usable output"),
        "{failed}"
    );
    idle(&s.agents).await;
    assert_eq!(s.agents.entry("helper").unwrap().cost.steps, 3);

    // Once helper has a real answer, a peer note answered with silence keeps
    // that last_reply intact and records no problem.
    assert_eq!(
        answer(s.agents.ask(ROOT, "helper", "say hello").unwrap())
            .await
            .unwrap(),
        "initial reply"
    );
    assert_eq!(
        answer(s.agents.ask(ROOT, "lead", "ready").unwrap())
            .await
            .unwrap(),
        "sent note"
    );
    idle(&s.agents).await;
    assert!(matches!(
        s.agents.send("lead", "helper", "FYI only").unwrap(),
        Sent::Note
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.agents.entry("helper").unwrap().cost.steps < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("helper never processed the note");
    idle(&s.agents).await;
    let helper = s.agents.entry("helper").unwrap();
    assert_eq!(helper.cost.steps, 5, "the note did not retry");
    assert_eq!(helper.last_reply.as_deref(), Some("initial reply"));
    assert_eq!(helper.state, State::Idle);
}
