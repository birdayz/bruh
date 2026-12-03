//! Saved selection must reach construction before startup-account readiness.

use super::*;
use bruh_core::Item;

struct SelectedReadyFactory {
    base: Arc<Fixture>,
    missing_saved: bool,
    startup_builds: AtomicUsize,
    selected_builds: AtomicUsize,
    resumes: Mutex<Vec<(bruh_core::session::Meta, bool)>>,
}

#[async_trait]
impl Factory for SelectedReadyFactory {
    async fn create(&self, _: std::path::PathBuf) -> Result<SessionAgent> {
        self.startup_builds.fetch_add(1, Ordering::SeqCst);
        self.provider(None)?.ready()?;
        anyhow::bail!("startup account must not construct a saved conversation")
    }

    async fn create_for_resume(
        &self,
        cwd: std::path::PathBuf,
        meta: &bruh_core::session::Meta,
        fork: bool,
    ) -> Result<SessionAgent> {
        self.resumes.lock().unwrap().push((meta.clone(), fork));
        let provider = self.provider(Some(&meta.provider))?;
        provider.ready()?;
        assert_eq!(meta.cwd, cwd.display().to_string());
        let mut agent = Agent::new(provider, bruh_core::Registry::new(), ToolCtx { cwd });
        agent.switch_model(meta.model.clone())?;
        self.selected_builds.fetch_add(1, Ordering::SeqCst);
        Ok(SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }

    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        let startup = ProviderId::default_instance("unconfigured");
        let id = id.unwrap_or(&startup);
        anyhow::ensure!(
            !self.missing_saved || *id != ProviderId::new("mock", "work"),
            "Unknown saved provider instance"
        );
        self.base.provider(Some(id))
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        self.base.providers()
    }
}

fn resume_fixture(
    missing_saved: bool,
) -> (tempfile::TempDir, Arc<Server>, Arc<SelectedReadyFactory>) {
    let (dir, base, _, factory) =
        fixture_with_factory(json!([{"text":"saved account reply"}]), false, None);
    let options = Options::new(
        base.options.listen,
        base.options.cwd.clone(),
        base.options.directory.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let factory = Arc::new(SelectedReadyFactory {
        base: factory,
        missing_saved,
        startup_builds: AtomicUsize::new(0),
        selected_builds: AtomicUsize::new(0),
        resumes: Mutex::new(Vec::new()),
    });
    let server = Server::new(factory.clone(), base.store.clone(), options);
    (dir, server, factory)
}

fn saved_journal(server: &Arc<Server>, id: &str, provider: ProviderId) -> std::path::PathBuf {
    let path = server.path(id).unwrap();
    let mut writer = server
        .store
        .create(
            &path,
            &bruh_core::session::Meta {
                provider,
                model: "mock-1".into(),
                cwd: server.options.cwd.display().to_string(),
            },
        )
        .unwrap();
    writer.append(&Item::user("saved prompt")).unwrap();
    writer.append(&Item::assistant("saved answer")).unwrap();
    drop(writer);
    path
}

struct PreflightProvider {
    ready: bool,
    checks: Arc<AtomicUsize>,
}

#[async_trait]
impl Provider for PreflightProvider {
    fn name(&self) -> &str {
        "preflight"
    }

    fn default_model(&self) -> &str {
        "saved-model"
    }

    fn ready(&self) -> Result<()> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(self.ready, "Saved provider is unavailable");
        Ok(())
    }

    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        panic!("resume preflight must not generate")
    }
}

/// Deliberately inherits Factory::create_for_resume: construction only records
/// which fresh-resource path was admitted, without its own readiness checks.
struct DefaultResumeFactory {
    providers: bruh_core::provider::Providers,
    checks: std::collections::HashMap<ProviderId, Arc<AtomicUsize>>,
    lookups: Mutex<Vec<Option<ProviderId>>>,
    constructions: Mutex<Vec<(std::path::PathBuf, bool)>>,
}

impl DefaultResumeFactory {
    fn new() -> Self {
        let mut providers = bruh_core::provider::Providers::new();
        let mut checks = std::collections::HashMap::new();
        for (name, ready) in [
            ("startup", false),
            ("ready-saved", true),
            ("unready-saved", false),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(bruh_core::provider::Instance::new(
                name.into(),
                Arc::new(PreflightProvider {
                    ready,
                    checks: count.clone(),
                }),
            ));
            checks.insert(provider.id(), count);
            providers.register(provider);
        }
        Self {
            providers,
            checks,
            lookups: Mutex::new(Vec::new()),
            constructions: Mutex::new(Vec::new()),
        }
    }

    fn construct(&self, cwd: std::path::PathBuf, fork: bool) -> SessionAgent {
        self.constructions.lock().unwrap().push((cwd.clone(), fork));
        // The caller defensively restores the saved selection afterward. This
        // startup leaf remains unready and must never be preflighted here.
        let startup = self
            .providers
            .get(&ProviderId::new("preflight", "startup"))
            .unwrap()
            .clone();
        SessionAgent {
            agent: Agent::new(startup, bruh_core::Registry::new(), ToolCtx { cwd }),
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        }
    }
}

