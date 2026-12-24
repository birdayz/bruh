//! What a host would list and answer for providers a test runs in this
//! process, in the protocol's terms: the terminal's view of them.

use std::sync::Arc;

use anyhow::Result;
use bruh_core::provider::{ProviderId, Providers};
use bruh_proto::pb;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;

pub(crate) struct LocalProviders(pub Providers);

impl LocalProviders {
    /// `providers` as `Options` carries the host's.
    pub(crate) fn of(providers: &Providers) -> Option<Arc<dyn crate::link::Providers>> {
        Some(Arc::new(Self(providers.clone())))
    }
}

fn identity(id: &ProviderId) -> pb::ProviderIdentity {
    pb::ProviderIdentity {
        r#type: id.kind.clone(),
        name: id.name.clone(),
        ..Default::default()
    }
}

impl crate::link::Providers for LocalProviders {
    fn list(&self) -> pb::ListProvidersResponse {
        pb::ListProvidersResponse {
            providers: self
                .0
                .names()
                .into_iter()
                .filter_map(|id| {
                    let provider = self.0.get(id)?;
                    Some(pb::Provider {
                        id: identity(id).into(),
                        available: provider.ready().is_ok(),
                        default_model: provider.default_model().into(),
                        ..Default::default()
                    })
                })
                .collect(),
            ..Default::default()
        }
    }

    fn refresh(&self) -> BoxFuture<'static, Result<pb::ListProvidersResponse>> {
        let list = self.list();
        Box::pin(async move { Ok(list) })
    }

    fn model_info(
        &self,
        provider: &ProviderId,
        model: &str,
    ) -> BoxFuture<'static, Result<pb::GetModelInfoResponse>> {
        let source = self.0.get(provider).cloned();
        let provider = provider.clone();
        let model = model.to_string();
        Box::pin(async move {
            let source = source.ok_or_else(|| anyhow::anyhow!("no provider `{provider}`"))?;
            if model.is_empty() {
                return Ok(pb::GetModelInfoResponse {
                    default_model: source.default_model().into(),
                    models: source.models().await,
                    unavailable_models: source
                        .unavailable_models()
                        .await
                        .into_iter()
                        .map(|model| pb::UnavailableModel {
                            name: model.name,
                            reason: model.reason,
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                });
            }
            let effort = source.effort_options(&model).await;
            Ok(pb::GetModelInfoResponse {
                default_model: source.default_model().into(),
                context_window: source.context_window(&model).await,
                efforts: effort.levels,
                default_effort: effort.default,
                display_name: source.model_display_name(&model).await,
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
        _: &ProviderId,
    ) -> BoxStream<'static, Result<pb::StartProviderLoginResponse>> {
        Box::pin(futures_util::stream::once(async {
            anyhow::bail!("no sign-in here")
        }))
    }

    fn submit_login(
        &self,
        _: String,
        _: String,
    ) -> BoxFuture<'static, Result<pb::SubmitProviderLoginResponse>> {
        Box::pin(async { anyhow::bail!("no sign-in here") })
    }
}
