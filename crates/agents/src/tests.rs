use super::*;
use bruh_core::mock::{Mock, Script};
use bruh_core::tool::ToolCtx;

mod awaits;
mod diagnostics;
mod durable;
mod exposure_policy;
mod held;
mod instances;
mod joining_input;
mod journal;
mod lifecycle;
mod ownership;
mod panel;
mod scheduling;
mod script_awaits;
mod selection;
mod tool_scopes;
mod unopened;

/// Builds every agent against one scripted provider, whose steps name the
/// agent they answer.
struct Fixture {
    provider: Arc<dyn bruh_core::Provider>,
}

#[async_trait]
impl Factory for Fixture {
    async fn build(&self, build: Build) -> Result<Agent> {
        let agent = Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
            },
        )
        .with_system(format!("base prompt\n\n{}", build.preamble));
        Ok(agent)
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
    fn providers(&self) -> Option<bruh_core::provider::Providers> {
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(self.provider.clone());
        providers.register(Arc::new(SignedOut));
        Some(providers)
    }
}

/// A provider nobody has signed in to.
struct SignedOut;

#[async_trait]
impl bruh_core::provider::Provider for SignedOut {
    fn name(&self) -> &str {
        "elsewhere"
    }
    fn default_model(&self) -> &str {
        "big-1"
    }
    fn ready(&self) -> Result<()> {
        anyhow::bail!("sign in first")
    }
    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        anyhow::bail!("not signed in")
    }
}

fn script(steps: serde_json::Value) -> Arc<Mock> {
    let script: Script = serde_json::from_value(serde_json::json!({ "steps": steps })).unwrap();
    Arc::new(Mock::new(script))
}

fn call(id: &str, args: serde_json::Value) -> serde_json::Value {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("create");
    let mut forwarded = args.clone();
    if let Some(obj) = forwarded.as_object_mut() {
        obj.remove("action");
    }
    let op = match action {
        "create" => "agents.spawn",
        other => {
            return serde_json::json!({
                "id": id,
                "name": "script",
                "args": serde_json::json!({
                    "source": format!("return await tools.call('agents.{other}', {});", forwarded)
                }).to_string()
            });
        }
    };
    serde_json::json!({
        "id": id,
        "name": "script",
        "args": serde_json::json!({
            "source": format!("return (await tools.call('{op}', {})).created;", forwarded)
        }).to_string()
    })
}

struct Session {
    agents: Agents,
    root: Agent,
    _dir: tempfile::TempDir,
    journal: PathBuf,
}

fn session(provider: Arc<dyn bruh_core::Provider>) -> Session {
    session_with_registry(provider, Registry::new())
}

fn session_with_registry(provider: Arc<dyn bruh_core::Provider>, base: Registry) -> Session {
    session_with_registry_and_coordinator(provider, base, true)
}

fn session_with_registry_and_coordinator(
    provider: Arc<dyn bruh_core::Provider>,
    base: Registry,
    with_coordinator: bool,
) -> Session {
    let dir = tempfile::tempdir().unwrap();
    if with_coordinator {
        let script_tool = Arc::new(bruh_script::TypeScriptTool::default());
        let _ = base.register(script_tool.clone(), script_tool.definition());
    }
    let agents = Agents::new(
        Arc::new(Fixture {
            provider: provider.clone(),
        }),
        base.clone(),
        vec!["tasks".into()],
        Limits::default(),
    );
    agents.register_tools(&base, ROOT).unwrap();
    let root = Agent::new(
        provider,
        base,
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_system("base prompt");
    let journal = dir.path().join("sessions").join("root.jsonl");
    agents.attach_root(root.inbox(), Some(&journal));
    Session {
        agents,
        root,
        _dir: dir,
        journal,
    }
}

fn create_request(name: &str) -> Create {
    Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: std::env::temp_dir(),
        computer: None,
        tools: None,
    }
}

