//! Embedded browser frontend. No HTTP, RPC protocol or browser state enters core.
mod adopt;
mod auth;
pub mod browser_profiles;
mod catalog;
mod compress;
mod conversation;
pub mod effects;
mod forks;
mod host;
mod panel;
mod phone;
pub mod proto_conv;
pub mod provider_identity;
mod provider_login;
pub mod quota;
mod rpc;
mod runtime;
mod schedules;
mod sender;
pub mod session_messaging;
pub mod socket;
mod speech;
#[cfg(test)]
mod tests;
mod uploads;
mod widgets;
mod window;

use anyhow::Result;
use async_trait::async_trait;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bruh_core::{
    provider::{Provider, ProviderId, ProviderLogin},
    session_store::SessionStore,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// The protocol this host serves (`bruh-proto`).
pub use bruh_proto::{connect, proto};

pub use auth::{Options, token_from_file};
#[doc(hidden)]
pub use conversation::Projection;
#[doc(hidden)]
pub use conversation::cost as cost_to_proto;
#[doc(hidden)]
pub use conversation::delivery as delivery_to_proto;
pub use runtime::{ModelInfo, SessionAgent};
use uploads::Uploads;
pub use widgets::Widgets;

/// Chart format instructions for hosts to append only to web agents' prompts.
pub const CHART_INSTRUCTIONS: &str = include_str!("chart_prompt.md");
/// Stored frontend widget instructions, only for web agents.
pub const WIDGET_INSTRUCTIONS: &str = include_str!("widget_prompt.md");
/// What a web conversation's agents learn about the session panel.
pub const PANEL_INSTRUCTIONS: &str = include_str!("panel_prompt.md");

type HttpResult<T> = std::result::Result<T, (StatusCode, String)>;
static ASSETS: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/ui/dist");

/// MCP servers as a frontend shows them, and acting on one: a conversation's,
/// for an attached terminal's Ctrl-M, or the host's, for the browser's home
/// page. The application owns the runtime and its configuration.
pub trait McpServers: Send + Sync {
    /// The servers now, changing whenever any server's state does.
    fn subscribe(&self) -> tokio::sync::watch::Receiver<Arc<[proto::bruh::web::v1::McpServer]>>;
    /// Apply `action` to server `id`, if it is still at `generation`.
    fn action(
        &self,
        id: String,
        generation: u64,
        action: proto::bruh::web::v1::McpAction,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>;
    /// The settings every server shares, changing whenever they do; `None`
    /// where the host does not say.
    fn settings(&self) -> Option<tokio::sync::watch::Receiver<proto::bruh::web::v1::McpSettings>> {
        None
    }
    /// Configure server `id` as `config` says, or remove it when `config`
    /// is `None`. With a `generation`, only if the server is still at it;
    /// without one, `id` is a new server.
    fn save(
        &self,
        _id: String,
        _generation: Option<u64>,
        _config: Option<proto::bruh::web::v1::McpServerConfig>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        Box::pin(async { anyhow::bail!("this host cannot edit its MCP configuration") })
    }
    /// Save the settings every server shares.
    fn save_settings(
        &self,
        _settings: proto::bruh::web::v1::McpSettings,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        Box::pin(async { anyhow::bail!("this host cannot edit its MCP configuration") })
    }
}

/// First-run provider setup (docs/specs/setup.md). The application knows the
/// provider kinds and where things are saved.
#[async_trait]
pub trait ProviderSetup: Send + Sync {
    async fn list(&self) -> proto::bruh::web::v1::GetProviderSetupResponse;
    /// Check the provider's prerequisites; install only when explicitly asked.
    async fn prepare(
        &self,
        _provider: ProviderId,
        _install: bool,
    ) -> Result<Vec<proto::bruh::web::v1::SetupRequirement>> {
        anyhow::bail!("this host cannot prepare a provider")
    }
    /// What a person can correct is a `SetupProblem`, and nothing is saved. An
    /// error is a request that makes no sense or a host that failed, after
    /// saving if it says so. Neither holds the key.
    async fn save(&self, request: SetupRequest) -> Result<SetupResult>;
}

pub use proto::bruh::web::v1::__buffa::oneof::save_provider_setup_response::Result as SetupResult;

/// `SaveProviderSetupRequest`, its key wiped when dropped. No `Debug`.
pub struct SetupRequest {
    pub provider: ProviderId,
    pub key: Option<zeroize::Zeroizing<String>>,
    pub address: Option<String>,
    pub model: Option<String>,
    pub select: bool,
    pub unchecked: bool,
}

/// The provider a conversation would run on is not ready. `CreateConversation`
/// reports it typed, so that a frontend can offer setup.
#[derive(Debug)]
pub struct ProviderNotReady {
    pub provider: ProviderId,
    pub reason: String,
    /// Someone named it; otherwise it is only the built-in default.
    pub chosen: bool,
}

impl std::fmt::Display for ProviderNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for ProviderNotReady {}

/// Where a conversation's agents run their machine tools, for the indicator
/// beside the agent on screen (`docs/specs/computers.md#indicator`). The
/// application owns the computer catalog.
pub trait Computers: Send + Sync {
    /// Every agent attached to a remote computer, by name. An agent running
    /// on the host itself (`local`) is absent.
    fn targets(&self) -> std::collections::HashMap<String, proto::bruh::web::v1::ExecutionTarget>;
    /// Bumped whenever any agent's target or a computer's connection may
    /// have changed.
    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64>;
}

/// Graceful asynchronous cleanup. Owners must also revoke their work in Drop:
/// bounded host shutdown may abort a construction future before it is hosted.
#[async_trait]
pub trait Resources: Send + Sync {
    async fn close(self: Box<Self>);
}
#[derive(Serialize)]
pub struct ProviderChoice {
    pub id: ProviderId,
    pub available: bool,
}
#[async_trait]
pub trait Factory: Send + Sync {
    /// Construct a fresh root, registry, execution owner, resources and agent
    /// tree. Never clone another conversation's live capabilities. Cancellation
    /// must drop/revoke every partially constructed resource and child owner.
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent>;
    /// The same fresh construction without optional readiness waits that would
    /// hold a live fork behind unrelated external work.
    async fn create_for_fork(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        self.create(cwd).await
    }
    /// Construct for the saved effective selection before any readiness check.
    /// Hosts whose construction checks startup credentials override this to
    /// select `meta.provider` first. A new fork preserves nonwaiting setup.
    async fn create_for_resume(
        &self,
        cwd: std::path::PathBuf,
        meta: &bruh_core::session::Meta,
        fork: bool,
    ) -> Result<SessionAgent> {
        self.provider(Some(&meta.provider))?.ready()?;
        if fork {
            self.create_for_fork(cwd).await
        } else {
            self.create(cwd).await
        }
    }
    /// A conversation for an attached terminal (RFC 0028), built as the
    /// command line's `options` ask. Hosts without a terminal build their
    /// ordinary conversation.
    async fn create_native(
        &self,
        cwd: std::path::PathBuf,
        _options: &proto::bruh::web::v1::ConversationOptions,
    ) -> Result<SessionAgent> {
        self.create(cwd).await
    }
    /// [`Factory::create_native`] for a saved conversation's effective
    /// selection, as [`Factory::create_for_resume`] is for `create`.
    async fn create_native_for_resume(
        &self,
        cwd: std::path::PathBuf,
        meta: &bruh_core::session::Meta,
        _options: &proto::bruh::web::v1::ConversationOptions,
    ) -> Result<SessionAgent> {
        self.create_for_resume(cwd, meta, false).await
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>>;
    fn providers(&self) -> Vec<ProviderChoice>;
    /// Whether an unchosen start may offer setup automatically. Hosts opt in
    /// using the existing provider list, not another round of readiness checks.
    fn first_run(&self, _providers: &[ProviderChoice]) -> bool {
        false
    }
    /// Login for configured provider instances; the frontend owns each attempt.
    fn provider_login(&self) -> Option<Arc<dyn ProviderLogin>> {
        None
    }
    /// Provider setup; `None` where the host cannot configure providers.
    fn setup(&self) -> Option<Arc<dyn ProviderSetup>> {
        None
    }
    /// The host's MCP servers, which every conversation shares, for the home
    /// page; `None` where the host runs none.
    fn mcp(&self) -> Option<Arc<dyn McpServers>> {
        None
    }
    /// Optional application capabilities scoped to this conversation's inbox and
    /// authorized store. The web frontend knows no interpreter implementation.
    fn execution_host(
        &self,
        _inbox: bruh_core::inbox::Inbox,
        _store: Arc<dyn SessionStore>,
        _messenger: Option<Arc<dyn bruh_core::messaging::SessionMessenger>>,
        _switcher: Option<Arc<dyn bruh_core::switching::SessionSwitcher>>,
    ) -> Option<Arc<dyn bruh_core::execution::Host>> {
        None
    }
    async fn model_info(&self, id: Option<ProviderId>, model: Option<String>) -> Result<ModelInfo> {
        let provider = self.provider(id.as_ref())?;
        provider.ready()?;
        let models = provider.models().await;
        let default_model = models
            .iter()
            .find(|m| m.as_str() == provider.default_model())
            .or_else(|| models.first())
            .cloned()
            .unwrap_or_default();
        let model = model.unwrap_or_else(|| default_model.clone());
        // Independent lookups, each possibly a catalog round trip: asked
        // together, so one answer costs the slowest of them, not their sum.
        let (effort_options, context_window, display_name, unavailable_models) = tokio::join!(
            provider.effort_options(&model),
            provider.context_window(&model),
            provider.model_display_name(&model),
            provider.unavailable_models(),
        );
        Ok(ModelInfo {
            context_window,
            efforts: effort_options.levels,
            default_effort: effort_options.default,
            display_name,
            unavailable_models,
            models,
            default_model,
        })
    }
}

/// The address a connection reached this server on. A viewer that reached
/// the host there can most likely reach its Firefox there too, so live video
/// tries that address first (RFC 0026).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reached(pub(crate) Option<std::net::IpAddr>);

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>>
    for Reached
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Reached(
            stream
                .io()
                .local_addr()
                .ok()
                .map(|address| address.ip().to_canonical()),
        )
    }
}

pub struct Server {
    factory: Arc<dyn Factory>,
    store: Arc<dyn SessionStore>,
    options: Options,
    uploads: Uploads,
    widgets: Widgets,
    upload_slot: Arc<Semaphore>,
    /// Open `Watch` streams, bounded.
    watchers: Arc<Semaphore>,
    /// Open `WatchConversations` streams, bounded.
    list_watchers: Arc<Semaphore>,
    /// Open `WatchHost` streams, bounded.
    host_watchers: Arc<Semaphore>,
    provider_logins: provider_login::Attempts,
    catalog: catalog::Catalog,
    hub: conversation::Hub,
    forks: forks::Forks,
    schedules: schedules::Database,
    schedule_worker: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown: CancellationToken,
    /// The adoption job (RFC 0035), joined before conversations suspend.
    adopter: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// This server, for work that needs the `Arc` from `&self`.
    me: std::sync::Weak<Server>,
    jobs: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Dictation, when the host hears (`docs/specs/speech.md`).
    speech: std::sync::OnceLock<Arc<bruh_speech::Engine>>,
    speech_slots: Arc<Semaphore>,
    /// Where the host's own diagnostics go: standard error unless set. An
    /// embedded host (RFC 0037) shares the terminal's screen, so it sends
    /// them to the terminal's diagnostics instead.
    diagnostics: std::sync::OnceLock<Diagnostics>,
    /// Served in process by [`Server::embedded`] (RFC 0037).
    embedded: std::sync::atomic::AtomicBool,
    /// Journals a socket client named by path (a terminal's `--resume` or
    /// `--session`), outside the session directory or, for one it created,
    /// inside it too, by the id each is live under: `path` returns exactly
    /// these.
    external: Mutex<std::collections::HashMap<String, std::path::PathBuf>>,
    /// Journals a socket client made as copies of another, whose first open
    /// replays their history without continuing a turn it was running.
    copies: Mutex<std::collections::HashSet<String>>,
}

/// An embedded host's `Watch` heartbeat: never, in practice.
const EMBEDDED_HEARTBEAT: Duration = Duration::from_secs(24 * 60 * 60);

/// A sink for one line of host diagnostics.
pub type Diagnostics = Arc<dyn Fn(String) + Send + Sync>;

impl Server {
    pub fn new(
        factory: Arc<dyn Factory>,
        store: Arc<dyn SessionStore>,
        options: Options,
    ) -> Arc<Self> {
        let uploads = Uploads::new(
            options
                .directory
                .parent()
                .expect("session directory parent")
                .join("web-uploads"),
        );
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            adopter: Mutex::new(None),
            factory,
            store,
            widgets: Widgets::new(
                options
                    .directory
                    .parent()
                    .expect("session directory parent")
                    .join("web-widgets"),
            ),
            schedules: schedules::Database::new(&options.directory),
            schedule_worker: tokio::sync::Mutex::new(None),
            options,
            uploads,
            upload_slot: Arc::new(Semaphore::new(1)),
            watchers: Arc::new(Semaphore::new(32)),
            list_watchers: Arc::new(Semaphore::new(32)),
            host_watchers: Arc::new(Semaphore::new(32)),
            provider_logins: provider_login::Attempts::default(),
            catalog: catalog::Catalog::default(),
            hub: conversation::Hub::default(),
            forks: forks::Forks::default(),
            shutdown: CancellationToken::new(),
            jobs: Mutex::new(vec![]),
            speech: std::sync::OnceLock::new(),
            speech_slots: Arc::new(Semaphore::new(speech::SLOTS)),
            diagnostics: std::sync::OnceLock::new(),
            embedded: std::sync::atomic::AtomicBool::new(false),
            external: Mutex::default(),
            copies: Mutex::default(),
        })
    }
    /// How often a `Watch` stream says it is alive. An embedded host's peer
    /// is this process, which cannot vanish without it, so its streams stay
    /// quiet while nothing happens (an idle terminal wakes no thread).
    pub(crate) fn heartbeat(&self, interval: Duration) -> Duration {
        if self.embedded.load(std::sync::atomic::Ordering::Relaxed) {
            EMBEDDED_HEARTBEAT
        } else {
            interval
        }
    }
    /// Send the host's diagnostics to `sink` rather than standard error.
    pub fn set_diagnostics(&self, sink: Diagnostics) {
        let _ = session_messaging::DIAGNOSTICS.set(sink.clone());
        let _ = self.diagnostics.set(sink);
    }
    /// One line of host diagnostics.
    pub(crate) fn diagnostic(&self, message: String) {
        match self.diagnostics.get() {
            Some(sink) => sink(message),
            None => eprintln!("{message}"),
        }
    }
    /// A dictation's log line, for the daemon's log. An embedded host's
    /// terminal is the one dictating and shows the outcome itself.
    pub(crate) fn speech_log(&self, line: String) {
        if self.diagnostics.get().is_none() {
            eprintln!("speech: {line}");
        }
    }
    /// The native service for a terminal in this process (RFC 0037): the
    /// same `BruhService` the Unix socket serves, with the socket's
    /// privileges, over an in-memory pipe carrying the same HTTP/2 gRPC
    /// framing. There is no listener, so nothing else can connect. Each
    /// connection the channel opens is served until the peer goes or the
    /// server closes.
    ///
    /// A host served only this way runs none of the daemon's jobs
    /// ([`Server::serve_all`] starts those): it adopts no other journal,
    /// runs no project schedules and reclaims nothing idle.
    pub fn embedded(self: &Arc<Self>) -> socket::Channel {
        self.embedded
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let server = Arc::downgrade(self);
        let connector = tower::service_fn(move |_: http::Uri| {
            let server = server.upgrade();
            async move {
                let server = server.ok_or("the embedded host has closed")?;
                if server.shutdown.is_cancelled() {
                    return Err("the embedded host has closed".into());
                }
                let (client, host) = tokio::io::duplex(socket::IN_MEMORY_BUFFER);
                use connect::bruh::web::v1::BruhServiceExt as _;
                let service = connectrpc::ConnectRpcService::new(
                    Arc::new(rpc::Api::socket(server.clone())).register(connectrpc::Router::new()),
                );
                server.spawn_job(socket::serve_connection(
                    host,
                    service,
                    server.shutdown.clone(),
                    false,
                ));
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(hyper_util::rt::TokioIo::new(
                    client,
                ))
            }
        });
        socket::Channel::in_memory(connector)
    }
    /// Offer dictation at `/api/speech`. Without it the socket is refused.
    pub fn set_speech(&self, engine: Arc<bruh_speech::Engine>) {
        let _ = self.speech.set(engine);
    }
    pub fn router(self: &Arc<Self>) -> Router {
        use connect::bruh::web::v1::BruhServiceExt;
        let rpc = Arc::new(rpc::Api::http(self.clone()))
            .register(connectrpc::Router::new())
            .into_axum_service();
        Router::new()
            .route("/api/login", post(login))
            .route("/api/logout", post(logout))
            .route("/api/uploads", post(upload))
            .route("/api/uploads/{id}", get(download))
            .route("/api/browser/frame", get(browser_frame))
            .route("/api/widgets/{id}", get(widget_metadata))
            .route("/api/widgets/{id}/frame", get(widget_frame))
            .route("/api/widget-instances/{id}", get(widget_instance))
            .route("/api/speech", get(speech_socket))
            .route("/api/phone/devices", get(phone::devices))
            .route("/api/phone/stream", get(phone::stream))
            .route("/api/phone/frame", get(phone::frame))
            .route("/api/schedules", get(schedules::list))
            .route("/api/schedule-runs", get(schedules::history))
            .route("/v1/audio/transcriptions", post(speech::transcriptions))
            .fallback(get(asset))
            // Not /rpc: Connect compresses unary responses itself, and a
            // stream must not wait for a compressor to fill. The Watch stream
            // gets HTTP compression flushed after every frame instead.
            .layer(tower_http::compression::CompressionLayer::new())
            .nest_service(
                "/rpc",
                Router::<()>::new()
                    .fallback_service(rpc)
                    .layer(middleware::from_fn(compress::layer)),
            )
            .layer(DefaultBodyLimit::max(uploads::MAX_UPLOAD))
            .layer(middleware::from_fn_with_state(self.clone(), protect))
            .with_state(self.clone())
    }
    pub async fn serve(
        self: &Arc<Self>,
        listener: tokio::net::TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        self.serve_all(Some(listener), None, shutdown).await
    }
    /// The browser's service on `listener`, the daemon's native one for
    /// attached terminals (RFC 0028) on `socket`, or both.
    pub async fn serve_all(
        self: &Arc<Self>,
        listener: Option<tokio::net::TcpListener>,
        socket: Option<tokio::net::UnixListener>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        let token = self.shutdown.clone();
        {
            let mut worker = self.schedule_worker.lock().await;
            if !token.is_cancelled() && worker.is_none() {
                *worker = Some(tokio::spawn(schedules::run(self.clone())));
            }
        }
        // Journals a previous host left running continue, with no client.
        self.start_adoption();
        // Conversations nobody watches and nothing runs in are closed.
        {
            let server = self.clone();
            self.jobs.lock().unwrap().push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tokio::select! {
                        _ = tick.tick() => server.hub.reap(conversation::IDLE).await,
                        _ = server.shutdown.cancelled() => break,
                    }
                }
            }));
        }
        let browser = {
            let token = token.clone();
            let server = self.clone();
            async move {
                let Some(listener) = listener else {
                    return Ok(());
                };
                let service = axum::serve(
                    listener,
                    server
                        .router()
                        .into_make_service_with_connect_info::<Reached>(),
                )
                .with_graceful_shutdown({
                    let token = token.clone();
                    async move { token.cancelled().await }
                })
                .into_future();
                tokio::pin!(service);
                tokio::select! {
                    result = &mut service => result.map_err(anyhow::Error::from),
                    _ = token.cancelled() => {
                        // Do not let incomplete HTTP bodies hold process shutdown forever.
                        tokio::time::timeout(Duration::from_secs(10), &mut service)
                            .await
                            .unwrap_or(Ok(()))
                            .map_err(anyhow::Error::from)
                    }
                }
            }
        };
        let native = {
            let token = token.clone();
            let server = self.clone();
            async move {
                let Some(socket) = socket else {
                    return Ok(());
                };
                use connect::bruh::web::v1::BruhServiceExt as _;
                let service = connectrpc::ConnectRpcService::new(
                    Arc::new(rpc::Api::socket(server)).register(connectrpc::Router::new()),
                );
                socket::serve_unix(socket, service, async move { token.cancelled().await }).await
            }
        };
        let services = async { tokio::try_join!(browser, native) };
        tokio::pin!(services, shutdown);
        let result = tokio::select! {
            result = &mut services => result.map(|_| ()),
            _ = &mut shutdown => {
                self.shutdown.cancel();
                // Closing conversations ends their attachments, which lets
                // the native service's connections drain.
                let (result, ()) = tokio::join!(&mut services, self.close());
                result.map(|_| ())
            },
        };
        self.close().await;
        result
    }
    pub(crate) fn spawn_job<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|handle| !handle.is_finished());
        jobs.push(tokio::spawn(fut));
    }

    /// Close every conversation for a host shutdown: running turns are
    /// suspended for the next executor (RFC 0035).
    pub async fn close(&self) {
        self.close_as(true).await;
    }

    /// Close every conversation, stopping what still runs: an embedded host
    /// whose terminal the human quit (RFC 0037).
    pub async fn close_stopping(&self) {
        self.close_as(false).await;
    }

    async fn close_as(&self, suspend: bool) {
        self.shutdown.cancel();
        if let Some(worker) = self.schedule_worker.lock().await.take() {
            let _ = worker.await;
        }
        // Captured forks are host jobs, not HTTP work. Bound their graceful
        // construction interval, then abort/join before draining conversations.
        self.forks.close().await;
        // No adoption may open a conversation behind the suspension below.
        let adopter = self.adopter.lock().unwrap().take();
        if let Some(mut adopter) = adopter
            && tokio::time::timeout(Duration::from_secs(10), &mut adopter)
                .await
                .is_err()
        {
            adopter.abort();
            let _ = adopter.await;
        }
        if suspend {
            self.hub.suspend_all().await;
        } else {
            self.hub.close_all().await;
        }
        let jobs: Vec<_> = self.jobs.lock().unwrap().drain(..).collect();
        for job in jobs {
            let _ = job.await;
        }
    }
    /// The conversation id of the journal at `path`, which must be in this
    /// server's session directory, or one a socket client already named by
    /// path ([`Server::id_for_any`], [`Server::pin_journal`]).
    fn id_for(&self, path: &std::path::Path) -> Result<String> {
        if let Some((id, _)) = self
            .external
            .lock()
            .unwrap()
            .iter()
            .find(|(_, known)| known.as_path() == path)
        {
            return Ok(id.clone());
        }
        anyhow::ensure!(
            path.parent() == Some(self.options.directory.as_path()),
            "{} is not in {}",
            path.display(),
            self.options.directory.display()
        );
        let id = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".jsonl"))
            .ok_or_else(|| anyhow::anyhow!("{} is not a journal", path.display()))?;
        valid_id(id)?;
        // A conversation this server created is named without the prefix its
        // journal carries; the same name is how it is found while it is live.
        if let Some(short) = id.strip_prefix("web-")
            && self.path(short).is_ok_and(|found| found == path)
        {
            return Ok(short.to_string());
        }
        Ok(id.to_string())
    }
    /// [`Server::id_for`] for a socket client, which may name a journal
    /// anywhere on the host: one outside the session directory is live under
    /// an id made from its name and where it is (`file-<name>-<hash>`), the
    /// same for the same path for the life of the server.
    pub(crate) fn id_for_any(&self, path: &std::path::Path) -> Result<String> {
        anyhow::ensure!(path.is_absolute(), "{} is not absolute", path.display());
        if path.parent() == Some(self.options.directory.as_path()) {
            return self.id_for(path);
        }
        let mut external = self.external.lock().unwrap();
        if let Some((id, _)) = external.iter().find(|(_, known)| known.as_path() == path) {
            return Ok(id.clone());
        }
        let name: String = path
            .file_stem()
            .map(|stem| stem.to_string_lossy())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-._".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hasher);
            hasher.finish()
        };
        let id = format!("file-{name}-{hash:016x}");
        valid_id(&id)?;
        external.insert(id.clone(), path.to_path_buf());
        Ok(id)
    }
    /// Write conversation `id`'s journal exactly at `path`, wherever its
    /// name would otherwise put it (a daemon names its own `web-<id>`).
    pub(crate) fn pin_journal(&self, id: &str, path: &std::path::Path) {
        self.external
            .lock()
            .unwrap()
            .insert(id.to_string(), path.to_path_buf());
    }
    /// Note that the journal of conversation `id` is a copy whose first open
    /// must not continue a turn: see [`Server::copies`].
    pub(crate) fn mark_copy(&self, id: &str) {
        self.copies.lock().unwrap().insert(id.to_string());
    }
    /// Whether conversation `id` is opening a copy: asked once.
    pub(crate) fn take_copy(&self, id: &str) -> bool {
        self.copies.lock().unwrap().remove(id)
    }
    fn path(&self, id: &str) -> Result<std::path::PathBuf> {
        valid_id(id)?;
        if let Some(path) = self.external.lock().unwrap().get(id) {
            return Ok(path.clone());
        }
        let direct = self.options.directory.join(format!("{id}.jsonl"));
        if direct.exists() {
            return Ok(direct);
        }
        let web = self.options.directory.join(format!("web-{id}.jsonl"));
        if web.exists() {
            return Ok(web);
        }
        if id.starts_with("web-") || self.options.terminal_journals {
            Ok(direct)
        } else {
            Ok(web)
        }
    }
}
/// Whether `id` can name a conversation (and its journal's file name).
pub fn valid_id(id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id != "."
            && id != ".."
            && !id.contains('/')
            && !id.contains('\\')
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)),
        "Invalid ID"
    );
    Ok(())
}
fn bad(error: impl ToString) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, error.to_string())
}

