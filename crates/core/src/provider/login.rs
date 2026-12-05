//! Frontend-owned interaction for a provider's browser sign-in.

use std::future::Future;
use std::pin::Pin;

use anyhow::Result;
use tokio::sync::oneshot;

use super::ProviderId;

/// Invokes a provider-owned authentication flow, separate from model traffic.
/// Dropping the returned future cancels the caller's flow.
pub trait ProviderLogin: Send + Sync {
    fn supports(&self, provider: &ProviderId) -> bool;

    /// Refresh frontend-cached provider readiness before presenting a catalog or
    /// offering sign-in after a failure. In-process providers are already live.
    fn refresh(&self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    /// Inert, public guidance to show before authorization (never a secret).
    fn notice(&self, _provider: &ProviderId) -> Option<String> {
        None
    }

    /// Send at most one authorization URL and accept at most one optional
    /// manually supplied callback. The frontend owns display and cancellation.
    fn login(
        &self,
        provider: &ProviderId,
        url: oneshot::Sender<String>,
        manual: oneshot::Receiver<String>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>>;
}