#[tokio::test]
async fn the_default_limit_allows_fifty_agents_besides_the_root() {
    let s = session(script(serde_json::json!([])));
    s.agents.attach_root(s.root.inbox(), None);
    for n in 0..50 {
        s.agents
            .create(ROOT, create_request(&format!("agent-{n}")))
            .await
            .unwrap();
    }
    assert_eq!(s.agents.entries().len(), 50);
    let error = s
        .agents
        .create(ROOT, create_request("overflow"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("session limit: 50"), "{error}");
    s.agents.delete(Some(ROOT), "agent-0").unwrap();
    s.agents
        .create(ROOT, create_request("replacement"))
        .await
        .unwrap();
}

struct GatedFactory {
    inner: Fixture,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait]
impl Factory for GatedFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        self.inner.build(build).await
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

#[tokio::test]
async fn concurrent_creations_obey_the_pinned_limit_and_reload_preserves_existing_agents() {
    let provider = script(serde_json::json!([]));
    let s = session(provider.clone());
    let factory = Arc::new(GatedFactory {
        inner: Fixture { provider },
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let (limits, publisher) = bruh_core::managed::channel(Limits {
        agents: 1,
        ..Default::default()
    });
    let agents = Agents::with_managed_limits(factory.clone(), Registry::new(), vec![], limits);
    agents.attach_root(s.root.inbox(), None);
    let creates = tokio::spawn({
        let agents = agents.clone();
        async move {
            tokio::join!(
                agents.create(ROOT, create_request("first")),
                agents.create(ROOT, create_request("second"))
            )
        }
    });
    tokio::time::timeout(Duration::from_secs(5), factory.entered.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    // Both builds retain the old limit even though the next create may use 2.
    publisher.replace(Limits {
        agents: 2,
        ..Default::default()
    });
    factory.release.add_permits(2);
    let (first, second) = creates.await.unwrap();
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(agents.entries().len(), 1);
    factory.release.add_permits(1);
    agents.create(ROOT, create_request("third")).await.unwrap();
    publisher.replace(Limits {
        agents: 1,
        ..Default::default()
    });
    assert_eq!(
        agents.entries().len(),
        2,
        "lowering the limit preserves agents"
    );
    assert!(agents.create(ROOT, create_request("fourth")).await.is_err());
}

#[tokio::test]
async fn a_name_being_created_is_reserved_for_every_operation_until_its_build_ends() {
    let provider = script(serde_json::json!([]));
    let s = session(provider.clone());
    let factory = Arc::new(GatedFactory {
        inner: Fixture { provider },
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let agents = Agents::new(factory.clone(), Registry::new(), vec![], Limits::default());
    agents.attach_root(s.root.inbox(), None);
    let first = tokio::spawn({
        let agents = agents.clone();
        async move { agents.create(ROOT, create_request("worker")).await }
    });
    tokio::time::timeout(Duration::from_secs(5), factory.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let again = agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap_err()
        .to_string();
    assert!(again.contains("still being created"), "{again}");
    let send = agents
        .send(ROOT, "worker", "hello")
        .err()
        .unwrap()
        .to_string();
    assert!(send.contains("still being created"), "{send}");
    let stop = agents.stop(Some(ROOT), "worker").unwrap_err().to_string();
    assert!(stop.contains("still being created"), "{stop}");
    assert!(
        crate::tool::list(&agents, ROOT).contains("worker — being created"),
        "{}",
        crate::tool::list(&agents, ROOT)
    );
    factory.release.add_permits(1);
    first.await.unwrap().unwrap();
    assert!(agents.building().is_empty());
    assert!(matches!(
        agents.send(ROOT, "worker", "hello").unwrap(),
        Sent::Request { .. }
    ));

    // A build abandoned halfway releases its name.
    let abandoned = tokio::spawn({
        let agents = agents.clone();
        async move { agents.create(ROOT, create_request("dropped")).await }
    });
    tokio::time::timeout(Duration::from_secs(5), factory.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert_eq!(agents.building(), ["dropped"]);
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());
    assert!(agents.building().is_empty());
    let missing = agents
        .send(ROOT, "dropped", "hello")
        .err()
        .unwrap()
        .to_string();
    assert!(missing.contains("no agent called `dropped`"), "{missing}");
    factory.release.add_permits(1);
    agents
        .create(ROOT, create_request("dropped"))
        .await
        .unwrap();
    agents.shutdown(bruh_core::process::GRACE).await;
}

/// Saves share one temporary file: unserialized, concurrent creates lose
/// agents from the manifest or leave it unreadable.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_creations_all_reach_the_manifest() {
    for _ in 0..50 {
        let s = session(script(serde_json::json!([])));
        let names: Vec<String> = (0..48).map(|n| format!("agent-{n}")).collect();
        let mut creates = tokio::task::JoinSet::new();
        for name in &names {
            let agents = s.agents.clone();
            let name = name.clone();
            creates.spawn(async move { agents.create(ROOT, create_request(&name)).await });
        }
        while let Some(created) = creates.join_next().await {
            created.unwrap().unwrap();
        }
        let manifest = read_manifest(&agents_dir(&s.journal)).unwrap();
        let mut saved: Vec<String> = manifest.into_iter().map(|spec| spec.name).collect();
        saved.sort();
        let mut expected = names.clone();
        expected.sort();
        assert_eq!(saved, expected);
    }
}

#[tokio::test]
async fn a_lower_limit_does_not_discard_restored_agents() {
    let provider = script(serde_json::json!([]));
    let s = session(provider.clone());
    s.agents
        .create(ROOT, create_request("first"))
        .await
        .unwrap();
    s.agents
        .create(ROOT, create_request("second"))
        .await
        .unwrap();
    let agents = Agents::new(
        Arc::new(Fixture { provider }),
        Registry::new(),
        vec![],
        Limits {
            agents: 1,
            ..Default::default()
        },
    );
    let drivers: Vec<_> = s
        .agents
        .shared
        .table
        .lock()
        .unwrap()
        .slots
        .iter()
        .filter_map(|slot| slot.driver.as_ref().map(|driver| driver.0.abort_handle()))
        .collect();
    s.agents.attach_root(Inbox::new(), None);
    tokio::time::timeout(Duration::from_secs(5), async {
        while drivers.iter().any(|driver| !driver.is_finished()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    agents.attach_root(s.root.inbox(), Some(&s.journal));
    let (restored, failed) = agents.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["first", "second"]);
    assert!(agents.create(ROOT, create_request("third")).await.is_err());
}

fn results(agent: &Agent) -> Vec<(String, bool)> {
    agent
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                output, is_error, ..
            } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

/// Wait until no agent holds work that can still produce a turn: none is
/// running, and none that may run has input queued. "Not running" alone is
/// not settled: between turns a driver sleeps before it reads its queue, and
/// a loaded machine can run that wakeup after any fixed polling window.
/// Event-driven; the timeout only turns a hang into a failure.
async fn idle(agents: &Agents) {
    let mut changed = agents.subscribe();
    tokio::time::timeout(Duration::from_secs(30), async {
        while agents.has_pending_turns() {
            changed
                .changed()
                .await
                .expect("the agent table outlives its tests");
        }
    })
    .await
    .expect("agents never settled");
}

#[tokio::test]
async fn create_and_send_acknowledge_immediately_and_deliver_replies_to_the_inbox() {
    let provider = script(serde_json::json!([
        { "calls": [call("c1", serde_json::json!({
            "action": "create", "name": "explorer", "task": "count the callers" }))] },
        { "agent": "explorer", "delay_ms": 500, "text": "There are three callers." },
        { "text": "working independently" },
        { "calls": [call("c2", serde_json::json!({
            "action": "send", "to": "explorer", "message": "which is oldest?" }))] },
        { "agent": "explorer", "delay_ms": 500, "text": "The one in lib.rs." },
        { "text": "still independent" },
    ]));
    let mut s = session(provider);
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("look into callers", &tx).await.unwrap();
    let first = results(&s.root);
    assert!(!first[0].1, "{first:?}");
    assert!(
        first[0]
            .0
            .starts_with("Created explorer (mock/default/mock-1)"),
        "{first:?}"
    );
    assert!(
        !first[0].0.contains("There are three callers."),
        "{first:?}"
    );
    assert!(!first[0].0.contains("future_id"), "{first:?}");
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from explorer to #1]\nThere are three callers."]
    );
    s.root.run("and then?", &tx).await.unwrap();
    let second = results(&s.root);
    assert!(!second[1].1, "{second:?}");
    assert!(!second[1].0.contains("The one in lib.rs."), "{second:?}");
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from explorer to #2]\nThe one in lib.rs."]
    );
    assert!(s.root.items().iter().any(|item| matches!(item,
        Item::Message { origin: Some(MessageOrigin::Agent), text, .. }
        if text == "[reply from explorer to #1]\nThere are three callers.")));
    let entry = s.agents.entry("explorer").unwrap();
    assert_eq!(entry.turns, 2);
    assert_eq!(entry.last_reply.as_deref(), Some("The one in lib.rs."));
    assert!(entry.waiting.is_empty());
}

#[tokio::test]
async fn several_requests_in_one_turn_deliver_one_final_reply_per_requester() {
    let s = session(script(serde_json::json!([
        { "agent": "helper", "text": "Both done." },
    ])));
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let first = s.agents.send(ROOT, "helper", "first").unwrap();
    let second = s.agents.send(ROOT, "helper", "second").unwrap();
    let (Sent::Request { id: first }, Sent::Request { id: second }) = (first, second) else {
        panic!("both messages are requests");
    };
    assert_ne!(first, second);
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from helper to #1, #2]\nBoth done."]
    );
    assert_eq!(s.agents.entry("helper").unwrap().turns, 1);
    assert!(s.agents.entry("helper").unwrap().waiting.is_empty());
}

#[tokio::test]
async fn a_note_up_the_tree_wakes_the_root_and_expects_nothing() {
    let provider = script(serde_json::json!([
        { "calls": [call("c1", serde_json::json!({
            "action": "create", "name": "tests", "task": "watch the tests" }))] },
        { "text": "watching" },
        { "agent": "tests", "calls": [call("n1", serde_json::json!({
            "action": "send", "to": "root", "message": "tests are red" }))] },
        { "agent": "tests", "text": "Reported." },
        { "text": "noted" },
        { "text": "task seen" },
    ]));
    let mut s = session(provider);
    let (tx, _rx) = bruh_core::event::channel();

    s.root.run("go", &tx).await.unwrap();
    idle(&s.agents).await;
    let child_results = s.agents.entry("tests").unwrap();
    assert_eq!(child_results.last_reply.as_deref(), Some("Reported."));
    // The note and the request's completion both wait in the root's inbox.
    while !s.root.inbox().is_empty() {
        s.root.run_pending(&tx).await.unwrap();
    }
    let note = s
        .root
        .items()
        .iter()
        .find_map(|item| match item {
            Item::Message {
                origin: Some(MessageOrigin::Agent),
                text,
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("the note reached the root");
    assert_eq!(note, "[note from tests]\ntests are red");
}

#[tokio::test]
async fn requests_go_down_and_everything_else_is_a_note() {
    let provider = script(serde_json::json!([]));
    let s = session(provider);
    let cwd = s._dir.path().to_path_buf();
    let create = |name: &str| Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: cwd.clone(),
        computer: None,
        tools: None,
    };
    s.agents.create(ROOT, create("a")).await.unwrap();
    s.agents.create("a", create("b")).await.unwrap();
    s.agents.create(ROOT, create("c")).await.unwrap();
    assert!(
        s.agents
            .create("b", create("d"))
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot create")
    );

    assert!(matches!(
        s.agents.send(ROOT, "b", "x").unwrap(),
        Sent::Request { .. }
    ));
    assert!(matches!(
        s.agents.send("a", "b", "x").unwrap(),
        Sent::Request { .. }
    ));
    assert!(matches!(s.agents.send("b", "a", "x").unwrap(), Sent::Note));
    assert!(matches!(s.agents.send("b", ROOT, "x").unwrap(), Sent::Note));
    assert!(matches!(s.agents.send("a", "c", "x").unwrap(), Sent::Note));
    assert!(s.agents.send("a", "a", "x").is_err());
    assert!(s.agents.send("a", "nobody", "x").is_err());

    let names: Vec<_> = s.agents.entries().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["a", "b", "c"]);
    assert!(
        s.agents.delete(Some("c"), "a").is_err(),
        "only ancestors delete"
    );
    assert_eq!(s.agents.delete(None, "a").unwrap(), ["a", "b"]);
    let names: Vec<_> = s.agents.entries().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["c"]);

    for bad in ["root", "Root", "", "1x", "has space"] {
        assert!(validate_name(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn the_human_can_type_to_any_agent_directly() {
    let s = session(script(serde_json::json!([
        { "agent": "helper", "text": "Hello, human." },
    ])));
    s.agents
        .create(
            ROOT,
            Create {
                name: "helper".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: s._dir.path().to_path_buf(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    s.agents.from_human("helper", "hi there").unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    idle(&s.agents).await;
    let entry = s.agents.entry("helper").unwrap();
    assert_eq!(entry.last_reply.as_deref(), Some("Hello, human."));
    assert_eq!(entry.turns, 1);
    // Nobody is waiting on that answer, and the root heard nothing.
    assert!(entry.waiting.is_empty());
    assert!(s.root.inbox().is_empty());
    assert!(s.agents.from_human("nobody", "x").is_err());
}

#[tokio::test]
async fn models_lists_what_agents_can_run_on_and_marks_the_callers_own() {
    let provider: Script = serde_json::from_value(serde_json::json!({
        "models": ["mock-1", "mock-2"],
        "efforts": ["low", "high"],
        "window": 200000,
        "unavailable": [{ "name": "Mock Ultra", "reason": "Ultra plan only." }],
        "steps": [
            { "calls": [call("c1", serde_json::json!({ "action": "models" }))] },
            { "calls": [call("c2", serde_json::json!({ "action": "models", "provider": {"type": "nowhere", "name": "default"} }))] },
            { "text": "seen" },
        ]
    }))
    .unwrap();
    let mut s = session(Arc::new(Mock::new(provider)));
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("what can you run?", &tx).await.unwrap();
    let results = results(&s.root);
    let (listed, failed) = &results[0];
    assert!(!failed, "{listed}");
    assert!(
        listed.starts_with("You run on mock/default/mock-1;"),
        "{listed}"
    );
    assert!(
        listed.contains("mock/default: ready, default model mock-1"),
        "{listed}"
    );
    assert!(
        listed.contains("  mock-1 · 200k context · effort low, high (default low) · yours"),
        "{listed}"
    );
    assert!(listed.contains("  mock-2 · 200k context"), "{listed}");
    assert!(
        listed.contains("  Mock Ultra · unavailable, cannot be chosen: Ultra plan only."),
        "{listed}"
    );
    assert_eq!(
        listed.matches("  mock-1 ").count(),
        1,
        "listed once: {listed}"
    );
    assert!(
        listed.contains("elsewhere/default: not available (sign in first)"),
        "{listed}"
    );
    let (unknown, failed) = &results[1];
    assert!(
        *failed && unknown.contains("unknown provider `nowhere/default` (have: "),
        "{unknown}"
    );

    let narrowed = s
        .agents
        .models(ROOT, Some(&ProviderId::default_instance("mock")))
        .await
        .unwrap();
    assert!(!narrowed.contains("elsewhere"), "{narrowed}");
}

#[tokio::test]
async fn naming_a_tool_that_does_not_exist_is_refused() {
    let s = session(script(serde_json::json!([])));
    let create = |tools: &[&str]| Create {
        name: "reviewer".into(),
        provider: None,
        model: None,
        effort: None,
        cwd: s._dir.path().to_path_buf(),
        computer: None,
        tools: Some(tools.iter().map(|t| t.to_string()).collect()),
    };
    // The root narrows too: a typo must not build an agent with less.
    let err = s
        .agents
        .create(ROOT, create(&["Bash"]))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown tools: Bash"), "{err}");
    assert!(s.agents.entries().is_empty());
    // `agents`, which every agent gets anyway, is a name it may use.
    s.agents.create(ROOT, create(&["agents"])).await.unwrap();
}

#[tokio::test]
async fn agents_come_back_from_their_journals_with_their_conversations() {
    let provider = script(serde_json::json!([
        { "calls": [call("c1", serde_json::json!({
            "action": "create", "name": "explorer", "task": "remember 42",
            "tools": ["agents"] }))] },
        { "agent": "explorer", "text": "Remembered 42." },
        { "text": "ok" },
    ]));
    let mut s = session(provider.clone());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    idle(&s.agents).await;
    let before = s.agents.entry("explorer").unwrap();
    let journal = before.journal.clone().expect("agents have journals");
    assert!(journal.starts_with(s.journal.parent().unwrap().join("agents").join("root")));

    // A second process: a fresh table for the same root journal.
    let again = Agents::new(
        Arc::new(Fixture { provider }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    s.agents.attach_root(Inbox::new(), None); // releases the old drivers and leases
    tokio::time::sleep(Duration::from_millis(20)).await;
    again.attach_root(Inbox::new(), Some(&s.journal));
    let (restored, failed) = again.restore().await;
    assert_eq!(restored, ["explorer"], "{failed:?}");
    let entry = again.entry("explorer").unwrap();
    assert_eq!(entry.tools.as_deref(), Some(&["agents".to_string()][..]));
    assert_eq!(entry.last_reply.as_deref(), Some("Remembered 42."));
    assert_eq!(entry.turns, 1);
    assert_eq!(entry.model, "mock-1");
    assert!(entry.cost.steps >= 1, "usage replayed from the journal");

    again.delete(None, "explorer").unwrap();
    let third = Agents::new(
        Arc::new(Fixture {
            provider: script(serde_json::json!([])),
        }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    third.attach_root(Inbox::new(), Some(&s.journal));
    let (restored, _) = third.restore().await;
    assert!(restored.is_empty(), "a deleted agent stays deleted");
    assert_eq!(third.deleted()[0].name, "explorer");
}

#[test]
fn request_ids_come_from_committed_agent_input() {
    let items = vec![
        Item::user_from(
            "[request #3 from root]\nfind it",
            Some(MessageOrigin::Agent),
        ),
        Item::assistant("looking"),
        Item::user_from("[note from tests]\nred", Some(MessageOrigin::Agent)),
        Item::user_from("[request #4 from root]\nalso", Some(MessageOrigin::Agent)),
        Item::assistant("found both"),
    ];
    let mut turn = TurnReply::default();
    for item in &items {
        turn.record(item);
    }
    assert_eq!(turn.ids.into_iter().collect::<Vec<_>>(), [3, 4]);
    // A human typing the same header is not a request.
    let mut turn = TurnReply::default();
    turn.record(&Item::user("[request #9 from root]\nhi"));
    assert!(turn.ids.is_empty());
}

#[test]
fn a_joining_request_clears_the_final_candidate_but_keeps_committed_partial_work() {
    let mut reply = TurnReply::default();
    reply.record(&Item::assistant("committed partial work"));
    reply.final_text = Some("superseded candidate".into());
    reply.record(&Item::user_from(
        "[request #4 from root]\njoin this turn",
        Some(MessageOrigin::Agent),
    ));
    assert!(reply.final_reply().is_none());
    assert_eq!(reply.reply(), "(no reply)");
    assert_eq!(reply.last(), Some("committed partial work"));
}

/// A final given to a human or a note before a descendant's reply joined is not
/// that reply's result: silence to the reply forwards nothing uphill.
#[test]
fn a_reply_joining_after_a_final_to_a_note_clears_it() {
    let mut reply = TurnReply::default();
    reply.record(&Item::user_from(
        "[note from peer]\nfyi",
        Some(MessageOrigin::Agent),
    ));
    reply.final_text = Some("noted".into());
    reply.record(&Item::user_from(
        "[reply from digger to #2]\nfound it",
        Some(MessageOrigin::Agent),
    ));
    assert!(reply.final_reply().is_none());
}

/// A joined reply asks for no answer (#108): the final already given stays the
/// answer until the model gives another one.
#[test]
fn a_joining_reply_keeps_the_final_already_given() {
    for input in [
        "[reply from helper]\ncontinue this turn",
        "[reply from helper to #2, #3]\ncontinue this turn",
    ] {
        let mut reply = TurnReply::default();
        reply.record(&Item::user_from(
            "[request #1 from root]\nwhat is it?",
            Some(MessageOrigin::Agent),
        ));
        reply.final_text = Some("the answer".into());
        reply.record(&Item::user_from(input, Some(MessageOrigin::Agent)));
        assert_eq!(reply.reply(), "the answer");
        assert_eq!(reply.sources.len(), 1);
        reply.final_text = Some("a later final".into());
        assert_eq!(reply.reply(), "a later final");
    }
}

// ---------------------------------------------------------------------------
// Several hops: requests down the tree, replies to requesters, and notes
// across and up. Every scenario uses a scripted model.

#[tokio::test]
async fn a_grandchild_replies_to_each_distinct_requester_once() {
    let s = session(script(serde_json::json!([
        { "agent": "digger", "text": "Found it." },
        { "agent": "lead", "text": "Noted." },
    ])));
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents
        .create("lead", create_request("digger"))
        .await
        .unwrap();
    s.agents.send(ROOT, "digger", "first").unwrap();
    s.agents.send(ROOT, "digger", "second").unwrap();
    s.agents.send("lead", "digger", "third").unwrap();
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        [
            "[reply from digger to #1, #2]\nFound it.",
            "[reply from lead]\nNoted.",
        ]
    );
    let lead = said(&s.agents.entry("lead").unwrap().journal.unwrap());
    assert_eq!(lead, ["[reply from digger to #3]\nFound it.", "Noted."]);
    assert_eq!(s.agents.entry("digger").unwrap().turns, 1);
}

/// Holds the grandchild until the test observes its creator's idle state.
struct GatedDigger {
    inner: Arc<Mock>,
    release: Notify,
}

#[async_trait]
impl bruh_core::Provider for GatedDigger {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(
        &self,
        req: bruh_core::provider::Request<'_>,
        tx: &bruh_core::EventTx,
    ) -> Result<bruh_core::Response> {
        if req.system.contains("You are the agent `digger`") {
            self.release.notified().await;
        }
        self.inner.stream(req, tx).await
    }
}

#[tokio::test]
async fn a_descendant_reply_resumes_an_idle_creator_and_its_result_reaches_root() {
    let provider = Arc::new(GatedDigger {
        inner: script(serde_json::json!([
            { "agent": "lead", "calls": [call("delegate", serde_json::json!({
                "action": "create", "name": "digger", "task": "find the bug" }))] },
            { "agent": "lead", "text": "Delegated; waiting for results." },
            { "agent": "digger", "text": "Found the bug." },
            { "agent": "lead", "text": "The fix is ready." },
        ])),
        release: Notify::new(),
    });
    let s = session(provider.clone());
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents.send(ROOT, "lead", "fix it").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.agents.entry("lead").unwrap().turns != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(s.agents.entry("lead").unwrap().state, State::Idle);
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from lead to #1]\nDelegated; waiting for results."]
    );
    provider.release.notify_one();
    idle(&s.agents).await;
    assert_eq!(s.agents.entry("lead").unwrap().turns, 2);
    assert_eq!(
        s.root.inbox().pending_users(),
        [
            "[reply from lead to #1]\nDelegated; waiting for results.",
            "[reply from lead]\nThe fix is ready.",
        ]
    );
    let lead = said(&s.agents.entry("lead").unwrap().journal.unwrap());
    assert!(
        lead.iter()
            .any(|text| text == "[reply from digger to #2]\nFound the bug.")
    );
}

/// A reply asks for no answer: a creator that says nothing to it is waiting,
/// not failing, and has nothing to pass up.
#[tokio::test]
async fn a_creator_silent_after_a_descendant_reply_forwards_nothing() {
    let provider = Arc::new(GatedDigger {
        inner: script(serde_json::json!([
            { "agent": "lead", "calls": [call("delegate", serde_json::json!({
                "action": "create", "name": "digger", "task": "find the bug" }))] },
            { "agent": "lead", "text": "Delegated; waiting for results." },
            { "agent": "digger", "text": "Found the bug." },
            { "agent": "lead", "usage": { "input": 100, "output": 2 } },
        ])),
        release: Notify::new(),
    });
    let s = session(provider.clone());
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents.send(ROOT, "lead", "fix it").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.agents.entry("lead").unwrap().turns != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    provider.release.notify_one();
    idle(&s.agents).await;

    let lead = s.agents.entry("lead").unwrap();
    assert_eq!(lead.turns, 2);
    assert_eq!(lead.state, State::Idle);
    assert_eq!(
        lead.last_reply.as_deref(),
        Some("Delegated; waiting for results.")
    );
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from lead to #1]\nDelegated; waiting for results."]
    );
}

/// Sends a sibling's note to `helper` while helper's first provider request is
/// in flight, so the note joins the turn that answers the request.
struct NoteWhileAnswering {
    inner: Arc<Mock>,
    agents: std::sync::Mutex<Option<Agents>>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl bruh_core::Provider for NoteWhileAnswering {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(
        &self,
        req: bruh_core::provider::Request<'_>,
        tx: &bruh_core::EventTx,
    ) -> Result<bruh_core::Response> {
        if req.system.contains("You are the agent `helper`")
            && self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            let agents = self
                .agents
                .lock()
                .unwrap()
                .clone()
                .expect("agents installed");
            assert!(matches!(
                agents.send("peer", "helper", "fyi: unrelated").unwrap(),
                Sent::Note
            ));
        }
        self.inner.stream(req, tx).await
    }
}

/// #108: a request is answered with a final message; a note joins the same
/// turn and the model says nothing to it. The requester still gets the final.
#[tokio::test]
async fn silence_to_a_joined_note_keeps_the_answer_already_given() {
    let provider = Arc::new(NoteWhileAnswering {
        inner: script(serde_json::json!([
            { "agent": "helper", "text": "The answer is 42." },
            { "agent": "helper", "usage": { "input": 100, "output": 2 } },
        ])),
        agents: std::sync::Mutex::new(None),
        calls: Default::default(),
    });
    let s = session(provider.clone());
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.create(ROOT, create_request("peer")).await.unwrap();
    *provider.agents.lock().unwrap() = Some(s.agents.clone());
    s.agents
        .send(ROOT, "helper", "what is the answer?")
        .unwrap();
    idle(&s.agents).await;
    *provider.agents.lock().unwrap() = None;
    let helper = s.agents.entry("helper").unwrap();
    assert_eq!(helper.turns, 1, "the note joined the turn that answered");
    assert_eq!(helper.last_reply.as_deref(), Some("The answer is 42."));
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from helper to #1]\nThe answer is 42."]
    );
}

/// A note asks for no answer either: silence to it is the answer.
#[tokio::test]
async fn silence_to_a_note_is_an_answer() {
    let mut s = session(script(serde_json::json!([
        { "usage": { "input": 100, "output": 2 } },
    ])));
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    assert!(matches!(
        s.agents.send("lead", ROOT, "fyi").unwrap(),
        Sent::Note
    ));
    assert_eq!(s.root.inbox().pending_users(), ["[note from lead]\nfyi"]);

    let (tx, _rx) = bruh_core::event::channel();
    assert!(
        s.root.run_pending(&tx).await.unwrap(),
        "the note ran a step"
    );

    assert_eq!(s.root.items().len(), 1, "{:?}", s.root.items());
    assert!(
        matches!(&s.root.items()[0], Item::Message { text, .. } if text == "[note from lead]\nfyi")
    );
}

#[tokio::test]
async fn a_deleted_descendant_failure_resumes_its_creator_and_reaches_root() {
    let provider = Arc::new(GatedDigger {
        inner: script(serde_json::json!([
            { "agent": "lead", "calls": [call("delegate", serde_json::json!({
                "action": "create", "name": "digger", "task": "find the bug" }))] },
            { "agent": "lead", "text": "Delegated." },
            { "agent": "digger", "text": "never released" },
            { "agent": "lead", "text": "Digger was deleted; reporting failure." },
        ])),
        release: Notify::new(),
    });
    let s = session(provider);
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents.send(ROOT, "lead", "fix it").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.agents.entry("lead").unwrap().turns != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    s.agents.delete(Some(ROOT), "digger").unwrap();
    idle(&s.agents).await;
    assert_eq!(s.agents.entry("lead").unwrap().turns, 2);
    assert_eq!(
        s.root.inbox().pending_users(),
        [
            "[reply from lead to #1]\nDelegated.",
            "[reply from lead]\nDigger was deleted; reporting failure.",
        ]
    );
    let lead = said(&s.agents.entry("lead").unwrap().journal.unwrap());
    assert!(
        lead.iter()
            .any(|text| text == "[reply from digger to #2]\ndigger was deleted")
    );
}

struct TrimRequests(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait]
impl bruh_core::compaction::Compactor for TrimRequests {
    async fn compact(
        &mut self,
        history: &[Item],
        _: &mut dyn bruh_core::interceptor::InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let latest_request = history.iter().rposition(
            |item| matches!(item, Item::Message { text, .. } if text.starts_with("[request #")),
        );
        let mut compacted = vec![Item::user_from(
            "Checkpoint: finish both requests.",
            Some(MessageOrigin::Compaction),
        )];
        compacted.extend(
            history
                .iter()
                .enumerate()
                .filter(|(at, item)| {
                    Some(*at) == latest_request
                        || !matches!(item,
            Item::Message { text, .. } if text.starts_with("[request #"))
                })
                .map(|(_, item)| item.clone()),
        );
        Ok(Some(compacted))
    }
}

struct CompactingFactory {
    inner: Fixture,
    compactions: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Factory for CompactingFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        self.inner
            .build(build)
            .await?
            .with_plugin("trim-requests", |host| {
                host.compactor_at_percent(TrimRequests(self.compactions.clone()), 50)
            })
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

#[tokio::test]
async fn compaction_removing_older_request_headers_does_not_lose_reply_ownership() {
    let script: Script = serde_json::from_value(serde_json::json!({
        "window": 100,
        "steps": [
            { "agent": "helper", "calls": [call("list", serde_json::json!({"action":"list"}))],
              "usage": {"input":80} },
            { "agent": "helper", "text": "Both requests completed." },
        ],
    }))
    .unwrap();
    let provider = Arc::new(Mock::new(script));
    let s = session(provider.clone());
    let compactions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let agents = Agents::new(
        Arc::new(CompactingFactory {
            inner: Fixture { provider },
            compactions: compactions.clone(),
        }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    agents.attach_root(s.root.inbox(), Some(&s.journal));
    agents.create(ROOT, create_request("helper")).await.unwrap();
    agents.send(ROOT, "helper", "first").unwrap();
    agents.send(ROOT, "helper", "second").unwrap();
    idle(&agents).await;
    assert_eq!(compactions.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from helper to #1, #2]\nBoth requests completed."]
    );
    assert!(agents.entry("helper").unwrap().waiting.is_empty());
    let history = said(&agents.entry("helper").unwrap().journal.unwrap());
    let retained_requests = history
        .iter()
        .filter(|text| text.starts_with("[request #"))
        .collect::<Vec<_>>();
    assert_eq!(retained_requests.len(), 1, "{history:?}");
    assert!(retained_requests[0].ends_with("]\nsecond"), "{history:?}");
    assert!(
        history.iter().any(|text| text.starts_with("Checkpoint:")),
        "{history:?}"
    );
}

#[tokio::test]
async fn siblings_exchange_notes_without_automatic_replies() {
    let s = session(script(serde_json::json!([
        { "agent": "slow", "text": "Took z." },
    ])));
    s.agents.create(ROOT, create_request("fast")).await.unwrap();
    s.agents.create(ROOT, create_request("slow")).await.unwrap();
    assert!(matches!(
        s.agents.send("fast", "slow", "take z").unwrap(),
        Sent::Note
    ));
    idle(&s.agents).await;
    let slow = said(&s.agents.entry("slow").unwrap().journal.unwrap());
    assert_eq!(slow, ["[note from fast]\ntake z", "Took z."]);
    assert_eq!(s.agents.entry("fast").unwrap().turns, 0);
    assert!(s.root.inbox().is_empty());
}

#[tokio::test]
async fn stopping_or_deleting_an_agent_clears_its_requests() {
    let s = session(script(serde_json::json!([
        { "agent": "digger", "delay_ms": 5000, "text": "never" },
    ])));
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents
        .create("lead", create_request("digger"))
        .await
        .unwrap();
    s.agents.send(ROOT, "digger", "dig forever").unwrap();
    s.agents.send(ROOT, "digger", "also dig here").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.agents.entry("digger").unwrap().state != State::Running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    s.agents.stop(Some(ROOT), "digger").unwrap();
    idle(&s.agents).await;
    let digger = s.agents.entry("digger").unwrap();
    assert_eq!(digger.state, State::Idle);
    assert!(digger.waiting.is_empty());
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from digger to #1, #2]\ndigger was stopped"]
    );
    s.agents.send(ROOT, "digger", "try again").unwrap();
    s.agents.send(ROOT, "digger", "and again").unwrap();
    assert_eq!(
        s.agents.delete(Some(ROOT), "lead").unwrap(),
        ["lead", "digger"]
    );
    assert_eq!(
        s.root.inbox().pending_users(),
        [
            "[reply from digger to #1, #2]\ndigger was stopped",
            "[reply from digger to #3, #4]\ndigger was deleted",
        ]
    );
    assert!(s.agents.send(ROOT, "digger", "hello?").is_err());
    let deleted: Vec<_> = s.agents.deleted().into_iter().map(|d| d.name).collect();
    assert_eq!(deleted, ["lead", "digger"]);
}

#[tokio::test]
async fn a_failed_turn_delivers_one_failure_for_duplicate_requests() {
    let s = session(script(serde_json::json!([
        { "agent": "helper", "error": "deliberate failure" },
    ])));
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.send(ROOT, "helper", "first").unwrap();
    s.agents.send(ROOT, "helper", "second").unwrap();
    idle(&s.agents).await;
    let replies = s.root.inbox().pending_users();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(
        replies[0].starts_with("[reply from helper to #1, #2]\nhelper failed:"),
        "{replies:?}"
    );
    assert!(replies[0].contains("deliberate failure"), "{replies:?}");
    assert!(s.agents.entry("helper").unwrap().waiting.is_empty());
}

#[tokio::test]
async fn a_reply_for_an_old_root_conversation_is_not_delivered_to_its_replacement() {
    let mut s = session(script(serde_json::json!([
        { "agent": "helper", "text": "old answer" },
    ])));
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.send(ROOT, "helper", "old question").unwrap();
    // Replace the root conversation without replacing the shared tree first:
    // root_generation still identifies the requester that sent this question.
    s.root.resume(Vec::new()).unwrap();
    idle(&s.agents).await;
    assert!(s.root.inbox().pending_users().is_empty());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run_pending(&tx).await.unwrap();
    assert!(!s.root.items().iter().any(|item| matches!(item,
        Item::Message { text, .. } if text.contains("old answer"))));
    assert_eq!(
        s.agents.entry("helper").unwrap().last_reply.as_deref(),
        Some("old answer")
    );
    assert!(s.agents.entry("helper").unwrap().waiting.is_empty());
}

#[tokio::test]
async fn an_agent_keeps_answering_its_creator_without_the_human_speaking() {
    const TURNS: usize = 25;
    let steps: Vec<_> = (1..=TURNS)
        .map(|n| serde_json::json!({ "agent": "worker", "text": format!("done {n}") }))
        .collect();
    let s = session(script(serde_json::Value::Array(steps)));
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    for n in 1..=TURNS {
        s.agents
            .send(ROOT, "worker", &format!("task {n}"))
            .expect("an idle agent accepts its creator's request");
        idle(&s.agents).await;
    }
    let worker = s.agents.entry("worker").unwrap();
    assert_eq!(worker.state, State::Idle);
    assert_eq!(worker.turns, TURNS as u32);
    let expected: Vec<String> = (1..=TURNS)
        .map(|n| format!("[reply from worker to #{n}]\ndone {n}"))
        .collect();
    assert_eq!(s.root.inbox().pending_users(), expected);
}

#[tokio::test]
async fn a_whole_tree_comes_back_and_remembers() {
    let provider = script(serde_json::json!([
        { "calls": [call("r1", serde_json::json!({
            "action": "create", "name": "lead", "task": "remember: the code is 7" }))] },
        { "agent": "lead", "calls": [call("l1", serde_json::json!({
            "action": "create", "name": "digger", "task": "remember: the dig is 9",
            "tools": ["script"] }))] },
        { "agent": "digger", "text": "dig noted" },
        { "agent": "lead", "text": "code noted" },
        { "text": "ok" },
    ]));
    let mut s = session(provider);
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    idle(&s.agents).await;
    s.agents.attach_root(Inbox::new(), None);
    tokio::time::sleep(Duration::from_millis(20)).await;

    // A new process with a new script: the restored agents answer from it,
    // and their requests carry their old conversations along.
    let provider = script(serde_json::json!([
        { "agent": "digger", "text": "the dig was 9" },
    ]));
    let base = Registry::new();
    let script_tool = Arc::new(bruh_script::TypeScriptTool::default());
    base.register(script_tool.clone(), script_tool.definition())
        .unwrap();
    let again = Agents::new(
        Arc::new(Fixture { provider }),
        base,
        Vec::new(),
        Limits::default(),
    );
    let root = Inbox::new();
    again.attach_root(root.clone(), Some(&s.journal));
    let (restored, failed) = again.restore().await;
    assert_eq!(restored, ["lead", "digger"], "{failed:?}");
    let tree: Vec<_> = again
        .entries()
        .into_iter()
        .map(|e| (e.name, e.parent, e.depth, e.tools))
        .collect();
    assert_eq!(tree[1].1, "lead");
    assert_eq!(tree[1].2, 2);
    assert_eq!(tree[1].3.as_deref(), Some(&["script".to_string()][..]));

    let Sent::Request { .. } = again.send(ROOT, "digger", "what was the dig?").unwrap() else {
        panic!("root → grandchild is a request");
    };
    idle(&again).await;
    assert_eq!(
        root.pending_users(),
        ["[reply from digger to #3]\nthe dig was 9"]
    );
    let journal = again.entry("digger").unwrap().journal.unwrap();
    let records = bruh_session_store::load(&journal).unwrap().items;
    let said: Vec<_> = records
        .iter()
        .filter_map(|i| match i {
            Item::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        said,
        [
            "[request #2 from lead]\nremember: the dig is 9",
            "dig noted",
            "[request #3 from root]\nwhat was the dig?",
            "the dig was 9",
        ],
        "one journal holds both lives"
    );
}

fn said(journal: &Path) -> Vec<String> {
    bruh_session_store::load(journal)
        .unwrap()
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Message { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Stress: a model that echoes, a tree of agents, many concurrent messages from
// random senders, and stops and a delete thrown in. Nothing may deadlock,
// and no request may stay pending.

/// Answers every request with the last message it was sent, after a short,
/// varying delay, and never calls a tool.
struct Echo {
    rounds: std::sync::atomic::AtomicU64,
}

#[async_trait]
impl bruh_core::Provider for Echo {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(
        &self,
        req: bruh_core::provider::Request<'_>,
        _tx: &bruh_core::EventTx,
    ) -> Result<bruh_core::Response> {
        let n = self
            .rounds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(1 + n % 7)).await;
        let last = req
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        Ok(bruh_core::Response {
            items: vec![Item::assistant(format!("echo: {last}"))],
            usage: Default::default(),
            ttft: None,
        })
    }
}

struct EchoFactory(Arc<Echo>);

#[async_trait]
impl Factory for EchoFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        Ok(Agent::new(
            self.0.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hundreds_of_crossing_messages_all_resolve_and_nothing_hangs() {
    let dir = tempfile::tempdir().unwrap();
    let echo = Arc::new(Echo {
        rounds: Default::default(),
    });
    let agents = Agents::new(
        Arc::new(EchoFactory(echo.clone())),
        Registry::new(),
        Vec::new(),
        Limits {
            agents: 8,
            depth: 2,
        },
    );
    let root = Agent::new(
        echo,
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    agents.attach_root(root.inbox(), Some(&dir.path().join("root.jsonl")));
    let make = |name: &str| Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: dir.path().into(),
        computer: None,
        tools: None,
    };
    for (creator, name) in [
        (ROOT, "a"),
        (ROOT, "b"),
        (ROOT, "c"),
        ("a", "a1"),
        ("a", "a2"),
        ("b", "b1"),
        ("c", "c1"),
    ] {
        agents.create(creator, make(name)).await.unwrap();
    }
    let names = [ROOT, "a", "b", "c", "a1", "a2", "b1", "c1"];

    // A deterministic shuffle: no dependency, same sequence every run.
    let mut seed = 0x2545F4914F6CDD1Du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let (mut requests, mut notes) = (0, 0);
    for i in 0..400 {
        let from = names[(next() % names.len() as u64) as usize];
        let to = names[(next() % names.len() as u64) as usize];
        if from == to {
            continue;
        }
        match agents.send(from, to, &format!("message {i}")) {
            Ok(Sent::Request { .. }) => requests += 1,
            Ok(Sent::Note) => notes += 1,
            // Deleted agents can neither send nor be sent to.
            Err(_) if i > 250 && ["b", "b1"].iter().any(|d| *d == from || *d == to) => {}
            Err(error) => panic!("{from} → {to}: {error}"),
        }
        if i == 150 {
            // Interrupt whoever happens to be mid-turn.
            for name in ["a", "b", "c1"] {
                agents.stop(None, name).unwrap();
            }
        }
        if i == 250 {
            // b takes b1 with it; their requests must be refused, not lost.
            agents.delete(None, "b").unwrap();
        }
        if i % 25 == 0 {
            tokio::task::yield_now().await;
        }
    }
    assert!(
        requests > 50 && notes > 50,
        "{requests} requests, {notes} notes"
    );

    idle(&agents).await;
    for entry in agents.entries() {
        assert!(
            entry.waiting.is_empty(),
            "{} still owes {:?}",
            entry.name,
            entry.waiting
        );
        assert_eq!(entry.state, State::Idle, "{}", entry.name);
    }
    let live: Vec<_> = agents.entries().into_iter().map(|e| e.name).collect();
    assert_eq!(live, ["a", "a1", "a2", "c", "c1"]);
}

#[tokio::test]
async fn a_child_keeps_nested_tools_nested_and_lists_them_once() {
    use bruh_core::{Exposure, ToolDef, ToolOut};
    struct Leaf;
    #[async_trait::async_trait]
    impl bruh_core::Tool for Leaf {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            ToolOut::ok("ok")
        }
    }
    struct Carrier;
    #[async_trait::async_trait]
    impl bruh_core::execution::Coordinator for Carrier {
        async fn execute(
            &self,
            _: serde_json::Value,
            _: Arc<dyn bruh_core::execution::Host>,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }
    #[async_trait::async_trait]
    impl bruh_core::Tool for Carrier {
        fn coordinator(&self) -> Option<&dyn bruh_core::execution::Coordinator> {
            Some(self)
        }
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            ToolOut::err("admitted with a host")
        }
    }
    let def = |name: &str| ToolDef {
        name: name.into(),
        description: format!("{name} tool"),
        parameters: serde_json::json!({"type":"object"}),
        asyncness: Default::default(),
        concurrency: Default::default(),
    };
    let base = Registry::new();
    base.register(Arc::new(Carrier), def("script")).unwrap();
    base.register(Arc::new(Leaf), def("docs.search"))
        .unwrap()
        .set_exposure(Exposure::Nested)
        .unwrap();
    let s = session_with_registry(script(serde_json::json!([])), base);
    let spec = Spec {
        name: "child".into(),
        parent: ROOT.into(),
        provider: ProviderId::default_instance("mock"),
        model: "mock".into(),
        effort: None,
        cwd: s._dir.path().to_path_buf(),
        computer: None,
        tools: None,
        plugin_tools: None,
        journal: None,
        deleted: false,
        created: 0,
    };
    let child = s
        .agents
        .tools_for(&spec, s.agents.new_life(), &s.agents.shared.base.snapshot())
        .unwrap();
    assert_eq!(
        child.snapshot().exposure("docs.search"),
        Some(Exposure::Nested)
    );
    // Its own script operations, nested too, beside its own `agents`.
    assert!(child.get("agents.create").is_none());
    for name in script::NAMES {
        assert_eq!(child.snapshot().exposure(name), Some(Exposure::Nested));
    }
    let advertised = child.specs();
    assert!(!advertised.iter().any(|spec| spec.name == "docs.search"));
    let script = advertised
        .iter()
        .find(|spec| spec.name == "script")
        .unwrap();
    // Recomposed from the child's catalog, not copied with the parent's listing.
    assert_eq!(
        script.description,
        "script tool\n\n13 more tools are callable only from inside this tool."
    );
}

#[tokio::test]
async fn running_agent_tracks_live_step_parallel_tools_and_clears_tool_activity_on_end() {
    use bruh_core::provider::{Request as ModelRequest, Response};
    use bruh_core::tool::{Tool, ToolOut};

    struct Hold {
        started: Notify,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl Tool for Hold {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            self.started.notify_one();
            let _ = self.release.acquire().await.unwrap();
            ToolOut::ok("done")
        }
    }

    struct LiveProvider {
        round: std::sync::Mutex<usize>,
        awaiting_second: Notify,
        finish_second: Notify,
    }

    #[async_trait]
    impl bruh_core::Provider for LiveProvider {
        fn name(&self) -> &str {
            "mock"
        }
        fn default_model(&self) -> &str {
            "mock-1"
        }
        async fn stream(&self, _: ModelRequest<'_>, tx: &bruh_core::EventTx) -> Result<Response> {
            let round = {
                let mut g = self.round.lock().unwrap();
                *g += 1;
                *g
            };
            if round == 1 {
                let _ = tx.send(Event::Retry {
                    attempt: 1,
                    max_retries: 3,
                    delay: Duration::from_secs(5),
                    error: "429 rate limited".into(),
                    reset_output: true,
                });
                let _ = tx.send(Event::ReasoningDelta("thinking...".into()));
                return Ok(Response {
                    items: vec![
                        Item::ToolCall {
                            id: "fast".into(),
                            name: "fast".into(),
                            args: r#"{"n":1}"#.into(),
                            opaque: None,
                        },
                        Item::ToolCall {
                            id: "hold".into(),
                            name: "hold".into(),
                            args: r#"{"n":2}"#.into(),
                            opaque: None,
                        },
                    ],
                    usage: Default::default(),
                    ttft: None,
                });
            }
            self.awaiting_second.notify_one();
            self.finish_second.notified().await;
            let _ = tx.send(Event::TextDelta("all clear".into()));
            Ok(Response {
                items: vec![Item::assistant("all clear")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }

    struct Fast;
    #[async_trait]
    impl Tool for Fast {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            ToolOut::ok("fast")
        }
    }

    let hold = Arc::new(Hold {
        started: Notify::new(),
        release: tokio::sync::Semaphore::new(0),
    });
    let base = Registry::new();
    let def = |name: &str| bruh_core::tool::ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: serde_json::json!({"type":"object"}),
        asyncness: Default::default(),
        concurrency: bruh_core::tool::Concurrency::Parallel,
    };
    base.register(Arc::new(Fast), def("fast")).unwrap();
    base.register(hold.clone(), def("hold")).unwrap();

    let provider = Arc::new(LiveProvider {
        round: std::sync::Mutex::new(0),
        awaiting_second: Notify::new(),
        finish_second: Notify::new(),
    });
    let s = session_with_registry(provider.clone(), base);
    s.agents
        .create(
            ROOT,
            Create {
                name: "worker".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: s._dir.path().to_path_buf(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    let mut sub = s.agents.subscribe();
    s.agents.send(ROOT, "worker", "go").unwrap();

    hold.started.notified().await;
    // Wait until `fast` finishes while `hold` is still running: `activity` must
    // advance to `hold` rather than staying on `fast` or turning into None.
    loop {
        let entry = s.agents.entry("worker").unwrap();
        if entry
            .activity
            .as_ref()
            .is_some_and(|(name, _)| name == "hold")
            && matches!(entry.step, Some((LiveStep::RunningTools { total: 1 }, _)))
        {
            break;
        }
        sub.changed().await.unwrap();
    }

    hold.release.add_permits(1);
    provider.awaiting_second.notified().await;
    // Now tools are done and round 2 is awaiting provider: `activity` must be
    // cleared and `step` must say `AwaitingProvider`, never stuck on `hold`.
    loop {
        let entry = s.agents.entry("worker").unwrap();
        if entry.activity.is_none()
            && matches!(entry.step, Some((LiveStep::AwaitingProvider, _)))
            && entry.turn.is_some_and(|(_, calls)| calls == 2)
        {
            break;
        }
        sub.changed().await.unwrap();
    }

    provider.finish_second.notify_one();
    loop {
        let entry = s.agents.entry("worker").unwrap();
        if entry.state == State::Idle {
            assert!(entry.activity.is_none());
            assert!(entry.step.is_none());
            assert!(entry.turn.is_none());
            assert!(entry.last_error.is_none());
            break;
        }
        sub.changed().await.unwrap();
    }
}

/// The one reader of reply headers gives every request a reply names, in the
/// order written, and nothing for one that is not a reply's header.
#[test]
fn reply_headers_name_their_sender_and_every_request() {
    let parse = |line| parse_reply_header(line).map(|r| (r.from, r.requests));
    assert_eq!(parse("[reply from scout]"), Some(("scout", vec![])));
    // Root is no agent one can create, but it replies.
    assert_eq!(parse("[reply from root to #3]"), Some(("root", vec![3])));
    assert_eq!(parse("[reply from scout to #3]"), Some(("scout", vec![3])));
    assert_eq!(
        parse("[reply from scout to #12, #3, #40]"),
        Some(("scout", vec![12, 3, 40]))
    );
    assert_eq!(
        reply_header("scout", &[4, 3, 4]),
        "[reply from scout to #3, #4]"
    );
    assert_eq!(reply_header("scout", &[]), "[reply from scout]");
    for line in [
        "[reply from scout to #3, #x]",
        "[reply from scout to #3 #4]",
        "[reply from scout to #]",
        "[reply from ]",
        "[reply from scout to 3]",
        "[reply from scout and more]",
        "[reply from Scout]",
        "[reply from scout to #3]\n",
        "[note from scout]",
        "reply from scout",
    ] {
        assert_eq!(parse(line), None, "{line}");
    }
}
