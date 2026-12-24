//! Consumer contracts exercised against the real hosted service and generated client.

use super::*;
use bruh_core::event::Event;
use async_trait::async_trait;
use bruh_core::provider::quota as q;
use bruh_core::provider::quota_test_support::report_scenarios;
use bruh_core::provider::{EffortOptions, Provider, ProviderLogin, Providers};
use bruh_core::{Agent, Item, ToolCtx};
use bruh_tui::link::{ActionKind, CommandSource as _, Providers as _, Queue as _, TaskView as _, action};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;
use tokio::sync::{Notify, Semaphore, oneshot};

struct Source {
    mock: bruh_core::mock::Mock,
    report: Mutex<q::QuotaReport>,
    quota_calls: Mutex<Vec<q::QuotaRefresh>>,
    streams: AtomicUsize,
    ready: AtomicBool,
}

impl Source {
    fn new(steps: Value) -> Self {
        Self {
            mock: bruh_core::mock::Mock::new(
                serde_json::from_value(json!({
                    "model": "model-b", "steps": steps,
                }))
                .unwrap(),
            ),
            report: Mutex::new(q::QuotaReport::unsupported()),
            quota_calls: Mutex::new(Vec::new()),
            streams: AtomicUsize::new(0),
            ready: AtomicBool::new(true),
        }
    }
}

#[async_trait]
impl Provider for Source {
    fn name(&self) -> &str {
        "proxy-fixture"
    }
    fn id(&self) -> ProviderId {
        ProviderId::new(self.name(), "work")
    }
    fn default_model(&self) -> &str {
        "model-b"
    }
    fn ready(&self) -> Result<()> {
        anyhow::ensure!(self.ready.load(Ordering::Relaxed), "Sign in first");
        Ok(())
    }
    async fn models(&self) -> Vec<String> {
        vec!["model-a".into(), "model-b".into()]
    }
    async fn effort_options(&self, model: &str) -> EffortOptions {
        assert!(matches!(model, "model-a" | "model-b"));
        EffortOptions {
            levels: vec!["low".into(), "high".into()],
            default: Some("high".into()),
        }
    }
    async fn context_window(&self, model: &str) -> Option<u64> {
        Some(if model == "model-a" { 123_456 } else { 234_567 })
    }
    async fn model_display_name(&self, model: &str) -> Option<String> {
        (model == "model-a").then(|| "Model A (work)".into())
    }
    async fn unavailable_models(&self) -> Vec<bruh_core::provider::UnavailableModel> {
        vec![bruh_core::provider::UnavailableModel {
            name: "model-retired".into(),
            reason: "work policy".into(),
        }]
    }
    async fn quota(&self, refresh: q::QuotaRefresh) -> q::QuotaReport {
        self.quota_calls.lock().unwrap().push(refresh);
        self.report.lock().unwrap().clone()
    }
    async fn stream(
        &self,
        request: bruh_core::provider::Request<'_>,
        tx: &EventTx,
    ) -> Result<bruh_core::provider::Response> {
        self.streams.fetch_add(1, Ordering::SeqCst);
        self.mock.stream(request, tx).await
    }
}

struct StatusPlugin;
impl bruh_core::plugin::SessionPlugin for StatusPlugin {
    fn on_record(
        &mut self,
        record: &bruh_core::session::SessionRecord,
        cx: &mut bruh_core::plugin::SessionCx<'_>,
    ) -> Result<()> {
        if let bruh_core::session::SessionRecord::Plugin(record) = record {
            cx.set_status(Some(PluginStatus {
                label: "probe".into(),
                description: record.payload["state"].as_str().unwrap().into(),
                state: bruh_core::plugin::PluginStatusState::Completed,
            }))?;
        }
        Ok(())
    }
}

fn table() -> bruh_core::plugin::CommandTable {
    bruh_core::plugin::CommandTable {
        title: "Fixture table".into(),
        subtitle: "caller-only".into(),
        columns: vec!["Name".into(), "State".into()],
        rows: vec![bruh_core::plugin::CommandRow {
            id: "row-1".into(),
            cells: vec!["alpha".into(), "ready".into()],
            details: vec![("path".into(), "/remote/alpha".into())],
        }],
        notice: "table notice".into(),
    }
}

struct HeldWork {
    release: Arc<Semaphore>,
    started: Notify,
    done: bruh_core::tool::Done,
}
#[async_trait]
impl bruh_core::Tool for HeldWork {
    async fn run(&self, args: Value, _: &ToolCtx) -> bruh_core::ToolOut {
        self.started.notify_one();
        let release = self.release.clone();
        let done = self.done.clone();
        let work = async move {
            let _permit = release.acquire().await.unwrap();
            done
        };
        if args["background"] == true {
            bruh_core::ToolOut::deferred(work)
        } else {
            bruh_core::ToolOut::foreground(work)
        }
    }
}

struct FixtureFactory {
    source: Arc<Source>,
    options: Mutex<Vec<pb::ConversationOptions>>,
    work: Option<Arc<HeldWork>>,
    login: Mutex<Option<Arc<dyn ProviderLogin>>>,
}

