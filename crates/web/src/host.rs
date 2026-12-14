//! The host at a glance, for the browser's home page: `WatchHost`.

use std::sync::Arc;
use std::time::Duration;

use connectrpc::{ConnectError, ServiceStream};
use futures_util::StreamExt;
use tokio::sync::watch;

use crate::Server;
use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::watch_host_response::Update;

type Servers = watch::Receiver<Arc<[pb::McpServer]>>;

impl Server {
    /// The host's MCP servers now, then whenever any changes, with a
    /// heartbeat every `heartbeat` while none does, until the server shuts
    /// down. A host without MCP sends an empty list.
    pub(crate) fn watch_host(
        &self,
        heartbeat: Duration,
    ) -> Result<ServiceStream<pb::WatchHostResponse>, ConnectError> {
        let permit = self
            .host_watchers
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                ConnectError::resource_exhausted("Too many home pages open in browsers")
            })?;
        let mut servers = self.factory.mcp().map(|mcp| mcp.subscribe());
        let first = servers
            .as_mut()
            .map(|servers| servers.borrow_and_update().clone())
            .unwrap_or_else(|| Arc::from([]));
        let ticks = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
        let shutdown = self.shutdown.clone();
        let state = (Some(first), servers, ticks, shutdown, permit);
        let stream = futures_util::stream::unfold(state, |mut state| async move {
            let (first, servers, ticks, shutdown, _permit) = &mut state;
            let update = match first.take() {
                Some(first) => list(&first),
                None => tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return None,
                    servers = changed(servers) => list(&servers),
                    _ = ticks.tick() => Update::Heartbeat(Box::default()),
                },
            };
            let next = pb::WatchHostResponse {
                update: Some(update),
                ..Default::default()
            };
            Some((Ok(next), state))
        });
        Ok(stream.boxed())
    }
}

fn list(servers: &[pb::McpServer]) -> Update {
    Update::Mcp(Box::new(pb::McpServerList {
        servers: servers.to_vec(),
        ..Default::default()
    }))
}

/// The servers once they next change; never, once the host stops publishing.
async fn changed(servers: &mut Option<Servers>) -> Arc<[pb::McpServer]> {
    if let Some(receiver) = servers {
        if receiver.changed().await.is_ok() {
            return receiver.borrow_and_update().clone();
        }
        *servers = None;
    }
    std::future::pending().await
}
