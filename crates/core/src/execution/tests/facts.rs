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

/// A script that ends (as one that timed out) after its facts are appended
/// and before the agent has finished accepting them.
#[derive(Default)]
struct Pause {
    on: std::sync::atomic::AtomicBool,
    appended: tokio::sync::Notify,
    returned: (Mutex<bool>, std::sync::Condvar),
}

struct Writer {
    batches: Batches,
    fail_facts: bool,
    pause: Arc<Pause>,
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
        let facts = records
            .iter()
            .any(|r| matches!(r, SessionRecord::Plugin(_)));
        if facts && self.pause.on.load(Ordering::SeqCst) {
            self.pause.appended.notify_one();
            let (returned, ended) = &self.pause.returned;
            let (returned, _) = ended
                .wait_timeout_while(returned.lock().unwrap(), Duration::from_secs(5), |r| !*r)
                .unwrap();
            assert!(*returned, "the script did not end");
            // Let the coordinator reach its result while acceptance is held;
            // a_scripts_result_waits_for_every_answer pins that wait exactly.
            std::thread::sleep(Duration::from_millis(100));
        }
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

/// The call that waits, by the skill it names, and what releases it.
type Gate = Arc<Mutex<Option<(String, Arc<tokio::sync::Notify>)>>>;

struct Facts {
    owner: &'static str,
    deferred: bool,
    gate: Gate,
}
#[async_trait]
impl Tool for Facts {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let name = args["name"].as_str().unwrap_or("native").to_owned();
        let gate = self
            .gate
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(gated, _)| *gated == name)
            .map(|(_, release)| release.clone());
        if let Some(release) = gate {
            release.notified().await;
        }
        // What the facts retain, as a skill load says it.
        let load = crate::tool::SkillLoad {
            id: format!("/skills/{name}/SKILL.md"),
            name,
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
        parameters: json!({"type":"object","properties":{"name":{"type":"string"}},"additionalProperties":false}),
        asyncness: Async::Never,
        concurrency: Concurrency::Parallel,
    }
}

struct Program {
    fail: bool,
    release: Option<Arc<tokio::sync::Notify>>,
    committed: Batches,
    returned: Arc<AtomicUsize>,
    /// On, the program ends (as a script that timed out) once its facts are
    /// appended, before the agent accepts them.
    pause: Arc<Pause>,
}
#[async_trait]
impl Coordinator for Program {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        if let Some(release) = &self.release {
            release.notified().await;
        }
        if self.pause.on.load(Ordering::SeqCst) {
            tokio::select! {
                biased;
                _ = self.pause.appended.notified() => {
                    let (returned, ended) = &self.pause.returned;
                    *returned.lock().unwrap() = true;
                    ended.notify_all();
                    return Err("the script timed out".into());
                }
                result = host.call("facts", json!({})) => {
                    let error = result.expect_err("accepted before the script ended");
                    return Err(error);
                }
            }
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
    fn renderer(&self) -> Option<&dyn crate::tool::ToolRenderer> {
        Some(self)
    }
}
impl crate::tool::ToolRenderer for Program {
    /// What the execution loaded, as a script's card shows it.
    fn render(&self, _: &Value, done: &Done) -> Option<crate::tool::ToolPresentation> {
        (!done.skills().is_empty()).then(|| {
            crate::tool::ToolPresentation::Skills(crate::tool::SkillsPresentation {
                loads: done.skills().to_vec(),
            })
        })
    }
}

struct Fixture {
    agent: Agent,
    registry: Registry,
    model: Arc<Model>,
    batches: Batches,
    returned: Arc<AtomicUsize>,
    pause: Arc<Pause>,
    gate: Gate,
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
    let pause = Arc::new(Pause::default());
    let gate = Gate::default();
    let mut program_spec = spec("program");
    program_spec.asyncness = Async::Sometimes;
    registry
        .register(
            Arc::new(Program {
                fail: fail_program,
                release,
                committed: batches.clone(),
                returned: returned.clone(),
                pause: pause.clone(),
            }),
            program_spec,
        )
        .unwrap();
    let model = Arc::new(Model::default());
    let factories = Arc::new(AtomicUsize::new(0));
    let facts_gate = gate.clone();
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
                gate: facts_gate,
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
        pause: pause.clone(),
    }));
    Fixture {
        agent,
        registry,
        model,
        batches,
        returned,
        pause,
        gate,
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
/// caller waiting for it: a caller dropped after submitting and before
/// acceptance (a script that timed out) still leaves the load, kept
/// synchronously as the agent accepts it. A refusal leaves nothing.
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

/// A script that ends (a timeout) after its load is appended and before the
/// agent has finished accepting it: the result journaled with it (its own
/// audit, not a standalone one) has the load and that call's success together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_ending_before_acceptance_waits_for_its_load() {
    let mut fixture = fixture(false, None, false, false, false);
    fixture.pause.on.store(true, Ordering::SeqCst);
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![call(false)]);
    let (tx, _) = event::channel();
    fixture.agent.run("load and time out", &tx).await.unwrap();
    let records = fixture.agent.records();
    let at = records
        .iter()
        .position(
            |r| matches!(r, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "outer"),
        )
        .expect("the script's result");
    let SessionRecord::Item(Item::ToolResult {
        output, is_error, ..
    }) = &records[at]
    else {
        unreachable!()
    };
    assert!(
        *is_error && output.contains("the script timed out"),
        "{output}"
    );
    let audit = crate::session::result_audit(records, at).expect("the result's own audit");
    let Some(crate::tool::ToolPresentation::Skills(skills)) = &audit.presentation else {
        panic!("{:?}", audit.presentation)
    };
    let loads: Vec<_> = skills.loads.iter().map(|load| load.name.as_str()).collect();
    assert_eq!(loads, ["native"]);
    let facts = audit
        .calls
        .iter()
        .find(|call| call.name == "facts")
        .expect("the load's call");
    assert!(!facts.is_error, "{}", facts.result);
    assert!(facts.result.contains("native receipt"));
}

