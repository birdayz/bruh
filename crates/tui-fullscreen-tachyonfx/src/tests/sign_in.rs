//! The sign-in a failed turn calls for.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use bruh_tui::link;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;

use crate::Handles;

/// One provider with a login, ready or not.
struct Account(AtomicBool);

impl link::Providers for Account {
    fn list(&self) -> pb::ListProvidersResponse {
        let id = ProviderId::default_instance("mock");
        pb::ListProvidersResponse {
            providers: vec![pb::Provider {
                id: pb::ProviderIdentity {
                    r#type: id.kind,
                    name: id.name,
                    ..Default::default()
                }
                .into(),
                available: self.0.load(Ordering::SeqCst),
                interactive_login: true,
                login_notice: Some("What you type here improves the product. ".repeat(6)),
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
        unreachable!()
    }
    fn quota(
        &self,
        _: &ProviderId,
        _: bool,
    ) -> BoxFuture<'static, Result<pb::GetProviderQuotaResponse>> {
        unreachable!()
    }
    fn start_login(
        &self,
        _: &ProviderId,
    ) -> BoxStream<'static, Result<pb::StartProviderLoginResponse>> {
        use futures_util::StreamExt;
        use pb::__buffa::oneof::start_provider_login_response::Update;
        let authorization = pb::StartProviderLoginResponse {
            update: Some(Update::Authorization(Box::new(
                pb::ProviderLoginAuthorization {
                    // As long as Google's.
                    url: format!("https://login.test/{}END", "a".repeat(493)),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        Box::pin(
            futures_util::stream::iter([Ok(authorization)]).chain(futures_util::stream::pending()),
        )
    }
    fn submit_login(
        &self,
        _: String,
        _: String,
    ) -> BoxFuture<'static, Result<pb::SubmitProviderLoginResponse>> {
        unreachable!()
    }
}

#[tokio::test]
async fn a_live_installation_waits_for_the_compact_card_after_resize() {
    use bruh_tui::overlays::Overlay;
    use crossterm::event::{Event, KeyCode};

    struct Installer(AtomicBool);
    impl link::Setup for Installer {
        fn list(&self) -> BoxFuture<'static, Result<pb::GetProviderSetupResponse>> {
            Box::pin(async {
                Ok(pb::GetProviderSetupResponse {
                    providers: vec![pb::SetupProvider {
                        id: pb::ProviderIdentity {
                            r#type: "mock".into(),
                            name: "default".into(),
                            ..Default::default()
                        }
                        .into(),
                        label: "Test provider".into(),
                        requirements: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            })
        }
        fn prepare(
            &self,
            request: pb::PrepareProviderSetupRequest,
        ) -> BoxStream<'static, Result<pb::PrepareProviderSetupResponse>> {
            self.0.store(request.install, Ordering::SeqCst);
            Box::pin(futures_util::stream::iter([Ok(
                pb::PrepareProviderSetupResponse {
                    requirements: vec![pb::SetupRequirement {
                        installable: true,
                        text: "Missing SDK".into(),
                        action: "Enter downloads SDK from npm".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )]))
        }
        fn save(
            &self,
            _: pb::SaveProviderSetupRequest,
        ) -> BoxFuture<'static, Result<pb::SaveProviderSetupResponse>> {
            unreachable!()
        }
    }
    let host = Arc::new(Installer(AtomicBool::new(false)));
    let mut setup = bruh_tui::setup::Setup::open(
        host.clone(),
        Arc::new(Account(AtomicBool::new(false))),
        Some(ProviderId::default_instance("mock")),
    );
    setup.changed().await;
    setup.changed().await;
    let mut app = super::app();
    app.open_overlay(Box::new(setup));
    app.anims.clear();
    let mut card = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
    let mut tiny = ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 5)).unwrap();
    let enter = || super::key(KeyCode::Enter);
    assert!(super::draw(&mut app, &mut card).contains("from npm"));
    let area = card.get_frame().area();
    assert!(app.overlay.as_ref().unwrap().rect.width < area.width);
    assert!(app.overlay.as_mut().unwrap().panel.asks());
    crate::terminal_event(&mut app, enter(), area, || Ok((10, 5)));
    assert!(!host.0.load(Ordering::SeqCst));
    assert!(super::draw(&mut app, &mut card).contains("from npm"));
    assert!(app.overlay.as_mut().unwrap().panel.asks());
    app.event(Event::Resize(10, 5));
    app.event(enter());
    assert!(!host.0.load(Ordering::SeqCst));
    assert!(super::draw(&mut app, &mut card).contains("from npm"));
    assert!(app.overlay.as_mut().unwrap().panel.asks());
    super::draw(&mut app, &mut tiny);
    app.event(enter());
    assert!(!host.0.load(Ordering::SeqCst));
    assert!(super::draw(&mut app, &mut card).contains("from npm"));
    // A tick repainted the card before a queued Enter was read. The new
    // disclosure must first pass the loop's ask-and-drain boundary.
    crate::terminal_event(&mut app, enter(), area, || Ok((80, 12)));
    assert!(!host.0.load(Ordering::SeqCst));
    assert!(app.overlay.as_mut().unwrap().panel.asks());
    crate::terminal_event(&mut app, enter(), area, || Ok((80, 12)));
    assert!(host.0.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_failed_turn_offers_a_login_only_to_the_provider_that_still_wants_one() {
    let account = Arc::new(Account(AtomicBool::new(false)));
    let handles = Handles {
        providers: Some(account.clone()),
        ..super::names::handles()
    };
    let mut app = super::app();
    let provider = app.status.provider.clone();
    let other = ProviderId::default_instance("other");
    assert!(handles.readiness(&other).is_none(), "it has no login");

    // Ready by now, or no longer the provider shown: nothing to offer.
    account.0.store(true, Ordering::SeqCst);
    let (asked, list) = handles.readiness(&provider).unwrap();
    handles.offer_sign_in(&mut app, asked, list.await);
    assert!(app.overlay.is_none());
    account.0.store(false, Ordering::SeqCst);
    let (asked, list) = handles.readiness(&provider).unwrap();
    app.status.provider = other;
    handles.offer_sign_in(&mut app, asked, list.await);
    assert!(app.overlay.is_none() && !app.sign_in_due);
    app.status.provider = provider.clone();

    // An open panel stays; the offer waits for it.
    app.open_overlay(Box::new(bruh_tui::overlays::Help::open(Vec::new())));
    let (asked, list) = handles.readiness(&provider).unwrap();
    handles.offer_sign_in(&mut app, asked, list.await);
    assert_eq!(app.overlay.as_ref().unwrap().panel.name(), "help");
    assert!(app.sign_in_due);

    app.close_overlay();
    let (asked, list) = handles.readiness(&provider).unwrap();
    handles.offer_sign_in(&mut app, asked, list.await);
    assert_eq!(app.overlay.as_ref().unwrap().panel.name(), "sign-in");

    // On a short screen the URL is whole and the field for a code visible.
    let host = app.overlay.as_mut().unwrap();
    host.panel.changed().await;
    host.panel.paste("code");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    let shown = super::draw(&mut app, &mut terminal);
    assert!(
        shown.contains("aEND") && shown.contains("> ••••"),
        "{shown}"
    );
    assert!(shown.contains("What you type here"), "{shown}");
}
