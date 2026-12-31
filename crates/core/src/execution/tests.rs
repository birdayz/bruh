mod computer_scope;
mod coordinator_output_tests;
mod diagnostics;
mod facts;
mod output_tests;

use super::*;
use crate::tool::{Async, Concurrency, Registry, Tool, ToolDef};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

tokio::task_local! {
    /// A call made in this scope says it arrived (`.0`), then waits for
    /// `.1` before the audit records it.
    pub(super) static BEFORE_BEGIN: Arc<(tokio::sync::Notify, tokio::sync::Notify)>;
}

struct Echo(Arc<AtomicUsize>);
#[async_trait]
impl Tool for Echo {
    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOut::ok(json!({"value":args["value"],"cwd":ctx.cwd}).to_string())
    }
}
fn definition(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"],"additionalProperties":false}),
        asyncness: Async::Never,
        concurrency: Concurrency::Parallel,
    }
}
fn invocation(registry: &Registry) -> Invocation {
    let inbox = Inbox::new();
    Invocation {
        call_id: uuid::Uuid::new_v4().to_string(),
        audit: AuditQueue::default(),
        catalog: registry.snapshot(),
        gates: Vec::new(),
        cwd: PathBuf::from("/pinned"),
        tasks: crate::task::Tasks::with_inbox(inbox.clone()),
        generation: inbox.generation(),
        inbox,
        user_request: "original authority".into(),
        extension: None,
        extension_operations: Vec::new(),
        journal: crate::process::Journal::default(),
        handoffs: None,
        progress: None,
        background: None,
        calls: Default::default(),
    }
}
fn host(invocation: Invocation) -> InvocationHost {
    InvocationHost {
        invocation,
        // No coordinator task sends on it: its nested calls stay foreground.
        handoff: tokio::sync::watch::channel(false).1,
        collected: Arc::new(Mutex::new(Collected::default())),
        scope: std::sync::OnceLock::new(),
        files: crate::fs_op::Files::default(),
        changes: Mutex::default(),
    }
}
#[tokio::test(start_paused = true)]
async fn timed_handoff_withdraws_a_switch_and_prevents_late_preflight() {
    use crate::switching::{SwitchStops, SwitchTarget};
    use std::time::Duration;

    let invocation = invocation(&Registry::new());
    let inbox = invocation.inbox.clone();
    let tasks = invocation.tasks.clone();
    let batch = crate::scheduling::Batch::new(1, inbox.clone(), tasks.clone());
    let (handoff, handed_off) = tokio::sync::watch::channel(false);
    let (release, gate) = tokio::sync::oneshot::channel();
    let (queued, ready) = tokio::sync::oneshot::channel();
    let work = CURRENT_CALL.scope(("test-call".into(), Some(handed_off)), async move {
        let queue = || {
            invocation.inbox.queue_switch_for(
                invocation.generation,
                Some("test-call".into()),
                SwitchTarget {
                    id: "s000000000001".into(),
                    path: "/sessions/target.jsonl".into(),
                    name: None,
                    provider: crate::provider::ProviderId::default_instance("mock"),
                    model: "mock-1".into(),
                    project: "/project".into(),
                },
                None,
                SwitchStops::default(),
            )
        };
        queue().unwrap();
        queued.send(()).unwrap();
        gate.await.unwrap();
        // Preflight begun in this same foreground scope cannot queue now.
        assert!(queue().unwrap_err().starts_with("background:"));
        Done::err("abort")
    });
    let out = ToolOut::coordinate(
        tokio::time::Instant::now(),
        false,
        true,
        Some(Duration::from_secs(5)),
        None,
        handoff,
        work,
    );
    let observer = tokio::spawn(async move { batch.resolve("script", "{}", out).await });
    ready.await.unwrap();
    assert!(inbox.pending_switch_summary().is_some());
    let receipt = observer.await.unwrap();
    assert!(receipt.text.contains("cancelled pending session switch"));
    assert!(inbox.take_and_seal_switch().is_none());
    release.send(()).unwrap();
    assert_eq!(tasks.wait_result(1).await.text, "abort");
    assert!(inbox.pending_switch_summary().is_none());
}

#[test]
fn only_the_runtime_can_advertise_background_execution() {
    let registry = Registry::new();
    let echo = Arc::new(Echo(Default::default()));
    let mut external = definition("external");
    external.parameters["properties"]["background"] = json!({"type":"boolean"});
    external.parameters["x-bruh-background"] = json!(true);
    registry.register(echo.clone(), external).unwrap();
    let mut job = definition("job");
    job.asyncness = Async::Sometimes;
    registry.register(echo, job).unwrap();
    let ops = host(invocation(&registry)).operations();
    let get = |name| &ops.iter().find(|op| op.name == name).unwrap().input_schema;
    assert!(get("external").get("x-bruh-background").is_none());
    assert_eq!(
        get("external")["properties"]["background"]["type"],
        "boolean"
    );
    assert_eq!(get("job")["x-bruh-background"], true);
}

#[test]
fn host_exposes_only_invocation_captured_scratch() {
    let registry = Registry::new();
    let mut invocation = invocation(&registry);
    invocation.journal = crate::process::Journal::new(Some(std::path::Path::new("/journal")))
        .with_scratchpad(Some(std::path::Path::new("/scratch/owned")));
    let host = host(invocation);
    assert_eq!(host.scratchpad(), Some(PathBuf::from("/scratch/owned")));
    assert!(crate::process::Journal::current().scratchpad().is_none());
}

async fn finish(out: ToolOut) -> Done {
    match out {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(pending) => pending.await,
    }
}
struct Program;
#[async_trait]
impl Coordinator for Program {
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        // Echo prints JSON as text; code receives it parsed.
        let first = host.call("echo", json!({"value":1})).await?;
        let second = host
            .call("echo", json!({"value":first["value"].as_i64().unwrap()+1}))
            .await?;
        if args["fail"] == true {
            return Err("guest threw".into());
        }
        Ok(json!({"answer":second["value"]}))
    }
}
#[async_trait]
impl Tool for Program {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        panic!("coordinator bypassed host")
    }
}

#[tokio::test]
async fn chained_calls_export_only_selected_result_and_keep_host_owned_trace_on_error() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count.clone())), definition("echo"))
        .unwrap();
    registry
        .register(Arc::new(Program), definition("arbitrary-name"))
        .unwrap();
    let invocation = invocation(&registry);
    let done = finish(invocation.admit("arbitrary-name", "{}", false).await).await;
    assert_eq!(
        serde_json::from_str::<Value>(&done.text).unwrap()["result"]["answer"],
        2
    );
    assert!(!done.text.contains("/pinned"));
    assert_eq!(done.execution_trace().len(), 2);
    assert!(done.execution_trace()[0].result.contains("/pinned"));
    let done = finish(
        invocation
            .admit("arbitrary-name", r#"{"fail":true}"#, false)
            .await,
    )
    .await;
    assert!(done.is_error);
    assert_eq!(done.execution_trace().len(), 2);
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn schema_unknown_recursion_and_session_change_fail_before_execution() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count.clone())), definition("echo"))
        .unwrap();
    registry
        .register(Arc::new(Program), definition("not-script"))
        .unwrap();
    let host = host(invocation(&registry));
    assert!(host.call("echo", json!({"value":"wrong"})).await.is_err());
    assert!(host.call("unknown", json!({})).await.is_err());
    assert!(host.call("not-script", json!({"value":1})).await.is_err());
    host.invocation.inbox.new_session();
    assert!(
        host.call("echo", json!({"value":1}))
            .await
            .unwrap_err()
            .contains("session changed")
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn catalog_is_frozen_and_cwd_is_original() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count.clone())), definition("echo"))
        .unwrap();
    let host = host(invocation(&registry));
    registry
        .register(Arc::new(Echo(count)), definition("later"))
        .unwrap();
    assert!(host.call("later", json!({"value":1})).await.is_err());
    assert_eq!(host.operations().len(), 1);
    assert!(
        host.call("echo", json!({"value":1})).await.unwrap()["cwd"]
            .as_str()
            .unwrap()
            .contains("/pinned")
    );
}

struct Gate {
    calls: Mutex<Vec<ToolGateCall>>,
    inbox: Option<Inbox>,
}
#[async_trait]
impl ToolGate for Gate {
    async fn check(&self, call: &ToolGateCall) -> anyhow::Result<GateDecision> {
        self.calls.lock().unwrap().push(call.clone());
        if let Some(inbox) = &self.inbox {
            inbox.new_session();
            return Ok(GateDecision::Allow);
        }
        Ok(GateDecision::Deny {
            reason: "no".into(),
        })
    }
}
#[tokio::test]
async fn final_arguments_and_original_intent_are_gated_and_generation_rechecked_after_gate() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count.clone())), definition("echo"))
        .unwrap();
    for stale in [false, true] {
        let mut invocation = invocation(&registry);
        let gate = Arc::new(Gate {
            calls: Mutex::new(Vec::new()),
            inbox: stale.then(|| invocation.inbox.clone()),
        });
        invocation.gates.push(gate.clone());
        assert!(
            host(invocation)
                .call("echo", json!({"value":42}))
                .await
                .is_err()
        );
        let calls = gate.calls.lock().unwrap();
        assert_eq!(calls[0].user_request, "original authority");
        assert_eq!(calls[0].args, r#"{"value":42}"#);
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

struct NonNested(Arc<AtomicUsize>);
#[async_trait]
impl Tool for NonNested {
    fn supports_nested(&self) -> bool {
        false
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOut::ok("facts")
    }
}
#[tokio::test]
async fn effect_capability_is_denied_before_running_or_advertising() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(NonNested(count.clone())), definition("load"))
        .unwrap();
    let host = host(invocation(&registry));
    assert!(host.operations().is_empty());
    assert!(host.call("load", json!({"value":1})).await.is_err());
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

struct Hanging {
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicUsize>,
}
struct DropFlag(Arc<AtomicUsize>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Tool for Hanging {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let _flag = DropFlag(self.dropped.clone());
        self.started.notify_one();
        std::future::pending().await
    }
}
#[tokio::test]
async fn cancellation_drops_spawned_leaf_instead_of_orphaning_it() {
    let registry = Registry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            Arc::new(Hanging {
                started: started.clone(),
                dropped: dropped.clone(),
            }),
            definition("hang"),
        )
        .unwrap();
    let host = Arc::new(host(invocation(&registry)));
    let task = tokio::spawn(async move { host.call("hang", json!({"value":1})).await });
    started.notified().await;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

struct Deferred;
#[async_trait]
impl Tool for Deferred {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let work = async {
            tokio::task::yield_now().await;
            Done::ok("real completion")
        };
        if args["background"] == true {
            ToolOut::deferred(work)
        } else {
            ToolOut::foreground(work)
        }
    }
}
#[tokio::test]
async fn nested_foreground_waits_for_completion_but_explicit_background_is_native_receipt() {
    let registry = Registry::new();
    let mut def = definition("deferred");
    def.asyncness = Async::Sometimes;
    registry.register(Arc::new(Deferred), def).unwrap();
    let host = host(invocation(&registry));
    let final_value = host.call("deferred", json!({"value":1})).await.unwrap();
    assert_eq!(final_value, "real completion");
    let receipt = host
        .call("deferred", json!({"value":1,"background":true}))
        .await
        .unwrap();
    assert!(
        host.invocation
            .tasks
            .parse_public_id(receipt["future_id"].as_str().unwrap())
            .is_ok()
    );
}

#[tokio::test]
async fn script_bridge_rejects_copied_task_handles_even_with_colliding_local_ids() {
    let source_registry = Registry::new();
    let fork_registry = Registry::new();
    let mut source = invocation(&source_registry);
    let mut fork = invocation(&fork_registry);
    let source_id = source.tasks.spawn("bash", "source", std::future::pending());
    let fork_id = fork.tasks.spawn("bash", "fork", std::future::pending());
    assert_eq!((source_id, fork_id), (1, 1));
    for (registry, invocation) in [(&source_registry, &mut source), (&fork_registry, &mut fork)] {
        let tasks = Arc::new(crate::tools::TasksTool(invocation.tasks.clone()));
        registry
            .register(tasks.clone(), tasks.definition())
            .unwrap();
        invocation.catalog = registry.snapshot();
    }
    let source = host(source);
    let fork = host(fork);
    let source_handle = source.invocation.tasks.public_id(source_id);
    let fork_handle = fork.invocation.tasks.public_id(fork_id);
    for (owner, foreign) in [(&fork, &source_handle), (&source, &fork_handle)] {
        for action in ["collect", "cancel"] {
            let error = owner
                .call("tasks", json!({"action": action, "id": foreign}))
                .await
                .unwrap_err();
            assert!(error.contains("different or expired"), "{error}");
        }
        assert!(matches!(
            owner.invocation.tasks.state(1),
            Some(crate::task::State::Queued | crate::task::State::Running)
        ));
        // The typed bridge's string schema must also prevent legacy numeric
        // arguments from reaching unrelated owner-local operations.
        assert!(
            owner
                .call("tasks", json!({"action": "cancel", "id": 1}))
                .await
                .is_err()
        );
        let error = owner
            .call("tasks", json!({"action": "cancel", "id": "1"}))
            .await
            .unwrap_err();
        assert!(error.contains("legacy numeric"), "{error}");
    }
    assert!(source.invocation.tasks.cancel(source_id));
    assert!(fork.invocation.tasks.cancel(fork_id));
}

