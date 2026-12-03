//! Real tool dispatch and successful live selection keep the selected account.
use super::instances::NamedInstances;
use super::*;
use bruh_core::action::{Action, Settings};
use bruh_core::event::EventTx;
use bruh_core::provider::{EffortOptions, Instance, Provider, Providers, Request, Response};
use bruh_core::tool::{Tool, ToolOut};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    agent: String,
    model: String,
    effort: Option<String>,
}

struct Recording {
    leaf: Mock,
    seen: Mutex<Vec<Seen>>,
    stale_event: Mutex<Option<Settings>>,
}

#[async_trait]
impl Provider for Recording {
    fn name(&self) -> &str {
        "mock"
    }

    fn default_model(&self) -> &str {
        self.leaf.default_model()
    }

    async fn models(&self) -> Vec<String> {
        self.leaf.models().await
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.leaf.effort_options(model).await
    }

    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        let agent = request
            .system
            .split_once("You are the agent `")
            .and_then(|(_, rest)| rest.split_once('`'))
            .map_or(ROOT, |(agent, _)| agent);
        self.seen.lock().unwrap().push(Seen {
            agent: agent.into(),
            model: request.model.into(),
            effort: request.effort.map(str::to_owned),
        });
        // A delayed turn notification is not an authoritative selection. This
        // deliberately stale payload must never roll the manifest back.
        if let Some(settings) = self.stale_event.lock().unwrap().clone() {
            let _ = tx.send(Event::SettingsChanged(settings));
        }
        self.leaf.stream(request, tx).await
    }
}

fn providers(alpha_steps: Value, beta_steps: Value) -> (Providers, Arc<Recording>, Arc<Recording>) {
    let leaf = |name: &str, steps| {
        Arc::new(Recording {
            leaf: Mock::new(
                serde_json::from_value(json!({
                    "model": format!("{name}-default"),
                    "models": ["shared"],
                    "efforts": ["low", "high"],
                    "steps": steps,
                }))
                .unwrap(),
            ),
            seen: Mutex::new(Vec::new()),
            stale_event: Mutex::new(None),
        })
    };
    let alpha = leaf("alpha", alpha_steps);
    let beta = leaf("beta", beta_steps);
    let mut providers = Providers::new();
    providers.register(Arc::new(Instance::new("alpha".into(), alpha.clone())));
    providers.register(Arc::new(Instance::new("beta".into(), beta.clone())));
    (providers, alpha, beta)
}

fn script_call(id: &str, source: &str) -> Value {
    json!({"id":id,"name":"script","args":json!({"source":source}).to_string()})
}

fn session_on(providers: Providers, native: bool) -> Session {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("root.jsonl");
    let base = Registry::new();
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    base.register(script.clone(), script.definition()).unwrap();
    let agents = Agents::new(
        Arc::new(NamedInstances {
            providers: providers.clone(),
        }),
        base.clone(),
        vec![],
        Limits::default(),
    );
    if native {
        let tool = Arc::new(agents.tool(ROOT));
        base.register(tool.clone(), tool.definition()).unwrap();
    }
    agents.register_tools(&base, ROOT).unwrap();
    let mut root = Agent::new(
        providers
            .get(&ProviderId::new("mock", "alpha"))
            .unwrap()
            .clone(),
        base,
        ToolCtx {
            cwd: dir.path().into(),
        },
    );
    root.set_providers(providers.clone());
    let host = bruh_script::HarnessHost::new(providers, root.inbox(), None);
    root = root.with_execution_host(Arc::new(host));
    agents.attach_root(root.inbox(), Some(&journal));
    Session {
        agents,
        root,
        _dir: dir,
        journal,
    }
}

fn saved(s: &Session, name: &str) -> Spec {
    read_manifest(&agents_dir(&s.journal))
        .unwrap()
        .into_iter()
        .find(|spec| spec.name == name)
        .unwrap()
}

fn assert_beta(spec: &Spec, model: &str, effort: Option<&str>) {
    assert_eq!(spec.provider, ProviderId::new("mock", "beta"));
    assert_eq!(spec.model, model);
    assert_eq!(spec.effort.as_deref(), effort);
    assert_eq!(
        serde_json::to_value(spec).unwrap()["provider"],
        json!({"type":"mock","name":"beta"})
    );
}

