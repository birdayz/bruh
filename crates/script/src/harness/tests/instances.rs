use super::*;
use bruh_core::{
    Agent,
    provider::Instance,
    tool::{Registry, ToolCtx},
};

#[derive(Debug, Default, PartialEq, Eq)]
struct Queries {
    models: usize,
    efforts: BTreeMap<String, usize>,
}

struct Account {
    exclusive_model: &'static str,
    levels: [&'static str; 2],
    default_effort: &'static str,
    queries: Mutex<Queries>,
}

impl Account {
    fn assert_queries(&self, models: usize, efforts: &[(&str, usize)]) {
        let observed = std::mem::take(&mut *self.queries.lock().unwrap());
        assert_eq!(
            observed,
            Queries {
                models,
                efforts: efforts
                    .iter()
                    .map(|(model, count)| ((*model).into(), *count))
                    .collect(),
            },
            "wrong account-local queries for {}",
            self.exclusive_model
        );
    }
}

#[async_trait]
impl Provider for Account {
    fn name(&self) -> &str {
        "fake"
    }

    fn default_model(&self) -> &str {
        "shared"
    }

    async fn models(&self) -> Vec<String> {
        self.queries.lock().unwrap().models += 1;
        vec!["shared".into(), self.exclusive_model.into()]
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        *self
            .queries
            .lock()
            .unwrap()
            .efforts
            .entry(model.into())
            .or_default() += 1;
        EffortOptions {
            levels: self.levels.iter().map(|level| (*level).into()).collect(),
            default: Some(self.default_effort.into()),
        }
    }

    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        panic!("catalog and selection must never infer")
    }
}

struct Fixture {
    host: Arc<HarnessHost>,
    alpha: Arc<Account>,
    beta: Arc<Account>,
}

fn fixture() -> Fixture {
    let alpha = Arc::new(Account {
        exclusive_model: "alpha-only",
        levels: ["alpha-low", "alpha-high"],
        default_effort: "alpha-low",
        queries: Mutex::default(),
    });
    let beta = Arc::new(Account {
        exclusive_model: "beta-only",
        levels: ["beta-low", "beta-high"],
        default_effort: "beta-high",
        queries: Mutex::default(),
    });
    let alpha_instance: Arc<dyn Provider> = Arc::new(Instance::new("alpha".into(), alpha.clone()));
    let beta_instance: Arc<dyn Provider> = Arc::new(Instance::new("beta".into(), beta.clone()));
    let caller = Agent::new(
        alpha_instance.clone(),
        Registry::new(),
        ToolCtx { cwd: "/tmp".into() },
    );
    let mut providers = Providers::new();
    providers.register(alpha_instance).register(beta_instance);
    Fixture {
        host: Arc::new(HarnessHost::new(providers, caller.inbox(), None)),
        alpha,
        beta,
    }
}

#[tokio::test]
async fn filtered_catalogs_query_only_the_requested_noncaller_instance() {
    let f = fixture();
    assert_eq!(
        f.host.inbox.snapshot().settings.unwrap().provider,
        ProviderId::new("fake", "alpha")
    );
    let beta = json!({"type": "fake", "name": "beta"});
    let listed = f
        .host
        .call("models.list", json!({"provider": beta}))
        .await
        .unwrap();
    assert_eq!(
        listed,
        json!({
            "models": [
                {"provider": beta, "model": "shared", "efforts": ["beta-low", "beta-high"], "default_effort": "beta-high"},
                {"provider": beta, "model": "beta-only", "efforts": ["beta-low", "beta-high"], "default_effort": "beta-high"},
            ],
            "next_offset": null,
        })
    );
    f.alpha.assert_queries(0, &[]);
    f.beta.assert_queries(1, &[("shared", 1), ("beta-only", 1)]);

    let searched = f
        .host
        .call(
            "models.search",
            json!({"provider": beta, "query": "SHARED"}),
        )
        .await
        .unwrap();
    assert_eq!(
        searched,
        json!({
            "models": [
                {"provider": beta, "model": "shared", "efforts": ["beta-low", "beta-high"], "default_effort": "beta-high"},
            ],
            "next_offset": null,
        })
    );
    f.alpha.assert_queries(0, &[]);
    f.beta.assert_queries(1, &[("shared", 1)]);

    let sibling_only = f
        .host
        .call(
            "models.search",
            json!({"provider": beta, "query": "alpha-only"}),
        )
        .await
        .unwrap();
    assert_eq!(sibling_only, json!({"models": [], "next_offset": null}));
    f.alpha.assert_queries(0, &[]);
    f.beta.assert_queries(1, &[]);
    assert!(f.host.inbox.snapshot().actions.is_empty());
}

#[tokio::test]
async fn selection_validates_only_the_noncaller_instance_and_never_queues_sibling_values() {
    let f = fixture();
    let beta = json!({"type": "fake", "name": "beta"});
    let error = f
        .host
        .call(
            "models.select",
            json!({"provider": beta, "model": "alpha-only", "effort": "beta-high"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error, "unknown model for provider");
    assert!(f.host.inbox.snapshot().actions.is_empty());
    f.alpha.assert_queries(0, &[]);
    f.beta.assert_queries(1, &[]);

    let error = f
        .host
        .call(
            "models.select",
            json!({"provider": beta, "model": "shared", "effort": "alpha-high"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error, "unsupported effort");
    assert!(f.host.inbox.snapshot().actions.is_empty());
    f.alpha.assert_queries(0, &[]);
    f.beta.assert_queries(1, &[("shared", 1)]);

    let execution = crate::execute(
        "return await models.select({provider:{type:'fake',name:'beta'},model:'beta-only',effort:'beta-high'});",
        f.host.clone(),
        crate::Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(execution.value["status"], "queued");
    assert_eq!(execution.value["applies"], "next_turn");
    let snapshot = f.host.inbox.snapshot();
    assert_eq!(snapshot.actions.len(), 1);
    assert_eq!(
        snapshot.actions[0].action,
        Action::Select {
            provider: ProviderId::new("fake", "beta"),
            model: "beta-only".into(),
            effort: Some("beta-high".into()),
        }
    );
    assert_eq!(
        snapshot.settings.unwrap().provider,
        ProviderId::new("fake", "alpha"),
        "queuing a selection changed the caller's effective provider"
    );
    f.alpha.assert_queries(0, &[]);
    f.beta.assert_queries(1, &[("beta-only", 1)]);
}
