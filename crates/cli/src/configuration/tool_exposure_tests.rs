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
    // The default pins carry edit's declaration as the strategy documents it.
    assert!(script_description(&tools).contains(" * Replace exact strings in a file.\n"));
    assert!(!script_description(&tools).contains("declare function edit(patch: string)"));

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
        description.contains(" * Replace exact strings in a file; the result shows"),
        "{description}"
    );
    assert!(
        description.contains("declare function edit(patch: string)"),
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