/// The most of a refused request's body read before answering.
const DRAIN_LIMIT: usize = 1 << 20;

/// Reads and discards a refused request's body, up to [`DRAIN_LIMIT`] and
/// for a few seconds. Closing a connection with request bytes unread makes
/// the kernel reset it, and a client still sending (an audio upload to
/// `/v1/` with a wrong key) then sees the reset instead of the refusal.
pub(crate) async fn drain(body: axum::body::Body) {
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        axum::body::to_bytes(body, DRAIN_LIMIT),
    )
    .await;
}

async fn protect(
    State(server): State<Arc<Server>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let mut request = request;
    let immutable_asset = request.uri().path().starts_with("/assets/");
    let is_upload =
        request.uri().path() == "/api/uploads" && request.method() == axum::http::Method::POST;
    let check = (|| {
        server
            .options
            .check_host(request.headers(), request.uri())?;
        let path = request.uri().path();
        // The speech server API (OpenAI's shape) is for programs: a Bearer
        // key and nothing else, so no browser cookie can be ridden to it.
        if path.starts_with("/v1/") {
            let bearer = request
                .headers()
                .get("authorization")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "))
                .is_some_and(|token| server.options.valid(token));
            if !bearer {
                return Err((StatusCode::UNAUTHORIZED, "A Bearer key is required".into()));
            }
        }
        if path.starts_with("/api/") || path.starts_with("/rpc/") {
            // Every RPC, the stream included, every other write, and the
            // dictation socket, which a cross-site page could otherwise open.
            if request.method() != axum::http::Method::GET
                || path.starts_with("/rpc/")
                || path == "/api/speech"
                || path == "/api/phone/stream"
                || path == "/api/phone/stream"
            {
                server.options.origin(request.headers())?;
            }
            if request.uri().path() != "/api/login"
                && !server.options.authenticated(request.headers())
            {
                return Err((StatusCode::UNAUTHORIZED, "Sign in to continue".into()));
            }
        }
        if is_upload {
            let permit = server
                .upload_slot
                .clone()
                .try_acquire_owned()
                .map_err(|_| {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        "Another upload is being processed; please retry".into(),
                    )
                })?;
            request.extensions_mut().insert(Arc::new(permit));
        }
        Ok(())
    })();
    let mut response = if let Err(error) = check {
        drain(request.into_body()).await;
        error.into_response()
    } else if is_upload {
        next.run(request).await
    } else {
        match tokio::time::timeout(Duration::from_secs(60), next.run(request)).await {
            Ok(response) => response,
            Err(_) => (StatusCode::REQUEST_TIMEOUT, "Request timed out").into_response(),
        }
    };
    let cache = if immutable_asset && response.status().is_success() {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    let widget_frame = response.extensions().get::<WidgetFrame>().is_some();
    let headers = response.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static(cache));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-frame-options",
        HeaderValue::from_static(if widget_frame { "SAMEORIGIN" } else { "DENY" }),
    );
    headers.insert("content-security-policy", HeaderValue::from_static(if widget_frame {
        widgets::FRAME_CSP
    } else {
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; font-src 'self'; connect-src 'self' blob: data:; worker-src 'self' blob:; object-src 'none'; frame-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    }));
    response
}
/// How long a sign-in lasts, in seconds: 400 days, the longest browsers keep a cookie.
const SESSION_MAX_AGE: u64 = 400 * 24 * 60 * 60;
async fn login(State(server): State<Arc<Server>>, headers: HeaderMap) -> HttpResult<Response> {
    let token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or("");
    if !server.options.valid(token) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "That access key is not correct".into(),
        ));
    }
    let secure = headers
        .get("origin")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|o| o.starts_with("https://"));
    // A lasting cookie, not a session cookie: a phone's browser restored after
    // the system ended it in the background drops session cookies, and with
    // them the sign-in. The access key itself does not expire.
    let cookie = format!(
        "bruh-session={}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_MAX_AGE}{}",
        server.options.token,
        if secure { "; Secure" } else { "" }
    );
    Ok(([("set-cookie", cookie)], axum::Json(json!({"ok":true}))).into_response())
}
async fn logout() -> Response {
    (
        [(
            "set-cookie",
            "bruh-session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
        )],
        StatusCode::NO_CONTENT,
    )
        .into_response()
}
async fn asset(uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().trim_start_matches('/');
    let preview = path
        .strip_prefix("widgets/instances/")
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id));
    // A conversation's link: the app opens the conversation it names.
    let conversation = path
        .strip_prefix("c/")
        .is_some_and(|id| valid_id(id).is_ok());
    let path = if path.is_empty() || preview || conversation {
        "index.html"
    } else {
        path
    };
    if let Some(file) = ASSETS.get_file(path) {
        let mime = if path.ends_with(".html") {
            "text/html; charset=utf-8"
        } else if path.ends_with(".js") {
            "text/javascript; charset=utf-8"
        } else if path.ends_with(".css") {
            "text/css; charset=utf-8"
        } else if path.ends_with(".woff2") {
            "font/woff2"
        } else if path.ends_with(".svg") {
            "image/svg+xml"
        } else if path.ends_with(".png") {
            "image/png"
        } else if path.ends_with(".webmanifest") {
            "application/manifest+json"
        } else {
            "application/octet-stream"
        };
        if let Some((coding, body)) = compress::assets::encoded(
            file.path().to_str().unwrap_or(""),
            file.contents(),
            &headers,
        )
        .await
        {
            return (
                [
                    ("content-type", mime),
                    ("content-encoding", coding.name()),
                    ("vary", "accept-encoding"),
                ],
                body,
            )
                .into_response();
        }
        ([("content-type", mime)], file.contents()).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[derive(Clone)]
struct WidgetFrame;

async fn widget_metadata(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
) -> HttpResult<axum::Json<widgets::Definition>> {
    let definition = tokio::task::spawn_blocking(move || server.widgets.get(&id))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Widget could not be loaded".into(),
            )
        })?
        .map_err(|_| (StatusCode::NOT_FOUND, "Widget is unavailable".into()))?;
    Ok(axum::Json(definition))
}

