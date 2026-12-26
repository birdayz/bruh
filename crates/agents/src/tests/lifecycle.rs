//! Ending an agent ends what it started: delete, the owner's shutdown, and
//! the owner's drop each take the agent's operations and processes with it.
//! Stopping a turn does not.
use super::*;
use bruh_core::process::{GRACE, group_exists};
use bruh_core::task::Activity;

/// Builds like [`Fixture`], remembering each agent's operation table.
struct Recording {
    inner: Fixture,
    built: Mutex<Vec<(String, Activity)>>,
}

#[async_trait]
impl Factory for Recording {
    async fn build(&self, build: Build) -> Result<Agent> {
        let name = build.spec.name.clone();
        let agent = self.inner.build(build).await?;
        self.built
            .lock()
            .unwrap()
            .push((name, agent.tasks().activity()));
        Ok(agent)
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

struct Tree {
    agents: Agents,
    factory: Arc<Recording>,
    dir: tempfile::TempDir,
    _root: Agent,
}

impl Tree {
    fn activity(&self, name: &str) -> Activity {
        let built = self.factory.built.lock().unwrap();
        built.iter().find(|(n, _)| n == name).unwrap().1.clone()
    }
}

/// The marker a command leaves once its group is up, and the one its TERM
/// trap leaves: proof the ending was graceful.
fn markers(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    (
        dir.join(format!("{name}.pgid")),
        dir.join(format!("{name}.termed")),
    )
}

fn background_bash(dir: &Path, name: &str) -> serde_json::Value {
    let (pgid, termed) = markers(dir, name);
    let command = format!(
        "trap 'touch \"{termed}\"; exit 143' TERM; sleep 300 & echo $$ > \"{pgid}.tmp\"; mv \"{pgid}.tmp\" \"{pgid}\"; wait",
        termed = termed.display(),
        pgid = pgid.display(),
    );
    serde_json::json!({
        "id": format!("{name}-bash"),
        "name": "bash",
        "args": serde_json::json!({ "command": command, "background": true }).to_string(),
    })
}

/// `name` is told to start a background process and then, if `hold`, to
/// sit in a long foreground call.
fn steps(dir: &Path, name: &str, hold: bool) -> Vec<serde_json::Value> {
    let mut steps =
        vec![serde_json::json!({ "agent": name, "calls": [background_bash(dir, name)] })];
    if hold {
        steps.push(serde_json::json!({ "agent": name, "calls": [{
            "id": format!("{name}-hold"),
            "name": "sleep",
            "args": serde_json::json!({ "ms": 300_000 }).to_string(),
        }] }));
    }
    steps.push(serde_json::json!({ "agent": name, "text": "started" }));
    steps
}

/// A root whose agents run `steps`, written against the tree's own directory.
fn tree(steps: impl FnOnce(&Path) -> Vec<serde_json::Value>) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let provider: Arc<dyn bruh_core::Provider> =
        script(serde_json::Value::Array(steps(dir.path())));
    let base = Registry::new();
    let bash = bruh_core::tools::Bash::default();
    base.register(Arc::new(bash.clone()), bash.definition())
        .unwrap();
    let sleep = bruh_core::mock::Sleep;
    let definition = sleep.definition();
    base.register(Arc::new(sleep), definition).unwrap();
    let factory = Arc::new(Recording {
        inner: Fixture {
            provider: provider.clone(),
        },
        built: Mutex::new(Vec::new()),
    });
    let agents = Agents::new(
        factory.clone(),
        base.clone(),
        vec!["tasks".into()],
        Limits::default(),
    );
    let me = Arc::new(agents.tool(ROOT));
    base.register(me.clone(), me.definition()).unwrap();
    let root = Agent::new(
        provider,
        base,
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    agents.attach_root(
        root.inbox(),
        Some(&dir.path().join("sessions").join("root.jsonl")),
    );
    Tree {
        agents,
        factory,
        dir,
        _root: root,
    }
}

/// Start `name` and return the process group its background command leads.
async fn start(tree: &Tree, name: &str) -> i32 {
    let mut request = create_request(name);
    request.cwd = tree.dir.path().into();
    tree.agents.create(ROOT, request).await.unwrap();
    tree.agents.send(ROOT, name, "start it").unwrap();
    let (pgid, _) = markers(tree.dir.path(), name);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pgid.exists() {
        assert!(
            Instant::now() < deadline,
            "{name} never started its process"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pgid: i32 = std::fs::read_to_string(&pgid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(group_exists(pgid));
    pgid
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_an_agent_terminates_its_background_process_and_ends_its_driver() {
    let tree = tree(|dir| steps(dir, "worker", false));
    let pgid = start(&tree, "worker").await;
    let activity = tree.activity("worker");
    assert!(activity.alive());

    tree.agents.delete(Some(ROOT), "worker").unwrap();
    assert!(tree.agents.entry("worker").is_none());
    eventually("the group is gone", || !group_exists(pgid)).await;
    eventually("the agent is dropped", || !activity.alive()).await;
    let (_, termed) = markers(tree.dir.path(), "worker");
    assert!(termed.exists(), "deletion skipped the graceful SIGTERM");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_ends_every_agent_gracefully_before_it_returns() {
    let tree = tree(|dir| {
        let mut all = steps(dir, "one", false);
        all.extend(steps(dir, "two", true));
        all
    });
    let one = start(&tree, "one").await;
    let two = start(&tree, "two").await;
    let activities = [tree.activity("one"), tree.activity("two")];

    let started = Instant::now();
    tree.agents.shutdown(GRACE).await;
    assert!(started.elapsed() < GRACE * 2, "{:?}", started.elapsed());
    assert!(!group_exists(one) && !group_exists(two));
    assert!(activities.iter().all(|activity| !activity.alive()));
    for name in ["one", "two"] {
        assert!(
            markers(tree.dir.path(), name).1.exists(),
            "{name} was not asked to stop"
        );
    }
    // Shut down for good: nothing new is admitted.
    let mut request = create_request("late");
    request.cwd = tree.dir.path().into();
    assert!(tree.agents.create(ROOT, request).await.is_err());
}

/// A deferred tool's Drop can outlive both its attachment and its agent driver.
/// The real invocation maps also retain the agent's TasksTool through a pinned
/// catalog, rather than the fixture artificially capturing the operation table.
struct HeldOperation {
    started: Option<tokio::sync::oneshot::Sender<()>>,
    dropping: Option<tokio::sync::oneshot::Sender<()>>,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

struct OperationGate {
    started: tokio::sync::oneshot::Receiver<()>,
    dropping: tokio::sync::oneshot::Receiver<()>,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl OperationGate {
    async fn started(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), &mut self.started)
            .await
            .unwrap()
            .unwrap();
    }

    async fn dropping(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), &mut self.dropping)
            .await
            .unwrap()
            .unwrap();
    }

    fn release(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }
}

impl Drop for OperationGate {
    fn drop(&mut self) {
        self.release();
    }
}

impl Drop for HeldOperation {
    fn drop(&mut self) {
        let _ = self.dropping.take().unwrap().send(());
        if self.started.is_some() || std::thread::panicking() {
            // Unused fixture entries must not block panic unwinding before
            // their test-owned release gates have been dropped.
            return;
        }
        let (released, wake) = &*self.gate;
        let (released, _) = wake
            .wait_timeout_while(
                released.lock().unwrap(),
                Duration::from_secs(10),
                |released| !*released,
            )
            .unwrap();
        assert!(*released, "cancellation cleanup was never released");
    }
}

#[derive(Default)]
struct HeldTool(Mutex<std::collections::BTreeMap<String, HeldOperation>>);

impl HeldTool {
    fn hold(&self, key: &str) -> OperationGate {
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started, start) = tokio::sync::oneshot::channel();
        let (dropping, drop) = tokio::sync::oneshot::channel();
        self.0.lock().unwrap().insert(
            key.into(),
            HeldOperation {
                started: Some(started),
                dropping: Some(dropping),
                gate: gate.clone(),
            },
        );
        OperationGate {
            started: start,
            dropping: drop,
            gate,
        }
    }
}

#[async_trait]
impl bruh_core::tool::Tool for HeldTool {
    async fn run(&self, args: serde_json::Value, _: &ToolCtx) -> bruh_core::tool::ToolOut {
        let mut held = self
            .0
            .lock()
            .unwrap()
            .remove(args["key"].as_str().unwrap())
            .unwrap();
        let future = async move {
            let _ = held.started.take().unwrap().send(());
            let _held = held;
            std::future::pending::<bruh_core::tool::Done>().await
        };
        if args["background"].as_bool().unwrap_or(false) {
            bruh_core::tool::ToolOut::deferred(future)
        } else {
            bruh_core::tool::ToolOut::foreground(future)
        }
    }
}

/// Records operation handles only until the test takes them; none is retained
/// by the factory when it checks shutdown's ownership boundary.
struct HeldFactory {
    inner: Fixture,
    built: Mutex<std::collections::BTreeMap<String, bruh_core::task::Tasks>>,
}

#[async_trait]
impl Factory for HeldFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        let name = build.spec.name.clone();
        let agent = self.inner.build(build).await?;
        self.built
            .lock()
            .unwrap()
            .insert(name, agent.tasks().clone());
        Ok(agent)
    }

    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }

    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

fn held_tree(
    tool: Arc<HeldTool>,
    steps: Vec<serde_json::Value>,
) -> (Agents, Arc<HeldFactory>, tempfile::TempDir, Agent) {
    let dir = tempfile::tempdir().unwrap();
    let provider = script(serde_json::Value::Array(steps));
    let base = Registry::new();
    base.register(
        tool,
        bruh_core::ToolDef {
            name: "held".into(),
            description: "Deferred work with controlled cancellation cleanup".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "background": {"type": "boolean"},
                },
                "required": ["key"],
                "additionalProperties": false,
            }),
            asyncness: bruh_core::tool::Async::Sometimes,
            concurrency: bruh_core::tool::Concurrency::Exclusive,
        },
    )
    .unwrap();
    let root = Agent::new(
        provider.clone(),
        base.clone(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    let factory = Arc::new(HeldFactory {
        inner: Fixture { provider },
        built: Mutex::new(std::collections::BTreeMap::new()),
    });
    let agents = Agents::new(
        factory.clone(),
        base,
        vec!["tasks".into()],
        Limits::default(),
    );
    agents.attach_root(root.inbox(), Some(&dir.path().join("root.jsonl")));
    (agents, factory, dir, root)
}

fn held_call(agent: &str, key: &str, background: bool) -> serde_json::Value {
    serde_json::json!({"agent": agent, "calls": [{
        "id": key,
        "name": "held",
        "args": serde_json::json!({"key": key, "background": background}).to_string(),
    }]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_waits_for_catalog_retaining_drops_after_the_driver_has_finished() {
    fn pending(future: std::pin::Pin<&mut impl std::future::Future>) -> bool {
        future
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    }

    let tool = Arc::new(HeldTool::default());
    let mut cancelled = tool.hold("cancelled");
    let mut open = tool.hold("open");
    let mut attached = tool.hold("attached");
    let (agents, factory, _dir, _root) = held_tree(
        tool,
        vec![
            held_call("worker", "cancelled", true),
            held_call("worker", "open", true),
            held_call("worker", "attached", false),
        ],
    );
    agents.create(ROOT, create_request("worker")).await.unwrap();
    let tasks = factory.built.lock().unwrap().remove("worker").unwrap();
    let activity = tasks.activity();
    agents.send(ROOT, "worker", "run").unwrap();
    cancelled.started().await;
    open.started().await;
    attached.started().await;
    // The first two calls are exclusive background invocations, so IDs are
    // assigned before the following foreground call is admitted.
    assert!(tasks.cancel(1));
    cancelled.dropping().await;
    let mut changes = agents.shared.changed.subscribe();
    agents.stop(Some(ROOT), "worker").unwrap();
    attached.dropping().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while agents.entry("worker").unwrap().state != State::Idle {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(tasks.state(3), None, "stopped attachment was not retired");
    drop(tasks);
    // Force the original failure's exact interleaving: the driver has already
    // finished, but Tokio workers are still inside cancellation Drop.
    let mut driver = agents.shared.table.lock().unwrap().slots[0]
        .driver
        .take()
        .unwrap();
    driver.0.abort();
    assert!((&mut driver.0).await.unwrap_err().is_cancelled());
    open.dropping().await;
    assert!(activity.alive());

    let shutdown = agents.shutdown(GRACE);
    tokio::pin!(shutdown);
    assert!(pending(shutdown.as_mut()));
    cancelled.release();
    open.release();
    assert!(pending(shutdown.as_mut()));
    attached.release();
    tokio::time::timeout(GRACE, shutdown).await.unwrap();
    assert!(
        !activity.alive(),
        "shutdown returned before catalog cleanup"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 5)]
async fn shutdown_uses_one_cancellation_deadline_for_all_agents() {
    let tool = Arc::new(HeldTool::default());
    let names = ["one", "two", "three", "four"];
    let mut gates: Vec<_> = names.iter().map(|name| tool.hold(name)).collect();
    let steps = names
        .iter()
        .map(|name| held_call(name, name, false))
        .collect();
    let (agents, factory, _dir, _root) = held_tree(tool, steps);
    let mut activities = Vec::new();
    for (name, gate) in names.iter().zip(&mut gates) {
        agents.create(ROOT, create_request(name)).await.unwrap();
        let tasks = factory.built.lock().unwrap().remove(*name).unwrap();
        activities.push(tasks.activity());
        drop(tasks);
        agents.send(ROOT, name, "run").unwrap();
        gate.started().await;
    }
    // One shared deadline costs about one grace; a deadline per agent costs one
    // per agent (four). The bound sits between them with a grace-and-a-half of
    // slack, so scheduling delay on a loaded machine is not mistaken for a
    // multiplied grace.
    let grace = Duration::from_secs(1);
    let started = Instant::now();
    tokio::time::timeout(grace * 5 / 2, agents.shutdown(grace))
        .await
        .expect("shutdown multiplied the cancellation grace by agent count");
    assert!(
        started.elapsed() >= grace,
        "shutdown skipped cancellation cleanup"
    );
    for gate in &mut gates {
        gate.dropping().await;
    }
    assert!(activities.iter().all(Activity::alive));
    for gate in &gates {
        gate.release();
    }
    for activity in &activities {
        tokio::time::timeout(GRACE, activity.settled())
            .await
            .unwrap();
    }
    assert!(activities.iter().all(|activity| !activity.alive()));
}

/// The ownership cycle: drivers hold the table that holds their drivers. Only
/// the owner's handle may keep the tree alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_owner_ends_a_tree_its_drivers_and_tools_still_reference() {
    let tree = tree(|dir| steps(dir, "worker", true));
    let pgid = start(&tree, "worker").await;
    let activity = tree.activity("worker");
    // The worker is mid-turn, in a long foreground call, and the root's own
    // `agents` tool (in the root's registry, still alive) references the table.
    eventually("the worker is busy", || {
        tree.agents.entry("worker").unwrap().state == State::Running
    })
    .await;
    let Tree {
        agents,
        dir,
        _root: root,
        ..
    } = tree;
    drop(agents);
    eventually("the group is gone", || !group_exists(pgid)).await;
    eventually("the agent is dropped", || !activity.alive()).await;
    drop((root, dir));
}

/// `stop` cancels the turn; operations already handed off keep running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_a_turn_leaves_its_background_process_running() {
    let tree = tree(|dir| steps(dir, "worker", true));
    let pgid = start(&tree, "worker").await;
    eventually("the worker is busy", || {
        tree.agents.entry("worker").unwrap().state == State::Running
    })
    .await;
    tree.agents.stop(Some(ROOT), "worker").unwrap();
    eventually("the turn ended", || {
        tree.agents.entry("worker").unwrap().state == State::Idle
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(group_exists(pgid), "stop killed a background operation");
    assert!(tree.activity("worker").alive());
    tree.agents.shutdown(GRACE).await;
    assert!(!group_exists(pgid));
}

/// Once `agents delete` has returned, the deleted agent takes no further step
/// (#117): its turn is stopped before its processes are signalled, so a killed
/// call cannot hand its result back to a turn that asks the model again. The
/// stopped turn is held, not dropped, so its foreground command still gets
/// `SIGTERM` and the grace, not an immediate `SIGKILL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_agent_takes_no_further_step() {
    ends_without_another_step(false).await;
}

/// The same for every agent when the owner shuts the table down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shut_down_agent_takes_no_further_step() {
    ends_without_another_step(true).await;
}

/// A journal reopened after suspension starts still gets suspended before its
/// process group is signalled (#152).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspension_covers_an_agent_installed_before_close() {
    let tree = tree(|dir| {
        let journal = dir.join("worker.jsonl");
        let at_term = dir.join("worker-at-term.jsonl");
        let ready = dir.join("worker.ready");
        let command = format!(
            "trap 'cp \"{journal}\" \"{at_term}\"; exit 143' TERM; sleep 300 & : > \"{ready}\"; wait",
            journal = journal.display(),
            at_term = at_term.display(),
            ready = ready.display(),
        );
        vec![
            serde_json::json!({"agent": "worker", "calls": [{
                "id": "long", "name": "bash",
                "args": serde_json::json!({"command": command, "background": true}).to_string(),
            }]}),
            serde_json::json!({"agent": "worker", "delay_ms": 600_000, "text": "never"}),
        ]
    });
    let agents = tree.agents.clone();
    let early = agents.create(ROOT, create_request("early")).await.unwrap();
    let spec = Spec {
        name: "worker".into(),
        parent: ROOT.into(),
        provider: early.provider,
        model: early.model,
        effort: None,
        cwd: tree.dir.path().into(),
        computer: None,
        tools: None,
        plugin_tools: None,
        journal: Some(tree.dir.path().join("worker.jsonl")),
        deleted: false,
        created: 0,
    };
    drop(
        tree.factory
            .create_journal(
                spec.journal.as_ref().unwrap(),
                &Meta {
                    provider: spec.provider.clone(),
                    model: spec.model.clone(),
                    cwd: spec.cwd.display().to_string(),
                },
            )
            .unwrap(),
    );

    let ending = tokio::task::spawn_blocking(move || {
        // Hold close at the manifest lock, just as an in-progress save could.
        // Reopening, unlike public create, does not need this lock to finish.
        let _saving = agents.shared.save.lock().unwrap();
        let (generation, mut early) = {
            let table = agents.shared.table.lock().unwrap();
            (
                table.generation,
                table.slots[0].suspension.requested.subscribe(),
            )
        };
        tokio::runtime::Handle::current().block_on(async {
            let ending = tokio::spawn({
                let agents = agents.clone();
                async move { agents.suspend(GRACE).await }
            });
            tokio::time::timeout(
                Duration::from_secs(10),
                early.wait_for(|requested| *requested),
            )
            .await
            .expect("suspension never reached the early agent")
            .unwrap();
            agents.reopen(&spec, generation).await.unwrap();
            agents.send(ROOT, "worker", "start it").unwrap();
            eventually("the new agent's command is ready for SIGTERM", || {
                spec.cwd.join("worker.ready").exists()
            })
            .await;
            ending
        })
    })
    .await
    .unwrap();
    ending.await.unwrap();

    let at_term = bruh_session_store::load(&tree.dir.path().join("worker-at-term.jsonl"))
        .expect("the worker's process did not receive SIGTERM");
    assert!(
        at_term.records.iter().any(|record| matches!(
            record,
            SessionRecord::Durable(bruh_core::durable::Fact::Suspended)
        )),
        "SIGTERM reached the new agent's process before its turn was suspended"
    );
}

async fn ends_without_another_step(shutdown: bool) {
    let dir = tempfile::tempdir().unwrap();
    let pgid_file = dir.path().join("worker.pgid");
    let after = dir.path().join("written-after-delete.txt");
    let termed = dir.path().join("long.termed");
    let command = format!(
        "trap 'touch \"{t}\"; exit 143' TERM; sleep 300 & echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; wait",
        p = pgid_file.display(),
        t = termed.display()
    );
    // The command that holds the grace open: it ignores SIGTERM, and says so
    // only once it does (a SIGTERM before the trap would end it at once and
    // the grace with it).
    let stubborn_file = dir.path().join("stubborn.pgid");
    let stubborn = format!(
        "trap '' TERM; echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; while :; do sleep 1; done",
        p = stubborn_file.display()
    );
    let provider: Arc<dyn bruh_core::Provider> = script(serde_json::json!([
        {"agent": "worker", "calls": [
            {
                "id": "stubborn", "name": "bash",
                "args": serde_json::json!({"command": stubborn, "background": true}).to_string(),
            },
            {
                "id": "long", "name": "bash",
                "args": serde_json::json!({"command": command}).to_string(),
            },
        ]},
        {"agent": "worker", "calls": [{
            "id": "late", "name": "write",
            "args": serde_json::json!({
                "path": after.display().to_string(),
                "content": "written by an agent that had been deleted",
            }).to_string(),
        }]},
        {"agent": "worker", "text": "done"},
    ]));
    let base = Registry::new();
    let bash = bruh_core::tools::Bash::default();
    base.register(Arc::new(bash.clone()), bash.definition()).unwrap();
    let write = bruh_core::tools::Write::default();
    let definition = write.definition();
    base.register(Arc::new(write), definition).unwrap();
    let factory = Arc::new(Recording {
        inner: Fixture { provider: provider.clone() },
        built: Mutex::new(Vec::new()),
    });
    let agents = Agents::new(factory.clone(), base.clone(), vec!["tasks".into()], Limits::default());
    let root = Agent::new(provider, base, ToolCtx { cwd: dir.path().into() });
    agents.attach_root(root.inbox(), Some(&dir.path().join("sessions").join("root.jsonl")));

    let mut request = create_request("worker");
    request.cwd = dir.path().into();
    agents.create(ROOT, request).await.unwrap();
    agents.send(ROOT, "worker", "start it").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pgid_file.exists() || !stubborn_file.exists() {
        assert!(Instant::now() < deadline, "the commands never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pgid: i32 = std::fs::read_to_string(&pgid_file).unwrap().trim().parse().unwrap();
    let stubborn_pgid: i32 =
        std::fs::read_to_string(&stubborn_file).unwrap().trim().parse().unwrap();
    assert!(group_exists(pgid));
    assert!(group_exists(stubborn_pgid));
    assert!(!after.exists());

    let deleted_at = Instant::now();
    let ending = {
        let agents = agents.clone();
        tokio::spawn(async move {
            if shutdown {
                agents.shutdown(GRACE).await;
            } else {
                let names = agents.delete(Some(ROOT), "worker").unwrap();
                assert_eq!(names, vec!["worker".to_string()]);
            }
        })
    };
    if !shutdown {
        ending.await.unwrap();
        assert!(agents.entry("worker").is_none());
    }
    // Give the background retirement its whole bound, and note when things
    // happen in it.
    let (mut long_gone, mut stubborn_gone, mut written) = (None, None, None);
    while deleted_at.elapsed() < GRACE * 2 + Duration::from_millis(500) {
        if long_gone.is_none() && !group_exists(pgid) {
            long_gone = Some(deleted_at.elapsed());
        }
        if stubborn_gone.is_none() && !group_exists(stubborn_pgid) {
            stubborn_gone = Some(deleted_at.elapsed());
        }
        if written.is_none() && after.exists() {
            written = Some(deleted_at.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        written, None,
        "the deleted agent wrote a file {written:?} after delete (commands gone at {long_gone:?} and {stubborn_gone:?})"
    );
    assert!(long_gone.is_some() && stubborn_gone.is_some());
    assert!(
        termed.exists(),
        "the foreground command got SIGKILL without its SIGTERM grace"
    );
    drop(root);
}
