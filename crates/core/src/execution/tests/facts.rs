mod bounds;
mod fifo;

use super::*;
use crate::event::{self, EventTx};
use crate::plugin::{PluginRecord, SessionCx, SessionPlugin};
use crate::provider::{Provider, Request, Response};
use crate::session::{SessionRecord, SessionWriter};
use crate::{Agent, Item, Usage};
use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

#[derive(Default)]
struct Model {
    steps: Mutex<VecDeque<Vec<Item>>>,
    requests: Mutex<Vec<Vec<Item>>>,
}
#[async_trait]
impl Provider for Model {
    fn name(&self) -> &str {
        "fixture"
    }
    fn default_model(&self) -> &str {
        "fixture"
    }
    async fn stream(&self, req: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        self.requests.lock().unwrap().push(req.items.to_vec());
        Ok(Response {
            items: self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![Item::assistant("done")]),
            usage: Usage::default(),
            ttft: None,
        })
    }
}

type Batches = Arc<Mutex<Vec<Vec<SessionRecord>>>>;
struct Writer {
    batches: Batches,
    fail_facts: bool,
}
impl SessionWriter for Writer {
    fn sync(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn path(&self) -> &Path {
        Path::new("/fixture.jsonl")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> anyhow::Result<()> {
        // An append error is uncertain: bytes may already be durable.
        self.batches.lock().unwrap().push(records.to_vec());
        if self.fail_facts
            && records
                .iter()
                .any(|r| matches!(r, SessionRecord::Plugin(_)))
        {
            anyhow::bail!("uncertain fixture append");
        }
        Ok(())
    }
}

struct Context {
    reject: bool,
    fail_live: bool,
}
impl SessionPlugin for Context {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> anyhow::Result<()> {
        if let SessionRecord::Plugin(record) = record
            && record.plugin == "fixture"
        {
            anyhow::ensure!(!self.reject, "fixture preflight refused");
            anyhow::ensure!(!self.fail_live, "fixture live handler failed");
            cx.set_user_context([("retained".into(), record.payload.as_str().unwrap().into())])?;
        }
        Ok(())
    }
}

struct Facts {
    owner: &'static str,
    deferred: bool,
}
#[async_trait]
impl Tool for Facts {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        // What the facts retain, as a skill load says it.
        let load = crate::tool::SkillLoad {
            id: "/skills/native/SKILL.md".into(),
            name: "native".into(),
            description: String::new(),
            directory: "/skills/native".into(),
            revision: "0".repeat(64),
            bytes: 28,
            instructions: "retained native instructions".into(),
        };
        let done = Done {
            records: vec![PluginRecord::new(
                self.owner,
                1,
                json!("retained native instructions"),
            )],
            ..Done::ok("native receipt")
        }
        .with_skills(vec![load], 0);
        if self.deferred {
            ToolOut::foreground(async move { done })
        } else {
            ToolOut::Done(done)
        }
    }
}
fn spec(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        asyncness: Async::Never,
        concurrency: Concurrency::Parallel,
        doc: None,
    }
}

struct Program {
    fail: bool,
    release: Option<Arc<tokio::sync::Notify>>,
    committed: Batches,
    returned: Arc<AtomicUsize>,
}
#[async_trait]
impl Coordinator for Program {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        if let Some(release) = &self.release {
            release.notified().await;
        }
        let value = host.call("facts", json!({})).await?;
        assert_eq!(value, json!("native receipt"));
        assert!(
            self.committed
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .any(|r| matches!(r, SessionRecord::Plugin(_))),
            "guest resumed before durable acceptance"
        );
        self.returned.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            Err("guest threw after acceptance".into())
        } else {
            Ok(json!("done"))
        }
    }
}
#[async_trait]
impl Tool for Program {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

struct Fixture {
    agent: Agent,
    registry: Registry,
    model: Arc<Model>,
    batches: Batches,
    returned: Arc<AtomicUsize>,
}
fn fixture(
    fail_program: bool,
    release: Option<Arc<tokio::sync::Notify>>,
    reject: bool,
    fail_append: bool,
    fail_callback: bool,
) -> Fixture {
    let registry = Registry::new();
    let batches = Batches::default();
    let returned = Arc::new(AtomicUsize::new(0));
    let mut program_spec = spec("program");
    program_spec.asyncness = Async::Sometimes;
    registry
        .register(
            Arc::new(Program {
                fail: fail_program,
                release,
                committed: batches.clone(),
                returned: returned.clone(),
            }),
            program_spec,
        )
        .unwrap();
    let model = Arc::new(Model::default());
    let factories = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new(
        model.clone(),
        registry.clone(),
        ToolCtx { cwd: "/tmp".into() },
    )
    .with_plugin("fixture", move |host| {
        host.tool(
            Arc::new(Facts {
                owner: "fixture",
                deferred: false,
            }),
            spec("facts"),
        )?;
        host.on_record(move || Context {
            reject,
            fail_live: fail_callback && factories.fetch_add(1, Ordering::SeqCst) == 0,
        })
    })
    .unwrap()
    .with_session(Box::new(Writer {
        batches: batches.clone(),
        fail_facts: fail_append,
    }));
    Fixture {
        agent,
        registry,
        model,
        batches,
        returned,
    }
}
fn call(background: bool) -> Item {
    Item::ToolCall {
        id: "outer".into(),
        name: "program".into(),
        args: json!({"background":background}).to_string(),
        opaque: None,
    }
}
fn native_invocation(fixture: &Fixture) -> Invocation {
    let inbox = fixture.agent.inbox();
    Invocation {
        catalog: fixture.registry.snapshot(),
        generation: inbox.generation(),
        inbox,
        ..invocation(&fixture.registry)
    }
}
async fn submitted(inbox: &Inbox) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while inbox.is_empty() {
            inbox.notified().await;
        }
    })
    .await
    .expect("native facts were submitted");
}
fn assert_atomic_fact(batches: &Batches) {
    let batches = batches.lock().unwrap();
    let fact_batches: Vec<_> = batches
        .iter()
        .filter(|batch| batch.iter().any(|r| matches!(r, SessionRecord::Plugin(_))))
        .collect();
    assert_eq!(fact_batches.len(), 1);
    let batch = fact_batches[0];
    assert!(
        batch.iter().all(|r| !matches!(r, SessionRecord::Item(_))),
        "nested facts fabricated conversation items"
    );
    assert!(batch.iter().any(|r| matches!(r, SessionRecord::Execution(trace) if trace.calls.iter().any(|call| call.name == "facts" && !call.is_error && call.result.contains("native receipt")))));
}

