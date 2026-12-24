use super::*;
use bruh_core::provider::{EffortOptions, Instance, ProviderId, Request, Response, ToolSpec};
use bruh_web::{Factory as _, proto::bruh::web::v1 as pb};
use std::sync::Mutex;

struct ObservedRequest {
    model: String,
    effort: Option<String>,
    system: String,
    tools: Vec<ToolSpec>,
}

struct NativeProvider {
    model: &'static str,
    requests: Mutex<Vec<ObservedRequest>>,
}

#[async_trait]
impl Provider for NativeProvider {
    fn name(&self) -> &str {
        "native-construction-test"
    }

    fn default_model(&self) -> &str {
        self.model
    }

    async fn effort_options(&self, _model: &str) -> EffortOptions {
        EffortOptions {
            levels: vec!["low".into(), "high".into()],
            default: Some("low".into()),
        }
    }

    async fn stream(
        &self,
        request: Request<'_>,
        _tx: &bruh_core::event::EventTx,
    ) -> Result<Response> {
        self.requests.lock().unwrap().push(ObservedRequest {
            model: request.model.into(),
            effort: request.effort.map(String::from),
            system: request.system.into(),
            tools: request.tools.to_vec(),
        });
        Ok(Response {
            items: vec![bruh_core::Item::assistant("offline native response")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

fn named_id(name: &str) -> ProviderId {
    ProviderId::new("native-construction-test", name)
}

fn factory(
    hub: &ConfigHub<Config>,
    mut opts: Opts,
) -> (CliFactory, Arc<NativeProvider>, Arc<NativeProvider>) {
    let daemon = Arc::new(NativeProvider {
        model: "daemon-default",
        requests: Mutex::default(),
    });
    let named = Arc::new(NativeProvider {
        model: "named-default",
        requests: Mutex::default(),
    });
    let daemon_instance = Arc::new(Instance::new("daemon".into(), daemon.clone()));
    let named_instance = Arc::new(Instance::new("terminal".into(), named.clone()));
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(daemon_instance.clone());
    providers.register(named_instance);
    opts.provider = daemon_instance.id();
    (
        CliFactory {
            provider: daemon_instance,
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
            embedded: None,
        },
        daemon,
        named,
    )
}

fn options(profile: pb::ConversationProfile) -> pb::ConversationOptions {
    pb::ConversationOptions {
        profile: profile.into(),
        no_context_files: true,
        no_skills: true,
        no_browser: true,
        no_desktop: true,
        ..Default::default()
    }
}

async fn run(session: &mut bruh_web::SessionAgent) {
    let (tx, _rx) = bruh_core::event::channel();
    session
        .agent
        .run("Inspect the native session.", &tx)
        .await
        .unwrap();
}

async fn close(mut session: bruh_web::SessionAgent) {
    session
        .agent
        .tasks()
        .shutdown(bruh_core::process::GRACE)
        .await;
    if let Some(agents) = session.agents.take() {
        agents.shutdown(bruh_core::process::GRACE).await;
    }
    if let Some(resources) = session.resources.take() {
        resources.close().await;
    }
}

#[tokio::test]
async fn native_options_reach_real_factory_selection_and_construction_flags() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let mut startup = web_browser_opts(crate::Command::Daemon);
    startup.model = Some("daemon-selected-model".into());
    startup.effort = Some("low".into());
    startup.no_context_files = false;
    startup.no_skills = false;
    startup.browser_profile = Some(directory.path().join("daemon-profile"));
    let (factory, daemon, named) = factory(&hub, startup);
    let profile = directory.path().join("terminal-profile");
    let mut requested = options(pb::ConversationProfile::Terminal);
    requested.provider = Some(pb::ProviderIdentity::from(&named_id("terminal"))).into();
    requested.model = "terminal-selected-model".into();
    requested.effort = "high".into();
    requested.project_skills = true;
    requested.browser_profile = profile.display().to_string();

    let configured = factory.for_native(&requested).unwrap();
    assert_eq!(configured.provider.id(), named_id("terminal"));
    assert_eq!(configured.opts.provider, named_id("terminal"));
    assert!(configured.opts.provider_explicit);
    assert_eq!(
        configured.opts.model.as_deref(),
        Some("terminal-selected-model")
    );
    assert!(configured.opts.model_explicit);
    assert_eq!(configured.opts.effort.as_deref(), Some("high"));
    assert!(configured.opts.effort_explicit);
    assert!(configured.opts.no_context_files);
    assert!(configured.opts.no_skills);
    assert!(configured.opts.project_skills);
    assert!(configured.opts.no_browser);
    assert!(configured.opts.no_desktop);
    assert_eq!(configured.opts.browser_profile.as_ref(), Some(&profile));
    // False flags also override a daemon whose defaults disabled those features.
    let enabled = configured
        .for_native(&pb::ConversationOptions::default())
        .unwrap();
    assert!(!enabled.opts.no_context_files);
    assert!(!enabled.opts.no_skills);
    assert!(!enabled.opts.project_skills);
    assert!(!enabled.opts.no_browser);
    assert!(!enabled.opts.no_desktop);

    let mut session = factory
        .create_native(directory.path().into(), &requested)
        .await
        .unwrap();
    assert_eq!(session.agent.provider_id(), named_id("terminal"));
    assert_eq!(session.agent.model(), "terminal-selected-model");
    assert_eq!(session.agent.effort(), Some("high"));
    assert!(session.agent.context_files().is_empty());
    assert!(
        !session
            .agent
            .commands()
            .names()
            .any(|name| name == "skills")
    );
    run(&mut session).await;
    {
        let requests = named.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "terminal-selected-model");
        assert_eq!(requests[0].effort.as_deref(), Some("high"));
        assert!(
            !requests[0]
                .tools
                .iter()
                .any(|tool| tool.name == "browser" || tool.name == "desktop")
        );
    }
    assert!(daemon.requests.lock().unwrap().is_empty());
    close(session).await;

    // Selecting just an account must not inherit the daemon account's model/effort.
    let mut provider_only = options(pb::ConversationProfile::Terminal);
    provider_only.provider = requested.provider.clone();
    let session = factory
        .create_native(directory.path().into(), &provider_only)
        .await
        .unwrap();
    assert_eq!(session.agent.provider_id(), named_id("terminal"));
    assert_eq!(session.agent.model(), "named-default");
    assert_eq!(session.agent.effort(), None);
    close(session).await;
    hub.close().await;
}

#[tokio::test]
async fn native_profiles_preserve_real_browser_and_terminal_prompts_and_registration() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new({
        // These checks are about tools offered directly; script mode is the default.
        let mut config = Config::default();
        config.tools.mode = bruh_config::ToolMode::Standard;
        config
    }))
        .await
        .unwrap();
    let (factory, provider, _named) = factory(&hub, web_browser_opts(crate::Command::Daemon));
    for profile in [
        pb::ConversationProfile::Terminal,
        pb::ConversationProfile::Browser,
    ] {
        for disabled in [false, true] {
            let mut requested = options(profile);
            requested.no_browser = disabled;
            // A nonexistent profile is fine: constructing the real factory must
            // register lazily, without launching any browser or accessing it.
            requested.browser_profile = directory
                .path()
                .join("never-launched-profile")
                .display()
                .to_string();
            let mut session = factory
                .create_native(directory.path().into(), &requested)
                .await
                .unwrap();
            let browser_profile = profile == pb::ConversationProfile::Browser;
            // Any daemon conversation can be watched from the web UI, so its
            // browser is in the live pane's catalog whichever profile built
            // it; a terminal's would otherwise never be listed there.
            assert_eq!(session.browsers.is_some(), !disabled);
            if let Some(catalog) = &session.browsers {
                assert!(catalog.get(bruh_agents::ROOT).is_some());
            }
            run(&mut session).await;
            {
                let mut requests = provider.requests.lock().unwrap();
                let request = requests.pop().unwrap();
                assert!(requests.is_empty());
                assert!(request.system.starts_with(SYSTEM_PROMPT));
                assert_eq!(
                    request.system.contains(bruh_web::CHART_INSTRUCTIONS),
                    browser_profile
                );
                assert!(
                    request
                        .system
                        .contains("Machine tools run on this agent's attached computer")
                );
                assert_eq!(
                    request.tools.iter().any(|tool| tool.name == "browser"),
                    !disabled
                );
                assert!(!request.tools.iter().any(|tool| tool.name == "desktop"));
            }
            close(session).await;
        }
    }
    // An in-process terminal's browser is nobody else's to watch: without a
    // terminal UI it has a browser tool and no catalog; with one, its own
    // view's frames-only catalog lists it, still unlaunched.
    for browsers in [None, Some(bruh_browser::BrowserCatalog::frames_only())] {
        let watched = browsers.is_some();
        let mut built = factory
            .terminal_fork(directory.path().into(), Arc::new(|_| {}), browsers)
            .await
            .unwrap();
        assert_eq!(built.browsers.is_some(), watched);
        if let Some(catalog) = &built.browsers {
            assert!(catalog.get(bruh_agents::ROOT).is_some());
        }
        assert!(built.tools.get("browser").is_some());
        built
            .session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        if let Some(agents) = built.agents.take() {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        if let Some(resources) = built.session.resources.take() {
            resources.close().await;
        }
    }
    assert!(!directory.path().join("never-launched-profile").exists());
    hub.close().await;
}

#[tokio::test]
async fn native_flags_control_real_project_context_and_skills_registration() {
    let directory = tempfile::tempdir().unwrap();
    let instructions = directory.path().join("AGENTS.md");
    std::fs::write(&instructions, "NATIVE_FACTORY_CONTEXT_SENTINEL").unwrap();
    let skill = directory
        .path()
        .join(".bruh/skills/native-construction-fixture/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(&skill, "---\nname: native-construction-fixture\ndescription: Native factory project discovery fixture\n---\nFixture instructions.\n").unwrap();
    let hub = ConfigHub::start(MemoryLoader::new({
        // These checks are about tools offered directly; script mode is the default.
        let mut config = Config::default();
        config.tools.mode = bruh_config::ToolMode::Standard;
        config
    }))
        .await
        .unwrap();
    let (factory, provider, _named) = factory(&hub, web_browser_opts(crate::Command::Daemon));
    for profile in [
        pb::ConversationProfile::Terminal,
        pb::ConversationProfile::Browser,
    ] {
        for (no_context, no_skills, project) in [
            (false, false, false),
            (false, false, true),
            (true, true, true),
        ] {
            let mut requested = options(profile);
            requested.no_context_files = no_context;
            requested.no_skills = no_skills;
            requested.project_skills = project;
            let mut session = factory
                .create_native(directory.path().into(), &requested)
                .await
                .unwrap();
            let commands = session.agent.commands();
            assert_eq!(commands.names().any(|name| name == "skills"), !no_skills);
            if !no_skills {
                let listed = commands
                    .prepare(":skills all")
                    .unwrap()
                    .unwrap()
                    .table
                    .unwrap();
                assert_eq!(
                    listed
                        .rows
                        .iter()
                        .any(|row| row.cells[0] == "native-construction-fixture"),
                    project
                );
            }
            run(&mut session).await;
            {
                let mut requests = provider.requests.lock().unwrap();
                let request = requests.pop().unwrap();
                assert!(requests.is_empty());
                let project_context = !no_context;
                assert_eq!(
                    request.system.contains("NATIVE_FACTORY_CONTEXT_SENTINEL"),
                    project_context
                );
                assert_eq!(
                    session.agent.context_files().contains(&instructions),
                    project_context
                );
                assert_eq!(
                    request.tools.iter().any(|tool| tool.name == "skills"),
                    !no_skills
                );
            }
            close(session).await;
        }
    }
    hub.close().await;
}

#[tokio::test]
async fn daemon_conversations_share_its_mcp_servers_and_never_wait_for_them() {
    let directory = tempfile::tempdir().unwrap();
    let starts = directory.path().join("starts");
    let mut config = Config::default();
    // Records each start, then never answers `initialize`.
    config.mcp.servers.insert(
        "silent".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            stdio: Some(bruh_config::StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "echo started >> \"$STARTS\"; exec sleep 60".into(),
                ],
                cwd: None,
                env: BTreeMap::from([("STARTS".into(), starts.display().to_string())]),
            }),
            http: None,
        },
    );
    let hub = ConfigHub::start(MemoryLoader::new(config)).await.unwrap();
    let (mut factory, _daemon, _named) = factory(&hub, web_browser_opts(crate::Command::Daemon));
    let host = Arc::new(
        host_mcp::HostMcp::start(&hub.handle(), directory.path().into(), Arc::new(|_| {}))
            .await
            .unwrap(),
    );
    factory.host_mcp = Some(host.clone());
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            factory.create(directory.path().into()),
        )
        .await
        .expect("a browser conversation waited for MCP setup")
        .unwrap();
        let servers = session.mcp.as_ref().unwrap().subscribe().borrow().clone();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].id, "silent");
        sessions.push(session);
    }
    let started = || {
        std::fs::read_to_string(&starts)
            .unwrap_or_default()
            .lines()
            .count()
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while started() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the daemon never started its MCP server");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(started(), 1, "a conversation started its own MCP server");
    assert_eq!(host.runtime().current().servers[0].generation, 1);
    for session in sessions {
        close(session).await;
    }
    host.close().await;
    hub.close().await;
}