async fn widget_instance(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
) -> HttpResult<axum::Json<serde_json::Value>> {
    let instance = tokio::task::spawn_blocking(move || server.widgets.instance(&id))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Widget could not be loaded".into(),
            )
        })?
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                "Widget instance is unavailable".into(),
            )
        })?;
    Ok(axum::Json(instance))
}

async fn speech_socket(
    State(server): State<Arc<Server>>,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    let Some(engine) = server.speech.get().cloned() else {
        return (
            StatusCode::NOT_FOUND,
            "Dictation is not available on this server",
        )
            .into_response();
    };
    let Ok(slot) = server.speech_slots.clone().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many dictations at once; try again shortly",
        )
            .into_response();
    };
    upgrade
        .max_message_size(speech::MAX_FRAME)
        .max_frame_size(speech::MAX_FRAME)
        .on_upgrade(move |socket| speech::serve(socket, engine, slot))
}

async fn widget_frame(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
) -> HttpResult<Response> {
    let html = tokio::task::spawn_blocking(move || {
        server
            .widgets
            .get(&id)
            .map(|definition| widgets::frame(&definition))
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Widget could not be loaded".into(),
        )
    })?
    .map_err(|_| (StatusCode::NOT_FOUND, "Widget is unavailable".into()))?;
    let mut response = ([
        ("content-type", "text/html; charset=utf-8"),
        ("permissions-policy", "accelerometer=(), autoplay=(), camera=(), display-capture=(), encrypted-media=(), fullscreen=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), midi=(), payment=(), usb=(), xr-spatial-tracking=()"),
    ], html).into_response();
    response.extensions_mut().insert(WidgetFrame);
    Ok(response)
}