#[tokio::test]
async fn acknowledged_facts_survive_outer_failure_and_precede_next_request() {
    let mut fixture = fixture(true, None, false, false, false);
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![call(false)]);
    let (tx, _) = event::channel();
    fixture
        .agent
        .run("use native instructions", &tx)
        .await
        .unwrap();
    assert_eq!(fixture.returned.load(Ordering::SeqCst), 1);
    assert_atomic_fact(&fixture.batches);
    let requests = fixture.model.requests.lock().unwrap();
    assert!(requests[1].iter().any(
        |item| matches!(item, Item::Message { text, .. } if text == "retained native instructions")
    ));
    assert!(requests[1].iter().any(|item| matches!(item, Item::ToolResult { is_error:true, output, .. } if output.contains("guest threw after acceptance"))));
    assert!(fixture.agent.items().iter().all(
        |item| !matches!(item, Item::Message { text, .. } if text == "retained native instructions")
    ));
}

#[tokio::test]
async fn cancelled_native_observer_cannot_discard_submitted_facts() {
    let mut fixture = fixture(false, None, false, false, false);
    let host = Arc::new(host(native_invocation(&fixture)));
    let inbox = fixture.agent.inbox();
    let worker = tokio::spawn(async move { host.call("facts", json!({})).await });
    submitted(&inbox).await;
    assert!(!worker.is_finished(), "success requires an acknowledgement");
    worker.abort();
    let _ = worker.await;
    inbox.clear_users();
    assert!(
        !inbox.is_empty(),
        "clearing user input cannot discard native facts"
    );
    fixture.agent.interrupt("cancelled outer script").unwrap();
    assert_atomic_fact(&fixture.batches);
    assert!(fixture.agent.context_items().unwrap().iter().any(
        |item| matches!(item, Item::Message { text, .. } if text == "retained native instructions")
    ));
    assert!(fixture.agent.items().is_empty());
}

/// What accepted facts did is kept by the agent's acceptance, not by the
/// caller waiting for it: a caller dropped after acceptance (a script that
/// timed out) still leaves the load for the script's result. A refusal
/// leaves nothing.
#[tokio::test]
async fn an_accepted_load_is_kept_though_its_caller_is_gone() {
    for reject in [false, true] {
        let mut fixture = fixture(false, None, reject, false, false);
        let host = Arc::new(host(native_invocation(&fixture)));
        let inbox = fixture.agent.inbox();
        let worker = tokio::spawn({
            let host = host.clone();
            async move { host.call("facts", json!({})).await }
        });
        submitted(&inbox).await;
        worker.abort();
        let _ = worker.await;
        let _ = fixture.agent.interrupt("the script timed out");
        let (kept, omitted) = host.collected.lock().unwrap().skills.take();
        let names: Vec<_> = kept.iter().map(|load| load.name.as_str()).collect();
        let expected: &[&str] = if reject { &[] } else { &["native"] };
        assert_eq!(
            (names.as_slice(), omitted),
            (expected, 0),
            "reject: {reject}"
        );
    }
}

