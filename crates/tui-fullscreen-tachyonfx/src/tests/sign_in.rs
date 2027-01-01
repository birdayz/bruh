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