#[tokio::test]
async fn native_create_routes_an_explicit_noncaller_instance_and_persists_it() {
    let create = json!({"action":"create","name":"worker","provider":{"type":"mock","name":"beta"},"model":"shared","effort":"high"});
    let (providers, alpha, beta) = providers(
        json!([
            {"calls":[{"id":"native-create","name":"agents","args":create.to_string()}]},
            {"text":"created on beta"},
        ]),
        json!([{"agent":"worker","text":"beta native leaf answered"}]),
    );
    let mut s = session_on(providers, true);
    s.root
        .run(
            "delegate through native create",
            &bruh_core::event::channel().0,
        )
        .await
        .unwrap();
    let result = results(&s.root);
    assert!(!result[0].1, "{result:?}");
    assert!(result[0].0.contains("mock/beta/shared"), "{result:?}");
    let entry = s.agents.entry("worker").unwrap();
    assert_eq!(entry.provider, ProviderId::new("mock", "beta"));
    assert_eq!(entry.effort.as_deref(), Some("high"));
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
    let journal = entry.journal.unwrap();
    assert_eq!(
        bruh_session_store::load(&journal).unwrap().meta.provider,
        ProviderId::new("mock", "beta")
    );
    assert_eq!(
        s.agents
            .ask(ROOT, "worker", "prove the request reaches beta")
            .unwrap()
            .await
            .unwrap(),
        "beta native leaf answered"
    );
    idle(&s.agents).await;
    assert!(
        alpha
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.agent == ROOT)
    );
    assert_eq!(
        *beta.seen.lock().unwrap(),
        [Seen {
            agent: "worker".into(),
            model: "shared".into(),
            effort: Some("high".into())
        }]
    );
}

#[tokio::test]
async fn script_spawn_routes_an_explicit_noncaller_instance_and_persists_it() {
    let (providers, alpha, beta) = providers(
        json!([
            {"calls":[script_call("script-spawn", "return await agents.spawn({name:'worker',provider:{type:'mock',name:'beta'},model:'shared',effort:'high',wait:true,task:'prove the beta leaf runs'});")]},
            {"text":"script beta verified"},
        ]),
        json!([{"agent":"worker","text":"beta script leaf answered"}]),
    );
    let mut s = session_on(providers, false);
    s.root
        .run(
            "delegate through script spawn",
            &bruh_core::event::channel().0,
        )
        .await
        .unwrap();
    idle(&s.agents).await;
    let result = results(&s.root);
    assert!(!result[0].1, "{result:?}");
    assert!(
        result[0].0.contains("beta script leaf answered"),
        "{result:?}"
    );
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
    let entry = s.agents.entry("worker").unwrap();
    assert_eq!(entry.provider, ProviderId::new("mock", "beta"));
    assert_eq!(entry.effort.as_deref(), Some("high"));
    assert_eq!(
        bruh_session_store::load(entry.journal.as_ref().unwrap())
            .unwrap()
            .meta
            .provider,
        ProviderId::new("mock", "beta")
    );
    assert!(
        alpha
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.agent == ROOT)
    );
    assert_eq!(
        *beta.seen.lock().unwrap(),
        [Seen {
            agent: "worker".into(),
            model: "shared".into(),
            effort: Some("high".into())
        }]
    );
}