#[async_trait]
impl bruh_web::Factory for FixtureFactory {
    async fn create(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        let tools = bruh_core::mock::tools();
        if let Some(work) = &self.work {
            tools.register(
                work.clone(),
                bruh_core::ToolDef {
                    name: "held_work".into(),
                    description: "Barrier-owned background work".into(),
                    parameters: json!({"type":"object"}),
                    asyncness: bruh_core::tool::Async::Sometimes,
                    concurrency: bruh_core::tool::Concurrency::Parallel,
                },
            )?;
        }
        let mut registry = Providers::new();
        registry.register(self.source.clone());
        let mut agent = Agent::new(self.source.clone(), tools, ToolCtx { cwd }).with_plugin(
            "probe",
            |host| {
                host.on_record(|| StatusPlugin)?;
                host.command(
                    "probe",
                    |args: &str, _: &[bruh_core::session::SessionRecord]| match args {
                        "error" => bail!("probe command failed"),
                        "input" => Ok(CommandOutput {
                            message: "input accepted".into(),
                            input: Some(PluginInput::records(vec![
                                bruh_core::plugin::PluginRecord::new(
                                    "probe",
                                    1,
                                    json!({"state":"input committed"}),
                                ),
                            ])),
                            ..Default::default()
                        }),
                        "control" => Ok(CommandOutput {
                            message: "control accepted".into(),
                            control: Some(PluginControl::new(
                                vec![bruh_core::plugin::PluginRecord::new(
                                    "probe",
                                    1,
                                    json!({"state":"control committed"}),
                                )],
                                false,
                                "control committed",
                            )),
                            ..Default::default()
                        }),
                        _ => Ok(CommandOutput {
                            message: "private reply".into(),
                            table: Some(table()),
                            ..Default::default()
                        }),
                    },
                )
            },
        )?;
        agent.set_providers(registry);
        Ok(bruh_web::SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    async fn create_native(
        &self,
        cwd: PathBuf,
        options: &pb::ConversationOptions,
    ) -> Result<bruh_web::SessionAgent> {
        self.options.lock().unwrap().push(options.clone());
        self.create(cwd).await
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        anyhow::ensure!(
            id.is_none_or(|id| *id == self.source.id()),
            "unknown fixture instance"
        );
        Ok(self.source.clone())
    }
    fn providers(&self) -> Vec<bruh_web::ProviderChoice> {
        vec![bruh_web::ProviderChoice {
            id: self.source.id(),
            available: self.source.ready().is_ok(),
        }]
    }
    fn provider_login(&self) -> Option<Arc<dyn ProviderLogin>> {
        self.login.lock().unwrap().clone()
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Arc<bruh_session_store::LocalStore>,
    server: Arc<bruh_web::Server>,
    factory: Arc<FixtureFactory>,
    client: BruhServiceClient<Transport>,
    serving: tokio::task::JoinHandle<Result<()>>,
    _stop: oneshot::Sender<()>,
}

impl Fixture {
    async fn new(steps: Value, work: Option<Arc<HeldWork>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
        let factory = Arc::new(FixtureFactory {
            source: Arc::new(Source::new(steps)),
            options: Mutex::new(Vec::new()),
            work,
            login: Mutex::new(None),
        });
        let options = bruh_web::Options::new(
            "127.0.0.1:7777".parse().unwrap(),
            dir.path().into(),
            dir.path().join("sessions"),
            "proxy_fixture_token".into(),
        )
        .unwrap();
        let server = bruh_web::Server::new(factory.clone(), store.clone(), options);
        let socket = dir.path().join("run/daemon.sock");
        let listener = bruh_web::socket::bind(&socket).unwrap();
        let (stop, stopped) = oneshot::channel();
        let serving_server = server.clone();
        let serving = tokio::spawn(async move {
            serving_server
                .serve_all(None, Some(listener), async {
                    let _ = stopped.await;
                })
                .await
        });
        let client = Channel::unix(socket).client();
        client
            .get_account(pb::GetAccountRequest::default())
            .await
            .unwrap();
        Self {
            dir,
            store,
            server,
            factory,
            client,
            serving,
            _stop: stop,
        }
    }
    async fn create(&self, cwd: &Path, options: Option<pb::ConversationOptions>) -> String {
        self.client
            .create_conversation(pb::CreateConversationRequest {
                cwd: cwd.display().to_string(),
                options: options.into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned()
            .id
    }
    async fn attach(&self, id: &str) -> Attached {
        Attached::open(self.client.clone(), id).await
    }
    async fn close(self) {
        self.server.close().await;
        self.serving.abort();
        let _ = self.serving.await;
    }
}

struct LoginFixture {
    source: Arc<Source>,
    dropped: Arc<Semaphore>,
}

impl ProviderLogin for LoginFixture {
    fn supports(&self, id: &ProviderId) -> bool {
        *id == self.source.id()
    }

    fn notice(&self, _: &ProviderId) -> Option<String> {
        Some("Provider guidance".into())
    }

    fn login(
        &self,
        _: &ProviderId,
        url: oneshot::Sender<String>,
        manual: oneshot::Receiver<String>,
    ) -> BoxFuture<'static, Result<()>> {
        struct OnDrop(Arc<Semaphore>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.add_permits(1);
            }
        }
        let source = self.source.clone();
        let dropped = OnDrop(self.dropped.clone());
        Box::pin(async move {
            let _guard = dropped;
            url.send("https://identity.example/authorize".into())
                .unwrap();
            anyhow::ensure!(manual.await? == "callback-code", "bad code");
            source.ready.store(true, Ordering::Relaxed);
            Ok(())
        })
    }
}

#[tokio::test]
async fn attached_sign_in_submits_a_code_refreshes_readiness_and_cancels_on_drop() {
    let fixture = Fixture::new(json!([]), None).await;
    let source = fixture.factory.source.clone();
    let dropped = Arc::new(Semaphore::new(0));
    source.ready.store(false, Ordering::Relaxed);
    *fixture.factory.login.lock().unwrap() = Some(Arc::new(LoginFixture {
        source: source.clone(),
        dropped: dropped.clone(),
    }));
    let id = fixture.create(fixture.dir.path(), None).await;
    let attached = fixture.attach(&id).await;
    let link = &attached.link;
    let provider = source.id();
    let entry = |list: pb::ListProvidersResponse| {
        list.providers
            .into_iter()
            .find(|p| p.id.as_option().map(bruh_tui::link::provider_id).as_ref() == Some(&provider))
            .expect("the provider is listed")
    };
    let listed = entry(link.refresh().await.unwrap());
    assert!(listed.interactive_login);
    assert_eq!(listed.login_notice.as_deref(), Some("Provider guidance"));
    assert!(!listed.available);

    // Another viewer signs in, then the host's credentials expire. The
    // existing attachment must observe both changes without reconnecting.
    source.ready.store(true, Ordering::Relaxed);
    link.refresh().await.unwrap();
    assert!(entry(link.list()).available);
    source.ready.store(false, Ordering::Relaxed);
    link.refresh().await.unwrap();
    assert!(!entry(link.list()).available);

    tokio::time::timeout(Duration::from_secs(3), async {
        use futures_util::StreamExt as _;
        use pb::__buffa::oneof::start_provider_login_response::Update as Login;
        // Dropping the stream cancels the attempt on the host.
        let mut stream = link.start_login(&provider);
        let first = stream.next().await.unwrap().unwrap();
        let Some(Login::Authorization(auth)) = first.update else {
            panic!("no authorization first: {first:?}");
        };
        assert_eq!(auth.url, "https://identity.example/authorize");
        drop(stream);
        dropped.acquire().await.unwrap().forget();
        assert!(!entry(link.refresh().await.unwrap()).available);

        let mut stream = link.start_login(&provider);
        let first = stream.next().await.unwrap().unwrap();
        let Some(Login::Authorization(auth)) = first.update else {
            panic!("no authorization first: {first:?}");
        };
        link.submit_login(auth.input_handle, "callback-code".into())
            .await
            .unwrap();
        let last = stream.next().await.unwrap().unwrap();
        assert!(matches!(last.update, Some(Login::Completed(_))), "{last:?}");
    })
    .await
    .unwrap();
    assert!(entry(link.refresh().await.unwrap()).available);
    fixture.close().await;
}

struct Attached {
    link: Arc<Link>,
    stream: WatchStream,
    news: mpsc::UnboundedReceiver<News>,
    tasks: EventTx,
    task_rx: mpsc::UnboundedReceiver<Event>,
    recoveries: mpsc::UnboundedReceiver<bruh_tui::link::Recovery>,
    replayed: Vec<pb::Entry>,
}
impl Attached {
    async fn open(client: BruhServiceClient<Transport>, id: &str) -> Self {
        let stream = client
            .watch(pb::WatchRequest {
                conversation_id: id.into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (news, news_rx) = mpsc::unbounded_channel();
        let (recoveries, recovery_rx) = mpsc::unbounded_channel();
        let (tasks, task_rx) = mpsc::unbounded_channel();
        let link = Arc::new(Link::new(
            client,
            id.into(),
            State::default(),
            news,
            recoveries,
        ));
        let mut attached = Self {
            link,
            stream,
            news: news_rx,
            tasks,
            task_rx,
            recoveries: recovery_rx,
            replayed: Vec::new(),
        };
        let first = attached.next().await;
        assert!(matches!(first.update, Some(Update::Snapshot(_))));
        attached
    }
    async fn next(&mut self) -> pb::WatchResponse {
        let mut message = tokio::time::timeout(Duration::from_secs(60), self.stream.message())
            .await
            .expect("Watch stalled")
            .unwrap()
            .expect("Watch ended")
            .to_owned_message();
        if let Some(Update::Snapshot(snapshot)) = &mut message.update {
            hydrate_snapshot(&self.link.client, &self.link.id(), snapshot)
                .await
                .unwrap();
        }
        if let Some(ready) = self.link.apply(message.clone(), &self.tasks) {
            let mut recovery = self.recoveries.recv().await.unwrap();
            self.replayed = recovery.items.clone();
            recovery.applied.take().unwrap().send(()).unwrap();
            ready.await.unwrap();
        }
        message
    }
    async fn until(&mut self, ready: impl Fn(&Link) -> bool) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !ready(&self.link) {
                self.next().await;
            }
        })
        .await
        .expect("attached cache did not reach expected state");
    }
    async fn task_event(&mut self, ready: impl Fn(&Event) -> bool) -> Event {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                while let Ok(event) = self.task_rx.try_recv() {
                    if ready(&event) {
                        return event;
                    }
                }
                self.next().await;
            }
        })
        .await
        .expect("attached task event did not arrive")
    }
    /// The first change to the root handed to the terminal that `ready` wants.
    async fn change(&mut self, ready: impl Fn(&Change) -> bool) -> Change {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                while let Ok(news) = self.news.try_recv() {
                    if let News::Root(change) = news
                        && ready(&change)
                    {
                        return change;
                    }
                }
                self.next().await;
            }
        })
        .await
        .expect("attached change did not arrive")
    }
}

/// An entry saying `text`.
fn says(change: &Change, text: &str) -> bool {
    matches!(change, Change::Entry(entry)
        if matches!(&entry.kind, Some(EntryKind::Message(message)) if message.text == text))
}

/// A status saying call `id` started.
fn dispatched(change: &Change, id: &str) -> bool {
    matches!(change, Change::Status(status) if status.activity.id.as_deref() == Some(id))
}

/// A status saying queued action `id` finished.
fn finished(change: &Change, id: u64) -> Option<pb::ActionFinishedUpdate> {
    match change {
        Change::Status(status) => status
            .action_finished
            .as_option()
            .filter(|finished| finished.action.id == id)
            .cloned(),
        _ => None,
    }
}

