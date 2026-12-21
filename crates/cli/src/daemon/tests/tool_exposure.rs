use super::*;
use bruh_config::ToolMode;
use bruh_core::tool::Exposure;
use std::time::Duration;

const MINIMAL: [&str; 6] = ["bash", "edit", "read", "script", "tasks", "write"];

fn names(specs: &[bruh_core::provider::ToolSpec]) -> Vec<&str> {
    specs.iter().map(|spec| spec.name.as_str()).collect()
}

#[tokio::test]
async fn all_frontend_builds_apply_minimal_mode_and_existing_children_follow_reload() {
    for interface in ["terminal", "web"] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.tools.mode = ToolMode::Minimal;
        let loader = MemoryLoader::new(config);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let provider = Arc::new(BrowserCatalogProvider::default());
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(provider.clone());
        let mut opts = web_browser_opts(crate::Command::Web);
        opts.no_desktop = true;
        let factory = CliFactory {
            provider: provider.clone(),
            providers,
            provider_config: hub.handle().current().value.clone(),
            session_plugins: Default::default(),
            provider_login: None,
            config: hub.handle(),
            vault_hub: Arc::new(bruh_secrets::VaultHub::new()),
            vault_settings: Arc::new(std::sync::Mutex::new(
                bruh_config::SecretsSettings::default(),
            )),
            opts,
            host_mcp: None,
            desktop: Arc::default(),
        };
        let mut built = factory
            .build_scoped(
                directory.path().into(),
                (interface == "terminal").then(|| Arc::new(|_: String| {}) as Notice),
                false,
            )
            .await
            .unwrap();
        assert_eq!(names(&built.tools.specs()), MINIMAL, "{interface}");
        assert_eq!(
            built.tools.snapshot().source_exposure("compute.list"),
            Some(Exposure::Nested),
            "{interface}"
        );
        // Even a tool published after construction is script-only, not removed.
        let late = Arc::new(bruh_core::mock::Sleep);
        built
            .tools
            .register(late.clone(), late.definition())
            .unwrap();
        assert_eq!(
            built.tools.snapshot().exposure("sleep"),
            Some(Exposure::Nested)
        );
        assert!(built.tools.get("agents.create").is_none(), "{interface}");
        assert!(built.tools.get("browser").is_some());
        assert!(built.tools.get("agents.spawn").is_some());
        let (tx, _rx) = bruh_core::event::channel();
        built
            .session
            .agent
            .run("Inspect minimal tools.", &tx)
            .await
            .unwrap();
        if let Some(agents) = &built.agents {
            agents.attach_root(built.session.agent.inbox(), None);
            agents
                .create(
                    bruh_agents::ROOT,
                    bruh_agents::Create {
                        name: "helper".into(),
                        provider: None,
                        model: None,
                        effort: None,
                        cwd: directory.path().into(),
                        computer: None,
                        tools: None,
                    },
                )
                .await
                .unwrap();
            agents
                .ask(
                    bruh_agents::ROOT,
                    "helper",
                    "Inspect minimal inherited tools.",
                )
                .unwrap()
                .await
                .unwrap();
        }
        {
            let requests = provider.requests.lock().unwrap();
            assert!(!requests.is_empty(), "{interface}: no provider requests");
            for tools in requests.iter() {
                assert_eq!(names(tools), MINIMAL, "{interface}");
                if cfg!(unix) {
                    let bash = tools.iter().find(|spec| spec.name == "bash").unwrap();
                    let description = bash.parameters["properties"]["background"]["description"]
                        .as_str()
                        .unwrap();
                    assert_eq!(
                        description
                            .matches(
                                "Stops at one-shot exit; use detach: true on local Unix only if \
                                 the service must outlive the session."
                            )
                            .count(),
                        1,
                        "{interface}: {description}"
                    );
                }
                let script = tools.iter().find(|spec| spec.name == "script").unwrap();
                for instruction in ["tools.search", "tools.describe", "describe(", "search("] {
                    assert!(script.description.contains(instruction), "{instruction}");
                }
            }
        }
        provider.requests.lock().unwrap().clear();
        let mut standard = Config::default();
        standard.tools.mode = ToolMode::Standard;
        loader.publish(standard);
        hub.handle().settle().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while built.tools.snapshot().exposure("sleep") != Some(Exposure::Direct) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("standard mode did not reach the existing session");
        // Resume does not lose the shared exposure policy or the underlying tools.
        let records = built.session.agent.records().to_vec();
        built.session.agent.resume(records).unwrap();
        built
            .session
            .agent
            .run("Inspect standard tools after resume.", &tx)
            .await
            .unwrap();
        if let Some(agents) = &built.agents {
            agents
                .ask(
                    bruh_agents::ROOT,
                    "helper",
                    "Inspect restored source exposure.",
                )
                .unwrap()
                .await
                .unwrap();
        }
        {
            let requests = provider.requests.lock().unwrap();
            for tools in requests.iter() {
                assert!(tools.iter().any(|spec| spec.name == "sleep"), "{interface}");
                assert!(
                    !tools
                        .iter()
                        .any(|spec| spec.name == "compute" || spec.name.starts_with("compute.")),
                    "{interface}: computer management stays script-only after reload/resume, including children"
                );
                assert!(
                    tools.iter().any(|spec| spec.name == "browser"),
                    "{interface}: browser"
                );
                assert!(
                    !tools.iter().any(|spec| spec.name == "agents"),
                    "{interface}: agents tool should be replaced by agents.* in script"
                );
            }
        }
        built
            .session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        if let Some(agents) = built.agents.take() {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        built.session.resources.take().unwrap().close().await;
        hub.close().await;
    }
}