#[derive(Deserialize)]
struct FrameQuery {
    conversation: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    tab: String,
    #[serde(default)]
    quality: Option<u8>,
    #[serde(default)]
    since: Option<String>,
}

/// One JPEG of an agent's browser, for a live pane that cannot use WebRTC
/// (RFC 0026). Plain bytes rather than an RPC, which would base64 them. A
/// viewer asks for the next frame when it has drawn this one, so frames never
/// queue; `since` makes an unchanged page a 204 instead of the same picture.
async fn browser_frame(
    State(server): State<Arc<Server>>,
    Query(query): Query<FrameQuery>,
) -> HttpResult<Response> {
    valid_id(&query.conversation).map_err(bad)?;
    if query.agent.len() > 64 || query.tab.len() > 128 {
        return Err(bad("Invalid browser"));
    }
    let conversation = server.hub.live(&query.conversation).ok_or((
        StatusCode::NOT_FOUND,
        "This conversation is not open".into(),
    ))?;
    let browser = conversation
        .browser(&query.agent)
        .map_err(|error| (StatusCode::NOT_FOUND, format!("{error:#}")))?;
    let frame = match browser
        .frame(
            Some(&query.tab),
            query.quality.unwrap_or(75),
            query.since.as_deref(),
        )
        .await
    {
        Ok(frame) => frame,
        // Nothing to show is not a failure to show it: the pane offers to
        // start one. A capture that failed is an error it should report.
        Err(error) if !browser.is_running().await => {
            return Err((StatusCode::CONFLICT, format!("{error:#}")));
        }
        Err(error) => return Err((StatusCode::BAD_GATEWAY, format!("{error:#}"))),
    };
    let Some(frame) = frame else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let mut response = frame.jpeg.into_response();
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("image/jpeg"));
    for (name, value) in [
        ("etag", frame.etag),
        ("x-bruh-frame-width", frame.width.to_string()),
        ("x-bruh-frame-height", frame.height.to_string()),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    }
    Ok(response)
}

