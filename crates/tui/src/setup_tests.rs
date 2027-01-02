use super::*;
use crate::tests::{LocalProviders, fake};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::VecDeque;
use std::sync::Mutex;

const KEY: &str = "sk-sentinel";

/// Answers saves from a script and records what it was sent.
#[derive(Default)]
struct Host {
    offer: pb::GetProviderSetupResponse,
    answers: Mutex<VecDeque<Saved>>,
    saves: Mutex<Vec<pb::SaveProviderSetupRequest>>,
    preparations: Mutex<Vec<bool>>,
    pending: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl link::Setup for Host {
    fn list(&self) -> BoxFuture<'static, Result<pb::GetProviderSetupResponse>> {
        let offer = self.offer.clone();
        Box::pin(async move { Ok(offer) })
    }
    fn prepare(
        &self,
        request: pb::PrepareProviderSetupRequest,
    ) -> BoxStream<'static, Result<pb::PrepareProviderSetupResponse>> {
        let mut calls = self.preparations.lock().unwrap();
        calls.push(request.install);
        if calls.len() == 3 {
            return Box::pin(futures_util::stream::iter([Err(anyhow::anyhow!(
                "Setup is busy"
            ))]));
        }
        let line = pb::SetupRequirement {
            text: "Local tool".into(),
            action: "Download from npm".into(),
            installable: true,
            met: calls.len() == 4,
            error: if calls.len() == 2 {
                "Download failed".into()
            } else {
                String::new()
            },
            ..Default::default()
        };
        Box::pin(futures_util::stream::iter([Ok(
            pb::PrepareProviderSetupResponse {
                requirements: vec![line],
                ..Default::default()
            },
        )]))
    }
    fn save(
        &self,
        request: pb::SaveProviderSetupRequest,
    ) -> BoxFuture<'static, Result<pb::SaveProviderSetupResponse>> {
        self.saves.lock().unwrap().push(request);
        let answer = self.answers.lock().unwrap().pop_front();
        let pending = self.pending.lock().unwrap().take();
        Box::pin(async move {
            let Some(answer) = answer else {
                let _guard = pending;
                return std::future::pending().await;
            };
            Ok(pb::SaveProviderSetupResponse {
                result: Some(answer),
                ..Default::default()
            })
        })
    }
}

fn row(kind: &str, label: &str, heading: &str, summary: &str) -> pb::SetupProvider {
    pb::SetupProvider {
        id: identity(kind).into(),
        label: label.into(),
        heading: heading.into(),
        summary: summary.into(),
        problem: format!("{kind}: not set up"),
        ..Default::default()
    }
}

fn identity(kind: &str) -> pb::ProviderIdentity {
    pb::ProviderIdentity {
        r#type: kind.into(),
        name: "default".into(),
        ..Default::default()
    }
}

fn host(answers: Vec<Saved>) -> Arc<Host> {
    let keyed = |kind: &str, label: &str, heading: &str, summary: &str| pb::SetupProvider {
        takes_key: true,
        key_url: format!("https://{kind}.example/keys"),
        ..row(kind, label, heading, summary)
    };
    let found = pb::SetupProvider {
        ready: true,
        found: "key in GEMINI_API_KEY".into(),
        ..keyed("gemini", "Gemini API", "Ready", "")
    };
    let server = pb::SetupProvider {
        address: Some("http://127.0.0.1:11434/v1".into()),
        ..keyed(
            "server",
            "Any OpenAI-compatible server",
            "Local or custom server",
            "Ollama, vLLM, a gateway",
        )
    };
    let providers = vec![
        found,
        keyed(
            "kimi",
            "Kimi Code",
            "Coding subscription",
            "Kimi membership",
        ),
        keyed("anthropic", "Anthropic API", "API key", "Paid by use"),
        keyed("deepseek", "DeepSeek API", "API key", "Paid by use"),
        server,
        row("plugin", "plugin", "Other", ""),
    ];
    Arc::new(Host {
        offer: pb::GetProviderSetupResponse {
            providers,
            credentials_path: "~/.bruh/credentials.json".into(),
            config_path: "~/.bruh/config.yaml".into(),
            ..Default::default()
        },
        answers: Mutex::new(answers.into()),
        ..Default::default()
    })
}

