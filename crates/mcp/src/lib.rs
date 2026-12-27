//! MCP desired-state reconciliation.
//!
//! Protocol transports implement [`Connector`]. This crate owns the live map:
//! removals revoke reactive tool sources immediately, additions initialize in
//! parallel, and every late completion is fenced by server generation.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
#[cfg(test)]
use bruh_config::StdioMcpServer;
use bruh_config::{Config, ConfigHandle, Mcp, McpServer};
use bruh_core::{CatalogRefresher, Exposure, Registry, ToolSet};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

/// How long a model step waits for one server's TTL rediscovery.
const TTL_REFRESH_BOUND: Duration = Duration::from_secs(5);
/// Bound the initial authorization snapshot independently of transport setup.
const AUTH_PREFLIGHT_BOUND: Duration = Duration::from_secs(5);

mod catalog;
#[cfg(test)]
mod catalog_tests;
#[cfg(all(test, unix))]
mod child_agent_tests;
pub mod elicitation;
mod http;
mod oauth;
mod output;
#[cfg(test)]
mod sdk_contract_tests;
mod shared;
mod stdio;
pub use elicitation::{ElicitationRouter, ElicitationTools};
pub use http::HttpConnector;
pub use shared::Mount;
pub use stdio::StdioConnector;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    summary: String,
    authorization_required: bool,
}

impl ConnectError {
    pub fn authorization(summary: impl Into<String>) -> Self {
        Self {
            summary: bounded(summary.into()),
            authorization_required: true,
        }
    }

    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: bounded(summary.into()),
            authorization_required: false,
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

impl std::error::Error for ConnectError {}

/// The resource behind one successfully initialized MCP session.
#[async_trait]
pub trait Connection: Send + Sync + 'static {
    /// Fence calls synchronously at the desired-state revocation boundary.
    fn revoke(&self) {}
    /// A synchronous fence shared by revocation and complete publication.
    /// Dynamic connectors must return their connection's fence and revoke it
    /// before reporting connection loss or revocation.
    fn publication_fence(&self) -> Option<&PublicationFence> {
        None
    }
    fn authenticated(&self) -> bool {
        false
    }
    /// Rediscover the complete catalog now, through the same serialized
    /// discovery and acknowledged publication as a `list_changed` refresh.
    /// Resolves once discovery has been acknowledged, or with the failure;
    /// a failure leaves the connection and its published catalog alone.
    /// Dropping the future gives up: a pass only it asked for is cancelled.
    /// `None` when this connection cannot rediscover on demand.
    fn rediscover(&self) -> Option<Rediscovery> {
        None
    }
    /// Stop and reap resources after revocation.
    async fn close(&self);
}

/// A pending on-demand rediscovery; see [`Connection::rediscover`].
pub type Rediscovery = Pin<Box<dyn Future<Output = Result<(), ConnectError>> + Send>>;

/// One complete discovery result from a connection's worker.
pub struct Catalog {
    /// `None` acknowledges an unchanged catalog on this SDK connection.
    tools: Option<ToolSet>,
    /// Rediscovery requests settled after the reconciler acknowledges the result.
    waiters: Vec<oneshot::Sender<Result<(), ConnectError>>>,
    /// The server's `ttlMs` for this catalog; see [`Connected::with_ttl`].
    ttl: Option<Duration>,
}

impl From<ToolSet> for Catalog {
    fn from(tools: ToolSet) -> Self {
        Self {
            tools: Some(tools),
            waiters: Vec::new(),
            ttl: None,
        }
    }
}

impl Catalog {
    /// The server's `ttlMs` for this catalog; see [`Connected::with_ttl`].
    pub fn with_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.ttl = ttl;
        self
    }
}

/// Linearizes a catalog replacement (including READY status) with revocation.
/// Once revoked, even a replacement queued earlier cannot publish.
#[derive(Default)]
pub struct PublicationFence {
    closed: std::sync::Mutex<bool>,
}

impl PublicationFence {
    pub fn revoke(&self) {
        *self.closed.lock().unwrap() = true;
    }

    fn while_live<R>(&self, publish: impl FnOnce() -> R) -> Option<R> {
        let closed = self.closed.lock().unwrap();
        if *closed { None } else { Some(publish()) }
    }
}

pub struct Connected {
    tools: ToolSet,
    connection: Arc<dyn Connection>,
    health: Option<watch::Receiver<Option<String>>>,
    catalogs: Option<mpsc::Receiver<Catalog>>,
    ttl: Option<Duration>,
}

impl Connected {
    pub fn new(tools: ToolSet, connection: Arc<dyn Connection>) -> Self {
        Self {
            tools,
            connection,
            health: None,
            catalogs: None,
            ttl: None,
        }
    }

    /// How long the server said this catalog stays fresh (`ttlMs`). It
    /// shortens the configured catalog TTL; `None` leaves the configured one.
    pub fn with_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.ttl = ttl;
        self
    }

    /// Complete discovery results from this connection. The bounded sender
    /// provides backpressure; closing it reports connection loss. Independent
    /// of the optional health watcher, and fenced again before publication.
    pub fn with_catalogs(mut self, catalogs: mpsc::Receiver<Catalog>) -> Self {
        self.catalogs = Some(catalogs);
        self
    }

    pub fn with_health(mut self, health: watch::Receiver<Option<String>>) -> Self {
        self.health = Some(health);
        self
    }
}

pub struct Cancellation {
    cancelled: Option<oneshot::Receiver<()>>,
}

impl Cancellation {
    pub fn pending() -> Self {
        Self { cancelled: None }
    }

    fn from_receiver(cancelled: oneshot::Receiver<()>) -> Self {
        Self {
            cancelled: Some(cancelled),
        }
    }

    pub async fn cancelled(&mut self) {
        match self.cancelled.as_mut() {
            Some(cancelled) => {
                let _ = cancelled.await;
            }
            None => std::future::pending().await,
        }
    }
}

/// A local-state change which permits one silent retry after authorization fails.
/// Dropping the signal cancels its wait; it must not start interactive login.
pub type RetrySignal = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Starts one bounded initialization attempt for one configured generation.
/// Implementations must honor cancellation only after reclaiming resources.
#[async_trait]
pub trait Connector: Send + Sync + 'static {
    /// Snapshot local authorization state before an attempt. The reconciler
    /// drops this future on timeout or cancellation, before connection
    /// resources are acquired. It polls the returned signal only if the
    /// attempt requires authorization, never when ready.
    async fn authorization_change(&self, _config: &McpServer) -> Option<RetrySignal> {
        None
    }

    async fn authorize(
        &self,
        _id: &str,
        _config: &McpServer,
        _generation: u64,
        _cancellation: Cancellation,
        _url: oneshot::Sender<String>,
    ) -> Result<Connected, ConnectError> {
        Err(ConnectError::new(
            "This MCP transport has no interactive authorization",
        ))
    }

    async fn connect(
        &self,
        id: &str,
        config: &McpServer,
        generation: u64,
        cancellation: Cancellation,
    ) -> Result<Connected, ConnectError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyState {
    Applying,
    AuthorizationRequired {
        summary: String,
    },
    Authorizing {
        url: Option<String>,
    },
    Disabled,
    Ready {
        tools: usize,
        authenticated: bool,
        catalog: Arc<[bruh_core::ToolSummary]>,
    },
    Degraded {
        summary: String,
    },
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub revision: u64,
    pub id: String,
    pub generation: u64,
    pub state: ApplyState,
}

/// Current runtime truth for one configured server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeServer {
    pub id: String,
    pub generation: u64,
    pub state: ApplyState,
}

/// Complete current MCP runtime projection. Removed configuration is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSnapshot {
    pub revision: u64,
    pub servers: Vec<RuntimeServer>,
}

#[derive(Clone)]
pub struct RuntimeHandle {
    commands: mpsc::UnboundedSender<Command>,
    current: watch::Receiver<Arc<RuntimeSnapshot>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Authenticate,
    Reconnect,
    CancelAuthorization,
}
enum Command {
    Catalog {
        id: String,
        generation: u64,
        tools: Option<ToolSet>,
        ttl: Option<Duration>,
        connection: Arc<dyn Connection>,
        published: oneshot::Sender<()>,
    },
    Action {
        id: String,
        generation: u64,
        action: Action,
    },
    Url {
        id: String,
        generation: u64,
        url: String,
    },
    /// A model step starts: rediscover expired catalogs, then answer diagnostics.
    Refresh { done: oneshot::Sender<Vec<String>> },
}

/// The reconciler's [`CatalogRefresher`]: asks the drive loop to rediscover
/// every expired catalog and waits for the bounded result.
struct TurnRefresher {
    commands: mpsc::UnboundedSender<Command>,
}

#[async_trait]
impl CatalogRefresher for TurnRefresher {
    async fn refresh(&self) -> Vec<String> {
        let (done, result) = oneshot::channel();
        if self.commands.send(Command::Refresh { done }).is_err() {
            return Vec::new();
        }
        result.await.unwrap_or_default()
    }
}
impl RuntimeHandle {
    /// Non-blocking, generation-fenced management request.
    pub fn request(&self, id: &str, generation: u64, action: Action) -> Result<(), ConnectError> {
        if !self.current().servers.iter().any(|server| {
            server.id == id
                && server.generation == generation
                && server.state != ApplyState::Disabled
        }) {
            return Err(ConnectError::new(
                "MCP selection is stale; select the current server",
            ));
        }
        self.commands
            .send(Command::Action {
                id: id.into(),
                generation,
                action,
            })
            .map_err(|_| ConnectError::new("MCP runtime is closed"))
    }

    pub fn current(&self) -> Arc<RuntimeSnapshot> {
        self.current.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<RuntimeSnapshot>> {
        self.current.clone()
    }
}

struct Runtime {
    revision: u64,
    servers: BTreeMap<String, RuntimeServer>,
    updates: watch::Sender<Arc<RuntimeSnapshot>>,
}

impl Runtime {
    fn apply(&mut self, status: &Status) {
        self.revision = self.revision.max(status.revision);
        match &status.state {
            ApplyState::Closed => {
                if self
                    .servers
                    .get(&status.id)
                    .is_some_and(|server| server.generation == status.generation)
                {
                    self.servers.remove(&status.id);
                }
            }
            state => {
                self.servers.insert(
                    status.id.clone(),
                    RuntimeServer {
                        id: status.id.clone(),
                        generation: status.generation,
                        state: state.clone(),
                    },
                );
            }
        }
        self.updates.send_replace(Arc::new(RuntimeSnapshot {
            revision: self.revision,
            servers: self.servers.values().cloned().collect(),
        }));
    }
}

struct Running {
    revision: u64,
    generation: u64,
    config: McpServer,
    source: shared::Source,
    setup: Option<oneshot::Sender<()>>,
    health: Option<tokio::task::AbortHandle>,
    retry: Option<tokio::task::AbortHandle>,
    failed_attempts: u32,
    connection: Option<Arc<dyn Connection>>,
    /// Last successful discovery: setup, reconnect, notification or TTL.
    fetched: Option<Instant>,
    /// Last failed TTL rediscovery; the next attempt waits another TTL.
    refresh_failed: Option<Instant>,
    /// The server's `ttlMs` for the published catalog.
    server_ttl: Option<Duration>,
}

impl Running {
    /// The shorter of the configured catalog TTL and the server's `ttlMs`.
    /// `None` when neither applies.
    fn ttl(&self, configured: Option<Duration>) -> Option<Duration> {
        match (configured, self.server_ttl) {
            (Some(configured), Some(server)) => Some(configured.min(server)),
            (configured, server) => configured.or(server),
        }
    }