/// An execution's result waits for every settlement it submitted: it stays
/// pending until the last is answered, and then has each call's outcome as
/// the settlement recorded it (its caller gone, as a timed-out script's is):
/// the accepted load with its success, the refused call with its refusal.
#[tokio::test]
async fn a_scripts_result_waits_for_every_answer() {
    let fixture = fixture(false, None, false, false, false);
    let host = Arc::new(host(native_invocation(&fixture)));
    let inbox = fixture.agent.inbox();
    let submit = async |name: &'static str| {
        let call = tokio::spawn({
            let host = host.clone();
            async move { host.call("facts", json!({"name": name})).await }
        });
        let settlement = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(settlement) = inbox.take_settlement() {
                    break settlement;
                }
                inbox.notified().await;
            }
        })
        .await
        .expect("submitted");
        (call, settlement)
    };
    let (kept_call, kept) = submit("kept").await;
    let (refused_call, refused) = submit("refused").await;
    for call in [kept_call, refused_call] {
        call.abort();
        let _ = call.await;
    }
    let close = host.close_collection();
    tokio::pin!(close);
    let wait = Duration::from_millis(50);
    assert!(
        tokio::time::timeout(wait, close.as_mut()).await.is_err(),
        "closed with two answers owed"
    );
    kept.finish(Ok(()));
    assert!(
        tokio::time::timeout(wait, close.as_mut()).await.is_err(),
        "closed with an answer owed"
    );
    refused.finish(Err("refused by the fixture".into()));
    tokio::time::timeout(Duration::from_secs(3), close)
        .await
        .expect("closed once every answer was in");
    let mut collected = host.collected.lock().unwrap();
    let (loads, _) = collected.skills.take();
    let names: Vec<_> = loads.iter().map(|load| load.name.as_str()).collect();
    assert_eq!(names, ["kept"]);
    let outcomes: Vec<_> = collected
        .trace
        .iter()
        .map(|call| (call.is_error, call.result.clone()))
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert!(
        !outcomes[0].0 && outcomes[0].1.contains("native receipt"),
        "{outcomes:?}"
    );
    assert!(
        outcomes[1].0 && outcomes[1].1 == "refused by the fixture",
        "{outcomes:?}"
    );
}