struct CollectionProgram;
#[async_trait]
impl Coordinator for CollectionProgram {
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        tokio::time::sleep(std::time::Duration::from_secs(
            args["prework_secs"].as_u64().unwrap(),
        ))
        .await;
        host.call("tasks", args["collect"].clone()).await
    }
}
#[async_trait]
impl Tool for CollectionProgram {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

fn collection_program() -> Invocation {
    let registry = Registry::new();
    let mut def = definition("coordinate");
    def.asyncness = Async::Sometimes;
    def.parameters = json!({"type":"object"});
    registry.register(Arc::new(CollectionProgram), def).unwrap();
    let mut invocation = invocation(&registry);
    let tasks = Arc::new(crate::tools::TasksTool(invocation.tasks.clone()));
    registry
        .register(tasks.clone(), tasks.definition())
        .unwrap();
    invocation.catalog = registry.snapshot();
    invocation
}

async fn run_collection_program(invocation: &Invocation, args: Value) -> Value {
    let args = args.to_string();
    let out = invocation.admit("coordinate", &args, false).await;
    let batch =
        crate::scheduling::Batch::new(1, invocation.inbox.clone(), invocation.tasks.clone());
    let done = batch.resolve("coordinate", &args, out).await;
    assert!(!done.is_error, "{done:?}");
    serde_json::from_str(&done.text).unwrap()
}

#[tokio::test(start_paused = true)]
async fn bounded_collect_honours_the_requested_interval_and_preserves_original_task() {
    use std::time::Duration;
    let invocation = collection_program();
    let tasks = &invocation.tasks;
    let id = tasks.spawn("build", "{}", async {
        tokio::time::sleep(Duration::from_secs(240)).await;
        Done::json(json!({"built":true}))
    });
    let handle = tasks.public_id(id);
    let started = tokio::time::Instant::now();
    let reply = run_collection_program(
        &invocation,
        json!({
            "prework_secs": 80,
            "collect": {"action":"collect", "id": handle, "wait_ms":150000},
        }),
    )
    .await;
    assert!(started.elapsed() >= Duration::from_secs(230), "{reply}");
    assert!(reply.get("future_id").is_none(), "{reply}");
    assert_eq!(reply["result"]["id"], handle);
    assert_eq!(reply["result"]["ready"], false);
    assert!(reply["result"].get("reason").is_none());
    assert_eq!(tasks.entries().len(), 1, "collector became a task: {reply}");

    let mut changes = tasks.subscribe_changes();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !tasks.notification_eligible(id) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("original task did not become ready to notify");
    assert_eq!(tasks.take_notification(id).unwrap().id, handle);
    assert_eq!(
        tasks.wait_result(id).await.code_value(true).unwrap(),
        json!({"built":true})
    );
}

#[tokio::test(start_paused = true)]
async fn observations_never_hand_off_on_elapsed_time() {
    use std::time::Duration;
    for (mode, prework_secs, build_secs, limit, promotes) in [
        ("short", 80, 130, Some(10000), false),
        ("ready", 80, 90, Some(300000), false),
        ("explicit-deadline", 80, 130, Some(300000), false),
        ("explicit-background", 80, 130, Some(300000), true),
        ("late", 125, 130, Some(300000), false),
        ("unbounded", 80, 130, None, false),
    ] {
        let invocation = collection_program();
        let tasks = &invocation.tasks;
        let id = tasks.spawn("build", "{}", async move {
            tokio::time::sleep(Duration::from_secs(build_secs)).await;
            Done::json(json!({"built":true}))
        });
        let handle = tasks.public_id(id);
        let mut args =
            json!({"prework_secs":prework_secs, "collect":{"action":"collect", "id":handle}});
        if let Some(limit) = limit {
            args["collect"]["wait_ms"] = json!(limit);
        }
        if mode == "explicit-deadline" {
            args["timeout_ms"] = json!(200000);
        } else if mode == "explicit-background" {
            args["background"] = json!(true);
        }
        let reply = run_collection_program(&invocation, args).await;
        assert_eq!(
            reply.get("future_id").is_some(),
            promotes,
            "{mode}: {reply}"
        );
        let value = if promotes {
            let observer = tasks
                .parse_public_id(reply["future_id"].as_str().unwrap())
                .unwrap();
            let done = tasks.wait_result(observer).await;
            assert!(!done.is_error, "{mode}: {done:?}");
            serde_json::from_str::<Value>(&done.text).unwrap()["result"].clone()
        } else {
            reply["result"].clone()
        };
        if mode == "short" {
            assert_eq!(value["id"], handle, "{mode}");
            assert_eq!(value["ready"], false, "{mode}");
            assert!(value.get("reason").is_none(), "{mode}: {value}");
        } else {
            assert_eq!(value, json!({"built":true}), "{mode}");
        }
    }
}

struct BackgroundProgram;
#[async_trait]
impl Coordinator for BackgroundProgram {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        let receipt = host
            .call("deferred", json!({"value":1,"background":true}))
            .await?;
        host.call(
            "tasks",
            json!({"action":"collect","id":receipt["future_id"]}),
        )
        .await
    }
}
#[async_trait]
impl Tool for BackgroundProgram {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}
#[tokio::test]
async fn a_full_set_of_coordinators_does_not_starve_background_leaf_capacity() {
    let registry = Registry::new();
    let mut def = definition("deferred");
    def.asyncness = Async::Sometimes;
    registry.register(Arc::new(Deferred), def).unwrap();
    registry
        .register(Arc::new(BackgroundProgram), definition("coordinate"))
        .unwrap();
    let mut invocation = invocation(&registry);
    let tasks = Arc::new(crate::tools::TasksTool(invocation.tasks.clone()));
    registry
        .register(tasks.clone(), tasks.definition())
        .unwrap();
    invocation.catalog = registry.snapshot();
    let batch = crate::scheduling::Batch::new(
        crate::task::MAX_RUNNING,
        invocation.inbox.clone(),
        invocation.tasks.clone(),
    );
    let work = (0..crate::task::MAX_RUNNING).map(|_| {
        let invocation = invocation.clone();
        let batch = batch.clone();
        async move {
            let out = invocation.admit("coordinate", "{}", false).await;
            batch.resolve("coordinate", "{}", out).await
        }
    });
    let results = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        futures_util::future::join_all(work),
    )
    .await
    .unwrap();
    assert!(results.iter().all(|done| !done.is_error));
    assert!(
        results
            .iter()
            .all(|done| done.text.contains("real completion"))
    );
}

struct ConcurrentExclusive(Arc<tokio::sync::Barrier>);
#[async_trait]
impl Tool for ConcurrentExclusive {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let barrier = self.0.clone();
        ToolOut::foreground(async move {
            barrier.wait().await;
            Done::ok("done")
        })
    }
}
#[tokio::test]
async fn exclusive_metadata_does_not_serialize_nested_or_continuing_operations() {
    let registry = Registry::new();
    let mut def = definition("exclusive");
    def.concurrency = Concurrency::Exclusive;
    registry
        .register(
            Arc::new(ConcurrentExclusive(Arc::new(tokio::sync::Barrier::new(3)))),
            def,
        )
        .unwrap();
    let invocation = invocation(&registry);
    let host = host(invocation.clone());
    let first = host.call("exclusive", json!({"value":1}));
    let second = host.call("exclusive", json!({"value":2}));
    let ordinary =
        async { finish(invocation.admit("exclusive", r#"{"value":3}"#, false).await).await };
    let (first, second, ordinary) =
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(first, second, ordinary)
        })
        .await
        .expect("all three operations must reach the barrier concurrently");
    assert!(first.is_ok());
    assert!(second.is_ok());
    assert!(!ordinary.is_error);
}

struct BackgroundHanging(Hanging);
#[async_trait]
impl Tool for BackgroundHanging {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let started = self.0.started.clone();
        let dropped = self.0.dropped.clone();
        ToolOut::deferred(async move {
            let _flag = DropFlag(dropped);
            started.notify_one();
            std::future::pending().await
        })
    }
}
#[tokio::test]
async fn background_work_does_not_block_edit_read_or_controls_and_remains_cancellable() {
    for concurrency in [Concurrency::Parallel, Concurrency::Exclusive] {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("file"), "old").unwrap();
            let registry = Registry::new();
            let started = Arc::new(tokio::sync::Notify::new());
            let dropped = Arc::new(AtomicUsize::new(0));
            let controls = Arc::new(AtomicUsize::new(0));
            let mut def = definition("background");
            def.asyncness = Async::Always;
            def.concurrency = concurrency;
            registry
                .register(
                    Arc::new(BackgroundHanging(Hanging {
                        started: started.clone(),
                        dropped: dropped.clone(),
                    })),
                    def,
                )
                .unwrap();
            registry
                .register(
                    Arc::new(crate::tools::Edit::default()),
                    crate::tools::Edit::default().definition(),
                )
                .unwrap();
            registry
                .register(
                    Arc::new(crate::tools::Read::default()),
                    crate::tools::Read::default().definition(),
                )
                .unwrap();
            registry
                .register(Arc::new(Echo(controls.clone())), definition("control"))
                .unwrap();
            let mut invocation = invocation(&registry);
            invocation.cwd = directory.path().to_path_buf();
            let tasks = Arc::new(crate::tools::TasksTool(invocation.tasks.clone()));
            registry
                .register(tasks.clone(), tasks.definition())
                .unwrap();
            invocation.catalog = registry.snapshot();
            let out = invocation.admit("background", "{}", false).await;
            let receipt = crate::scheduling::Batch::new(
                1,
                invocation.inbox.clone(),
                invocation.tasks.clone(),
            )
            .resolve("background", "{}", out)
            .await;
            let receipt: Value = serde_json::from_str(&receipt.text).unwrap();
            let handle = receipt["future_id"].as_str().unwrap();
            let id = invocation.tasks.parse_public_id(handle).unwrap();
            started.notified().await;

            let edit = finish(
                invocation
                    .admit("edit", r#"{"path":"file","old":"old","new":"new"}"#, false)
                    .await,
            )
            .await;
            assert!(!edit.is_error, "{}", edit.text);
            let read = finish(invocation.admit("read", r#"{"path":"file"}"#, false).await).await;
            assert!(!read.is_error, "{}", read.text);
            assert!(read.text.contains("new"));
            let control = finish(invocation.admit("control", r#"{"value":1}"#, false).await).await;
            assert!(!control.is_error);
            assert_eq!(controls.load(Ordering::SeqCst), 1);
            assert_eq!(
                invocation.tasks.state(id),
                Some(crate::task::State::Running)
            );
            assert_eq!(dropped.load(Ordering::SeqCst), 0);

            let cancel_args = json!({"action":"cancel","id":handle}).to_string();
            let cancel = finish(invocation.admit("tasks", &cancel_args, false).await).await;
            assert!(!cancel.is_error);
            assert!(
                invocation
                    .tasks
                    .wait_result(id)
                    .await
                    .text
                    .contains("cancelled")
            );
            while dropped.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        })
        .await
        .expect("background work must not exclude later calls or lose cancellation ownership");
    }
}

#[tokio::test]
async fn a_handed_off_continuation_loses_foreground_authority_and_progress() {
    #[derive(Default)]
    struct Extension {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: Mutex<Vec<bool>>,
    }
    #[async_trait]
    impl Host for Extension {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "echo".into(),
                input_schema: definition("echo").parameters,
                ..Operation::default()
            }]
        }
        async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push(current_call().unwrap().foreground);
            if args["value"] == 1 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(args)
        }
    }
    let registry = Registry::new();
    let mut def = definition("script");
    def.asyncness = Async::Sometimes;
    registry.register(Arc::new(Program), def).unwrap();
    let mut invocation = invocation(&registry);
    let extension = Arc::new(Extension::default());
    invocation.extension_operations = extension.operations();
    invocation.extension = Some(extension.clone());
    let (progress, mut events) = crate::event::channel();
    invocation.progress = Some(progress);
    let batch =
        crate::scheduling::Batch::new(1, invocation.inbox.clone(), invocation.tasks.clone());
    let args = r#"{"value":1}"#;
    let out = invocation.admit("script", args, false).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (receipt, ()) = tokio::join!(batch.resolve("script", args, out), async {
            assert!(matches!(
                events.recv().await,
                Some(crate::event::Event::NestedCall { .. })
            ));
            extension.entered.notified().await;
            invocation.inbox.push_user("check progress");
        });
        let receipt: Value = serde_json::from_str(&receipt.text).unwrap();
        let id = invocation
            .tasks
            .parse_public_id(receipt["future_id"].as_str().unwrap())
            .unwrap();
        extension.release.notify_one();
        let result = invocation.tasks.wait_result(id).await;
        assert!(!result.is_error, "{}", result.text);
        assert_eq!(*extension.calls.lock().unwrap(), [true, false]);
        assert!(events.try_recv().is_err());
    })
    .await
    .unwrap();
}

struct InvalidOutput;
#[async_trait]
impl Host for InvalidOutput {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "settings.inspect".into(),
            description: "test".into(),
            input_schema: json!({"type":"object"}),
            output_schema: Some(json!({"type":"integer"})),
            mcp: None,
        }]
    }
    async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
        Ok(json!("not an integer"))
    }
}
#[tokio::test]
async fn extension_return_values_are_checked_against_frozen_output_schema() {
    let registry = Registry::new();
    let mut invocation = invocation(&registry);
    let extension: Arc<dyn Host> = Arc::new(InvalidOutput);
    invocation.extension_operations = extension.operations();
    invocation.extension = Some(extension);
    assert!(
        host(invocation)
            .call("settings.inspect", json!({}))
            .await
            .unwrap_err()
            .contains("invalid host output")
    );
}