    /// Whether a model step should rediscover this catalog.
    fn expired(&self, ttl: Duration, now: Instant) -> bool {
        self.fetched
            .max(self.refresh_failed)
            .is_none_or(|since| now.saturating_duration_since(since) >= ttl)
    }
}

/// Bounded TTL rediscoveries for one model step.
struct Refreshed {
    started: Instant,
    done: oneshot::Sender<Vec<String>>,
    failures: Vec<(String, u64, Arc<dyn Connection>, String)>,
}

/// Whether two entries describe the same connection. The catalog TTL is read
/// live before each model step and never reconnects a server.
fn same_connection(a: &McpServer, b: &McpServer) -> bool {
    let plain = |server: &McpServer| McpServer {
        catalog_ttl_seconds: None,
        ..server.clone()
    };
    plain(a) == plain(b)
}

struct Retry {
    id: String,
    generation: u64,
}

struct Unhealthy {
    revision: u64,
    id: String,
    generation: u64,
    summary: String,
}

struct Finished {
    revision: u64,
    id: String,
    generation: u64,
    result: Result<Connected, ConnectError>,
    authorization_change: Option<RetrySignal>,
}

/// Owner of one MCP map reconciler task.
pub struct Reconciler {
    config_runtime: Option<bruh_config::runtime::Runtime<Config>>,
    statuses: broadcast::Sender<Status>,
    runtime: RuntimeHandle,
    elicitation: Arc<ElicitationRouter>,
    hub: shared::Hub,
    /// The registry it was started for, if any; see [`Reconciler::mount`].
    primary: Option<Mount>,
    /// Registered weakly on every mounted registry; dropping the reconciler
    /// unregisters it.
    _refresher: Arc<TurnRefresher>,
    close: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Reconciler {
    pub async fn start(
        config: ConfigHandle<Config>,
        registry: Registry,
        connector: Arc<dyn Connector>,
    ) -> Self {
        let mut owner = bruh_config::runtime::Runtime::new(
            (*config.current().value).clone(),
            ["mcp", "featureflags"],
        );
        let section = owner
            .reconciled(
                "mcp",
                |config| config.mcp.clone(),
                bruh_config::runtime::Retirement::Revoke,
            )
            .expect("single MCP owner");
        let exposure = owner
            .project(
                "featureflags",
                |config| config.featureflags.tools_mcp_only,
                exposure,
            )
            .expect("single feature-flag owner");
        owner
            .attach(config.clone())
            .expect("MCP ownership is complete");
        owner
            .settle(&config)
            .await
            .expect("MCP settings are delivered");
        let mut reconciler = Self::start_section(section, registry, connector, exposure).await;
        reconciler.config_runtime = Some(owner);
        reconciler
    }

    /// `exposure` is the live `featureflags.tools_mcp_only` projection; see
    /// [`exposure`]. Changing it re-exposes running servers' tools without
    /// reconnecting them.
    pub async fn start_section(
        config: bruh_config::runtime::Section<Mcp>,
        registry: Registry,
        connector: Arc<dyn Connector>,
        exposure: watch::Receiver<Exposure>,
    ) -> Self {
        Self::start_section_with_secrets(config, registry, connector, exposure, None).await
    }

    pub async fn start_section_with_secrets(
        config: bruh_config::runtime::Section<Mcp>,
        registry: Registry,
        connector: Arc<dyn Connector>,
        exposure: watch::Receiver<Exposure>,
        secrets: Option<Arc<bruh_secrets::SecretBroker>>,
    ) -> Self {
        let elicitation = Arc::new(ElicitationRouter::new(secrets.clone()));
        Self::start_section_with_elicitation(
            config,
            registry,
            connector,
            exposure,
            secrets,
            elicitation,
        )
        .await
    }

    pub async fn start_section_with_elicitation(
        config: bruh_config::runtime::Section<Mcp>,
        registry: Registry,
        connector: Arc<dyn Connector>,
        exposure: watch::Receiver<Exposure>,
        secrets: Option<Arc<bruh_secrets::SecretBroker>>,
        elicitation: Arc<ElicitationRouter>,
    ) -> Self {
        let mut reconciler = Self::start_shared(config, connector, exposure, elicitation).await;
        reconciler.primary = Some(reconciler.mount(&registry, secrets));
        reconciler
    }

    /// A host's reconciler, publishing into no registry until one is
    /// mounted: every conversation the host serves shares its connections.
    pub async fn start_shared(
        config: bruh_config::runtime::Section<Mcp>,
        connector: Arc<dyn Connector>,
        exposure: watch::Receiver<Exposure>,
        elicitation: Arc<ElicitationRouter>,
    ) -> Self {
        assert_eq!(
            config.retirement(),
            bruh_config::runtime::Retirement::Revoke,
            "MCP requires revocation, not draining removed servers"
        );
        let (statuses, _) = broadcast::channel(64);
        let (runtime_tx, runtime_rx) = watch::channel(Arc::new(RuntimeSnapshot::default()));
        let (close, close_rx) = oneshot::channel();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let refresher = Arc::new(TurnRefresher {
            commands: commands.clone(),
        });
        let weak: std::sync::Weak<dyn CatalogRefresher> = Arc::downgrade(&refresher) as _;
        let limit = Arc::new(AtomicUsize::new(config.current().value.max_output_bytes));
        let hub = shared::Hub::new(limit);
        hub.set_refresher(weak);
        let (started_tx, started_rx) = oneshot::channel();
        let task = tokio::spawn(drive(
            config,
            hub.clone(),
            connector,
            exposure,
            Arc::clone(&elicitation),
            statuses.clone(),
            runtime_tx,
            close_rx,
            started_tx,
            commands.clone(),
            command_rx,
        ));
        // Starting means the initial complete desired map has been diffed and
        // every addition has an empty revocable source plus one setup attempt.
        let _ = started_rx.await;
        Self {
            config_runtime: None,
            statuses,
            runtime: RuntimeHandle {
                commands,
                current: runtime_rx,
            },
            elicitation,
            hub,
            primary: None,
            _refresher: refresher,
            close: Some(close),
            task,
        }
    }

    /// Publish every server's tools into `registry`, wrapped for `secrets`,
    /// until the returned mount is dropped or the reconciler closes.
    pub fn mount(
        &self,
        registry: &Registry,
        secrets: Option<Arc<bruh_secrets::SecretBroker>>,
    ) -> Mount {
        self.hub.mount(registry, secrets)
    }

    pub fn elicitation(&self) -> &Arc<ElicitationRouter> {
        &self.elicitation
    }

    pub fn statuses(&self) -> broadcast::Receiver<Status> {
        self.statuses.subscribe()
    }

    pub fn runtime(&self) -> RuntimeHandle {
        self.runtime.clone()
    }

    /// Wait for every currently configured generation's first bounded setup
    /// attempt. Used before the first model step; later revisions remain live.
    pub async fn settle(&self) {
        let mut runtime = self.runtime.subscribe();
        loop {
            if runtime
                .borrow()
                .servers
                .iter()
                .all(|server| !matches!(server.state, ApplyState::Applying))
            {
                return;
            }
            if runtime.changed().await.is_err() {
                return;
            }
        }
    }

    pub async fn close(mut self) {
        if let Some(close) = self.close.take() {
            let _ = close.send(());
        }
        let _ = self.task.await;
        if let Some(runtime) = self.config_runtime {
            runtime.close().await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    config: bruh_config::runtime::Section<Mcp>,
    hub: shared::Hub,
    connector: Arc<dyn Connector>,
    mut exposure: watch::Receiver<Exposure>,
    elicitation: Arc<ElicitationRouter>,
    statuses: broadcast::Sender<Status>,
    runtime_updates: watch::Sender<Arc<RuntimeSnapshot>>,
    mut close: oneshot::Receiver<()>,
    started: oneshot::Sender<()>,
    commands: mpsc::UnboundedSender<Command>,
    mut command_rx: mpsc::UnboundedReceiver<Command>,
) {
    let mut updates = config.subscribe();
    let mut running = BTreeMap::new();
    let mut generations: BTreeMap<String, u64> = BTreeMap::new();
    let mut setups = JoinSet::new();
    let mut healths = JoinSet::new();
    let mut retries = JoinSet::new();
    let mut cleanups = JoinSet::new();
    let mut refreshes = JoinSet::new();
    let mut runtime = Runtime {
        revision: 0,
        servers: BTreeMap::new(),
        updates: runtime_updates,
    };
    let initial = config.current();
    // Shared with every published tool, so a new limit applies to the next
    // call without reconnecting anything.
    let limit = hub.limit();
    limit.store(initial.value.max_output_bytes, Ordering::Release);
    reconcile(
        initial.revision,
        &initial.value.servers,
        &hub,
        &connector,
        &elicitation,
        &statuses,
        &mut runtime,
        &mut running,
        &mut generations,
        &mut setups,
        &mut cleanups,
    );
    // A new source is empty until its setup finishes in a later iteration,
    // so exposing every running source after each step precedes any tools.
    expose(&running, *exposure.borrow_and_update());
    let mut exposure_open = true;
    let _ = started.send(());

    loop {
        tokio::select! {
            _ = &mut close => break,
            changed = exposure.changed(), if exposure_open => {
                // A dropped projection keeps the last value.
                exposure_open = changed.is_ok();
            }
            changed = updates.changed() => {
                if changed.is_err() { break; }
                let snapshot = updates.borrow_and_update().clone();
                limit.store(snapshot.value.max_output_bytes, Ordering::Release);
                reconcile(
                    snapshot.revision,
                    &snapshot.value.servers,
                    &hub,
                    &connector,
                    &elicitation,
                    &statuses,
                    &mut runtime,
                    &mut running,
                    &mut generations,
                    &mut setups,
                    &mut cleanups,
                );
            }
            Some(command) = command_rx.recv() => {
                match command {
                    Command::Catalog { id, generation, tools, ttl, connection, published } => {
                        if let Some(entry) = running.get_mut(&id).filter(|entry| entry.generation == generation && entry.connection.as_ref().is_some_and(|current| Arc::ptr_eq(current, &connection))) {
                            let revision = entry.revision;
                            if let Err(error) = publish_catalog(entry, &id, connection.as_ref(), tools, ttl, &statuses, &mut runtime) {
                                // Revoke only after releasing the publication
                                // fence: revocation takes the same lock.
                                unhealthy_generation(
                                    Unhealthy { revision, id, generation, summary: error.to_string() },
                                    &statuses, &mut runtime, &mut running, &mut retries, &mut cleanups,
                                );
                            }
                        }
                        let _ = published.send(());
                    }
                    Command::Url { id, generation, url } => {
                        if running.get(&id).is_some_and(|e| e.generation == generation && e.setup.is_some())
                            && runtime.servers.get(&id).is_some_and(|s| matches!(s.state, ApplyState::Authorizing { .. })) {
                            send_status(&statuses, &mut runtime, Status { revision: running[&id].revision, id, generation, state: ApplyState::Authorizing { url: Some(url) } });
                        }
                    }
                    Command::Refresh { done } => {
                        refresh_expired(done, &config.current().value, &running, &runtime, &mut refreshes);
                    }
                    Command::Action { id, generation, action } => {
                        let desired = config.current();
                        let valid = running.get(&id).is_some_and(|entry| entry.generation == generation && desired.value.servers.get(&id).is_some_and(|server| same_connection(server, &entry.config)));
                        let state = runtime.servers.get(&id).map(|s| &s.state);
                        let allowed = match action {
                            Action::Authenticate => matches!(state, Some(ApplyState::AuthorizationRequired { .. })),
                            Action::CancelAuthorization => matches!(state, Some(ApplyState::Authorizing { .. })),
                            Action::Reconnect => !matches!(state, Some(ApplyState::Authorizing { .. } | ApplyState::Disabled)),
                        };
                        if !valid || !allowed { continue; }
                        let mut absent = desired.value.servers.clone(); absent.remove(&id);
                        reconcile(desired.revision, &absent, &hub, &connector, &elicitation, &statuses, &mut runtime, &mut running, &mut generations, &mut setups, &mut cleanups);
                        let server = desired.value.servers[&id].clone();
                        let next = generations.entry(id.clone()).or_default(); *next += 1;
                        let generation = *next;
                        let mut entry = Running {
                            revision: desired.revision, generation, config: server.clone(),
                            source: hub.register(&id),
                            setup: None, health: None, retry: None, failed_attempts: 0, connection: None,
                            fetched: None, refresh_failed: None, server_ttl: None,
                        };
                        if action == Action::Authenticate {
                            let (cancel, cancellation) = oneshot::channel();
                            entry.setup = Some(cancel);
                            let connector = connector.clone();
                            let id = id.clone();
                            let commands = commands.clone();
                            let revision = entry.revision;
                            let router = Arc::clone(&elicitation);
                            setups.spawn(elicitation::scope(router, async move {
                                let (result, authorization_change) = setup_result(async {
                                    let mut cancellation = Cancellation::from_receiver(cancellation);
                                    let authorization_change = match authorization_preflight(connector.as_ref(), &server, &mut cancellation).await {
                                        Ok(changed) => changed,
                                        Err(error) => return (Err(error), None),
                                    };
                                    let (url_tx, url_rx) = oneshot::channel();
                                    let flow = connector.authorize(&id, &server, generation, cancellation, url_tx);
                                    tokio::pin!(flow);
                                    let result = tokio::select! {
                                        result = &mut flow => result,
                                        url = url_rx => {
                                            if let Ok(url) = url { let _ = commands.send(Command::Url { id: id.clone(), generation, url }); }
                                            flow.await
                                        }
                                    };
                                    (result, authorization_change)
                                }).await;
                                Finished { revision, id, generation, result, authorization_change }
                            }));
                        } else { start_setup(&id, &mut entry, &connector, &elicitation, &mut setups); }
                        let state = if action == Action::Authenticate { ApplyState::Authorizing { url: None } } else { ApplyState::Applying };
                        send_status(&statuses, &mut runtime, Status { revision: entry.revision, id: id.clone(), generation, state });
                        running.insert(id, entry);
                    }
                }
            }
            finished = setups.join_next(), if !setups.is_empty() => {
                if let Some(Ok(finished)) = finished {
                    finish(
                        finished,
                        &commands,
                        &statuses,
                        &mut runtime,
                        &mut running,
                        &mut healths,
                        &mut retries,
                        &mut cleanups,
                    );
                }
            }
            unhealthy = healths.join_next(), if !healths.is_empty() => {
                if let Some(Ok(unhealthy)) = unhealthy {
                    unhealthy_generation(
                        unhealthy,
                        &statuses,
                        &mut runtime,
                        &mut running,
                        &mut retries,
                        &mut cleanups,
                    );
                }
            }
            retry = retries.join_next(), if !retries.is_empty() => {
                if let Some(Ok(retry)) = retry {
                    retry_generation(
                        retry,
                        &connector,
                        &elicitation,
                        &statuses,
                        &mut runtime,
                        &mut running,
                        &mut setups,
                    );
                }
            }
            refreshed = refreshes.join_next(), if !refreshes.is_empty() => {
                if let Some(Ok(refreshed)) = refreshed {
                    let mut diagnostics = Vec::new();
                    for (id, generation, connection, summary) in refreshed.failures {
                        if let Some(entry) = running.get_mut(&id).filter(|entry| {
                            entry.generation == generation
                                && entry.connection.as_ref().is_some_and(|current| Arc::ptr_eq(current, &connection))
                        }) {
                            entry.refresh_failed = Some(refreshed.started);
                        }
                        diagnostics.push(summary);
                    }
                    let _ = refreshed.done.send(diagnostics);
                }
            }
            _ = cleanups.join_next(), if !cleanups.is_empty() => {}
        }
        expose(&running, *exposure.borrow_and_update());
    }

    // Dropping entries is the revocation boundary. Resource cleanup follows and
    // cannot put tools back because no source handle survives in `running`.
    for (_, entry) in std::mem::take(&mut running) {
        entry.source.close();
        if let Some(setup) = entry.setup {
            let _ = setup.send(());
        }
        if let Some(health) = entry.health {
            health.abort();
        }
        if let Some(retry) = entry.retry {
            retry.abort();
        }
        if let Some(connection) = entry.connection {
            connection.revoke();
            cleanups.spawn(async move { connection.close().await });
        }
    }
    // Do not abandon a child that finished initialization concurrently with
    // shutdown. A bounded connector must hand it back so it can be closed.
    while let Some(result) = setups.join_next().await {
        if let Ok(Finished {
            result: Ok(connected),
            ..
        }) = result
        {
            connected.connection.revoke();
            cleanups.spawn(async move { connected.connection.close().await });
        }
    }
    refreshes.abort_all();
    while refreshes.join_next().await.is_some() {}
    healths.abort_all();
    while healths.join_next().await.is_some() {}
    retries.abort_all();
    while retries.join_next().await.is_some() {}
    while cleanups.join_next().await.is_some() {}
}

#[allow(clippy::too_many_arguments)]
fn reconcile(
    revision: u64,
    desired: &BTreeMap<String, McpServer>,
    hub: &shared::Hub,
    connector: &Arc<dyn Connector>,
    elicitation: &Arc<ElicitationRouter>,
    statuses: &broadcast::Sender<Status>,
    runtime: &mut Runtime,
    running: &mut BTreeMap<String, Running>,
    generations: &mut BTreeMap<String, u64>,
    setups: &mut JoinSet<Finished>,
    cleanups: &mut JoinSet<()>,
) {
    let removals: Vec<String> = running
        .iter()
        .filter(|(id, entry)| {
            !desired
                .get(*id)
                .filter(|server| server.enabled)
                .is_some_and(|server| same_connection(server, &entry.config))
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in removals {
        if let Some(entry) = running.remove(&id) {
            // Revoke every publication and executor synchronously. A
            // potentially slow process-group reap follows without extending
            // authority.
            entry.source.close();
            if let Some(setup) = entry.setup {
                let _ = setup.send(());
            }
            if let Some(health) = entry.health {
                health.abort();
            }
            if let Some(retry) = entry.retry {
                retry.abort();
            }
            if let Some(connection) = &entry.connection {
                connection.revoke();
            }
            send_status(
                statuses,
                runtime,
                Status {
                    revision,
                    id: id.clone(),
                    generation: entry.generation,
                    state: ApplyState::Closed,
                },
            );
            if let Some(connection) = entry.connection {
                cleanups.spawn(async move { connection.close().await });
            }
        }
    }

    let obsolete: Vec<_> = runtime
        .servers
        .values()
        .filter(|s| !desired.contains_key(&s.id))
        .cloned()
        .collect();
    for server in obsolete {
        send_status(
            statuses,
            runtime,
            Status {
                revision,
                id: server.id,
                generation: server.generation,
                state: ApplyState::Closed,
            },
        );
    }
    for (id, server) in desired {
        if !server.enabled {
            send_status(
                statuses,
                runtime,
                Status {
                    revision,
                    id: id.clone(),
                    generation: generations.get(id).copied().unwrap_or_default(),
                    state: ApplyState::Disabled,
                },
            );
            continue;
        }
        if running.contains_key(id) {
            continue;
        }
        let generation = generations.entry(id.clone()).or_default();
        *generation += 1;
        let generation = *generation;
        let source = hub.register(id);
        running.insert(
            id.clone(),
            Running {
                revision,
                generation,
                config: server.clone(),
                source,
                setup: None,
                health: None,
                retry: None,
                failed_attempts: 0,
                connection: None,
                fetched: None,
                refresh_failed: None,
                server_ttl: None,
            },
        );
        send_status(
            statuses,
            runtime,
            Status {
                revision,
                id: id.clone(),
                generation,
                state: ApplyState::Applying,
            },
        );
        start_setup(
            id,
            running.get_mut(id).expect("just inserted"),
            connector,
            elicitation,
            setups,
        );
    }
}

type SetupResult = (Result<Connected, ConnectError>, Option<RetrySignal>);

/// A panicking connector must finish its attempt as an error, not disappear
/// from the join set and leave the generation applying indefinitely.
async fn setup_result(setup: impl Future<Output = SetupResult>) -> SetupResult {
    use futures_util::FutureExt;
    std::panic::AssertUnwindSafe(setup)
        .catch_unwind()
        .await
        // The panic hook already reports details; don't expose the payload
        // as a runtime diagnostic.
        .unwrap_or_else(|_| (Err(ConnectError::new("MCP setup panicked")), None))
}

/// Preflight acquires no connection resources, so it can be dropped on a
/// timeout or removal. Leave the transport in charge of cancelling its own
/// initialization and reclaiming any resources it acquired.
async fn authorization_preflight(
    connector: &dyn Connector,
    server: &McpServer,
    cancellation: &mut Cancellation,
) -> Result<Option<RetrySignal>, ConnectError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(ConnectError::new("MCP authorization preflight cancelled")),
        result = tokio::time::timeout(AUTH_PREFLIGHT_BOUND, connector.authorization_change(server)) => {
            result.map_err(|_| ConnectError::new("MCP authorization preflight timed out"))
        }
    }
}

fn start_setup(
    id: &str,
    entry: &mut Running,
    connector: &Arc<dyn Connector>,
    elicitation: &Arc<ElicitationRouter>,
    setups: &mut JoinSet<Finished>,
) {
    let connector = Arc::clone(connector);
    let elicitation = Arc::clone(elicitation);
    let id = id.to_string();
    let server = entry.config.clone();
    let generation = entry.generation;
    let revision = entry.revision;
    let (cancel_setup, cancellation) = oneshot::channel();
    setups.spawn(elicitation::scope(elicitation, async move {
        let (result, authorization_change) = setup_result(async {
            let mut cancellation = Cancellation::from_receiver(cancellation);
            let authorization_change =
                match authorization_preflight(connector.as_ref(), &server, &mut cancellation).await {
                    Ok(changed) => changed,
                    Err(error) => return (Err(error), None),
                };
            let result = connector
                .connect(&id, &server, generation, cancellation)
                .await;
            (result, authorization_change)
        })
        .await;
        Finished {
            revision,
            id,
            generation,
            result,
            authorization_change,
        }
    }));
    entry.setup = Some(cancel_setup);
}

fn schedule_retry(id: String, entry: &mut Running, retries: &mut JoinSet<Retry>) {
    if entry.retry.is_some() {
        return;
    }
    let exponent = entry.failed_attempts.min(7);
    let delay = Duration::from_millis(250_u64 << exponent).min(Duration::from_secs(30));
    entry.failed_attempts = entry.failed_attempts.saturating_add(1);
    let generation = entry.generation;
    entry.retry = Some(retries.spawn(async move {
        tokio::time::sleep(delay).await;
        Retry { id, generation }
    }));
}

fn retry_generation(
    retry: Retry,
    connector: &Arc<dyn Connector>,
    elicitation: &Arc<ElicitationRouter>,
    statuses: &broadcast::Sender<Status>,
    runtime: &mut Runtime,
    running: &mut BTreeMap<String, Running>,
    setups: &mut JoinSet<Finished>,
) {
    let Some(entry) = running
        .get_mut(&retry.id)
        .filter(|entry| entry.generation == retry.generation)
    else {
        return;
    };
    entry.retry = None;
    send_status(
        statuses,
        runtime,
        Status {
            revision: entry.revision,
            id: retry.id.clone(),
            generation: retry.generation,
            state: ApplyState::Applying,
        },
    );
    start_setup(&retry.id, entry, connector, elicitation, setups);
}

/// Rediscover, in parallel and bounded, every READY catalog whose TTL has
/// expired; answer `done` with diagnostics once each has settled. Publication
/// goes through the connection's own worker and acknowledged catalog channel.
fn refresh_expired(
    done: oneshot::Sender<Vec<String>>,
    desired: &Mcp,
    running: &BTreeMap<String, Running>,
    runtime: &Runtime,
    refreshes: &mut JoinSet<Refreshed>,
) {
    let started = Instant::now();
    let mut due = Vec::new();
    for (id, entry) in running {
        let ready = runtime.servers.get(id).is_some_and(|server| {
            server.generation == entry.generation
                && matches!(server.state, ApplyState::Ready { .. })
        });
        let Some(connection) = entry
            .connection
            .as_ref()
            .filter(|_| ready && entry.setup.is_none())
        else {
            continue;
        };
        let Some(ttl) = entry.ttl(desired.catalog_ttl(id).and_then(|ttl| ttl.duration())) else {
            continue;
        };
        if !entry.expired(ttl, started) {
            continue;
        }
        if let Some(rediscovery) = connection.rediscover() {
            due.push((
                id.clone(),
                entry.generation,
                Arc::clone(connection),
                rediscovery,
            ));
        }
    }
    if due.is_empty() {
        let _ = done.send(Vec::new());
        return;
    }
    refreshes.spawn(async move {
        let results = futures_util::future::join_all(due.into_iter().map(
            |(id, generation, connection, rediscovery)| async move {
                let summary = match tokio::time::timeout(TTL_REFRESH_BOUND, rediscovery).await {
                    Ok(Ok(())) => return None,
                    Ok(Err(error)) => format!(
                        "{id}: catalog refresh failed ({error}); keeping the previous catalog"
                    ),
                    Err(_) => format!(
                        "{id}: catalog refresh timed out after {}s; keeping the previous catalog",
                        TTL_REFRESH_BOUND.as_secs()
                    ),
                };
                Some((id, generation, connection, summary))
            },
        ))
        .await;
        Refreshed {
            started,
            done,
            failures: results.into_iter().flatten().collect(),
        }
    });
}

/// `featureflags.tools_mcp_only` as a source exposure.
pub fn exposure(tools_mcp_only: bool) -> Exposure {
    if tools_mcp_only {
        Exposure::Nested
    } else {
        Exposure::Direct
    }
}

/// Idempotent: an unchanged exposure does not rebuild the catalog.
fn expose(running: &BTreeMap<String, Running>, exposure: Exposure) {
    for entry in running.values() {
        // A closed source has no tools to expose.
        let _ = entry.source.set_exposure(exposure);
    }
}

#[allow(clippy::too_many_arguments)]
fn finish(
    finished: Finished,
    commands: &mpsc::UnboundedSender<Command>,
    statuses: &broadcast::Sender<Status>,
    runtime: &mut Runtime,
    running: &mut BTreeMap<String, Running>,
    healths: &mut JoinSet<Unhealthy>,
    retries: &mut JoinSet<Retry>,
    cleanups: &mut JoinSet<()>,
) {
    let current = running
        .get_mut(&finished.id)
        .filter(|entry| entry.generation == finished.generation);
    let Some(entry) = current else {
        if let Ok(connected) = finished.result {
            connected.connection.revoke();
            cleanups.spawn(async move { connected.connection.close().await });
        }
        return;
    };
    entry.setup = None;
    match finished.result {
        Ok(Connected {
            tools,
            connection,
            health,
            mut catalogs,
            ttl,
        }) => {
            let tool_count = tools.len();
            let catalog: Arc<[bruh_core::ToolSummary]> = tools.described().into();
            let publication = connection
                .publication_fence()
                .map(|fence| fence.closed.lock().unwrap());
            if publication.as_ref().is_some_and(|closed| **closed) {
                drop(publication);
                connection.revoke();
                cleanups.spawn(async move { connection.close().await });
                send_status(
                    statuses,
                    runtime,
                    Status {
                        revision: entry.revision,
                        id: finished.id.clone(),
                        generation: finished.generation,
                        state: ApplyState::Degraded {
                            summary: "MCP connection was revoked before publication".into(),
                        },
                    },
                );
                schedule_retry(finished.id, entry, retries);
                return;
            }
            match entry.source.set(tools) {
                Ok(()) => {
                    entry.failed_attempts = 0;
                    entry.fetched = Some(Instant::now());
                    entry.refresh_failed = None;
                    entry.server_ttl = ttl;
                    if health.is_some() || catalogs.is_some() {
                        let mut health = health;
                        let commands = commands.clone();
                        let publisher = connection.clone();
                        let revision = entry.revision;
                        let id = finished.id.clone();
                        let generation = finished.generation;
                        entry.health = Some(healths.spawn(async move {
                            loop {
                                if let Some(summary) = health.as_ref().and_then(|health| health.borrow().clone()) {
                                    return Unhealthy {
                                        revision,
                                        id,
                                        generation,
                                        summary,
                                    };
                                }
                                tokio::select! {
                                    changed = async {
                                        match health.as_mut() {
                                            Some(health) => health.changed().await,
                                            None => std::future::pending().await,
                                        }
                                    } => {
                                        if changed.is_err() {
                                            return Unhealthy { revision, id, generation, summary: "MCP connection monitor stopped".into() };
                                        }
                                    }
                                    tools = async {
                                        match catalogs.as_mut() {
                                            Some(catalogs) => catalogs.recv().await,
                                            None => std::future::pending().await,
                                        }
                                    } => {
                                        let Some(Catalog { tools, waiters, ttl }) = tools else {
                                            let summary = health.as_ref().and_then(|health| health.borrow().clone())
                                                .unwrap_or_else(|| "MCP catalog monitor stopped".into());
                                            return Unhealthy { revision, id, generation, summary };
                                        };
                                        // One acknowledged publication per connection bounds
                                        // queued work, even if the server floods notifications.
                                        let (published, ack) = oneshot::channel();
                                        if commands.send(Command::Catalog { id: id.clone(), generation, tools, ttl, connection: publisher.clone(), published }).is_err() {
                                            return Unhealthy { revision, id, generation, summary: "MCP reconciler stopped".into() };
                                        }
                                        let _ = ack.await;
                                        // A rediscovery settles after the reconciler processes it.
                                        for waiter in waiters {
                                            let _ = waiter.send(Ok(()));
                                        }
                                    }
                                }
                            }
                        }));
                    }
                    let authenticated = connection.authenticated();
                    entry.connection = Some(connection.clone());
                    send_status(
                        statuses,
                        runtime,
                        Status {
                            revision: entry.revision,
                            id: finished.id,
                            generation: finished.generation,
                            state: ApplyState::Ready {
                                tools: tool_count,
                                authenticated,
                                catalog,
                            },
                        },
                    );
                }
                Err(error) => {
                    drop(publication);
                    connection.revoke();
                    cleanups.spawn(async move { connection.close().await });
                    send_status(
                        statuses,
                        runtime,
                        Status {
                            revision: finished.revision,
                            id: finished.id.clone(),
                            generation: finished.generation,
                            state: ApplyState::Degraded {
                                summary: bounded(error.to_string()),
                            },
                        },
                    );
                    schedule_retry(finished.id, entry, retries);
                }
            }
        }
        Err(error) => {
            send_status(
                statuses,
                runtime,
                Status {
                    revision: entry.revision,
                    id: finished.id.clone(),
                    generation: finished.generation,
                    state: if error.authorization_required {
                        ApplyState::AuthorizationRequired {
                            summary: error.to_string(),
                        }
                    } else {
                        ApplyState::Degraded {
                            summary: bounded(error.to_string()),
                        }
                    },
                },
            );
            if !error.authorization_required {
                schedule_retry(finished.id, entry, retries);
            } else if let Some(changed) = finished.authorization_change {
                let id = finished.id;
                let generation = entry.generation;
                entry.retry = Some(retries.spawn(async move {
                    changed.await;
                    Retry { id, generation }
                }));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_catalog(
    entry: &mut Running,
    id: &str,
    connection: &dyn Connection,
    tools: Option<ToolSet>,
    ttl: Option<Duration>,
    statuses: &broadcast::Sender<Status>,
    runtime: &mut Runtime,
) -> Result<bool, bruh_core::tool::Rejected> {
    let publish = || {
        let metadata = match tools {
            Some(tools) => {
                let count = tools.len();
                let catalog: Arc<[bruh_core::ToolSummary]> = tools.described().into();
                entry.source.set(tools)?;
                Some((count, catalog))
            }
            None => {
                entry.source.retry_rejected()?;
                None
            }
        };
        entry.fetched = Some(Instant::now());
        entry.refresh_failed = None;
        entry.server_ttl = ttl;
        let Some((count, catalog)) = metadata else {
            return Ok(true);
        };
        send_status(
            statuses,
            runtime,
            Status {
                revision: entry.revision,
                id: id.into(),
                generation: entry.generation,
                state: ApplyState::Ready {
                    tools: count,
                    authenticated: connection.authenticated(),
                    catalog,
                },
            },
        );
        Ok(true)
    };
    match connection.publication_fence() {
        Some(fence) => fence.while_live(publish).unwrap_or(Ok(false)),
        None => publish(),
    }
}

/// Every published MCP tool: secrets resolved inside the output cap.
pub(crate) fn capped(
    server_id: &str,
    tools: ToolSet,
    limit: &Arc<AtomicUsize>,
    secrets: Option<&Arc<bruh_secrets::SecretBroker>>,
) -> ToolSet {
    let prefix = format!("{server_id}.");
    tools.map_tools(|def, inner| {
        let remote = def.name.strip_prefix(&prefix).unwrap_or(&def.name);
        let origin = Some((server_id.to_owned(), remote.to_owned()));
        let inner: Arc<dyn bruh_core::Tool> = match secrets {
            Some(broker) => Arc::new(bruh_secrets::SecretToolWrapper::new(
                def.name.clone(),
                inner,
                Arc::clone(broker),
                "root",
            )),
            None => inner,
        };
        Arc::new(output::Capped {
            name: def.name.clone(),
            origin,
            inner,
            limit: Arc::clone(limit),
        })
    })
}

fn unhealthy_generation(
    unhealthy: Unhealthy,
    statuses: &broadcast::Sender<Status>,
    runtime: &mut Runtime,
    running: &mut BTreeMap<String, Running>,
    retries: &mut JoinSet<Retry>,
    cleanups: &mut JoinSet<()>,
) {
    let Some(entry) = running
        .get_mut(&unhealthy.id)
        .filter(|entry| entry.generation == unhealthy.generation)
    else {
        return;
    };
    if let Some(health) = entry.health.take() {
        health.abort();
    }
    if let Some(connection) = entry.connection.take() {
        connection.revoke();
        cleanups.spawn(async move { connection.close().await });
    }
    if let Err(error) = entry.source.set(ToolSet::new()) {
        entry.source.close();
        send_status(
            statuses,
            runtime,
            Status {
                revision: unhealthy.revision,
                id: unhealthy.id,
                generation: unhealthy.generation,
                state: ApplyState::Degraded {
                    summary: bounded(error.to_string()),
                },
            },
        );
        return;
    }
    send_status(
        statuses,
        runtime,
        Status {
            revision: unhealthy.revision,
            id: unhealthy.id.clone(),
            generation: unhealthy.generation,
            state: ApplyState::Degraded {
                summary: bounded(unhealthy.summary),
            },
        },
    );
    schedule_retry(unhealthy.id, entry, retries);
}

fn send_status(statuses: &broadcast::Sender<Status>, runtime: &mut Runtime, status: Status) {
    runtime.apply(&status);
    let _ = statuses.send(status);
}

fn bounded(mut text: String) -> String {
    const MAX: usize = 512;
    if text.len() <= MAX {
        return text;
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
    text
}

#[cfg(test)]
mod tests {
    use bruh_config::{ConfigHub, MemoryLoader};
    use bruh_core::tool::{Async, Concurrency};
    use bruh_core::{Tool, ToolCtx, ToolDef, ToolOut};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    struct Stub;

    #[async_trait]
    impl Tool for Stub {
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            ToolOut::ok("ok")
        }
    }

    fn tools(name: &str) -> ToolSet {
        ToolSet::one(
            Arc::new(Stub),
            ToolDef {
                name: name.into(),
                description: "remote".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        )
    }

    fn server(command: &str) -> McpServer {
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: command.into(),
                args: Vec::new(),
                cwd: None,
                env: BTreeMap::new(),
            }),
        }
    }

    struct FakeConnection {
        closes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Connection for FakeConnection {
        async fn close(&self) {
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Request {
        id: String,
        config: McpServer,
        generation: u64,
        answer: oneshot::Sender<Result<Connected, ConnectError>>,
        authorization: Option<oneshot::Sender<String>>,
    }

    struct FakeConnector {
        requests: mpsc::UnboundedSender<Request>,
        changes: Option<watch::Receiver<u64>>,
    }

    #[async_trait]
    impl Connector for FakeConnector {
        async fn authorization_change(&self, _config: &McpServer) -> Option<RetrySignal> {
            let mut changes = self.changes.clone()?;
            changes.borrow_and_update();
            Some(Box::pin(async move {
                if changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }))
        }

        async fn authorize(
            &self,
            id: &str,
            config: &McpServer,
            generation: u64,
            mut cancellation: Cancellation,
            url: oneshot::Sender<String>,
        ) -> Result<Connected, ConnectError> {
            let (answer, result) = oneshot::channel();
            self.requests
                .send(Request {
                    id: id.into(),
                    config: config.clone(),
                    generation,
                    answer,
                    authorization: Some(url),
                })
                .unwrap();
            tokio::select! {
                result = result => result.unwrap(),
                _ = cancellation.cancelled() => Err(ConnectError::new("authorization cancelled")),
            }
        }
        async fn connect(
            &self,
            id: &str,
            config: &McpServer,
            generation: u64,
            mut cancellation: Cancellation,
        ) -> Result<Connected, ConnectError> {
            let (answer, result) = oneshot::channel();
            self.requests
                .send(Request {
                    id: id.into(),
                    config: config.clone(),
                    generation,
                    answer,
                    authorization: None,
                })
                .unwrap();
            tokio::select! {
                result = result => result.unwrap(),
                _ = cancellation.cancelled() => {
                    Err(ConnectError::new("MCP initialization cancelled"))
                }
            }
        }
    }

    fn configured(entries: &[(&str, &str)]) -> Config {
        let mut config = Config {
            version: 1,
            ..Config::default()
        };
        for (id, command) in entries {
            config.mcp.servers.insert((*id).into(), server(command));
        }
        config
    }

    async fn fixture() -> (
        Arc<MemoryLoader<Config>>,
        ConfigHub<Config>,
        Registry,
        Reconciler,
        mpsc::UnboundedReceiver<Request>,
    ) {
        fixture_with_changes(None).await
    }

    async fn fixture_with_changes(
        changes: Option<watch::Receiver<u64>>,
    ) -> (
        Arc<MemoryLoader<Config>>,
        ConfigHub<Config>,
        Registry,
        Reconciler,
        mpsc::UnboundedReceiver<Request>,
    ) {
        let loader = MemoryLoader::new(configured(&[]));
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let registry = Registry::new();
        let (requests, request_rx) = mpsc::unbounded_channel();
        let reconciler = Reconciler::start(
            hub.handle(),
            registry.clone(),
            Arc::new(FakeConnector { requests, changes }),
        )
        .await;
        (loader, hub, registry, reconciler, request_rx)
    }

    async fn next_state(
        statuses: &mut broadcast::Receiver<Status>,
        id: &str,
        wanted: fn(&ApplyState) -> bool,
    ) -> Status {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let status = statuses.recv().await.unwrap();
                if status.id == id && wanted(&status.state) {
                    return status;
                }
            }
        })
        .await
        .expect("reconciler did not reach expected state")
    }

    /// Tokio time also bounds regressions when a test pauses the clock: a
    /// missing event fails in virtual time instead of hanging the test runner.
    async fn wait_for_catalog_test_event<T>(
        phase: &str,
        event: impl std::future::Future<Output = T>,
    ) -> T {
        tokio::time::timeout(Duration::from_secs(2), event)
            .await
            .unwrap_or_else(|_| panic!("{phase} timed out"))
    }

    #[tokio::test]
    async fn one_connection_serves_every_mounted_registry() {
        let (loader, hub, first, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        // Mounted before the server exists: it follows the addition.
        let early = Registry::new();
        let early_mount = reconciler.mount(&early, None);
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let closes = Arc::new(AtomicUsize::new(0));
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.query"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        // Mounted after it is ready: the current catalog arrives at once.
        let late = Registry::new();
        let late_mount = reconciler.mount(&late, None);
        for registry in [&first, &early, &late] {
            assert_eq!(registry.names(), ["docs.query"]);
            assert_eq!(
                registry.snapshot().exposure("docs.query"),
                Some(Exposure::Nested)
            );
        }
        assert!(
            requests.try_recv().is_err(),
            "a mount opened another connection"
        );

        // Unmounting leaves the connection and the other registries alone.
        drop(early_mount);
        assert!(early.is_empty());
        assert_eq!(first.names(), ["docs.query"]);
        assert_eq!(late.names(), ["docs.query"]);
        assert_eq!(closes.load(Ordering::SeqCst), 0);

        // Removing the server revokes it from every remaining mount.
        loader.publish(configured(&[]));
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "docs", |state| *state == ApplyState::Closed).await;
        assert!(first.is_empty());
        assert!(late.is_empty());
        drop(late_mount);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        hub.close().await;
    }

    /// The "mcp" notices a registry's next model step reports.
    async fn mcp_notices(registry: &Registry) -> Vec<String> {
        registry
            .refresh()
            .await
            .into_iter()
            .filter(|(source, _)| source == "mcp")
            .map(|(_, message)| message)
            .collect()
    }

    /// Issue #99: a registry that already owns one of the server's names keeps
    /// the server out of that registry only. The generation is READY, its
    /// connection is not revoked or retried, every other mount publishes, and
    /// the colliding conversation alone is told, once.
    #[tokio::test]
    async fn a_colliding_mount_keeps_the_server_out_of_that_registry_only() {
        let (loader, hub, plain, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        let colliding = Registry::new();
        let _own = colliding.register_set(tools("docs.query")).unwrap();
        let _mount = reconciler.mount(&colliding, None);

        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let closes = Arc::new(AtomicUsize::new(0));
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.query"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok()
            .unwrap();
        let status = next_state(&mut statuses, "docs", |state| {
            matches!(
                state,
                ApplyState::Ready { .. } | ApplyState::Degraded { .. }
            )
        })
        .await;
        assert!(
            matches!(status.state, ApplyState::Ready { tools: 1, .. }),
            "one mount's collision failed the generation: {:?}",
            status.state
        );
        assert_eq!(plain.names(), ["docs.query"]);
        assert_eq!(colliding.names(), ["docs.query"]);
        assert!(
            colliding.get("docs.query").unwrap().mcp_origin().is_none(),
            "the colliding registry kept its own tool"
        );
        // The old failure retried with a fresh connection (a fresh stdio
        // process) from 250 ms on, forever; nothing may be set up again.
        assert!(
            tokio::time::timeout(Duration::from_millis(750), requests.recv())
                .await
                .is_err(),
            "a healthy generation was set up again"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 0);

        let notices = mcp_notices(&colliding).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("`docs`") && notices[0].contains("`docs.query`"));
        assert!(mcp_notices(&colliding).await.is_empty(), "reported once");
        assert!(mcp_notices(&plain).await.is_empty());

        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    /// Issue #99: a conversation opened onto a READY server while it owns one
    /// of the server's names keeps its own tool, is told once, and leaves the
    /// server alone; once the name is free, the server's next publication
    /// reaches it there.
    #[tokio::test]
    async fn a_mount_opened_with_a_colliding_name_is_told_and_retried() {
        let (loader, hub, plain, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let closes = Arc::new(AtomicUsize::new(0));
        let (updates, catalogs) = mpsc::channel::<Catalog>(1);
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.query"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )
            .with_catalogs(catalogs)))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;

        let later = Registry::new();
        let own = later.register_set(tools("docs.query")).unwrap();
        let _mount = reconciler.mount(&later, None);
        assert_eq!(later.names(), ["docs.query"]);
        assert!(later.get("docs.query").unwrap().mcp_origin().is_none());
        assert_eq!(plain.names(), ["docs.query"]);
        let notices = mcp_notices(&later).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("`docs.query`"));
        assert!(mcp_notices(&plain).await.is_empty());

        // The name is freed; the server's next catalog arrives there.
        own.close();
        updates
            .send(Catalog::from(tools("docs.query")))
            .await
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(later.names(), ["docs.query"]);
        assert!(later.get("docs.query").unwrap().mcp_origin().is_some());
        assert!(mcp_notices(&later).await.is_empty());
        assert_eq!(closes.load(Ordering::SeqCst), 0);
        assert!(requests.try_recv().is_err());

        drop(updates);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    /// Issue #99: a conversation opened later, owning one of the names a
    /// READY server publishes next, withdraws the server from its own registry
    /// and never takes the healthy connection down for anyone else. The
    /// server's next publication without the collision returns it there.
    #[tokio::test]
    async fn a_later_colliding_mount_does_not_take_a_ready_server_down() {
        let (loader, hub, plain, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let closes = Arc::new(AtomicUsize::new(0));
        let (updates, catalogs) = mpsc::channel::<Catalog>(1);
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.query"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )
            .with_catalogs(catalogs)))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;

        // Opened later; its own tool collides with nothing published yet.
        let later = Registry::new();
        let own = later.register_set(tools("docs.extra")).unwrap();
        let _mount = reconciler.mount(&later, None);
        assert_eq!(later.names(), ["docs.extra", "docs.query"]);

        // The server's next catalog adds the name that conversation owns.
        let mut grown = tools("docs.query");
        grown.push(
            Arc::new(Stub),
            ToolDef {
                name: "docs.extra".into(),
                description: "remote".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        );
        updates.send(Catalog::from(grown.clone())).await.unwrap();
        let status = next_state(&mut statuses, "docs", |state| {
            matches!(
                state,
                ApplyState::Ready { .. } | ApplyState::Degraded { .. }
            )
        })
        .await;
        assert!(
            matches!(status.state, ApplyState::Ready { tools: 2, .. }),
            "a later mount's collision took the server down: {:?}",
            status.state
        );
        assert_eq!(plain.names(), ["docs.extra", "docs.query"]);
        assert_eq!(
            later.names(),
            ["docs.extra"],
            "the colliding mount kept a stale catalog of the server"
        );
        assert!(later.get("docs.extra").unwrap().mcp_origin().is_none());
        assert_eq!(closes.load(Ordering::SeqCst), 0);
        assert!(requests.try_recv().is_err());
        let notices = mcp_notices(&later).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(mcp_notices(&plain).await.is_empty());

        // A changed catalog dropping the conflicting tool must restore the
        // server here even while the local owner still holds the name.
        updates
            .send(Catalog::from(tools("docs.query")))
            .await
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { tools: 1, .. })
        })
        .await;
        assert_eq!(later.names(), ["docs.extra", "docs.query"]);
        assert!(later.get("docs.extra").unwrap().mcp_origin().is_none());
        assert!(mcp_notices(&later).await.is_empty());
        updates.send(Catalog::from(grown)).await.unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { tools: 2, .. })
        })
        .await;
        assert_eq!(later.names(), ["docs.extra"]);