#[tokio::test]
async fn a_terminal_conversation_does_not_wait_for_mcp_setup() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    // Never answers `initialize`, whose own bound is twenty seconds.
    config.mcp.servers.insert(
        "silent".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            stdio: Some(bruh_config::StdioMcpServer {
                command: "sleep".into(),
                args: vec!["60".into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
            http: None,
        },
    );
    let hub = ConfigHub::start(MemoryLoader::new(config)).await.unwrap();
    let (factory, _daemon, _named) = factory(&hub, web_browser_opts(crate::Command::Daemon));
    let session = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        factory.create_native(
            directory.path().into(),
            &options(pb::ConversationProfile::Terminal),
        ),
    )
    .await
    .expect("an attached terminal's conversation waited for MCP setup")
    .unwrap();
    close(session).await;
    hub.close().await;
}

#[tokio::test]
async fn daemon_conversation_creation_defers_effort_validation_without_waiting_on_catalog() {
    struct HangingCatalogProvider;

    #[async_trait]
    impl Provider for HangingCatalogProvider {
        fn name(&self) -> &str {
            "hanging-catalog"
        }

        fn default_model(&self) -> &str {
            "hanging-model"
        }

        async fn effort_options(&self, _model: &str) -> EffortOptions {
            std::future::pending().await
        }

        async fn stream(
            &self,
            _request: Request<'_>,
            _tx: &bruh_core::event::EventTx,
        ) -> Result<Response> {
            unreachable!("not used")
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let provider: Arc<dyn Provider> = Arc::new(Instance::new(
        "default".into(),
        Arc::new(HangingCatalogProvider),
    ));
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(provider.clone());
    let mut startup = web_browser_opts(crate::Command::Daemon);
    startup.provider = provider.id();
    startup.effort = Some("high".into());
    startup.effort_explicit = false;
    startup.no_context_files = true;
    startup.no_skills = true;
    startup.no_browser = true;
    startup.no_desktop = true;
    let factory = CliFactory {
        provider,
        providers,
        provider_config: hub.handle().current().value.clone(),
        session_plugins: Default::default(),
        provider_login: None,
        config: hub.handle(),
        vault_hub: Arc::new(bruh_secrets::VaultHub::new()),
        vault_settings: Arc::new(std::sync::Mutex::new(
            bruh_config::SecretsSettings::default(),
        )),
        opts: startup,
        host_mcp: None,
        desktop: Arc::default(),
        embedded: None,
    };

    let web = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        factory.create(directory.path().into()),
    )
    .await
    .expect("browser conversation creation waited on effort_options")
    .unwrap();
    assert_eq!(web.agent.effort(), Some("high"));
    close(web).await;

    let native = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        factory.create_native(
            directory.path().into(),
            &options(pb::ConversationProfile::Terminal),
        ),
    )
    .await
    .expect("attached conversation creation waited on effort_options")
    .unwrap();
    assert_eq!(native.agent.effort(), Some("high"));
    close(native).await;

    hub.close().await;
}