#[tokio::test]
async fn cancellation_keeps_uncertain_admission_in_host_owned_audit_queue() {
    let registry = Registry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            Arc::new(Hanging {
                started: started.clone(),
                dropped,
            }),
            definition("hang"),
        )
        .unwrap();
    let invocation = invocation(&registry);
    let audit = invocation.audit.clone();
    let generation = invocation.generation;
    let host = Arc::new(host(invocation));
    let task = tokio::spawn(async move { host.call("hang", json!({"value":1})).await });
    started.notified().await;
    task.abort();
    let _ = task.await;
    let records = audit.drain(generation);
    let crate::session::SessionRecord::Execution(trace) = &records[0] else {
        panic!()
    };
    assert_eq!(trace.calls.len(), 1);
    assert_eq!(trace.calls[0].name, "hang");
    assert!(trace.calls[0].result.contains("uncertain"));
}

#[test]
fn audit_reservations_are_bounded_and_stale_generations_do_not_enter_new_sessions() {
    let audit = AuditQueue::default();
    for i in 0..128 {
        assert!(audit.reserve(1, &i.to_string()));
    }
    assert!(!audit.reserve(1, "overflow"));
    assert!(audit.drain(2).is_empty());
    assert!(audit.reserve(2, "new"));
}

struct SlowEcho {
    count: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Tool for SlowEcho {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let first = self.count.fetch_add(1, Ordering::SeqCst) == 0;
        let started = self.started.clone();
        let release = self.release.clone();
        ToolOut::foreground(async move {
            if first {
                started.notify_one();
                release.notified().await;
            }
            Done::ok(json!({"value":args["value"]}).to_string())
        })
    }
}
#[tokio::test]
async fn foreground_feedback_waits_for_outer_result_without_replaying_host_calls() {
    let registry = Registry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            Arc::new(SlowEcho {
                count: count.clone(),
                started: started.clone(),
                release: release.clone(),
            }),
            definition("echo"),
        )
        .unwrap();
    registry
        .register(Arc::new(Program), definition("coordinate"))
        .unwrap();
    let invocation = invocation(&registry);
    let inbox = invocation.inbox.clone();
    let tasks = invocation.tasks.clone();
    let batch = crate::scheduling::Batch::new(1, inbox.clone(), tasks.clone());
    let mut observer = tokio::spawn(async move {
        let out = invocation.admit("coordinate", "{}", false).await;
        batch.resolve("coordinate", "{}", out).await
    });
    started.notified().await;
    inbox.push_plugin(crate::plugin::PluginInput {
        origin: Some(crate::item::MessageOrigin::Runtime),
        ..crate::plugin::PluginInput::new("feedback", Vec::new())
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut observer)
            .await
            .is_err(),
        "queued feedback released the foreground coordinator"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!inbox.is_empty());
    release.notify_one();
    let done = tokio::time::timeout(std::time::Duration::from_secs(2), observer)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.is_error);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(done.execution_trace().len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(&done.text).unwrap()["result"]["answer"],
        2
    );
    assert_eq!(tasks.running(), 0);
    assert!(!inbox.is_empty());
}

struct ImageEcho;
#[async_trait]
impl Tool for ImageEcho {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::Done(
            Done::ok(json!({"value":args["value"]}).to_string()).with_images(vec![
                crate::item::Image {
                    media_type: "image/png".into(),
                    data: "host-owned-bytes".into(),
                },
            ]),
        )
    }
}
#[tokio::test]
async fn raw_attachments_remain_host_owned_even_when_guest_throws() {
    let registry = Registry::new();
    registry
        .register(Arc::new(ImageEcho), definition("echo"))
        .unwrap();
    registry
        .register(Arc::new(Program), definition("coordinate"))
        .unwrap();
    let done = finish(
        invocation(&registry)
            .admit("coordinate", r#"{"fail":true}"#, false)
            .await,
    )
    .await;
    assert!(done.is_error);
    assert_eq!(done.images.len(), 2);
    assert_eq!(done.images[0].data, "host-owned-bytes");
    assert!(!done.text.contains("host-owned-bytes"));
}

/// Value 0 attaches two images slowly; any other value one image at once.
struct SlowImages;
#[async_trait]
impl Tool for SlowImages {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let (value, delay, count) = match args["value"].as_i64() {
            Some(0) => ("a", 50, 2),
            _ => ("b", 0, 1),
        };
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        let images = (0..count)
            .map(|i| crate::item::Image {
                media_type: "image/png".into(),
                data: format!("{value}-{i}"),
            })
            .collect();
        ToolOut::Done(Done::ok("{}").with_images(images))
    }
}
struct ConcurrentImages;
#[async_trait]
impl Coordinator for ConcurrentImages {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        let (first, second) = tokio::join!(
            host.call("images", json!({"value":0})),
            host.call("images", json!({"value":1})),
        );
        first?;
        second?;
        host.call("echo", json!({"value":1})).await?;
        Ok(Value::Null)
    }
}
#[async_trait]
impl Tool for ConcurrentImages {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        panic!("coordinator bypassed host")
    }
}
#[tokio::test]
async fn attachments_keep_call_order_and_each_call_counts_its_own() {
    let registry = Registry::new();
    registry
        .register(Arc::new(SlowImages), definition("images"))
        .unwrap();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("echo"))
        .unwrap();
    registry
        .register(Arc::new(ConcurrentImages), definition("coordinate"))
        .unwrap();
    let done = finish(invocation(&registry).admit("coordinate", "{}", false).await).await;
    assert!(!done.is_error, "{}", done.text);
    let data: Vec<_> = done
        .images
        .iter()
        .map(|image| image.data.as_str())
        .collect();
    // The second call settled first; its image still follows the first's.
    assert_eq!(data, ["a-0", "a-1", "b-0"]);
    let counts: Vec<_> = done
        .execution_trace()
        .iter()
        .map(|call| call.images)
        .collect();
    assert_eq!(counts, [2, 1, 0]);
}

struct Verbose;
#[async_trait]
impl Tool for Verbose {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::err("x".repeat(10000))
    }
}
#[tokio::test]
async fn audit_payload_caps_do_not_erase_admitted_call_identity_or_tool_failure_data() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Verbose), definition("verbose"))
        .unwrap();
    let host = host(invocation(&registry));
    for i in 0..128 {
        let error = host.call("verbose", json!({"value":i})).await.unwrap_err();
        assert_eq!(error.len(), 10000);
    }
    let collected = host.collected.lock().unwrap();
    assert_eq!(collected.trace.len(), 128);
    assert!(
        collected
            .trace
            .iter()
            .all(|call| call.name == "verbose" && call.is_error)
    );
    assert!(collected.trace.last().unwrap().result.contains("truncated"));
}

#[tokio::test]
async fn calls_past_the_itemized_audit_run_and_are_counted_not_refused() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("echo"))
        .unwrap();
    registry
        .register(Arc::new(Verbose), definition("verbose"))
        .unwrap();
    let invocation = invocation(&registry);
    let audit = invocation.audit.clone();
    let generation = invocation.generation;
    assert!(audit.reserve(generation, &invocation.call_id));
    let host = host(invocation);
    for i in 0..1000 {
        let value = host.call("echo", json!({"value":i})).await.unwrap();
        assert_eq!(value["value"], i, "call {i} was refused: {value}");
    }
    for i in 0..3 {
        host.call("verbose", json!({"value":i})).await.unwrap_err();
    }
    {
        let collected = host.collected.lock().unwrap();
        assert_eq!(collected.trace.len(), 128);
        assert_eq!(
            collected.omitted,
            OmittedCalls {
                calls: 875,
                failed: 3
            }
        );
        // Only children carrying attachments or notes are retained.
        assert!(collected.done.is_empty());
    }
    let records = audit.drain(generation);
    let crate::session::SessionRecord::Execution(trace) = &records[0] else {
        panic!()
    };
    assert_eq!(trace.calls.len(), 128);
    assert_eq!(
        trace.omitted,
        OmittedCalls {
            calls: 875,
            failed: 3
        }
    );
}

#[tokio::test]
async fn a_direct_call_to_a_nested_tool_is_refused_and_names_its_coordinator() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("docs.search"))
        .unwrap()
        .set_exposure(crate::tool::Exposure::Nested)
        .unwrap();
    registry
        .register(Arc::new(Program), definition("coordinate"))
        .unwrap();
    let invocation = invocation(&registry);
    let ToolOut::Done(done) = invocation
        .admit("docs.search", r#"{"value":1}"#, false)
        .await
    else {
        panic!("a refusal is immediate")
    };
    assert!(done.is_error);
    assert_eq!(
        done.text,
        "`docs.search` is not a direct tool; call it from inside `coordinate`"
    );
    assert_eq!(done.synthetic, Some(crate::item::Synthetic::NeverRan));

    let host = host(invocation);
    assert!(host.operations().iter().any(|op| op.name == "docs.search"));
    let value = host.call("docs.search", json!({"value":1})).await.unwrap();
    assert_eq!(value["value"], 1, "{value}");
}

#[tokio::test]
async fn an_unsettled_counted_call_stays_failed_like_an_uncertain_itemized_one() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("echo"))
        .unwrap();
    let invocation = invocation(&registry);
    let host = host(invocation);
    for i in 0..128 {
        host.call("echo", json!({"value":i})).await.unwrap();
    }
    let traced = host.begin("echo", "{}");
    assert!(matches!(traced, Traced::Counted(128)));
    let collected = host.collected.lock().unwrap();
    assert_eq!(
        collected.omitted,
        OmittedCalls {
            calls: 1,
            failed: 1
        }
    );
}

