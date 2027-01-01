//! Drive the production catalog and authentication routes, not picker setters.

use super::*;
use async_trait::async_trait;
use bruh_core::provider::{
    EffortOptions, Instance, Provider, Providers, Request, Response, UnavailableModel,
};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use ratatui::backend::TestBackend;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

#[derive(Debug, PartialEq, Eq)]
enum LeafCall {
    Ready,
    Models,
    Effort(String),
    Window(String),
    Label(String),
    Unavailable,
    Stream(String),
}

struct Leaf {
    model: String,
    label: String,
    effort: String,
    window: u64,
    ready: AtomicBool,
    empty_catalog: AtomicBool,
    fail_request: AtomicBool,
    calls: Mutex<Vec<LeafCall>>,
}

impl Leaf {
    fn new(name: &str, ready: bool, window: u64) -> Self {
        Self {
            model: format!("{name}-model"),
            label: format!("{name} account model"),
            effort: format!("{name}-effort"),
            window,
            ready: AtomicBool::new(ready),
            empty_catalog: AtomicBool::new(false),
            fail_request: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take_calls(&self) -> Vec<LeafCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl Provider for Leaf {
    fn name(&self) -> &str {
        "dispatch"
    }

    fn default_model(&self) -> &str {
        &self.model
    }

    fn ready(&self) -> Result<()> {
        self.calls.lock().unwrap().push(LeafCall::Ready);
        anyhow::ensure!(self.ready.load(Ordering::SeqCst), "account login expired");
        Ok(())
    }

    async fn models(&self) -> Vec<String> {
        self.calls.lock().unwrap().push(LeafCall::Models);
        if self.empty_catalog.load(Ordering::SeqCst) {
            Vec::new()
        } else {
            vec![self.model.clone()]
        }
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.calls
            .lock()
            .unwrap()
            .push(LeafCall::Effort(model.into()));
        EffortOptions {
            levels: vec![self.effort.clone()],
            default: Some(self.effort.clone()),
        }
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        self.calls
            .lock()
            .unwrap()
            .push(LeafCall::Window(model.into()));
        Some(self.window)
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.calls
            .lock()
            .unwrap()
            .push(LeafCall::Label(model.into()));
        Some(self.label.clone())
    }

    async fn unavailable_models(&self) -> Vec<UnavailableModel> {
        self.calls.lock().unwrap().push(LeafCall::Unavailable);
        vec![UnavailableModel {
            name: format!("{}-locked", self.model),
            reason: format!("{} account only", self.label),
        }]
    }

    async fn stream(&self, request: Request<'_>, _: &event::EventTx) -> Result<Response> {
        self.calls
            .lock()
            .unwrap()
            .push(LeafCall::Stream(request.model.into()));
        if self.fail_request.load(Ordering::SeqCst) {
            self.ready.store(false, Ordering::SeqCst);
            anyhow::bail!("account login expired during request");
        }
        Ok(Response {
            items: vec![Item::assistant(&self.label)],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

/// What the terminal asked the host.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostCall {
    List,
    ModelInfo(ProviderId, String),
    Login(ProviderId),
    Submit,
}

/// The host's view of the fixture's accounts, in the protocol's terms: it
/// reads each account's state without asking the account anything.
struct Host {
    leaves: Vec<(ProviderId, Arc<Leaf>)>,
    /// The one account the host can sign in to.
    supported: ProviderId,
    calls: Mutex<Vec<HostCall>>,
    /// Readiness the account has by the next listing: another viewer signed
    /// in meanwhile, say.
    refresh_to: Mutex<Option<bool>>,
    /// The host lists its accounts but cannot reach their catalogs.
    unreachable: AtomicBool,
}

impl Host {
    fn take_calls(&self) -> Vec<HostCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn record(&self, call: HostCall) {
        self.calls.lock().unwrap().push(call);
    }

    fn leaf(&self, id: &ProviderId) -> Option<Arc<Leaf>> {
        self.leaves
            .iter()
            .find(|(leaf, _)| leaf == id)
            .map(|(_, leaf)| leaf.clone())
    }
}

fn identity(id: &ProviderId) -> pb::ProviderIdentity {
    pb::ProviderIdentity {
        r#type: id.kind.clone(),
        name: id.name.clone(),
        ..Default::default()
    }
}

impl link::Providers for Host {
    fn list(&self) -> pb::ListProvidersResponse {
        pb::ListProvidersResponse {
            providers: self
                .leaves
                .iter()
                .map(|(id, leaf)| pb::Provider {
                    id: identity(id).into(),
                    available: leaf.ready.load(Ordering::SeqCst),
                    default_model: leaf.model.clone(),
                    interactive_login: *id == self.supported,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn refresh(&self) -> BoxFuture<'static, Result<pb::ListProvidersResponse>> {
        self.record(HostCall::List);
        if let Some(ready) = self.refresh_to.lock().unwrap().take()
            && let Some(leaf) = self.leaf(&self.supported)
        {
            leaf.ready.store(ready, Ordering::SeqCst);
        }
        let list = self.list();
        Box::pin(async move { Ok(list) })
    }

    fn model_info(
        &self,
        provider: &ProviderId,
        model: &str,
    ) -> BoxFuture<'static, Result<pb::GetModelInfoResponse>> {
        self.record(HostCall::ModelInfo(provider.clone(), model.into()));
        let leaf = self.leaf(provider);
        let model = model.to_string();
        let unreachable = self.unreachable.load(Ordering::SeqCst);
        Box::pin(async move {
            let leaf = leaf.ok_or_else(|| anyhow::anyhow!("no such provider"))?;
            anyhow::ensure!(!unreachable, "the host could not reach the provider");
            if model.is_empty() {
                return Ok(pb::GetModelInfoResponse {
                    default_model: leaf.model.clone(),
                    models: if leaf.empty_catalog.load(Ordering::SeqCst) {
                        Vec::new()
                    } else {
                        vec![leaf.model.clone()]
                    },
                    unavailable_models: vec![pb::UnavailableModel {
                        name: format!("{}-locked", leaf.model),
                        reason: format!("{} account only", leaf.label),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
            Ok(pb::GetModelInfoResponse {
                default_model: leaf.model.clone(),
                context_window: Some(leaf.window),
                efforts: vec![leaf.effort.clone()],
                default_effort: Some(leaf.effort.clone()),
                display_name: Some(leaf.label.clone()),
                ..Default::default()
            })
        })
    }

    fn quota(
        &self,
        _: &ProviderId,
        _: bool,
    ) -> BoxFuture<'static, Result<pb::GetProviderQuotaResponse>> {
        Box::pin(async { anyhow::bail!("no quota here") })
    }

    fn start_login(
        &self,
        provider: &ProviderId,
    ) -> BoxStream<'static, Result<pb::StartProviderLoginResponse>> {
        use pb::__buffa::oneof::start_provider_login_response::Update;
        self.record(HostCall::Login(provider.clone()));
        let authorization = pb::StartProviderLoginResponse {
            update: Some(Update::Authorization(Box::new(
                pb::ProviderLoginAuthorization {
                    url: format!("https://login.invalid/{provider}"),
                    input_handle: "handle".into(),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        let provider = provider.clone();
        let supported = self.supported.clone();
        let leaf = self.leaf(&provider);
        Box::pin(
            futures_util::stream::once(async move { Ok(authorization) }).chain(
                futures_util::stream::once(async move {
                    anyhow::ensure!(
                        provider == supported,
                        "wrong account authenticated: {provider}"
                    );
                    if let Some(leaf) = leaf {
                        leaf.ready.store(true, Ordering::SeqCst);
                    }
                    Ok(pb::StartProviderLoginResponse {
                        update: Some(Update::Completed(Box::default())),
                        ..Default::default()
                    })
                }),
            ),
        )
    }

    fn submit_login(
        &self,
        _: String,
        _: String,
    ) -> BoxFuture<'static, Result<pb::SubmitProviderLoginResponse>> {
        self.record(HostCall::Submit);
        Box::pin(async { Ok(pb::SubmitProviderLoginResponse::default()) })
    }
}

struct Fixture {
    /// The agent's providers.
    providers: Providers,
    default: Arc<Leaf>,
    work: Arc<Leaf>,
    default_id: ProviderId,
    work_id: ProviderId,
    host: Arc<Host>,
}

fn fixture(work_ready: bool) -> Fixture {
    let default = Arc::new(Leaf::new("default", true, 23_000));
    let work = Arc::new(Leaf::new("work", work_ready, 123_000));
    let default_id = ProviderId::new("dispatch", "default");
    let work_id = ProviderId::new("dispatch", "work");
    let mut providers = Providers::new();
    providers.register(Arc::new(Instance::new("default".into(), default.clone())));
    providers.register(Arc::new(Instance::new("work".into(), work.clone())));
    let host = Arc::new(Host {
        leaves: vec![
            (default_id.clone(), default.clone()),
            (work_id.clone(), work.clone()),
        ],
        supported: work_id.clone(),
        calls: Mutex::new(Vec::new()),
        refresh_to: Mutex::new(None),
        unreachable: AtomicBool::new(false),
    });
    Fixture {
        providers,
        default,
        work,
        default_id,
        work_id,
        host,
    }
}

impl Fixture {
    fn shown(&self) -> Option<Arc<dyn link::Providers>> {
        Some(self.host.clone())
    }
}

/// A host whose one provider signs in when the test says: with an
/// authorization URL first, or none.
pub(crate) struct LoginOnly {
    pub(crate) url: Option<&'static str>,
    pub(crate) submitted: Mutex<Vec<String>>,
    pub(crate) completion: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl link::Providers for LoginOnly {
    fn list(&self) -> pb::ListProvidersResponse {
        pb::ListProvidersResponse {
            providers: vec![pb::Provider {
                id: identity(&ProviderId::new("dispatch", "work")).into(),
                interactive_login: true,
                ..Default::default()
            }],
            ..Default::default()
        }
    }
    fn refresh(&self) -> BoxFuture<'static, Result<pb::ListProvidersResponse>> {
        let list = self.list();
        Box::pin(async move { Ok(list) })
    }
    fn model_info(
        &self,
        _: &ProviderId,
        _: &str,
    ) -> BoxFuture<'static, Result<pb::GetModelInfoResponse>> {
        Box::pin(async { anyhow::bail!("no catalog here") })
    }
    fn quota(
        &self,
        _: &ProviderId,
        _: bool,
    ) -> BoxFuture<'static, Result<pb::GetProviderQuotaResponse>> {
        Box::pin(async { anyhow::bail!("no quota here") })
    }
    fn start_login(
        &self,
        _: &ProviderId,
    ) -> BoxStream<'static, Result<pb::StartProviderLoginResponse>> {
        use pb::__buffa::oneof::start_provider_login_response::Update;
        let authorization = self.url.map(|url| {
            Ok(pb::StartProviderLoginResponse {
                update: Some(Update::Authorization(Box::new(
                    pb::ProviderLoginAuthorization {
                        url: url.into(),
                        input_handle: "handle".into(),
                        ..Default::default()
                    },
                ))),
                ..Default::default()
            })
        });
        let completion = self.completion.lock().unwrap().take().unwrap();
        Box::pin(
            futures_util::stream::iter(authorization).chain(futures_util::stream::once(
                async move {
                    completion.await?;
                    Ok(pb::StartProviderLoginResponse {
                        update: Some(Update::Completed(Box::default())),
                        ..Default::default()
                    })
                },
            )),
        )
    }
    fn submit_login(
        &self,
        _: String,
        value: String,
    ) -> BoxFuture<'static, Result<pb::SubmitProviderLoginResponse>> {
        self.submitted.lock().unwrap().push(value);
        Box::pin(async { Ok(pb::SubmitProviderLoginResponse::default()) })
    }
}

struct RecordingPanel {
    terminal: Terminal<TestBackend>,
    frames: mpsc::UnboundedSender<String>,
}

impl RecordingPanel {
    fn new() -> (Self, mpsc::UnboundedReceiver<String>) {
        let (frames, received) = mpsc::unbounded_channel();
        (
            Self {
                terminal: Terminal::new(TestBackend::new(120, 24)).unwrap(),
                frames,
            },
            received,
        )
    }
}

impl ProviderPanel for RecordingPanel {
    fn draw(&mut self, render: impl FnOnce(&mut ratatui::Frame)) -> Result<()> {
        self.terminal.draw(render)?;
        let buffer = self.terminal.backend().buffer();
        let text = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let _ = self.frames.send(text);
        Ok(())
    }
}

async fn frame_containing(frames: &mut mpsc::UnboundedReceiver<String>, needle: &str) -> String {
    loop {
        let frame = frames
            .recv()
            .await
            .expect("panel closed before expected frame");
        assert!(!frame.contains("login failed"), "{frame}");
        if frame.contains(needle) {
            return frame;
        }
    }
}

fn press(keyboard: &mpsc::UnboundedSender<std::io::Result<TermEvent>>, code: KeyCode) {
    keyboard
        .send(Ok(TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))))
        .unwrap();
}

#[tokio::test]
async fn initialization_loads_metadata_and_status_from_the_selected_named_instance() {
    for include_default in [true, false] {
        let fixture = fixture(true);
        let selected = fixture.providers.get(&fixture.work_id).unwrap().clone();
        let host = Arc::new(Host {
            leaves: if include_default {
                fixture.host.leaves.clone()
            } else {
                vec![(fixture.work_id.clone(), fixture.work.clone())]
            },
            supported: fixture.work_id.clone(),
            calls: Mutex::new(Vec::new()),
            refresh_to: Mutex::new(None),
            unreachable: AtomicBool::new(false),
        });
        let settings = bruh_core::action::Settings {
            provider: selected.id(),
            model: selected.default_model().into(),
            effort: None,
        };
        let queue = Arc::new(fake::Queue::with(
            None,
            Some(bruh_web::proto_conv::settings_to_proto(&settings)),
        ));
        let mut options = ui(false).opts;
        options.providers = Some(host.clone());
        let start = link_start(&[], settings.provider, &settings.model, queue);
        let mut ui = Ui::new(start, options, 160).await.unwrap();
        assert_eq!(ui.status.provider, fixture.work_id);
        assert_eq!(ui.status.model, "work-model");
        let loaded = tokio::time::timeout(Duration::from_secs(5), ui.metadata.rx.recv())
            .await
            .expect("initial metadata did not arrive")
            .expect("initial metadata loader closed");
        ui.fold_metadata(loaded);
        assert_eq!(ui.status.provider, fixture.work_id);
        assert_eq!(ui.status.model, "work-model");
        assert_eq!(ui.status.window, Some(123_000));
        assert_eq!(ui.status.effort, "work-effort");
        assert_eq!(
            ui.metadata.default_effort(&ui.inbox.snapshot()),
            Some("work-effort")
        );
        let status = flatten(&ui.status_line(160));
        assert!(status.contains("dispatch/work/work-model"), "{status}");
        assert!(status.contains("work-effort"), "{status}");
        assert_eq!(
            host.take_calls(),
            [HostCall::ModelInfo(
                fixture.work_id.clone(),
                "work-model".into()
            )]
        );
        assert!(fixture.work.take_calls().is_empty());
        assert!(fixture.default.take_calls().is_empty());
        assert!(ui.selection_saves.rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn catalog_queries_only_the_requested_full_pair_and_retains_its_metadata() {
    let fixture = fixture(true);
    let providers = fixture.shown().unwrap();
    let entry = listed(&providers.list(), &fixture.work_id).cloned();
    let (id, loaded) = load_catalog(providers.clone(), entry, fixture.work_id.clone()).await;
    assert_eq!(id, fixture.work_id);
    let CatalogLoad::Ready(choices, unavailable) = loaded else {
        panic!("named account catalog was not ready");
    };
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].id, fixture.work.model);
    assert_eq!(
        choices[0].info.display_name.as_ref(),
        Some(&fixture.work.label)
    );
    assert_eq!(
        choices[0].info.efforts.as_slice(),
        std::slice::from_ref(&fixture.work.effort)
    );
    assert_eq!(
        choices[0].info.default_effort.as_ref(),
        Some(&fixture.work.effort)
    );
    assert_eq!(unavailable[0].name, "work-model-locked");
    assert_eq!(
        fixture.host.take_calls(),
        [
            HostCall::ModelInfo(fixture.work_id.clone(), String::new()),
            HostCall::ModelInfo(fixture.work_id.clone(), fixture.work.model.clone()),
        ]
    );

    let missing = ProviderId::new("dispatch", "removed");
    let entry = listed(&providers.list(), &missing).cloned();
    let (id, loaded) = load_catalog(providers, entry, missing.clone()).await;
    assert_eq!(id, missing);
    assert!(matches!(loaded, CatalogLoad::Unavailable(_)));
    assert!(fixture.host.take_calls().is_empty());
    assert!(fixture.work.take_calls().is_empty());
    assert!(fixture.default.take_calls().is_empty());
}

/// A ready account whose catalog the host cannot give still offers its
/// configured default model, with nothing known about it.
#[tokio::test]
async fn a_catalog_the_host_cannot_give_still_offers_the_configured_default() {
    let fixture = fixture(true);
    fixture.host.unreachable.store(true, Ordering::SeqCst);
    let providers = fixture.shown().unwrap();
    let entry = listed(&providers.list(), &fixture.work_id).cloned();
    assert!(entry.as_ref().is_some_and(|entry| entry.available));
    let (id, loaded) = load_catalog(providers, entry, fixture.work_id.clone()).await;
    assert_eq!(id, fixture.work_id);
    let CatalogLoad::Ready(choices, unavailable) = loaded else {
        panic!("an unreachable catalog did not fall back to the default model");
    };
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].id, fixture.work.model);
    assert_eq!(choices[0].info, pb::GetModelInfoResponse::default());
    assert!(unavailable.is_empty());
    assert_eq!(
        fixture.host.take_calls(),
        [
            HostCall::ModelInfo(fixture.work_id.clone(), String::new()),
            HostCall::ModelInfo(fixture.work_id.clone(), fixture.work.model.clone()),
        ]
    );
}

#[tokio::test]
async fn catalog_login_support_is_checked_for_the_exact_unready_or_empty_instance() {
    for empty_catalog in [false, true] {
        let fixture = fixture(empty_catalog);
        fixture
            .work
            .empty_catalog
            .store(empty_catalog, Ordering::SeqCst);
        let providers = fixture.shown().unwrap();
        let entry = listed(&providers.list(), &fixture.work_id).cloned();
        let (id, loaded) = load_catalog(providers, entry, fixture.work_id.clone()).await;
        assert_eq!(id, fixture.work_id);
        assert!(matches!(loaded, CatalogLoad::Login));
        assert_eq!(
            fixture.host.take_calls(),
            if empty_catalog {
                vec![HostCall::ModelInfo(fixture.work_id.clone(), String::new())]
            } else {
                vec![]
            }
        );
        // An unready sibling the host cannot sign in to is unavailable, not a login.
        fixture.default.ready.store(false, Ordering::SeqCst);
        let providers = fixture.shown().unwrap();
        let entry = listed(&providers.list(), &fixture.default_id).cloned();
        let (_, loaded) = load_catalog(providers, entry, fixture.default_id.clone()).await;
        assert!(matches!(loaded, CatalogLoad::Unavailable(_)));
        assert!(fixture.work.take_calls().is_empty());
        assert!(fixture.default.take_calls().is_empty());
    }
}

#[tokio::test]
async fn ctrl_p_authenticates_and_reloads_only_the_selected_instance() {
    let fixture = fixture(false);
    let mut ui = ui(false);
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.opts.providers = fixture.shown();
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        Action::Pick
    ));
    let (panel, mut frames) = RecordingPanel::new();
    let (mut keys, keyboard) = Keys::scripted();
    let mut screen = Recorder::new(120);
    // The picker prioritizes queued keys over its lazy catalog futures. Enter
    // the still-loading account first, then acknowledge the actual login row.
    press(&keyboard, KeyCode::Enter);
    let route = ui.pick_with(&mut screen, &mut keys, move |_| Ok(panel));
    let human = async {
        let frame = frame_containing(&mut frames, "dispatch / work").await;
        assert!(
            frame.lines().any(
                |line| line.trim_matches(|c: char| c.is_whitespace() || c == '❯') == "dispatch"
            ),
            "{frame}"
        );
        assert!(!frame.contains("dispatch / default"), "{frame}");
        let frame = frame_containing(&mut frames, "login required").await;
        assert!(frame.contains("model · dispatch/work"), "{frame}");
        press(&keyboard, KeyCode::Enter);
        frame_containing(&mut frames, "Sign-in complete").await;
        press(&keyboard, KeyCode::Esc);
        let frame = frame_containing(&mut frames, "work account model [work-model]").await;
        assert!(!frame.contains("default-model"), "{frame}");
        press(&keyboard, KeyCode::Enter);
        frame_containing(&mut frames, "default (work-effort)").await;
        press(&keyboard, KeyCode::Down);
        press(&keyboard, KeyCode::Enter);
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(route, human) })
            .await
            .expect("picker/auth routing did not complete");
    result.unwrap();
    let actions = ui.inbox.snapshot().actions;
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0].action.as_option(),
        Some(&bruh_web::proto_conv::action_to_proto(
            &bruh_core::action::Action::Select {
                provider: fixture.work_id.clone(),
                model: fixture.work.model.clone(),
                effort: Some(fixture.work.effort.clone()),
            }
        ))
    );
    let calls = fixture.host.take_calls();
    let about = |id: &ProviderId| -> Vec<HostCall> {
        calls
            .iter()
            .filter(
                |call| matches!(call, HostCall::ModelInfo(of, _) | HostCall::Login(of) if of == id),
            )
            .cloned()
            .collect()
    };
    // Opening Ctrl-P lists readiness and loads every ready catalog once;
    // only the authenticated account is loaded after its sign-in, which
    // lists readiness again.
    assert_eq!(
        about(&fixture.work_id),
        [
            HostCall::Login(fixture.work_id.clone()),
            HostCall::ModelInfo(fixture.work_id.clone(), String::new()),
            HostCall::ModelInfo(fixture.work_id.clone(), fixture.work.model.clone()),
        ]
    );
    assert_eq!(
        about(&fixture.default_id),
        [
            HostCall::ModelInfo(fixture.default_id.clone(), String::new()),
            HostCall::ModelInfo(fixture.default_id.clone(), fixture.default.model.clone()),
        ]
    );
    assert_eq!(
        calls.iter().filter(|call| **call == HostCall::List).count(),
        2
    );
    assert!(!calls.contains(&HostCall::Submit));
    assert!(fixture.work.take_calls().is_empty());
    assert!(fixture.default.take_calls().is_empty());
}

#[tokio::test]
async fn request_failure_authenticates_the_failed_instance_not_its_ready_sibling() {
    let fixture = fixture(true);
    let mut ui = ui(false);
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.opts.providers = fixture.shown();
    let (root, mut news) = scripted();
    ui.root = Some(root);
    ui.inbox
        .push_user("a request whose credentials expire".into())
        .unwrap();
    // The host runs it on the work account, whose login expires meanwhile.
    news.send(link::News::Started(1));
    news.event(Event::Item(Item::user(
        "a request whose credentials expire",
    )));
    news.event(Event::Phase(Phase::AwaitingProvider));
    fixture.work.ready.store(false, Ordering::SeqCst);
    news.send(ended_news(
        Some("provider: account login expired during request".into()),
        None,
        Phase::Idle,
        Default::default(),
    ));
    let mut root = ui.root.take().unwrap();
    while let Ok(news) = root.news.try_recv() {
        ui.root_news(news, 120).unwrap();
    }
    drop(root);
    assert!(
        ui.sign_in_due,
        "request failure did not offer authentication"
    );
    assert!(fixture.default.take_calls().is_empty());
    assert!(fixture.host.take_calls().is_empty());
    assert!(!fixture.work.ready.load(Ordering::SeqCst));
    assert!(fixture.default.ready.load(Ordering::SeqCst));

    let (panel, mut frames) = RecordingPanel::new();
    let (mut keys, keyboard) = Keys::scripted();
    let mut screen = Recorder::new(120);
    let route = ui.offer_sign_in_with(&mut screen, &mut keys, move |_| Ok(panel));
    let human = async {
        let frame = frame_containing(&mut frames, "Sign-in complete").await;
        assert!(frame.contains("Sign in to dispatch/work"), "{frame}");
        assert!(!frame.contains("dispatch/default"), "{frame}");
        press(&keyboard, KeyCode::Esc);
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(route, human) })
            .await
            .expect("failure recovery sign-in did not finish");
    result.unwrap();
    assert!(fixture.work.take_calls().is_empty());
    assert!(fixture.default.take_calls().is_empty());
    assert_eq!(
        fixture.host.take_calls(),
        [
            HostCall::List,
            HostCall::Login(fixture.work_id.clone()),
            HostCall::List,
        ]
    );
    assert!(fixture.work.ready.load(Ordering::SeqCst));
    assert!(screen.text().contains("signed in to dispatch/work"));
}

#[tokio::test]
async fn sign_in_consumes_the_url_receiver_once_on_success_or_sender_closure() {
    for fixture_url in [None, Some("https://login.invalid/dispatch/work")] {
        let (complete, completion) = tokio::sync::oneshot::channel();
        let login: Arc<dyn link::Providers> = Arc::new(LoginOnly {
            url: fixture_url,
            submitted: Mutex::default(),
            completion: Mutex::new(Some(completion)),
        });
        let (mut panel, mut frames) = RecordingPanel::new();
        let (mut keys, keyboard) = Keys::scripted();
        let provider = ProviderId::new("dispatch", "work");
        let authentication = sign_in(&mut panel, &mut keys, &login, &provider);
        let control = async {
            frame_containing(&mut frames, "Starting sign-in").await;
            let after_url = if fixture_url.is_some() {
                "Finish signing in in the browser"
            } else {
                "Starting sign-in"
            };
            // A second frame acknowledges consumption of the URL result while
            // authentication remains held. An extra key forces another select
            // iteration before completion, including when no URL was sent:
            // then the sender closes only as authentication completes.
            if let Some(url) = fixture_url {
                let frame = frame_containing(&mut frames, after_url).await;
                assert!(frame.contains(url), "{frame}");
            }
            press(&keyboard, KeyCode::Left);
            frame_containing(&mut frames, after_url).await;
            complete.send(()).unwrap();
            frame_containing(&mut frames, "Sign-in complete").await;
            press(&keyboard, KeyCode::Esc);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(authentication, control)
        })
        .await
        .expect("authentication stopped responding after its URL result");
        result
            .unwrap()
            .expect("authentication was cancelled")
            .unwrap();
    }
}

#[tokio::test]
async fn completed_sign_in_consumes_queued_and_late_pastes_before_releasing_input() {
    const SENTINEL: &str = "never-send-this-provider-callback-to-chat";
    let (callback, completion) = tokio::sync::oneshot::channel();
    let login: Arc<dyn link::Providers> = Arc::new(LoginOnly {
        url: Some("https://login.invalid/authorize"),
        submitted: Mutex::default(),
        completion: Mutex::new(Some(completion)),
    });
    let (mut panel, mut frames) = RecordingPanel::new();
    let (mut keys, keyboard) = Keys::scripted();
    let provider = ProviderId::new("dispatch", "work");
    let authentication = sign_in(&mut panel, &mut keys, &login, &provider);
    let human = async {
        let send_callback = || {
            keyboard
                .send(Ok(TermEvent::Paste(SENTINEL.into())))
                .unwrap();
            press(&keyboard, KeyCode::Enter);
        };
        frame_containing(&mut frames, "Finish signing in in the browser").await;
        callback.send(()).unwrap();
        send_callback(); // Already queued when the provider finishes.
        let overtaken = frame_containing(&mut frames, "Sign-in complete").await;
        assert!(!overtaken.contains(SENTINEL), "{overtaken}");
        send_callback(); // A paste arriving after completion still belongs here.
        frame_containing(&mut frames, "Sign-in complete").await;
        press(&keyboard, KeyCode::Esc);
        send_callback(); // Even a queued tail behind the dismissal is discarded.
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(authentication, human)
    })
    .await
    .expect("sign-in stopped owning input before Esc");
    result.unwrap().unwrap().unwrap();
    press(&keyboard, KeyCode::Char('z'));
    assert_eq!(
        keys.read_event().await.unwrap().unwrap(),
        TermEvent::Key(KeyCode::Char('z').into())
    );
}

