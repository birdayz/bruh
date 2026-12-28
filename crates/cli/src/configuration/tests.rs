use super::*;
use async_trait::async_trait;
use bruh_config::{ConfigHub, FileLoader, MemoryLoader, runtime::Retirement};
use bruh_core::{
    Agent, Item, Provider, Request, Response, Usage, event::EventTx, session::SessionRecord,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

#[derive(Default)]
struct Fixture {
    seen: Mutex<Vec<(Vec<Item>, bruh_core::provider::OutputOptions)>>,
    block: AtomicBool,
    fail: AtomicBool,
    entered: Notify,
    release: Notify,
}
#[async_trait]
impl Provider for Fixture {
    fn name(&self) -> &str {
        "fixture"
    }
    fn default_model(&self) -> &str {
        "fixture"
    }
    fn supports_json_schema(&self) -> bool {
        true
    }
    fn is_retryable(&self, _: &anyhow::Error) -> bool {
        true
    }
    async fn stream(&self, request: Request<'_>, _: &EventTx) -> Result<Response> {
        self.seen
            .lock()
            .unwrap()
            .push((request.items.to_vec(), request.output.clone()));
        if self.block.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        if self.fail.swap(false, Ordering::SeqCst) {
            anyhow::bail!("fixture: retryable failure");
        }
        Ok(Response {
            items: vec![Item::assistant(if request.output.json_schema.is_some() {
                r#"{"summary":"checkpoint"}"#
            } else {
                "checkpoint"
            })],
            usage: Usage {
                input: 10,
                output: 2,
                ..Default::default()
            },
            ttft: None,
        })
    }
}
fn owners(components: &mut Components) {
    components
        .runtime
        .reconciled("mcp", |c| c.mcp.clone(), Retirement::Revoke)
        .unwrap();
}
fn history() -> Vec<SessionRecord> {
    vec![
        Item::user("old"),
        Item::assistant("earlier work ".repeat(25000)),
        Item::user("current"),
    ]
    .into_iter()
    .map(SessionRecord::Item)
    .collect()
}
fn agent(components: &Components, fixture: Arc<Fixture>) -> Agent {
    Agent::new(
        fixture,
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_managed_retry(components.retry.clone())
    .unwrap()
    .with_plugin("compaction", |host| {
        host.managed_compactor(components.compactor.clone())
    })
    .unwrap()
}
async fn timeout<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(5), future)
        .await
        .unwrap()
}

