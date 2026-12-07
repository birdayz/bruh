use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

fn metadata(effort: Option<&str>) -> bruh_session_store::ForkMetadata {
    bruh_session_store::ForkMetadata {
        version: 1,
        destination: "/saved/fork.jsonl".into(),
        created_at_ms: 0,
        meta: bruh_core::session::Meta {
            provider: bruh_core::provider::ProviderId::new("captured-provider", "account-2"),
            model: "captured-model".into(),
            cwd: "/captured/project".into(),
        },
        provenance: bruh_session_store::ForkProvenance {
            source_id: "memory:source".into(),
            source_agent: None,
            source_incarnation: "source".into(),
            source_generation: 4,
            source_publication: 7,
            record_count: 2,
            request_id: None,
            effort: effort.map(str::to_owned),
        },
    }
}

#[test]
fn fork_startup_defaults_override_global_selection_but_not_explicit_cli_flags() {
    let mut global = web_browser_opts(crate::Command::Web);
    global.provider = bruh_core::provider::ProviderId::new("captured-provider", "account-1");
    global.model = Some("global-model".into());
    global.effort = Some("global-effort".into());
    let mut restored = global.clone();
    crate::forks::restore_startup(&mut restored, &metadata(Some("high")));
    assert_eq!(
        restored.provider,
        bruh_core::provider::ProviderId::new("captured-provider", "account-2")
    );
    assert_eq!(restored.model.as_deref(), Some("captured-model"));
    assert_eq!(restored.effort.as_deref(), Some("high"));
    crate::forks::restore_startup(&mut restored, &metadata(None));
    assert_eq!(
        restored.effort, None,
        "global effort must not leak into a fork"
    );

    let mut explicit = global.clone();
    explicit.effort_explicit = true;
    crate::forks::restore_startup(&mut explicit, &metadata(Some("high")));
    assert_eq!(explicit.model.as_deref(), Some("captured-model"));
    assert_eq!(explicit.effort.as_deref(), Some("global-effort"));

    let mut explicit = global.clone();
    explicit.model_explicit = true;
    crate::forks::restore_startup(&mut explicit, &metadata(Some("high")));
    assert_eq!(
        explicit.provider,
        bruh_core::provider::ProviderId::new("captured-provider", "account-2")
    );
    assert_eq!(explicit.model.as_deref(), Some("global-model"));
    assert_eq!(explicit.effort.as_deref(), Some("global-effort"));

    global.provider_explicit = true;
    crate::forks::restore_startup(&mut global, &metadata(Some("high")));
    assert_eq!(
        global.provider,
        bruh_core::provider::ProviderId::new("captured-provider", "account-1")
    );
    assert_eq!(global.model.as_deref(), Some("global-model"));
}