#[test]
fn root_entry_preserves_unset_effort_instead_of_its_resolved_display_label() {
    let fixture = fixture(true);
    let settings = |effort: Option<String>| {
        bruh_web::proto_conv::settings_to_proto(&bruh_core::action::Settings {
            provider: fixture.work_id.clone(),
            model: fixture.work.model.clone(),
            effort,
        })
    };
    let queue = Arc::new(fake::Queue::with(None, Some(settings(None))));
    let mut ui = ui(false);
    ui.inbox = queue.clone();
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.status.effort = fixture.work.effort.clone();
    assert_eq!(ui.root_entry().effort, "");
    queue.inbox.lock().unwrap().settings = settings(Some(fixture.work.effort.clone())).into();
    assert_eq!(ui.root_entry().effort, fixture.work.effort);
}

#[tokio::test]
async fn request_failure_refreshes_readiness_before_offering_sign_in() {
    let fixture = fixture(false);
    *fixture.host.refresh_to.lock().unwrap() = Some(true);
    let mut ui = ui(false);
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.opts.providers = fixture.shown();
    let (mut keys, _keyboard) = Keys::scripted();
    let mut screen = Recorder::new(120);
    ui.offer_sign_in_with(&mut screen, &mut keys, |_| -> Result<RecordingPanel> {
        panic!("a still-ready account must not open the login panel")
    })
    .await
    .unwrap();
    assert_eq!(fixture.host.take_calls(), [HostCall::List]);
    assert!(fixture.work.take_calls().is_empty());
    assert!(fixture.default.take_calls().is_empty());
}