/// A load whose tool returns after its execution's result is final is
/// refused: nothing would show it, so it is never submitted or committed.
#[tokio::test]
async fn a_load_after_the_result_is_final_is_refused() {
    let fixture = fixture(false, None, false, false, false);
    let release = Arc::new(tokio::sync::Notify::new());
    *fixture.gate.lock().unwrap() = Some(("late".into(), release.clone()));
    let host = Arc::new(host(native_invocation(&fixture)));
    let late = tokio::spawn({
        let host = host.clone();
        async move { host.call("facts", json!({"name":"late"})).await }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while host.collected.lock().unwrap().trace.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the call was admitted");
    host.close_collection().await;
    release.notify_one();
    let error = tokio::time::timeout(Duration::from_secs(3), late)
        .await
        .expect("a late load is answered, not left waiting")
        .unwrap()
        .unwrap_err();
    assert!(error.contains("the execution ended"), "{error}");
    let inbox = fixture.agent.inbox();
    assert!(inbox.is_empty(), "a late load was submitted");
    assert!(
        !fixture
            .agent
            .records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Plugin(_)))
    );
}

/// After a compaction a result finds its own journal record: results pair
/// from the end, as the history keeps the latest. A load summarized away has
/// no result left to decorate; the one kept after it shows only its own.
#[test]
fn a_compacted_history_pairs_each_result_with_its_own_record() {
    let load = |source: &str| {
        crate::tool::ToolPresentation::Skills(crate::tool::SkillsPresentation {
            loads: vec![crate::tool::SkillLoad {
                id: format!("{source}/SKILL.md"),
                name: "foo".into(),
                description: String::new(),
                directory: source.into(),
                revision: "0".repeat(64),
                bytes: 3,
                instructions: "abc".into(),
            }],
        })
    };
    let call = |id: &str| Item::ToolCall {
        id: id.into(),
        name: "unregistered".into(),
        args: "{}".into(),
        opaque: None,
    };
    let result = |id: &str, output: &str| Item::ToolResult {
        id: id.into(),
        output: output.into(),
        is_error: false,
        elapsed: None,
        presentation: None,
        output_kind: Default::default(),
        metadata: Default::default(),
        synthetic: None,
        images: Vec::new(),
    };
    let audit = |id: &str| {
        SessionRecord::Execution(crate::session::ExecutionTrace {
            call_id: id.into(),
            calls: Vec::new(),
            omitted: Default::default(),
            presentation: Some(load(&format!("/{id}/foo"))),
            standalone: Some(false),
        })
    };
    let records = vec![
        SessionRecord::Item(Item::user("load")),
        SessionRecord::Item(call("a")),
        SessionRecord::Item(result("a", "loaded a")),
        audit("a"),
        SessionRecord::Item(Item::assistant("loaded")),
        SessionRecord::Item(Item::user("again")),
        SessionRecord::Item(call("b")),
        SessionRecord::Item(result("b", "loaded b")),
        audit("b"),
        SessionRecord::Item(Item::assistant("loaded")),
        SessionRecord::Compacted(vec![
            Item::user("summary"),
            call("b"),
            result("b", "loaded b"),
            Item::user("later"),
        ]),
        SessionRecord::Item(call("c")),
        SessionRecord::Item(result("c", "listed")),
        SessionRecord::Item(Item::assistant("listed")),
    ];
    let mut fixture = fixture(false, None, false, false, false);
    fixture.agent.resume(records).unwrap();
    let restored: Vec<_> = fixture
        .agent
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                output,
                presentation,
                ..
            } => Some((output.as_str(), presentation.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        restored,
        [("loaded b", Some(load("/b/foo"))), ("listed", None)]
    );
}

/// Ends at once with a value and a log, as a script with no host calls.
struct Plain;
#[async_trait]
impl Coordinator for Plain {
    async fn execute(&self, _: Value, _: Arc<dyn Host>) -> Result<Value, String> {
        Ok(json!(42))
    }
}
#[async_trait]
impl Tool for Plain {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
    fn renderer(&self) -> Option<&dyn crate::tool::ToolRenderer> {
        Some(self)
    }
}
impl crate::tool::ToolRenderer for Plain {
    fn render(&self, _: &Value, _: &Done) -> Option<crate::tool::ToolPresentation> {
        let execution: crate::tool::CodeExecution = serde_json::from_value(json!({
            "language": "typescript", "source": "console.log('hi'); return 42;",
            "logs": ["hi"], "error": null, "calls": [], "value": 42,
        }))
        .unwrap();
        Some(crate::tool::ToolPresentation::CodeExecution(Box::new(
            execution,
        )))
    }
}

