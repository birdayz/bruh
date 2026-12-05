//! A transient host login, owned by its initiating response stream. Dropping
//! that stream drops the provider future (including its loopback listener) and
//! invalidates the manual-input handle, without touching any conversation.

use std::{
    future::Future,
    net::IpAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use bruh_core::provider::{ProviderId, ProviderLogin};
use connectrpc::{ConnectError, ServiceStream};
use futures_util::StreamExt as _;
use subtle::ConstantTimeEq as _;
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::start_provider_login_response::Update;

const LIFETIME: Duration = Duration::from_secs(5 * 60);
const MAX_VALUE: usize = 8192;

#[derive(Default)]
pub(crate) struct Attempts(Arc<Mutex<Option<PendingInput>>>);

struct PendingInput {
    handle: String,
    native: bool,
    sender: Option<oneshot::Sender<String>>,
    deadline: Instant,
    shutdown: CancellationToken,
}

/// One slot across providers: their flows may share a loopback callback port.
struct Lease(Arc<Mutex<Option<PendingInput>>>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}

struct Attempt {
    login: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>,
    url: Option<oneshot::Receiver<String>>,
    handle: String,
    deadline: Instant,
    shutdown: CancellationToken,
    _lease: Lease,
}

impl Attempts {
    pub(crate) fn start(
        &self,
        login: &dyn ProviderLogin,
        provider: &ProviderId,
        native: bool,
        shutdown: CancellationToken,
    ) -> Result<ServiceStream<pb::StartProviderLoginResponse>, ConnectError> {
        if shutdown.is_cancelled() {
            return Err(ConnectError::unavailable("The daemon is shutting down"));
        }
        let (url_tx, url) = oneshot::channel();
        let (sender, manual) = oneshot::channel();
        let handle = Uuid::new_v4().simple().to_string();
        let deadline = Instant::now() + LIFETIME;
        let lease = {
            let mut active = self.0.lock().unwrap();
            if active.is_some() {
                return Err(ConnectError::resource_exhausted(
                    "Another provider sign-in is in progress",
                ));
            }
            *active = Some(PendingInput {
                handle: handle.clone(),
                native,
                sender: Some(sender),
                deadline,
                shutdown: shutdown.clone(),
            });
            Lease(self.0.clone())
        };
        let attempt = Attempt {
            login: login.login(provider, url_tx, manual),
            url: Some(url),
            handle,
            deadline,
            shutdown,
            _lease: lease,
        };
        Ok(futures_util::stream::unfold(
            Some(attempt),
            |attempt| async move { attempt?.next().await },
        )
        .boxed())
    }

    pub(crate) fn submit(
        &self,
        handle: &str,
        value: &str,
        native: bool,
    ) -> Result<(), ConnectError> {
        let no_attempt = || ConnectError::not_found("No such pending provider sign-in");
        if handle.len() != 32 {
            return Err(no_attempt());
        }
        if value.len() > MAX_VALUE {
            return Err(ConnectError::invalid_argument(
                "The redirect URL or code is too long",
            ));
        }
        let value = value.trim();
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(ConnectError::invalid_argument(
                "Paste one redirect URL or code",
            ));
        }
        let mut active = self.0.lock().unwrap();
        let pending = active
            .as_mut()
            .filter(|pending| {
                pending.native == native
                    && !pending.shutdown.is_cancelled()
                    && Instant::now() < pending.deadline
                    && bool::from(handle.as_bytes().ct_eq(pending.handle.as_bytes()))
            })
            .ok_or_else(no_attempt)?;
        let sender = pending.sender.take().ok_or_else(|| {
            ConnectError::failed_precondition("A redirect URL or code was already submitted")
        })?;
        sender.send(value.to_string()).map_err(|_| no_attempt())
    }
}

impl Attempt {
    async fn next(
        mut self,
    ) -> Option<(
        Result<pb::StartProviderLoginResponse, ConnectError>,
        Option<Self>,
    )> {
        loop {
            let result = tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => Err(ConnectError::canceled("The daemon is shutting down")),
                _ = tokio::time::sleep_until(self.deadline) => Err(ConnectError::deadline_exceeded("Provider sign-in timed out")),
                url = async { self.url.as_mut().unwrap().await }, if self.url.is_some() => {
                    self.url = None;
                    let Ok(url) = url else { continue };
                    if allowed_url(&url) {
                        let frame = update(Update::Authorization(Box::new(pb::ProviderLoginAuthorization {
                            url,
                            input_handle: self.handle.clone(),
                            ..Default::default()
                        })));
                        return Some((Ok(frame), Some(self)));
                    }
                    Err(ConnectError::failed_precondition("The provider returned an invalid authorization URL"))
                }
                // Provider errors can contain the authorization URL or the pasted code.
                done = &mut self.login => done
                    .map(|()| update(Update::Completed(Box::default())))
                    .map_err(|_| ConnectError::failed_precondition("Provider sign-in failed")),
            };
            // Revoke the handle and release the slot before reporting a terminal result.
            drop(self);
            return Some((result, None));
        }
    }
}

fn update(update: Update) -> pb::StartProviderLoginResponse {
    pb::StartProviderLoginResponse {
        update: Some(update),
        ..Default::default()
    }
}

fn allowed_url(url: &str) -> bool {
    if url.len() > MAX_VALUE || url.contains('\\') || url.chars().any(char::is_control) {
        return false;
    }
    let Ok(uri) = url.parse::<http::Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return false;
    }
    match uri.scheme_str() {
        Some("https") => true,
        Some("http") => {
            let host = authority.host();
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "provider_login_tests.rs"]
mod tests;