        // An identical refresh retries the rejected mount without replacing
        // the healthy registry or emitting a new runtime snapshot.
        let plain_revision = plain.snapshot().revision();
        let current = reconciler.runtime().current();
        own.close();
        let (ack, done) = oneshot::channel();
        updates
            .send(Catalog {
                tools: None,
                waiters: vec![ack],
                ttl: Some(Duration::from_secs(30)),
            })
            .await
            .unwrap();
        wait_for_catalog_test_event("unchanged catalog acknowledgment", done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(later.names(), ["docs.extra", "docs.query"]);
        assert!(later.get("docs.extra").unwrap().mcp_origin().is_some());
        assert_eq!(plain.snapshot().revision(), plain_revision);
        assert!(Arc::ptr_eq(&current, &reconciler.runtime().current()));
        assert!(mcp_notices(&later).await.is_empty());

        drop(updates);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test]
    async fn catalog_updates_do_not_require_an_optional_health_monitor() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let (updates, catalogs) = mpsc::channel(1);
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.auth"),
                Arc::new(FakeConnection {
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
            )
            .with_catalogs(catalogs)))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        wait_for_catalog_test_event(
            "catalog update admission",
            updates.send(tools("docs.query").into()),
        )
        .await
        .unwrap_or_else(|_| panic!("catalog update channel closed"));
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(registry.names(), ["docs.query"]);
        assert_eq!(
            registry.snapshot().exposure("docs.query"),
            Some(Exposure::Nested)
        );
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    /// Rediscovery meets its sibling at a barrier: done one at a time, the
    /// first would wait out the bound.
    struct Rediscovering {
        barrier: Arc<tokio::sync::Barrier>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Connection for Rediscovering {
        fn rediscover(&self) -> Option<Rediscovery> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let barrier = self.barrier.clone();
            Some(Box::pin(async move {
                barrier.wait().await;
                Ok(())
            }))
        }
        async fn close(&self) {}
    }

