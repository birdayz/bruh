use super::*;
use bruh_config::{ConfigHub, FileLoader, runtime::Retirement};
use bruh_core::{Registry, tool::Exposure};
use std::{sync::Arc, time::Duration};

async fn timeout<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("configuration publication timed out")
}

#[tokio::test]
async fn file_reload_changes_tool_exposure_without_removing_executors_or_retargeting_snapshots() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    std::fs::write(&path, "version: 1\ntools: {mode: standard}\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    components
        .runtime
        .reconciled("mcp", |c| c.mcp.clone(), Retirement::Revoke)
        .unwrap();
    components.runtime.attach(handle.clone()).unwrap();
    let tools = bruh_core::tools::builtin();
    tools.set_exposure_policy(components.tool_exposure.clone());
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    tools.register(script.clone(), script.definition()).unwrap();
    let extra = Arc::new(bruh_core::mock::Sleep);
    tools.register(extra.clone(), extra.definition()).unwrap();
    let original = tools.snapshot();
    let executor = tools.get("sleep").unwrap();
    let advertised =
        |tools: &Registry, name: &str| tools.specs().iter().any(|spec| spec.name == name);
    assert!(advertised(&tools, "sleep"));

    let mut updates = handle.subscribe();
    std::fs::write(&path, "tools: {mode: minimal}\n").unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert!(!advertised(&tools, "sleep"));
    assert_eq!(tools.snapshot().exposure("sleep"), Some(Exposure::Nested));
    assert!(Arc::ptr_eq(&executor, &tools.get("sleep").unwrap()));
    assert!(original.specs().iter().any(|spec| spec.name == "sleep"));
    for name in ["bash", "write", "read", "edit", "script"] {
        assert!(advertised(&tools, name), "{name}");
    }
    // Publication after a mode change obeys the registry policy too.
    let mut definition = extra.definition();
    definition.name = "late".into();
    tools.register(extra.clone(), definition).unwrap();
    assert!(!advertised(&tools, "late"));
    assert!(tools.get("late").is_some());

    let accepted = handle.current().revision;
    let mut diagnostics = components.runtime.diagnostics();
    std::fs::write(&path, "tools: {mode: typo}\n").unwrap();
    let error = timeout(diagnostics.recv()).await.unwrap();
    assert_eq!(error.section, "source");
    assert!(error.message.contains("typo"), "{error:?}");
    assert_eq!(handle.current().revision, accepted);
    assert!(!advertised(&tools, "sleep"));

    // Without a file, the defaults: script mode, so only `script` is direct.
    std::fs::remove_file(&path).unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert!(!advertised(&tools, "sleep"));
    assert!(!advertised(&tools, "late"));
    assert!(advertised(&tools, "script"));
    assert_eq!(tools.snapshot().exposure("late"), Some(Exposure::Nested));
    assert!(Arc::ptr_eq(&executor, &tools.get("sleep").unwrap()));
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

/// `tools.edit.strategy` reloads like the rest of `tools`: the next
/// snapshot's `edit` is the other strategy, executor and description, also
/// inside `script`'s pointer to nested tools.
#[tokio::test]
async fn file_reload_switches_the_edit_strategy_at_the_next_snapshot() {
    use bruh_core::tools::EditStrategy;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    std::fs::write(&path, "version: 1\ntools: {edit: {strategy: exact}}\n").unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    components
        .runtime
        .reconciled("mcp", |c| c.mcp.clone(), Retirement::Revoke)
        .unwrap();
    components.runtime.attach(handle.clone()).unwrap();
    let tools = bruh_core::tools::builtin();
    tools.set_exposure_policy(components.tool_exposure.clone());
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    tools.register(script.clone(), script.definition()).unwrap();
    let script_description = |tools: &Registry| {
        tools
            .specs()
            .into_iter()
            .find(|spec| spec.name == "script")
            .unwrap()
            .description
    };
    let edit_description = |tools: &Registry| {
        tools
            .all_specs()
            .into_iter()
            .find(|spec| spec.name == "edit")
            .unwrap()
            .description
    };
    assert_eq!(edit_description(&tools), EditStrategy::Exact.description());
    assert!(script_description(&tools).contains("edit(): Replace exact strings in a file."));
    assert!(!script_description(&tools).contains("edit(patch)"));

    let mut updates = handle.subscribe();
    std::fs::write(&path, "tools: {edit: {strategy: exact-feedback}}\n").unwrap();
    timeout(updates.changed()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(
        edit_description(&tools),
        EditStrategy::ExactFeedback.description()
    );
    let description = script_description(&tools);
    assert!(
        description.contains("edit(): Replace exact strings in a file; the result shows"),
        "{description}"
    );
    assert!(
        description.contains("edit(path, patch) and edit(patch)"),
        "{description}"
    );

    let accepted = handle.current().revision;
    let mut diagnostics = components.runtime.diagnostics();
    std::fs::write(&path, "tools: {edit: {strategy: fuzzy}}\n").unwrap();
    let error = timeout(diagnostics.recv()).await.unwrap();
    assert!(error.message.contains("fuzzy"), "{error:?}");
    assert_eq!(handle.current().revision, accepted);
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}

/// Exercise the same cap across file reload, the daemon's routed catalog,
/// plugin ownership, and a script whose first read happens after publication.
#[tokio::test]
async fn file_reload_pins_read_caps_through_machine_routes_and_nested_calls() {
    use bruh_core::{
        Agent, Item, Tool, ToolCtx, ToolOut,
        mock::{Mock, Script},
    };
    use serde_json::json;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Gate {
        entered: Notify,
        release: Notify,
    }
    #[async_trait::async_trait]
    impl Tool for Gate {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            self.entered.notify_one();
            self.release.notified().await;
            ToolOut::ok("released")
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "tools: {read: {max_bytes: 1000}}\n").unwrap();
    std::fs::write(dir.path().join("large.txt"), "x".repeat(10_000)).unwrap();
    let loader = FileLoader::yaml(&path);
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut components = Components::new((*handle.current().value).clone())
        .await
        .unwrap();
    components
        .runtime
        .reconciled("mcp", |c| c.mcp.clone(), Retirement::Revoke)
        .unwrap();
    components.runtime.attach(handle.clone()).unwrap();

    let routed = Registry::new();
    let cwd = dir.path().to_path_buf();
    let catalog =
        bruh_computers::Catalog::new(&bruh_core::tools::builtin(), &routed, cwd.clone(), true)
            .unwrap();
    let gate = Arc::new(Gate::default());
    let read = bruh_core::tools::Read::default();
    let mut gate_def = read.definition();
    gate_def.name = "wait_fixture".into();
    gate_def.parameters = json!({"type":"object"});
    routed.register(gate.clone(), gate_def).unwrap();
    routed.set_exposure_policy(components.tool_exposure.clone());
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    routed
        .register(script.clone(), script.definition())
        .unwrap();

    let reads = r#"
        const builtIn = await tools.read({path: 'large.txt'});
        const wrapped = await tools.call('plugin_read', {path: 'large.txt'});
        const hint = await read.text('large.txt', {offset: 0}).then(
            () => 'no truncation error',
            error => error.message,
        );
        return `caps:${builtIn.text.length},${wrapped.text.length}:${hint}`;
    "#;
    let call = |id, source: String| json!({"calls": [{"id": id, "name": "script", "args": json!({"source": source}).to_string()}]});
    let spec: Script = serde_json::from_value(json!({"steps": [
        call("old", format!("await tools.call('wait_fixture', {{}});\n{reads}")),
        {"text":"done"},
        call("new", reads.into()),
        {"text":"done"}
    ]}))
    .unwrap();
    let mut agent = Agent::new(
        Arc::new(Mock::new(spec)),
        routed.clone(),
        ToolCtx { cwd: cwd.clone() },
    )
    .with_plugin_tool_routing(
        "fixture",
        Some(catalog.local_tool_router("root", None)),
        |host| {
            let mut def = read.definition();
            def.name = "plugin_read".into();
            host.machine_tool(Arc::new(read), def)
        },
    )
    .unwrap();
    let old = routed.snapshot();
    let ctx = ToolCtx { cwd };
    let read_len = async |snapshot: &bruh_core::tool::CatalogSnapshot| {
        let ToolOut::Done(done) = snapshot
            .get("read")
            .unwrap()
            .run(json!({"path":"large.txt"}), &ctx)
            .await
        else {
            panic!("read deferred");
        };
        assert!(!done.is_error, "{}", done.text);
        done.text.len()
    };
    assert_eq!(read_len(&old).await, 1_000);

    let (tx, _) = bruh_core::event::channel();
    let mut first = Box::pin(agent.run("first script", &tx));
    timeout(async {
        tokio::select! {
            _ = gate.entered.notified() => {},
            result = &mut first => panic!("script finished before reaching the gate: {result:?}"),
        }
    })
    .await;
    let replacement = dir.path().join("replacement.yaml");
    std::fs::write(&replacement, "tools: {read: {max_bytes: 2000}}\n").unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    timeout(handle.settle()).await.unwrap();
    timeout(components.runtime.settle(&handle)).await.unwrap();
    assert_eq!(read_len(&routed.snapshot()).await, 2_000);
    assert_eq!(read_len(&old).await, 1_000);
    gate.release.notify_one();
    timeout(first).await.unwrap();
    timeout(agent.run("second script", &tx)).await.unwrap();
    for (id, expected) in [("old", "caps:1000,1000:"), ("new", "caps:2000,2000:")] {
        let (output, error) = agent
            .items()
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id: actual,
                    output,
                    is_error,
                    ..
                } if actual == id => Some((output, is_error)),
                _ => None,
            })
            .expect("nested script result");
        assert!(!error, "{id}: {output}");
        assert!(output.starts_with(expected), "{id}: {output}");
        assert!(output.contains("tools.read.max_bytes"), "{id}: {output}");
    }

    let mut diagnostics = components.runtime.diagnostics();
    std::fs::write(&replacement, "tools: {read: {max_bytes: 0}}\n").unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    timeout(handle.settle()).await.unwrap();
    let error = timeout(diagnostics.recv()).await.unwrap();
    // The hub loads the revision; the managed tools section rejects it and
    // leaves its last good executor active.
    assert_eq!(error.section, "tools");
    assert!(error.message.contains("tools.read.max_bytes"), "{error:?}");
    assert!(timeout(components.runtime.settle(&handle)).await.is_err());
    assert_eq!(read_len(&routed.snapshot()).await, 2_000);

    agent.tasks().shutdown(bruh_core::process::GRACE).await;
    components.runtime.close().await;
    hub.close().await;
    loader.close().await;
}