/// A script that made no host calls still has its report (logs, value)
/// journaled with its result, and reopened shows it.
#[tokio::test]
async fn a_script_without_host_calls_keeps_its_report_on_resume() {
    let mut fixture = fixture(false, None, false, false, false);
    let mut plain = spec("plain");
    plain.asyncness = Async::Sometimes;
    fixture.registry.register(Arc::new(Plain), plain).unwrap();
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "plain".into(),
            name: "plain".into(),
            args: "{}".into(),
            opaque: None,
        }]);
    let (tx, _) = event::channel();
    fixture.agent.run("run it", &tx).await.unwrap();
    let records = fixture.agent.records().to_vec();
    let at = records
        .iter()
        .position(
            |r| matches!(r, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "plain"),
        )
        .expect("the result");
    let audit = crate::session::result_audit(&records, at).expect("journaled with its result");
    assert_eq!(audit.standalone, Some(false));
    // As a journal reads back: a result keeps no presentation on disk.
    let records: Vec<SessionRecord> = records
        .iter()
        .map(|record| match record {
            SessionRecord::Item(item) => SessionRecord::Item(
                serde_json::from_value(serde_json::to_value(item).unwrap()).unwrap(),
            ),
            other => other.clone(),
        })
        .collect();
    assert!(!records.iter().any(|r| matches!(
        r,
        SessionRecord::Item(Item::ToolResult {
            presentation: Some(_),
            ..
        })
    )));
    let mut reopened = self::fixture(false, None, false, false, false);
    reopened.agent.resume(records).unwrap();
    let shown = reopened.agent.items().iter().find_map(|item| match item {
        Item::ToolResult {
            presentation: Some(crate::tool::ToolPresentation::CodeExecution(execution)),
            ..
        } => Some((execution.logs.clone(), execution.value.clone())),
        _ => None,
    });
    assert_eq!(shown, Some((vec!["hi".to_owned()], Some(json!(42)))));
}

/// A journal from before the standalone mark: a foreground script that made
/// no host calls had its report flushed at the next boundary, after the other
/// calls of its response. It is still that result's; a receipt's is not.
#[test]
fn a_legacy_script_report_flushed_later_is_its_results() {
    let report: crate::tool::ToolPresentation = serde_json::from_value(json!({
        "kind": "code_execution", "language": "typescript", "source": "return 42;",
        "logs": ["hi"], "error": null, "calls": [], "value": 42,
    }))
    .unwrap();
    let result = |id: &str, output: &str| {
        SessionRecord::Item(Item::ToolResult {
            id: id.into(),
            output: output.into(),
            is_error: false,
            elapsed: None,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            images: Vec::new(),
        })
    };
    let unmarked = |id: &str| {
        SessionRecord::Execution(crate::session::ExecutionTrace {
            call_id: id.into(),
            calls: Vec::new(),
            omitted: Default::default(),
            presentation: Some(report.clone()),
            standalone: None,
        })
    };
    let receipt = json!({
        "future_id": "0b6e:1", "status": "running", "reason": "background",
        "hint": "This is not the result.",
    })
    .to_string();
    let marked = |id: &str| {
        SessionRecord::Execution(crate::session::ExecutionTrace {
            call_id: id.into(),
            calls: Vec::new(),
            omitted: Default::default(),
            presentation: Some(report.clone()),
            standalone: Some(true),
        })
    };
    let repaired = SessionRecord::Item(Item::ToolResult {
        id: "r".into(),
        output: "interrupted".into(),
        is_error: true,
        elapsed: None,
        presentation: None,
        output_kind: Default::default(),
        metadata: Default::default(),
        synthetic: Some(crate::item::Synthetic::MayHaveRun),
        images: Vec::new(),
    });
    // However many records its response's other calls wrote in between.
    let mut records = vec![result("a", "hi\n42")];
    for i in 0..300 {
        records.push(result(&format!("other{i}"), "read"));
    }
    records.extend([
        unmarked("a"),
        result("bg", &receipt),
        result("c", "read"),
        unmarked("bg"),
        result("m", "read"),
        result("n", "read"),
        marked("m"),
        repaired,
        result("x", "read"),
        unmarked("r"),
    ]);
    // Reopened, the script's result shows its report.
    let mut calls = vec![SessionRecord::Item(Item::user("go"))];
    for record in &records {
        if let SessionRecord::Item(Item::ToolResult { id, .. }) = record {
            calls.push(SessionRecord::Item(Item::ToolCall {
                id: id.clone(),
                name: "unregistered".into(),
                args: "{}".into(),
                opaque: None,
            }));
        }
    }
    let mut journal = calls;
    journal.extend(records.iter().cloned());
    journal.push(SessionRecord::Item(Item::assistant("done")));
    let mut reopened = fixture(false, None, false, false, false);
    reopened.agent.resume(journal).unwrap();
    let restored = reopened.agent.items().iter().find_map(|item| match item {
        Item::ToolResult {
            id, presentation, ..
        } if id == "a" => Some(presentation.clone()),
        _ => None,
    });
    assert_eq!(restored, Some(Some(report.clone())));
    let audits = crate::session::result_audits(&records);
    let shown: Vec<_> = audits.keys().copied().collect();
    // Only the foreground script's late report: not the receipt's, not a
    // marked record after an ordinary result, not a repair's.
    assert_eq!(shown, [0]);
    assert_eq!(audits[&0].presentation, Some(report.clone()));
}