async fn open(host: &Arc<Host>, start: Option<&str>) -> Setup {
    let providers = Arc::new(LocalProviders(bruh_core::provider::Providers::new()));
    let start = start.map(ProviderId::default_instance);
    let mut setup = Setup::open(host.clone(), providers, start);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    setup
}

async fn advance(setup: &mut Setup) -> Step {
    tokio::time::timeout(Duration::from_secs(3), setup.changed())
        .await
        .expect("expected setup to advance")
}

fn drawn(setup: &mut Setup, width: u16, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|frame| setup.draw(frame)).unwrap();
    let buffer = term.backend().buffer();
    let line = |y| {
        let cells = (0..width).map(|x| buffer[(x, y)].symbol());
        cells.collect::<String>().trim_end().to_string()
    };
    (0..height).map(line).collect::<Vec<_>>().join("\n")
}

// Live fullscreen cards leave two columns on each side and occupy 85% of the height.
fn card(setup: &mut Setup, width: u16, height: u16) -> String {
    panel::compact(|| drawn(setup, width - 4, height * 85 / 100))
}

fn press(setup: &mut Setup, code: KeyCode) -> Step {
    setup.key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn control(setup: &mut Setup, c: char) -> Step {
    setup.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn saved(model: &str) -> Saved {
    Saved::Saved(Box::new(pb::SetupSaved {
        model: model.into(),
        ..Default::default()
    }))
}

fn problem(message: &str) -> Saved {
    Saved::Problem(Box::new(pb::SetupProblem {
        message: message.into(),
        ..Default::default()
    }))
}

#[tokio::test]
async fn one_screen_groups_providers_and_one_enter_takes_what_was_found() {
    let host = host(vec![saved("gemini-flash")]);
    let mut setup = open(&host, None).await;
    let shown = drawn(&mut setup, 80, 24);
    let places: Vec<_> = [
        "Ready",
        "› Gemini API",
        "key in GEMINI_API_KEY",
        "Coding subscription",
        "Kimi Code",
        "API key\n",
        "Anthropic API",
        "DeepSeek API",
        "Local or custom server",
        "Any OpenAI-compatible server",
        "Other",
        "Enter use",
    ]
    .iter()
    .map(|text| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("{text}:\n{shown}"))
    })
    .collect();
    assert!(places.is_sorted(), "{shown}");
    // Short and narrow: the row under the cursor stays in view.
    for _ in 0..9 {
        press(&mut setup, KeyCode::Down);
    }
    let shown = drawn(&mut setup, 40, 12);
    assert!(shown.contains("› plugin"), "{shown}");
    press(&mut setup, KeyCode::Home);

    let inbox = Arc::new(fake::Queue::new());
    let mut setup = setup.selecting(inbox.clone());
    press(&mut setup, KeyCode::Enter);
    let line = "Gemini API · gemini-flash · Ctrl-P: model";
    assert_eq!(
        advance(&mut setup).await,
        Step::Setup {
            action: 1,
            greeting: line.into(),
        }
    );
    assert_eq!(
        inbox.inbox.lock().unwrap().actions[0].action.as_option(),
        Some(&select_action(
            &ProviderId::default_instance("gemini"),
            "gemini-flash".into(),
            None
        ))
    );
    let done = setup.done().unwrap();
    assert_eq!(done.provider, ProviderId::default_instance("gemini"));
    let saves = host.saves.lock().unwrap();
    assert!(saves[0].select && saves[0].key.is_none() && saves[0].address.is_none());
}