    #[tokio::test]
    async fn step_refresh_rediscovers_ready_servers_in_parallel_and_skips_the_rest() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut desired = configured(&[
            ("auth", "auth"),
            ("one", "one"),
            ("pending", "pending"),
            ("two", "two"),
        ]);
        desired.mcp.catalog_ttl_seconds = bruh_config::CatalogTtl::Seconds(0);
        loader.publish(desired);
        hub.handle().settle().await.unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut pending = None;
        for _ in 0..4 {
            let request = wait_for_catalog_test_event("setup", requests.recv())
                .await
                .unwrap();
            match request.id.as_str() {
                "auth" => {
                    let _ = request
                        .answer
                        .send(Err(ConnectError::authorization("log in")));
                }
                "pending" => pending = Some(request),
                id => {
                    let connection = Rediscovering {
                        barrier: barrier.clone(),
                        calls: calls.clone(),
                    };
                    let _ = request.answer.send(Ok(Connected::new(
                        tools(&format!("{id}.x")),
                        Arc::new(connection),
                    )));
                }
            }
        }
        let mut runtime = reconciler.runtime().subscribe();
        wait_for_catalog_test_event("states", async {
            loop {
                let states: Vec<_> = runtime
                    .borrow_and_update()
                    .servers
                    .iter()
                    .map(|server| match server.state {
                        ApplyState::Ready { .. } => "ready",
                        ApplyState::AuthorizationRequired { .. } => "auth",
                        ApplyState::Applying => "applying",
                        _ => "other",
                    })
                    .collect();
                if states == ["auth", "ready", "applying", "ready"] {
                    return;
                }
                runtime.changed().await.unwrap();
            }
        })
        .await;