#[tokio::test]
async fn live_selection_survives_listing_delegation_reattach_and_restart() {
    let (providers, alpha, beta) = providers(
        json!([
            {"agent":"worker","calls":[script_call("select-beta", "return await models.select({provider:{type:'mock',name:'beta'},model:'shared',effort:'high'});")]},
            {"agent":"worker","text":"beta selected for the next idle boundary"},
        ]),
        json!([
            {"agent":"worker","text":"beta after selection"},
            {"agent":"grandchild","text":"beta inherited by grandchild"},
            {"agent":"worker","text":"beta after reattach"},
            {"agent":"worker","text":"beta after restart"},
        ]),
    );
    let s = session_on(providers.clone(), false);
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    assert_eq!(
        s.agents.entry("worker").unwrap().provider,
        ProviderId::new("mock", "alpha")
    );
    s.agents
        .ask(ROOT, "worker", "switch to beta")
        .unwrap()
        .await
        .unwrap();
    idle(&s.agents).await;
    let selected = s.agents.entry("worker").unwrap();
    assert_eq!(selected.provider, ProviderId::new("mock", "beta"));
    assert_eq!(selected.model, "shared");
    assert_eq!(selected.effort.as_deref(), Some("high"));
    // Check before a subsequent create or lifecycle flush can hide a missing
    // save on SettingsChanged. The journal header intentionally remains alpha.
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
    assert_eq!(
        bruh_session_store::load(selected.journal.as_ref().unwrap())
            .unwrap()
            .meta
            .provider,
        ProviderId::new("mock", "alpha")
    );
    let ToolOut::Done(listed) = s
        .agents
        .tool(ROOT)
        .run(
            json!({"action":"list"}),
            &ToolCtx {
                cwd: s._dir.path().into(),
            },
        )
        .await
    else {
        panic!("list deferred")
    };
    assert!(listed.text.contains("mock/beta/shared"), "{}", listed.text);
    assert!(
        s.agents
            .entries()
            .iter()
            .all(|entry| entry.provider == ProviderId::new("mock", "beta"))
    );

    *beta.stale_event.lock().unwrap() = Some(Settings {
        provider: ProviderId::new("mock", "alpha"),
        model: "alpha-default".into(),
        effort: None,
    });
    assert_eq!(
        s.agents
            .ask(ROOT, "worker", "use the selected leaf")
            .unwrap()
            .await
            .unwrap(),
        "beta after selection"
    );
    idle(&s.agents).await;
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
    let grandchild = s
        .agents
        .caller("worker")
        .create(create_request("grandchild"))
        .await
        .unwrap();
    assert_eq!(grandchild.provider, ProviderId::new("mock", "beta"));
    assert_eq!(grandchild.model, "shared");
    assert_eq!(grandchild.effort.as_deref(), Some("high"));
    assert_eq!(
        s.agents
            .ask(ROOT, "grandchild", "prove inheritance")
            .unwrap()
            .await
            .unwrap(),
        "beta inherited by grandchild"
    );
    idle(&s.agents).await;
    assert_beta(&saved(&s, "grandchild"), "shared", Some("high"));
    let inbox = inbox_of(&s.agents.shared.table.lock().unwrap(), "worker").unwrap();
    inbox.push_action(Action::Select {
        provider: ProviderId::new("mock", "missing"),
        model: "shared".into(),
        effort: None,
    });
    assert_eq!(
        s.agents.entry("worker").unwrap().provider,
        ProviderId::new("mock", "beta")
    );
    idle(&s.agents).await;
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));

    let drivers: Vec<_> = s
        .agents
        .shared
        .table
        .lock()
        .unwrap()
        .slots
        .iter()
        .filter_map(|slot| slot.driver.as_ref().map(|driver| driver.0.abort_handle()))
        .collect();
    s.agents.attach_root(Inbox::new(), None);
    tokio::time::timeout(Duration::from_secs(5), async {
        while drivers.iter().any(|driver| !driver.is_finished()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
    s.agents.attach_root(s.root.inbox(), Some(&s.journal));
    let (restored, failed) = s.agents.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["worker", "grandchild"]);
    assert_eq!(
        s.agents
            .ask(ROOT, "worker", "after reattach")
            .unwrap()
            .await
            .unwrap(),
        "beta after reattach"
    );
    idle(&s.agents).await;
    s.agents.shutdown(bruh_core::process::GRACE).await;

    let base = Registry::new();
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    base.register(script.clone(), script.definition()).unwrap();
    let restarted = Agents::new(
        Arc::new(NamedInstances { providers }),
        base,
        vec![],
        Limits::default(),
    );
    restarted.attach_root(s.root.inbox(), Some(&s.journal));
    let (restored, failed) = restarted.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["worker", "grandchild"]);
    for entry in restarted.entries() {
        assert_eq!(entry.provider, ProviderId::new("mock", "beta"));
        assert_eq!(entry.model, "shared");
        assert_eq!(entry.effort.as_deref(), Some("high"));
    }
    assert_eq!(
        restarted
            .ask(ROOT, "worker", "after restart")
            .unwrap()
            .await
            .unwrap(),
        "beta after restart"
    );
    idle(&restarted).await;
    assert_eq!(alpha.seen.lock().unwrap().len(), 2);
    let seen = beta.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 4);
    assert!(
        seen.iter()
            .all(|request| request.model == "shared" && request.effort.as_deref() == Some("high")),
        "{seen:?}"
    );
    restarted.shutdown(bruh_core::process::GRACE).await;
}

#[tokio::test]
async fn unavailable_saved_instance_is_neither_replaced_nor_erased_on_close() {
    let (providers, alpha, beta) = providers(json!([]), json!([]));
    let s = session_on(providers.clone(), false);
    let mut request = create_request("worker");
    request.provider = Some(ProviderId::new("mock", "beta"));
    request.model = Some("shared".into());
    request.effort = Some("high".into());
    s.agents.create(ROOT, request).await.unwrap();
    s.agents.shutdown(bruh_core::process::GRACE).await;

    let mut missing = Providers::new();
    missing.register(
        providers
            .get(&ProviderId::new("mock", "alpha"))
            .unwrap()
            .clone(),
    );
    let reopened = Agents::new(
        Arc::new(NamedInstances { providers: missing }),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    reopened.attach_root(s.root.inbox(), Some(&s.journal));
    let (restored, failed) = reopened.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0].contains("unknown provider instance"),
        "{failed:?}"
    );
    assert!(reopened.entries().is_empty());
    assert!(
        reopened
            .create(ROOT, create_request("worker"))
            .await
            .is_err()
    );
    reopened.shutdown(bruh_core::process::GRACE).await;
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));

    // Even a factory that ignores the request cannot restore on alpha.
    let wrong = Agents::new(
        Arc::new(Fixture {
            provider: providers
                .get(&ProviderId::new("mock", "alpha"))
                .unwrap()
                .clone(),
        }),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    wrong.attach_root(s.root.inbox(), Some(&s.journal));
    let (restored, failed) = wrong.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0].contains("saved provider `mock/beta` is unavailable"),
        "{failed:?}"
    );
    wrong.shutdown(bruh_core::process::GRACE).await;
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
    assert!(alpha.seen.lock().unwrap().is_empty());
    assert!(beta.seen.lock().unwrap().is_empty());

    // Attaching and closing before restore must not replace the old manifest
    // with an empty table either.
    let unopened = Agents::new(
        Arc::new(NamedInstances { providers }),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    unopened.attach_root(s.root.inbox(), Some(&s.journal));
    unopened.shutdown(bruh_core::process::GRACE).await;
    assert_beta(&saved(&s, "worker"), "shared", Some("high"));
}