#[tokio::test]
async fn selected_description_and_detected_account_match_the_name() {
    let host = host(vec![]);
    let mut setup = open(&host, None).await;
    for description in ["key in GEMINI_API_KEY", "Kimi membership"] {
        let mut term = Terminal::new(TestBackend::new(60, 16)).unwrap();
        term.draw(|frame| setup.draw(frame)).unwrap();
        let buffer = term.backend().buffer();
        let row = (0..16).find(|&y| buffer[(2, y)].symbol() == "›").unwrap();
        let name = &buffer[(4, row)];
        assert_eq!(name.bg, panel::SELECTION);
        assert!(!name.modifier.contains(ratatui::style::Modifier::DIM));
        let text: String = (0..60).map(|x| buffer[(x, row)].symbol()).collect();
        assert!(text.contains(description), "{text}");
        for x in 4..text.trim_end().chars().count() as u16 {
            assert_eq!(buffer[(x, row)].style(), name.style(), "{text}");
        }
        press(&mut setup, KeyCode::Down);
    }
}

#[tokio::test]
async fn server_hints_survive_a_refusal_and_resize_in_both_shells() {
    let host = host(vec![problem("wrong key")]);
    let mut setup = open(&host, Some("server")).await;
    for failed in [false, true] {
        if failed {
            press(&mut setup, KeyCode::Enter);
            assert_eq!(advance(&mut setup).await, Step::Stay);
        }
        for (width, height) in [(80, 24), (60, 16), (80, 24)] {
            let full = drawn(&mut setup, width, height);
            let card = card(&mut setup, width, height);
            for shown in [full, card] {
                let footer = shown.lines().find(|line| line.contains("Enter")).unwrap();
                let enter = if failed {
                    "Enter retry"
                } else {
                    "Enter check and start"
                };
                assert!(footer.contains(enter), "{shown}");
                assert!(footer.contains("Tab next"), "{shown}");
                assert!(footer.ends_with("Esc back"), "{shown}");
                assert_eq!(footer.contains("Ctrl-S save anyway"), failed, "{shown}");
            }
        }
    }
}

#[tokio::test]
async fn focused_server_key_survives_a_long_error_in_a_60_by_16_terminal() {
    let host = host(vec![
        problem("401 Unauthorized\nCheck the API key.\nTry again."),
        problem(&"Unauthorized\n".repeat(10)),
    ]);
    let mut setup = open(&host, Some("server")).await;
    press(&mut setup, KeyCode::Tab);
    setup.paste(KEY);
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    // The live fullscreen card has six body rows at 60×16.
    let card = |setup: &mut Setup| card(setup, 60, 16);
    let shown = card(&mut setup);
    assert!(shown.contains("✗ 401 Unauthorized"), "{shown}");
    assert!(
        shown.contains(&format!("API key  > {}▏", "•".repeat(KEY.len()))),
        "{shown}"
    );
    assert!(!shown.contains(KEY), "{shown}");
    press(&mut setup, KeyCode::Tab);
    assert!(card(&mut setup).contains("Address  >"));
    control(&mut setup, 'u');
    setup.paste("https://gateway.example.com/company/proxy gateway/v1");
    assert!(card(&mut setup).contains("gateway/v1▏"));
    press(&mut setup, KeyCode::Tab);
    setup.paste(&KEY.repeat(10));
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    let shown = card(&mut setup);
    assert!(shown.contains("✗ Unauthorized"), "{shown}");
    assert!(
        shown.contains("API key  >") && shown.contains("…▏"),
        "{shown}"
    );
    assert!(
        shown.contains("Address    https://gateway.example.com"),
        "{shown}"
    );
    assert!(!shown.contains(KEY), "{shown}");
    press(&mut setup, KeyCode::Left);
    assert!(card(&mut setup).contains("…▏•"));
}

#[tokio::test]
async fn a_key_only_form_leaves_five_rows_for_a_refusal_at_60_by_16() {
    let host = host(vec![problem(
        "401\nInvalid key\nAccount disabled\nContact support\nRequest a replacement",
    )]);
    let mut setup = open(&host, Some("deepseek")).await;
    setup.paste(KEY);
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    let shown = card(&mut setup, 60, 16);
    assert!(
        shown.contains("•▏") && shown.contains("Request a replacement"),
        "{shown}"
    );
}

