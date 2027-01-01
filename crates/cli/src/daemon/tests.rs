use super::*;
use bruh_config::{
    Config, ConfigHub, McpServer, MemoryLoader,
    runtime::{Retirement, Section},
};
use std::collections::BTreeMap;

mod chart_prompt;
mod forks;
mod native;
mod providers;
mod secrets;
mod tool_exposure;
mod widgets;

fn web_browser_opts(command: crate::Command) -> Opts {
    Opts {
        attach: false,
        setup: false,
        socket: None,
        http: false,
        listen: None,
        server_cwd: None,
        allow_hosts: vec![],
        provider: bruh_core::provider::ProviderId::default_instance("openai-compat"),
        provider_explicit: false,
        model: None,
        model_explicit: false,
        effort: None,
        effort_explicit: false,
        session: None,
        resume: None,
        no_session: false,
        storage: crate::Storage::SqliteJsonl,
        scratch_dir: crate::default_scratch_dir(),
        think: false,
        plain: false,
        renderer: None,
        goal: false,
        // A known existing binary, never executed by these registration tests.
        browser: Some(std::env::current_exe().unwrap()),
        browser_profile: None,
        browser_viewport: Some("1440x900".into()),
        browser_headless: true,
        no_browser: false,
        no_desktop: false,
        no_phone: true,
        no_resume: false,
        no_secrets: false,
        only: None,
        no_context_files: true,
        project_skills: false,
        skills_dirs: vec![],
        no_skills: true,
        classifier_model_url: None,
        classifier_model: "granite-guardian".into(),
        post: false,
        command: Some(command),
        prompt: None,
    }
}

#[test]
fn web_browser_registration_is_lazy_and_session_scoped() {
    let opts = web_browser_opts(crate::Command::Web);
    let first = bruh_core::Registry::new();
    let second = bruh_core::Registry::new();
    let first_catalog = register_web_browser(&opts, &first)
        .unwrap()
        .expect("a catalog");
    let second_catalog = register_web_browser(&opts, &second)
        .unwrap()
        .expect("a catalog");
    let first_browser = first.get("browser").unwrap();
    let second_browser = second.get("browser").unwrap();
    assert!(!Arc::ptr_eq(&first_browser, &second_browser));
    // Each conversation's catalog lists its own root browser, the registered
    // tool, and forks of that tool register under the child's name in it.
    let listed = first_catalog
        .get(bruh_agents::ROOT)
        .expect("the root's browser");
    assert_eq!(listed.agent(), bruh_agents::ROOT);
    assert!(second_catalog.get(bruh_agents::ROOT).is_some());
    let child = first_browser
        .fork_for_agent("helper")
        .expect("browsers fork");
    assert!(first_catalog.get("helper").is_some());
    assert!(
        second_catalog.get("helper").is_none(),
        "catalogs are per conversation"
    );
    drop(child);
    assert!(first_catalog.get("helper").is_none());
    let specs = first.specs();
    let definition = specs.iter().find(|spec| spec.name == "browser").unwrap();
    assert!(definition.description.contains("1440x900"));
    assert_eq!(first.names(), vec!["browser"]);
    assert_eq!(second.names(), vec!["browser"]);
    // There is no runtime here: successful registration cannot launch Firefox.
}

#[test]
fn web_no_browser_bypasses_explicit_binary_and_viewport_validation() {
    let mut opts = web_browser_opts(crate::Command::Web);
    let directory = tempfile::tempdir().unwrap();
    opts.browser = Some(directory.path().join("missing-firefox"));
    opts.browser_viewport = Some("invalid".into());
    opts.no_browser = true;
    let tools = bruh_core::Registry::new();
    register_web_browser(&opts, &tools).unwrap();
    assert!(tools.is_empty());
}

#[test]
fn web_browser_rejects_an_explicit_missing_binary() {
    let mut opts = web_browser_opts(crate::Command::Web);
    // A bare name exercises PATH resolution, without depending on host Firefox.
    let directory = tempfile::tempdir().unwrap();
    opts.browser = Some(PathBuf::from(format!(
        "bruh-missing-firefox-{}",
        directory.path().file_name().unwrap().to_string_lossy()
    )));
    let tools = bruh_core::Registry::new();
    let error = register_web_browser(&opts, &tools).unwrap_err();
    assert!(error.to_string().contains("on PATH"));
    assert!(tools.is_empty());
}

#[test]
fn web_browser_rejects_an_invalid_viewport_before_registration() {
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.browser_viewport = Some("invalid".into());
    let tools = bruh_core::Registry::new();
    let error = register_web_browser(&opts, &tools).unwrap_err();
    assert!(error.to_string().contains("--browser-viewport wants WxH"));
    assert!(tools.is_empty());
}

#[derive(Default)]
struct BrowserCatalogProvider {
    requests: std::sync::Mutex<Vec<Vec<bruh_core::provider::ToolSpec>>>,
}

#[async_trait]
impl Provider for BrowserCatalogProvider {
    fn name(&self) -> &str {
        "browser-catalog-test"
    }

    fn default_model(&self) -> &str {
        "offline-model"
    }