/// A tool without a renderer that sets its own report: it is bounded before
/// it is shown or journaled, so a value nested too deep for a journal line
/// becomes text.
struct Prebuilt;
#[async_trait]
impl Tool for Prebuilt {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let deep: Value =
            serde_json::from_str(&format!("{}0{}", "[".repeat(126), "]".repeat(126))).unwrap();
        let mut execution: crate::tool::CodeExecution = serde_json::from_value(json!({
            "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
        }))
        .unwrap();
        execution.value = Some(deep);
        let mut done = Done::ok("ok");
        done.presentation = Some(crate::tool::ToolPresentation::CodeExecution(Box::new(
            execution,
        )));
        ToolOut::Done(done)
    }
}

#[tokio::test]
async fn a_prebuilt_report_is_bounded_before_it_is_journaled() {
    let mut fixture = fixture(false, None, false, false, false);
    fixture
        .registry
        .register(Arc::new(Prebuilt), spec("prebuilt"))
        .unwrap();
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "p".into(),
            name: "prebuilt".into(),
            args: "{}".into(),
            opaque: None,
        }]);
    let (tx, mut events) = event::channel();
    fixture.agent.run("run it", &tx).await.unwrap();
    let records = fixture.agent.records();
    let at = records
        .iter()
        .position(|r| matches!(r, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "p"))
        .expect("the result");
    let audit = crate::session::result_audit(records, at).expect("journaled with its result");
    let Some(crate::tool::ToolPresentation::CodeExecution(execution)) = &audit.presentation else {
        panic!("{:?}", audit.presentation)
    };
    assert!(
        matches!(execution.value, Some(Value::String(_))),
        "{:?}",
        execution.value
    );
    let mut ended = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let crate::event::Event::ToolEnd {
            id, presentation, ..
        } = event
            && id == "p"
        {
            ended.push(presentation);
        }
    }
    assert_eq!(ended, std::slice::from_ref(&audit.presentation));
}

/// A tool whose declared output its result breaks: the facts it proposed are
/// refused, and so is the load they would have made.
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
    // A coordinator's result proposes no facts: its settled loads stay.
    let done = validate_done(
        Done::ok("not an integer").with_skills(vec![load], 0),
        &registry.snapshot(),
        "integer",
    );
    assert!(done.is_error);
    assert_eq!(done.skills().len(), 1);
}

/// A tool without a renderer that sets its own skills card: it is journaled
/// with its result, since nothing could rebuild it, and reopened shows it.
struct Card;
#[async_trait]
impl Tool for Card {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let mut done = Done::ok("loaded");
        done.presentation = Some(crate::tool::ToolPresentation::Skills(
            crate::tool::SkillsPresentation {
                loads: vec![crate::tool::SkillLoad {
                    id: "/skills/card/SKILL.md".into(),
                    name: "card".into(),
                    description: String::new(),
                    directory: "/skills/card".into(),
                    revision: "0".repeat(64),
                    bytes: 3,
                    instructions: "abc".into(),
                }],
            },
        ));
        ToolOut::Done(done)
    }
}