#[tokio::test]
async fn a_key_is_masked_kept_after_a_refusal_and_can_be_saved_anyway() {
    let host = host(vec![problem("401: this key\nwas revoked"), saved("m")]);
    // --setup --provider starts on this one directly.
    let mut setup = open(&host, Some("deepseek")).await;
    let shown = drawn(&mut setup, 80, 24);
    assert!(shown.contains("DeepSeek API"), "{shown}");
    assert!(shown.contains("https://deepseek.example/keys"), "{shown}");
    assert!(
        shown.contains("Stored in ~/.bruh/credentials.json"),
        "{shown}"
    );
    assert!(!shown.contains("save anyway"), "{shown}");
    press(&mut setup, KeyCode::Enter);
    assert!(setup.work.is_none(), "nothing to check yet");
    setup.paste(&format!("{KEY}\n"));
    press(&mut setup, KeyCode::Enter);
    assert!(drawn(&mut setup, 80, 24).contains("Checking DeepSeek API"));
    assert_eq!(advance(&mut setup).await, Step::Stay);
    for (width, height) in [(80, 24), (40, 16)] {
        let shown = drawn(&mut setup, width, height);
        assert!(shown.contains("✗ 401: this key"), "{shown}");
        assert!(shown.contains("was revoked"), "{shown}");
        assert!(shown.contains(&"•".repeat(KEY.len())), "{shown}");
        assert!(!shown.contains(KEY), "{shown}");
    }
    assert!(drawn(&mut setup, 80, 24).contains("Ctrl-S save anyway"));
    control(&mut setup, 's');
    let Step::Said(line) = advance(&mut setup).await else {
        panic!("not saved");
    };
    assert!(line.contains("key in ~/.bruh/credentials.json"), "{line}");
    let saves = host.saves.lock().unwrap();
    assert_eq!(saves.len(), 2);
    for (save, unchecked) in saves.iter().zip([false, true]) {
        assert_eq!(save.key.as_deref(), Some(KEY));
        assert_eq!((save.unchecked, save.select), (unchecked, true));
    }
}

#[tokio::test]
async fn a_server_gets_an_address_and_only_its_own_key() {
    let choice = Saved::ChooseModel(Box::new(pb::SetupModels {
        models: vec!["llama".into(), "qwen-small".into(), "qwen-big".into()],
        ..Default::default()
    }));
    let host = host(vec![choice, problem("network down"), saved("qwen-big")]);
    let mut setup = open(&host, Some("server")).await;
    let shown = drawn(&mut setup, 80, 24);
    assert!(shown.contains("http://127.0.0.1:11434/v1"), "{shown}");
    assert!(shown.contains("Saved in ~/.bruh/config.yaml"), "{shown}");
    control(&mut setup, 'u');
    setup.paste("https://new.example/v1");
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    for c in "qwen".chars() {
        press(&mut setup, KeyCode::Char(c));
    }
    press(&mut setup, KeyCode::Down);
    let shown = drawn(&mut setup, 80, 24);
    assert!(
        shown.contains("› qwen-big") && !shown.contains("llama"),
        "{shown}"
    );
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    assert!(drawn(&mut setup, 80, 24).contains("Ctrl-S save anyway"));
    control(&mut setup, 's');
    assert!(matches!(advance(&mut setup).await, Step::Said(_)));
    let saves = host.saves.lock().unwrap();
    assert_eq!(saves[2].model, "qwen-big");
    assert!(saves[2].unchecked);
    for save in saves.iter() {
        assert_eq!(save.address.as_deref(), Some("https://new.example/v1"));
        assert_eq!(save.key.as_deref(), Some(""), "no key, said out loud");
    }
    assert_eq!(
        (saves[0].model.as_str(), saves[1].model.as_str()),
        ("", "qwen-big")
    );
}