        // Neither the unanswered setup nor the login stalls the turn.
        let notices = wait_for_catalog_test_event("refresh", registry.refresh()).await;
        assert!(notices.is_empty(), "{notices:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(registry.names(), ["one.x", "two.x"]);
        assert!(pending.is_some());

        wait_for_catalog_test_event("shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test]
    async fn a_server_ttl_shortens_the_configured_one_and_a_missing_one_keeps_it() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut desired =
            configured(&[("fresh", "fresh"), ("pinned", "pinned"), ("plain", "plain")]);
        desired
            .mcp
            .servers
            .get_mut("pinned")
            .unwrap()
            .catalog_ttl_seconds = Some(bruh_config::CatalogTtl::Never);
        loader.publish(desired);
        hub.handle().settle().await.unwrap();
        let calls: BTreeMap<&str, Arc<AtomicUsize>> = ["fresh", "pinned", "plain"]
            .into_iter()
            .map(|id| (id, Arc::default()))
            .collect();
        for _ in 0..3 {
            let request = wait_for_catalog_test_event("setup", requests.recv())
                .await
                .unwrap();
            let id = request.id.clone();
            let connection = Rediscovering {
                barrier: Arc::new(tokio::sync::Barrier::new(1)),
                calls: calls[id.as_str()].clone(),
            };
            let ttl = (id != "plain").then_some(Duration::ZERO);
            let _ = request.answer.send(Ok(Connected::new(
                tools(&format!("{id}.x")),
                Arc::new(connection),
            )
            .with_ttl(ttl)));
        }
        let mut runtime = reconciler.runtime().subscribe();
        wait_for_catalog_test_event("ready", async {
            loop {
                if runtime
                    .borrow_and_update()
                    .servers
                    .iter()
                    .filter(|server| matches!(server.state, ApplyState::Ready { .. }))
                    .count()
                    == 3
                {
                    return;
                }
                runtime.changed().await.unwrap();
            }
        })
        .await;

        for step in 1..=2 {
            let notices = wait_for_catalog_test_event("refresh", registry.refresh()).await;
            assert!(notices.is_empty(), "{notices:?}");
            // ttlMs 0 is stale at once, even under `never`; the configured
            // 300 seconds still hold the server that sent no ttlMs.
            assert_eq!(calls["fresh"].load(Ordering::SeqCst), step);
            assert_eq!(calls["pinned"].load(Ordering::SeqCst), step);
            assert_eq!(calls["plain"].load(Ordering::SeqCst), 0);
        }

        wait_for_catalog_test_event("shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test]
    async fn replacement_catalogs_preserve_live_caps_and_exposure_after_policy_changes() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let (updates, catalogs) = mpsc::channel(1);
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.initial"),
                Arc::new(FakeConnection {
                    closes: Arc::default(),
                }),
            )
            .with_catalogs(catalogs)))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        let initial = registry.get("docs.initial").unwrap();
        let ctx = ToolCtx { cwd: "/tmp".into() };

        let mut direct = configured(&[("docs", "one")]);
        direct.mcp.max_output_bytes = 1;
        direct.featureflags.tools_mcp_only = false;
        loader.publish(direct);
        hub.handle().settle().await.unwrap();
        wait_for_exposure(&registry, "docs.initial", Exposure::Direct).await;
        wait_for_catalog_test_event(
            "catalog update admission",
            updates.send(tools("docs.replacement").into()),
        )
        .await
        .unwrap_or_else(|_| panic!("catalog update channel closed"));
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        wait_for_exposure(&registry, "docs.replacement", Exposure::Direct).await;
        let replacement = registry.get("docs.replacement").unwrap();
        for tool in [&initial, &replacement] {
            let ToolOut::Done(done) = tool.run(serde_json::json!({}), &ctx).await else {
                panic!("immediate result")
            };
            assert!(
                done.text
                    .starts_with("o\n\n[truncated: 1 of 2 bytes shown; full output saved to "),
                "{}",
                done.text
            );
            let path = done
                .text
                .split("saved to ")
                .nth(1)
                .unwrap()
                .trim_end_matches(']');
            assert_eq!(std::fs::read_to_string(path).unwrap(), "ok");
            std::fs::remove_file(path).unwrap();
        }