#[tokio::test]
async fn a_prebuilt_skills_card_is_kept_on_resume() {
    let mut fixture = fixture(false, None, false, false, false);
    fixture
        .registry
        .register(Arc::new(Card), spec("card"))
        .unwrap();
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "k".into(),
            name: "card".into(),
            args: "{}".into(),
            opaque: None,
        }]);
    let (tx, _) = event::channel();
    fixture.agent.run("load it", &tx).await.unwrap();
    let records: Vec<SessionRecord> = fixture
        .agent
        .records()
        .iter()
        .map(|record| match record {
            SessionRecord::Item(item) => SessionRecord::Item(
                serde_json::from_value(serde_json::to_value(item).unwrap()).unwrap(),
            ),
            other => other.clone(),
        })
        .collect();
    let mut reopened = self::fixture(false, None, false, false, false);
    reopened.agent.resume(records).unwrap();
    let shown = reopened.agent.items().iter().find_map(|item| match item {
        Item::ToolResult {
            id,
            presentation: Some(crate::tool::ToolPresentation::Skills(skills)),
            ..
        } if id == "k" => Some(skills.loads[0].name.clone()),
        _ => None,
    });
    assert_eq!(shown.as_deref(), Some("card"));
}

/// Loads are kept in the order the script made the calls, not the order the
/// agent accepted them: a first load accepted after sixteen later ones still
/// displaces the last of those.
#[tokio::test]
async fn accepted_loads_keep_admission_order() {
    let mut fixture = fixture(false, None, false, false, false);
    let release = Arc::new(tokio::sync::Notify::new());
    *fixture.gate.lock().unwrap() = Some(("first".into(), release.clone()));
    let host = Arc::new(host(native_invocation(&fixture)));
    let first = tokio::spawn({
        let host = host.clone();
        async move { host.call("facts", json!({"name":"first"})).await }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while host.collected.lock().unwrap().trace.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first call was admitted");
    // Each admitted before the next is made: their order is the host's.
    let mut later = Vec::new();
    for i in 1..=17 {
        let call = tokio::spawn({
            let host = host.clone();
            async move {
                host.call("facts", json!({"name": format!("later{i:02}")}))
                    .await
            }
        });
        later.push(call);
        tokio::time::timeout(Duration::from_secs(3), async {
            while host.collected.lock().unwrap().trace.len() <= i {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("admitted");
    }
    let inbox = fixture.agent.inbox();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !later.iter().all(|call| call.is_finished()) {
            if !inbox.is_empty() {
                fixture.agent.interrupt("accept").unwrap();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("later loads were accepted");
    assert!(!first.is_finished());
    release.notify_one();
    submitted(&inbox).await;
    fixture.agent.interrupt("accept").unwrap();
    assert_eq!(first.await.unwrap().unwrap(), json!("native receipt"));
    for call in later {
        assert_eq!(call.await.unwrap().unwrap(), json!("native receipt"));
    }
    let (kept, omitted) = host.collected.lock().unwrap().skills.take();
    let names: Vec<_> = kept.iter().map(|load| load.name.clone()).collect();
    let mut expected = vec!["first".to_owned()];
    expected.extend((1..=15).map(|i| format!("later{i:02}")));
    assert_eq!((names, omitted), (expected, 2));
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
    // Its final audit, flushed at a boundary, has the load.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            fixture.agent.interrupt("a boundary").unwrap();
            if fixture.agent.records().iter().any(|r| {
                matches!(r, SessionRecord::Execution(trace) if trace.call_id == "outer" && trace.presentation.is_some())
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the final audit was flushed");
    assert_eq!(fixture.returned.load(Ordering::SeqCst), 1);
    // Every audit the execution wrote on its own (the settlement's, the
    // final one) says so, and none is the receipt's.
    let records = fixture.agent.records();
    let audits: Vec<_> = records
        .iter()
        .filter_map(|r| match r {
            SessionRecord::Execution(trace) if trace.call_id == "outer" => Some(trace.standalone),
            _ => None,
        })
        .collect();
    assert!(
        audits.len() >= 2 && audits.iter().all(|standalone| *standalone == Some(true)),
        "{audits:?}"
    );
    let receipt = records
        .iter()
        .position(
            |r| matches!(r, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "outer"),
        )
        .expect("the receipt");
    assert!(crate::session::result_audit(records, receipt).is_none());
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
            gate: Gate::default(),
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
