//! What a host would list and rename for journals a test keeps in a session
//! store of its own, in the protocol's terms: the terminal's view of them.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use bruh_core::session_store::{SessionInfo, SessionQuery, SessionStore};
use bruh_proto::pb;
use futures_util::future::BoxFuture;

pub(crate) struct LocalSessions(pub Arc<dyn SessionStore>);

impl LocalSessions {
    /// `store` as `Options` carries the host's catalog.
    pub(crate) fn of(store: Arc<dyn SessionStore>) -> Arc<dyn crate::link::Sessions> {
        Arc::new(Self(store))
    }
}

/// A conversation's id, as a host names it: its journal's name.
fn id(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    stem.strip_prefix("web-").unwrap_or(stem).to_string()
}

fn summary(info: SessionInfo) -> pb::ConversationSummary {
    pb::ConversationSummary {
        id: id(&info.path),
        title: info.name.clone().unwrap_or_default(),
        model: info.meta.model,
        activity: info.activity,
        revision: info.revision,
        cwd: info.meta.cwd,
        provider: pb::ProviderIdentity {
            r#type: info.meta.provider.kind,
            name: info.meta.provider.name,
            ..Default::default()
        }
        .into(),
        path: Some(info.path.display().to_string()),
        name: info.name,
        ..Default::default()
    }
}

fn every(store: &dyn SessionStore) -> Result<Vec<SessionInfo>> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = store.list(&SessionQuery {
            after,
            limit: 200,
            ..Default::default()
        })?;
        all.extend(page.sessions);
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(all),
        }
    }
}

impl crate::link::Sessions for LocalSessions {
    fn conversations(&self) -> BoxFuture<'static, Result<pb::ListConversationsResponse>> {
        let listed = every(self.0.as_ref());
        Box::pin(async move {
            Ok(pb::ListConversationsResponse {
                conversations: listed?.into_iter().map(summary).collect(),
                ..Default::default()
            })
        })
    }

    fn shown(&self) -> Option<pb::ConversationSummary> {
        None
    }

    fn rename(
        &self,
        request: pb::RenameConversationRequest,
    ) -> BoxFuture<'static, Result<pb::RenameConversationResponse>> {
        let renamed = (|| {
            let info = every(self.0.as_ref())?
                .into_iter()
                .find(|info| id(&info.path) == request.id)
                .ok_or_else(|| anyhow::anyhow!("no conversation `{}`", request.id))?;
            let title = (!request.title.is_empty()).then_some(request.title.as_str());
            let saved = self.0.rename(&info.path, request.revision, title)?;
            Ok(pb::RenameConversationResponse {
                title: saved.name.unwrap_or_default(),
                revision: saved.revision,
                ..Default::default()
            })
        })();
        Box::pin(async move { renamed })
    }
}