const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

async fn read_upload_body(body: axum::body::Body, idle_timeout: Duration) -> HttpResult<Bytes> {
    use futures_util::StreamExt as _;
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    loop {
        match tokio::time::timeout(idle_timeout, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if buf.len().saturating_add(chunk.len()) > uploads::MAX_UPLOAD {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Upload exceeds 20 MiB limit".into(),
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(Some(Err(err))) => {
                let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
                while let Some(e) = source {
                    if e.to_string().contains("length limit") {
                        return Err((
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "Upload exceeds 20 MiB limit".into(),
                        ));
                    }
                    source = e.source();
                }
                return Err(bad(err));
            }
            Ok(None) => return Ok(Bytes::from(buf)),
            Err(_) => return Err((StatusCode::REQUEST_TIMEOUT, "Upload timed out".into())),
        }
    }
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}
async fn upload(
    State(server): State<Arc<Server>>,
    Query(query): Query<UploadQuery>,
    Extension(permit): Extension<Arc<tokio::sync::OwnedSemaphorePermit>>,
    body: axum::body::Body,
) -> HttpResult<axum::Json<uploads::Attachment>> {
    let bytes = read_upload_body(body, UPLOAD_IDLE_TIMEOUT).await?;
    let uploads = server.uploads.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        uploads.save(query.name, &bytes)
    })
    .await
    .map_err(bad)?
    .map_err(bad)?;
    Ok(axum::Json(result))
}
async fn download(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
) -> HttpResult<Response> {
    let (file, bytes) = tokio::task::spawn_blocking(move || -> Result<_> {
        let (file, path) = server.uploads.get(&id)?;
        Ok((file, std::fs::read(path)?))
    })
    .await
    .map_err(bad)?
    .map_err(bad)?;
    let name: String = file
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " ._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok((
        [
            ("content-type", file.media_type),
            (
                "content-disposition",
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}