#[derive(Default)]
struct HeldSource {
    calls: AtomicUsize,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl Provider for HeldSource {
    fn name(&self) -> &str {
        "fork-factory-test"
    }
    fn default_model(&self) -> &str {
        "default-model"
    }
    async fn stream(
        &self,
        _request: bruh_core::provider::Request<'_>,
        _tx: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(bruh_core::provider::Response {
            items: vec![bruh_core::Item::assistant("independent answer")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn terminal_fork_factory_has_fresh_authority_and_runs_while_source_provider_is_held() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let provider = Arc::new(HeldSource::default());
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(provider.clone());
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.no_desktop = true;
    opts.model = Some("stale-startup-model".into());
    opts.effort = Some("stale-startup-effort".into());
    let factory = CliFactory::for_forks(
        provider.clone(),
        providers,
        hub.handle().current().value.clone(),
        hub.handle(),
        opts,
    );
    let mut source = factory
        .terminal_fork(directory.path().into(), Arc::new(|_| {}), None)
        .await
        .unwrap();
    source.session.agent.switch_model("captured-model").unwrap();
    source
        .session
        .agent
        .set_effort(Some("high".into()))
        .unwrap();
    let snapshots = source.session.agent.snapshots();
    let source_tasks = source.session.agent.tasks().clone();
    let source_work = tokio::spawn(async move {
        let (tx, _rx) = bruh_core::event::channel();
        source
            .session
            .agent
            .run("source thought", &tx)
            .await
            .unwrap();
        source
    });
    provider.entered.notified().await;
    let captured = snapshots.capture().unwrap();
    let mut fork = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        factory.terminal_fork(captured.cwd.clone(), Arc::new(|_| {}), None),
    )
    .await
    .expect("fresh factory waited for the source")
    .unwrap();
    assert_eq!(
        fork.session.agent.model(),
        "default-model",
        "stale startup flags applied"
    );
    assert_eq!(fork.session.agent.effort(), None);
    assert!(
        fork.session
            .agent
            .tasks()
            .parse_public_id(&source_tasks.public_id(1))
            .is_err()
    );
    assert!(
        source_tasks
            .parse_public_id(&fork.session.agent.tasks().public_id(1))
            .is_err()
    );
    fork.session
        .agent
        .switch_model(captured.settings.model.clone())
        .unwrap();
    fork.session
        .agent
        .set_effort(captured.settings.effort.clone())
        .unwrap();
    fork.session
        .agent
        .resume(captured.records.as_ref().clone())
        .unwrap();
    assert_eq!(fork.session.agent.cwd(), directory.path());
    assert_eq!(fork.session.agent.model(), "captured-model");
    assert_eq!(fork.session.agent.effort(), Some("high"));
    let (tx, _rx) = bruh_core::event::channel();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        fork.session.agent.run("independent thought", &tx),
    )
    .await
    .expect("destination request waited for the source")
    .unwrap();
    assert!(!source_work.is_finished());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        snapshots.capture().unwrap().publication,
        captured.publication
    );
    assert!(!snapshots.capture().unwrap().records.iter().any(|record| {
        matches!(record, bruh_core::SessionRecord::Item(bruh_core::Item::Message { text, .. }) if text == "independent thought")
    }));
    provider.release.notify_one();
    let source = source_work.await.unwrap();
    for mut session in [source, fork] {
        session
            .session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        if let Some(agents) = session.agents.take() {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        if let Some(resources) = session.session.resources.take() {
            resources.close().await;
        }
    }
    hub.close().await;
}

#[tokio::test]
async fn dropped_session_resources_cancel_the_diagnostics_subscription() {
    let (ended, observed) = tokio::sync::oneshot::channel::<()>();
    let started = Arc::new(Notify::new());
    let ready = started.clone();
    let task = tokio::spawn(async move {
        ready.notify_one();
        std::future::pending::<()>().await;
        drop(ended);
    });
    started.notified().await;
    drop(Diagnostics(task));
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), observed)
            .await
            .expect("diagnostics subscription outlived its resource owner")
            .is_err()
    );
}

#[tokio::test]
async fn terminal_fork_factory_installs_goal_namespace_and_pauses_inherited_goal() {
    let directory = tempfile::tempdir().unwrap();
    let hub = ConfigHub::start(MemoryLoader::new(Config::default()))
        .await
        .unwrap();
    let provider = Arc::new(BrowserCatalogProvider::default());
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(provider.clone());
    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.no_desktop = true;
    let factory = CliFactory::for_forks(
        provider,
        providers,
        hub.handle().current().value.clone(),
        hub.handle(),
        opts,
    );
    let mut fork = factory
        .terminal_fork(directory.path().into(), Arc::new(|_| {}), None)
        .await
        .unwrap();
    fork.session
        .agent
        .resume(vec![bruh_core::SessionRecord::Plugin(
            bruh_core::PluginRecord::new(
                "goal",
                1,
                serde_json::json!({"event": "set", "text": "finish source work", "limit": 5}),
            ),
        )])
        .unwrap();
    assert!(fork.session.agent.records().iter().any(|record| {
        matches!(record, bruh_core::SessionRecord::Plugin(record) if record.plugin == "goal" && record.payload["event"] == "paused")
    }));
    fork.session
        .agent
        .tasks()
        .shutdown(bruh_core::process::GRACE)
        .await;
    fork.agents
        .take()
        .unwrap()
        .shutdown(bruh_core::process::GRACE)
        .await;
    fork.session.resources.take().unwrap().close().await;
    hub.close().await;
}