struct CapacityLeaf {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}
struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Tool for CapacityLeaf {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let active = self.active.clone();
        let peak = self.peak.clone();
        let release = self.release.clone();
        ToolOut::foreground(async move {
            let n = active.fetch_add(1, Ordering::SeqCst) + 1;
            let _active = Active(active);
            peak.fetch_max(n, Ordering::SeqCst);
            release.acquire().await.unwrap().forget();
            Done::ok("finished")
        })
    }
}
#[tokio::test]
async fn nested_foreground_respects_global_capacity_and_cancellation_frees_hidden_slots() {
    let registry = Registry::new();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    registry
        .register(
            Arc::new(CapacityLeaf {
                active: active.clone(),
                peak: peak.clone(),
                release: release.clone(),
            }),
            definition("leaf"),
        )
        .unwrap();
    let host = Arc::new(host(invocation(&registry)));
    let mut workers = Vec::new();
    for _ in 0..20 {
        let host = host.clone();
        workers.push(tokio::spawn(async move {
            host.call("leaf", json!({"value":1})).await
        }));
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while active.load(Ordering::SeqCst) < crate::task::MAX_RUNNING {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), crate::task::MAX_RUNNING);
    for worker in &workers {
        worker.abort();
    }
    for worker in workers {
        let _ = worker.await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while active.load(Ordering::SeqCst) > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(host.invocation.tasks.list().is_empty());
    release.add_permits(1);
    let value = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        host.call("leaf", json!({"value":1})),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(value, "finished");
}

#[tokio::test]
async fn dropping_agent_cancels_coordinator_even_when_pinned_catalog_retains_task_handle() {
    let registry = Registry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            Arc::new(Hanging {
                started: started.clone(),
                dropped: dropped.clone(),
            }),
            definition("echo"),
        )
        .unwrap();
    registry
        .register(Arc::new(Program), definition("coordinate"))
        .unwrap();
    let provider = Arc::new(crate::mock::Mock::new(
        serde_json::from_value(json!({"steps":[]})).unwrap(),
    ));
    let agent = crate::Agent::new(
        provider,
        registry.clone(),
        ToolCtx {
            cwd: PathBuf::from("/pinned"),
        },
    );
    let mut invocation = invocation(&registry);
    invocation.tasks = agent.tasks().clone();
    agent.tasks().spawn_coordinator(
        "coordinate",
        "{}",
        async move { finish(invocation.admit("coordinate", "{}", false).await).await },
        tokio::time::Instant::now(),
        None,
        tokio::sync::watch::channel(false).0,
    );
    started.notified().await;
    drop(agent);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn process_request(command: &str) -> crate::process_run::Request {
    crate::process_run::Request {
        file: "/bin/sh".into(),
        args: vec!["-c".into(), command.into()],
        cwd: None,
        env: None,
        input: None,
        timeout: None,
        kill_signal: 15,
        max_buffer: 1024 * 1024,
    }
}

fn bash_registry() -> Registry {
    let registry = Registry::new();
    let bash = Arc::new(crate::tools::Bash::default());
    registry.register(bash.clone(), bash.definition()).unwrap();
    registry
}

const ALL_PIPES: crate::process_run::Pipes = crate::process_run::Pipes {
    stdin: true,
    stdout: true,
    stderr: true,
};

/// Every event until the exit.
async fn events_of(spawned: &mut crate::process_run::Spawned) -> Vec<crate::process_run::Event> {
    let mut events = Vec::new();
    while let Some(event) =
        tokio::time::timeout(std::time::Duration::from_secs(10), spawned.events.recv())
            .await
            .expect("the child finished")
    {
        let exit = matches!(event, crate::process_run::Event::Exit { .. });
        events.push(event);
        if exit {
            break;
        }
    }
    events
}

#[tokio::test]
async fn streaming_children_take_stdin_and_report_output_then_exit() {
    use crate::process_run::Event;
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let mut invocation = invocation(&bash_registry());
    invocation.cwd = dir.path().to_path_buf();
    let host = host(invocation);
    let mut spawned = host
        .spawn(
            "child_process.spawn",
            process_request("read line; echo \"got $line\"; echo oops >&2; exit 3"),
            ALL_PIPES,
        )
        .await
        .unwrap()
        .unwrap();
    let mut stdin = spawned.stdin.take().unwrap();
    stdin.write_all(b"hi\n").await.unwrap();
    drop(stdin);
    let events = events_of(&mut spawned).await;
    let out: Vec<u8> = events
        .iter()
        .filter_map(|e| match e {
            Event::Stdout(b) => Some(b.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let err: Vec<u8> = events
        .iter()
        .filter_map(|e| match e {
            Event::Stderr(b) => Some(b.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(out, b"got hi\n");
    assert_eq!(err, b"oops\n");
    assert_eq!(
        events.last(),
        Some(&Event::Exit {
            status: Some(3),
            signal: None
        })
    );
    assert!(!spawned.kill(15), "an exited child cannot be signalled");
    let collected = host.collected.lock().unwrap();
    assert_eq!(collected.trace[0].name, "child_process.spawn");
    assert!(
        collected.trace[0].result.contains("pid"),
        "{}",
        collected.trace[0].result
    );
    assert!(
        collected.trace[0].is_error && collected.trace[0].result.contains(r#""status":3"#),
        "{:?}",
        collected.trace[0]
    );
}

#[tokio::test]
async fn streaming_children_can_be_killed_and_die_with_their_handle() {
    use crate::process_run::Event;
    let dir = tempfile::tempdir().unwrap();
    let mut invocation = invocation(&bash_registry());
    invocation.cwd = dir.path().to_path_buf();
    let host = host(invocation);
    let mut spawned = host
        .spawn(
            "child_process.spawn",
            // exec: the signalled process is the sleep itself. Without it a
            // shell that forks the sleep dies alone and the orphan keeps the
            // pipes, and so the exit event, open for its 30 seconds.
            process_request("exec sleep 30"),
            ALL_PIPES,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(spawned.kill(libc::SIGTERM));
    assert_eq!(
        events_of(&mut spawned).await,
        [Event::Exit {
            status: None,
            signal: Some(libc::SIGTERM)
        }]
    );
    // A dropped handle takes its process group with it.
    let spawned = host
        .spawn(
            "child_process.spawn",
            process_request("sleep 30 & echo $! > pid; wait"),
            ALL_PIPES,
        )
        .await
        .unwrap()
        .unwrap();
    let marker = dir.path().join("pid");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::fs::read_to_string(&marker).map_or(true, |pid| pid.trim().is_empty()) {
        assert!(std::time::Instant::now() < deadline, "child never started");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    drop(spawned);
    let pid = std::fs::read_to_string(&marker).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
        if stat.map_or(true, |stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, s)| s.starts_with('Z'))
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the grandchild outlived the handle"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Without bash nothing starts.
    let refused = host_without_bash(dir.path())
        .spawn(
            "child_process.spawn",
            process_request("touch spawned"),
            ALL_PIPES,
        )
        .await
        .err()
        .unwrap();
    assert!(refused.contains("bash tool"), "{refused}");
    assert!(!dir.path().join("spawned").exists());
}

fn host_without_bash(cwd: &std::path::Path) -> InvocationHost {
    let mut invocation = invocation(&Registry::new());
    invocation.cwd = cwd.to_path_buf();
    host(invocation)
}

#[tokio::test]
async fn closed_operation_tables_refuse_tool_and_process_admission_without_spawning() {
    use futures_util::FutureExt;

    struct Runner(AtomicUsize);
    #[async_trait]
    impl Tool for Runner {
        fn process(&self) -> Option<&dyn crate::process_run::Runner> {
            Some(self)
        }

        async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOut::ok("should not run")
        }
    }
    #[async_trait]
    impl crate::process_run::Runner for Runner {
        async fn run_process(
            &self,
            _: crate::process_run::Request,
            _: &ToolCtx,
        ) -> Result<crate::process_run::Output, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err("should not run".into())
        }
    }
    let registry = Registry::new();
    let runner = Arc::new(Runner(AtomicUsize::new(0)));
    registry
        .register(runner.clone(), definition("bash"))
        .unwrap();
    let invocation = invocation(&registry);
    invocation.tasks.activity().close();
    let captures = Arc::strong_count(&runner);
    let done = finish(invocation.admit("bash", r#"{"value":1}"#, false).await).await;
    assert!(done.is_error);
    assert_eq!(done.text, "tool `bash` was cancelled");
    assert_eq!(
        Arc::strong_count(&runner),
        captures,
        "admission retained its future"
    );
    assert!(invocation.tasks.settled().now_or_never().is_some());
    let error = invocation
        .admit_process(
            process_request("never started"),
            crate::process::Scope::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error, "child process was cancelled");
    assert_eq!(
        Arc::strong_count(&runner),
        captures,
        "process admission retained its future"
    );
    assert!(invocation.tasks.settled().now_or_never().is_some());
    assert_eq!(runner.0.load(Ordering::SeqCst), 0);
    let activity = invocation.tasks.activity();
    drop(invocation);
    assert!(!activity.alive());
}

#[tokio::test]
async fn child_processes_run_as_the_agents_bash_with_its_cwd_and_are_traced() {
    let dir = tempfile::tempdir().unwrap();
    let registry = bash_registry();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().to_path_buf();
    let host = host(invocation);
    let output = host
        .process(
            "child_process.exec",
            process_request("pwd; printf err >&2; exit 4"),
        )
        .await
        .unwrap();
    assert_eq!(output.status, Some(4));
    assert_eq!(output.stderr, b"err");
    assert_eq!(
        std::fs::canonicalize(String::from_utf8(output.stdout).unwrap().trim()).unwrap(),
        std::fs::canonicalize(dir.path()).unwrap()
    );
    let collected = host.collected.lock().unwrap();
    assert_eq!(collected.trace.len(), 1);
    let call = &collected.trace[0];
    assert_eq!(call.name, "child_process.exec");
    assert!(call.arguments.contains("printf err"), "{}", call.arguments);
    assert!(call.result.contains(r#""status":4"#), "{}", call.result);
    assert!(call.is_error);
    // The audit carries the same entry, not only the in-memory result.
    let records = host.invocation.audit.drain(host.invocation.generation);
    assert_eq!(records.len(), 1);
}

#[tokio::test]
async fn a_catalog_without_bash_refuses_child_processes_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count)), definition("echo"))
        .unwrap();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().to_path_buf();
    let host = host(invocation);
    let error = host
        .process("child_process.execSync", process_request("touch spawned"))
        .await
        .unwrap_err();
    assert!(error.contains("bash tool"), "{error}");
    assert!(!dir.path().join("spawned").exists());
    let collected = host.collected.lock().unwrap();
    assert!(collected.trace[0].result.contains("refused"));
    assert!(collected.trace[0].is_error);
}

fn files_registry(tools: &[&str]) -> Registry {
    let registry = Registry::new();
    for name in tools {
        let tool: Arc<dyn Tool> = match *name {
            "read" => Arc::new(crate::tools::Read::default()),
            "write" => Arc::new(crate::tools::Write::default()),
            _ => unreachable!(),
        };
        registry.register(tool, definition(name)).unwrap();
    }
    registry
}

#[tokio::test]
async fn filesystem_operations_are_admitted_as_read_or_write_and_traced() {
    use crate::fs_op::{Error, Request, Response};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("in.txt"), "data").unwrap();
    // Only reading is allowed.
    let mut invocation = invocation(&files_registry(&["read"]));
    invocation.cwd = dir.path().to_path_buf();
    let host = host(invocation);
    let Response::Fd(fd) = host
        .fs(Request::Open {
            path: "in.txt".into(),
            flags: libc::O_RDONLY,
            mode: 0,
        })
        .await
        .unwrap()
    else {
        panic!("expected fd");
    };
    assert_eq!(
        host.fs(Request::Read {
            fd,
            length: 64,
            position: None
        })
        .await
        .unwrap(),
        Response::Bytes(b"data".to_vec())
    );
    assert_eq!(
        host.fs(Request::Close { fd }).await.unwrap(),
        Response::Done
    );
    let refused = host
        .fs(Request::WriteFile {
            path: "out.txt".into(),
            data: b"x".to_vec(),
            flags: libc::O_WRONLY | libc::O_CREAT,
            mode: 0o644,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Denied(reason) if reason.contains("write tool")),
        "{refused:?}"
    );
    assert!(!dir.path().join("out.txt").exists());
    // Opening for writing is writing, even with a read-only access mode.
    let refused = host
        .fs(Request::Open {
            path: "in.txt".into(),
            flags: libc::O_RDONLY | libc::O_TRUNC,
            mode: 0,
        })
        .await
        .unwrap_err();
    assert!(matches!(refused, Error::Denied(_)), "{refused:?}");
    assert_eq!(std::fs::read(dir.path().join("in.txt")).unwrap(), b"data");
    let missing = host
        .fs(Request::Stat {
            path: "nope".into(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            missing,
            Error::Os {
                errno: libc::ENOENT,
                syscall: "stat",
                ..
            }
        ),
        "{missing:?}"
    );
    let collected = host.collected.lock().unwrap();
    let names: Vec<_> = collected
        .trace
        .iter()
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "fs.open", "fs.read", "fs.close", "fs.open", "fs.open", "fs.stat"
        ]
    );
    assert!(collected.trace[0].arguments.contains("in.txt"));
    assert!(!collected.trace[0].is_error && collected.trace[3].is_error);
}

#[tokio::test]
async fn gates_judge_each_path_and_an_open_handle_needs_no_further_admission() {
    use crate::fs_op::{Request, Response};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), "abc").unwrap();
    let mut invocation = invocation(&files_registry(&["read", "write"]));
    invocation.cwd = dir.path().to_path_buf();
    let gate = Arc::new(Gate {
        calls: Mutex::new(Vec::new()),
        inbox: None,
    });
    invocation.gates.push(gate.clone());
    let host = host(invocation);
    let refused = host
        .fs(Request::CopyFile {
            from: "a".into(),
            to: "b".into(),
            flags: 0,
        })
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("tool call blocked: no"),
        "{refused}"
    );
    assert!(!dir.path().join("b").exists());
    {
        let calls = gate.calls.lock().unwrap();
        // Refused at the first path, the source: read.
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read");
        let args: Value = serde_json::from_str(&calls[0].args).unwrap();
        assert_eq!(args["fs"], "copyfile");
        assert_eq!(
            args["path"],
            dir.path().join("a").to_string_lossy().as_ref()
        );
        assert_eq!(
            args["other_path"],
            dir.path().join("b").to_string_lossy().as_ref()
        );
    }
    // A handle opened before the gate existed is a file descriptor: reading
    // through it is not a new path operation.
    let ungated = host_with_files(&host, dir.path());
    let Response::Fd(fd) = ungated
        .fs(Request::Open {
            path: "a".into(),
            flags: libc::O_RDONLY,
            mode: 0,
        })
        .await
        .unwrap()
    else {
        panic!("open returns a handle");
    };
    let shared = host_sharing_files(&host, &ungated);
    assert_eq!(
        shared
            .fs(Request::Read {
                fd,
                length: 3,
                position: Some(0)
            })
            .await
            .unwrap(),
        Response::Bytes(b"abc".to_vec())
    );
    let Response::Fd(duplicate) = shared.fs(Request::Dup { fd }).await.unwrap() else {
        panic!("dup returns a handle");
    };
    ungated.fs(Request::Close { fd }).await.unwrap();
    assert_eq!(
        shared
            .fs(Request::Read {
                fd: duplicate,
                length: 3,
                position: Some(0)
            })
            .await
            .unwrap(),
        Response::Bytes(b"abc".to_vec())
    );
    shared.fs(Request::Close { fd: duplicate }).await.unwrap();
    assert_eq!(gate.calls.lock().unwrap().len(), 1);
}

/// `host`'s invocation without gates, in `cwd`.
fn host_with_files(gated: &InvocationHost, cwd: &std::path::Path) -> InvocationHost {
    let mut invocation = gated.invocation.clone();
    invocation.gates.clear();
    invocation.cwd = cwd.to_path_buf();
    host(invocation)
}

/// `gated`'s invocation (with its gates) over `owner`'s open files.
fn host_sharing_files(gated: &InvocationHost, owner: &InvocationHost) -> InvocationHost {
    let mut shared = host(gated.invocation.clone());
    shared.files = owner.files.clone();
    shared
}

#[tokio::test]
async fn gates_judge_the_rendered_bash_command_and_refuse_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = bash_registry();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().to_path_buf();
    let gate = Arc::new(Gate {
        calls: Mutex::new(Vec::new()),
        inbox: None,
    });
    invocation.gates.push(gate.clone());
    let host = host(invocation);
    let mut request = crate::process_run::Request {
        file: "touch".into(),
        args: vec!["spawned file".into()],
        timeout: Some(std::time::Duration::from_millis(1500)),
        ..process_request("")
    };
    request.cwd = Some("sub".into());
    let error = host
        .process("child_process.execFile", request)
        .await
        .unwrap_err();
    assert!(error.contains("tool call blocked: no"), "{error}");
    let calls = gate.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "bash");
    assert_eq!(calls[0].user_request, "original authority");
    let args: Value = serde_json::from_str(&calls[0].args).unwrap();
    assert_eq!(
        args,
        json!({"command":"cd sub && touch 'spawned file'","timeout_ms":1500})
    );
    assert!(!dir.path().join("sub").exists());
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn child_processes_belong_to_the_owning_agents_scope() {
    let dir = tempfile::tempdir().unwrap();
    let registry = bash_registry();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().to_path_buf();
    let host = Arc::new(host(invocation));
    let scope = crate::process::Scope::new();
    host.scope.set(scope.clone()).ok().unwrap();
    // Host calls arrive on tasks that do not inherit the agent's scope.
    let work = tokio::spawn({
        let host = host.clone();
        async move {
            host.process("child_process.exec", process_request("sleep 30"))
                .await
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while scope.groups().is_empty() {
        assert!(std::time::Instant::now() < deadline, "never adopted");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Agent teardown kills what the script started.
    scope.kill();
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), work)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(output.signal, Some(9));
}

/// What a script's nested `bash` calls and child processes are told in
/// `BRUH_SESSION`, for an invocation with `journal`.
async fn told_in_a_script(journal: crate::process::Journal) -> Vec<String> {
    let registry = bash_registry();
    let mut invocation = invocation(&registry);
    invocation.cwd = std::env::temp_dir();
    invocation.journal = journal;
    let host = Arc::new(host(invocation));
    let print = r#"printf %s "${BRUH_SESSION-unset}""#;
    // Host calls arrive on tasks that inherit nothing from the agent's.
    tokio::spawn(async move {
        let foreground = host
            .call("bash", json!({ "command": print }))
            .await
            .unwrap();
        let receipt = host
            .call("bash", json!({ "command": print, "background": true }))
            .await
            .unwrap();
        let tasks = &host.invocation.tasks;
        let id = tasks
            .parse_public_id(receipt["future_id"].as_str().unwrap())
            .unwrap();
        let background = tasks.wait_result(id).await.text;
        let inherited = host
            .process("child_process.exec", process_request(print))
            .await
            .unwrap();
        let mut replaced = process_request(print);
        replaced.env = Some(vec![("PATH".into(), "/usr/bin:/bin".into())]);
        let replaced = host.process("child_process.exec", replaced).await.unwrap();
        let text = |output: crate::process_run::Output| String::from_utf8(output.stdout).unwrap();
        vec![
            foreground["stdout"].as_str().unwrap().to_owned(),
            background,
            text(inherited),
            text(replaced),
        ]
    })
    .await
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn a_scripts_commands_are_told_the_calling_agents_journal() {
    // Never the journal of the bruh this one runs inside.
    if !crate::process::with_inherited_session(
        "execution::tests::a_scripts_commands_are_told_the_calling_agents_journal",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("script-agent.jsonl");
    let told = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        told_in_a_script(crate::process::Journal::new(Some(&journal))),
    )
    .await
    .expect("environment propagation must not require a settlement writer");
    let journal = journal.to_str().unwrap();
    // A replaced environment is exactly what the script asked for.
    assert_eq!(told, [journal, journal, journal, "unset"]);
    let told = told_in_a_script(crate::process::Journal::default()).await;
    assert_eq!(told, ["unset"; 4]);
}

/// Hands over a value and a hold, as `agents.ask` does: only from inside an
/// execution.
struct HandsOver {
    released: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}
struct Hold {
    released: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    armed: bool,
}
impl Release for Hold {
    fn release(mut self: Box<Self>) {
        self.armed = false;
        self.released.fetch_add(1, Ordering::SeqCst);
    }
}
impl Drop for Hold {
    fn drop(&mut self) {
        if self.armed {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}
#[async_trait]
impl Tool for HandsOver {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let Some(handoffs) = Handoffs::current() else {
            return ToolOut::err("not inside an execution");
        };
        let value = args["value"].clone();
        let ticket = handoffs
            .put(Box::pin(async move { Ok(value) }))
            .ok()
            .unwrap();
        handoffs
            .hold(Box::new(Hold {
                released: self.released.clone(),
                dropped: self.dropped.clone(),
                armed: true,
            }))
            .ok()
            .unwrap();
        ToolOut::ok(json!({ "ticket": ticket }).to_string())
    }
}
/// Takes the value it was handed, then, if it holds a `taken` signal, says so
/// and never finishes.
struct Taker {
    taken: Option<Arc<tokio::sync::Notify>>,
}
#[async_trait]
impl Coordinator for Taker {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        let ticket = host.call("hand", json!({"value":7})).await?["ticket"]
            .as_u64()
            .unwrap();
        let handoffs = host.handoffs().expect("an execution has a handoff table");
        let value = std::future::poll_fn(|cx| handoffs.poll(ticket, cx))
            .await
            .expect("still running")?;
        if let Some(taken) = &self.taken {
            taken.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(value)
    }
}
#[async_trait]
impl Tool for Taker {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        panic!("coordinator bypassed host")
    }
}

#[tokio::test]
async fn a_nested_call_hands_values_to_its_execution_whose_end_releases_or_cancels_holds() {
    for hang in [false, true] {
        let registry = Registry::new();
        let released = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        registry
            .register(
                Arc::new(HandsOver {
                    released: released.clone(),
                    dropped: dropped.clone(),
                }),
                definition("hand"),
            )
            .unwrap();
        let taken = hang.then(|| Arc::new(tokio::sync::Notify::new()));
        registry
            .register(
                Arc::new(Taker {
                    taken: taken.clone(),
                }),
                definition("coordinate"),
            )
            .unwrap();
        let invocation = invocation(&registry);
        // Outside an execution there is nothing to hand over to.
        let direct = finish(invocation.admit("hand", r#"{"value":1}"#, false).await).await;
        assert!(direct.is_error, "{}", direct.text);
        let out = invocation.admit("coordinate", "{}", false).await;
        if hang {
            let running = tokio::spawn(finish(out));
            taken.unwrap().notified().await;
            running.abort();
            let _ = running.await;
            assert_eq!(dropped.load(Ordering::SeqCst), 1, "cancelled: hold dropped");
            assert_eq!(released.load(Ordering::SeqCst), 0);
        } else {
            let done = finish(out).await;
            assert_eq!(
                serde_json::from_str::<Value>(&done.text).unwrap()["result"],
                7
            );
            assert_eq!(
                released.load(Ordering::SeqCst),
                1,
                "finished: hold released"
            );
            assert_eq!(dropped.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn a_background_coordinator_returns_a_receipt_and_finishes_as_a_task() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count.clone())), definition("echo"))
        .unwrap();
    let mut def = definition("coordinate");
    def.asyncness = Async::Sometimes;
    registry.register(Arc::new(Program), def).unwrap();
    let invocation = invocation(&registry);
    let batch =
        crate::scheduling::Batch::new(1, invocation.inbox.clone(), invocation.tasks.clone());
    let args = r#"{"background":true}"#;
    let out = invocation.admit("coordinate", args, false).await;
    let receipt = batch.resolve("coordinate", args, out).await;
    let receipt: Value = serde_json::from_str(&receipt.text).unwrap();
    assert_eq!(receipt["reason"], "background");
    let id = invocation
        .tasks
        .parse_public_id(receipt["future_id"].as_str().unwrap())
        .unwrap();
    let done = invocation.tasks.wait_result(id).await;
    assert_eq!(
        serde_json::from_str::<Value>(&done.text).unwrap()["result"]["answer"],
        2
    );
}

#[tokio::test]
async fn handle_mutations_through_read_only_descriptors_require_write_admission() {
    use crate::fs_op::{Error, Request, Response, Time};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("target.txt");
    std::fs::write(&file, "content").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    // 1. Agent with only `read` cannot fchmod/fchown/futimes/ftruncate via O_RDONLY or dup().
    let mut read_only = invocation(&files_registry(&["read"]));
    read_only.cwd = dir.path().to_path_buf();
    let read_host = host(read_only);
    let Response::Fd(fd) = read_host
        .fs(Request::Open {
            path: "target.txt".into(),
            flags: libc::O_RDONLY,
            mode: 0,
        })
        .await
        .unwrap()
    else {
        panic!("open returns a handle");
    };
    let Response::Fd(dup_fd) = read_host.fs(Request::Dup { fd }).await.unwrap() else {
        panic!("dup returns a handle");
    };
    for handle in [fd, dup_fd] {
        for req in [
            Request::Fchmod {
                fd: handle,
                mode: 0o4777,
            },
            Request::Fchown {
                fd: handle,
                uid: u32::MAX,
                gid: u32::MAX,
            },
            Request::Futimes {
                fd: handle,
                atime: Time { sec: 1000, nsec: 0 },
                mtime: Time { sec: 1000, nsec: 0 },
            },
            Request::Ftruncate {
                fd: handle,
                length: 0,
            },
        ] {
            let err = read_host.fs(req).await.unwrap_err();
            assert!(matches!(err, Error::Denied(_)), "{err:?}");
        }
    }
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
        0o644
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"content");

    // 2. Agent with `read` + `write`, where a gate blocks `write` on target.txt,
    //    cannot bypass the gate via O_RDONLY + fchmod/fchown/futimes.
    struct WriteDenyingGate(Mutex<Vec<ToolGateCall>>);
    #[async_trait]
    impl ToolGate for WriteDenyingGate {
        async fn check(&self, call: &ToolGateCall) -> anyhow::Result<GateDecision> {
            self.0.lock().unwrap().push(call.clone());
            if call.name == "write" {
                Ok(GateDecision::Deny {
                    reason: "writes blocked".into(),
                })
            } else {
                Ok(GateDecision::Allow)
            }
        }
    }

    let gate = Arc::new(WriteDenyingGate(Mutex::new(Vec::new())));
    let mut gated = invocation(&files_registry(&["read", "write"]));
    gated.cwd = dir.path().to_path_buf();
    gated.gates.push(gate.clone());
    let gated_host = host(gated);
    let Response::Fd(fd) = gated_host
        .fs(Request::Open {
            path: "target.txt".into(),
            flags: libc::O_RDONLY,
            mode: 0,
        })
        .await
        .unwrap()
    else {
        panic!("open returns a handle");
    };
    for (req, expected_fs) in [
        (Request::Fchmod { fd, mode: 0o755 }, "fchmod"),
        (
            Request::Fchown {
                fd,
                uid: u32::MAX,
                gid: u32::MAX,
            },
            "fchown",
        ),
        (
            Request::Futimes {
                fd,
                atime: Time { sec: 1000, nsec: 0 },
                mtime: Time { sec: 1000, nsec: 0 },
            },
            "futime",
        ),
    ] {
        let err = gated_host.fs(req).await.unwrap_err();
        assert!(matches!(err, Error::Denied(_)), "{err:?}");
        let calls = gate.0.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.name, "write");
        let args: Value = serde_json::from_str(&last.args).unwrap();
        assert_eq!(args["fs"], expected_fs);
        assert_eq!(args["path"], file.to_string_lossy().as_ref());
    }
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[tokio::test]
async fn symlink_exposes_resolved_target_to_gates_and_audit_trace() {
    use crate::fs_op::{Error, Request};

    let root = tempfile::tempdir().unwrap();
    let proj = root.path().join("proj");
    std::fs::create_dir_all(proj.join("sub")).unwrap();
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, "secret").unwrap();

    struct ProjectOnlyGate {
        proj: std::path::PathBuf,
        calls: Mutex<Vec<ToolGateCall>>,
    }
    #[async_trait]
    impl ToolGate for ProjectOnlyGate {
        async fn check(&self, call: &ToolGateCall) -> anyhow::Result<GateDecision> {
            self.calls.lock().unwrap().push(call.clone());
            let args: Value = serde_json::from_str(&call.args).unwrap();
            let path = std::path::Path::new(args["path"].as_str().unwrap());
            if path.starts_with(&self.proj) {
                Ok(GateDecision::Allow)
            } else {
                Ok(GateDecision::Deny {
                    reason: "outside project".into(),
                })
            }
        }
    }

    let gate = Arc::new(ProjectOnlyGate {
        proj: proj.clone(),
        calls: Mutex::new(Vec::new()),
    });
    let mut inv = invocation(&files_registry(&["read", "write"]));
    inv.cwd = proj.clone();
    inv.gates.push(gate.clone());
    let h = host(inv);

    // Relative target escaping project via `../..` is resolved against the link's parent.
    let err = h
        .fs(Request::Symlink {
            target: "../../outside.txt".into(),
            path: "sub/link".into(),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Denied(_)), "{err:?}");
    assert!(!proj.join("sub/link").exists());
    {
        let calls = gate.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let first: Value = serde_json::from_str(&calls[0].args).unwrap();
        assert_eq!(first["fs"], "symlink");
        assert_eq!(
            first["path"],
            proj.join("sub/link").to_string_lossy().as_ref()
        );
        assert_eq!(first["other_path"], outside.to_string_lossy().as_ref());
        let second: Value = serde_json::from_str(&calls[1].args).unwrap();
        assert_eq!(second["path"], outside.to_string_lossy().as_ref());
        assert_eq!(
            second["other_path"],
            proj.join("sub/link").to_string_lossy().as_ref()
        );
    }

    // In-project symlink succeeds and records `other_path` in the execution trace.
    std::fs::write(proj.join("inside.txt"), "ok").unwrap();
    h.fs(Request::Symlink {
        target: "../inside.txt".into(),
        path: "sub/in_link".into(),
    })
    .await
    .unwrap();
    let collected = h.collected.lock().unwrap();
    let trace_args: Value =
        serde_json::from_str(&collected.trace.last().unwrap().arguments).unwrap();
    assert_eq!(trace_args["fs"], "symlink");
    assert_eq!(
        trace_args["path"],
        proj.join("sub/in_link").to_string_lossy().as_ref()
    );
    assert_eq!(
        trace_args["other_path"],
        proj.join("inside.txt").to_string_lossy().as_ref()
    );
}

fn schedule_change(name: &str) -> crate::tool::ScheduleChange {
    crate::tool::ScheduleChange {
        action: crate::tool::ScheduleAction::Created,
        id: name.into(),
        name: name.into(),
        timing: crate::tool::ScheduleTiming::At("2027-01-19T14:30:00+01:00".into()),
        target: crate::tool::ScheduleTarget::New,
        message: "Check the build.".into(),
        state: crate::tool::ScheduleState::Active,
        next_at: None,
        upcoming: Vec::new(),
        changed: Vec::new(),
        previous: None,
    }
}

/// A host whose `sched.make` reports the change it was asked for: one per
/// call, or `count` of them; the call named `hold` waits for `release`.
struct Scheduling {
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Host for Scheduling {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "sched.make".into(),
            description: "test".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            mcp: None,
        }]
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_with_effects(name, args).await.0
    }
    async fn call_with_effects(
        &self,
        _: &str,
        args: Value,
    ) -> (Result<Value, String>, Vec<HostEffect>) {
        let name = args["name"].as_str().unwrap().to_owned();
        self.entered.send(name.clone()).unwrap();
        if name == "hold" {
            self.release.notified().await;
        }
        let count = args["count"].as_u64().unwrap_or(1) as usize;
        let changes = (0..count)
            .map(|i| {
                HostEffect::Schedule(schedule_change(&if count == 1 {
                    name.clone()
                } else {
                    format!("{name}{i}")
                }))
            })
            .collect();
        (Ok(json!(null)), changes)
    }
}

fn scheduling_host(
    registry: &Registry,
) -> (
    Arc<InvocationHost>,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    Arc<tokio::sync::Notify>,
) {
    let mut invocation = invocation(registry);
    let (entered, entering) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let extension: Arc<dyn Host> = Arc::new(Scheduling {
        entered,
        release: release.clone(),
    });
    invocation.extension_operations = extension.operations();
    invocation.extension = Some(extension);
    (Arc::new(host(invocation)), entering, release)
}

const SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

/// Schedule changes keep the order their calls reached the host, past the
/// itemized trace and whatever order they settle in; at most the limit is
/// held while calls settle, the earliest kept and the rest counted. Run with
/// the held change itemized (later ones counted) and with all of them counted.
#[tokio::test]
async fn schedule_changes_keep_call_order_past_the_trace_and_the_limit() {
    for prefill in [TRACE_CALLS - 1, TRACE_CALLS] {
        keeps_call_order_after(prefill).await;
    }
}

async fn keeps_call_order_after(prefill: usize) {
    let registry = Registry::new();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("echo"))
        .unwrap();
    let (host, mut entering, release) = scheduling_host(&registry);
    for i in 0..prefill {
        host.call("echo", json!({"value": i})).await.unwrap();
    }
    tokio::time::timeout(SETTLE, async {
        // The first change waits; seventeen later ones settle before it.
        let mut calls = Vec::new();
        for name in std::iter::once("hold".to_owned()).chain((1..18).map(|i| format!("c{i:02}"))) {
            let host = host.clone();
            let args = json!({"name": name});
            calls.push(tokio::spawn(
                async move { host.call("sched.make", args).await },
            ));
            assert_eq!(
                entering.recv().await.as_deref(),
                Some(name.as_str()),
                "{name} never reached the host"
            );
        }
        for call in calls.drain(1..) {
            call.await.unwrap().unwrap();
        }
        // Seventeen settled, sixteen held: the latest settled is only counted.
        assert_eq!(host.collected.lock().unwrap().schedules.len(), 16);
        release.notify_one();
        calls.pop().unwrap().await.unwrap().unwrap();
        assert_eq!(host.collected.lock().unwrap().schedules.len(), 16);
        // A later batch over the limit adds to what was already counted.
        host.call("sched.make", json!({"name": "batch", "count": 18}))
            .await
            .unwrap();
        assert_eq!(host.collected.lock().unwrap().schedules.len(), 16);
    })
    .await
    .expect("the calls settle");
    {
        let collected = host.collected.lock().unwrap();
        assert_eq!(collected.trace.len(), TRACE_CALLS);
        let held_itemized = collected.trace.last().unwrap().arguments.contains("hold");
        assert_eq!(held_itemized, prefill < TRACE_CALLS, "{prefill}");
    }
    let (kept, omitted) = host.collected.lock().unwrap().schedules.take();
    let names: Vec<_> = kept.iter().map(|change| change.name.as_str()).collect();
    let mut expected = vec!["hold".to_owned()];
    expected.extend((1..16).map(|i| format!("c{i:02}")));
    assert_eq!(names, expected);
    assert_eq!(omitted, 2 + 18);
}

/// A call that reaches the host first but the audit second keeps the
/// audit's place: the order is the audit's, not the order calls started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_changes_follow_the_audit_not_the_start() {
    let registry = Registry::new();
    let (host, mut entering, _release) = scheduling_host(&registry);
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    tokio::time::timeout(SETTLE, async {
        // "first" starts first and waits just before the audit records it;
        // only then does "second" start.
        let first = tokio::spawn(BEFORE_BEGIN.scope(gate.clone(), {
            let host = host.clone();
            async move { host.call("sched.make", json!({"name": "first"})).await }
        }));
        gate.0.notified().await;
        let second = tokio::spawn({
            let host = host.clone();
            async move { host.call("sched.make", json!({"name": "second"})).await }
        });
        assert_eq!(entering.recv().await.as_deref(), Some("second"));
        gate.1.notify_one();
        assert_eq!(entering.recv().await.as_deref(), Some("first"));
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    })
    .await
    .expect("the calls settle");
    let audit: Vec<String> = host
        .collected
        .lock()
        .unwrap()
        .trace
        .iter()
        .map(|call| {
            serde_json::from_str::<Value>(&call.arguments).unwrap()["name"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(audit, ["second", "first"]);
    let (kept, _) = host.collected.lock().unwrap().schedules.take();
    let names: Vec<_> = kept.into_iter().map(|change| change.name).collect();
    assert_eq!(names, audit);
}

/// One host call reporting more than the limit keeps its first ones, in
/// order, and counts the rest; a result over the limit does the same.
#[tokio::test]
async fn a_batch_over_the_limit_keeps_its_first_changes() {
    let registry = Registry::new();
    let (host, _entering, _release) = scheduling_host(&registry);
    tokio::time::timeout(
        SETTLE,
        host.call("sched.make", json!({"name": "batch", "count": 18})),
    )
    .await
    .expect("the call settles")
    .unwrap();
    let (kept, omitted) = host.collected.lock().unwrap().schedules.take();
    let names: Vec<_> = kept.iter().map(|change| change.name.clone()).collect();
    assert_eq!(
        names,
        (0..16).map(|i| format!("batch{i}")).collect::<Vec<_>>()
    );
    assert_eq!(omitted, 2);
    let many = (0..18).map(|i| schedule_change(&i.to_string())).collect();
    let done = Done::ok("").with_schedules(many, 1);
    assert_eq!(done.schedules().last().unwrap().name, "15");
    assert_eq!(done.schedules_omitted(), 3);
}

/// A change's text is clipped on a character boundary in a presentation.
#[test]
fn a_presentation_clips_schedule_text_on_character_boundaries() {
    // One ASCII byte first: each limit falls inside a two-byte character.
    let mut change = schedule_change(&format!("x{}", "ü".repeat(1000)));
    change.message = format!("x{}", "ä".repeat(8000));
    change.previous = Some(Box::new(crate::tool::SchedulePrevious {
        name: format!("x{}", "ö".repeat(1000)),
        timing: change.timing.clone(),
        target: change.target.clone(),
        message: format!("x{}", "ß".repeat(8000)),
    }));
    let execution: crate::tool::CodeExecution = serde_json::from_value(json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    execution.schedules = vec![change];
    let crate::tool::ToolPresentation::CodeExecution(bounded) =
        crate::tool::ToolPresentation::CodeExecution(execution).bounded()
    else {
        unreachable!()
    };
    let change = &bounded.schedules[0];
    assert_eq!(change.name, format!("x{}", "ü".repeat(511)));
    assert_eq!(change.message, format!("x{}", "ä".repeat(4095)));
    let was = change.previous.as_deref().unwrap();
    assert_eq!(was.name, format!("x{}", "ö".repeat(511)));
    assert_eq!(was.message, format!("x{}", "ß".repeat(4095)));
}

/// A host call whose value breaks its output schema fails, and what it
/// reported is not kept.
#[tokio::test]
async fn an_invalid_host_value_keeps_no_effect() {
    struct Invalid;
    #[async_trait]
    impl Host for Invalid {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "sched.make".into(),
                description: "test".into(),
                input_schema: json!({"type":"object"}),
                output_schema: Some(json!({"type":"integer"})),
                mcp: None,
            }]
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            unreachable!("called through call_with_effects")
        }
        async fn call_with_effects(
            &self,
            _: &str,
            _: Value,
        ) -> (Result<Value, String>, Vec<HostEffect>) {
            (
                Ok(json!("not an integer")),
                vec![HostEffect::Schedule(schedule_change("lost"))],
            )
        }
    }
    let registry = Registry::new();
    let mut invocation = invocation(&registry);
    let extension: Arc<dyn Host> = Arc::new(Invalid);
    invocation.extension_operations = extension.operations();
    invocation.extension = Some(extension);
    let host = host(invocation);
    let error = host.call("sched.make", json!({})).await.unwrap_err();
    assert!(error.contains("invalid host output"), "{error}");
    assert_eq!(
        host.collected.lock().unwrap().schedules.take(),
        (Vec::new(), 0)
    );
}

/// A tool that reports loading the skill it is named, as the skills tool
/// does once its fact is accepted; `hold` waits for `release`.
struct Loads {
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Tool for Loads {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let name = args["name"].as_str().unwrap().to_owned();
        if name == "hold" {
            self.release.notified().await;
        }
        let load = crate::tool::SkillLoad {
            id: format!("/skills/{name}/SKILL.md"),
            name,
            description: String::new(),
            directory: String::new(),
            revision: "0".repeat(64),
            bytes: 1,
            instructions: "x".into(),
        };
        ToolOut::Done(Done::ok("loaded").with_skills(vec![load], 0))
    }
}

/// Skill loads keep the audit's order past the itemized trace whatever order
/// they settle in, at most sixteen are held, and the rest are counted.
#[tokio::test]
async fn skill_loads_keep_call_order_and_count_past_the_limit() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("echo"))
        .unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    registry
        .register(
            Arc::new(Loads { release: release.clone() }),
            ToolDef {
                name: "load".into(),
                description: "load".into(),
                parameters: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let host = Arc::new(host(invocation(&registry)));
    for i in 0..TRACE_CALLS {
        host.call("echo", json!({"value": i})).await.unwrap();
    }
    tokio::time::timeout(SETTLE, async {
        let held = tokio::spawn({
            let host = host.clone();
            async move { host.call("load", json!({"name": "hold"})).await }
        });
        // The held call is in the audit before the later ones start.
        while host.collected.lock().unwrap().omitted.calls < 1 {
            tokio::task::yield_now().await;
        }
        for i in 1..18 {
            host.call("load", json!({"name": format!("s{i:02}")}))
                .await
                .unwrap();
            assert!(host.collected.lock().unwrap().skills.len() <= 16);
        }
        release.notify_one();
        held.await.unwrap().unwrap();
    })
    .await
    .expect("the calls settle");
    let (kept, omitted) = host.collected.lock().unwrap().skills.take();
    let names: Vec<_> = kept.iter().map(|load| load.name.as_str()).collect();
    let mut expected = vec!["hold".to_owned()];
    expected.extend((1..16).map(|i| format!("s{i:02}")));
    assert_eq!(names, expected);
    assert_eq!(omitted, 2);
    let done = Done::ok("").with_skills(kept, omitted);
    assert_eq!((done.skills().len(), done.skills_omitted()), (16, 2));
}

/// A single result over the skill limit keeps its first loads and counts the
/// rest with what it already counted; a presentation clips oversized text on
/// character boundaries and keeps the whole size.
#[test]
fn skill_loads_are_bounded_in_a_result_and_a_presentation() {
    let load = |name: String, text: String| crate::tool::SkillLoad {
        id: format!("/s/{name}/SKILL.md"),
        name,
        description: String::new(),
        directory: String::new(),
        revision: "0".repeat(64),
        bytes: text.len(),
        instructions: text,
    };
    let many = (0..18).map(|i| load(i.to_string(), "x".into())).collect();
    let done = Done::ok("").with_skills(many, 1);
    assert_eq!(done.skills().last().unwrap().name, "15");
    assert_eq!(done.skills_omitted(), 3);
    let mut long = load("long".into(), format!("x{}", "ä".repeat(6000)));
    long.id = format!("x{}", "ö".repeat(3000));
    long.description = format!("x{}", "ü".repeat(3000));
    let execution: crate::tool::CodeExecution = serde_json::from_value(json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    execution.skills = vec![long.clone()];
    let crate::tool::ToolPresentation::CodeExecution(bounded) =
        crate::tool::ToolPresentation::CodeExecution(execution).bounded()
    else {
        unreachable!()
    };
    let shown = &bounded.skills[0];
    assert_eq!(shown.id, format!("x{}", "ö".repeat(2047)));
    assert_eq!(shown.description, format!("x{}", "ü".repeat(2047)));
    assert_eq!(shown.instructions, format!("x{}", "ä".repeat(4095)));
    assert_eq!(shown.bytes, long.bytes);
    let crate::tool::ToolPresentation::Skills(direct) =
        crate::tool::ToolPresentation::Skills(crate::tool::SkillsPresentation {
            loads: vec![long],
        })
        .bounded()
    else {
        unreachable!()
    };
    assert_eq!(direct.loads[0].instructions.len(), 1 + 4095 * 2);
}

/// A tool that sends the message it is given, as `agents.send` and
/// `agents.ask` do; an awaited one hands its answer (`answer`, or a failure
/// for `fail`) to the execution. `hold` waits for `release` first.
#[derive(Default)]
struct Says {
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Tool for Says {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let body = args["body"].as_str().unwrap().to_owned();
        if body == "hold" {
            self.release.notified().await;
        }
        let to = crate::tool::MessageTarget::Agent("helper".into());
        let mut sent = crate::tool::MessageSent::new(
            to,
            crate::tool::MessageKind::Request,
            body.clone(),
            &body,
        );
        if body == "many" {
            let many = (0..18)
                .map(|i| {
                    crate::tool::MessageSent::new(
                        crate::tool::MessageTarget::Agent("helper".into()),
                        crate::tool::MessageKind::Note,
                        String::new(),
                        &format!("n{i:02}"),
                    )
                })
                .collect();
            return ToolOut::Done(Done::json(Value::Null).with_messages(many, 0));
        }
        let mut ticket = Value::Null;
        if let Some(answer) = args["answer"].as_str() {
            let answer = answer.to_owned();
            let handoffs = Handoffs::current().expect("inside an execution");
            let handoff: Handoff = Box::pin(async move {
                if answer == "fail" {
                    Err("helper was stopped".to_owned())
                } else {
                    Ok(Value::String(answer))
                }
            });
            let put = handoffs.put(handoff).ok().unwrap();
            sent = sent.awaited(None);
            sent.handoff = Some(put);
            ticket = json!(put);
        }
        ToolOut::Done(Done::json(ticket).with_messages(vec![sent], 0))
    }
}

/// Messages keep the audit's order, at most sixteen are held and the rest
/// counted; an awaited one says what its handoff came to if the script took
/// it, and only a kept one's answer is remembered.
#[tokio::test]
async fn messages_keep_call_order_and_say_what_an_awaited_one_came_to() {
    let registry = Registry::new();
    registry
        .register(
            Arc::new(Says::default()),
            ToolDef {
                name: "say".into(),
                description: "say".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let handoffs = Handoffs::new();
    let mut invocation = invocation(&registry);
    invocation.handoffs = Some(handoffs.clone());
    let host = host(invocation);
    host.collected.lock().unwrap().handoffs = Some(handoffs.clone());
    let mut tickets = Vec::new();
    for i in 0..18 {
        let answer = match i {
            0 => json!("all green"),
            1 => json!("fail"),
            2 | 17 => json!("unseen"),
            _ => Value::Null,
        };
        let value = host
            .call("say", json!({"body": format!("m{i:02}"), "answer": answer}))
            .await
            .unwrap();
        tickets.push(value.as_u64());
    }
    // The script awaits the first two and the last; the third it never does.
    for ticket in [tickets[0], tickets[1], tickets[17]] {
        let ticket = ticket.unwrap();
        std::future::poll_fn(|cx| handoffs.poll(ticket, cx))
            .await
            .unwrap()
            .ok();
    }
    handoffs.finish();
    assert_eq!(
        handoffs.take_outcome(tickets[17].unwrap()),
        None,
        "not kept, not remembered"
    );
    let (kept, omitted) = host.collected.lock().unwrap().take_messages();
    let bodies: Vec<_> = kept.iter().map(|m| m.body.as_str()).collect();
    let expected: Vec<_> = (0..16).map(|i| format!("m{i:02}")).collect();
    assert_eq!(bodies, expected);
    assert_eq!(omitted, 2);
    use crate::tool::MessageOutcome;
    assert_eq!(
        kept[0].outcome,
        Some(MessageOutcome::Answer {
            text: "all green".into(),
            bytes: 9
        })
    );
    assert_eq!(
        kept[1].outcome,
        Some(MessageOutcome::Failure("helper was stopped".into()))
    );
    assert!(kept[2].awaited && kept[2].outcome.is_none());
    assert!(!kept[3].awaited);
    assert!(kept.iter().all(|m| m.handoff.is_none()));
    let done = Done::ok("").with_messages(kept, omitted);
    assert_eq!((done.messages().len(), done.messages_omitted()), (16, 2));
}

/// A message and its answer keep 8 KiB each, cut on a character boundary, and
/// their whole sizes; a presentation keeps sixteen.
#[test]
fn messages_are_bounded_in_a_result_and_a_presentation() {
    use crate::tool::{MessageKind, MessageOutcome, MessageSent, MessageTarget};
    let long = format!("x{}", "ä".repeat(6000));
    let sent = MessageSent::new(
        MessageTarget::Session {
            id: "s0123456789ab".into(),
            title: "Docs".into(),
        },
        MessageKind::Request,
        "r1".into(),
        &long,
    )
    .awaited(Some(MessageOutcome::answer(&long)));
    assert_eq!(sent.body, format!("x{}", "ä".repeat(4095)));
    assert_eq!(sent.bytes, long.len());
    assert_eq!(
        sent.outcome,
        Some(MessageOutcome::Answer {
            text: sent.body.clone(),
            bytes: long.len()
        })
    );
    let done = Done::ok("").with_messages(vec![sent.clone(); 18], 1);
    assert_eq!((done.messages().len(), done.messages_omitted()), (16, 3));
    let execution: crate::tool::CodeExecution = serde_json::from_value(json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    let mut unbounded = sent;
    unbounded.body = long.clone();
    unbounded.outcome = Some(MessageOutcome::Failure(long.clone()));
    execution.messages = vec![unbounded; 20];
    execution.messages_omitted = 3;
    let crate::tool::ToolPresentation::CodeExecution(bounded) =
        crate::tool::ToolPresentation::CodeExecution(execution).bounded()
    else {
        unreachable!()
    };
    assert_eq!(bounded.messages.len(), 16);
    assert_eq!(
        bounded.messages_omitted,
        3 + 4,
        "the four dropped are counted"
    );
    assert_eq!(bounded.messages[0].body.len(), 1 + 4095 * 2);
    // A failure cut short says how much is missing, within the bound.
    let Some(MessageOutcome::Failure(reason)) = &bounded.messages[0].outcome else {
        panic!("a failure")
    };
    assert!(reason.len() <= 8 * 1024, "{}", reason.len());
    assert!(reason.starts_with("xää"));
    let kept = reason.split("\n… ").next().unwrap().len();
    assert!(
        reason.ends_with(&format!("\n… {} more bytes", long.len() - kept)),
        "{reason}"
    );
    // Bounding again changes nothing.
    let again = crate::tool::ToolPresentation::CodeExecution(bounded.clone()).bounded();
    assert_eq!(
        again,
        crate::tool::ToolPresentation::CodeExecution(bounded.clone())
    );
    // A message's handoff ticket is not part of it: never serialized with it.
    let mut ticketed = bounded.messages[0].clone();
    ticketed.handoff = Some(7);
    let json = serde_json::to_value(&ticketed).unwrap();
    assert!(json.get("handoff").is_none(), "{json}");
    let back: MessageSent = serde_json::from_value(json).unwrap();
    assert_eq!(back.handoff, None);
}

/// The audit's order decides which messages are kept, not the order calls
/// settle in: a message whose call reached the host first but settled last
/// displaces a later one, whose taken answer is then forgotten.
#[tokio::test]
async fn a_message_settling_late_displaces_a_later_one_and_its_answer() {
    let registry = Registry::new();
    let says = Arc::new(Says::default());
    let release = says.release.clone();
    registry
        .register(
            says,
            ToolDef {
                name: "say".into(),
                description: "say".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let handoffs = Handoffs::new();
    let mut invocation = invocation(&registry);
    invocation.handoffs = Some(handoffs.clone());
    let host = Arc::new(host(invocation));
    host.collected.lock().unwrap().handoffs = Some(handoffs.clone());
    tokio::time::timeout(SETTLE, async {
        let held = tokio::spawn({
            let host = host.clone();
            async move { host.call("say", json!({"body": "hold"})).await }
        });
        while host.collected.lock().unwrap().trace.is_empty() {
            tokio::task::yield_now().await;
        }
        let mut last = None;
        for i in 1..=16 {
            let value = host
                .call("say", json!({"body": format!("m{i:02}"), "answer": "late"}))
                .await
                .unwrap();
            last = value.as_u64();
        }
        // The script takes the last one's answer while it is still kept.
        let last = last.unwrap();
        std::future::poll_fn(|cx| handoffs.poll(last, cx))
            .await
            .unwrap()
            .unwrap();
        release.notify_one();
        held.await.unwrap().unwrap();
        handoffs.finish();
        assert_eq!(handoffs.take_outcome(last), None, "displaced, so forgotten");
    })
    .await
    .expect("the calls settle");
    let (kept, omitted) = host.collected.lock().unwrap().take_messages();
    let bodies: Vec<_> = kept.iter().map(|m| m.body.as_str()).collect();
    let mut expected = vec!["hold".to_owned()];
    expected.extend((1..16).map(|i| format!("m{i:02}")));
    assert_eq!(bodies, expected);
    assert_eq!(omitted, 1);
    assert!(kept.iter().all(|m| m.outcome.is_none()));
}

/// What a watched ticket is remembered as is bounded when it is taken, not
/// when the execution ends.
#[test]
fn a_watched_answer_is_kept_bounded() {
    let handoffs = Handoffs::new();
    let long = "a".repeat(900 * 1024);
    let value = Value::String(long.clone());
    let ticket = handoffs
        .put(Box::pin(async move { Ok(value) }))
        .ok()
        .unwrap();
    handoffs.watch(ticket);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(handoffs.poll(ticket, &mut cx).is_ready());
    let Some(crate::tool::MessageOutcome::Answer { text, bytes }) = handoffs.take_outcome(ticket)
    else {
        panic!("an answer")
    };
    assert_eq!((text.len(), bytes), (8 * 1024, long.len()));
    assert!(
        text.capacity() <= 8 * 1024,
        "only what is kept is allocated"
    );
    assert_eq!(handoffs.take_outcome(ticket), None, "read once");
}

/// A host for a script's session messages: `note` is sent, `answered` is
/// sent and answered, `fails` is sent and its wait fails, `forever` is sent
/// and its wait never ends.
struct Sessions {
    waiting: tokio::sync::mpsc::UnboundedSender<()>,
}
#[async_trait]
impl Host for Sessions {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "sessions.ask".into(),
            description: "test".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            mcp: None,
        }]
    }
    async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
        unreachable!("called through call_with_effects")
    }
    async fn call_with_effects(
        &self,
        _: &str,
        args: Value,
    ) -> (Result<Value, String>, Vec<HostEffect>) {
        use crate::tool::{MessageKind, MessageOutcome, MessageSent, MessageTarget};
        let body = args["body"].as_str().unwrap();
        let note = body.starts_with("note");
        let sent = MessageSent::new(
            MessageTarget::Session {
                id: "s0123456789ab".into(),
                title: "Docs".into(),
            },
            if note {
                MessageKind::Note
            } else {
                MessageKind::Request
            },
            if note {
                String::new()
            } else {
                format!("r-{body}")
            },
            body,
        );
        if note {
            return (
                Ok(json!({"status":"queued"})),
                vec![HostEffect::Message(sent)],
            );
        }
        match body {
            "forever" => {
                let _ = self.waiting.send(());
                std::future::pending::<()>().await;
                unreachable!()
            }
            "answered" => {
                let answered = sent.awaited(Some(MessageOutcome::answer("yes")));
                (Ok(json!("yes")), vec![HostEffect::Message(answered)])
            }
            _ => {
                let failed = sent.awaited(Some(MessageOutcome::failure("owner lost")));
                (Err("owner lost".into()), vec![HostEffect::Message(failed)])
            }
        }
    }
}

/// A script over [`Sessions`]: `notes` notes, then (with `asks`) an answered
/// ask, a failed one, and one it ends while it still waits, ending as `end`
/// says (`ok`, or an error as a timeout ends it).
struct SessionScript(tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<()>>);
#[async_trait]
impl Coordinator for SessionScript {
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        for i in 0..args["notes"].as_u64().unwrap_or(0) {
            host.call("sessions.ask", json!({"body": format!("note{i:02}")}))
                .await?;
        }
        if args["asks"] == true {
            host.call("sessions.ask", json!({"body": "answered"}))
                .await?;
            let failed = host.call("sessions.ask", json!({"body": "fails"})).await;
            assert_eq!(failed.unwrap_err(), "owner lost");
            let waiting = tokio::spawn({
                let host = host.clone();
                async move { host.call("sessions.ask", json!({"body": "forever"})).await }
            });
            self.0.lock().await.recv().await.unwrap();
            // The script ends: what it still awaited is dropped with it.
            waiting.abort();
        }
        match args["end"].as_str() {
            Some("timeout") => Err("wall time limit exceeded".into()),
            _ => Ok(json!("done")),
        }
    }
}
#[async_trait]
impl Tool for SessionScript {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        panic!("coordinator bypassed host")
    }
}

fn session_invocation(registry: &Registry) -> Invocation {
    let (waiting, waits) = tokio::sync::mpsc::unbounded_channel();
    registry
        .register(
            Arc::new(SessionScript(tokio::sync::Mutex::new(waits))),
            ToolDef {
                name: "script".into(),
                description: "script".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let mut invocation = invocation(registry);
    let extension: Arc<dyn Host> = Arc::new(Sessions { waiting });
    invocation.extension_operations = extension.operations();
    invocation.extension = Some(extension);
    invocation
}

/// A script that sends a note, has an ask answered and one fail, and ends
/// while another ask still waits: its result shows the settled ones in call
/// order, the failed one with why, whether it returned or a timeout ended it.
/// The one left waiting never settled, so it shows no card (a known limit:
/// the call's audit entry stays uncertain).
#[tokio::test]
async fn a_scripts_result_shows_session_messages_whatever_became_of_them() {
    for end in ["ok", "timeout"] {
        let registry = Registry::new();
        let invocation = session_invocation(&registry);
        let args = json!({"notes": 1, "asks": true, "end": end}).to_string();
        let done = tokio::time::timeout(
            SETTLE,
            finish(invocation.admit("script", &args, false).await),
        )
        .await
        .expect("the script ends");
        assert_eq!(done.is_error, end == "timeout", "{}", done.text);
        use crate::tool::{MessageKind, MessageOutcome};
        let seen: Vec<_> = done
            .messages()
            .iter()
            .map(|m| (m.kind, m.request.as_str(), m.awaited, m.outcome.clone()))
            .collect();
        assert_eq!(
            seen,
            [
                (MessageKind::Note, "", false, None),
                (
                    MessageKind::Request,
                    "r-answered",
                    true,
                    Some(MessageOutcome::answer("yes"))
                ),
                (
                    MessageKind::Request,
                    "r-fails",
                    true,
                    Some(MessageOutcome::failure("owner lost"))
                ),
            ],
            "{end}"
        );
        assert_eq!(done.messages_omitted(), 0);
        assert!(done.execution_trace()[3].result.starts_with("[uncertain:"));
    }
}

/// A script that sends more than a result holds: the first sixteen by call
/// order, the rest counted.
#[tokio::test]
async fn a_scripts_result_counts_the_messages_it_does_not_list() {
    let registry = Registry::new();
    let invocation = session_invocation(&registry);
    let done = finish(
        invocation
            .admit("script", &json!({"notes": 18}).to_string(), false)
            .await,
    )
    .await;
    let bodies: Vec<_> = done.messages().iter().map(|m| m.body.clone()).collect();
    assert_eq!(
        bodies,
        (0..16).map(|i| format!("note{i:02}")).collect::<Vec<_>>()
    );
    assert_eq!(done.messages_omitted(), 2);
}

/// A nested call that sends more than it lists: its count reaches the
/// execution with the messages it listed.
#[tokio::test]
async fn a_calls_own_count_of_messages_reaches_the_execution() {
    let registry = Registry::new();
    registry
        .register(
            Arc::new(Says::default()),
            ToolDef {
                name: "say".into(),
                description: "say".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let host = host(invocation(&registry));
    host.call("say", json!({"body": "many"})).await.unwrap();
    let (kept, omitted) = host.collected.lock().unwrap().take_messages();
    let bodies: Vec<_> = kept.iter().map(|m| m.body.clone()).collect();
    assert_eq!(
        bodies,
        (0..16).map(|i| format!("n{i:02}")).collect::<Vec<_>>()
    );
    assert_eq!(omitted, 2);
}

/// A settled call's audit entry, as it is published, says how many images it
/// returned, so an execution cancelled right after keeps the right count.
#[tokio::test]
async fn a_settled_calls_published_audit_counts_its_images() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Pictures), definition("picture"))
        .unwrap();
    let invocation = invocation(&registry);
    let audit = invocation.audit.clone();
    let generation = invocation.generation;
    let host = host(invocation);
    host.call("picture", json!({"value": 1})).await.unwrap();
    let records = audit.drain(generation);
    let crate::session::SessionRecord::Execution(trace) = records.last().unwrap() else {
        panic!("{records:?}")
    };
    assert_eq!(trace.calls[0].images, 1);
}

struct Pictures;
#[async_trait]
impl Tool for Pictures {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let mut done = Done::ok("drawn");
        done.images.push(crate::item::Image {
            media_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        });
        ToolOut::Done(done)
    }
}

/// Every call an execution records, as a journal's log would get them.
#[derive(Default)]
struct MemoryLog(Mutex<Vec<crate::call_log::LoggedCall>>);
impl crate::call_log::CallLog for MemoryLog {
    fn begin(&self, execution: &str) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .retain(|call| call.execution != execution);
        Ok(())
    }
    fn append(&self, calls: &[crate::call_log::LoggedCall]) -> anyhow::Result<()> {
        self.0.lock().unwrap().extend_from_slice(calls);
        Ok(())
    }
    fn page(
        &self,
        _: &str,
        _: Option<&crate::call_log::CallFilter>,
        _: usize,
        _: usize,
    ) -> anyhow::Result<Option<crate::call_log::CallPage>> {
        Ok(None)
    }
}

