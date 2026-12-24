use super::*;
use bruh_core::plugin::CommandOutput;
use bruh_core::provider::{Instance, ProviderId, Providers};
use bruh_core::session::{Meta, SessionRecord};
use bruh_core::session_store::SessionStore;
use bruh_core::tool::{Tool, ToolCtx, ToolDef, ToolOut};
use serde_json::{Value, json};
use std::path::PathBuf;

struct BoundAccount(String);

#[async_trait]
impl Tool for BoundAccount {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::ok(self.0.clone())
    }
}

#[derive(Clone)]
struct SavedFactory {
    store: Arc<dyn SessionStore>,
    providers: Providers,
    closed: Arc<AtomicUsize>,
}

impl SavedFactory {
    fn open(&self, path: &Path) -> Result<HostedSession> {
        let (writer, loaded) = self.store.open_and_load(path)?;
        let provider = self.providers.get(&loaded.meta.provider).unwrap().clone();
        let id = loaded.meta.provider.to_string();
        let mut agent = Agent::new(
            provider,
            bruh_core::Registry::new(),
            ToolCtx {
                cwd: loaded.meta.cwd.into(),
            },
        )
        .with_plugin("fixture", |host| {
            host.tool(
                Arc::new(BoundAccount(id.clone())),
                ToolDef {
                    name: "bound_account".into(),
                    description: "Return the account bound during installation".into(),
                    parameters: json!({"type":"object"}),
                    asyncness: Default::default(),
                    concurrency: Default::default(),
                },
            )?;
            host.command("bound-account", move |_: &str, _: &[SessionRecord]| {
                Ok(CommandOutput {
                    message: id.clone(),
                    ..Default::default()
                })
            })
        })?
        .with_session(writer);
        agent.resume(loaded.records)?;
        let mut options = crate::tests::ui(false).opts;
        options.providers = self.providers.clone();
        options.sessions = Some(self.store.clone());
        options.forks = Some(Arc::new(self.clone()));
        Ok(HostedSession {
            agent,
            options,
            resources: Box::new(Resources(self.closed.clone())),
        })
    }
}

impl ForkFactory for SavedFactory {
    fn create(&self, _: SessionSnapshot) -> BoxFuture<'static, Result<HostedSession>> {
        unreachable!("saved navigation is not a fork")
    }

    fn open_saved(&self, path: PathBuf) -> BoxFuture<'static, Result<HostedSession>> {
        let factory = self.clone();
        Box::pin(async move { factory.open(&path) })
    }
}

async fn check_account(ui: &mut Ui, account: &str) {
    let bound = ui.commands.prepare(":bound-account").unwrap().unwrap();
    assert_eq!(bound.message, account);
    ui.submit("Check the session's tool binding".into(), 80)
        .unwrap();
    selected_until(ui, |ui| ui.running_turn.is_some()).await;
    selected_until(ui, |ui| ui.running_turn.is_none()).await;
    let snapshot = (ui.snapshots.as_ref().unwrap())()
        .unwrap()
        .capture()
        .unwrap();
    assert!(snapshot.records.iter().any(|record| matches!(
        record, SessionRecord::Item(Item::ToolResult { output, is_error: false, .. }) if output == account
    )), "{account} tool was not bound: {:?}", snapshot.records);
}

#[tokio::test]
async fn picker_open_of_a_saved_account_installs_its_own_tool_and_command() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(directory.path()).unwrap());
    let source = directory.path().join("source.jsonl");
    let target = directory.path().join("target.jsonl");
    let mut providers = Providers::new();
    for (name, path) in [("first", &source), ("second", &target)] {
        let id = ProviderId::new("mock", name);
        let mock = bruh_core::mock::Mock::new(
            serde_json::from_value(json!({"steps":[
                {"calls":[{"id":"bound", "name":"bound_account", "args":"{}"}]},
                {"text":"done"}
            ]}))
            .unwrap(),
        );
        providers.register(Arc::new(Instance::new(name.into(), Arc::new(mock))));
        drop(
            store
                .create(
                    path,
                    &Meta {
                        provider: id,
                        model: "mock-1".into(),
                        cwd: directory.path().display().to_string(),
                    },
                )
                .unwrap(),
        );
    }
    let closed = Arc::new(AtomicUsize::new(0));
    let factory = SavedFactory {
        store: store.clone(),
        providers,
        closed: closed.clone(),
    };
    let HostedSession {
        mut agent,
        options,
        resources,
    } = factory.open(&source).unwrap();
    let mut ui = Ui::local(&mut agent, options, 80).await.unwrap();
    let tasks = agent.tasks().clone();
    let (root, driver) = bruh_core::driver::start_owned(agent);
    let mut host = Host::default();
    host.register_runner(
        ui.live_id,
        Runner::new(tokio::spawn(driver), resources, tasks, None),
    );
    ui.live = Some(Box::new(host));
    ui.root = Some(root);
    check_account(&mut ui, "mock/first").await;

    let generation = ui.inbox.snapshot().generation;
    ui.select_saved_session(generation, store.metadata(&target).unwrap());
    let news = tokio::time::timeout(Duration::from_secs(5), next_news(&mut ui.root))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(news, bruh_core::driver::News::Switch(_)),
        "idle navigation should not start a turn"
    );
    ui.root_news(news, 80).unwrap();
    while ui.live_id == 0 {
        match tokio::time::timeout(Duration::from_secs(5), next(&mut ui.live, 80))
            .await
            .unwrap()
        {
            News::SwitchPrepared(result) => ui.switch_prepared(*result),
            News::SwitchProgress {
                source_live_id,
                progress,
            } => ui.switch_progress(source_live_id, progress),
            News::SwitchClosed => ui.switch_closed(80).await.unwrap(),
            _ => panic!("expected a hosted switch"),
        }
        assert!(
            ui.live.as_ref().unwrap().switching.is_some() || ui.live_id != 0,
            "{:?}",
            ui.message
        );
    }
    assert_eq!(ui.status.provider, ProviderId::new("mock", "second"));
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert!(
        store.open(&source).is_ok(),
        "source lease should have been released"
    );
    check_account(&mut ui, "mock/second").await;
    ui.shutdown_live().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
}