#[tokio::test]
async fn a_server_move_waiting_for_restart_offers_only_a_recheck() {
    let mut host = host(Vec::new());
    let row = &mut Arc::get_mut(&mut host).unwrap().offer.providers[4];
    row.address = None;
    row.takes_key = false;
    row.problem = "Server address changed. Restart this host to use the new settings.".into();
    let mut setup = open(&host, Some("server")).await;
    let screen = drawn(&mut setup, 80, 24);
    assert!(
        screen.contains("Restart this host") && screen.contains("check again"),
        "{screen}"
    );
    assert!(
        !screen.contains("Address") && !screen.contains("API key"),
        "{screen}"
    );
    control(&mut setup, 's');
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    assert!(drawn(&mut setup, 80, 24).contains("› Any OpenAI-compatible server"));
    assert!(host.saves.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_recheck_cannot_accept_another_ready_account_if_its_provider_disappears() {
    let mut before = host(Vec::new());
    let row = &mut Arc::get_mut(&mut before).unwrap().offer.providers[4];
    row.address = None;
    row.takes_key = false;
    let mut setup = open(&before, Some("server")).await;
    assert!(drawn(&mut setup, 80, 24).contains("check again"));
    let mut after = host(Vec::new());
    Arc::get_mut(&mut after).unwrap().offer.providers.remove(4);
    setup.host = after.clone();
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    press(&mut setup, KeyCode::Enter);
    assert!(drawn(&mut setup, 80, 24).contains("Unknown provider server/default"));
    assert!(setup.work.is_none() && after.saves.lock().unwrap().is_empty());
}

#[tokio::test]
async fn requirements_need_confirmation_then_retry_and_continue_automatically() {
    let mut host = host(vec![saved("m")]);
    Arc::get_mut(&mut host)
        .unwrap()
        .offer
        .providers
        .last_mut()
        .unwrap()
        .requirements = true;
    let mut setup = open(&host, Some("plugin")).await;
    assert_eq!(advance(&mut setup).await, Step::Stay);
    assert!(drawn(&mut setup, 80, 24).contains("Download from npm"));
    assert_eq!(*host.preparations.lock().unwrap(), [false]);
    assert!(setup.asks());
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    let short = drawn(&mut setup, 80, 10);
    assert!(
        short.contains("Download failed") && short.contains("Enlarge terminal"),
        "{short}"
    );
    press(&mut setup, KeyCode::Enter);
    assert_eq!(*host.preparations.lock().unwrap(), [false, true]);
    assert!(drawn(&mut setup, 40, 16).contains("Download failed"));
    assert!(setup.asks());
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    let short = drawn(&mut setup, 80, 10);
    assert!(
        short.contains("Setup is busy") && !short.contains("Download failed"),
        "{short}"
    );
    press(&mut setup, KeyCode::Enter);
    assert_eq!(*host.preparations.lock().unwrap(), [false, true, true]);
    assert!(drawn(&mut setup, 80, 24).contains("Setup is busy"));
    assert!(setup.asks());
    press(&mut setup, KeyCode::Enter);
    assert_eq!(advance(&mut setup).await, Step::Stay);
    assert!(matches!(advance(&mut setup).await, Step::Said(_)));
    assert_eq!(
        *host.preparations.lock().unwrap(),
        [false, true, true, true]
    );
}

#[tokio::test]
async fn installation_needs_a_drawn_disclosure_even_after_a_resize() {
    let mut host = host(Vec::new());
    Arc::get_mut(&mut host)
        .unwrap()
        .offer
        .providers
        .last_mut()
        .unwrap()
        .requirements = true;
    let mut setup = open(&host, Some("plugin")).await;
    assert_eq!(advance(&mut setup).await, Step::Stay);
    let View::Requirements(lines) = &mut setup.view else {
        panic!("expected checklist")
    };
    lines[0].action = "Enter downloads the SDK bridge dependencies from npm".into();
    for i in 1..=4 {
        lines.insert(
            0,
            pb::SetupRequirement {
                met: true,
                text: format!("Passed {i}"),
                ..Default::default()
            },
        );
    }
    press(&mut setup, KeyCode::Enter);
    let roomy = drawn(&mut setup, 80, 24);
    assert!(
        roomy.contains("Passed 4") && roomy.contains("from npm"),
        "{roomy}"
    );
    assert!(setup.asks());
    let enter = || Event::Key(KeyCode::Enter.into());
    // Enter arrived first: no resize event and still the previous frame.
    setup.event(enter(), || Ok((20, 10)));
    assert_eq!(*host.preparations.lock().unwrap(), [false]);
    assert!(drawn(&mut setup, 80, 24).contains("from npm"));
    assert!(setup.asks());
    setup.event(Event::Resize(20, 10), || Ok((20, 10)));
    press(&mut setup, KeyCode::Enter);
    let tiny = drawn(&mut setup, 20, 10);
    assert!(
        tiny.contains("Enlarge terminal") && !tiny.contains("Enter install"),
        "{tiny}"
    );
    press(&mut setup, KeyCode::Enter);
    assert_eq!(*host.preparations.lock().unwrap(), [false]);
    let wrapped = drawn(&mut setup, 36, 16);
    assert!(
        wrapped.contains("Enter downloads") && wrapped.contains("from npm"),
        "{wrapped}"
    );
    let short = drawn(&mut setup, 80, 12);
    assert!(
        short.contains("✗ Local tool")
            && short.contains("from npm")
            && short.contains("Enter install"),
        "{short}"
    );
    assert!(setup.asks());
    setup.event(enter(), || Ok((80, 12)));
    assert_eq!(*host.preparations.lock().unwrap(), [false, true]);
}

#[tokio::test]
async fn a_selection_cannot_land_in_a_different_session() {
    let host = host(vec![saved("m")]);
    let inbox = Arc::new(fake::Queue::new());
    let mut setup = open(&host, None).await.selecting(inbox.clone());
    press(&mut setup, KeyCode::Enter);
    inbox.inbox.lock().unwrap().generation += 1;
    assert_eq!(advance(&mut setup).await, Step::Said(CHANGED.into()));
    assert!(inbox.inbox.lock().unwrap().actions.is_empty());
}

#[tokio::test]
async fn a_new_server_key_always_names_the_address_shown() {
    let mut host = host(vec![saved("m")]);
    Arc::get_mut(&mut host).unwrap().offer.providers[4].ready = true;
    let mut setup = open(&host, None).await;
    press(&mut setup, KeyCode::End);
    press(&mut setup, KeyCode::Up);
    press(&mut setup, KeyCode::Char('e'));
    press(&mut setup, KeyCode::Tab);
    setup.paste(KEY);
    let shown = drawn(&mut setup, 80, 24);
    assert!(!shown.contains(KEY) && shown.contains(&"•".repeat(KEY.len())));
    press(&mut setup, KeyCode::Enter);
    assert!(matches!(advance(&mut setup).await, Step::Said(_)));
    let saves = host.saves.lock().unwrap();
    assert_eq!(saves[0].key.as_deref(), Some(KEY));
    assert_eq!(
        saves[0].address.as_deref(),
        Some("http://127.0.0.1:11434/v1")
    );
}

#[tokio::test]
async fn changing_a_keyless_servers_address_sends_no_key() {
    let mut host = host(vec![saved("m")]);
    Arc::get_mut(&mut host).unwrap().offer.providers[4].takes_key = false;
    let mut setup = open(&host, Some("server")).await;
    control(&mut setup, 'u');
    setup.paste("https://other.example/v1");
    press(&mut setup, KeyCode::Enter);
    assert!(matches!(advance(&mut setup).await, Step::Said(_)));
    let saves = host.saves.lock().unwrap();
    assert!(saves[0].key.is_none());
    assert_eq!(
        saves[0].address.as_deref(),
        Some("https://other.example/v1")
    );
}

#[tokio::test]
async fn a_ready_provider_without_fields_can_retry_and_save_anyway() {
    let mut host = host(vec![problem("offline"), problem("offline"), saved("m")]);
    Arc::get_mut(&mut host).unwrap().offer.providers[0].takes_key = false;
    let mut setup = open(&host, None).await;
    for _ in 0..2 {
        press(&mut setup, KeyCode::Enter);
        assert_eq!(advance(&mut setup).await, Step::Stay);
        assert!(drawn(&mut setup, 80, 24).contains("Ctrl-S save anyway"));
    }
    control(&mut setup, 's');
    assert!(matches!(advance(&mut setup).await, Step::Said(_)));
    let saves = host.saves.lock().unwrap();
    assert_eq!(saves.len(), 3);
    assert!(!saves[1].unchecked && saves[2].unchecked);
}

#[tokio::test]
async fn sign_in_saves_only_after_success_and_dismissal() {
    use crate::tests::provider_dispatch::LoginOnly;
    for outcome in [None, Some(false), Some(true)] {
        let (complete, completion) = tokio::sync::oneshot::channel();
        let login = Arc::new(LoginOnly {
            url: Some("https://login.invalid/authorize"),
            submitted: Mutex::default(),
            completion: Mutex::new(Some(completion)),
        });
        let mut host = host(vec![saved("m")]);
        // The setup listing is fresher than LoginOnly’s cached dispatch/work.
        let provider = ProviderId::new("dispatch", "added");
        let id = pb::ProviderIdentity {
            name: "added".into(),
            ..identity("dispatch")
        };
        Arc::get_mut(&mut host).unwrap().offer.providers = vec![pb::SetupProvider {
            id: id.clone().into(),
            interactive_login: true,
            login_notice: Some("New account notice".into()),
            ..row("dispatch", "Dispatch", "Other", "")
        }];
        let mut setup = Setup::open(host.clone(), login.clone(), Some(provider));
        assert_eq!(advance(&mut setup).await, Step::Stay);
        assert_eq!(advance(&mut setup).await, Step::Stay);
        setup.paste(KEY);
        let shown = drawn(&mut setup, 80, 24);
        assert!(
            shown.contains("New account notice")
                && shown.contains("login.invalid")
                && shown.contains(&"•".repeat(KEY.len()))
                && !shown.contains(KEY),
            "{shown}"
        );
        if let Some(success) = outcome {
            press(&mut setup, KeyCode::Enter);
            assert!(futures_util::poll!(setup.changed()).is_pending());
            assert_eq!(login.submitted.lock().unwrap().as_slice(), [KEY]);
            if success {
                complete.send(()).unwrap();
            } else {
                drop(complete);
            }
            assert_eq!(advance(&mut setup).await, Step::Stay);
            let status = if success {
                "Sign-in complete"
            } else {
                "Sign-in failed"
            };
            assert!(drawn(&mut setup, 80, 24).contains(status));
        }
        assert!(host.saves.lock().unwrap().is_empty());
        press(&mut setup, KeyCode::Esc);
        if outcome == Some(true) {
            assert!(matches!(advance(&mut setup).await, Step::Said(_)));
            let saves = host.saves.lock().unwrap();
            assert_eq!(saves.len(), 1);
            assert_eq!(saves[0].provider.as_option(), Some(&id));
            assert!(saves[0].key.is_none());
        } else {
            assert!(host.saves.lock().unwrap().is_empty());
            assert!(setup.work.is_none());
        }
    }
}

#[tokio::test]
async fn leaving_drops_the_call_and_saves_nothing() {
    let host = host(Vec::new());
    let (guard, dropped) = tokio::sync::oneshot::channel();
    *host.pending.lock().unwrap() = Some(guard);
    let mut setup = open(&host, Some("anthropic")).await;
    setup.paste(KEY);
    press(&mut setup, KeyCode::Enter);
    assert!(futures_util::poll!(setup.changed()).is_pending());
    // What is typed while it checks is no change to what is checked.
    press(&mut setup, KeyCode::Char('x'));
    assert_eq!(press(&mut setup, KeyCode::Esc), Step::Stay);
    let shown = drawn(&mut setup, 80, 24);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), dropped)
            .await
            .unwrap()
            .is_err()
    );
    assert!(!shown.contains("Checking"), "{shown}");
    assert_eq!(shown.matches('•').count(), KEY.len());
    assert_eq!(press(&mut setup, KeyCode::Esc), Step::Stay);
    assert!(drawn(&mut setup, 80, 24).contains("› Anthropic API"));
    assert_eq!(press(&mut setup, KeyCode::Esc), Step::Close);
    assert!(setup.done().is_none());
}
