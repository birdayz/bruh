//! Exact-instance binding and frontend drivers for browser sign-in.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, ensure};
use bruh_core::provider::{ProviderId, ProviderLogin};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

use super::{AuthFuture, Registration};

/// Interaction supplied by the frontend to an interactive provider login hook.
/// Send a URL, then race [`Self::manual_input`] with the provider's own callback.
/// The provider owns protocol, timeouts and credential persistence.
pub struct LoginFlow {
    url: Option<oneshot::Sender<String>>,
    manual: oneshot::Receiver<String>,
}

impl LoginFlow {
    /// Display an HTTPS URL (or loopback HTTP URL) in the requesting frontend.
    /// It is not a model-facing value and only one URL may be sent.
    pub fn show_url(&mut self, url: impl Into<String>) -> Result<()> {
        let url = url.into();
        ensure!(
            url.len() <= 8192 && !url.contains('\\') && !url.chars().any(char::is_control),
            "invalid provider login URL"
        );
        let parsed =
            reqwest::Url::parse(&url).map_err(|_| anyhow::anyhow!("invalid provider login URL"))?;
        let loopback = parsed.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            (parsed.scheme() == "https" || parsed.scheme() == "http" && loopback)
                && parsed.host_str().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none(),
            "provider login URL must be HTTPS (or loopback HTTP), without userinfo"
        );
        self.url
            .take()
            .context("provider login already sent an authorization URL")?
            .send(url)
            .map_err(|_| anyhow::anyhow!("provider login frontend disconnected"))
    }

    /// Wait for one manually supplied callback or code. A frontend without
    /// manual input may close its channel, yielding `None`.
    pub async fn manual_input(self) -> Result<Option<String>> {
        drop(self.url);
        Ok(self.manual.await.ok())
    }
}

pub(super) type Bindings = BTreeMap<ProviderId, (Arc<dyn Registration>, Value)>;

/// Sign-in bindings for the configured interactive instances. Clones share
/// them, so the provider reconciler's [`Self::replace`] reaches every frontend.
#[derive(Default, Clone)]
pub(super) struct ConfiguredLogins {
    entries: Arc<RwLock<Bindings>>,
    active: Arc<Mutex<BTreeSet<ProviderId>>>,
}

impl ConfiguredLogins {
    /// A login already running keeps the binding it started with.
    pub(super) fn replace(&self, bindings: Bindings) -> Bindings {
        std::mem::replace(
            &mut *self.entries.write().unwrap_or_else(|e| e.into_inner()),
            bindings,
        )
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries().is_empty()
    }

    fn entries(&self) -> std::sync::RwLockReadGuard<'_, Bindings> {
        self.entries.read().unwrap_or_else(|e| e.into_inner())
    }
}

struct ActiveLogin {
    id: ProviderId,
    active: Arc<Mutex<BTreeSet<ProviderId>>>,
}

impl Drop for ActiveLogin {
    fn drop(&mut self) {
        self.active.lock().unwrap().remove(&self.id);
    }
}

impl ProviderLogin for ConfiguredLogins {
    fn supports(&self, id: &ProviderId) -> bool {
        self.entries().contains_key(id)
    }

    fn notice(&self, id: &ProviderId) -> Option<String> {
        self.entries().get(id)?.0.login_notice().map(str::to_owned)
    }

    fn login(
        &self,
        id: &ProviderId,
        url: oneshot::Sender<String>,
        manual: oneshot::Receiver<String>,
    ) -> AuthFuture {
        let binding = self.entries().get(id).cloned();
        let active = self.active.clone();
        let id = id.clone();
        Box::pin(async move {
            let (kind, settings) = binding
                .with_context(|| format!("provider `{id}` does not support interactive login"))?;
            ensure!(
                active.lock().unwrap().insert(id.clone()),
                "provider `{id}` is already signing in"
            );
            let _guard = ActiveLogin {
                id: id.clone(),
                active,
            };
            // A provider error may interpolate the authorization URL or the
            // code. Do not retain it as a cause in anything a frontend sees.
            let failed = |_| anyhow::anyhow!("provider `{id}` sign-in failed");
            kind.interactive(
                &id,
                settings,
                LoginFlow {
                    url: Some(url),
                    manual,
                },
            )
            .map_err(failed)?
            .await
            .map_err(failed)
        })
    }
}

pub(super) async fn terminal(login: &dyn ProviderLogin, id: &ProviderId) -> Result<()> {
    if let Some(notice) = login.notice(id) {
        eprintln!(
            "{notice}
"
        );
    }
    let (url, link) = oneshot::channel();
    let (manual, code) = oneshot::channel();
    let mut auth = login.login(id, url, code);
    let url = tokio::select! {
        result = &mut auth => return result,
        url = link => match url {
            Ok(url) => url,
            Err(_) => {
                drop(manual);
                return auth.await;
            }
        },
    };
    eprintln!(
        "Open this URL to sign in to {id}:
{url}"
    );
    if let Err(error) = crate::open_browser(&url) {
        eprintln!("Could not open a browser ({error}); open the URL above manually.");
    }
    eprintln!("If the browser is on another machine, paste the final redirect URL or code:");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    tokio::select! {
        result = &mut auth => result,
        line = lines.next_line() => {
            if let Some(line) = line? {
                let _ = manual.send(line);
            } else {
                drop(manual);
            }
            auth.await
        }
    }
}