struct Many;
#[async_trait]
impl Coordinator for Many {
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        for value in 0..args["calls"].as_i64().unwrap() {
            host.call("echo", json!({ "value": value })).await?;
        }
        // One that fails, past the itemized prefix too.
        let _ = host.call("echo", json!({"value":"wrong"})).await;
        Ok(Value::Null)
    }
}
#[async_trait]
impl Tool for Many {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

#[tokio::test]
async fn every_call_of_a_long_execution_reaches_the_call_log_with_its_group() {
    let registry = Registry::new();
    registry
        .register(Arc::new(Echo(Arc::default())), definition("echo"))
        .unwrap();
    let mut def = definition("many");
    def.parameters = json!({"type":"object"});
    registry.register(Arc::new(Many), def).unwrap();
    let invocation = invocation(&registry);
    let log = Arc::new(MemoryLog::default());
    invocation
        .calls
        .attach(invocation.generation, Some(log.clone()));
    let done = finish(invocation.admit("many", r#"{"calls":200}"#, false).await).await;
    assert_eq!(done.execution_trace().len(), TRACE_CALLS);
    // Flushed when the execution ended, off the executor.
    for _ in 0..200 {
        if log.0.lock().unwrap().len() == 201 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let mut calls = log.0.lock().unwrap().clone();
    calls.sort_by_key(|call| call.ordinal);
    assert_eq!(
        calls.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        (0..201).collect::<Vec<_>>()
    );
    assert!(calls.iter().all(|c| c.execution == invocation.call_id));
    assert_eq!(calls[150].arguments, r#"{"value":150}"#);
    assert!(calls[150].result.contains("150"));
    assert!(calls[150].elapsed_ms.is_some());
    assert_eq!(
        calls[150].groups,
        [crate::call_log::CallGroup {
            kind: crate::tool::ActivityKind::Tool,
            name: Some("echo".into()),
        }]
    );
    assert!(calls[200].is_error && !calls[199].is_error);

    // Another script under the same call id (some providers repeat ids):
    // the log keeps only its calls.
    finish(invocation.admit("many", r#"{"calls":2}"#, false).await).await;
    let logged = || log.0.lock().unwrap().len();
    for _ in 0..200 {
        if logged() == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let mut calls = log.0.lock().unwrap().clone();
    calls.sort_by_key(|call| call.ordinal);
    assert_eq!(
        calls.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(calls[1].arguments, r#"{"value":1}"#);
}

struct SpawnsAndLeaves(Arc<tokio::sync::Notify>);
#[async_trait]
impl Coordinator for SpawnsAndLeaves {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        let mut spawned = host
            .spawn("child_process.spawn", process_request("exit 3"), ALL_PIPES)
            .await?
            .map_err(|errno| errno.to_string())?;
        events_of(&mut spawned).await;
        // A child still running when the script returns; it dies with its
        // handle, after the script ended.
        let _running = host
            .spawn(
                "child_process.spawn",
                process_request("exec sleep 30"),
                ALL_PIPES,
            )
            .await?
            .map_err(|errno| errno.to_string())?;
        // A call left running when the script returns.
        let leaf = host.clone();
        tokio::spawn(async move { leaf.call("hang", json!({"value":1})).await });
        self.0.notified().await;
        Ok(Value::Null)
    }
}
#[async_trait]
impl Tool for SpawnsAndLeaves {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

#[tokio::test]
async fn the_call_log_records_streaming_children_as_they_exited_or_started_and_a_call_cut_off_as_unsettled()
 {
    let dir = tempfile::tempdir().unwrap();
    let registry = bash_registry();
    let started = Arc::new(tokio::sync::Notify::new());
    registry
        .register(
            Arc::new(Hanging {
                started: started.clone(),
                dropped: Arc::default(),
            }),
            definition("hang"),
        )
        .unwrap();
    let mut def = definition("leaves");
    def.parameters = json!({"type":"object"});
    registry
        .register(Arc::new(SpawnsAndLeaves(started)), def)
        .unwrap();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().to_path_buf();
    let log = Arc::new(MemoryLog::default());
    invocation
        .calls
        .attach(invocation.generation, Some(log.clone()));
    finish(invocation.admit("leaves", "{}", false).await).await;
    for _ in 0..200 {
        if log.0.lock().unwrap().len() == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // Its exit, after the script ended, records nothing more.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let mut calls = log.0.lock().unwrap().clone();
    calls.sort_by_key(|call| call.ordinal);
    assert_eq!(calls.len(), 3, "{calls:?}");
    let child = &calls[0];
    assert_eq!(child.name, "child_process.spawn");
    assert!(
        child.is_error && child.result.contains(r#""status":3"#),
        "{child:?}"
    );
    assert_eq!(child.groups[0].kind, crate::tool::ActivityKind::Command);
    let running = &calls[1];
    assert!(
        !running.is_error && running.result.contains("pid"),
        "{running:?}"
    );
    assert!(!running.result.contains("status"), "{running:?}");
    let cut = &calls[2];
    assert_eq!(cut.name, "hang");
    assert!(
        cut.is_error && cut.result == UNSETTLED && cut.elapsed_ms.is_none(),
        "{cut:?}"
    );
}

/// A leaf that runs until released, like a server or `tail -f`.
struct Serve {
    started: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
}
#[async_trait]
impl Tool for Serve {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        let started = self.started.clone();
        let release = self.release.clone();
        let quick = args["value"] == 0;
        ToolOut::foreground(async move {
            if quick {
                return Done::ok("quick");
            }
            started.add_permits(1);
            release.acquire().await.unwrap().forget();
            Done::ok("served")
        })
    }
}

/// A script that awaits one nested `serve` call.
struct AwaitServe;
#[async_trait]
impl Coordinator for AwaitServe {
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        host.call("serve", json!({"value": args["value"]})).await
    }
}
#[async_trait]
impl Tool for AwaitServe {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

/// Issue #129: a full set of background scripts, each awaiting a nested call
/// that never ends, must not keep a later script's nested call from running.
#[tokio::test]
async fn nested_calls_of_background_scripts_do_not_starve_later_foreground_calls() {
    let registry = Registry::new();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    registry
        .register(
            Arc::new(Serve {
                started: started.clone(),
                release: release.clone(),
            }),
            definition("serve"),
        )
        .unwrap();
    let mut def = definition("script");
    def.asyncness = Async::Sometimes;
    registry.register(Arc::new(AwaitServe), def).unwrap();
    let invocation = invocation(&registry);
    for _ in 0..crate::task::MAX_RUNNING {
        let batch =
            crate::scheduling::Batch::new(1, invocation.inbox.clone(), invocation.tasks.clone());
        let args = r#"{"value":1,"background":true}"#;
        let out = invocation.admit("script", args, false).await;
        let receipt = batch.resolve("script", args, out).await;
        assert!(receipt.text.contains("future_id"), "{}", receipt.text);
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        started
            .acquire_many(crate::task::MAX_RUNNING as u32)
            .await
            .unwrap()
            .forget();
    })
    .await
    .expect("the background scripts' nested calls did not start");
    let batch =
        crate::scheduling::Batch::new(1, invocation.inbox.clone(), invocation.tasks.clone());
    let args = r#"{"value":0}"#;
    let out = invocation.admit("script", args, false).await;
    let done = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        batch.resolve("script", args, out),
    )
    .await
    .expect("background scripts' nested calls starved a later nested call");
    assert!(done.text.contains("quick"), "{}", done.text);
    release.add_permits(crate::task::MAX_RUNNING);
}

/// Issue #129 through a real handoff: scripts awaiting endless commands are
/// handed off on human input while those commands run; the
/// commands give their foreground permits back, so a later script's nested
/// call still runs.
#[tokio::test(start_paused = true)]
async fn nested_calls_running_when_their_script_is_handed_off_free_the_foreground_pool() {
    let registry = Registry::new();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    registry
        .register(
            Arc::new(Serve {
                started: started.clone(),
                release: release.clone(),
            }),
            definition("serve"),
        )
        .unwrap();
    let mut def = definition("script");
    def.asyncness = Async::Sometimes;
    registry.register(Arc::new(AwaitServe), def).unwrap();
    let invocation = invocation(&registry);
    let scripts = (0..crate::task::MAX_RUNNING).map(|_| {
        let invocation = invocation.clone();
        async move {
            let batch = crate::scheduling::Batch::new(
                1,
                invocation.inbox.clone(),
                invocation.tasks.clone(),
            );
            let args = r#"{"value":1}"#;
            let out = invocation.admit("script", args, false).await;
            batch.resolve("script", args, out).await
        }
    });
    let input = async {
        started
            .acquire_many(crate::task::MAX_RUNNING as u32)
            .await
            .unwrap()
            .forget();
        invocation.inbox.push_user("check on progress");
    };
    let (receipts, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(futures_util::future::join_all(scripts), input)
    })
    .await
    .expect("commands did not start or hand off");
    assert_eq!(invocation.inbox.drain().len(), 1);
    for receipt in &receipts {
        assert!(
            receipt.text.contains("human input arrived"),
            "{}",
            receipt.text
        );
    }
    let batch =
        crate::scheduling::Batch::new(1, invocation.inbox.clone(), invocation.tasks.clone());
    let args = r#"{"value":0}"#;
    let out = invocation.admit("script", args, false).await;
    let done = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        batch.resolve("script", args, out),
    )
    .await
    .expect("handed-off scripts' running nested calls kept their foreground permits");
    assert!(done.text.contains("quick"), "{}", done.text);
    release.add_permits(crate::task::MAX_RUNNING);
}
