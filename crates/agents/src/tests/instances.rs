//! Instance names survive delegation, model filtering and reopening journals.
use super::*;
use bruh_core::provider::{Instance, Providers};
use bruh_core::tool::{Done, Tool, ToolOut};
use serde_json::json;

pub(super) struct NamedInstances {
    pub(super) providers: Providers,
}

#[async_trait]
impl Factory for NamedInstances {
    async fn build(&self, build: Build) -> Result<Agent> {
        let provider = self
            .providers
            .get(&build.spec.provider)
            .context("unknown provider instance")?
            .clone();
        let mut agent = Agent::new(
            provider,
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd,
            },
        )
        .with_system(build.preamble);
        if !build.spec.model.is_empty() {
            agent = agent.with_model(build.spec.model);
        }
        agent.set_effort(build.spec.effort)?;
        agent.set_providers(self.providers.clone());
        let host = bruh_script::HarnessHost::new(self.providers.clone(), agent.inbox(), None);
        Ok(agent.with_execution_host(Arc::new(host)))
    }

    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }

    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }

    fn providers(&self) -> Option<Providers> {
        Some(self.providers.clone())
    }
}

pub(super) fn named_instances() -> Providers {
    let mut providers = Providers::new();
    for name in ["alpha", "beta"] {
        let fixture: Script = serde_json::from_value(json!({
            "model": format!("{name}-default"),
            "models": ["shared"],
            "efforts": ["low", "high"],
            "steps": []
        }))
        .unwrap();
        providers.register(Arc::new(Instance::new(
            name.into(),
            Arc::new(Mock::new(fixture)),
        )));
    }
    providers
}

#[tokio::test]
async fn same_kind_instances_survive_delegation_inheritance_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let providers = named_instances();
    let alpha = ProviderId::new("mock", "alpha");
    let beta = ProviderId::new("mock", "beta");
    let factory = Arc::new(NamedInstances {
        providers: providers.clone(),
    });
    let agents = Agents::new(factory.clone(), Registry::new(), vec![], Limits::default());
    let mut root = Agent::new(
        providers.get(&alpha).unwrap().clone(),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_model("shared");
    root.set_effort(Some("high".into())).unwrap();
    agents.attach_root(root.inbox(), Some(&journal));

    let inherited = agents
        .create(ROOT, create_request("inherited"))
        .await
        .unwrap();
    assert_eq!(inherited.provider, alpha);
    assert_eq!(inherited.model, "shared");
    assert_eq!(
        agents
            .caller("inherited")
            .settings()
            .unwrap()
            .effort
            .as_deref(),
        Some("high")
    );

    let mut request = create_request("alternate");
    request.provider = Some(beta.clone());
    let alternate = agents.create(ROOT, request).await.unwrap();
    assert_eq!(alternate.provider, beta);
    assert_eq!(alternate.model, "beta-default");
    assert_eq!(agents.caller("alternate").settings().unwrap().effort, None);
    let grandchild = agents
        .create("alternate", create_request("grandchild"))
        .await
        .unwrap();
    assert_eq!(grandchild.provider, beta);
    assert_eq!(grandchild.model, "beta-default");

    let listing = agents.models(ROOT, None).await.unwrap();
    assert!(listing.contains("mock/alpha: ready"), "{listing}");
    assert!(listing.contains("mock/beta: ready"), "{listing}");
    assert_eq!(listing.matches(" · yours").count(), 1, "{listing}");
    let filtered = agents.models(ROOT, Some(&beta)).await.unwrap();
    assert!(filtered.contains("mock/beta: ready"), "{filtered}");
    assert!(!filtered.contains("mock/alpha: ready"), "{filtered}");
    assert!(!filtered.contains(" · yours"), "{filtered}");

    let manifest = read_manifest(&agents_dir(&journal)).unwrap();
    for spec in &manifest {
        let expected = if spec.name == "inherited" {
            &alpha
        } else {
            &beta
        };
        assert_eq!(&spec.provider, expected);
        let loaded = bruh_session_store::load(spec.journal.as_ref().unwrap()).unwrap();
        assert_eq!(&loaded.meta.provider, expected);
        assert_eq!(
            serde_json::to_value(spec).unwrap()["provider"],
            json!({"type":"mock","name":expected.name})
        );
    }
    let mut bare = serde_json::to_value(&manifest[0]).unwrap();
    bare["provider"] = json!("mock/alpha");
    assert!(serde_json::from_value::<Spec>(bare).is_err());
    agents.shutdown(bruh_core::process::GRACE).await;

    let restored = Agents::new(factory, Registry::new(), vec![], Limits::default());
    restored.attach_root(root.inbox(), Some(&journal));
    let (names, failed) = restored.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(names, ["inherited", "alternate", "grandchild"]);
    assert_eq!(restored.entry("inherited").unwrap().provider, alpha);
    assert_eq!(restored.entry("alternate").unwrap().provider, beta);
    assert_eq!(
        restored.caller("grandchild").settings().unwrap().provider,
        beta
    );
    restored.shutdown(bruh_core::process::GRACE).await;
}

fn done(out: ToolOut) -> Done {
    match out {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(_) => panic!("agent operation unexpectedly deferred"),
    }
}

#[tokio::test]
async fn agent_tools_require_structured_provider_pairs() {
    let base = Registry::new();
    let s = session_with_registry(script(json!([])), base.clone());
    let native = s.agents.tool(ROOT);
    let snapshot = base.snapshot();
    let spawn = snapshot.get("agents.spawn").unwrap();
    let models = snapshot.get("agents.models").unwrap();
    let ctx = ToolCtx {
        cwd: s._dir.path().into(),
    };
    for provider in [json!("mock"), json!("mock/default"), json!({"type":"mock"})] {
        assert!(
            done(
                native
                    .run(json!({"action":"models","provider":provider}), &ctx)
                    .await
            )
            .is_error
        );
        assert!(done(models.run(json!({"provider":provider}), &ctx).await).is_error);
        assert!(
            done(
                spawn
                    .run(json!({"name":"invalid","provider":provider}), &ctx)
                    .await
            )
            .is_error
        );
    }
    assert!(s.agents.entries().is_empty());
    let result = done(
        models
            .run(json!({"provider":{"type":"mock","name":"default"}}), &ctx)
            .await,
    );
    assert!(!result.is_error, "{}", result.text);
    assert!(
        result.text.contains("mock/default: ready"),
        "{}",
        result.text
    );
}