impl Attached {
    async fn finished(&mut self, id: u64) -> pb::ActionFinishedUpdate {
        let change = self.change(|change| finished(change, id).is_some()).await;
        finished(&change, id).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_provider_uses_named_instance_metadata_and_exact_quota_facts() {
    let fixture = Fixture::new(json!([{ "text": "unused" }]), None).await;
    let id = fixture.create(fixture.dir.path(), None).await;
    let attached = fixture.attach(&id).await;
    let link = &attached.link;
    let source = &fixture.factory.source;
    let provider = source.id();
    assert_eq!(provider, ProviderId::new("proxy-fixture", "work"));
    let listed = link
        .refresh()
        .await
        .unwrap()
        .providers
        .into_iter()
        .find(|p| p.id.as_option().map(bruh_tui::link::provider_id).as_ref() == Some(&provider))
        .expect("the provider is listed");
    assert!(!listed.interactive_login);
    assert!(listed.available);
    assert_eq!(listed.default_model, "model-b");
    let catalog = link.model_info(&provider, "").await.unwrap();
    assert_eq!(catalog.models, ["model-a", "model-b"]);
    assert_eq!(catalog.unavailable_models.len(), 1);
    assert_eq!(catalog.unavailable_models[0].name, "model-retired");
    assert_eq!(catalog.unavailable_models[0].reason, "work policy");
    let a = link.model_info(&provider, "model-a").await.unwrap();
    assert_eq!(a.display_name.as_deref(), Some("Model A (work)"));
    assert_eq!(a.context_window, Some(123_456));
    assert_eq!(a.efforts, ["low", "high"]);
    assert_eq!(a.default_effort.as_deref(), Some("high"));
    let b = link.model_info(&provider, "model-b").await.unwrap();
    assert_eq!(b.display_name, None);
    assert_eq!(b.context_window, Some(234_567));
    assert!(
        source.quota_calls.lock().unwrap().is_empty(),
        "metadata must not fetch quota"
    );

    let mut scenarios = report_scenarios();
    let mut meter = q::QuotaMeter::unknown();
    meter.id = Some("pre-epoch-and-presence".into());
    meter.allowed = Some(false);
    meter.limit_reached = Some(false);
    meter.disabled = Some(false);
    meter.source_primary = Some(false);
    meter.source_severity = Some(q::QuotaSourceSeverity::Critical);
    meter.duration = Some(Duration::new(4, 321_654_987));
    meter.resets_at = Some(UNIX_EPOCH - Duration::new(5, 987_654_321));
    meter.measure = q::QuotaMeasure::RemainingAmount {
        value: i64::MIN,
        unit: Some("credits".into()),
    };
    let snapshot = q::QuotaSnapshot {
        observed_at: UNIX_EPOCH - Duration::new(3, 123_456_789),
        meters: vec![meter],
    };
    scenarios.push(q::QuotaReport::ready(
        snapshot.clone(),
        Duration::new(7, 123_456_789),
        Duration::new(53, 987_654_321),
    ));
    scenarios.push(q::QuotaReport::failed(
        q::QuotaError {
            kind: q::QuotaErrorKind::RateLimited,
            detail: Some("safe retry detail".into()),
            retry_at: Some(UNIX_EPOCH - Duration::new(1, 555_555_555)),
        },
        Some((snapshot, Duration::new(90, 123_456_789))),
    ));
    for (index, expected) in scenarios.iter().enumerate() {
        expected.validate().unwrap();
        *source.report.lock().unwrap() = expected.clone();
        let refresh = index % 2 == 1;
        // What the terminal gets is what the host projected, exactly.
        assert_eq!(
            link.quota(&provider, refresh).await.unwrap().report,
            bruh_web::quota::response(expected.clone()).report,
            "quota scenario {index}"
        );
        assert_eq!(
            source.quota_calls.lock().unwrap()[index],
            if refresh {
                q::QuotaRefresh::Refresh
            } else {
                q::QuotaRefresh::IfStale
            }
        );
    }
    assert_eq!(source.streams.load(Ordering::SeqCst), 0);
    fixture.serving.abort();
    // A host that went away is an error the terminal shows as a failed read
    // and a catalog of the configured default.
    let failed = tokio::time::timeout(Duration::from_secs(60), link.quota(&provider, true))
        .await
        .unwrap();
    assert!(failed.is_err());
    assert!(link.model_info(&provider, "").await.is_err());
    assert!(link.model_info(&provider, "model-a").await.is_err());
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_store_lists_real_saved_metadata_across_server_and_consumer_pages() {
    let fixture = Fixture::new(json!([{ "text": "unused" }]), None).await;
    let projects = [
        fixture.dir.path().join("project-a"),
        fixture.dir.path().join("project-b"),
    ];
    for project in &projects {
        std::fs::create_dir(project).unwrap();
    }
    let mut expected = Vec::new();
    // The server itself pages at 200, independently of the consumer's page size.
    for index in 0..205 {
        let path = fixture
            .dir
            .path()
            .join(format!("sessions/web-saved-{index:03}.jsonl"));
        let meta = Meta {
            provider: ProviderId::new(
                "proxy-fixture",
                if index % 2 == 0 { "work" } else { "personal" },
            ),
            model: format!("saved-model-{index}"),
            cwd: projects[index % 2].display().to_string(),
        };
        let mut writer = fixture.store.create(&path, &meta).unwrap();
        writer
            .append(&Item::user(format!("saved input {index}")))
            .unwrap();
        drop(writer);
        let info = fixture.store.metadata(&path).unwrap();
        let info = if index % 3 == 0 {
            fixture
                .store
                .rename(&path, info.revision, Some(&format!("saved name {index}")))
                .unwrap()
        } else {
            info
        };
        expected.push(info);
    }
    expected.sort_unstable_by(|a, b| (b.activity, &b.path).cmp(&(a.activity, &a.path)));
    let id = fixture.create(&projects[0], None).await;
    let attached = fixture.attach(&id).await;
    let remote = RemoteStore(attached.link.clone());
    let mut query = SessionQuery {
        limit: 17,
        ..Default::default()
    };
    let mut actual = Vec::new();
    loop {
        let page = remote.list(&query).unwrap();
        actual.extend(page.sessions);
        query.after = page.next;
        if query.after.is_none() {
            break;
        }
    }
    assert_eq!(actual.len(), 205);
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_info(actual, expected);
    }
    let mut query = SessionQuery {
        project: Some(projects[1].display().to_string()),
        limit: 11,
        ..Default::default()
    };
    let mut selected = Vec::new();
    loop {
        let page = remote.list(&query).unwrap();
        selected.extend(page.sessions);
        query.after = page.next;
        if query.after.is_none() {
            break;
        }
    }
    let wanted: Vec<_> = expected
        .iter()
        .filter(|e| e.meta.cwd == projects[1].display().to_string())
        .collect();
    assert_eq!(selected.len(), wanted.len());
    for (actual, expected) in selected.iter().zip(wanted) {
        assert_info(actual, expected);
    }
    let unnamed = expected.iter().find(|info| info.name.is_none()).unwrap();
    assert_info(&remote.metadata(&unnamed.path).unwrap(), unnamed);
    let renamed = remote
        .rename(&unnamed.path, unnamed.revision, Some("remotely named"))
        .unwrap();
    assert_eq!(renamed.path, unnamed.path);
    assert_eq!(renamed.name.as_deref(), Some("remotely named"));
    assert_eq!(renamed.revision, unnamed.revision + 1);
    assert_eq!(renamed.meta.provider, unnamed.meta.provider);
    assert_eq!(renamed.meta.model, unnamed.meta.model);
    assert_eq!(renamed.meta.cwd, unnamed.meta.cwd);
    assert_eq!(renamed.activity, unnamed.activity);
    let stale = remote
        .rename(&unnamed.path, unnamed.revision, Some("must not win"))
        .unwrap_err();
    assert!(!stale.to_string().is_empty());
    assert_eq!(
        remote.metadata(&unnamed.path).unwrap().name.as_deref(),
        Some("remotely named")
    );
    let cleared = remote
        .rename(&unnamed.path, renamed.revision, None)
        .unwrap();
    assert_eq!(cleared.name, None);
    assert_eq!(remote.metadata(&unnamed.path).unwrap().name, None);
    assert!(
        remote
            .rename(
                &fixture.dir.path().join("sessions/web-missing.jsonl"),
                0,
                Some("missing")
            )
            .is_err()
    );
    assert!(
        remote
            .metadata(&fixture.dir.path().join("sessions/web-missing.jsonl"))
            .is_err()
    );
    assert!(
        remote
            .list(&SessionQuery {
                limit: 0,
                ..Default::default()
            })
            .is_err()
    );
    fixture.close().await;
}

fn assert_info(actual: &SessionInfo, expected: &SessionInfo) {
    assert_eq!(actual.path, expected.path);
    assert_eq!(actual.name, expected.name);
    assert_eq!(actual.meta.provider, expected.meta.provider);
    assert_eq!(actual.meta.model, expected.meta.model);
    assert_eq!(actual.meta.cwd, expected.meta.cwd);
    assert_eq!(actual.activity, expected.activity);
    assert_eq!(actual.revision, expected.revision);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_store_reads_unwritten_metadata_and_rename_preserves_its_full_identity() {
    let fixture = Fixture::new(json!([{ "text": "unused" }]), None).await;
    let id = fixture.create(fixture.dir.path(), None).await;
    let mut attached = fixture.attach(&id).await;
    let path = attached.link.session_path().unwrap();
    assert!(!path.exists(), "the daemon owns a deferred journal");
    let remote = RemoteStore(attached.link.clone());
    assert!(
        remote
            .list(&SessionQuery::default())
            .unwrap()
            .sessions
            .is_empty()
    );
    let initial = remote.metadata(&path).unwrap();
    assert_eq!(initial.path, path);
    assert_eq!(initial.name, None);
    assert_eq!(initial.revision, 0);
    assert_eq!(initial.meta.provider, fixture.factory.source.id());
    assert_eq!(initial.meta.model, "model-b");
    assert_eq!(initial.meta.cwd, fixture.dir.path().display().to_string());
    assert!(
        !path.exists(),
        "metadata must not create a frontend-owned journal"
    );
    let named = remote
        .rename(&path, initial.revision, Some("before any message"))
        .unwrap();
    assert_eq!(named.name.as_deref(), Some("before any message"));
    assert_eq!(named.revision, 1);
    assert_eq!(named.meta.provider, initial.meta.provider);
    assert_eq!(named.meta.model, initial.meta.model);
    assert_eq!(named.meta.cwd, initial.meta.cwd);
    attached
        .until(|link| link.state.lock().unwrap().title_revision == 1)
        .await;
    assert_eq!(
        attached.link.state.lock().unwrap().title.as_deref(),
        Some("before any message")
    );
    assert_eq!(remote.metadata(&path).unwrap().name, named.name);
    assert_eq!(fixture.factory.source.streams.load(Ordering::SeqCst), 0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_store_loads_watched_metadata_and_never_the_local_journal() {
    let fixture = Fixture::new(json!([{ "text": "watched reply" }]), None).await;
    let id = fixture.create(fixture.dir.path(), None).await;
    let mut attached = fixture.attach(&id).await;
    let path = attached
        .link
        .state
        .lock()
        .unwrap()
        .session_path
        .clone()
        .unwrap();
    assert!(!path.exists(), "fresh native journal is deferred");
    let remote = RemoteStore(attached.link.clone());
    assert!(remote.load(&path).unwrap().items.is_empty());
    fixture
        .client
        .send(pb::SendRequest {
            conversation_id: id,
            text: "watched input".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    attached
        .change(|change| says(change, "watched reply"))
        .await;
    let loaded = remote.load(&path).unwrap();
    assert_eq!(loaded.meta.provider, fixture.factory.source.id());
    assert_eq!(loaded.meta.model, "model-b");
    assert_eq!(loaded.meta.cwd, fixture.dir.path().display().to_string());
    assert!(loaded.items.is_empty() && loaded.records.is_empty());
    let watched = bruh_tui::link::AgentTable::transcript(&*attached.link, bruh_agents::ROOT)
        .unwrap()
        .items;
    let texts: Vec<_> = watched
        .iter()
        .filter_map(|entry| match &entry.kind {
            Some(EntryKind::Message(message)) => {
                Some((message.role.as_known(), message.text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        [
            (Some(pb::message::Role::ROLE_USER), "watched input"),
            (Some(pb::message::Role::ROLE_ASSISTANT), "watched reply")
        ]
    );
    // Even a locally inaccessible/corrupt journal must not affect the cached view.
    std::fs::rename(&path, path.with_extension("hidden")).unwrap();
    std::fs::write(&path, "not a journal").unwrap();
    assert_eq!(remote.load(&path).unwrap().meta.cwd, loaded.meta.cwd);
    assert!(remote.load(&path).unwrap().items.is_empty());
    assert!(
        remote
            .load(&fixture.dir.path().join("unwatched.jsonl"))
            .is_err()
    );
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_commands_return_tables_only_to_the_caller_and_publish_committed_statuses() {
    let fixture = Fixture::new(json!([{ "text": "must not generate" }]), None).await;
    let id = fixture.create(fixture.dir.path(), None).await;
    let mut caller = fixture.attach(&id).await;
    let mut observer = fixture.attach(&id).await;
    assert_eq!(caller.link.names(), ["probe"]);
    assert_eq!(observer.link.names(), ["probe"]);
    assert!(caller.link.statuses().is_empty());
    let output = caller.link.prepare(":probe table").unwrap().unwrap();
    assert_eq!(output.message, "private reply");
    assert_eq!(output.table, Some(table()));
    assert!(output.input.is_none() && output.control.is_none());
    assert!(caller.link.prepare(":not-a-plugin").unwrap().is_none());
    assert!(
        caller
            .link
            .prepare(":probe\nnot a command")
            .unwrap()
            .is_none()
    );
    assert!(
        caller
            .link
            .prepare(":probe error")
            .unwrap_err()
            .to_string()
            .contains("probe command failed")
    );
    let error = fixture
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: ":not-a-plugin".into(),
            command_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("not a command")
    );
    let mut catalog_changes = caller.link.subscribe();
    assert_eq!(
        caller
            .link
            .prepare(":probe input")
            .unwrap()
            .unwrap()
            .message,
        "input accepted"
    );
    caller
        .until(|link| {
            link.statuses()
                .iter()
                .any(|s| s.description == "input committed")
        })
        .await;
    assert!(catalog_changes.has_changed().unwrap());
    catalog_changes.borrow_and_update();
    assert_eq!(
        caller
            .link
            .prepare(":probe control")
            .unwrap()
            .unwrap()
            .message,
        "control accepted"
    );
    caller
        .until(|link| {
            link.statuses()
                .iter()
                .any(|s| s.description == "control committed")
        })
        .await;
    assert!(catalog_changes.has_changed().unwrap());
    observer
        .until(|link| {
            link.statuses()
                .iter()
                .any(|s| s.description == "control committed")
        })
        .await;
    let statuses = observer.link.statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].label, "probe");
    assert_eq!(
        statuses[0].state,
        bruh_core::plugin::PluginStatusState::Completed
    );
    for attached in [&mut caller, &mut observer] {
        while let Ok(news) = attached.news.try_recv() {
            assert!(
                !matches!(&news, News::Root(Change::Notice(notice))
                    if notice.source.as_deref() == Some("command") || notice.text.contains("private reply")),
                "caller-only output was broadcast"
            );
        }
        assert!(attached.link.snapshot().pending.is_empty());
    }
    assert_eq!(fixture.factory.source.streams.load(Ordering::SeqCst), 0);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_task_lifecycle_reaches_task_view_with_full_results_and_frozen_elapsed() {
    use bruh_core::task::State as TaskState;
    for finish in ["success", "failure", "cancel"] {
        let mut done = bruh_core::tool::Done::raw_text(
            "exit 7\n",
            bruh_core::tool::ReadMetadata {
                path: "/remote/task-output.txt".into(),
                file_bytes: 7,
                total_lines: 1,
                start_line: 1,
                start_byte: 0,
                end_byte: 7,
                selected_end_byte: 7,
                truncated: false,
            },
        );
        done.metadata.computer = Some("remote-workstation".into());
        done.metadata.notes = vec!["literal task result".into()];
        done.is_error = finish == "failure";
        done.presentation = Some(bruh_core::tool::ToolPresentation::Diff(
            bruh_core::tool::Diff {
                added: 1,
                removed: 0,
                lines: vec![bruh_core::tool::PresentationLine {
                    kind: bruh_core::tool::PresentationKind::Added,
                    text: "new line".into(),
                    line: Some(3),
                }],
                path: Some("task.txt".into()),
            },
        ));
        let work = Arc::new(HeldWork {
            release: Arc::new(Semaphore::new(0)),
            started: Notify::new(),
            done: done.clone(),
        });
        let steps = if finish == "cancel" {
            json!([
                {"calls":[{"id":"work","name":"held_work","args":"{\"background\":true}"}]},
                {"text":"root idle with work held"},
                {"calls":[{"id":"cancel","name":"tasks","args":"{\"action\":\"cancel\"}","future_id_from":"work"}]},
                {"text":"cancellation observed"}
            ])
        } else {
            json!([
                {"calls":[{"id":"work","name":"held_work","args":"{\"background\":true}"}]},
                {"text":"root idle with work held"},
                {"text":"completion observed"}
            ])
        };
        let fixture = Fixture::new(steps, Some(work.clone())).await;
        let id = fixture.create(fixture.dir.path(), None).await;
        let mut attached = fixture.attach(&id).await;
        fixture
            .client
            .send(pb::SendRequest {
                conversation_id: id.clone(),
                text: "start background work".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(60), work.started.notified())
            .await
            .unwrap();
        let queued = attached
            .task_event(|event| {
                matches!(
                    event,
                    Event::Task {
                        state: TaskState::Queued,
                        ..
                    }
                )
            })
            .await;
        let task_id = match queued {
            Event::Task {
                id,
                tool,
                result: None,
                ..
            } => {
                assert_eq!(tool, "held_work");
                id
            }
            other => panic!("unexpected queued event: {other:?}"),
        };
        assert_eq!(attached.link.tally().running, 1);
        attached.task_event(|event| matches!(event, Event::Task { id, state: TaskState::Running, result: None, .. } if *id == task_id)).await;
        attached
            .change(|change| says(change, "root idle with work held"))
            .await;
        attached
            .until(|link| link.state.lock().unwrap().running_turn.is_none())
            .await;
        assert_eq!(
            attached.link.tally(),
            bruh_core::task::Tally {
                running: 1,
                ready: 0
            }
        );
        attached
            .until(|link| {
                link.listing()
                    .first()
                    .is_some_and(|task| task.state == TaskState::Running)
            })
            .await;
        let listed = attached.link.listing();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            (
                listed[0].id,
                listed[0].tool.as_str(),
                listed[0].args.as_str()
            ),
            (task_id, "held_work", "{\"background\":true}")
        );
        assert!(!listed[0].ready);
        // Completion/cancellation is arranged only after the watched root is idle.
        let expected_state = match finish {
            "cancel" => {
                fixture
                    .client
                    .send(pb::SendRequest {
                        conversation_id: id,
                        text: "cancel the held operation".into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                TaskState::Cancelled
            }
            "failure" => {
                work.release.add_permits(1);
                TaskState::Failed
            }
            _ => {
                work.release.add_permits(1);
                TaskState::Finished
            }
        };
        let completed = attached.task_event(|event| matches!(event, Event::Task { id, state, .. } if *id == task_id && *state == expected_state)).await;
        attached
            .until(|link| {
                link.listing()
                    .first()
                    .is_some_and(|task| task.state == expected_state)
            })
            .await;
        assert_eq!(
            attached.link.listing()[0].ready,
            expected_state != TaskState::Cancelled
        );
        let elapsed = attached
            .link
            .elapsed(task_id)
            .expect("terminal task has elapsed time");
        assert_eq!(attached.link.tally().running, 0);
        if let Event::Task { result, .. } = completed {
            if finish == "cancel" {
                assert!(result.is_none());
            } else {
                let result = result.unwrap();
                assert_eq!(result.text, done.text);
                assert_eq!(result.output_kind, done.output_kind);
                assert_eq!(result.metadata, done.metadata);
                assert_eq!(result.presentation, done.presentation);
                assert_eq!(result.is_error, done.is_error);
                assert_eq!(result.elapsed, Some(elapsed));
                assert_eq!(attached.link.tally().ready, 1);
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(
            attached.link.elapsed(task_id),
            Some(elapsed),
            "settled elapsed must not keep ticking"
        );
        fixture.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_actions_keep_generation_pending_identity_and_typed_completions() {
    use pb::__buffa::oneof::action_finished_update::Result as Finished;
    let work = Arc::new(HeldWork {
        release: Arc::new(Semaphore::new(0)),
        started: Notify::new(),
        done: bruh_core::tool::Done::ok("foreground complete"),
    });
    let fixture = Fixture::new(
        json!([
            {"calls":[{"id":"held","name":"held_work","args":"{}"}]},
            {"text":"turn finished after queued action"}
        ]),
        Some(work.clone()),
    )
    .await;
    let id = fixture.create(fixture.dir.path(), None).await;
    let mut attached = fixture.attach(&id).await;
    fixture
        .client
        .send(pb::SendRequest {
            conversation_id: id,
            text: "hold foreground tool".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), work.started.notified())
        .await
        .unwrap();
    attached.change(|change| dispatched(change, "held")).await;
    let generation = attached.link.snapshot().generation;
    assert!(attached.link.snapshot().actions.is_empty());
    assert_eq!(
        attached
            .link
            .push_action_for(generation + 1, action(ActionKind::Effort("low".into()))),
        None
    );
    let effort_action = action(ActionKind::Effort("low".into()));
    let effort_id = attached
        .link
        .push_action_for(generation, effort_action.clone())
        .unwrap();
    attached
        .until(|link| {
            link.snapshot()
                .actions
                .iter()
                .any(|pending| pending.id == effort_id)
        })
        .await;
    let pending = attached.link.snapshot().actions;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, effort_id);
    assert_eq!(pending[0].generation, generation);
    assert_eq!(pending[0].action.as_option(), Some(&effort_action));
    assert!(!pending[0].running);
    work.release.add_permits(1);
    let provider = bruh_web::provider_identity::to_proto(&fixture.factory.source.id());
    let finished = attached.finished(effort_id).await;
    let Some(Finished::Effort(effort)) = &finished.result else {
        panic!("missing typed effort outcome: {finished:?}")
    };
    let queued = finished.action.as_option().unwrap();
    assert_eq!(queued.id, effort_id);
    assert_eq!(queued.generation, generation);
    assert_eq!(queued.action.as_option(), Some(&effort_action));
    assert!(queued.running && effort.changed);
    assert_eq!(effort.settings.provider.as_option(), Some(&provider));
    assert_eq!(effort.settings.effort.as_deref(), Some("low"));
    assert_eq!(effort.levels, ["low", "high"]);
    assert_eq!(effort.default_effort.as_deref(), Some("high"));
    attached
        .until(|link| link.snapshot().actions.is_empty())
        .await;
    assert_eq!(
        attached
            .link
            .state
            .lock()
            .unwrap()
            .settings
            .effort
            .as_deref(),
        Some("low")
    );

    let selection_action = action(ActionKind::Select(Box::new(pb::ActionSelect {
        provider: provider.clone().into(),
        model: "model-a".into(),
        effort: Some("high".into()),
        ..Default::default()
    })));
    let selection_id = attached
        .link
        .push_action_for(generation, selection_action.clone())
        .unwrap();
    let finished = attached.finished(selection_id).await;
    let Some(Finished::Selection(selection)) = &finished.result else {
        panic!("missing typed selection outcome: {finished:?}")
    };
    assert_eq!(finished.action.action.as_option(), Some(&selection_action));
    assert_eq!(selection.settings.provider.as_option(), Some(&provider));
    assert_eq!(selection.settings.model, "model-a");
    assert_eq!(selection.settings.effort.as_deref(), Some("high"));
    assert_eq!(selection.context_window, Some(123_456));
    assert_eq!(selection.default_effort.as_deref(), Some("high"));
    let settings = attached.link.state.lock().unwrap().settings.clone();
    assert_eq!(
        (
            settings.provider,
            settings.model.as_str(),
            settings.effort.as_deref()
        ),
        (fixture.factory.source.id(), "model-a", Some("high"))
    );

    let name_action = action(ActionKind::Name("attached action name".into()));
    let name_id = attached
        .link
        .push_action_for(generation, name_action.clone())
        .unwrap();
    let finished = attached.finished(name_id).await;
    assert_eq!(finished.action.action.as_option(), Some(&name_action));
    assert!(
        matches!(&finished.result, Some(Finished::Name(name)) if name == "attached action name")
    );
    let bad_action = action(ActionKind::ChangeDirectory(
        fixture
            .dir
            .path()
            .join("missing-directory")
            .display()
            .to_string(),
    ));
    let bad_id = attached
        .link
        .push_action_for(generation, bad_action.clone())
        .unwrap();
    let finished = attached.finished(bad_id).await;
    assert_eq!(finished.action.action.as_option(), Some(&bad_action));
    assert!(matches!(&finished.result, Some(Finished::Error(error)) if !error.is_empty()));
    attached
        .until(|link| link.snapshot().actions.is_empty())
        .await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_effort_catalog_changes_queued_cycle_intent_not_just_publication() {
    let work = Arc::new(HeldWork {
        release: Arc::new(Semaphore::new(0)),
        started: Notify::new(),
        done: bruh_core::tool::Done::ok("held until the assertions finish"),
    });
    let fixture = Fixture::new(
        json!([
            {"calls":[{"id":"catalog-held","name":"held_work","args":"{}"}]},
            {"text":"finished"}
        ]),
        Some(work.clone()),
    )
    .await;
    let id = fixture.create(fixture.dir.path(), None).await;
    let mut attached = fixture.attach(&id).await;
    attached
        .link
        .push_user("hold while the picker observes metadata".into())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), work.started.notified())
        .await
        .unwrap();
    attached
        .change(|change| dispatched(change, "catalog-held"))
        .await;
    let generation = attached.link.snapshot().generation;
    let provider = fixture.factory.source.id();
    let identity = bruh_web::provider_identity::to_proto(&provider);
    attached
        .link
        .observe_effort_options(pb::ObservedEffortOptions {
            provider: identity.clone().into(),
            model: "model-b".into(),
            levels: vec![
                "project-light".into(),
                "project-balanced".into(),
                "project-heavy".into(),
            ],
            default_effort: Some("project-balanced".into()),
            ..Default::default()
        });
    attached
        .until(|link| {
            link.snapshot()
                .desired
                .as_option()
                .is_some_and(|desired| desired.effort_label.as_deref() == Some("project-balanced"))
        })
        .await;
    let before_cycle = attached
        .link
        .snapshot()
        .desired
        .as_option()
        .cloned()
        .unwrap();
    assert_eq!(before_cycle.settings.provider.as_option(), Some(&identity));
    assert_eq!(before_cycle.settings.model, "model-b");
    assert_eq!(before_cycle.settings.effort, None);
    assert!(!before_cycle.model_pending && !before_cycle.effort_pending);
    let action_id = attached
        .link
        .push_action_for(generation, action(ActionKind::CycleEffort(true)))
        .unwrap();
    attached
        .until(|link| {
            link.snapshot()
                .actions
                .iter()
                .any(|action| action.id == action_id)
        })
        .await;
    let queued = attached.link.snapshot();
    assert_eq!(queued.generation, generation);
    assert_eq!(queued.actions.len(), 1);
    assert_eq!(
        queued.actions[0].action.as_option(),
        Some(&action(ActionKind::CycleEffort(true)))
    );
    assert!(!queued.actions[0].running);
    let desired = queued.desired.as_option().cloned().unwrap();
    assert_eq!(desired.settings.provider.as_option(), Some(&identity));
    assert_eq!(desired.settings.model, "model-b");
    assert_eq!(desired.settings.effort.as_deref(), Some("project-heavy"));
    assert_eq!(desired.effort_label.as_deref(), Some("project-heavy"));
    assert!(!desired.model_pending && desired.effort_pending);
    assert_eq!(
        attached.link.state.lock().unwrap().settings.effort,
        None,
        "observations and queued intent must not apply settings early"
    );

    // Re-observing the same model must reproject its already queued cycle.
    attached
        .link
        .observe_effort_options(pb::ObservedEffortOptions {
            provider: bruh_web::provider_identity::to_proto(&provider).into(),
            model: "model-b".into(),
            levels: vec!["replacement-zero".into(), "replacement-one".into()],
            default_effort: Some("replacement-zero".into()),
            ..Default::default()
        });
    attached
        .until(|link| {
            link.snapshot()
                .desired
                .as_option()
                .is_some_and(|desired| desired.effort_label.as_deref() == Some("replacement-one"))
        })
        .await;
    let updated = attached.link.snapshot();
    assert_eq!(updated.actions[0].id, action_id);
    let desired = updated.desired.as_option().cloned().unwrap();
    assert_eq!(desired.settings.effort.as_deref(), Some("replacement-one"));
    assert!(!desired.model_pending && desired.effort_pending);
    assert_eq!(fixture.factory.source.streams.load(Ordering::SeqCst), 1);
    fixture.close().await;
}

// Producer projection is tested in bruh-web. These deliberately controlled
// typed Watch messages protect the inverse conversion and attached caches for
// diagnostic metadata which is hard to arrange via a live agent deterministically.
mod projections {
    use super::*;
    use bruh_proto::service::{BruhService, BruhServiceExt as _};
    use bruh_tui::link::AgentTable as _;
    use connectrpc::{
        ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
    };
    use futures_util::StreamExt as _;
    use std::time::Instant;

    type ProjectionRx = mpsc::UnboundedReceiver<Result<pb::WatchResponse, ConnectError>>;
    struct ProjectionService {
        updates: Mutex<Option<ProjectionRx>>,
    }
    macro_rules! unsupported {
        ($($method:ident($request:ident) -> $response:ident),* $(,)?) => {$(
            async fn $method(&self, _: RequestContext, _: ServiceRequest<'_, pb::$request>) -> ServiceResult<pb::$response> {
                Err(ConnectError::unimplemented(stringify!($method)))
            }
        )*};
    }
    #[allow(refining_impl_trait)]
    impl BruhService for ProjectionService {
        async fn dictate(
            &self,
            _: connectrpc::RequestContext,
            _: connectrpc::InboundStream<pb::DictateRequest>,
        ) -> connectrpc::ServiceResult<connectrpc::ServiceStream<pb::DictateResponse>> {
            Err(connectrpc::ConnectError::unimplemented("not in this fake"))
        }

        async fn watch_conversations(
            &self,
            _: RequestContext,
            _: ServiceRequest<'_, pb::WatchConversationsRequest>,
        ) -> ServiceResult<ServiceStream<pb::WatchConversationsResponse>> {
            Err(ConnectError::unimplemented("watch_conversations"))
        }

        async fn start_provider_login(
            &self,
            _: RequestContext,
            _: ServiceRequest<'_, pb::StartProviderLoginRequest>,
        ) -> ServiceResult<ServiceStream<pb::StartProviderLoginResponse>> {
            Err(ConnectError::unimplemented("start_provider_login"))
        }

        async fn watch_host(
            &self,
            _: RequestContext,
            _: ServiceRequest<'_, pb::WatchHostRequest>,
        ) -> ServiceResult<ServiceStream<pb::WatchHostResponse>> {
            Err(ConnectError::unimplemented("watch_host"))
        }

        async fn watch_task_output(
            &self,
            _: RequestContext,
            _: ServiceRequest<'_, pb::WatchTaskOutputRequest>,
        ) -> ServiceResult<ServiceStream<pb::WatchTaskOutputResponse>> {
            Err(ConnectError::unimplemented("watch_task_output"))
        }

        unsupported! {
            get_account(GetAccountRequest) -> GetAccountResponse,
            report_panel_view(ReportPanelViewRequest) -> ReportPanelViewResponse,
            list_execution_calls(ListExecutionCallsRequest) -> ListExecutionCallsResponse,
            list_providers(ListProvidersRequest) -> ListProvidersResponse,
            submit_provider_login(SubmitProviderLoginRequest) -> SubmitProviderLoginResponse,
            get_model_info(GetModelInfoRequest) -> GetModelInfoResponse,
            get_provider_quota(GetProviderQuotaRequest) -> GetProviderQuotaResponse,
            list_conversations(ListConversationsRequest) -> ListConversationsResponse,
            create_conversation(CreateConversationRequest) -> CreateConversationResponse,
            fork_conversation(ForkConversationRequest) -> ForkConversationResponse,
            rename_conversation(RenameConversationRequest) -> RenameConversationResponse,
            get_transcript(GetTranscriptRequest) -> GetTranscriptResponse,
            send(SendRequest) -> SendResponse,
            configure(ConfigureRequest) -> ConfigureResponse,
            stop(StopRequest) -> StopResponse,
            compact(CompactRequest) -> CompactResponse,
            run_action(RunActionRequest) -> RunActionResponse,
            delete_agent(DeleteAgentRequest) -> DeleteAgentResponse,
            force_switch(ForceSwitchRequest) -> ForceSwitchResponse,
            switch_session(SwitchSessionRequest) -> SwitchSessionResponse,
            list_browser_profiles(ListBrowserProfilesRequest) -> ListBrowserProfilesResponse,
            set_browser_profile(SetBrowserProfileRequest) -> SetBrowserProfileResponse,
            open_browser(OpenBrowserRequest) -> OpenBrowserResponse,
            start_browser_stream(StartBrowserStreamRequest) -> StartBrowserStreamResponse,
            answer_browser_stream(AnswerBrowserStreamRequest) -> AnswerBrowserStreamResponse,
            switch_browser_stream(SwitchBrowserStreamRequest) -> SwitchBrowserStreamResponse,
            stop_browser_stream(StopBrowserStreamRequest) -> StopBrowserStreamResponse,
            control_browser(ControlBrowserRequest) -> ControlBrowserResponse,
            browser_input(BrowserInputRequest) -> BrowserInputResponse,
            get_browser_frame(GetBrowserFrameRequest) -> GetBrowserFrameResponse,
            resolve_secret_request(ResolveSecretRequestRequest) -> ResolveSecretRequestResponse,
            unlock_vault(UnlockVaultRequest) -> UnlockVaultResponse,
            lock_vault(LockVaultRequest) -> LockVaultResponse,
            sync_vault(SyncVaultRequest) -> SyncVaultResponse,
            revoke_secret_lease(RevokeSecretLeaseRequest) -> RevokeSecretLeaseResponse,
            run_mcp_action(RunMcpActionRequest) -> RunMcpActionResponse,
            save_mcp_server(SaveMcpServerRequest) -> SaveMcpServerResponse,
            remove_mcp_server(RemoveMcpServerRequest) -> RemoveMcpServerResponse,
            save_mcp_settings(SaveMcpSettingsRequest) -> SaveMcpSettingsResponse,
            send_session_message(SendSessionMessageRequest) -> SendSessionMessageResponse,
            wait_session_message(WaitSessionMessageRequest) -> WaitSessionMessageResponse,
            validate_session_message_source(ValidateSessionMessageSourceRequest) -> ValidateSessionMessageSourceResponse,
            authorize_session_message(AuthorizeSessionMessageRequest) -> AuthorizeSessionMessageResponse,
        }
        async fn watch(
            &self,
            _: RequestContext,
            _: ServiceRequest<'_, pb::WatchRequest>,
        ) -> ServiceResult<ServiceStream<pb::WatchResponse>> {
            let updates = self.updates.lock().unwrap().take().unwrap();
            Response::stream_ok(
                futures_util::stream::unfold(updates, |mut updates| async move {
                    updates.recv().await.map(|message| (message, updates))
                })
                .boxed(),
            )
        }
    }

    struct TypedWatch {
        _dir: tempfile::TempDir,
        tx: mpsc::UnboundedSender<Result<pb::WatchResponse, ConnectError>>,
        client: BruhServiceClient<Transport>,
        serving: tokio::task::JoinHandle<Result<()>>,
    }
    impl Drop for TypedWatch {
        fn drop(&mut self) {
            self.serving.abort();
        }
    }
    impl TypedWatch {
        fn new(snapshot: pb::Snapshot) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("run/projection.sock");
            let listener = bruh_web::socket::bind(&socket).unwrap();
            let (tx, rx) = mpsc::unbounded_channel();
            let service = Arc::new(ProjectionService {
                updates: Mutex::new(Some(rx)),
            });
            let service =
                connectrpc::ConnectRpcService::new(service.register(connectrpc::Router::new()));
            let serving = tokio::spawn(bruh_web::socket::serve_unix(
                listener,
                service,
                std::future::pending(),
            ));
            let fixture = Self {
                _dir: dir,
                tx,
                client: Channel::unix(socket).client(),
                serving,
            };
            fixture.snapshot(snapshot);
            fixture
        }
        fn snapshot(&self, snapshot: pb::Snapshot) {
            self.tx
                .send(Ok(pb::WatchResponse {
                    update: Some(Update::Snapshot(Box::new(snapshot))),
                    ..Default::default()
                }))
                .unwrap();
        }
        fn change(&self, agent: &str, change: Change) {
            self.tx
                .send(Ok(pb::WatchResponse {
                    update: Some(Update::Agent(Box::new(pb::AgentUpdate {
                        agent: agent.into(),
                        change: Some(change),
                        ..Default::default()
                    }))),
                    ..Default::default()
                }))
                .unwrap();
        }
    }

    fn snapshot(
        child: pb::AgentStatus,
        root_delivery: Option<pb::Delivery>,
        child_delivery: Option<pb::Delivery>,
    ) -> pb::Snapshot {
        pb::Snapshot {
            agents: vec![
                pb::Agent {
                    status: pb::AgentStatus {
                        name: bruh_agents::ROOT.into(),
                        ..Default::default()
                    }
                    .into(),
                    delivery: root_delivery.into(),
                    ..Default::default()
                },
                pb::Agent {
                    status: child.into(),
                    delivery: child_delivery.into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn ledger(owner: &str, offset: u64) -> (pb::Delivery, delivery::Snapshot) {
        use bruh_core::delivery::{Input, State, Wait, WaitKind};
        use bruh_core::item::MessageOrigin;
        let wire = pb::Delivery {
            owner: owner.into(),
            generation: offset + 7,
            revision: offset + 9,
            inputs: vec![
                pb::DeliveryInput {
                    id: offset + 1,
                    generation: offset + 7,
                    origin: pb::message::Origin::Unspecified.into(),
                    preview: "queued human".into(),
                    operation_id: Some(offset + 101),
                    state: pb::delivery_input::State::Queued.into(),
                    blocked_by_action: Some(offset + 41),
                    ..Default::default()
                },
                pb::DeliveryInput {
                    id: offset + 2,
                    generation: offset + 7,
                    origin: pb::message::Origin::Runtime.into(),
                    preview: "accepted runtime".into(),
                    state: pb::delivery_input::State::Accepted.into(),
                    record: Some(offset + 51),
                    ..Default::default()
                },
                pb::DeliveryInput {
                    id: offset + 3,
                    generation: offset + 6,
                    origin: pb::message::Origin::Compaction.into(),
                    preview: "submitted compaction".into(),
                    operation_id: Some(offset + 103),
                    state: pb::delivery_input::State::Submitted.into(),
                    record: Some(offset + 53),
                    request: Some(offset + 61),
                    ..Default::default()
                },
                pb::DeliveryInput {
                    id: offset + 4,
                    generation: offset + 5,
                    origin: pb::message::Origin::Agent.into(),
                    preview: "discarded agent".into(),
                    operation_id: Some(offset + 104),
                    state: pb::delivery_input::State::Discarded.into(),
                    reason: Some("session changed before acceptance".into()),
                    ..Default::default()
                },
            ],
            waits: vec![
                pb::DeliveryWait {
                    id: offset + 11,
                    kind: pb::delivery_wait::Kind::Preparing.into(),
                    name: "prepare request".into(),
                    ..Default::default()
                },
                pb::DeliveryWait {
                    id: offset + 12,
                    kind: pb::delivery_wait::Kind::Provider.into(),
                    name: "provider/work".into(),
                    request: Some(offset + 61),
                    ..Default::default()
                },
                pb::DeliveryWait {
                    id: offset + 13,
                    kind: pb::delivery_wait::Kind::Tool.into(),
                    name: "read".into(),
                    call_id: Some("call-read".into()),
                    ..Default::default()
                },
                pb::DeliveryWait {
                    id: offset + 14,
                    kind: pb::delivery_wait::Kind::Observer.into(),
                    name: "background build".into(),
                    call_id: Some("call-build".into()),
                    operation_id: Some(offset + 104),
                    request: Some(offset + 62),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let expected = delivery::Snapshot {
            owner: owner.into(),
            generation: offset + 7,
            revision: offset + 9,
            inputs: vec![
                Input {
                    id: offset + 1,
                    generation: offset + 7,
                    origin: None,
                    preview: "queued human".into(),
                    operation_id: Some(offset + 101),
                    state: State::Queued,
                    record: None,
                    request: None,
                    reason: None,
                    blocked_by_action: Some(offset + 41),
                },
                Input {
                    id: offset + 2,
                    generation: offset + 7,
                    origin: Some(MessageOrigin::Runtime),
                    preview: "accepted runtime".into(),
                    operation_id: None,
                    state: State::Accepted,
                    record: Some(offset + 51),
                    request: None,
                    reason: None,
                    blocked_by_action: None,
                },
                Input {
                    id: offset + 3,
                    generation: offset + 6,
                    origin: Some(MessageOrigin::Compaction),
                    preview: "submitted compaction".into(),
                    operation_id: Some(offset + 103),
                    state: State::Submitted,
                    record: Some(offset + 53),
                    request: Some(offset + 61),
                    reason: None,
                    blocked_by_action: None,
                },
                Input {
                    id: offset + 4,
                    generation: offset + 5,
                    origin: Some(MessageOrigin::Agent),
                    preview: "discarded agent".into(),
                    operation_id: Some(offset + 104),
                    state: State::Discarded,
                    record: None,
                    request: None,
                    reason: Some("session changed before acceptance".into()),
                    blocked_by_action: None,
                },
            ],
            waits: vec![
                Wait {
                    id: offset + 11,
                    kind: WaitKind::Preparing,
                    name: "prepare request".into(),
                    call_id: None,
                    operation_id: None,
                    request: None,
                },
                Wait {
                    id: offset + 12,
                    kind: WaitKind::Provider,
                    name: "provider/work".into(),
                    call_id: None,
                    operation_id: None,
                    request: Some(offset + 61),
                },
                Wait {
                    id: offset + 13,
                    kind: WaitKind::Tool,
                    name: "read".into(),
                    call_id: Some("call-read".into()),
                    operation_id: None,
                    request: None,
                },
                Wait {
                    id: offset + 14,
                    kind: WaitKind::Observer,
                    name: "background build".into(),
                    call_id: Some("call-build".into()),
                    operation_id: Some(offset + 104),
                    request: Some(offset + 62),
                },
            ],
        };
        (wire, expected)
    }

    fn submit_queued(wire: &mut pb::Delivery, expected: &mut delivery::Snapshot, request: u64) {
        wire.revision += 1;
        expected.revision += 1;
        wire.inputs[0].state = pb::delivery_input::State::Submitted.into();
        expected.inputs[0].state = delivery::State::Submitted;
        wire.inputs[0].preview.clear();
        expected.inputs[0].preview.clear();
        wire.inputs[0].record = Some(701);
        expected.inputs[0].record = Some(701);
        wire.inputs[0].request = Some(request);
        expected.inputs[0].request = Some(request);
        wire.inputs[0].blocked_by_action = None;
        expected.inputs[0].blocked_by_action = None;
        wire.waits.remove(0);
        expected.waits.remove(0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn root_and_child_delivery_ledgers_survive_initial_live_and_replacement_watch() {
        let (mut root_wire, mut root_expected) = ledger("root-ledger", 100);
        let (mut child_wire, mut child_expected) = ledger("child-ledger", 200);
        let child = pb::AgentStatus {
            name: "worker".into(),
            parent: bruh_agents::ROOT.into(),
            ..Default::default()
        };
        let initial = snapshot(
            child.clone(),
            Some(root_wire.clone()),
            Some(child_wire.clone()),
        );
        let initial_state = State::from_snapshot(&initial).unwrap();
        assert_eq!(initial_state.delivery.as_ref(), Some(&root_expected));
        assert_eq!(
            initial_state.agent_deliveries.get("worker"),
            Some(&child_expected)
        );
        let fixture = TypedWatch::new(initial);
        let mut attached = Attached::open(fixture.client.clone(), "projection").await;
        assert_eq!(
            bruh_tui::link::Queue::delivery(attached.link.as_ref()),
            root_expected
        );
        assert_eq!(
            bruh_tui::link::AgentTable::delivery(attached.link.as_ref(), "worker"),
            Some(child_expected.clone())
        );

        submit_queued(&mut root_wire, &mut root_expected, 801);
        fixture.change(
            bruh_agents::ROOT,
            Change::Delivery(Box::new(root_wire.clone())),
        );
        attached.next().await;
        assert_eq!(
            bruh_tui::link::Queue::delivery(attached.link.as_ref()),
            root_expected
        );
        let change = attached
            .change(|change| matches!(change, Change::Delivery(_)))
            .await;
        assert!(matches!(change, Change::Delivery(value) if *value == root_wire));
        assert_eq!(
            bruh_tui::link::AgentTable::delivery(attached.link.as_ref(), "worker"),
            Some(child_expected.clone()),
            "root updates must not overwrite child diagnostics"
        );
        submit_queued(&mut child_wire, &mut child_expected, 802);
        child_wire.inputs[1].state = pb::delivery_input::State::Discarded.into();
        child_wire.inputs[1].reason = Some("cancelled before provider submission".into());
        child_expected.inputs[1].state = delivery::State::Discarded;
        child_expected.inputs[1].reason = Some("cancelled before provider submission".into());
        fixture.change("worker", Change::Delivery(Box::new(child_wire)));
        attached.next().await;
        assert_eq!(
            bruh_tui::link::AgentTable::delivery(attached.link.as_ref(), "worker"),
            Some(child_expected)
        );
        assert_eq!(
            bruh_tui::link::Queue::delivery(attached.link.as_ref()),
            root_expected
        );

        let (mut replacement_root, mut replacement_root_expected) =
            ledger("replacement-root-owner", 300);
        let (mut replacement_child, mut replacement_child_expected) =
            ledger("replacement-child-owner", 400);
        for (wire, expected) in [
            (&mut replacement_root, &mut replacement_root_expected),
            (&mut replacement_child, &mut replacement_child_expected),
        ] {
            wire.inputs.drain(..3);
            expected.inputs.drain(..3);
            wire.waits.clear();
            expected.waits.clear();
        }
        fixture.snapshot(snapshot(
            child,
            Some(replacement_root),
            Some(replacement_child),
        ));
        attached.next().await;
        assert_eq!(
            bruh_tui::link::Queue::delivery(attached.link.as_ref()),
            replacement_root_expected
        );
        assert_eq!(
            bruh_tui::link::AgentTable::delivery(attached.link.as_ref(), "worker"),
            Some(replacement_child_expected)
        );
        assert_eq!(
            bruh_tui::link::AgentTable::delivery(attached.link.as_ref(), "unknown"),
            None
        );
    }

    fn rich_status() -> pb::AgentStatus {
        pb::AgentStatus {
            name: "rich-worker".into(),
            parent: "coordinator".into(),
            depth: 3,
            state: pb::AgentState::Paused.into(),
            paused_reason: "needs approval from the human".into(),
            provider: bruh_web::provider_identity::to_proto(&ProviderId::new(
                "proxy-fixture",
                "remote-work",
            ))
            .into(),
            model: "rich-model".into(),
            effort: "deliberate".into(),
            cwd: "/daemon/project".into(),
            computer: Some("remote-computer".into()),
            tools: vec!["read".into(), "bash".into()],
            activity: pb::Call {
                tool: "read".into(),
                args: "{\"path\":\"README.md\"}".into(),
                ..Default::default()
            }
            .into(),
            turn_elapsed_ms: Some(5_500),
            turn_calls: Some(3),
            last_reply: Some("previous answer".into()),
            turns: Some(7),
            colour: Some(11),
            answering: vec!["root".into(), "requester-two".into()],
            journal: Some("/not-mounted-on-terminal/rich-worker.jsonl".into()),
            cost: pb::Cost {
                context: 12_345,
                output: 6_789,
                steps: 17,
                fresh_input: 11_111,
                cached_input: 22_222,
                cache_write: 3_333,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }
    fn assert_rich(
        entry: &bruh_agents::Entry,
        state: bruh_agents::State,
        elapsed_ms: u64,
        calls: usize,
        before: Instant,
    ) {
        assert_eq!(entry.name, "rich-worker");
        assert_eq!(entry.parent, "coordinator");
        assert_eq!(entry.depth, 3);
        assert_eq!(entry.state, state);
        assert_eq!(
            entry.provider,
            ProviderId::new("proxy-fixture", "remote-work")
        );
        assert_eq!(entry.model, "rich-model");
        assert_eq!(entry.effort.as_deref(), Some("deliberate"));
        assert_eq!(entry.cwd, Path::new("/daemon/project"));
        assert_eq!(entry.computer.as_deref(), Some("remote-computer"));
        assert_eq!(
            entry.tools.as_deref(),
            Some(["read".into(), "bash".into()].as_slice())
        );
        assert_eq!(
            entry.activity,
            Some(("read".into(), "{\"path\":\"README.md\"}".into()))
        );
        let (started, actual_calls) = entry.turn.expect("active turn metadata");
        assert_eq!(actual_calls, calls);
        let elapsed = started.elapsed();
        let reported = Duration::from_millis(elapsed_ms);
        assert!(
            elapsed >= reported,
            "turn elapsed was defaulted: {elapsed:?}"
        );
        assert!(
            elapsed <= reported + before.elapsed(),
            "turn was reconstructed outside its observation bounds: {elapsed:?}"
        );
        assert_eq!(entry.last_reply.as_deref(), Some("previous answer"));
        assert_eq!(entry.turns, 7);
        assert_eq!(entry.waiting, ["root", "requester-two"]);
        assert_eq!(entry.colour, 11);
        assert_eq!(
            entry.journal.as_deref(),
            Some(Path::new("/not-mounted-on-terminal/rich-worker.jsonl"))
        );
        assert_eq!(
            (
                entry.cost.context,
                entry.cost.output,
                entry.cost.steps,
                entry.cost.fresh_input,
                entry.cost.cached_input,
                entry.cost.cache_write
            ),
            (12_345, 6_789, 17, 11_111, 22_222, 3_333)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rich_agent_rows_keep_paused_running_and_idle_metadata_on_every_cache_path() {
        let mut status = rich_status();
        let initial = snapshot(status.clone(), None, None);
        let before = Instant::now();
        let state = State::from_snapshot(&initial).unwrap();
        assert_rich(
            &state.agents[0],
            bruh_agents::State::Paused("needs approval from the human".into()),
            5_500,
            3,
            before,
        );
        let fixture = TypedWatch::new(initial);
        let before = Instant::now();
        let mut attached = Attached::open(fixture.client.clone(), "projection").await;
        assert_rich(
            &attached.link.entries()[0],
            bruh_agents::State::Paused("needs approval from the human".into()),
            5_500,
            3,
            before,
        );
        status.state = pb::AgentState::Running.into();
        status.paused_reason.clear();
        status.turn_elapsed_ms = Some(1_750);
        status.turn_calls = Some(9);
        fixture.change("rich-worker", Change::Status(Box::new(status.clone())));
        let before = Instant::now();
        attached.next().await;
        assert_rich(
            &attached.link.entries()[0],
            bruh_agents::State::Running,
            1_750,
            9,
            before,
        );
        status.state = pb::AgentState::Paused.into();
        status.paused_reason = "waiting for clarification".into();
        status.turn_elapsed_ms = Some(250);
        status.turn_calls = Some(4);
        fixture.snapshot(snapshot(status.clone(), None, None));
        let before = Instant::now();
        attached.next().await;
        assert_rich(
            &attached.link.entries()[0],
            bruh_agents::State::Paused("waiting for clarification".into()),
            250,
            4,
            before,
        );
        status.state = pb::AgentState::Idle.into();
        status.paused_reason.clear();
        status.turn_elapsed_ms = None;
        status.turn_calls = None;
        status.activity = None.into();
        status.last_reply = Some("latest completed answer".into());
        status.turns = Some(8);
        status.computer = None;
        status.tools.clear();
        status.answering.clear();
        status.colour = Some(12);
        status.cost = pb::Cost {
            context: 234,
            output: 345,
            steps: 18,
            fresh_input: 456,
            cached_input: 567,
            cache_write: 678,
            ..Default::default()
        }
        .into();
        fixture.change("rich-worker", Change::Status(Box::new(status)));
        attached.next().await;
        let entries = attached.link.entries();
        let idle = &entries[0];
        assert_eq!(idle.state, bruh_agents::State::Idle);
        assert!(idle.turn.is_none() && idle.activity.is_none());
        assert_eq!(idle.last_reply.as_deref(), Some("latest completed answer"));
        assert_eq!(idle.turns, 8);
        assert_eq!(idle.computer, None);
        assert_eq!(idle.tools, None);
        assert!(idle.waiting.is_empty());
        assert_eq!(idle.colour, 12);
        assert_eq!(
            (
                idle.cost.context,
                idle.cost.output,
                idle.cost.steps,
                idle.cost.fresh_input,
                idle.cost.cached_input,
                idle.cost.cache_write
            ),
            (234, 345, 18, 456, 567, 678)
        );
    }

    fn display_entries(prefix: &str) -> Vec<pb::Entry> {
        let attachment = pb::Attachment {
            id: format!("{prefix}-upload"),
            name: format!("{prefix}-screenshot.png"),
            size: 1_024,
            media_type: "image/png".into(),
            ..Default::default()
        };
        let activity = pb::BrowserActivity {
            agent: "worker-browser".into(),
            steps: vec![
                format!("Click {prefix} Submit"),
                format!("Type {prefix} coupon"),
            ],
            total: 3,
            ..Default::default()
        };
        vec![
            pb::Message {
                role: pb::message::Role::User.into(),
                attachments: vec![attachment.clone()],
                ..Default::default()
            },
            pb::Message {
                role: pb::message::Role::User.into(),
                browser_activity: activity.clone().into(),
                ..Default::default()
            },
            pb::Message {
                role: pb::message::Role::User.into(),
                text: format!("{prefix} explanatory text"),
                attachments: vec![attachment],
                browser_activity: activity.into(),
                ..Default::default()
            },
        ]
        .into_iter()
        .map(|message| pb::Entry {
            kind: Some(EntryKind::Message(Box::new(message))),
            ..Default::default()
        })
        .collect()
    }
    /// The attachment- and activity-only messages, every one still there and
    /// as the host sent it, for the terminal to show.
    fn assert_display_items(items: &[pb::Entry], prefix: &str) {
        assert_eq!(items, display_entries(prefix).as_slice());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attachment_and_activity_only_messages_remain_visible_live_and_in_root_child_replay() {
        let initial_entries = display_entries("initial");
        let mut initial = snapshot(
            pb::AgentStatus {
                name: "worker".into(),
                parent: bruh_agents::ROOT.into(),
                ..Default::default()
            },
            None,
            None,
        );
        for agent in &mut initial.agents {
            agent.transcript = initial_entries.clone();
        }
        let initial_state = State::from_snapshot(&initial).unwrap();
        for name in [bruh_agents::ROOT, "worker"] {
            assert_display_items(&initial_state.transcripts[name].items, "initial");
        }
        let fixture = TypedWatch::new(initial);
        let mut attached = Attached::open(fixture.client.clone(), "projection").await;
        assert_display_items(&attached.replayed, "initial");
        assert_display_items(
            &attached.link.transcript("worker").unwrap().items,
            "initial",
        );
        let initial_items = attached.replayed.clone();
        let live_entries = display_entries("live");
        let mut root_live = Vec::new();
        for entry in &live_entries {
            fixture.change(bruh_agents::ROOT, Change::Entry(Box::new(entry.clone())));
            let change = attached
                .change(|change| matches!(change, Change::Entry(_)))
                .await;
            let Change::Entry(forwarded) = change else {
                unreachable!()
            };
            root_live.push(*forwarded);
            fixture.change("worker", Change::Entry(Box::new(entry.clone())));
            attached.next().await;
        }
        assert_display_items(&root_live, "live");
        let child_live = attached.link.transcript("worker").unwrap();
        assert_eq!(&child_live.items[..3], initial_items.as_slice());
        assert_eq!(&child_live.items[3..], root_live.as_slice());
        let mut replacement = snapshot(
            pb::AgentStatus {
                name: "worker".into(),
                parent: bruh_agents::ROOT.into(),
                ..Default::default()
            },
            None,
            None,
        );
        for agent in &mut replacement.agents {
            agent.transcript = live_entries.clone();
        }
        fixture.snapshot(replacement);
        attached.next().await;
        assert_eq!(attached.replayed, root_live);
        assert_eq!(
            attached.link.transcript(bruh_agents::ROOT).unwrap().items,
            root_live
        );
        assert_eq!(attached.link.transcript("worker").unwrap().items, root_live);
        assert_display_items(&attached.replayed, "live");
    }
}

fn opts() -> Opts {
    Opts {
        attach: true,
        socket: None,
        http: false,
        listen: None,
        server_cwd: None,
        allow_hosts: Vec::new(),
        provider: ProviderId::new("proxy-fixture", "work"),
        provider_explicit: true,
        model: Some("model-a".into()),
        model_explicit: true,
        effort: Some("low".into()),
        effort_explicit: true,
        session: None,
        resume: None,
        no_session: false,
        storage: crate::Storage::SqliteJsonl,
        think: false,
        plain: false,
        goal: false,
        browser: None,
        browser_profile: Some("/profiles/work browser".into()),
        browser_viewport: None,
        browser_headless: false,
        no_browser: true,
        no_desktop: true,
        no_phone: true,
        no_resume: false,
        no_secrets: false,
        only: None,
        no_context_files: true,
        project_skills: true,
        skills_dirs: Vec::new(),
        no_skills: true,
        classifier_model_url: None,
        classifier_model: "granite-guardian".into(),
        post: false,
        command: None,
        prompt: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_options_cross_generated_create_into_the_native_constructor() {
    let fixture = Fixture::new(json!([{ "text": "unused" }]), None).await;
    let mut opts = opts();
    let id = fixture
        .create(fixture.dir.path(), Some(conversation_options(&opts)))
        .await;
    assert!(!id.is_empty());
    let options = fixture.factory.options.lock().unwrap()[0].clone();
    assert_eq!(
        options.profile.as_known(),
        Some(pb::ConversationProfile::Terminal)
    );
    assert_eq!(
        bruh_web::provider_identity::from_proto(options.provider.as_option().unwrap()),
        opts.provider
    );
    assert_eq!(options.model, "model-a");
    assert_eq!(options.effort, "low");
    assert!(options.no_context_files && options.no_skills && options.project_skills);
    assert!(options.no_browser && options.no_desktop);
    assert_eq!(options.browser_profile, "/profiles/work browser");
    opts.provider_explicit = false;
    opts.model_explicit = false;
    opts.effort_explicit = false;
    fixture
        .create(fixture.dir.path(), Some(conversation_options(&opts)))
        .await;
    let inherited = fixture.factory.options.lock().unwrap()[1].clone();
    assert!(!inherited.provider.is_set());
    assert!(inherited.model.is_empty() && inherited.effort.is_empty());
    fixture.close().await;
}