    async fn stream(
        &self,
        request: bruh_core::provider::Request<'_>,
        _tx: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        self.requests.lock().unwrap().push(request.tools.to_vec());
        Ok(bruh_core::provider::Response {
            items: vec![bruh_core::Item::assistant("offline response")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn frontend_factories_advertise_current_browser_catalog_after_resume() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new({
        // These checks are about tools offered directly; script mode is the default.
        let mut config = Config::default();
        config.tools.mode = bruh_config::ToolMode::Standard;
        config
    }))
        .await
        .unwrap();
    // Exercise the real frontend factory path, not just registration in isolation.
    for disabled in [false, true] {
        let provider = Arc::new(BrowserCatalogProvider::default());
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(provider.clone());
        let mut opts = web_browser_opts(crate::Command::Web);
        opts.no_browser = disabled;
        let factory = CliFactory {
            resumed: false,
            setup: None,
            provider: provider.clone(),
            providers,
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
        };
        // The catalog the server shows browser panes from: the root's
        // browser, for a conversation and for a fork alike.
        let listed = |session: &bruh_web::SessionAgent| {
            session.browsers.as_ref().map(|catalog| {
                catalog
                    .browsers()
                    .iter()
                    .map(|b| b.agent().to_string())
                    .collect::<Vec<_>>()
            })
        };
        let root = (!disabled).then(|| vec![bruh_agents::ROOT.to_string()]);
        let fork = bruh_web::Factory::create_for_fork(&factory, directory.path().to_path_buf())
            .await
            .unwrap();
        assert_eq!(listed(&fork), root);
        if let Some(agents) = fork.agents {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        if let Some(resources) = fork.resources {
            resources.close().await;
        }
        drop(fork.agent);
        let session = bruh_web::Factory::create(&factory, directory.path().to_path_buf())
            .await
            .unwrap();
        assert_eq!(listed(&session), root);
        let (mut agent, resources, agents) = (session.agent, session.resources, session.agents);
        let (tx, _rx) = bruh_core::event::channel();
        agent
            .run("Inspect the available tools.", &tx)
            .await
            .unwrap();
        agent.resume(Vec::new()).unwrap();
        agent
            .run("Inspect the tools after resume.", &tx)
            .await
            .unwrap();
        {
            let requests = provider.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            for tools in requests.iter() {
                let browser = tools.iter().find(|spec| spec.name == "browser");
                assert_eq!(browser.is_some(), !disabled);
                if let Some(browser) = browser {
                    assert!(browser.description.contains("1440x900"));
                }
            }
        }
        if let Some(agents) = agents {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        if let Some(resources) = resources {
            resources.close().await;
        }
        drop(agent);
    }
    hub.close().await;
}

fn server() -> McpServer {
    McpServer {
        enabled: true,
        catalog_ttl_seconds: None,
        stdio: Some(bruh_config::StdioMcpServer {
            command: "fixture-not-executed".into(),
            args: vec![],
            cwd: None,
            env: BTreeMap::new(),
        }),
        http: None,
    }
}

async fn components(
    config: Config,
    cwd: PathBuf,
) -> (crate::configuration::Components, Section<bruh_config::Mcp>) {
    let mut components = crate::configuration::Components::new(config).await.unwrap();
    let mcp = components
        .runtime
        .try_reconciled(
            "mcp",
            move |config| session_mcp(config, &cwd),
            Retirement::Revoke,
        )
        .unwrap();
    (components, mcp)
}

#[tokio::test]
async fn sessions_keep_distinct_compactors_and_rooted_mcp_across_reload() {
    let directory = tempfile::tempdir().unwrap();
    let a = directory.path().join("a");
    let b = directory.path().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let mut config = Config::default();
    config.mcp.servers.insert("host".into(), server());
    let loader = MemoryLoader::new(config.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let handle = hub.handle();
    let (mut first, first_mcp) = components(config.clone(), a.clone()).await;
    let (mut second, second_mcp) = components(config.clone(), b.clone()).await;
    first.runtime.attach(handle.clone()).unwrap();
    second.runtime.attach(handle.clone()).unwrap();
    first.runtime.settle(&handle).await.unwrap();
    second.runtime.settle(&handle).await.unwrap();
    assert!(!std::ptr::eq(
        &*first.compactor.pin().unwrap(),
        &*second.compactor.pin().unwrap()
    ));

    config.compaction.strategy = bruh_core::compaction::StrategyName::Chunked;
    config.mcp.servers.insert("new-host".into(), server());
    loader.publish(config.clone());
    handle.settle().await.unwrap();
    first.runtime.settle(&handle).await.unwrap();
    second.runtime.settle(&handle).await.unwrap();
    assert!(!std::ptr::eq(
        &*first.compactor.pin().unwrap(),
        &*second.compactor.pin().unwrap()
    ));
    for (mcp, root) in [(&first_mcp, &a), (&second_mcp, &b)] {
        let current = mcp.current();
        assert_eq!(current.value.servers.len(), 2);
        for server in current.value.servers.values() {
            assert_eq!(server.stdio.as_ref().unwrap().cwd.as_ref(), Some(root));
        }
    }
    first.runtime.close().await;
    second.runtime.close().await;
    hub.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutting_down_daemon_does_not_remove_replacement_socket() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon.sock");
    let first = bruh_web::socket::bind(&path).unwrap();
    let first_owner = socket_identity(&path).expect("first socket owner");

    // Simulate the listener dropping while conversations still drain, letting
    // a replacement daemon see ConnectionRefused, unlink, and rebind.
    drop(first);
    let second = bruh_web::socket::bind(&path).unwrap();
    let second_owner = socket_identity(&path).expect("second socket owner");

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        // Because the old daemon still holds its O_PATH reference to the
        // unlinked inode, the kernel cannot free and recycle that inode
        // number to the replacement socket even on ext4.
        assert_eq!(first_owner.0.metadata().unwrap().nlink(), 0);
    }
    assert_ne!(first_owner.id(), second_owner.id());

    remove_owned_socket(&path, Some(first_owner));
    assert!(path.exists(), "old daemon unlinked the new daemon's socket");

    drop(second);
    remove_owned_socket(&path, Some(second_owner));
    assert!(
        !path.exists(),
        "owning daemon did not clean up its own socket"
    );
}