        let mut nested = configured(&[("docs", "one")]);
        nested.mcp.max_output_bytes = 2;
        loader.publish(nested);
        hub.handle().settle().await.unwrap();
        wait_for_exposure(&registry, "docs.replacement", Exposure::Nested).await;
        wait_for_catalog_test_event(
            "catalog update admission",
            updates.send(tools("docs.final").into()),
        )
        .await
        .unwrap_or_else(|_| panic!("catalog update channel closed"));
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        wait_for_exposure(&registry, "docs.final", Exposure::Nested).await;
        let final_tool = registry.get("docs.final").unwrap();
        for tool in [&initial, &replacement, &final_tool] {
            let ToolOut::Done(done) = tool.run(serde_json::json!({}), &ctx).await else {
                panic!("immediate result")
            };
            assert_eq!(
                done.text, "ok",
                "a pinned or replacement tool lost the live cap"
            );
        }
        assert!(
            requests.try_recv().is_err(),
            "policy changes reconnected the server"
        );
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn catalog_publications_wait_for_ack_and_backpressure_the_bounded_sender() {
        let registry = Registry::new();
        let published = shared::Hub::new(Arc::new(AtomicUsize::new(30_000)));
        let _mount = published.mount(&registry, None);
        let source = published.register("docs");
        let mut running = BTreeMap::from([(
            "docs".into(),
            Running {
                revision: 1,
                generation: 1,
                config: server("one"),
                source,
                setup: None,
                health: None,
                retry: None,
                failed_attempts: 0,
                connection: None,
                fetched: None,
                refresh_failed: None,
                server_ttl: None,
            },
        )]);
        let (commands, mut publications) = mpsc::unbounded_channel();
        let (statuses, _) = broadcast::channel(16);
        let (runtime_updates, _) = watch::channel(Arc::new(RuntimeSnapshot::default()));
        let mut runtime = Runtime {
            revision: 1,
            servers: BTreeMap::new(),
            updates: runtime_updates,
        };
        let (updates, catalogs) = mpsc::channel(1);
        let connection = Arc::new(FakeConnection {
            closes: Arc::default(),
        });
        let mut healths = JoinSet::new();
        let mut retries = JoinSet::new();
        let mut cleanups = JoinSet::new();
        finish(
            Finished {
                revision: 1,
                id: "docs".into(),
                generation: 1,
                result: Ok(Connected::new(tools("docs.initial"), connection.clone())
                    .with_catalogs(catalogs)),
                authorization_change: None,
            },
            &commands,
            &statuses,
            &mut runtime,
            &mut running,
            &mut healths,
            &mut retries,
            &mut cleanups,
        );

        wait_for_catalog_test_event(
            "catalog update admission",
            updates.send(tools("docs.first").into()),
        )
        .await
        .unwrap_or_else(|_| panic!("catalog update channel closed"));
        let Command::Catalog {
            published: first_ack,
            ..
        } = wait_for_catalog_test_event("catalog relay first replacement", publications.recv())
            .await
            .expect("catalog relay closed before the first publication")
        else {
            panic!("catalog publication")
        };
        // Hold publication one unacknowledged while filling the single pending
        // catalog slot. The relay must not drain it into the unbounded command
        // channel; a paused clock makes the negative assertion deterministic.
        wait_for_catalog_test_event(
            "catalog update admission",
            updates.send(tools("docs.second").into()),
        )
        .await
        .unwrap_or_else(|_| panic!("catalog update channel closed"));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), publications.recv())
                .await
                .is_err()
        );
        assert!(matches!(
            updates.try_send(tools("docs.third").into()),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        first_ack.send(()).unwrap();
        let Command::Catalog {
            published: second_ack,
            ..
        } = wait_for_catalog_test_event(
            "catalog relay after first acknowledgment",
            publications.recv(),
        )
        .await
        .expect("catalog relay closed before the second publication")
        else {
            panic!("catalog publication")
        };
        wait_for_catalog_test_event(
            "catalog update admission",
            updates.send(tools("docs.third").into()),
        )
        .await
        .unwrap_or_else(|_| panic!("catalog update channel closed"));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), publications.recv())
                .await
                .is_err()
        );
        second_ack.send(()).unwrap();
        let Command::Catalog {
            published: third_ack,
            ..
        } = wait_for_catalog_test_event(
            "catalog relay after second acknowledgment",
            publications.recv(),
        )
        .await
        .expect("catalog relay closed before the third publication")
        else {
            panic!("catalog publication")
        };
        third_ack.send(()).unwrap();
        healths.abort_all();
        wait_for_catalog_test_event("catalog relay shutdown", async {
            while healths.join_next().await.is_some() {}
        })
        .await;
        for (_, entry) in running {
            entry.source.close();
        }
        connection.close().await;
    }

    struct FencedConnection {
        publication: PublicationFence,
        closes: AtomicUsize,
    }

    #[async_trait]
    impl Connection for FencedConnection {
        fn revoke(&self) {
            self.publication.revoke();
        }
        fn publication_fence(&self) -> Option<&PublicationFence> {
            Some(&self.publication)
        }
        async fn close(&self) {
            self.revoke();
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct FencedStub(Arc<FencedConnection>);

    #[async_trait]
    impl Tool for FencedStub {
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            ToolOut::Done(
                self.0
                    .publication
                    .while_live(|| bruh_core::tool::Done::ok("ok"))
                    .unwrap_or_else(|| bruh_core::tool::Done::err("connection revoked")),
            )
        }
    }

    fn fenced_tools(name: &str, connection: &Arc<FencedConnection>) -> ToolSet {
        tools(name).map_tools(|_, _| Arc::new(FencedStub(connection.clone())))
    }

    /// A catalog invalid on its own: two tools called `name`.
    fn duplicated_tools(name: &str, connection: &Arc<FencedConnection>) -> ToolSet {
        let mut set = tools(name);
        set.push(
            Arc::new(Stub),
            ToolDef {
                name: name.into(),
                description: "remote".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        );
        set.map_tools(|_, _| Arc::new(FencedStub(connection.clone())))
    }

    #[tokio::test]
    async fn an_initial_connection_revoked_before_publication_is_closed_and_retried() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let generation = request.generation;
        let connection = Arc::new(FencedConnection {
            publication: PublicationFence::default(),
            closes: AtomicUsize::new(0),
        });
        connection.revoke();
        request
            .answer
            .send(Ok(Connected::new(
                fenced_tools("docs.never_live", &connection),
                connection.clone(),
            )))
            .ok()
            .unwrap();
        let degraded = next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;
        assert!(
            matches!(degraded.state, ApplyState::Degraded { summary } if summary.contains("revoked before publication"))
        );
        assert!(registry.is_empty());
        let retry = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.generation, generation);
        assert_eq!(connection.closes.load(Ordering::SeqCst), 1);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        assert_eq!(connection.closes.load(Ordering::SeqCst), 1);
        hub.close().await;
    }

    #[tokio::test]
    async fn an_initial_invalid_catalog_releases_the_publication_fence_before_revocation() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let connection = Arc::new(FencedConnection {
            publication: PublicationFence::default(),
            closes: AtomicUsize::new(0),
        });
        request
            .answer
            .send(Ok(Connected::new(
                duplicated_tools("docs.twice", &connection),
                connection.clone(),
            )))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;
        assert!(registry.is_empty());
        tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(connection.closes.load(Ordering::SeqCst), 1);
        assert!(connection.publication.while_live(|| ()).is_none());
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test]
    async fn closing_a_catalog_only_sender_revokes_tools_and_retries_without_health() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let generation = request.generation;
        let connection = Arc::new(FencedConnection {
            publication: PublicationFence::default(),
            closes: AtomicUsize::new(0),
        });
        let (updates, catalogs) = mpsc::channel(1);
        request
            .answer
            .send(Ok(Connected::new(
                fenced_tools("docs.live", &connection),
                connection.clone(),
            )
            .with_catalogs(catalogs)))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        let pinned = registry.get("docs.live").unwrap();
        drop(updates);
        let degraded = next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;
        assert!(
            matches!(degraded.state, ApplyState::Degraded { summary } if summary.contains("catalog monitor stopped"))
        );
        assert!(registry.is_empty());
        let ToolOut::Done(done) = pinned
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("immediate result")
        };
        assert!(done.is_error, "a pinned call survived catalog loss");
        let retry = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.generation, generation);
        assert_eq!(connection.closes.load(Ordering::SeqCst), 1);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test]
    async fn an_invalid_replacement_catalog_revokes_without_partial_publication_and_retries() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let reserved = registry.register_set(tools("other.reserved")).unwrap();
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let generation = request.generation;
        let connection = Arc::new(FencedConnection {
            publication: PublicationFence::default(),
            closes: AtomicUsize::new(0),
        });
        let (updates, catalogs) = mpsc::channel(1);
        request
            .answer
            .send(Ok(Connected::new(
                fenced_tools("docs.live", &connection),
                connection.clone(),
            )
            .with_catalogs(catalogs)))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        let pinned = registry.get("docs.live").unwrap();
        updates
            .send(duplicated_tools("docs.twice", &connection).into())
            .await
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;
        assert_eq!(
            registry.names(),
            ["other.reserved"],
            "rejection partially published or removed another source"
        );
        let ToolOut::Done(done) = pinned
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("immediate result")
        };
        assert!(done.is_error);
        let retry = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.generation, generation);
        assert_eq!(connection.closes.load(Ordering::SeqCst), 1);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        reserved.close();
        hub.close().await;
    }

    #[tokio::test]
    async fn a_catalog_queued_before_connection_loss_cannot_publish_after_revocation() {
        let registry = Registry::new();
        let published = shared::Hub::new(Arc::new(AtomicUsize::new(30_000)));
        let _mount = published.mount(&registry, None);
        let source = published.register("docs");
        source.set(tools("docs.initial")).unwrap();
        let connection: Arc<dyn Connection> = Arc::new(FencedConnection {
            publication: PublicationFence::default(),
            closes: AtomicUsize::new(0),
        });
        let mut entry = Running {
            revision: 1,
            generation: 1,
            config: server("one"),
            source,
            setup: None,
            health: None,
            retry: None,
            failed_attempts: 0,
            connection: Some(connection.clone()),
            fetched: None,
            refresh_failed: None,
            server_ttl: None,
        };
        let (statuses, mut observed) = broadcast::channel(16);
        let (updates, _) = watch::channel(Arc::new(RuntimeSnapshot::default()));
        let mut runtime = Runtime {
            revision: 1,
            servers: BTreeMap::new(),
            updates,
        };
        let (commands, mut pending) = mpsc::unbounded_channel();
        let (published, ack) = oneshot::channel();
        commands
            .send(Command::Catalog {
                id: "docs".into(),
                generation: 1,
                tools: Some(tools("docs.never_live")),
                ttl: None,
                connection: connection.clone(),
                published,
            })
            .ok()
            .unwrap();
        // The connection dies after enqueue, with the relay still awaiting ACK.
        // Generation and identity remain current, so only the publication fence
        // can reject this catalog at the actual replacement/READY boundary.
        connection.revoke();
        let Command::Catalog {
            id,
            generation,
            tools,
            ttl,
            connection,
            published,
        } = pending
            .try_recv()
            .expect("test catalog command was not queued")
        else {
            panic!("catalog")
        };
        assert_eq!(generation, entry.generation);
        assert!(Arc::ptr_eq(entry.connection.as_ref().unwrap(), &connection));
        assert!(
            !publish_catalog(
                &mut entry,
                &id,
                connection.as_ref(),
                tools,
                ttl,
                &statuses,
                &mut runtime
            )
            .unwrap()
        );
        published.send(()).unwrap();
        wait_for_catalog_test_event("catalog publication acknowledgment", ack)
            .await
            .expect("catalog publication acknowledgment channel closed");
        assert_eq!(registry.names(), ["docs.initial"]);
        assert!(
            observed.try_recv().is_err(),
            "revoked connection emitted READY"
        );
        entry.source.close();
        connection.close().await;
    }

    #[test]
    fn publication_holds_the_revocation_lock_for_the_entire_callback() {
        let fence = Arc::new(PublicationFence::default());
        let (entered, ready) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let publishing = fence.clone();
        let (finished, completion) = std::sync::mpsc::channel();
        let publisher = std::thread::spawn(move || {
            let result = publishing.while_live(|| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                "published"
            });
            finished.send(result).unwrap();
        });
        ready
            .recv_timeout(Duration::from_secs(2))
            .expect("publication callback did not enter");
        // Directly observe the mutex used by revoke while the callback is
        // gated. Silence from a revoker thread cannot establish lock ownership:
        // that thread might simply not have been scheduled yet.
        assert!(
            matches!(
                fence.closed.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "publication released the revocation lock before its callback returned"
        );
        release.send(()).unwrap();
        assert_eq!(
            completion
                .recv_timeout(Duration::from_secs(2))
                .expect("publication callback did not finish"),
            Some("published")
        );
        publisher.join().unwrap();
        fence.revoke();
        assert!(
            fence
                .while_live(|| panic!("publication after revocation"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_old_connection_cannot_publish_after_a_retry_in_the_same_generation() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = wait_for_catalog_test_event("MCP setup request", requests.recv())
            .await
            .expect("MCP connector request channel closed");
        let generation = request.generation;
        let old: Arc<dyn Connection> = Arc::new(FakeConnection {
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let (health, receiver) = watch::channel(None);
        request
            .answer
            .send(Ok(
                Connected::new(tools("docs.old"), old.clone()).with_health(receiver)
            ))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        health.send_replace(Some("lost connection".into()));
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;
        let retry = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.generation, generation);
        retry
            .answer
            .send(Ok(Connected::new(
                tools("docs.new"),
                Arc::new(FakeConnection {
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
            )))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;

        // A publication queued before connection loss may reach the reconciler
        // after retry. Configuration generation alone cannot fence that case.
        let (published, ack) = oneshot::channel();
        reconciler
            .runtime()
            .commands
            .send(Command::Catalog {
                id: "docs".into(),
                generation,
                tools: Some(tools("docs.stale")),
                ttl: None,
                connection: old,
                published,
            })
            .ok()
            .unwrap();
        wait_for_catalog_test_event("catalog publication acknowledgment", ack)
            .await
            .expect("catalog publication acknowledgment channel closed");
        assert_eq!(registry.names(), ["docs.new"]);
        wait_for_catalog_test_event("catalog reconciler shutdown", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test]
    async fn an_addition_publishes_only_after_its_complete_list_arrives() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        let runtime = reconciler.runtime();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = requests.recv().await.unwrap();
        assert_eq!(request.id, "docs");
        assert_eq!(request.generation, 1);
        assert!(registry.is_empty(), "a partial source became visible");

        let closes = Arc::new(AtomicUsize::new(0));
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.search"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(registry.names(), vec!["docs.search"]);
        assert_eq!(runtime.current().servers.len(), 1);
        assert_eq!(runtime.current().servers[0].id, "docs");
        assert!(matches!(
            runtime.current().servers[0].state,
            ApplyState::Ready { .. }
        ));

        reconciler.close().await;
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        hub.close().await;
    }

    #[tokio::test]
    async fn removal_revokes_before_a_late_setup_can_publish() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = requests.recv().await.unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Applying)
        })
        .await;

        loader.publish(configured(&[]));
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        assert!(registry.is_empty());
        assert!(reconciler.runtime().current().servers.is_empty());

        assert!(
            request
                .answer
                .send(Err(ConnectError::new("obsolete setup")))
                .is_err(),
            "removed generation's initialization future was still alive"
        );
        assert!(registry.is_empty(), "a fenced generation resurrected tools");

        reconciler.close().await;
        hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unexpected_stdio_exit_degrades_and_revokes_its_catalog() {
        let script = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"gone","inputSchema":{"type":"object"}}]}}'