#[tokio::test]
async fn the_picker_overlay_signs_in_and_loads_the_account() {
    use crate::overlays::{Overlay, Picker, Step};
    let fixture = fixture(false);
    let queue = Arc::new(fake::Queue::with(None, None));
    let mut picker = Picker::open(fixture.host.clone(), queue, &fixture.work_id).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let mut shown = |picker: &mut Picker| {
        terminal.draw(|frame| picker.draw(frame)).unwrap();
        let cells = &terminal.backend().buffer().content;
        cells.iter().map(|cell| cell.symbol()).collect::<String>()
    };
    async fn until(picker: &mut Picker, shown: &mut impl FnMut(&mut Picker) -> String, text: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !shown(picker).contains(text) {
                assert_eq!(picker.changed().await, Step::Stay);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never showed {text}"));
    }
    let press = |picker: &mut Picker, code| picker.key(KeyEvent::from(code));

    press(&mut picker, KeyCode::Enter);
    until(&mut picker, &mut shown, "login required").await;
    assert!(!picker.must_answer());

    // Cancelled, the picker is back and the attempt is gone.
    press(&mut picker, KeyCode::Enter);
    assert!(picker.must_answer() && shown(&mut picker).contains("Sign in to dispatch/work"));
    assert_eq!(press(&mut picker, KeyCode::Esc), Step::Stay);
    assert!(shown(&mut picker).contains("login required"));

    // Done, it stays until dismissed, then the account's models load.
    press(&mut picker, KeyCode::Enter);
    until(&mut picker, &mut shown, "Sign-in complete").await;
    assert!(picker.asks() && !picker.asks());
    picker.paste("a late callback");
    assert_eq!(press(&mut picker, KeyCode::Enter), Step::Stay);
    assert!(picker.must_answer());
    assert_eq!(press(&mut picker, KeyCode::Esc), Step::Stay);
    until(&mut picker, &mut shown, "work account model [work-model]").await;
}

#[tokio::test]
async fn a_sign_in_copies_its_url_submits_a_masked_code_and_says_how_it_ended() {
    use crate::overlays::{Overlay, SignIn, Step};
    let (fail, completion) = tokio::sync::oneshot::channel();
    let login = Arc::new(LoginOnly {
        url: Some("https://login.invalid/authorize"),
        submitted: Mutex::default(),
        completion: Mutex::new(Some(completion)),
    });
    let mut sign_in = SignIn::open(login.clone(), ProviderId::new("dispatch", "work"));
    let copy = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(sign_in.key(copy), Step::Stay);
    sign_in.changed().await;
    assert_eq!(
        sign_in.key(copy),
        Step::Copy("https://login.invalid/authorize".into())
    );
    sign_in.paste("callback");
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let mut shown = |sign_in: &mut SignIn| {
        terminal.draw(|frame| sign_in.draw(frame)).unwrap();
        let cells = &terminal.backend().buffer().content;
        cells.iter().map(|cell| cell.symbol()).collect::<String>()
    };
    let frame = shown(&mut sign_in);
    assert!(frame.contains("••••••••") && !frame.contains("callback"));
    assert_eq!(sign_in.key(KeyCode::Enter.into()), Step::Stay);
    assert!(shown(&mut sign_in).contains("Code submitted"));
    // The provider still refuses, after the code is in.
    tokio::time::timeout(Duration::from_secs(5), async {
        while login.submitted.lock().unwrap().is_empty() {
            let _ = tokio::time::timeout(Duration::from_millis(10), sign_in.changed()).await;
        }
    })
    .await
    .expect("the code was never submitted");
    assert_eq!(*login.submitted.lock().unwrap(), ["callback"]);
    drop(fail);
    sign_in.changed().await;
    assert!(shown(&mut sign_in).contains("Sign-in failed"));
    assert!(
        matches!(sign_in.key(KeyCode::Esc.into()), Step::Said(said) if said.contains("failed"))
    );
    assert!(sign_in.outcome().unwrap().is_err());
}
