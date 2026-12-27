//! Push-driven discovery shared by both SDK transports.
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bruh_core::ToolSet;
use rmcp::{
    ClientHandler, Peer, RoleClient,
    model::{
        ClientInfo, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability,
        FormElicitationCapability, ProtocolVersion, SubscriptionFilter, UrlElicitationCapability,
    },
    service::{NotificationContext, RequestContext},
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::elicitation::ElicitationRouter;
use crate::stdio::ListedTool;
use crate::{ConnectError, http::diagnostics::Diagnostics};

pub(crate) struct Handler {
    changed: watch::Sender<()>,
    elicitation: Option<(String, Arc<ElicitationRouter>)>,
}

pub(crate) struct Changes {
    signal: watch::Sender<()>,
    changed: watch::Receiver<()>,
    failed: Option<watch::Receiver<Option<String>>>,
}

impl Changes {
    pub(crate) fn check(&self) -> Result<(), ConnectError> {
        if let Some(summary) = self
            .failed
            .as_ref()
            .and_then(|failed| failed.borrow().clone())
        {
            return Err(ConnectError::new(summary));
        }
        Ok(())
    }
}

impl Handler {
    pub(crate) fn new() -> (Self, Changes) {
        Self::build(None)
    }

    pub(crate) fn with_elicitation(
        server: String,
        router: Arc<ElicitationRouter>,
    ) -> (Self, Changes) {
        Self::build(Some((server, router)))
    }

    fn build(elicitation: Option<(String, Arc<ElicitationRouter>)>) -> (Self, Changes) {
        let (changed, receiver) = watch::channel(());
        (
            Self {
                changed: changed.clone(),
                elicitation,
            },
            Changes {
                signal: changed,
                changed: receiver,
                failed: None,
            },
        )
    }
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientInfo {
        let mut info = ClientInfo::default();
        info.client_info.name = "bruh".into();
        info.client_info.version = env!("CARGO_PKG_VERSION").into();
        if self.elicitation.is_some() {
            info.capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new()),
            );
        }
        info
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, rmcp::ErrorData> {
        match &self.elicitation {
            Some((server, router)) => router.handle_elicitation(server, request).await,
            None => Ok(ElicitResult::new(ElicitationAction::Decline)),
        }
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        // Never await discovery here: the SDK reader must remain free to
        // deliver its response, and ongoing tools/call responses.
        self.changed.send_replace(());
    }
}

type Waiter = oneshot::Sender<Result<(), ConnectError>>;

#[derive(Default)]
pub(crate) struct Refresh {
    worker: Mutex<Option<JoinHandle<()>>>,
    subscription: Mutex<Option<JoinHandle<()>>>,
    /// On-demand rediscovery requests for the worker, once started.
    requests: Mutex<Option<mpsc::UnboundedSender<Waiter>>>,
}

/// Resolves once every requester has given up on its rediscovery.
async fn abandoned(waiters: &mut [Waiter]) {
    for waiter in waiters {
        waiter.closed().await;
    }
}

/// Turn off the SDK's response cache, which would answer `tools/list` itself for
/// the server's `ttlMs`, and with the expired list when a request fails.
/// Freshness is ours: see the catalog TTL.
pub(crate) async fn uncached(peer: &Peer<RoleClient>) {
    peer.set_response_cache_config(rmcp::service::ClientCacheConfig::disabled())
        .await;
}

impl Refresh {
    /// Ask the worker for a complete rediscovery. It shares the worker's single
    /// in-flight discovery with notifications; see [`crate::Connection::rediscover`].
    pub(crate) fn rediscover(&self) -> Option<crate::Rediscovery> {
        let requests = self.requests.lock().unwrap().clone()?;
        let (waiter, done) = oneshot::channel();
        // A stopped worker drops the waiter, which resolves as a failure.
        let _ = requests.send(waiter);
        Some(Box::pin(async move {
            done.await.unwrap_or_else(|_| {
                Err(ConnectError::new(
                    "MCP connection closed before its catalog refresh finished",
                ))
            })
        }))
    }