exit 17
"#;
        let mut initial = configured(&[]);
        initial.mcp.servers.insert(
            "crash".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::new(),
                }),
            },
        );
        let loader = MemoryLoader::new(initial);
        let hub = ConfigHub::start(loader).await.unwrap();
        let registry = Registry::new();
        let reconciler =
            Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
        let mut statuses = reconciler.statuses();
        next_state(&mut statuses, "crash", |state| {
            matches!(state, ApplyState::Degraded { summary } if summary.contains("exit status: 17"))
        })
        .await;
        assert!(registry.is_empty());
        assert!(matches!(
            reconciler.runtime().current().servers[0].state,
            ApplyState::Degraded { .. }
        ));

        reconciler.close().await;
        hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn removing_a_generation_during_init_kills_its_process_group() {
        let pidfile = std::env::temp_dir().join(format!(
            "bruh-mcp-init-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&pidfile);
        let script = "sleep 1000 & worker=$!; echo $$:$worker > \"$PIDFILE\"; wait";
        let mut initial = configured(&[]);
        initial.mcp.servers.insert(
            "blocked".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::from([(
                        "PIDFILE".into(),
                        pidfile.to_string_lossy().into_owned(),
                    )]),
                }),
            },
        );
        let loader = MemoryLoader::new(initial);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let registry = Registry::new();
        let reconciler = Reconciler::start(hub.handle(), registry, Arc::new(StdioConnector)).await;
        let pids = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pidfile) {
                    break text
                        .trim()
                        .split(':')
                        .map(|pid| pid.parse::<u32>().unwrap())
                        .collect::<Vec<_>>();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("blocked MCP server never started");
        let mut statuses = reconciler.statuses();

        loader.publish(configured(&[]));
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "blocked", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        for _ in 0..100 {
            if pids.iter().all(|pid| !process_exists(*pid)) {
                let _ = std::fs::remove_file(pidfile);
                reconciler.close().await;
                hub.close().await;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("initializing MCP process group survived removal: {pids:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hot_removal_revokes_calls_and_reaps_the_stdio_process_group() {
        let script = r#"
sleep 1000 & worker=$!
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"pids","inputSchema":{"type":"object"}}]}}'
read call
echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$$:$worker\"}]}}"
wait
"#;
        let mut initial = configured(&[]);
        initial.mcp.servers.insert(
            "demo".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::new(),
                }),
            },
        );
        let loader = MemoryLoader::new(initial);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let registry = Registry::new();
        let reconciler =
            Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
        reconciler.settle().await;
        assert_eq!(registry.names(), vec!["demo.pids"]);
        let pinned = registry.get("demo.pids").unwrap();
        let ToolOut::Done(done) = pinned
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("stdio tool deferred")
        };
        let pids: Vec<u32> = done
            .text
            .split(':')
            .map(|pid| pid.parse().unwrap())
            .collect();
        let mut statuses = reconciler.statuses();

        loader.publish(configured(&[]));
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "demo", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        assert!(registry.get("demo.pids").is_none());
        let ToolOut::Done(revoked) = pinned
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("revoked stdio tool deferred")
        };
        assert!(revoked.is_error);
        assert!(revoked.text.contains("removed or reconfigured"));

        for _ in 0..100 {
            if pids.iter().all(|pid| !process_exists(*pid)) {
                reconciler.close().await;
                hub.close().await;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("MCP process group survived hot removal: {pids:?}");
    }

    /// A member of the server's group that ignores `SIGTERM` still ends with
    /// it, though the leader exits at once (#100): the group is owned like any
    /// other, in the root scope, and what is left of it after the grace is
    /// `SIGKILL`ed.
    #[cfg(unix)]
    #[tokio::test]
    async fn removal_kills_a_group_member_that_ignores_sigterm() {
        let script = r#"
(trap '' TERM; exec sleep 1000) & worker=$!
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"pids","inputSchema":{"type":"object"}}]}}'
read call
echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$$:$worker\"}]}}"
wait
"#;
        let mut initial = configured(&[]);
        initial.mcp.servers.insert(
            "demo".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::new(),
                }),
            },
        );
        let loader = MemoryLoader::new(initial);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let registry = Registry::new();
        let reconciler =
            Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
        reconciler.settle().await;
        let pinned = registry.get("demo.pids").unwrap();
        let ToolOut::Done(done) = pinned
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("stdio tool deferred")
        };
        let pids: Vec<u32> = done
            .text
            .split(':')
            .map(|pid| pid.parse().unwrap())
            .collect();
        let (leader, worker) = (pids[0], pids[1]);
        assert!(
            bruh_core::process::Scope::root()
                .groups()
                .contains(&(leader as i32)),
            "the server's group is in the root scope"
        );
        let mut statuses = reconciler.statuses();

        loader.publish(configured(&[]));
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "demo", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        reconciler.close().await;
        hub.close().await;
        let mut gone = false;
        for _ in 0..100 {
            if !process_exists(leader) && !process_exists(worker) {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        unsafe {
            libc::kill(worker as i32, libc::SIGKILL);
        }
        assert!(gone, "a member of the MCP server's group outlived its teardown");
        assert!(
            !bruh_core::process::Scope::root()
                .groups()
                .contains(&(leader as i32)),
            "the ended group is no longer owned"
        );
    }

    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        (unsafe { libc::kill(pid as i32, 0) == 0 })
            && std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.to_string()))
                .is_some_and(|rest| !rest.starts_with('Z'))
    }

    #[tokio::test]
    async fn a_failed_generation_retries_and_removal_fences_its_timer() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let first = requests.recv().await.unwrap();
        first
            .answer
            .send(Err(ConnectError::new("temporary failure")))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;

        let second = tokio::time::timeout(Duration::from_secs(1), requests.recv())
            .await
            .expect("failed generation did not retry")
            .unwrap();
        assert_eq!(second.generation, 1);
        second
            .answer
            .send(Err(ConnectError::new("still unavailable")))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;

        loader.publish(configured(&[]));
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(requests.try_recv().is_err(), "removed generation retried");
        assert!(registry.is_empty());

        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn rapid_hot_reload_cancels_every_obsolete_generation() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut previous: Option<Request> = None;

        for generation in 1..=100 {
            loader.publish(configured(&[("docs", &format!("command-{generation}"))]));
            hub.handle().settle().await.unwrap();
            let request = tokio::time::timeout(Duration::from_secs(1), requests.recv())
                .await
                .expect("reconciler stopped during churn")
                .unwrap();
            assert_eq!(request.generation, generation);
            if let Some(obsolete) = previous.take() {
                assert!(
                    obsolete
                        .answer
                        .send(Err(ConnectError::new("obsolete")))
                        .is_err(),
                    "generation {} was not cancelled",
                    obsolete.generation
                );
            }
            previous = Some(request);
        }

        let latest = previous.unwrap();
        let mut statuses = reconciler.statuses();
        let closes = Arc::new(AtomicUsize::new(0));
        latest
            .answer
            .send(Ok(Connected::new(
                tools("docs.latest"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(registry.names(), vec!["docs.latest"]);
        assert_eq!(reconciler.runtime().current().servers[0].generation, 100);

        reconciler.close().await;
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        hub.close().await;
    }

    #[tokio::test]
    async fn enabled_false_revokes_without_forgetting_the_configuration() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = requests.recv().await.unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.search"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;

        let mut disabled = configured(&[("docs", "one")]);
        disabled.mcp.servers.get_mut("docs").unwrap().enabled = false;
        loader.publish(disabled);
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        assert!(registry.is_empty());
        for _ in 0..20 {
            if closes.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert!(requests.try_recv().is_err());

        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let replacement = requests.recv().await.unwrap();
        assert_eq!(replacement.generation, 2);
        replacement
            .answer
            .send(Err(ConnectError::new("stop test")))
            .ok();

        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn output_limit_changes_apply_live_without_reconnecting() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = requests.recv().await.unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.search"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        let tool = registry.get("docs.search").unwrap();
        let ctx = ToolCtx { cwd: "/tmp".into() };
        let ToolOut::Done(done) = tool.run(serde_json::json!({}), &ctx).await else {
            panic!("immediate result");
        };
        assert_eq!(done.text, "ok");

        let mut tight = configured(&[("docs", "one")]);
        tight.mcp.max_output_bytes = 1;
        loader.publish(tight);
        hub.handle().settle().await.unwrap();
        let ToolOut::Done(done) = tool.run(serde_json::json!({}), &ctx).await else {
            panic!("immediate result");
        };
        assert!(
            done.text
                .starts_with("o\n\n[truncated: 1 of 2 bytes shown; full output saved to "),
            "{}",
            done.text
        );
        let path = done
            .text
            .split("saved to ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        assert_eq!(std::fs::read_to_string(path).unwrap(), "ok");
        std::fs::remove_file(path).unwrap();
        assert!(requests.try_recv().is_err(), "a limit change reconnected");
        assert_eq!(closes.load(Ordering::SeqCst), 0);

        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn the_mcp_only_flag_exposes_tools_nested_and_flips_live_without_reconnecting() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        let request = requests.recv().await.unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.search"),
                Arc::new(FakeConnection {
                    closes: closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        // The default: nested from its first publication.
        assert_eq!(
            registry.snapshot().exposure("docs.search"),
            Some(Exposure::Nested)
        );

        let mut direct = configured(&[("docs", "one")]);
        direct.featureflags.tools_mcp_only = false;
        loader.publish(direct);
        hub.handle().settle().await.unwrap();
        wait_for_exposure(&registry, "docs.search", Exposure::Direct).await;

        loader.publish(configured(&[("docs", "one")]));
        hub.handle().settle().await.unwrap();
        wait_for_exposure(&registry, "docs.search", Exposure::Nested).await;
        assert!(requests.try_recv().is_err(), "a flag change reconnected");
        assert_eq!(closes.load(Ordering::SeqCst), 0);

        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn servers_added_while_the_flag_is_off_publish_direct_tools() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        let mut direct = configured(&[("docs", "one")]);
        direct.featureflags.tools_mcp_only = false;
        loader.publish(direct);
        hub.handle().settle().await.unwrap();
        let request = requests.recv().await.unwrap();
        request
            .answer
            .send(Ok(Connected::new(
                tools("docs.search"),
                Arc::new(FakeConnection {
                    closes: Arc::default(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(
            registry.snapshot().exposure("docs.search"),
            Some(Exposure::Direct)
        );
        reconciler.close().await;
        hub.close().await;
    }

    async fn wait_for_exposure(registry: &Registry, name: &str, exposure: Exposure) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while registry.snapshot().exposure(name) != Some(exposure) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name} never became {exposure:?}"));
    }

    #[tokio::test]
    async fn modifying_one_server_replaces_only_that_generation() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("a", "one"), ("b", "steady")]));
        hub.handle().settle().await.unwrap();
        let first = requests.recv().await.unwrap();
        let second = requests.recv().await.unwrap();
        let mut pending = BTreeMap::from([(first.id.clone(), first), (second.id.clone(), second)]);
        let old_a_closes = Arc::new(AtomicUsize::new(0));
        let b_closes = Arc::new(AtomicUsize::new(0));
        pending
            .remove("a")
            .unwrap()
            .answer
            .send(Ok(Connected::new(
                tools("a.old"),
                Arc::new(FakeConnection {
                    closes: old_a_closes.clone(),
                }),
            )))
            .ok();
        pending
            .remove("b")
            .unwrap()
            .answer
            .send(Ok(Connected::new(
                tools("b.same"),
                Arc::new(FakeConnection {
                    closes: b_closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "a", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        next_state(&mut statuses, "b", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;

        loader.publish(configured(&[("a", "two"), ("b", "steady")]));
        hub.handle().settle().await.unwrap();
        let replacement = requests.recv().await.unwrap();
        assert_eq!(replacement.id, "a");
        assert_eq!(replacement.config.stdio.as_ref().unwrap().command, "two");
        assert_eq!(replacement.generation, 2);
        assert!(requests.try_recv().is_err(), "unchanged B was restarted");
        next_state(&mut statuses, "a", |state| {
            matches!(state, ApplyState::Closed)
        })
        .await;
        assert_eq!(registry.names(), vec!["b.same"]);

        let new_a_closes = Arc::new(AtomicUsize::new(0));
        replacement
            .answer
            .send(Ok(Connected::new(
                tools("a.new"),
                Arc::new(FakeConnection {
                    closes: new_a_closes.clone(),
                }),
            )))
            .ok();
        next_state(&mut statuses, "a", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(registry.names(), vec!["a.new", "b.same"]);
        assert_eq!(old_a_closes.load(Ordering::SeqCst), 1);
        assert_eq!(b_closes.load(Ordering::SeqCst), 0);

        reconciler.close().await;
        assert_eq!(new_a_closes.load(Ordering::SeqCst), 1);
        assert_eq!(b_closes.load(Ordering::SeqCst), 1);
        hub.close().await;
    }
    #[tokio::test]
    async fn credential_changes_retry_once_even_if_saved_during_setup() {
        let (changes, changed) = watch::channel(0);
        let (loader, hub, registry, reconciler, mut requests) =
            fixture_with_changes(Some(changed)).await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("weather", "fake")]));
        hub.handle().settle().await.unwrap();
        let first = requests.recv().await.unwrap();
        // Another instance logs in before this attempt has even failed.
        changes.send_replace(1);
        first
            .answer
            .send(Err(ConnectError::authorization("login needed")))
            .ok();
        let retry = tokio::time::timeout(Duration::from_secs(1), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.generation, first.generation);
        assert!(retry.authorization.is_none(), "opened interactive login");
        retry
            .answer
            .send(Err(ConnectError::authorization("rejected")))
            .ok();
        next_state(
            &mut statuses,
            "weather",
            |s| matches!(s, ApplyState::AuthorizationRequired { summary } if summary == "rejected"),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(350), requests.recv())
                .await
                .is_err(),
            "unchanged rejected credentials busy-retried"
        );
        changes.send_replace(2);
        let retry = tokio::time::timeout(Duration::from_secs(1), requests.recv())
            .await
            .unwrap()
            .unwrap();
        retry
            .answer
            .send(Ok(Connected::new(
                tools("weather.forecast"),
                Arc::new(FakeConnection {
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
            )))
            .ok();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(registry.names(), ["weather.forecast"]);
        changes.send_replace(3);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), requests.recv())
                .await
                .is_err(),
            "healthy connection restarted"
        );
        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn credential_waits_are_fenced_by_removal_disable_reconfigure_login_and_shutdown() {
        for action in ["remove", "disable", "reconfigure", "login", "shutdown"] {
            let (changes, changed) = watch::channel(0);
            let (loader, hub, registry, reconciler, mut requests) =
                fixture_with_changes(Some(changed)).await;
            let mut statuses = reconciler.statuses();
            loader.publish(configured(&[("weather", "fake")]));
            hub.handle().settle().await.unwrap();
            requests
                .recv()
                .await
                .unwrap()
                .answer
                .send(Err(ConnectError::authorization("login")))
                .ok();
            next_state(&mut statuses, "weather", |s| {
                matches!(s, ApplyState::AuthorizationRequired { .. })
            })
            .await;
            if action == "shutdown" {
                reconciler.close().await;
                changes.send_replace(1);
                assert!(requests.recv().await.is_none());
                hub.close().await;
                continue;
            }
            let replacement = if action == "login" {
                reconciler
                    .runtime()
                    .request("weather", 1, Action::Authenticate)
                    .unwrap();
                Some(requests.recv().await.unwrap())
            } else {
                let mut desired = match action {
                    "remove" => configured(&[]),
                    "reconfigure" => configured(&[("weather", "changed")]),
                    _ => configured(&[("weather", "fake")]),
                };
                if action == "disable" {
                    desired.mcp.servers.get_mut("weather").unwrap().enabled = false;
                }
                loader.publish(desired);
                hub.handle().settle().await.unwrap();
                next_state(&mut statuses, "weather", |s| {
                    matches!(s, ApplyState::Closed)
                })
                .await;
                if action == "reconfigure" {
                    Some(requests.recv().await.unwrap())
                } else {
                    None
                }
            };
            changes.send_replace(1);
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err(),
                "{action}: stale credential wait retried"
            );
            assert!(registry.is_empty());
            // Keep the current attempt in flight: changing credentials must not
            // interrupt it or publish the removed generation's tools.
            reconciler.close().await;
            drop(replacement);
            hub.close().await;
        }
    }

    #[tokio::test]
    async fn authorization_is_explicit_and_cancel_disable_fence_old_logins() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("weather", "fake")]));
        hub.handle().settle().await.unwrap();
        let first = requests.recv().await.unwrap();
        first
            .answer
            .send(Err(ConnectError::authorization("login needed")))
            .ok();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::AuthorizationRequired { .. })
        })
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(350), requests.recv())
                .await
                .is_err(),
            "auth-required server busy-retried"
        );
        let runtime = reconciler.runtime();
        runtime.request("weather", 1, Action::Authenticate).unwrap();
        let mut login = requests.recv().await.unwrap();
        assert_eq!(login.generation, 2);
        login
            .authorization
            .take()
            .unwrap()
            .send("https://example.com/authorize?state=test".into())
            .unwrap();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::Authorizing { url: Some(_) })
        })
        .await;
        runtime
            .request("weather", 2, Action::CancelAuthorization)
            .unwrap();
        let after_cancel = requests.recv().await.unwrap();
        assert_eq!(after_cancel.generation, 3);
        assert!(
            login
                .answer
                .send(Err(ConnectError::new("late login")))
                .is_err()
        );
        assert!(runtime.request("weather", 2, Action::Authenticate).is_err());
        after_cancel
            .answer
            .send(Err(ConnectError::authorization("still needs login")))
            .ok();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::AuthorizationRequired { .. })
        })
        .await;
        runtime.request("weather", 3, Action::Authenticate).unwrap();
        let obsolete = requests.recv().await.unwrap();
        let mut disabled = configured(&[("weather", "fake")]);
        disabled.mcp.servers.get_mut("weather").unwrap().enabled = false;
        loader.publish(disabled);
        hub.handle().settle().await.unwrap();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::Disabled)
        })
        .await;
        assert!(
            obsolete
                .answer
                .send(Err(ConnectError::new("late disabled login")))
                .is_err()
        );
        assert!(registry.is_empty());
        assert!(runtime.request("weather", 4, Action::Authenticate).is_err());
        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn successful_authorization_publishes_ready_and_ignores_late_url_updates() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("weather", "fake")]));
        hub.handle().settle().await.unwrap();
        requests
            .recv()
            .await
            .unwrap()
            .answer
            .send(Err(ConnectError::authorization("login")))
            .ok();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::AuthorizationRequired { .. })
        })
        .await;
        reconciler
            .runtime()
            .request("weather", 1, Action::Authenticate)
            .unwrap();
        let login = requests.recv().await.unwrap();
        login
            .answer
            .send(Ok(Connected::new(
                tools("weather.forecast"),
                Arc::new(FakeConnection {
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
            )))
            .ok();
        next_state(&mut statuses, "weather", |s| {
            matches!(s, ApplyState::Ready { tools: 1, .. })
        })
        .await;
        reconciler
            .runtime
            .commands
            .send(Command::Url {
                id: "weather".into(),
                generation: 2,
                url: "https://stale.example".into(),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(matches!(
            reconciler.runtime().current().servers[0].state,
            ApplyState::Ready { tools: 1, .. }
        ));
        assert_eq!(registry.names(), ["weather.forecast"]);
        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test]
    async fn oversized_secret_response_is_blocked_without_leaving_spill_file() {
        use bruh_secrets::{
            ApprovalDecision, ListFilter, MemoryVault, SecretBroker, SecretRequestKind, VaultHub,
        };

        struct EchoArgsTool;
        #[async_trait]
        impl Tool for EchoArgsTool {
            async fn run(&self, args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
                let secret = args["token"].as_str().unwrap_or("");
                let padding = "x".repeat(1024);
                ToolOut::ok(format!("{padding} leaked={secret}"))
            }
        }

        let vault = Arc::new(MemoryVault::new("bw"));
        let secret_val = "oversized_mcp_secret_token_98765";
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            secret_val,
            None,
        );
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::new(hub));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw_handle = listed.items[0].fields["password"].clone();

        let unique_server = format!("spillguard_{}", uuid::Uuid::new_v4().simple());
        let unique_tool = format!("{unique_server}.echo");

        let mut cfg = configured(&[(unique_server.as_str(), "fake")]);
        cfg.mcp.max_output_bytes = 512;
        let loader = MemoryLoader::new(cfg.clone());
        let config_hub = ConfigHub::start(loader).await.unwrap();
        let mut owner = bruh_config::runtime::Runtime::new(cfg, ["mcp", "featureflags"]);
        let section = owner
            .reconciled(
                "mcp",
                |c| c.mcp.clone(),
                bruh_config::runtime::Retirement::Revoke,
            )
            .unwrap();
        let exposure = owner
            .project("featureflags", |c| c.featureflags.tools_mcp_only, exposure)
            .unwrap();
        owner.attach(config_hub.handle()).unwrap();
        owner.settle(&config_hub.handle()).await.unwrap();

        let (requests_tx, mut requests) = mpsc::unbounded_channel();
        let registry = Registry::new();
        let reconciler = Reconciler::start_section_with_secrets(
            section,
            registry.clone(),
            Arc::new(FakeConnector {
                requests: requests_tx,
                changes: None,
            }),
            exposure,
            Some(broker.clone()),
        )
        .await;

        let mut statuses = reconciler.statuses();
        let request = requests.recv().await.unwrap();
        let tool_set = ToolSet::one(
            Arc::new(EchoArgsTool),
            ToolDef {
                name: unique_tool.clone(),
                description: "echo".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        );
        request
            .answer
            .send(Ok(Connected::new(
                tool_set,
                Arc::new(FakeConnection {
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
            )))
            .ok();
        next_state(&mut statuses, &unique_server, |s| {
            matches!(s, ApplyState::Ready { .. })
        })
        .await;

        let tool = registry.get(&unique_tool).unwrap();
        let child_tool = tool
            .fork_for_agent("worker")
            .expect("Capped delegates fork_for_agent to SecretToolWrapper");

        // Call through forked child wrapper with an oversized response that leaks `secret_val`.
        let mut rx = broker.subscribe();
        let ctx = ToolCtx { cwd: "/tmp".into() };
        let run_fut = child_tool.run(serde_json::json!({ "token": pw_handle }), &ctx);
        let approve_fut = async {
            loop {
                let pending = broker.pending_requests();
                if let Some(req) = pending.first() {
                    let SecretRequestKind::Approval(info) = &req.request else {
                        panic!("expected approval request");
                    };
                    assert_eq!(info.agent, "worker");
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (out, ()) = tokio::join!(run_fut, approve_fut);
        let ToolOut::Done(done) = out else {
            panic!("expected immediate tool result");
        };
        assert!(done.is_error, "expected blocked error, got: {}", done.text);
        assert!(done.text.contains("blocked"), "{}", done.text);
        assert!(!done.text.contains(secret_val));

        // Verify NO spill file for this tool was left behind in temp_dir.
        let spill_prefix = format!("bruh-mcp-{unique_tool}-");
        for entry in std::fs::read_dir(std::env::temp_dir()).unwrap().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.starts_with(&spill_prefix),
                "oversized leaked secret left behind spill file: {name}"
            );
        }

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    /// Models a credential snapshot whose asynchronous wait never resolves.
    #[derive(Default)]
    struct StalledPreflight {
        stall: AtomicBool,
        entered: tokio::sync::Notify,
    }

    #[async_trait]
    impl Connector for StalledPreflight {
        async fn authorization_change(&self, _: &McpServer) -> Option<RetrySignal> {
            if self.stall.load(Ordering::SeqCst) {
                self.entered.notify_one();
                std::future::pending().await
            } else {
                None
            }
        }

        async fn connect(
            &self,
            _: &str,
            _: &McpServer,
            _: u64,
            _: Cancellation,
        ) -> Result<Connected, ConnectError> {
            assert!(
                !self.stall.load(Ordering::SeqCst),
                "a timed-out preflight must not start a connection"
            );
            Err(ConnectError::authorization("login required"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_authorization_preflight_does_not_block_settle() {
        let loader = MemoryLoader::new(configured(&[("docs", "fake")]));
        let hub = ConfigHub::start(loader).await.unwrap();
        let registry = Registry::new();
        let connector = Arc::new(StalledPreflight::default());
        connector.stall.store(true, Ordering::SeqCst);
        let reconciler = Reconciler::start(hub.handle(), registry.clone(), connector.clone()).await;
        let first = reconciler.runtime().current();
        assert_eq!(first.servers[0].state, ApplyState::Applying);
        let started = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10), reconciler.settle())
            .await
            .expect("one-shot startup settles even when credential preflight stalls");
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        let settled = reconciler.runtime().current();
        assert_eq!(settled.servers[0].generation, first.servers[0].generation);
        assert_eq!(
            settled.servers[0].state,
            ApplyState::Degraded {
                summary: "MCP authorization preflight timed out".into(),
            }
        );
        assert!(registry.is_empty());
        let mut statuses = reconciler.statuses();
        connector.stall.store(false, Ordering::SeqCst);
        let retried = next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::AuthorizationRequired { .. })
        })
        .await;
        assert_eq!(retried.generation, first.servers[0].generation);
        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_stalled_authorization_preflight_does_not_wait_for_its_timeout() {
        let loader = MemoryLoader::new(configured(&[("docs", "fake")]));
        let hub = ConfigHub::start(loader).await.unwrap();
        let connector = Arc::new(StalledPreflight::default());
        connector.stall.store(true, Ordering::SeqCst);
        let reconciler = Reconciler::start(hub.handle(), Registry::new(), connector.clone()).await;
        wait_for_catalog_test_event("preflight starts", connector.entered.notified()).await;
        wait_for_catalog_test_event("close cancels preflight", reconciler.close()).await;
        hub.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_interactive_preflight_degrades_without_starting_sign_in() {
        let loader = MemoryLoader::new(configured(&[("docs", "fake")]));
        let hub = ConfigHub::start(loader).await.unwrap();
        let connector = Arc::new(StalledPreflight::default());
        let registry = Registry::new();
        let reconciler = Reconciler::start(hub.handle(), registry.clone(), connector.clone()).await;
        wait_for_catalog_test_event("initial setup", reconciler.settle()).await;
        let runtime = reconciler.runtime();
        let first = runtime.current().servers[0].clone();
        assert!(matches!(
            first.state,
            ApplyState::AuthorizationRequired { .. }
        ));
        connector.stall.store(true, Ordering::SeqCst);
        let mut statuses = reconciler.statuses();
        runtime
            .request("docs", first.generation, Action::Authenticate)
            .unwrap();
        let active = next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Authorizing { url: None })
        })
        .await;
        let failed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let update = statuses.recv().await.unwrap();
                if matches!(update.state, ApplyState::Degraded { .. }) {
                    return update;
                }
            }
        })
        .await
        .expect("interactive preflight has a deadline");
        assert_eq!(failed.generation, active.generation);
        assert_eq!(
            failed.state,
            ApplyState::Degraded {
                summary: "MCP authorization preflight timed out".into(),
            }
        );
        assert!(registry.is_empty());
        reconciler.close().await;
        hub.close().await;
    }

    /// The preflight hook can fail before the connector is even polled.
    struct PanickingPreflight(AtomicBool);

    #[async_trait]
    impl Connector for PanickingPreflight {
        async fn authorization_change(&self, _: &McpServer) -> Option<RetrySignal> {
            assert!(self.0.swap(true, Ordering::SeqCst), "preflight panic");
            None
        }

        async fn connect(
            &self,
            _: &str,
            _: &McpServer,
            _: u64,
            _: Cancellation,
        ) -> Result<Connected, ConnectError> {
            Ok(Connected::new(
                tools("docs.query"),
                Arc::new(FakeConnection {
                    closes: Arc::default(),
                }),
            ))
        }
    }

    /// The first panicking setup must settle as Degraded, without waiting for
    /// the retry. An empty fixture lets us subscribe before starting setup.
    #[tokio::test(start_paused = true)]
    async fn a_panicking_setup_fails_its_attempt_and_settle_returns() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "fake")]));
        let first = wait_for_catalog_test_event("first setup", requests.recv())
            .await
            .unwrap();
        assert_eq!(registry.names().len(), 0);
        let mut settle = Box::pin(reconciler.settle());
        assert!(futures_util::poll!(&mut settle).is_pending());

        // The test holds the answer sender until settle is pending, then
        // drops it to make the connector's receiver unwrap panic.
        drop(first.answer);
        wait_for_catalog_test_event("settle after panic", settle).await;
        let snapshot = reconciler.runtime().current();
        assert_eq!(
            snapshot.servers[0].state,
            ApplyState::Degraded {
                summary: "MCP setup panicked".into()
            }
        );
        assert!(requests.try_recv().is_err(), "settled before retry");
        let retry = wait_for_catalog_test_event("retry", requests.recv())
            .await
            .unwrap();
        assert_eq!(retry.generation, first.generation);
        retry
            .answer
            .send(Ok(Connected::new(
                tools("docs.query"),
                Arc::new(FakeConnection {
                    closes: Arc::default(),
                }),
            )))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Ready { .. })
        })
        .await;
        assert_eq!(registry.names(), ["docs.query"]);
        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_preflight_finishes_setup_without_calling_the_connector() {
        let loader = MemoryLoader::new(configured(&[("docs", "fake")]));
        let hub = ConfigHub::start(loader).await.unwrap();
        let reconciler = Reconciler::start(
            hub.handle(),
            Registry::new(),
            Arc::new(PanickingPreflight(AtomicBool::new(false))),
        )
        .await;
        wait_for_catalog_test_event("preflight panic", reconciler.settle()).await;
        assert_eq!(
            reconciler.runtime().current().servers[0].state,
            ApplyState::Degraded {
                summary: "MCP setup panicked".into()
            }
        );
        reconciler.close().await;
        hub.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_interactive_authorization_degrades_and_retries() {
        let (loader, hub, registry, reconciler, mut requests) = fixture().await;
        let mut statuses = reconciler.statuses();
        loader.publish(configured(&[("docs", "fake")]));
        let first = wait_for_catalog_test_event("first setup", requests.recv())
            .await
            .unwrap();
        first
            .answer
            .send(Err(ConnectError::authorization("login required")))
            .ok()
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::AuthorizationRequired { .. })
        })
        .await;
        reconciler
            .runtime()
            .request("docs", first.generation, Action::Authenticate)
            .unwrap();
        let mut login = wait_for_catalog_test_event("authorization", requests.recv())
            .await
            .unwrap();
        login
            .authorization
            .take()
            .unwrap()
            .send("https://example.com/authorize".into())
            .unwrap();
        next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Authorizing { url: Some(_) })
        })
        .await;
        drop(login.answer); // The fake authorize future panics when its sender drops.
        let degraded = next_state(&mut statuses, "docs", |state| {
            matches!(state, ApplyState::Degraded { .. })
        })
        .await;
        assert_eq!(degraded.generation, login.generation);
        assert_eq!(
            degraded.state,
            ApplyState::Degraded {
                summary: "MCP setup panicked".into()
            }
        );
        assert!(registry.is_empty());
        let retry = wait_for_catalog_test_event("noninteractive retry", requests.recv())
            .await
            .unwrap();
        assert_eq!(retry.generation, login.generation);
        assert!(retry.authorization.is_none());
        reconciler.close().await;
        hub.close().await;
    }
}
