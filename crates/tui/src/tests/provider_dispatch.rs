//! Drive the production catalog and authentication routes, not picker setters.

use super::*;
use async_trait::async_trait;
use bruh_core::provider::{Instance, Provider, Request, Response, UnavailableModel};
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

    fn catalog_calls(&self) -> Vec<LeafCall> {
        vec![
            LeafCall::Ready,
            LeafCall::Models,
            LeafCall::Effort(self.model.clone()),
            LeafCall::Label(self.model.clone()),
            LeafCall::Unavailable,
        ]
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

#[derive(Debug, PartialEq, Eq)]
enum LoginCall {
    Supports(ProviderId),
    Authenticate(ProviderId),
}

struct RecordingLogin {
    supported: ProviderId,
    leaf: Arc<Leaf>,
    calls: Mutex<Vec<LoginCall>>,
    refresh_to: Mutex<Option<bool>>,
}

impl ProviderLogin for RecordingLogin {
    fn supports(&self, provider: &ProviderId) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push(LoginCall::Supports(provider.clone()));
        provider == &self.supported
    }

    fn refresh(&self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            if let Some(ready) = self.refresh_to.lock().unwrap().take() {
                self.leaf.ready.store(ready, Ordering::SeqCst);
            }
            Ok(())
        })
    }

    fn login(
        &self,
        provider: &ProviderId,
        url: tokio::sync::oneshot::Sender<String>,
        _manual: tokio::sync::oneshot::Receiver<String>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        self.calls
            .lock()
            .unwrap()
            .push(LoginCall::Authenticate(provider.clone()));
        let _ = url.send(format!("https://login.invalid/{provider}"));
        let provider = provider.clone();
        let supported = self.supported.clone();
        let leaf = self.leaf.clone();
        Box::pin(async move {
            anyhow::ensure!(
                provider == supported,
                "wrong account authenticated: {provider}"
            );
            leaf.ready.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct Fixture {
    providers: Providers,
    default: Arc<Leaf>,
    work: Arc<Leaf>,
    work_id: ProviderId,
    login: Arc<RecordingLogin>,
}

fn fixture(work_ready: bool) -> Fixture {
    let default = Arc::new(Leaf::new("default", true, 23_000));
    let work = Arc::new(Leaf::new("work", work_ready, 123_000));
    let work_id = ProviderId::new("dispatch", "work");
    let mut providers = Providers::new();
    providers.register(Arc::new(Instance::new("default".into(), default.clone())));
    providers.register(Arc::new(Instance::new("work".into(), work.clone())));
    let login = Arc::new(RecordingLogin {
        supported: work_id.clone(),
        leaf: work.clone(),
        calls: Mutex::new(Vec::new()),
        refresh_to: Mutex::new(None),
    });
    Fixture {
        providers,
        default,
        work,
        work_id,
        login,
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
        let mut providers = Providers::new();
        if include_default {
            providers = fixture.providers.clone();
        } else {
            providers.register(selected.clone());
        }
        let mut agent = Agent::new(
            selected,
            bruh_core::Registry::new(),
            bruh_core::ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let mut options = ui(false).opts;
        options.providers = providers;
        options.provider_login = Some(fixture.login.clone());
        let mut ui = Ui::local(&mut agent, options, 160).await.unwrap();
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
            fixture.work.take_calls(),
            [
                LeafCall::Effort("work-model".into()),
                LeafCall::Window("work-model".into()),
            ]
        );
        assert!(fixture.default.take_calls().is_empty());
        assert!(fixture.login.calls.lock().unwrap().is_empty());
        assert!(ui.selection_saves.rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn catalog_queries_only_the_requested_full_pair_and_retains_its_metadata() {
    let fixture = fixture(true);
    let (id, loaded) = load_catalog(
        fixture.providers.clone(),
        Some(fixture.login.clone()),
        fixture.work_id.clone(),
    )
    .await;
    assert_eq!(id, fixture.work_id);
    let CatalogLoad::Ready(choices, unavailable) = loaded else {
        panic!("named account catalog was not ready");
    };
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].id, fixture.work.model);
    assert_eq!(choices[0].display_name.as_ref(), Some(&fixture.work.label));
    assert_eq!(
        choices[0].effort.levels.as_slice(),
        std::slice::from_ref(&fixture.work.effort)
    );
    assert_eq!(
        choices[0].effort.default.as_ref(),
        Some(&fixture.work.effort)
    );
    assert_eq!(unavailable[0].name, "work-model-locked");
    assert_eq!(fixture.work.take_calls(), fixture.work.catalog_calls());
    assert!(fixture.default.take_calls().is_empty());
    assert!(fixture.login.calls.lock().unwrap().is_empty());

    let missing = ProviderId::new("dispatch", "removed");
    let (id, loaded) = load_catalog(
        fixture.providers,
        Some(fixture.login.clone()),
        missing.clone(),
    )
    .await;
    assert_eq!(id, missing);
    assert!(matches!(loaded, CatalogLoad::Unavailable(_)));
    assert!(fixture.work.take_calls().is_empty());
    assert!(fixture.default.take_calls().is_empty());
    assert!(fixture.login.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_login_support_is_checked_for_the_exact_unready_or_empty_instance() {
    for empty_catalog in [false, true] {
        let fixture = fixture(empty_catalog);
        fixture
            .work
            .empty_catalog
            .store(empty_catalog, Ordering::SeqCst);
        let (id, loaded) = load_catalog(
            fixture.providers,
            Some(fixture.login.clone()),
            fixture.work_id.clone(),
        )
        .await;
        assert_eq!(id, fixture.work_id);
        assert!(matches!(loaded, CatalogLoad::Login));
        assert_eq!(
            fixture.work.take_calls(),
            if empty_catalog {
                vec![LeafCall::Ready, LeafCall::Models]
            } else {
                vec![LeafCall::Ready]
            }
        );
        assert!(fixture.default.take_calls().is_empty());
        assert_eq!(
            *fixture.login.calls.lock().unwrap(),
            [LoginCall::Supports(fixture.work_id)]
        );
    }
}

#[tokio::test]
async fn ctrl_p_authenticates_and_reloads_only_the_selected_instance() {
    let fixture = fixture(false);
    let mut ui = ui(false);
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.opts.providers = fixture.providers.clone();
    ui.opts.provider_login = Some(fixture.login.clone());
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
        actions[0].action,
        bruh_core::action::Action::Select {
            provider: fixture.work_id.clone(),
            model: fixture.work.model.clone(),
            effort: Some(fixture.work.effort.clone()),
        }
    );
    assert_eq!(
        *fixture.login.calls.lock().unwrap(),
        [
            LoginCall::Supports(fixture.work_id.clone()),
            LoginCall::Authenticate(fixture.work_id),
        ]
    );
    let mut expected = vec![LeafCall::Ready];
    expected.extend(fixture.work.catalog_calls());
    assert_eq!(fixture.work.take_calls(), expected);
    // Opening Ctrl-P loads every catalog once; only the authenticated account
    // gets a second readiness/catalog query after login.
    assert_eq!(
        fixture.default.take_calls(),
        fixture.default.catalog_calls()
    );
}

#[tokio::test]
async fn request_failure_authenticates_the_failed_instance_not_its_ready_sibling() {
    let fixture = fixture(true);
    fixture.work.fail_request.store(true, Ordering::SeqCst);
    let provider = fixture.providers.get(&fixture.work_id).unwrap().clone();
    let mut agent = Agent::new(
        provider,
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    agent.set_providers(fixture.providers.clone());
    let mut ui = ui(false);
    ui.inbox = Arc::new(agent.inbox());
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.opts.providers = fixture.providers;
    ui.opts.provider_login = Some(fixture.login.clone());
    let (mut root, driver) = bruh_core::driver::start_owned(agent);
    let driver = tokio::spawn(driver);
    ui.inbox
        .push_user("a request whose credentials expire".into())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let news = root
                .news
                .recv()
                .await
                .expect("driver ended before its request");
            let ended = matches!(news, bruh_core::driver::News::Ended(_));
            ui.root_news(news, 120).unwrap();
            if ended {
                break;
            }
        }
    })
    .await
    .expect("fixture request did not fail");
    drop(root);
    tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .unwrap()
        .unwrap();
    assert!(
        ui.sign_in_due,
        "request failure did not offer authentication"
    );
    assert!(
        fixture
            .work
            .take_calls()
            .contains(&LeafCall::Stream("work-model".into()))
    );
    assert!(fixture.default.take_calls().is_empty());
    assert!(fixture.login.calls.lock().unwrap().is_empty());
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
    assert_eq!(fixture.work.take_calls(), [LeafCall::Ready]);
    assert!(fixture.default.take_calls().is_empty());
    assert_eq!(
        *fixture.login.calls.lock().unwrap(),
        [
            LoginCall::Supports(fixture.work_id.clone()),
            LoginCall::Authenticate(fixture.work_id),
        ]
    );
    assert!(fixture.work.ready.load(Ordering::SeqCst));
    assert!(screen.text().contains("signed in to dispatch/work"));
}

#[tokio::test]
async fn sign_in_consumes_the_url_receiver_once_on_success_or_sender_closure() {
    struct HeldLogin {
        url: Option<&'static str>,
        completion: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl ProviderLogin for HeldLogin {
        fn supports(&self, _: &ProviderId) -> bool {
            true
        }

        fn login(
            &self,
            _: &ProviderId,
            url: tokio::sync::oneshot::Sender<String>,
            _manual: tokio::sync::oneshot::Receiver<String>,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
            if let Some(value) = self.url {
                url.send(value.into()).unwrap();
            } else {
                drop(url);
            }
            let completion = self.completion.lock().unwrap().take().unwrap();
            Box::pin(async move {
                completion.await?;
                Ok(())
            })
        }
    }

    for fixture_url in [None, Some("https://login.invalid/dispatch/work")] {
        let (complete, completion) = tokio::sync::oneshot::channel();
        let login = HeldLogin {
            url: fixture_url,
            completion: Mutex::new(Some(completion)),
        };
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
            // iteration before completion, including when no URL was sent.
            let frame = frame_containing(&mut frames, after_url).await;
            if let Some(url) = fixture_url {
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
    struct BrowserCallback(Mutex<Option<tokio::sync::oneshot::Receiver<()>>>);
    impl ProviderLogin for BrowserCallback {
        fn supports(&self, _: &ProviderId) -> bool {
            true
        }

        fn login(
            &self,
            _: &ProviderId,
            url: tokio::sync::oneshot::Sender<String>,
            _manual: tokio::sync::oneshot::Receiver<String>,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
            url.send("https://login.invalid/authorize".into()).unwrap();
            let callback = self.0.lock().unwrap().take().unwrap();
            Box::pin(async move { Ok(callback.await?) })
        }
    }

    const SENTINEL: &str = "never-send-this-provider-callback-to-chat";
    let (callback, completion) = tokio::sync::oneshot::channel();
    let login = BrowserCallback(Mutex::new(Some(completion)));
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
        keys.next().await.unwrap().unwrap(),
        TermEvent::Key(KeyCode::Char('z').into())
    );
}

#[test]
fn root_entry_preserves_unset_effort_instead_of_its_resolved_display_label() {
    let fixture = fixture(true);
    let mut agent = Agent::new(
        fixture.providers.get(&fixture.work_id).unwrap().clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let mut ui = ui(false);
    ui.inbox = Arc::new(agent.inbox());
    ui.status = Status::new(fixture.work_id, &fixture.work.model);
    ui.status.effort = fixture.work.effort.clone();
    assert_eq!(ui.root_entry().effort, None);
    agent.set_effort(Some(fixture.work.effort.clone())).unwrap();
    assert_eq!(ui.root_entry().effort, Some(fixture.work.effort.clone()));
}

#[tokio::test]
async fn request_failure_refreshes_readiness_before_offering_sign_in() {
    let fixture = fixture(false);
    *fixture.login.refresh_to.lock().unwrap() = Some(true);
    let mut ui = ui(false);
    ui.status = Status::new(fixture.work_id.clone(), &fixture.work.model);
    ui.opts.providers = fixture.providers;
    ui.opts.provider_login = Some(fixture.login.clone());
    let (mut keys, _keyboard) = Keys::scripted();
    let mut screen = Recorder::new(120);
    ui.offer_sign_in_with(&mut screen, &mut keys, |_| -> Result<RecordingPanel> {
        panic!("a still-ready account must not open the login panel")
    })
    .await
    .unwrap();
    assert_eq!(fixture.work.take_calls(), [LeafCall::Ready]);
    assert!(fixture.default.take_calls().is_empty());
    assert_eq!(
        *fixture.login.calls.lock().unwrap(),
        [LoginCall::Supports(fixture.work_id)]
    );
}
