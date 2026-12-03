//! Provider instance identity survives browser selection, caches and resume.

use super::*;

#[tokio::test]
async fn same_type_instances_remain_distinct_across_selection_windows_and_resume() {
    let (_dir, server, closed) = fixture(json!([
        {"text":"account reply"}, {"text":"account reply"}
    ]));
    let default = ProviderId::default_instance("mock");
    let work = ProviderId::new("mock", "work");
    let choices = ok(&server, "ListProviders", json!({})).await;
    for id in [&default, &work] {
        assert!(
            choices["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|choice| choice["id"] == json!(id))
        );
    }
    assert_eq!(
        ok(&server, "GetModelInfo", json!({"provider":default})).await["contextWindow"],
        "128000"
    );
    assert_eq!(
        ok(&server, "GetModelInfo", json!({"provider":work})).await["contextWindow"],
        "256000"
    );

    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    assert_eq!(
        next(&mut tab).await["snapshot"]["agents"][0]["status"]["provider"],
        json!(default)
    );
    assert_root_reply(&server, &id, &mut tab, "account reply").await;

    // The model is unchanged between instances: its context-window entry must
    // not leak from one configured account into another.
    for (provider, window) in [(&work, "256000"), (&default, "128000"), (&work, "256000")] {
        ok(
            &server,
            "Configure",
            json!({
                "conversationId":id, "provider":provider, "model":"mock-2", "effort":"high"
            }),
        )
        .await;
        until(&mut tab, |event| {
            let status = &event["agent"]["status"];
            status["provider"] == json!(provider)
                && status["model"] == "mock-2"
                && status["contextWindow"] == window
                && status.get("pendingActions").is_none()
        })
        .await;
        let expected = if provider == &work {
            "mock/work: account reply"
        } else {
            "account reply"
        };
        assert_root_reply(&server, &id, &mut tab, expected).await;
    }
    let saved: Value = serde_json::from_slice(
        &std::fs::read(server.path(&id).unwrap().with_extension("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["provider"], json!(work));

    close_tab(tab).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let mut reopened = watch(&server, &id).await;
    let snapshot = next(&mut reopened).await;
    let status = &snapshot["snapshot"]["agents"][0]["status"];
    assert_eq!(status["provider"], json!(work));
    assert_eq!(status["model"], "mock-2");
    assert_eq!(status["effort"], "high");
    context_windows(&mut reopened, &snapshot, &[("root", "256000")]).await;
    assert_root_reply(&server, &id, &mut reopened, "mock/work: account reply").await;
    server.close().await;
}

async fn child_selection(
    tab: &mut Tab,
    name: &str,
    provider: &ProviderId,
    model: &str,
    effort: Option<&str>,
    window: &str,
) {
    until(tab, |event| {
        let status = &event["agent"]["status"];
        status["name"] == name
            && status["provider"] == json!(provider)
            && status["model"] == model
            && status["effort"].as_str().unwrap_or("") == effort.unwrap_or("")
            && status["contextWindow"] == window
            && status["state"] == "AGENT_STATE_IDLE"
    })
    .await;
}

async fn child_reply(
    server: &Arc<Server>,
    id: &str,
    tab: &mut Tab,
    name: &str,
    expected: &str,
    steps: u64,
) {
    ok(
        server,
        "Send",
        json!({"conversationId":id,"agent":name,"text":"Identify this account"}),
    )
    .await;
    let (mut replied, mut idle) = (false, false);
    while !replied || !idle {
        let event = next(tab).await;
        if event["agent"]["agent"] != name {
            continue;
        }
        let message = &event["agent"]["entry"]["message"];
        if message["role"] == "ROLE_ASSISTANT" {
            assert_eq!(message["text"], expected, "{event:#?}");
            replied = true;
        }
        let status = &event["agent"]["status"];
        idle |= status["state"] == "AGENT_STATE_IDLE" && status["cost"]["steps"] == steps;
    }
}

#[tokio::test]
async fn named_child_watch_selection_windows_and_effort_survive_refresh_and_reopen() {
    let (dir, server, closed, factory) = fixture_with_factory(
        json!([
            {"text":"root baseline"},
            {"agent":"*-child","text":"child reply"},
            {"agent":"*-child","text":"child reply"}
        ]),
        true,
        None,
    );
    let default = ProviderId::default_instance("mock");
    let work = ProviderId::new("mock", "work");
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    assert_root_reply(&server, &id, &mut tab, "root baseline").await;
    let agents = server.hub.live(&id).unwrap().agents().unwrap().clone();
    for (name, provider, window, reply) in [
        ("default-child", &default, "128000", "child reply"),
        ("work-child", &work, "256000", "mock/work: child reply"),
    ] {
        let entry = agents
            .create(
                bruh_agents::ROOT,
                bruh_agents::Create {
                    name: name.into(),
                    provider: Some(provider.clone()),
                    model: Some("mock-2".into()),
                    effort: Some("high".into()),
                    cwd: dir.path().into(),
                    computer: None,
                    tools: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(&entry.provider, provider);
        assert_eq!(
            bruh_session_store::load(entry.journal.as_ref().unwrap())
                .unwrap()
                .meta
                .provider,
            *provider
        );
        child_selection(&mut tab, name, provider, "mock-2", Some("high"), window).await;
        child_reply(&server, &id, &mut tab, name, reply, 1).await;
    }

    // A successful live child selection must refresh the authoritative pair,
    // model and effort together; a later table refresh must not revive its old
    // creation-time settings.
    let inbox = factory.child_inboxes.lock().unwrap()["work-child"].clone();
    for (provider, model, effort, window, reply, steps) in [
        (&default, "mock-1", None, "128000", "child reply", 2),
        (
            &work,
            "mock-2",
            Some("high"),
            "256000",
            "mock/work: child reply",
            3,
        ),
    ] {
        inbox.push_action(bruh_core::action::Action::Select {
            provider: provider.clone(),
            model: model.into(),
            effort: effort.map(str::to_owned),
        });
        child_selection(&mut tab, "work-child", provider, model, effort, window).await;
        child_reply(&server, &id, &mut tab, "work-child", reply, steps).await;
        let entry = agents.entry("work-child").unwrap();
        assert_eq!(&entry.provider, provider);
        assert_eq!(entry.model, model);
        assert_eq!(entry.effort.as_deref(), effort);
    }
    drop(inbox);
    drop(agents);
    close_tab(tab).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);

    let mut reopened = watch(&server, &id).await;
    let snapshot = next(&mut reopened).await;
    context_windows(
        &mut reopened,
        &snapshot,
        &[("default-child", "128000"), ("work-child", "256000")],
    )
    .await;
    for (name, provider, _window, reply, steps) in [
        ("default-child", &default, "128000", "child reply", 2),
        ("work-child", &work, "256000", "mock/work: child reply", 4),
    ] {
        let row = snapshot["snapshot"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["status"]["name"] == name)
            .unwrap();
        let status = &row["status"];
        assert_eq!(status["provider"], json!(provider));
        assert_eq!(status["model"], "mock-2");
        assert_eq!(status["effort"], "high");
        assert!(
            row["transcript"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["message"]["text"] == reply)
        );
        child_reply(&server, &id, &mut reopened, name, reply, steps).await;
    }
    server.close().await;
}

#[tokio::test]
async fn browser_requests_require_structured_complete_ids_without_aliases() {
    let (_dir, server, _) = fixture(json!([]));
    let id = create(&server).await;
    for provider in [
        json!("mock"),
        json!("mock/default"),
        json!({}),
        json!({"type":"mock"}),
        json!({"name":"default"}),
        json!({"type":"mock","name":""}),
        json!({"type":"mock","name":"work/team"}),
        json!({"type":"mock","name":"work.team"}),
        json!({"type":"mock","name":"🦀"}),
        json!({"type":"alternate","name":"work"}),
    ] {
        for method in ["GetModelInfo", "GetProviderQuota", "Configure"] {
            assert_eq!(
                rpc(
                    &server,
                    method,
                    json!({
                        "conversationId":id, "provider":provider, "model":"mock-2"
                    })
                )
                .await
                .unwrap_err(),
                "invalid_argument",
                "{method}: {provider}"
            );
        }
    }
    assert_eq!(
        rpc(
            &server,
            "Configure",
            json!({"conversationId":id,"model":"mock-2"})
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    server.close().await;
}

struct RegisteredFactory(bruh_core::provider::Providers);

#[async_trait]
impl Factory for RegisteredFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        let mut agent = Agent::new(
            self.provider(None)?,
            bruh_core::Registry::new(),
            ToolCtx { cwd },
        );
        agent.set_providers(self.0.clone());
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
        self.0
            .get(id.unwrap_or(&ProviderId::default_instance("mock")))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown provider"))
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        self.0
            .names()
            .into_iter()
            .map(|id| ProviderChoice {
                id: id.clone(),
                available: true,
            })
            .collect()
    }
}

struct CatalogProvider(String);

#[async_trait]
impl Provider for CatalogProvider {
    fn name(&self) -> &str {
        &self.0
    }

    fn default_model(&self) -> &str {
        "catalog-model"
    }

    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        panic!("provider identity requests must not generate")
    }
}

#[tokio::test]
async fn long_provider_components_remain_usable_for_catalog_selection_and_quota() {
    let ids = [
        ProviderId::new("catalog", "n".repeat(129)),
        ProviderId::new("k".repeat(129), "n".repeat(257)),
    ];
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(Arc::new(Mock::new(
        serde_json::from_value(json!({"steps":[]})).unwrap(),
    )));
    for id in &ids {
        id.validate().unwrap();
        providers.register(Arc::new(bruh_core::provider::Instance::new(
            id.name.clone(),
            Arc::new(CatalogProvider(id.kind.clone())),
        )));
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(Arc::new(RegisteredFactory(providers)), store, options);
    let conversation = create(&server).await;
    let mut tab = watch(&server, &conversation).await;
    next(&mut tab).await;
    let choices = ok(&server, "ListProviders", json!({})).await;
    for id in &ids {
        assert!(
            choices["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|choice| choice["id"] == json!(id))
        );
        let info = ok(&server, "GetModelInfo", json!({"provider":id})).await;
        assert_eq!(info["models"], json!(["catalog-model"]));
        assert_eq!(
            ok(&server, "GetProviderQuota", json!({"provider":id})).await,
            json!({"report":{"status":"QUOTA_STATUS_UNSUPPORTED"}})
        );
        ok(
            &server,
            "Configure",
            json!({
                "conversationId":conversation, "provider":id, "model":"catalog-model"
            }),
        )
        .await;
        until(&mut tab, |event| {
            let status = &event["agent"]["status"];
            status["provider"] == json!(id)
                && status["model"] == "catalog-model"
                && status.get("pendingActions").is_none()
        })
        .await;
    }
    server.close().await;
}

#[test]
fn saved_settings_reject_flat_provider_strings() {
    let settings = json!({"provider":{"type":"mock","name":"work"},"model":"mock-2","effort":null});
    let parsed: conversation::SavedSettings = serde_json::from_value(settings.clone()).unwrap();
    assert_eq!(parsed.provider, Some(ProviderId::new("mock", "work")));
    assert_eq!(serde_json::to_value(parsed).unwrap(), settings);
    for provider in [json!("mock"), json!("mock/work")] {
        assert!(
            serde_json::from_value::<conversation::SavedSettings>(json!({
                "provider":provider,"model":"mock-2","effort":null
            }))
            .is_err()
        );
    }
}