    /// Subscribe only when the negotiated protocol requires opt-in. Legacy
    /// initialization/version preference is deliberately unchanged. Called
    /// inside the complete setup deadline, before the first tools/list.
    pub(crate) async fn listen(
        &self,
        peer: &Peer<RoleClient>,
        changes: &mut Changes,
        diagnostics: Option<&Diagnostics>,
    ) -> Result<(), ConnectError> {
        let modern = peer.peer_info().is_some_and(|info| {
            info.protocol_version >= ProtocolVersion::V_2026_07_28
                && info
                    .capabilities
                    .tools
                    .as_ref()
                    .and_then(|tools| tools.list_changed)
                    == Some(true)
        });
        if !modern {
            return Ok(());
        }
        let mut subscription = match peer
            .listen_with_capacity(
                SubscriptionFilter::builder().tools_list_changed().build(),
                NonZeroUsize::new(32).unwrap(),
            )
            .await
        {
            Ok(subscription) => subscription,
            Err(error) => {
                if let Some(diagnostics) = diagnostics {
                    diagnostics
                        .service_error("subscriptions/listen", &error)
                        .await;
                }
                return Err(ConnectError::new("MCP tools subscription failed"));
            }
        };
        if subscription.acknowledged().tools_list_changed != Some(true) {
            return Err(ConnectError::new(
                "MCP tools subscription did not accept toolsListChanged",
            ));
        }
        let signal = changes.signal.clone();
        let (failed, failure) = watch::channel(None);
        changes.failed = Some(failure);
        let diagnostics = diagnostics.cloned();
        let task = tokio::spawn(async move {
            let error = loop {
                match subscription.next().await {
                    Ok(Some(_)) => {
                        signal.send_replace(());
                    }
                    Ok(None) => break None,
                    Err(error) => break Some(error),
                }
            };
            // Publish failure before potentially slow human diagnostic delivery.
            failed.send_replace(Some("MCP tools subscription ended or failed".into()));
            if let Some(diagnostics) = diagnostics {
                match error {
                    Some(error) => {
                        diagnostics
                            .service_error("subscriptions/listen", &error)
                            .await
                    }
                    None => {
                        diagnostics
                            .report(
                                "subscriptions/listen",
                                "MCP tools subscription ended".into(),
                            )
                            .await
                    }
                }
            }
        });
        *self.subscription.lock().unwrap() = Some(task);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        &self,
        id: String,
        peer: Peer<RoleClient>,
        mut changes: Changes,
        diagnostics: Option<Diagnostics>,
        mut previous: Vec<ListedTool>,
        build: impl Fn(Vec<ListedTool>) -> Option<ToolSet> + Send + Sync + 'static,
        fail: impl Fn(ConnectError) + Send + Sync + 'static,
    ) -> mpsc::Receiver<crate::Catalog> {
        let (updates, receiver) = mpsc::channel(1);
        let (requests, mut requested) = mpsc::unbounded_channel::<Waiter>();
        *self.requests.lock().unwrap() = Some(requests);
        let task = tokio::spawn(async move {
            // Dropping the receiver cancels even an in-flight discovery. The
            // watch coalesces arbitrary notification bursts into one follow-up.
            let refresh = async {
                loop {
                    // One pass serves a pending notification and every queued
                    // rediscovery request alike.
                    let mut waiters = Vec::new();
                    let notified = tokio::select! {
                        changed = changes.changed.changed() => match changed {
                            Ok(()) => true,
                            Err(_) => return,
                        },
                        Some(waiter) = requested.recv() => {
                            waiters.push(waiter);
                            let notified = changes.changed.has_changed().unwrap_or(false);
                            if notified {
                                changes.changed.borrow_and_update();
                            }
                            notified
                        }
                    };
                    while let Ok(waiter) = requested.try_recv() {
                        waiters.push(waiter);
                    }
                    let list = async {
                        tokio::time::timeout(
                            Duration::from_secs(20),
                            crate::http::list_with_diagnostics(&id, &peer, diagnostics.as_ref()),
                        )
                        .await
                        .unwrap_or_else(|_| Err(ConnectError::new("MCP catalog refresh timed out")))
                    };
                    // A request arriving from here on waits for the next pass:
                    // this list may predate the change it was made to pick up.
                    // A pass only requests asked for ends when they all give
                    // up: publishing it later would change a running turn.
                    let result = if notified {
                        Some(list.await)
                    } else {
                        tokio::select! {
                            result = list => Some(result),
                            _ = abandoned(&mut waiters) => None,
                        }
                    };
                    let Some(result) = result else {
                        continue;
                    };
                    match result {
                        Ok(listing) => {
                            // The key includes every translated definition and executor
                            // argument. This worker and its auth/fence belong to exactly
                            // one connection, and the channel preserves publication order.
                            let tools = if previous == listing.tools {
                                None
                            } else {
                                let Some(tools) = build(listing.tools.clone()) else {
                                    return;
                                };
                                Some(tools)
                            };
                            waiters.retain(|waiter| !waiter.is_closed());
                            if !notified && waiters.is_empty() {
                                continue;
                            }
                            if tools.is_some() {
                                previous = listing.tools;
                            }
                            let catalog = crate::Catalog {
                                tools,
                                waiters,
                                ttl: listing.ttl,
                            };
                            if updates.send(catalog).await.is_err() {
                                return;
                            }
                        }
                        // A notification's failed refresh degrades the
                        // connection; a requested one only reports it.
                        Err(error) if notified => {
                            fail(error);
                            return;
                        }
                        Err(error) => {
                            for waiter in waiters {
                                let _ = waiter.send(Err(error.clone()));
                            }
                        }
                    }
                }
            };
            let failure = async {
                let Some(failed) = changes.failed.as_mut() else {
                    return std::future::pending().await;
                };
                loop {
                    if let Some(summary) = failed.borrow().clone() {
                        return summary;
                    }
                    if failed.changed().await.is_err() {
                        return "MCP tools subscription monitor stopped".into();
                    }
                }
            };
            tokio::select! {
                biased;
                _ = updates.closed() => {},
                summary = failure => fail(ConnectError::new(summary)),
                _ = refresh => {},
            }
        });
        *self.worker.lock().unwrap() = Some(task);
        receiver
    }

    pub(crate) fn abort(&self) {
        for task in [&self.worker, &self.subscription] {
            if let Some(task) = task.lock().unwrap().as_ref() {
                task.abort();
            }
        }
    }

    pub(crate) async fn close(&self) {
        self.abort();
        for task in [&self.worker, &self.subscription] {
            let task = task.lock().unwrap().take();
            if let Some(task) = task {
                let _ = task.await;
            }
        }
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        for task in [&mut self.worker, &mut self.subscription] {
            if let Some(task) = task.get_mut().unwrap().take() {
                task.abort();
            }
        }
    }
}