#[async_trait]
impl Factory for DefaultResumeFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        Ok(self.construct(cwd, false))
    }

    async fn create_for_fork(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        Ok(self.construct(cwd, true))
    }

    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        self.lookups.lock().unwrap().push(id.cloned());
        let startup = ProviderId::new("preflight", "startup");
        self.providers
            .get(id.unwrap_or(&startup))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown saved provider instance"))
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        self.providers
            .names()
            .into_iter()
            .map(|id| ProviderChoice {
                id: id.clone(),
                available: true,
            })
            .collect()
    }
}

#[tokio::test]
async fn default_resume_preflights_exact_saved_pair_before_either_construction_path() {
    let dir = tempfile::tempdir().unwrap();
    for fork in [false, true] {
        for name in ["missing-saved", "unready-saved", "ready-saved"] {
            let factory = DefaultResumeFactory::new();
            let saved = ProviderId::new("preflight", name);
            let meta = bruh_core::session::Meta {
                provider: saved.clone(),
                model: "saved-model".into(),
                cwd: dir.path().display().to_string(),
            };
            let result = factory
                .create_for_resume(dir.path().into(), &meta, fork)
                .await;
            if name == "ready-saved" {
                result.unwrap().close().await;
                assert_eq!(
                    *factory.constructions.lock().unwrap(),
                    [(dir.path().to_path_buf(), fork)]
                );
            } else {
                let error = result
                    .err()
                    .expect("missing/unready saved provider must fail preflight");
                let expected = if name == "missing-saved" {
                    "Unknown saved provider instance"
                } else {
                    "Saved provider is unavailable"
                };
                assert!(
                    error.to_string().contains(expected),
                    "{name}, fork={fork}: {error:#}"
                );
                assert!(
                    factory.constructions.lock().unwrap().is_empty(),
                    "{name}, fork={fork}"
                );
            }
            assert_eq!(
                *factory.lookups.lock().unwrap(),
                [Some(saved.clone())],
                "{name}, fork={fork}"
            );
            for (id, checks) in &factory.checks {
                assert_eq!(
                    checks.load(Ordering::SeqCst),
                    usize::from(*id == saved),
                    "saved={name}, fork={fork}, checked={id}"
                );
            }
        }
    }
}

#[tokio::test]
async fn effective_saved_selection_is_constructed_before_unavailable_startup_for_resume_and_fork() {
    for fork in [false, true] {
        let (_dir, server, factory) = resume_fixture(false);
        assert!(factory.provider(None).unwrap().ready().is_err());
        let work = ProviderId::new("mock", "work");
        let source = "saved-selection";
        let path = saved_journal(&server, source, ProviderId::default_instance("mock"));
        std::fs::write(
            path.with_extension("settings.json"),
            serde_json::to_vec(&conversation::SavedSettings {
                provider: Some(work.clone()),
                model: "mock-2".into(),
                effort: Some("high".into()),
                native: None,
            })
            .unwrap(),
        )
        .unwrap();
        let id =
            if fork {
                ok(&server, "ForkConversation", json!({
                "sourceConversationId":source,"idempotencyKey":uuid::Uuid::new_v4().to_string()
            })).await["id"].as_str().unwrap().to_string()
            } else {
                source.to_string()
            };
        let mut tab = watch(&server, &id).await;
        let snapshot = next(&mut tab).await;
        let status = &snapshot["snapshot"]["agents"][0]["status"];
        assert_eq!(status["provider"], json!(work));
        assert_eq!(status["model"], "mock-2");
        assert_eq!(status["effort"], "high");
        let calls = factory.resumes.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.provider, work);
        assert_eq!(calls[0].0.model, "mock-2");
        assert_eq!(calls[0].0.cwd, server.options.cwd.display().to_string());
        assert_eq!(calls[0].1, fork);
        assert_eq!(factory.startup_builds.load(Ordering::SeqCst), 0);
        assert_eq!(factory.selected_builds.load(Ordering::SeqCst), 1);
        if fork {
            assert!(
                !server
                    .path(&id)
                    .unwrap()
                    .with_extension("settings.json")
                    .exists()
            );
        }
        assert_root_reply(&server, &id, &mut tab, "mock/work: saved account reply").await;
        close_tab(tab).await;
        server.close().await;
    }
}

#[tokio::test]
async fn missing_saved_instance_is_rejected_before_construction_and_releases_the_loaded_writer() {
    let (_dir, server, factory) = resume_fixture(true);
    let work = ProviderId::new("mock", "work");
    let id = "missing-instance";
    let path = saved_journal(&server, id, work.clone());
    let before = std::fs::read(&path).unwrap();
    let error = server.hub.get(&server, id).await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("Unknown saved provider instance"),
        "{error:#}"
    );
    assert!(server.hub.live(id).is_none());
    assert_eq!(factory.startup_builds.load(Ordering::SeqCst), 0);
    assert_eq!(factory.selected_builds.load(Ordering::SeqCst), 0);
    let calls = factory.resumes.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0.provider, work);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let (writer, loaded) = server.store.open_and_load(&path).unwrap();
    assert_eq!(loaded.meta.provider, work);
    drop(writer);
    server.close().await;
}