#[tokio::test]
async fn all_frontend_builds_apply_script_mode_exposing_only_script() {
    for interface in ["terminal", "web"] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.tools.mode = ToolMode::Script;
        let loader = MemoryLoader::new(config.clone());
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let provider = Arc::new(BrowserCatalogProvider::default());
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(provider.clone());
        let mut opts = web_browser_opts(crate::Command::Web);
        opts.no_desktop = true;
        let factory = CliFactory {
            provider: provider.clone(),
            providers,
            provider_config: hub.handle().current().value.clone(),
            session_plugins: Default::default(),
            provider_login: None,
            config: hub.handle(),
            vault_hub: Arc::new(bruh_secrets::VaultHub::new()),
            vault_settings: Arc::new(std::sync::Mutex::new(
                bruh_config::SecretsSettings::default(),
            )),
            opts,
            host_mcp: None,
            desktop: Arc::default(),
        };
        let mut built = factory
            .build_scoped(
                directory.path().into(),
                (interface == "terminal").then(|| Arc::new(|_: String| {}) as Notice),
                false,
            )
            .await
            .unwrap();
        assert_eq!(names(&built.tools.specs()), ["script"], "{interface}");
        let (tx, _rx) = bruh_core::event::channel();
        built
            .session
            .agent
            .run("Inspect script-only mode.", &tx)
            .await
            .unwrap();
        if let Some(agents) = &built.agents {
            agents.attach_root(built.session.agent.inbox(), None);
            agents
                .create(
                    bruh_agents::ROOT,
                    bruh_agents::Create {
                        name: "worker".into(),
                        provider: None,
                        model: None,
                        effort: None,
                        cwd: directory.path().into(),
                        computer: None,
                        tools: None,
                    },
                )
                .await
                .unwrap();
            agents
                .ask(
                    bruh_agents::ROOT,
                    "worker",
                    "Inspect inherited script-only mode.",
                )
                .unwrap()
                .await
                .unwrap();
        }
        {
            let requests = provider.requests.lock().unwrap();
            assert!(!requests.is_empty(), "{interface}: no provider requests");
            for tools in requests.iter() {
                assert_eq!(names(tools), ["script"], "{interface}");
                let script = &tools[0];
                assert!(
                    script.description.contains("Script-only mode"),
                    "{}",
                    script.description
                );
                // The default pins, declared with their documentation between
                // the runtime rules and the pointer to the rest.
                let description = &script.description;
                let at = |needle: &str| {
                    description
                        .find(needle)
                        .unwrap_or_else(|| panic!("{needle} in {description}"))
                };
                assert!(at("Discovery: ") < at("Pinned SDK functions"));
                assert!(at("Pinned SDK functions") < at("Script-only mode"));
                assert!(at("declare function read(") < at("declare function write("));
                // Positional, as the bindings declare them, even through the
                // computer routing that re-registers every tool.
                for positional in [
                    "declare function read(path: string",
                    "declare function write(path: string, content: string)",
                    "declare function edit(path: string, oldText: string, newText: string",
                    "declare function bash(command: string",
                ] {
                    assert!(
                        description.contains(positional),
                        "{positional} in {description}"
                    );
                }
                assert!(!description.contains("(a: {"), "{description}");
                assert!(at("declare function write(") < at("declare function edit("));
                assert!(at("declare function edit(") < at("declare function bash("));
                assert!(
                    description.contains("stops at one-shot exit"),
                    "{description}"
                );
                assert!(!description.contains("declare namespace tasks {"));
            }
        }
        // Pins are taken up by the next model step of the running session.
        provider.requests.lock().unwrap().clear();
        config.tools.pin = vec!["tasks".into()];
        loader.publish(config);
        hub.handle().settle().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while built.tools.snapshot().pins() != ["tasks"] {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the new pins did not reach the session");
        built
            .session
            .agent
            .run("Inspect the new pins.", &tx)
            .await
            .unwrap();
        {
            let requests = provider.requests.lock().unwrap();
            let script = &requests.last().expect("a request after reload")[0];
            assert!(
                script.description.contains("declare namespace tasks {"),
                "{interface}: {}",
                script.description
            );
            assert!(!script.description.contains("declare function edit("));
        }
        built
            .session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        if let Some(agents) = built.agents.take() {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        built.session.resources.take().unwrap().close().await;
        hub.close().await;
    }
}