#[tokio::test]
async fn detach_drains_facts_without_a_provider_request() {
    let mut fixture = fixture(false, None, false, false, false);
    let host = Arc::new(host(native_invocation(&fixture)));
    let inbox = fixture.agent.inbox();
    let worker = tokio::spawn(async move { host.call("facts", json!({})).await });
    submitted(&inbox).await;
    assert!(fixture.agent.take_session().unwrap().is_some());
    assert_eq!(worker.await.unwrap().unwrap(), json!("native receipt"));
    assert_atomic_fact(&fixture.batches);
    assert!(fixture.model.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn background_execution_can_settle_while_the_agent_is_idle() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut fixture = fixture(false, Some(release.clone()), false, false, false);
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![call(true)]);
    let (tx, _) = event::channel();
    fixture
        .agent
        .run("start background work", &tx)
        .await
        .unwrap();
    assert_eq!(fixture.returned.load(Ordering::SeqCst), 0);
    let inbox = fixture.agent.inbox();
    release.notify_one();
    submitted(&inbox).await;
    fixture.agent.run_pending(&tx).await.unwrap();
    assert_atomic_fact(&fixture.batches);
    tokio::time::timeout(Duration::from_secs(3), async {
        while fixture.returned.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejected_facts_fail_the_guest_without_claiming_acceptance() {
    let mut fixture = fixture(false, None, true, false, false);
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![call(false)]);
    let (tx, _) = event::channel();
    fixture.agent.run("try native facts", &tx).await.unwrap();
    assert_eq!(fixture.returned.load(Ordering::SeqCst), 0);
    assert!(
        !fixture
            .agent
            .records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Plugin(_)))
    );
    assert!(fixture.agent.items().iter().any(|item| matches!(item, Item::ToolResult { is_error:true, output, .. } if output.contains("fixture preflight refused"))));
}

#[tokio::test]
async fn uncertain_append_and_live_handler_failure_are_fatal_not_guest_success() {
    for callback in [false, true] {
        let mut fixture = fixture(false, None, false, !callback, callback);
        fixture
            .model
            .steps
            .lock()
            .unwrap()
            .push_back(vec![call(false)]);
        let (tx, _) = event::channel();
        let error = fixture
            .agent
            .run("try native facts", &tx)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(if callback {
            "fixture live handler failed"
        } else {
            "uncertain fixture append"
        }));
        assert_eq!(fixture.returned.load(Ordering::SeqCst), 0);
        assert!(fixture.agent.ensure_ready_for_input().is_err());
        assert_atomic_fact(&fixture.batches);
    }
}

#[tokio::test]
async fn unowned_foreign_and_async_results_cannot_submit_native_facts() {
    for mode in ["unowned", "foreign", "async", "deferred"] {
        let mut fixture = fixture(false, None, false, false, false);
        let (owner, expected) = match mode {
            "unowned" => ("fixture", "tool is not registered to emit plugin records"),
            "foreign" => (
                "foreign",
                "plugin `other` cannot write records for `foreign`",
            ),
            "async" => (
                "other",
                "plugin facts require a successful immediate tool result",
            ),
            "deferred" => ("other", "deferred results cannot append plugin records"),
            _ => unreachable!(),
        };
        let tool = Arc::new(Facts {
            owner,
            deferred: mode == "deferred",
        });
        if mode == "unowned" {
            fixture.registry.register(tool, spec("bad")).unwrap();
        } else {
            fixture.agent = fixture
                .agent
                .with_plugin("other", move |host| {
                    let mut definition = spec("bad");
                    if mode == "async" {
                        definition.asyncness = Async::Sometimes;
                    }
                    host.tool(tool, definition)
                })
                .unwrap();
        }
        let host = host(native_invocation(&fixture));
        let error = tokio::time::timeout(Duration::from_secs(3), host.call("bad", json!({})))
            .await
            .expect("unauthorized native facts must be rejected before settlement")
            .unwrap_err();
        assert_eq!(error, expected, "{mode}");
        assert!(fixture.agent.inbox().is_empty());
        assert!(
            !fixture
                .agent
                .records()
                .iter()
                .any(|r| matches!(r, SessionRecord::Plugin(_)))
        );
    }
}

/// A tool whose declared output its result breaks: the facts it proposed are
/// refused, and so is the load they would have made. A coordinator's result
/// proposes no facts: its settled loads stay.
struct Integer;
#[async_trait]
impl Tool for Integer {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
    fn output_schema(&self) -> Option<Value> {
        Some(json!({"type": "integer"}))
    }
}

#[test]
fn invalid_output_drops_the_load_its_refused_facts_proposed() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Integer), spec("integer"))
        .unwrap();
    let load = crate::tool::SkillLoad {
        id: "/skills/native/SKILL.md".into(),
        name: "native".into(),
        description: String::new(),
        directory: "/skills/native".into(),
        revision: "0".repeat(64),
        bytes: 3,
        instructions: "abc".into(),
    };
    let done = Done {
        records: vec![PluginRecord::new("fixture", 1, json!("abc"))],
        ..Done::ok("not an integer")
    }
    .with_skills(vec![load.clone()], 1);
    let done = validate_done(done, &registry.snapshot(), "integer");
    assert!(done.is_error && done.records.is_empty());
    assert!(done.skills().is_empty() && done.skills_omitted() == 0);
    let done = validate_done(
        Done::ok("not an integer").with_skills(vec![load], 0),
        &registry.snapshot(),
        "integer",
    );
    assert!(done.is_error);
    assert_eq!(done.skills().len(), 1);
}
