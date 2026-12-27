//! Named selection around a provider leaf, without changing its wire identity.

use std::num::NonZeroU64;
use std::sync::Arc;

use async_trait::async_trait;

use super::quota::{QuotaRefresh, QuotaReport};
use super::{
    EffortOptions, OutputOptions, Provider, ProviderId, Request, RequestLimits, Response,
    UnavailableModel,
};
use crate::event::EventTx;

/// A configured, selectable instance of a provider implementation.
///
/// Its identity combines the leaf's stable [`Provider::kind`] with an instance
/// name. All operations and provider-owned Items pass through unchanged: naming
/// an instance never changes opaque provenance, retry/output policy, credentials
/// or caches. Separate accounts require separately configured leaves; wrapping a
/// shared leaf does not isolate its state.
#[derive(Clone)]
pub struct Instance {
    id: ProviderId,
    provider: Arc<dyn Provider>,
    require_ready: bool,
    max_request_bytes: Option<NonZeroU64>,
}

impl Instance {
    pub fn new(name: String, provider: Arc<dyn Provider>) -> Self {
        Self {
            id: ProviderId::new(provider.kind(), name),
            provider,
            require_ready: false,
            max_request_bytes: None,
        }
    }

    /// Lower the leaf's encoded request limit, for a gateway in front of it that
    /// accepts less. It never raises a limit the leaf declares.
    pub fn with_max_request_bytes(mut self, max: Option<NonZeroU64>) -> Self {
        self.max_request_bytes = max;
        self
    }

    /// Allow a frontend to open this instance for sign-in without allowing
    /// inference until the leaf is ready. This checks every transport attempt,
    /// including fallback and auxiliary calls, not just turn admission.
    pub fn with_readiness_guard(mut self) -> Self {
        self.require_ready = true;
        self
    }

    fn check_transport_ready(&self) -> anyhow::Result<()> {
        if self.require_ready {
            self.ready()?;
        }
        Ok(())
    }
}

#[async_trait]
impl Provider for Instance {
    fn name(&self) -> &str {
        self.provider.name()
    }

    fn kind(&self) -> &str {
        self.provider.kind()
    }

    fn id(&self) -> ProviderId {
        self.id.clone()
    }

    fn default_model(&self) -> &str {
        self.provider.default_model()
    }

    fn is_final_message(&self, model: &str, item: &crate::Item) -> bool {
        self.provider.is_final_message(model, item)
    }

    async fn quota(&self, refresh: QuotaRefresh) -> QuotaReport {
        self.provider.quota(refresh).await
    }

    async fn models(&self) -> Vec<String> {
        self.provider.models().await
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.provider.model_display_name(model).await
    }

    async fn unavailable_models(&self) -> Vec<UnavailableModel> {
        self.provider.unavailable_models().await
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        self.provider.context_window(model).await
    }

    async fn request_limits(&self, model: &str) -> RequestLimits {
        let mut limits = self.provider.request_limits(model).await;
        let max = self.max_request_bytes.map(NonZeroU64::get);
        limits.bytes = limits.bytes.into_iter().chain(max).min();
        limits
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.provider.effort_options(model).await
    }

    fn catalog_error(&self) -> Option<String> {
        self.provider.catalog_error()
    }

    fn efforts_from_catalog(&self) -> bool {
        self.provider.efforts_from_catalog()
    }

    fn ready(&self) -> anyhow::Result<()> {
        self.provider.ready()
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        self.provider.is_retryable(error)
    }

    fn retry_at(&self, error: &anyhow::Error) -> Option<tokio::time::Instant> {
        self.provider.retry_at(error)
    }

    fn retry_fallback(&self, error: &anyhow::Error) -> Option<&str> {
        self.provider.retry_fallback(error)
    }

    async fn stream_fallback(&self, req: Request<'_>, tx: &EventTx) -> anyhow::Result<Response> {
        self.check_transport_ready()?;
        self.provider.stream_fallback(req, tx).await
    }

    fn supports_json_schema(&self) -> bool {
        self.provider.supports_json_schema()
    }

    fn validate_output(&self, output: &OutputOptions) -> anyhow::Result<()> {
        self.provider.validate_output(output)
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> anyhow::Result<Response> {
        self.check_transport_ready()?;
        self.provider.stream(req, tx).await
    }
}

#[cfg(test)]
mod tests;