/// A trigger edited in the file reaches a session that is already running: the
/// next model step resolves it from the new generation, without a restart.
#[tokio::test]
async fn a_live_trigger_edit_applies_to_a_running_session_from_its_next_step() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "compaction: {strategy: summary}\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let fixture = Arc::new(Fixture::default());
    let mut agent = agent(&components, fixture.clone());
    let (tx, _) = bruh_core::event::channel();
    agent.resume(history()).unwrap();
    agent.run("first", &tx).await.unwrap();
    assert_eq!(
        fixture.seen.lock().unwrap().len(),
        1,
        "the default trigger, and no window: no compaction"
    );

    let mut updates = handle.subscribe();
    let replacement = dir.path().join("replacement");
    std::fs::write(
        &replacement,
        "compaction: {strategy: summary, overrides: [{provider: {type: fixture}, \
         trigger_tokens: 10}]}\n",
    )
    .unwrap();
    std::fs::rename(replacement, &path).unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();

    // The first step measured 10 input tokens: the new provider-level trigger
    // compacts before the next request.
    agent.run("second", &tx).await.unwrap();
    let seen = fixture.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "a summary request, then the step");
    assert!(matches!(
        seen[1].0.last(),
        Some(Item::Message { text, .. }) if text.contains("Do not continue the task")
    ));
    assert!(
        seen[2]
            .0
            .iter()
            .any(|item| matches!(item, Item::Message { text, .. } if text.contains("checkpoint")))
    );
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[tokio::test]
async fn file_reload_changes_existing_agent_engine_and_output_mode_and_rejects_invalid_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "compaction: {strategy: chunked}\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let fixture = Arc::new(Fixture::default());
    let mut agent = agent(&components, fixture.clone());
    let (tx, _) = bruh_core::event::channel();
    agent.resume(history()).unwrap();
    agent.compact(&tx).await.unwrap();
    assert!(fixture.seen.lock().unwrap().len() > 1);
    assert!(
        fixture
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|(items, _)| serde_json::to_vec(items).unwrap().len() <= 64 * 1024)
    );

    let mut updates = handle.subscribe();
    let replacement = dir.path().join("replacement");
    std::fs::write(
        &replacement,
        "compaction: {strategy: summary, strategies: {summary: {structured_output: true}}}\nretry: {max_retries: 0}\n",
    )
    .unwrap();
    std::fs::rename(replacement, &path).unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    fixture.seen.lock().unwrap().clear();
    agent.resume(history()).unwrap();
    agent.compact(&tx).await.unwrap();
    assert_eq!(fixture.seen.lock().unwrap().len(), 1);
    assert!(fixture.seen.lock().unwrap()[0].1.json_schema.is_some());
    assert_eq!(components.retry.pin().unwrap().max_retries, 0);

    let mut errors = components.runtime.diagnostics();
    std::fs::write(&path, "compaction: {strategy: misspelled}\n").unwrap();
    let error = timeout(errors.recv()).await.unwrap();
    assert_eq!(error.section, "source");
    assert!(error.message.contains("misspelled"));
    // A trigger out of range is refused too, keeping the generation in use.
    std::fs::write(
        &path,
        "compaction: {strategy: summary, strategies: {summary: {structured_output: true}}, trigger_percent: 0}\n",
    )
    .unwrap();
    let error = timeout(errors.recv()).await.unwrap();
    assert_eq!(error.section, "compaction");
    assert!(
        error.message.contains("trigger_percent"),
        "{}",
        error.message
    );
    assert_eq!(
        *components.compactor.pin().unwrap().triggers(),
        bruh_core::compaction::Triggers::default()
    );
    // So is a trigger that is both a percentage and a token count.
    std::fs::write(
        &path,
        "compaction: {strategy: summary, strategies: {summary: {structured_output: true}}, trigger_percent: 50, \
         trigger_tokens: 100000}\n",
    )
    .unwrap();
    let error = timeout(errors.recv()).await.unwrap();
    assert_eq!(error.section, "compaction");
    assert!(error.message.contains("not both"), "{}", error.message);
    assert_eq!(
        *components.compactor.pin().unwrap().triggers(),
        bruh_core::compaction::Triggers::default()
    );
    fixture.seen.lock().unwrap().clear();
    agent.resume(history()).unwrap();
    agent.compact(&tx).await.unwrap();
    assert_eq!(fixture.seen.lock().unwrap().len(), 1);
    assert!(fixture.seen.lock().unwrap()[0].1.json_schema.is_some());

    updates.borrow_and_update();
    std::fs::remove_file(&path).unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    fixture.seen.lock().unwrap().clear();
    agent.resume(history()).unwrap();
    agent.compact(&tx).await.unwrap();
    assert_eq!(fixture.seen.lock().unwrap().len(), 1);
    assert!(fixture.seen.lock().unwrap()[0].1.json_schema.is_none());
    assert_eq!(
        components.retry.pin().unwrap().max_retries,
        RetryPolicy::default().max_retries
    );
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[tokio::test]
async fn file_reload_changes_live_agent_admission_without_replacing_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "agents: {max_live: 1}\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let fixture = Arc::new(Fixture::default());
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(fixture.clone());
    let registry = bruh_core::Registry::new();
    let agents = crate::agents::agents(
        crate::agents::Factory {
            providers,
            session_plugins: Default::default(),
            system: "fixture".into(),
            retry: components.retry.clone(),
            compactor: components.compactor.clone(),
            context: None,
            skills: Arc::new(std::sync::OnceLock::new()),
            computers: None,
            scratch_home: None,
        },
        &registry,
        components.agent_limits.clone(),
    );
    let root = agent(&components, fixture);
    agents.attach_root(root.inbox(), None);
    let request = |name: &str| bruh_agents::Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: dir.path().into(),
        computer: None,
        tools: None,
    };
    let names = || {
        agents
            .entries()
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>()
    };
    let replace = |text: &str| {
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, text).unwrap();
        std::fs::rename(replacement, &path).unwrap();
    };
    timeout(agents.create(bruh_agents::ROOT, request("first")))
        .await
        .unwrap();
    let error = timeout(agents.create(bruh_agents::ROOT, request("second")))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("session limit: 1"), "{error}");

    let mut updates = handle.subscribe();
    replace("agents: {max_live: 2}\n");
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    timeout(agents.create(bruh_agents::ROOT, request("second")))
        .await
        .unwrap();
    assert_eq!(names(), ["first", "second"]);

    replace("agents: {max_live: 1}\n");
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(names(), ["first", "second"]);
    let error = timeout(agents.create(bruh_agents::ROOT, request("third")))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("session limit: 1"), "{error}");

    let accepted_revision = handle.current().revision;
    let mut errors = components.runtime.diagnostics();
    replace("agents: {max_live: 0}\n");
    let error = timeout(errors.recv()).await.unwrap();
    assert_eq!(error.section, "source");
    assert!(error.message.contains("agents.max_live must be positive"));
    assert_eq!(handle.current().revision, accepted_revision);
    assert_eq!(components.agent_limits.pin().unwrap().agents, 1);
    assert_eq!(names(), ["first", "second"]);
    assert!(
        timeout(agents.create(bruh_agents::ROOT, request("third")))
            .await
            .is_err()
    );

    agents.delete(Some(bruh_agents::ROOT), "first").unwrap();
    assert!(
        timeout(agents.create(bruh_agents::ROOT, request("third")))
            .await
            .is_err(),
        "a count equal to the limit still blocks creation"
    );
    agents.delete(Some(bruh_agents::ROOT), "second").unwrap();
    timeout(agents.create(bruh_agents::ROOT, request("third")))
        .await
        .unwrap();
    assert_eq!(names(), ["third"]);

    std::fs::remove_file(&path).unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(components.agent_limits.pin().unwrap().agents, 50);
    timeout(agents.create(bruh_agents::ROOT, request("fourth")))
        .await
        .unwrap();
    assert_eq!(names(), ["third", "fourth"]);

    agents.attach_root(root.inbox(), None);
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[derive(Default)]
struct ScriptFixture {
    calls: AtomicUsize,
    block: AtomicBool,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl bruh_script::Host for ScriptFixture {
    fn operations(&self) -> Vec<bruh_script::Operation> {
        vec![bruh_script::Operation {
            name: "echo".into(),
            description: "Echo".into(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            mcp: None,
        }]
    }

    async fn call(
        &self,
        _: &str,
        args: serde_json::Value,
    ) -> std::result::Result<serde_json::Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.block.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(args)
    }
}

const SCRIPT_SOURCE: &str =
    "import { tools } from 'bruh'; export default (await tools.echo({value: 7})).value;";

async fn execute_script(
    tool: &dyn bruh_core::tool::Tool,
    fixture: Arc<ScriptFixture>,
) -> std::result::Result<serde_json::Value, String> {
    timeout(
        tool.coordinator()
            .unwrap()
            // With a deadline of its own, a foreground script is held to the
            // configured wall time; without one it may move to the background
            // and gets the background deadline instead.
            .execute(
                serde_json::json!({"source": SCRIPT_SOURCE, "timeout_ms": 3_600_000}),
                fixture,
            ),
    )
    .await
}

#[tokio::test]
async fn file_reload_changes_existing_script_tool_limits_and_preserves_last_good_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "version: 1\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let toolbox = bruh_core::Registry::new();
    let script = Arc::new(bruh_script::TypeScriptTool::with_managed_limits(
        components.script_limits.clone(),
    ));
    toolbox
        .register(script.clone(), script.definition())
        .unwrap();
    let tool = toolbox.get("script").unwrap();
    let fixture = Arc::new(ScriptFixture::default());
    let defaults = bruh_script::SourceLimits::default();
    let mut updates = handle.subscribe();
    let replace = |text: &str| {
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, text).unwrap();
        std::fs::rename(replacement, &path).unwrap();
    };

    for (field, low, high) in [
        ("bytes", 32, defaults.bytes),
        ("total_bytes", 32, defaults.total_bytes),
        ("characters", 32, defaults.characters),
        ("lexical_units", 8, defaults.lexical_units),
        ("delimiter_depth", 1, defaults.delimiter_depth),
    ] {
        let calls = fixture.calls.load(Ordering::SeqCst);
        replace(&format!("script: {{source: {{{field}: {low}}}}}\n"));
        timeout(updates.changed()).await.unwrap();
        timeout(components.runtime.settle(&handle)).await.unwrap();
        let error = execute_script(tool.as_ref(), fixture.clone())
            .await
            .unwrap_err();
        assert!(error.contains("limit"), "{field}: {error}");
        assert_eq!(fixture.calls.load(Ordering::SeqCst), calls);

        replace(&format!("script: {{source: {{{field}: {high}}}}}\n"));
        timeout(updates.changed()).await.unwrap();
        timeout(components.runtime.settle(&handle)).await.unwrap();
        assert_eq!(
            execute_script(tool.as_ref(), fixture.clone())
                .await
                .unwrap()["value"],
            7
        );
        assert_eq!(fixture.calls.load(Ordering::SeqCst), calls + 1);

        replace(&format!("script: {{source: {{{field}: {low}}}}}\n"));
        timeout(updates.changed()).await.unwrap();
        timeout(components.runtime.settle(&handle)).await.unwrap();
        assert!(
            execute_script(tool.as_ref(), fixture.clone())
                .await
                .is_err()
        );
        assert_eq!(fixture.calls.load(Ordering::SeqCst), calls + 1);

        let accepted_revision = handle.current().revision;
        let accepted_limits = components.script_limits.pin().unwrap().source.clone();
        let mut errors = components.runtime.diagnostics();
        replace(&format!("script: {{source: {{{field}: 0}}}}\n"));
        let error = timeout(errors.recv()).await.unwrap();
        assert_eq!(error.section, "source");
        assert!(error.message.contains("script.source"), "{error:?}");
        assert_eq!(handle.current().revision, accepted_revision);
        assert_eq!(
            components.script_limits.pin().unwrap().source,
            accepted_limits
        );
        assert!(
            execute_script(tool.as_ref(), fixture.clone())
                .await
                .is_err()
        );
        assert_eq!(fixture.calls.load(Ordering::SeqCst), calls + 1);

        replace("version: 1\n");
        timeout(updates.changed()).await.unwrap();
        timeout(components.runtime.settle(&handle)).await.unwrap();
        assert_eq!(components.script_limits.pin().unwrap().source, defaults);
        assert_eq!(
            execute_script(tool.as_ref(), fixture.clone())
                .await
                .unwrap()["value"],
            7
        );
        assert!(Arc::ptr_eq(&tool, &toolbox.get("script").unwrap()));
    }
    replace("script: {source: {modules: 7}}\n");
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(components.script_limits.pin().unwrap().source.modules, 7);
    assert_eq!(
        execute_script(tool.as_ref(), fixture.clone())
            .await
            .unwrap()["value"],
        7
    );
    assert!(Arc::ptr_eq(&tool, &toolbox.get("script").unwrap()));
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[tokio::test]
async fn file_reload_keeps_a_running_script_invocation_on_its_starting_limits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "version: 1\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let script = Arc::new(bruh_script::TypeScriptTool::with_managed_limits(
        components.script_limits.clone(),
    ));
    let fixture = Arc::new(ScriptFixture::default());
    fixture.block.store(true, Ordering::SeqCst);
    let work = {
        let script = script.clone();
        let fixture = fixture.clone();
        tokio::spawn(async move { execute_script(script.as_ref(), fixture).await })
    };
    timeout(fixture.entered.notified()).await;
    let mut updates = handle.subscribe();
    std::fs::write(&path, "script: {source: {bytes: 1}}\n").unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(components.script_limits.pin().unwrap().source.bytes, 1);
    fixture.release.notify_one();
    assert_eq!(timeout(work).await.unwrap().unwrap()["value"], 7);
    let error = execute_script(script.as_ref(), fixture.clone())
        .await
        .unwrap_err();
    assert!(error.contains("limit"), "{error}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[tokio::test]
async fn file_reload_of_wall_time_keeps_an_in_flight_script_on_its_pinned_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    // Node's library alone takes about 5 MiB of heap.
    std::fs::write(
        &path,
        "script: {execution: {foreground: {wall_time_ms: 5000}}, heap_bytes: 64000000}\n",
    )
    .unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let pinned = components.script_limits.pin().unwrap();
    assert_eq!(pinned.wall_time, std::time::Duration::from_secs(5));
    assert_eq!(pinned.heap_bytes, 64_000_000);
    drop(pinned);
    let script = Arc::new(bruh_script::TypeScriptTool::with_managed_limits(
        components.script_limits.clone(),
    ));
    let fixture = Arc::new(ScriptFixture::default());
    fixture.block.store(true, Ordering::SeqCst);
    let work = {
        let script = script.clone();
        let fixture = fixture.clone();
        tokio::spawn(async move { execute_script(script.as_ref(), fixture).await })
    };
    timeout(fixture.entered.notified()).await;
    let mut updates = handle.subscribe();
    std::fs::write(
        &path,
        "script: {execution: {foreground: {wall_time_ms: 100}}}\n",
    )
    .unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    let reloaded = components.script_limits.pin().unwrap();
    assert_eq!(reloaded.wall_time, std::time::Duration::from_millis(100));
    // Omitted fields return to defaults rather than keeping the previous value.
    assert_eq!(
        reloaded.heap_bytes,
        bruh_script::Limits::default().heap_bytes
    );
    drop(reloaded);
    // Well past the new deadline: the running invocation keeps its pinned one.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    fixture.release.notify_one();
    assert_eq!(timeout(work).await.unwrap().unwrap()["value"], 7);

    // The next invocation uses the reloaded deadline, host waits included.
    fixture.block.store(true, Ordering::SeqCst);
    let error = execute_script(script.as_ref(), fixture.clone())
        .await
        .unwrap_err();
    assert!(error.contains("wall time"), "{error}");

    let accepted_revision = handle.current().revision;
    let mut errors = components.runtime.diagnostics();
    std::fs::write(
        &path,
        "script: {execution: {foreground: {wall_time_ms: 0}}}\n",
    )
    .unwrap();
    let error = timeout(errors.recv()).await.unwrap();
    assert!(
        error
            .message
            .contains("script.execution.foreground.wall_time_ms"),
        "{error:?}"
    );
    assert_eq!(handle.current().revision, accepted_revision);
    assert_eq!(
        components.script_limits.pin().unwrap().wall_time,
        std::time::Duration::from_millis(100)
    );
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[tokio::test]
async fn file_reload_of_result_bytes_caps_new_scripts_and_keeps_in_flight_ones_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "script: {result_bytes: 1024}\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    owners(&mut components);
    components.runtime.attach(handle.clone()).unwrap();
    let script = Arc::new(bruh_script::TypeScriptTool::with_managed_limits(
        components.script_limits.clone(),
    ));
    let fixture = Arc::new(ScriptFixture::default());
    let large = |fixture: Arc<ScriptFixture>| {
        let script = script.clone();
        async move {
            timeout(bruh_core::tool::Tool::coordinator(script.as_ref()).unwrap().execute(
                serde_json::json!({"source": "import { tools } from 'bruh'; await tools.echo({}); export default 'x'.repeat(4000);"}),
                fixture,
            ))
            .await
        }
    };
    // Capped at 1 KiB: still a result, cut, with the whole saved to a file.
    let capped = large(fixture.clone()).await.unwrap();
    let text = capped["text"].as_str().unwrap();
    assert!(text.len() <= 1024, "{}", text.len());
    assert!(
        text.starts_with("xxx") && text.contains("[truncated: "),
        "{text}"
    );
    let saved = text
        .split("saved to ")
        .nth(1)
        .unwrap()
        .trim_end_matches(']');
    assert_eq!(std::fs::read_to_string(saved).unwrap(), "x".repeat(4000));
    std::fs::remove_file(saved).unwrap();

    // An in-flight script keeps the cap it started with across a reload.
    fixture.block.store(true, Ordering::SeqCst);
    let work = tokio::spawn(large(fixture.clone()));
    timeout(fixture.entered.notified()).await;
    let mut updates = handle.subscribe();
    std::fs::write(&path, "script: {result_bytes: 65536}\n").unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(components.script_limits.pin().unwrap().result_bytes, 65536);
    fixture.release.notify_one();
    let pinned = timeout(work).await.unwrap().unwrap();
    let text = pinned["text"].as_str().unwrap();
    assert!(text.contains("[truncated: "));
    if let Some(saved) = text.split("saved to ").nth(1) {
        let _ = std::fs::remove_file(saved.trim_end_matches(']'));
    }
    // The next one uses the reloaded cap.
    let whole = large(fixture.clone()).await.unwrap();
    assert_eq!(whole["text"].as_str().unwrap(), "x".repeat(4000));

    let mut errors = components.runtime.diagnostics();
    std::fs::write(&path, "script: {result_bytes: 0}\n").unwrap();
    let error = timeout(errors.recv()).await.unwrap();
    assert!(error.message.contains("script.result_bytes"), "{error:?}");
    assert_eq!(components.script_limits.pin().unwrap().result_bytes, 65536);
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

#[tokio::test]
async fn a_running_multirequest_compaction_pins_its_engine_until_the_next_operation() {
    let mut config = Config::default();
    config.compaction.strategy = compaction::StrategyName::Chunked;
    let loader = MemoryLoader::new(config.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut components = Components::new(config).await.unwrap();
    owners(&mut components);
    components.runtime.attach(hub.handle()).unwrap();
    let fixture = Arc::new(Fixture::default());
    fixture.block.store(true, Ordering::SeqCst);
    let mut agent = agent(&components, fixture.clone());
    agent.resume(history()).unwrap();
    let work = tokio::spawn(async move {
        agent.compact(&bruh_core::event::channel().0).await.unwrap();
        agent
    });
    timeout(fixture.entered.notified()).await;
    let mut next = Config::default();
    next.compaction.strategies.summary = Some(compaction::SummarySettings {
        structured_output: true,
        ..Default::default()
    });
    loader.publish(next);
    hub.handle().settle().await.unwrap();
    timeout(components.runtime.settle(&hub.handle()))
        .await
        .unwrap();
    fixture.release.notify_one();
    let mut agent = timeout(work).await.unwrap();
    assert!(fixture.seen.lock().unwrap().len() > 1);
    assert!(
        fixture
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|(_, output)| output.json_schema.is_none())
    );
    fixture.seen.lock().unwrap().clear();
    agent.resume(history()).unwrap();
    agent.compact(&bruh_core::event::channel().0).await.unwrap();
    assert_eq!(fixture.seen.lock().unwrap().len(), 1);
    assert!(fixture.seen.lock().unwrap()[0].1.json_schema.is_some());
    components.runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn palette_edits_keep_the_existing_compactor_instance() {
    // The palette is the terminal's, read when it starts; an edit must not
    // rebuild what the conversation runs on.
    let config = Config::default();
    let loader = MemoryLoader::new(config.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut components = Components::new(config.clone()).await.unwrap();
    owners(&mut components);
    components.runtime.attach(hub.handle()).unwrap();
    let old = components.compactor.pin().unwrap();
    let mut next = config;
    next.palette.status.background = Some(bruh_config::Rgb::new(1, 2, 3));
    loader.publish(next);
    hub.handle().settle().await.unwrap();
    components.runtime.settle(&hub.handle()).await.unwrap();
    assert!(std::ptr::eq(&*old, &*components.compactor.pin().unwrap()));
    drop(old);
    components.runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn application_registration_cannot_leave_any_schema_section_unowned() {
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let mut components = Components::new(Config::default()).await.unwrap();
    let error = components
        .runtime
        .attach(hub.handle())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("mcp") && !error.contains("computer"),
        "{error}"
    );
    owners(&mut components);
    components.runtime.attach(hub.handle()).unwrap();
    components.runtime.settle(&hub.handle()).await.unwrap();
    components.runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn retry_reload_preserves_in_flight_backoff_for_main_and_auxiliary_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        "retry: {max_retries: 1, backoff: {initial_ms: 250, max_ms: 500}}\n",
    )
    .unwrap();
    for auxiliary in [false, true] {
        let mut config = bruh_config::load(&path).unwrap();
        let loader = MemoryLoader::new(config.clone());
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let mut components = Components::new(config.clone()).await.unwrap();
        owners(&mut components);
        components.runtime.attach(hub.handle()).unwrap();
        let policy = components.retry.pin().unwrap();
        assert_eq!(
            (policy.initial_backoff_ms, policy.max_backoff_ms),
            (250, 500)
        );
        drop(policy);
        let fixture = Arc::new(Fixture::default());
        fixture.fail.store(true, Ordering::SeqCst);
        let mut agent = agent(&components, fixture.clone());
        agent.resume(history()).unwrap();
        let (tx, mut events) = bruh_core::event::channel();
        let work = tokio::spawn(async move {
            if auxiliary {
                agent.compact(&tx).await.unwrap();
            } else {
                agent.run("first request", &tx).await.unwrap();
            }
            agent
        });
        timeout(async {
            loop {
                if let bruh_core::Event::Retry { max_retries, .. } = events.recv().await.unwrap() {
                    assert_eq!(max_retries, 1);
                    break;
                }
            }
        })
        .await;
        config.retry.max_retries = 0;
        config.retry.backoff = bruh_config::RetryBackoffSettings {
            initial_ms: 25,
            max_ms: 75,
        };
        loader.publish(config);
        hub.handle().settle().await.unwrap();
        components.runtime.settle(&hub.handle()).await.unwrap();
        let policy = components.retry.pin().unwrap();
        assert_eq!((policy.initial_backoff_ms, policy.max_backoff_ms), (25, 75));
        drop(policy);
        let mut agent = timeout(work).await.unwrap();
        assert_eq!(fixture.seen.lock().unwrap().len(), 2);
        fixture.fail.store(true, Ordering::SeqCst);
        let tx = bruh_core::event::channel().0;
        if auxiliary {
            agent.resume(history()).unwrap();
            assert!(agent.compact(&tx).await.is_err());
        } else {
            assert!(agent.run("next request", &tx).await.is_err());
        }
        assert_eq!(fixture.seen.lock().unwrap().len(), 3);
        components.runtime.close().await;
        hub.close().await;
    }
}

#[tokio::test]
async fn secrets_section_reload_updates_vault_hub_revokes_leases_and_ignores_unrelated_edits() {
    use bruh_config::{BitwardenVaultSettings, ExposeUsernamesMode, VaultSettings};
    use bruh_secrets::{ApprovalDecision, ListFilter, MemoryVault, SecretBroker, SecretTarget};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        "secrets:\n  vaults:\n    bw:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n",
    )
    .unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let initial_cfg = (*handle.current().value).clone();
    let mut components = Components::new(initial_cfg.clone()).await.unwrap();
    owners(&mut components);

    let vault_hub = crate::secrets::build_vault_hub(&initial_cfg.secrets, false);
    let mem = Arc::new(MemoryVault::new("mem"));
    mem.insert_login(
        "gh",
        "GitHub",
        ["https://github.com"],
        "alice@example.com",
        "pw-secret",
        None,
    );
    vault_hub.register(mem);
    let broker = Arc::new(SecretBroker::new(vault_hub.clone()));
    let listed = broker
        .list(Some("mem"), &ListFilter::default())
        .await
        .unwrap();
    let pw = listed.items[0].fields["password"].clone();
    let mut rx = broker.subscribe();
    let b2 = broker.clone();
    let lease_task = tokio::spawn(async move {
        b2.authorize_and_resolve(
            "root",
            SecretTarget::Tool {
                name: "bash".into(),
                summary: "curl".into(),
            },
            &[pw],
        )
        .await
    });
    let req_id = timeout(async {
        loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        }
    })
    .await;
    broker
        .resolve_request(&req_id, ApprovalDecision::ApproveLease { ttl_secs: None })
        .unwrap();
    let _ = timeout(lease_task).await.unwrap().unwrap();
    assert_eq!(broker.state().await.active_leases.len(), 1);

    let vault_settings = Arc::new(Mutex::new(initial_cfg.secrets.clone()));
    let mut secrets_sub = components.secrets.subscribe();
    let reconciler = crate::secrets::spawn_config_reconciler(
        vault_hub.clone(),
        vault_settings,
        Some(broker.clone()),
        components.secrets.clone(),
        false,
    );
    components.runtime.attach(handle.clone()).unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    let bw_before = vault_hub.get("bw").unwrap();
    secrets_sub.borrow_and_update();

    // Unrelated config edit (palette) must NOT fire secrets section or revoke leases!
    let mut updates = handle.subscribe();
    std::fs::write(
        &path,
        "palette:\n  status:\n    background: '#112233'\nsecrets:\n  vaults:\n    bw:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n",
    )
    .unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert!(!secrets_sub.has_changed().unwrap());
    assert_eq!(broker.state().await.active_leases.len(), 1);
    assert!(Arc::ptr_eq(&bw_before, &vault_hub.get("bw").unwrap()));

    // Invalid secrets edit emits diagnostic and preserves accepted settings.
    let mut errors = components.runtime.diagnostics();
    std::fs::write(&path, "secrets:\n  default_ttl_secs: 0\n").unwrap();
    let error = timeout(errors.recv()).await.unwrap();
    assert_eq!(error.section, "source");
    assert!(error.message.contains("default_ttl_secs"), "{error:?}");
    assert_eq!(broker.state().await.active_leases.len(), 1);

    // Valid secrets edit reconciles VaultHub (preserving unchanged `bw`, adding `work`) and revokes active leases!
    updates.borrow_and_update();
    std::fs::write(
        &path,
        "secrets:\n  default_ttl_secs: 120\n  vaults:\n    bw:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n    work:\n      type: bitwarden\n      server: https://bitwarden.example.net\n      email: work@example.org\n      expose_usernames: masked\n",
    )
    .unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    timeout(secrets_sub.changed()).await.unwrap();
    let updated_settings = secrets_sub.borrow_and_update().value.clone();
    assert_eq!(updated_settings.default_ttl_secs, 120);
    assert_eq!(
        updated_settings.vaults["work"],
        VaultSettings::Bitwarden(BitwardenVaultSettings {
            server: "https://bitwarden.example.net".into(),
            email: "work@example.org".into(),
            expose_usernames: ExposeUsernamesMode::Masked,
            enabled: true,
        })
    );
    timeout(async {
        loop {
            if vault_hub.get("work").is_some() && broker.state().await.active_leases.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(Arc::ptr_eq(&bw_before, &vault_hub.get("bw").unwrap()));

    reconciler.abort();
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}
