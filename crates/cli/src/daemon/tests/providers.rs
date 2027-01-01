use super::*;
use bruh_core::provider::{EffortOptions, Instance, ProviderId, Request, Response};

struct CatalogProvider {
    model: &'static str,
    context_window: u64,
    effort: &'static str,
}

#[async_trait]
impl Provider for CatalogProvider {
    fn name(&self) -> &str {
        "catalog-test"
    }

    fn default_model(&self) -> &str {
        self.model
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        assert_eq!(model, self.model);
        Some(self.context_window)
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        assert_eq!(model, self.model);
        EffortOptions {
            levels: vec![self.effort.into()],
            default: Some(self.effort.into()),
        }
    }

    async fn stream(
        &self,
        _request: Request<'_>,
        _tx: &bruh_core::event::EventTx,
    ) -> Result<Response> {
        Ok(Response {
            items: vec![bruh_core::Item::assistant(self.model)],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn web_factory_selects_and_describes_the_exact_same_kind_instance() {
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let mut providers = bruh_core::provider::Providers::new();
    let first: Arc<dyn Provider> = Arc::new(Instance::new(
        "account-1".into(),
        Arc::new(CatalogProvider {
            model: "account-1-model",
            context_window: 10_000,
            effort: "low",
        }),
    ));
    let second: Arc<dyn Provider> = Arc::new(Instance::new(
        "account-2".into(),
        Arc::new(CatalogProvider {
            model: "account-2-model",
            context_window: 20_000,
            effort: "high",
        }),
    ));
    providers.register(first.clone());
    providers.register(second.clone());
    let factory = CliFactory {
        resumed: false,
        setup: None,
        provider: second.clone(),
        providers,
        session_plugins: Default::default(),
        provider_login: None,
        config: hub.handle(),
        vault_hub: Arc::new(bruh_secrets::VaultHub::new()),
        vault_settings: Arc::new(std::sync::Mutex::new(
            bruh_config::SecretsSettings::default(),
        )),
        opts: web_browser_opts(crate::Command::Web),
        host_mcp: None,
        desktop: Arc::default(),
        embedded: None,
    };
    assert_eq!(first.kind(), second.kind());
    assert_eq!(
        first.name(),
        second.name(),
        "leaf wire names stay unchanged"
    );
    assert!(Arc::ptr_eq(
        &bruh_web::Factory::provider(&factory, None).unwrap(),
        &second,
    ));
    for (provider, window, effort) in [(&first, 10_000, "low"), (&second, 20_000, "high")] {
        let selected = bruh_web::Factory::provider(&factory, Some(&provider.id())).unwrap();
        assert!(Arc::ptr_eq(&selected, provider));
        let info = bruh_web::Factory::model_info(&factory, Some(provider.id()), None)
            .await
            .unwrap();
        assert_eq!(info.models, [provider.default_model()]);
        assert_eq!(info.default_model, provider.default_model());
        assert_eq!(info.context_window, Some(window));
        assert_eq!(info.efforts, [effort]);
    }
    let default = bruh_web::Factory::model_info(&factory, None, None)
        .await
        .unwrap();
    assert_eq!(default.default_model, second.default_model());
    for missing in [
        ProviderId::default_instance("catalog-test"),
        ProviderId::new("catalog-test", "gone"),
        ProviderId::new("other-kind", "account-1"),
    ] {
        assert!(bruh_web::Factory::provider(&factory, Some(&missing)).is_err());
        assert!(
            bruh_web::Factory::model_info(&factory, Some(missing), None)
                .await
                .is_err()
        );
    }
    let choices = bruh_web::Factory::providers(&factory);
    assert_eq!(
        choices.iter().map(|choice| &choice.id).collect::<Vec<_>>(),
        [&first.id(), &second.id()],
    );
    assert!(choices.iter().all(|choice| choice.available));
    assert_eq!(
        serde_json::to_value(choices).unwrap(),
        serde_json::json!([
            {"id":{"type":"catalog-test","name":"account-1"},"available":true},
            {"id":{"type":"catalog-test","name":"account-2"},"available":true},
        ]),
    );
    hub.close().await;
}

#[test]
fn ordinary_resume_restores_saved_selection_and_only_explicit_effort() {
    let meta = bruh_core::session::Meta {
        provider: ProviderId::new("catalog-test", "account-2"),
        model: "saved-model".into(),
        cwd: "/saved/project".into(),
    };
    let mut startup = web_browser_opts(crate::Command::Web);
    startup.provider = ProviderId::new("catalog-test", "account-1");
    startup.model = Some("global-model".into());
    startup.effort = Some("global-effort".into());
    let mut restored = startup.clone();
    crate::restore_resume_startup(&mut restored, &meta);
    assert_eq!(restored.provider, meta.provider);
    assert_eq!(restored.model.as_deref(), Some("saved-model"));
    assert_eq!(restored.effort, None);

    let mut explicit = startup.clone();
    explicit.effort_explicit = true;
    crate::restore_resume_startup(&mut explicit, &meta);
    assert_eq!(explicit.provider, meta.provider);
    assert_eq!(explicit.model.as_deref(), Some("saved-model"));
    assert_eq!(explicit.effort.as_deref(), Some("global-effort"));

    let mut explicit = startup.clone();
    explicit.model_explicit = true;
    crate::restore_resume_startup(&mut explicit, &meta);
    assert_eq!(explicit.provider, meta.provider);
    assert_eq!(explicit.model.as_deref(), Some("global-model"));
    assert_eq!(explicit.effort, None);

    let mut explicit = startup;
    explicit.provider_explicit = true;
    explicit.model = None;
    explicit.effort = None;
    crate::restore_resume_startup(&mut explicit, &meta);
    assert_eq!(
        explicit.provider,
        ProviderId::new("catalog-test", "account-1")
    );
    assert_eq!(explicit.model, None);
    assert_eq!(explicit.effort, None);
}

struct ResumeProvider {
    available: bool,
    ready: std::sync::atomic::AtomicUsize,
    requests: std::sync::Mutex<Vec<(String, Option<String>)>>,
}

impl ResumeProvider {
    fn new(available: bool) -> Self {
        Self {
            available,
            ready: Default::default(),
            requests: Default::default(),
        }
    }
}

#[async_trait]
impl Provider for ResumeProvider {
    fn name(&self) -> &str {
        "resume-test"
    }
    fn default_model(&self) -> &str {
        "provider-default"
    }
    fn ready(&self) -> Result<()> {
        self.ready.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::ensure!(self.available, "fixture account is unavailable");
        Ok(())
    }
    async fn effort_options(&self, _model: &str) -> EffortOptions {
        EffortOptions {
            levels: vec!["startup-effort".into()],
            default: None,
        }
    }
    async fn stream(
        &self,
        request: Request<'_>,
        _tx: &bruh_core::event::EventTx,
    ) -> Result<Response> {
        self.requests
            .lock()
            .unwrap()
            .push((request.model.into(), request.effort.map(String::from)));
        Ok(Response {
            items: vec![bruh_core::Item::assistant("restored account response")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn resume_uses_saved_account_and_model_not_explicit_startup_selection() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let first = Arc::new(ResumeProvider::new(true));
    let second = Arc::new(ResumeProvider::new(true));
    let first_instance: Arc<dyn Provider> =
        Arc::new(Instance::new("account-1".into(), first.clone()));
    let second_instance: Arc<dyn Provider> =
        Arc::new(Instance::new("account-2".into(), second.clone()));
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(first_instance.clone());
    providers.register(second_instance.clone());
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.provider = first_instance.id();
    opts.provider_explicit = true;
    opts.model = Some("startup-model".into());
    opts.model_explicit = true;
    opts.effort = Some("startup-effort".into());
    opts.effort_explicit = true;
    let factory = CliFactory::for_switches(first_instance, providers, hub.handle(), opts);
    let meta = bruh_core::session::Meta {
        provider: second_instance.id(),
        model: "saved-model".into(),
        cwd: directory.path().display().to_string(),
    };
    let mut resumed =
        bruh_web::Factory::create_for_resume(&factory, directory.path().into(), &meta, false)
            .await
            .unwrap();
    assert_eq!(resumed.agent.provider_id(), meta.provider);
    assert_eq!(resumed.agent.model(), "saved-model");
    assert_eq!(resumed.agent.effort(), None);
    assert_eq!(first.ready.load(std::sync::atomic::Ordering::SeqCst), 0);
    let (tx, _rx) = bruh_core::event::channel();
    resumed
        .agent
        .run("Resume saved history", &tx)
        .await
        .unwrap();
    assert_eq!(
        *second.requests.lock().unwrap(),
        [("saved-model".into(), None)]
    );
    assert!(first.requests.lock().unwrap().is_empty());
    let new = bruh_web::Factory::create(&factory, directory.path().into())
        .await
        .unwrap();
    assert_eq!(new.agent.provider_id(), factory.provider.id());
    assert_eq!(new.agent.model(), "startup-model");
    assert_eq!(new.agent.effort(), Some("startup-effort"));
    let missing = bruh_core::session::Meta {
        provider: ProviderId::new("resume-test", "gone"),
        ..meta
    };
    let error =
        bruh_web::Factory::create_for_resume(&factory, directory.path().into(), &missing, false)
            .await
            .err()
            .unwrap();
    assert!(error.to_string().contains("resume-test/gone"), "{error:#}");
    for mut session in [resumed, new] {
        session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        session
            .agents
            .take()
            .unwrap()
            .shutdown(bruh_core::process::GRACE)
            .await;
        session.resources.take().unwrap().close().await;
    }
    hub.close().await;
}

#[tokio::test]
async fn factories_preflight_only_the_selected_account_before_constructing_resources() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let unavailable = Arc::new(ResumeProvider::new(false));
    let available = Arc::new(ResumeProvider::new(true));
    let startup: Arc<dyn Provider> =
        Arc::new(Instance::new("unavailable".into(), unavailable.clone()));
    let saved: Arc<dyn Provider> = Arc::new(Instance::new("saved".into(), available.clone()));
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(startup.clone());
    providers.register(saved.clone());
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.model = Some("unused-startup-model".into());
    opts.model_explicit = true;
    opts.effort = Some("unused-startup-effort".into());
    opts.effort_explicit = true;
    let factory = CliFactory::for_switches(startup.clone(), providers, hub.handle(), opts);
    let meta = bruh_core::session::Meta {
        provider: saved.id(),
        model: "saved-model".into(),
        cwd: directory.path().display().to_string(),
    };
    for fork in [false, true] {
        let mut web =
            bruh_web::Factory::create_for_resume(&factory, directory.path().into(), &meta, fork)
                .await
                .unwrap();
        assert_eq!(web.agent.provider_id(), saved.id());
        assert_eq!(web.agent.model(), "saved-model");
        assert_eq!(web.agent.effort(), None);
        let (tx, _rx) = bruh_core::event::channel();
        web.agent
            .run("Use the restored web account", &tx)
            .await
            .unwrap();
        web.agent.tasks().shutdown(bruh_core::process::GRACE).await;
        web.agents
            .take()
            .unwrap()
            .shutdown(bruh_core::process::GRACE)
            .await;
        web.resources.take().unwrap().close().await;
    }
    assert_eq!(
        *available.requests.lock().unwrap(),
        [("saved-model".into(), None), ("saved-model".into(), None),]
    );
    assert!(unavailable.requests.lock().unwrap().is_empty());
    assert_eq!(
        unavailable.ready.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let missing = bruh_core::session::Meta {
        provider: ProviderId::new("resume-test", "gone"),
        ..meta.clone()
    };
    let error =
        bruh_web::Factory::create_for_resume(&factory, directory.path().into(), &missing, false)
            .await
            .err()
            .unwrap();
    assert!(error.to_string().contains("resume-test/gone"), "{error:#}");
    assert_eq!(
        unavailable.ready.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    // This invalid browser would fail after resource construction, but readiness
    // must fail first for both new web sessions and unavailable saved accounts.
    let mut unready = factory.clone();
    unready.opts.no_browser = false;
    unready.opts.browser = Some(directory.path().join("missing-firefox"));
    let error = bruh_web::Factory::create(&unready, directory.path().into())
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "fixture account is unavailable");
    let meta = bruh_core::session::Meta {
        provider: startup.id(),
        ..meta
    };
    for fork in [false, true] {
        let error =
            bruh_web::Factory::create_for_resume(&unready, directory.path().into(), &meta, fork)
                .await
                .err()
                .unwrap();
        assert_eq!(error.to_string(), "fixture account is unavailable");
    }
    hub.close().await;
}

#[tokio::test]
async fn web_can_open_a_signed_out_instance_but_no_model_attempt_reaches_it() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct SignInFixture {
        ready: Arc<AtomicBool>,
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Provider for SignInFixture {
        fn name(&self) -> &str {
            "signin-fixture"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        fn ready(&self) -> Result<()> {
            anyhow::ensure!(self.ready.load(Ordering::SeqCst), "signed out");
            Ok(())
        }
        async fn stream(&self, _: Request<'_>, _: &bruh_core::event::EventTx) -> Result<Response> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Ok(Response {
                items: vec![bruh_core::Item::assistant("fixture response")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }

    impl crate::NativePlugin for SignInFixture {
        fn namespace(&self) -> &str {
            "signin-fixture"
        }
        fn register(&self, host: &mut crate::ProcessPluginHost<'_>) -> Result<()> {
            let leaf = self.clone();
            let ready = self.ready.clone();
            host.register_provider(
                crate::ProviderKind::new("signin-fixture", move |_, _: serde_json::Value| {
                    Ok(leaf.clone())
                })
                .with_default_instance()
                .with_interactive_login(move |_, _, mut flow| {
                    let ready = ready.clone();
                    async move {
                        flow.show_url("https://example.invalid/signin")?;
                        anyhow::ensure!(
                            flow.manual_input().await?.as_deref() == Some("valid-fixture")
                        );
                        ready.store(true, Ordering::SeqCst);
                        Ok(())
                    }
                }),
            )
        }
    }

    let fixture = SignInFixture::default();
    let mut extensions = crate::Extensions::default();
    extensions.register_plugin(fixture.clone()).unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let config = hub.handle().current().value.clone();
    let providers = process.providers.instances(&config).unwrap();
    let id = ProviderId::default_instance("signin-fixture");
    let provider = providers.get(&id).unwrap().clone();
    let login = process
        .providers
        .interactive_logins(&config, &providers)
        .unwrap()
        .unwrap();
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.no_desktop = true;
    opts.no_skills = true;
    let mut factory = CliFactory::for_switches(provider.clone(), providers, hub.handle(), opts);
    factory.provider_login = Some(login.clone());
    let directory = tempfile::tempdir().unwrap();
    let mut web = bruh_web::Factory::create(&factory, directory.path().into())
        .await
        .unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    assert!(
        web.agent
            .run("private prompt during sign-out", &tx)
            .await
            .is_err()
    );
    let aux = Request {
        conversation_id: None,
        model: "test-model",
        effort: None,
        system: "",
        items: &[bruh_core::Item::user("private history")],
        tools: &[],
        output: Default::default(),
    };
    assert!(provider.stream_fallback(aux, &tx).await.is_err());
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 0);

    let (url, link) = tokio::sync::oneshot::channel();
    let (manual, code) = tokio::sync::oneshot::channel();
    let sign_in = tokio::spawn(login.login(&id, url, code));
    assert_eq!(link.await.unwrap(), "https://example.invalid/signin");
    manual.send("valid-fixture".into()).unwrap();
    sign_in.await.unwrap().unwrap();
    web.agent
        .run("send after authentication", &tx)
        .await
        .unwrap();
    assert_eq!(fixture.attempts.load(Ordering::SeqCst), 1);
    web.agent.tasks().shutdown(bruh_core::process::GRACE).await;
    web.agents
        .take()
        .unwrap()
        .shutdown(bruh_core::process::GRACE)
        .await;
    web.resources.take().unwrap().close().await;
    hub.close().await;
}

#[tokio::test]
async fn live_reload_reaches_new_conversations_pickers_and_sign_in() {
    use crate::configuration::providers::LiveProviders;
    use std::time::Duration;

    struct Reply(String);

    #[async_trait]
    impl Provider for Reply {
        fn name(&self) -> &str {
            "reload-fixture"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn stream(&self, _: Request<'_>, _: &bruh_core::event::EventTx) -> Result<Response> {
            Ok(Response {
                items: vec![bruh_core::Item::assistant(self.0.clone())],
                usage: Default::default(),
                ttft: None,
            })
        }
    }

    struct Fixture;

    impl crate::NativePlugin for Fixture {
        fn namespace(&self) -> &str {
            "reload-fixture"
        }
        fn register(&self, host: &mut crate::ProcessPluginHost<'_>) -> Result<()> {
            host.register_provider(
                crate::ProviderKind::new("reload-fixture", |_, settings: serde_json::Value| {
                    Ok(Reply(settings["reply"].as_str().unwrap_or_default().into()))
                })
                .with_interactive_login(|_, _, _| async { Ok(()) }),
            )
        }
    }

    let config = |instances: serde_json::Value| Config {
        providers: serde_json::from_value(serde_json::json!({ "reload-fixture": instances }))
            .unwrap(),
        ..Default::default()
    };
    async fn until(what: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !what() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("provider registry did not converge");
    }

    let mut extensions = crate::Extensions::default();
    extensions.register_plugin(Fixture).unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let startup = config(serde_json::json!({"work": {"reply": "reply-before-edit"}}));
    let live = LiveProviders::start(process, &startup, Vec::new(), Default::default()).unwrap();
    let loader = MemoryLoader::new(startup);
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    // A host keeps this for its lifetime; dropping it stops following.
    let _following = live.clone().follow(hub.handle(), |_| {});
    let registry = live.registry();
    let work = ProviderId::new("reload-fixture", "work");
    let personal = ProviderId::new("reload-fixture", "personal");
    let login = live.login().unwrap();
    assert!(login.supports(&work));
    assert!(!login.supports(&personal));

    // The factory chooses `work` before the edit, as a daemon's does at start.
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.no_desktop = true;
    opts.no_skills = true;
    opts.provider = work.clone();
    let mut factory = CliFactory::for_switches(
        registry.get(&work).unwrap(),
        registry.clone(),
        hub.handle(),
        opts,
    );
    factory.provider_login = live.login();

    loader.publish(config(serde_json::json!({
        "work": {"reply": "reply-after-edit"},
        "personal": {"reply": "reply-added"},
    })));
    until(|| registry.get(&personal).is_some()).await;
    assert!(login.supports(&personal), "a reloaded account can sign in");
    let listed: Vec<_> = bruh_web::Factory::providers(&factory)
        .into_iter()
        .map(|choice| choice.id)
        .collect();
    assert!(listed.contains(&personal), "{listed:?}");

    // A new conversation runs on the rebuilt instance, not the one the
    // factory captured.
    let directory = tempfile::tempdir().unwrap();
    let mut web = bruh_web::Factory::create(&factory, directory.path().into())
        .await
        .unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    web.agent.run("hello", &tx).await.unwrap();
    let transcript = format!("{:?}", web.agent.items());
    assert!(transcript.contains("reply-after-edit"), "{transcript}");
    assert!(!transcript.contains("reply-before-edit"), "{transcript}");
    web.agent.tasks().shutdown(bruh_core::process::GRACE).await;
    web.agents
        .take()
        .unwrap()
        .shutdown(bruh_core::process::GRACE)
        .await;
    if let Some(resources) = web.resources.take() {
        resources.close().await;
    }

    // Removed: unavailable to new conversations and to sign-in.
    loader.publish(config(
        serde_json::json!({"personal": {"reply": "reply-added"}}),
    ));
    until(|| registry.get(&work).is_none()).await;
    assert!(!login.supports(&work));
    let error = bruh_web::Factory::create(&factory, directory.path().into())
        .await
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("reload-fixture/work"),
        "{error:#}"
    );
    hub.close().await;
}

/// `LiveProviders::follow` does not publish a build the hub has overtaken
/// (#113): an instance the latest accepted configuration no longer has never
/// becomes available, and the registry converges on the newer section.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_superseded_provider_build_is_not_published() {
    use crate::configuration::providers::LiveProviders;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    static ENTERED: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
    static RELEASE: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];

    struct Reply;

    #[async_trait]
    impl Provider for Reply {
        fn name(&self) -> &str {
            "superseded-fixture"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn stream(&self, _: Request<'_>, _: &bruh_core::event::EventTx) -> Result<Response> {
            Ok(Response {
                items: vec![bruh_core::Item::assistant("ok")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }

    struct Fixture;

    impl crate::NativePlugin for Fixture {
        fn namespace(&self) -> &str {
            "superseded-fixture"
        }
        fn register(&self, host: &mut crate::ProcessPluginHost<'_>) -> Result<()> {
            host.register_provider(crate::ProviderKind::new(
                "superseded-fixture",
                |_, settings: serde_json::Value| {
                    // A slow factory: it runs on the blocking pool.
                    if let Some(gate) = settings["gate"].as_u64() {
                        let gate = gate as usize;
                        ENTERED[gate].store(true, Ordering::SeqCst);
                        while !RELEASE[gate].load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    Ok(Reply)
                },
            ))
        }
    }

    let config = |instances: serde_json::Value| Config {
        providers: serde_json::from_value(serde_json::json!({ "superseded-fixture": instances }))
            .unwrap(),
        ..Default::default()
    };
    async fn until(what: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !what() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("did not happen");
    }

    /// Releases every factory when the test ends, also by a failed
    /// assertion: a factory still blocked would hold the runtime's shutdown.
    struct ReleaseAll;
    impl Drop for ReleaseAll {
        fn drop(&mut self) {
            RELEASE
                .iter()
                .for_each(|gate| gate.store(true, Ordering::SeqCst));
        }
    }
    let _release = ReleaseAll;

    let mut extensions = crate::Extensions::default();
    extensions.register_plugin(Fixture).unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let startup = config(serde_json::json!({"work": {}}));
    let (release_swap, swap_release) = std::sync::mpsc::channel();
    let swap_release = std::sync::Mutex::new(Some(swap_release));
    let swapping = Arc::new(tokio::sync::Notify::new());
    let live = LiveProviders::start(process, &startup, Vec::new(), Default::default())
        .unwrap()
        .with_publication_probe({
            let swapping = swapping.clone();
            move || {
                if let Some(release) = swap_release.lock().unwrap().take() {
                    swapping.notify_one();
                    let _ = release.recv_timeout(Duration::from_secs(10));
                }
            }
        });
    let loader = MemoryLoader::new(startup.clone());
    let validating = Arc::new(tokio::sync::Notify::new());
    let hub = ConfigHub::start_validated(loader.clone(), {
        let validating = validating.clone();
        move |config: Config, _| {
            if config.providers["superseded-fixture"].contains_key("new") {
                validating.notify_one();
            }
            Ok(config)
        }
    })
    .await
    .unwrap();
    let _following = live.clone().follow(hub.handle(), |_| {});
    let registry = live.registry();
    let temp = ProviderId::new("superseded-fixture", "temp");
    let other = ProviderId::new("superseded-fixture", "other");

    // Revision 2 adds `temp`; its construction is slow.
    loader.publish(config(serde_json::json!({"work": {}, "temp": {"gate": 0}})));
    until(|| ENTERED[0].load(Ordering::SeqCst)).await;

    // While it builds, revision 3 is accepted: `temp` is gone, `other` is new
    // (and slow too, which keeps the window open).
    loader.publish(config(
        serde_json::json!({"work": {}, "other": {"gate": 1}}),
    ));
    hub.handle().settle().await.unwrap();
    assert!(!hub.handle().current().value.providers["superseded-fixture"].contains_key("temp"));

    // The first build finishes after revision 3 was accepted: not published,
    // and the reconciler goes on to build revision 3.
    RELEASE[0].store(true, Ordering::SeqCst);
    until(|| ENTERED[1].load(Ordering::SeqCst)).await;
    assert!(
        registry.get(&temp).is_none(),
        "a build the hub has overtaken is not published"
    );

    assert_eq!(live.applied().current().providers, startup.providers);

    // Let revision 3 reach the real swap, but pause after the freshness check.
    // Revision 4 can finish validation, but cannot be accepted during the swap.
    let handle = hub.handle();
    let mut updates = handle.subscribe();
    assert_eq!(updates.borrow_and_update().revision, 3);
    RELEASE[1].store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), swapping.notified())
        .await
        .unwrap();
    assert!(registry.get(&other).is_none(), "swap is still paused");
    assert!(handle.acceptance_is_locked(), "the actual swap holds the acceptance lock");
    loader.publish(config(serde_json::json!({"work": {}, "new": {"gate": 2}})));
    tokio::time::timeout(Duration::from_secs(5), validating.notified())
        .await
        .unwrap();
    assert!(!updates.has_changed().unwrap(), "validated revision 4 is still not accepted");
    release_swap.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), updates.changed())
        .await
        .unwrap()
        .unwrap();
    until(|| ENTERED[2].load(Ordering::SeqCst)).await;
    assert!(
        registry.get(&other).is_some(),
        "revision 3 swapped before revision 4"
    );
    RELEASE[2].store(true, Ordering::SeqCst);
    until(|| {
        registry
            .get(&ProviderId::new("superseded-fixture", "new"))
            .is_some()
    })
    .await;
    assert!(registry.get(&other).is_none());
    assert!(registry.get(&temp).is_none());
    assert!(
        registry
            .get(&ProviderId::new("superseded-fixture", "work"))
            .is_some()
    );
    hub.close().await;
}

#[tokio::test]
async fn only_a_fresh_host_without_an_account_offers_automatic_setup() {
    use bruh_web::Factory as _;
    const CHILD: &str = "BRUH_FIRST_RUN_FIXTURE";
    if let Ok(expected) = std::env::var(CHILD) {
        let config = bruh_config::load(&bruh_config::default_path()).unwrap();
        let process = Arc::new(crate::Extensions::default().initialize().unwrap());
        let live = crate::live_providers(&process, &config, |_| {}).unwrap();
        let hub = ConfigHub::start(bruh_config::MemoryLoader::new(config))
            .await
            .unwrap();
        let registry = live.registry();
        let mut opts = web_browser_opts(crate::Command::Web);
        opts.provider = ProviderId::default_instance("anthropic");
        let default = registry.get(&opts.provider).unwrap();
        let mut factory = CliFactory::for_switches(default, registry, hub.handle(), opts);
        let directory = tempfile::tempdir().unwrap();
        let paths = crate::configuration::providers::Paths {
            config: directory.path().join("config.yaml"),
            credentials: directory.path().join("credentials.json"),
        };
        let _following = live.clone().follow(hub.handle(), |_| {});
        factory.setup = Some(Arc::new(Setup::new(live, hub.handle(), paths.clone())));
        let mut providers = factory.providers();
        assert_eq!(factory.first_run(&providers), expected == "fresh");
        let server = ProviderId::default_instance("openai-compat");
        if matches!(expected.as_str(), "server key" | "server address") {
            // A server plugin might have an unmet prerequisite.
            let choice = providers.iter_mut().find(|p| p.id == server).unwrap();
            choice.available = false;
            assert!(!factory.first_run(&providers));
        }
        if expected == "unknown" {
            // Access restored: removing one key cannot prove there were no others.
            std::fs::write(
                &paths.credentials,
                r#"{"version":1,"keys":{"gone/default":"stored","openai-compat/default":"old"}}"#,
            )
            .unwrap();
            let saved = factory
                .setup()
                .unwrap()
                .save(bruh_web::SetupRequest {
                    provider: server,
                    key: Some(String::new().into()),
                    address: None,
                    model: None,
                    select: false,
                    unchecked: true,
                })
                .await
                .unwrap();
            assert!(matches!(saved, bruh_web::SetupResult::Saved(_)));
            assert!(!factory.first_run(&factory.providers()));
        }
        factory.opts.provider_explicit = true;
        assert!(!factory.first_run(&providers));
        return;
    }

    // Real stock readiness, without the developer's credentials or tools.
    for (yaml, keys, variable, expected) in [
        ("", "", "", "fresh"),
        ("providers: {deepseek: {default: {}}}", "", "", "configured"),
        (
            "selection: {provider: {type: anthropic, name: default}, model: m}",
            "",
            "",
            "chosen",
        ),
        (
            "",
            r#"{"version":1,"keys":{"gone/default":"stored"}}"#,
            "",
            "stored",
        ),
        ("", "broken", "", "unknown"),
        ("", "", "DEEPSEEK_API_KEY", "other ready"),
        ("", "", "OPENAI_API_KEY", "server key"),
        ("", "", "OPENAI_BASE_URL", "server address"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".bruh");
        std::fs::create_dir(&dir).unwrap();
        if !yaml.is_empty() {
            std::fs::write(dir.join("config.yaml"), format!("version: 1\n{yaml}\n")).unwrap();
        }
        if !keys.is_empty() {
            std::fs::write(dir.join("credentials.json"), keys).unwrap();
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", std::thread::current().name().unwrap()])
            .env_clear()
            .env(CHILD, expected)
            .env("HOME", home.path())
            .env("PATH", home.path());
        if !variable.is_empty() {
            child.env(variable, "https://example.invalid/v1");
        }
        let output = child.output().unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{expected}: {log}"
        );
    }
}

/// What first-run setup relies on (docs/specs/setup.md): a typed refusal, and a
/// saved provider that new conversations run on without a restart.
#[tokio::test]
async fn an_unready_default_is_refused_typed_until_setup_saves_another() {
    use crate::configuration::providers::{LiveProviders, Paths, Pay, ProviderSetup, Setup};

    struct Keyed(Option<String>);

    #[async_trait]
    impl Provider for Keyed {
        fn name(&self) -> &str {
            "setup-fixture"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        fn ready(&self) -> Result<()> {
            anyhow::ensure!(self.0.is_some(), "no key");
            Ok(())
        }
        async fn stream(&self, _: Request<'_>, _: &bruh_core::event::EventTx) -> Result<Response> {
            unreachable!("nobody sends a message")
        }
    }

    struct Fixture;

    impl crate::NativePlugin for Fixture {
        fn namespace(&self) -> &str {
            "setup-fixture"
        }
        fn register(&self, host: &mut crate::ProcessPluginHost<'_>) -> Result<()> {
            let setup = ProviderSetup::new("Fixture", "", Pay::Key);
            host.register_provider(
                crate::ProviderKind::new("setup-fixture", |_, settings: serde_json::Value| {
                    Ok(Keyed(settings["key"].as_str().map(String::from)))
                })
                .with_setup(setup.key("key", "BRUH_TEST_UNSET_KEY", "")),
            )
        }
    }

    let mut extensions = crate::Extensions::default();
    extensions.register_plugin(Fixture).unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let paths = Paths {
        config: directory.path().join("config.yaml"),
        credentials: directory.path().join("credentials.json"),
    };
    let yaml = "version: 1\nproviders:\n  setup-fixture:\n    first: {}\n    second: {}\n";
    std::fs::write(&paths.config, yaml).unwrap();
    let config = bruh_config::load(&paths.config).unwrap();
    let live = LiveProviders::start(process, &config, Vec::new(), Default::default()).unwrap();
    let hub = ConfigHub::start(bruh_config::FileLoader::yaml(&paths.config))
        .await
        .unwrap();
    let _following = live.clone().follow(hub.handle(), |_| {});
    let first = ProviderId::new("setup-fixture", "first");
    let second = ProviderId::new("setup-fixture", "second");
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.no_desktop = true;
    opts.provider = first.clone();
    let startup = live.registry().get(&first).unwrap();
    let mut factory = CliFactory::for_switches(startup, live.registry(), hub.handle(), opts);
    let unready = live.registry().get(&second).unwrap();
    factory.setup = Some(Arc::new(Setup::new(
        live.clone(),
        hub.handle(),
        paths.clone(),
    )));

    let meta = bruh_core::session::Meta {
        provider: second.clone(),
        model: "test-model".into(),
        cwd: directory.path().display().to_string(),
    };
    let cwd = || directory.path().to_path_buf();
    let refused = |error: Option<anyhow::Error>| {
        let error = error.unwrap();
        let error = error.downcast_ref::<bruh_web::ProviderNotReady>().unwrap();
        (error.provider.clone(), error.reason.clone(), error.chosen)
    };
    // Before setup, a picker save changes the file, not the factory's choice.
    let pick = bruh_config::Selection {
        provider: first.clone(),
        model: "test-model".into(),
        effort: None,
    };
    let setup = factory.setup.clone().unwrap();
    let choice = pick.clone();
    tokio::task::spawn_blocking(move || setup.save_selection(choice))
        .await
        .unwrap()
        .unwrap();
    hub.handle().settle().await.unwrap();
    let created = bruh_web::Factory::create(&factory, cwd()).await;
    assert_eq!(
        refused(created.err()),
        (first.clone(), "no key".into(), false)
    );
    let resumed = bruh_web::Factory::create_for_resume(&factory, cwd(), &meta, false).await;
    assert_eq!(
        refused(resumed.err()),
        (second.clone(), "no key".into(), true)
    );

    let saved = bruh_web::Factory::setup(&factory)
        .unwrap()
        .save(bruh_web::SetupRequest {
            provider: second.clone(),
            key: Some("k".to_string().into()),
            address: None,
            model: None,
            select: true,
            unchecked: false,
        })
        .await
        .unwrap();
    assert!(matches!(saved, bruh_web::SetupResult::Saved(_)));
    let default = bruh_web::Factory::provider(&factory, None).unwrap();
    assert_eq!(default.id(), second);
    // A different writer picks another ready instance. The hub sees the
    // selection-only edit but new conversations keep this host's choice.
    let connected = bruh_web::Factory::setup(&factory)
        .unwrap()
        .save(bruh_web::SetupRequest {
            provider: first,
            key: Some("first-key".to_string().into()),
            address: None,
            model: None,
            select: false,
            unchecked: false,
        })
        .await
        .unwrap();
    assert!(matches!(connected, bruh_web::SetupResult::Saved(_)));
    bruh_config::save_selection(&paths.config, pick.clone()).unwrap();
    hub.handle().settle().await.unwrap();
    live.settle().await.unwrap();
    assert_eq!(hub.handle().current().value.selection.as_ref(), Some(&pick));
    // The browser's new conversation, and a terminal's.
    let options = bruh_proto::pb::ConversationOptions {
        no_browser: true,
        no_desktop: true,
        ..Default::default()
    };
    for mut session in [
        bruh_web::Factory::create(&factory, cwd()).await.unwrap(),
        bruh_web::Factory::create_native(&factory, cwd(), &options)
            .await
            .unwrap(),
    ] {
        assert_eq!(session.agent.provider_id(), second);
        assert_eq!(session.agent.model(), "test-model");
        session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        session
            .agents
            .take()
            .unwrap()
            .shutdown(bruh_core::process::GRACE)
            .await;
        session.resources.take().unwrap().close().await;
    }
    // A file-only choice cannot change the provenance of the adopted default either.
    factory.providers.replace(vec![unready]);
    let created = bruh_web::Factory::create(&factory, cwd()).await;
    assert_eq!(refused(created.err()), (second, "no key".into(), true));
    // Removing the saved default cannot silently charge the startup account.
    factory.providers.replace(vec![factory.provider.clone()]);
    assert!(bruh_web::Factory::provider(&factory, None).is_err());
    assert!(bruh_web::Factory::provider(&factory, Some(&factory.provider.id())).is_ok());
    hub.close().await;
}
