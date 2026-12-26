use super::*;
use bruh_core::SYSTEM_PROMPT;
use bruh_core::provider::{Request, Response};
use std::sync::Mutex;

#[derive(Default)]
struct ChartPromptProvider {
    systems: Mutex<Vec<String>>,
    widgets: Mutex<Vec<bool>>,
}

#[async_trait]
impl Provider for ChartPromptProvider {
    fn name(&self) -> &str {
        "chart-prompt-test"
    }

    fn default_model(&self) -> &str {
        "offline-model"
    }

    async fn stream(
        &self,
        request: Request<'_>,
        _tx: &bruh_core::event::EventTx,
    ) -> Result<Response> {
        self.systems.lock().unwrap().push(request.system.into());
        self.widgets
            .lock()
            .unwrap()
            .push(request.tools.iter().any(|tool| tool.name == "widgets"));
        Ok(Response {
            items: vec![bruh_core::Item::assistant("offline response")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[test]
fn chart_instructions_include_supported_types_limits_and_a_strict_json_example() {
    let prompt = bruh_web::CHART_INSTRUCTIONS;
    for required in [
        "strict JSON Chart.js configuration",
        "`line`",
        "`bar`",
        "`pie`",
        "`doughnut`",
        "`scatter`",
        "`bubble`",
        "`radar`",
        "`polarArea`",
        "local, inline data",
        "no JavaScript",
        "callbacks, custom plugins",
        "network resources",
        "256 KiB",
        "20 datasets",
        "10,000 total data",
        "20 levels of JSON nesting",
    ] {
        assert!(prompt.contains(required), "missing {required}");
    }
    let example = prompt
        .split_once("```chart\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let chart: serde_json::Value = serde_json::from_str(example).unwrap();
    assert_eq!(chart["type"], "line");
    assert_eq!(
        chart["data"]["labels"],
        serde_json::json!(["Mon", "Tue", "Wed"])
    );
    assert_eq!(
        chart["data"]["datasets"][0]["data"],
        serde_json::json!([18, 21, 19])
    );
}

// Reuse one lifecycle assertion for the web and terminal factory results.
fn headless_session(
    session: SessionAgent,
    agents: Option<bruh_agents::Agents>,
) -> bruh_web::SessionAgent {
    bruh_web::SessionAgent {
        agent: session.agent,
        resources: session
            .resources
            .map(|resources| Box::new(WebResources(resources)) as Box<dyn bruh_web::Resources>),
        agents,
        browsers: None,
        secrets: None,
        mcp: None,
        computers: None,
    }
}

async fn exercise_prompts(
    session: &mut bruh_web::SessionAgent,
    provider: &ChartPromptProvider,
    web: bool,
    interface: &str,
) {
    let (tx, _rx) = bruh_core::event::channel();
    session
        .agent
        .run("Describe the results.", &tx)
        .await
        .unwrap();
    let records = session.agent.records().to_vec();
    session.agent.resume(records).unwrap();
    session
        .agent
        .run("Continue after replay.", &tx)
        .await
        .unwrap();
    if let Some(agents) = &session.agents {
        agents.attach_root(session.agent.inbox(), None);
        agents
            .create(
                bruh_agents::ROOT,
                bruh_agents::Create {
                    name: "helper".into(),
                    provider: None,
                    model: None,
                    effort: None,
                    cwd: session.agent.cwd().into(),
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
                "Describe the results as a child.",
            )
            .unwrap()
            .await
            .unwrap();
    }
    let systems = std::mem::take(&mut *provider.systems.lock().unwrap());
    assert_eq!(
        systems.len(),
        2 + usize::from(session.agents.is_some()),
        "{interface}"
    );
    let widgets = std::mem::take(&mut *provider.widgets.lock().unwrap());
    assert_eq!(widgets, vec![web; systems.len()], "{interface}");
    for system in systems {
        assert!(system.starts_with(SYSTEM_PROMPT), "{interface}");
        assert_eq!(
            system.contains(bruh_web::CHART_INSTRUCTIONS),
            web,
            "{interface}"
        );
        assert_eq!(system.contains("```chart\n"), web, "{interface}");
        assert_eq!(system.contains("Chart.js"), web, "{interface}");
        assert_eq!(
            system.contains(bruh_web::WIDGET_INSTRUCTIONS),
            web,
            "{interface}"
        );
        assert_eq!(
            system.contains(bruh_web::PANEL_INSTRUCTIONS),
            web,
            "{interface}"
        );
    }
}

#[tokio::test]
async fn chart_prompts_are_web_only_for_roots_children_resumes_and_forks() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new({
        // These checks are about tools offered directly; script mode is the default.
        let mut config = Config::default();
        config.tools.mode = bruh_config::ToolMode::Standard;
        config
    }))
        .await
        .unwrap();
    for interface in [
        "web",
        "web-fork",
        "web-resume",
        "web-resume-fork",
        "terminal",
        "terminal-with-web-options",
    ] {
        let web = interface.starts_with("web");
        let provider = Arc::new(ChartPromptProvider::default());
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(provider.clone());
        let mut opts = web_browser_opts(crate::Command::Web);
        opts.command = match interface {
            "terminal" => None,
            _ => Some(crate::Command::Web),
        };
        opts.no_browser = true;
        opts.no_desktop = true;
        let factory = CliFactory::for_switches(provider.clone(), providers, hub.handle(), opts);
        let meta = bruh_core::session::Meta {
            provider: provider.id(),
            model: provider.default_model().into(),
            cwd: directory.path().display().to_string(),
        };
        let cwd = directory.path().to_path_buf();
        let mut session = match interface {
            "web" => bruh_web::Factory::create(&factory, cwd).await.unwrap(),
            "web-fork" => bruh_web::Factory::create_for_fork(&factory, cwd)
                .await
                .unwrap(),
            "web-resume" | "web-resume-fork" => bruh_web::Factory::create_for_resume(
                &factory,
                cwd,
                &meta,
                interface == "web-resume-fork",
            )
            .await
            .unwrap(),
            _ => {
                let built = factory
                    .switched_session(cwd, Arc::new(|_| {}))
                    .await
                    .unwrap();
                headless_session(built.session, built.agents)
            }
        };
        if interface.contains("resume") || interface == "web-fork" {
            session
                .agent
                .resume(vec![
                    bruh_core::SessionRecord::Item(bruh_core::Item::user("Saved question")),
                    bruh_core::SessionRecord::Item(bruh_core::Item::assistant("Saved answer")),
                ])
                .unwrap();
        }
        exercise_prompts(&mut session, &provider, web, interface).await;
        session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        if let Some(agents) = session.agents.take() {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        session.resources.take().unwrap().close().await;
    }
    hub.close().await;
}

#[tokio::test]
async fn the_integrity_paragraph_reaches_every_system_prompt_only_when_on() {
    for integrity in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let hub = ConfigHub::start(MemoryLoader::new({
            let mut config = Config::default();
            config.prompt.integrity = integrity;
            config
        }))
        .await
        .unwrap();
        for interface in ["web", "terminal"] {
            let provider = Arc::new(ChartPromptProvider::default());
            let mut providers = bruh_core::provider::Providers::new();
            providers.register(provider.clone());
            let mut opts = web_browser_opts(crate::Command::Web);
            opts.command = (interface == "web").then_some(crate::Command::Web);
            opts.no_browser = true;
            opts.no_desktop = true;
            let factory =
                CliFactory::for_switches(provider.clone(), providers, hub.handle(), opts);
            let cwd = directory.path().to_path_buf();
            let mut session = if interface == "web" {
                bruh_web::Factory::create(&factory, cwd).await.unwrap()
            } else {
                let built = factory
                    .switched_session(cwd, Arc::new(|_| {}))
                    .await
                    .unwrap();
                headless_session(built.session, built.agents)
            };
            let (tx, _rx) = bruh_core::event::channel();
            session.agent.run("Fix the bug.", &tx).await.unwrap();
            if let Some(agents) = &session.agents {
                agents.attach_root(session.agent.inbox(), None);
                agents
                    .create(
                        bruh_agents::ROOT,
                        bruh_agents::Create {
                            name: "helper".into(),
                            provider: None,
                            model: None,
                            effort: None,
                            cwd: session.agent.cwd().into(),
                            computer: None,
                            tools: None,
                        },
                    )
                    .await
                    .unwrap();
                agents
                    .ask(bruh_agents::ROOT, "helper", "Fix it as a child.")
                    .unwrap()
                    .await
                    .unwrap();
            }
            let systems = std::mem::take(&mut *provider.systems.lock().unwrap());
            assert_eq!(
                systems.len(),
                1 + usize::from(session.agents.is_some()),
                "{interface}"
            );
            for system in systems {
                assert!(system.starts_with(SYSTEM_PROMPT), "{interface}");
                assert_eq!(
                    system.contains(bruh_core::INTEGRITY_PROMPT),
                    integrity,
                    "{interface}, integrity {integrity}"
                );
            }
        }
    }
}
