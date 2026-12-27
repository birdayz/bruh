//! Official MCP SDK transport, adapted to bruh's revocable tool sources.
use crate::{
    Cancellation, ConnectError, Connected, Connection, Connector,
    oauth::{self, Store},
};
use async_trait::async_trait;
use bruh_config::{HttpMcpServer, HttpMcpTransport, McpServer};
use bruh_core::{
    Tool, ToolCtx, ToolOut, ToolSet,
    tool::{Done, Effect},
};
use rmcp::{
    Peer, RoleClient, ServiceExt,
    model::{CallToolRequestParams, PaginatedRequestParams},
    service::{
        ClientInitializeError, RunningService, RunningServiceCancellationToken, ServiceError,
    },
    transport::{
        StreamableHttpClientTransport, Transport,
        auth::{AuthClient, CredentialStore, OAuthHttpClient},
        streamable_http_client::{
            StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
        },
    },
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, oneshot, watch};
use tokio_util::sync::CancellationToken;

const CONNECT: Duration = Duration::from_secs(20);
const CALL: Duration = Duration::from_secs(120);
const LEGACY_POST_ACK: Duration = Duration::from_secs(20);
const MAX_SSE_EVENT_SIZE: usize = 8 * 1024 * 1024;
#[cfg(test)]
mod catalog_tests;
pub(crate) mod diagnostics;
mod legacy;
#[cfg(test)]
mod legacy_tests;
mod wire;
use diagnostics::{Diagnostics, Sink};
use wire::{SelectLegacy, Wire};

/// A client verifying against the system's trust roots or, on a machine that
/// has none (the platform verifier then refuses to build), one with no roots:
/// plain HTTP still works and HTTPS fails its certificate check, instead of
/// startup failing over servers that may not be configured (docs/specs/mcp.md).
fn build_client(builder: impl Fn() -> reqwest::ClientBuilder) -> reqwest::Result<reqwest::Client> {
    builder()
        .build()
        .or_else(|_| builder().tls_certs_only(std::iter::empty()).build())
}

pub struct HttpConnector<C = reqwest::Client> {
    client: C,
    oauth: Arc<dyn OAuthHttpClient>,
    auth_directory: PathBuf,
    diagnostics: Option<Sink>,
    elicitation: Option<Arc<crate::elicitation::ElicitationRouter>>,
}
impl HttpConnector {
    pub fn new(auth_directory: PathBuf) -> Result<Self, ConnectError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = build_client(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
        })
        .map_err(|_| ConnectError::new("Could not create MCP HTTP client"))?;
        let oauth = build_client(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
        })
        .map_err(|_| ConnectError::new("Could not create MCP OAuth client"))?;
        Ok(Self {
            client,
            oauth: Arc::new(oauth::OAuthNetwork(oauth)),
            auth_directory,
            diagnostics: None,
            elicitation: None,
        })
    }
    pub fn default_auth_directory() -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(".bruh/mcp/auth")
    }
}
impl<C: StreamableHttpClient + Sync> HttpConnector<C> {
    /// Install a human-only diagnostic sink before connecting. Reports may
    /// contain remote response bodies; never feed this sink into model context.
    /// The callback must be non-blocking (e.g. enqueue a frontend notification).
    pub fn with_diagnostics(mut self, sink: impl Fn(String) + Send + Sync + 'static) -> Self {
        self.diagnostics = Some(Arc::new(sink));
        self
    }

    pub fn with_elicitation(mut self, router: Arc<crate::elicitation::ElicitationRouter>) -> Self {
        self.elicitation = Some(router);
        self
    }

    async fn setup(
        &self,
        id: &str,
        config: &HttpMcpServer,
        probe_rejection: &mut Option<ProbeRejection>,
    ) -> Result<Connected, ConnectError>
    where
        C: Wire,
    {
        let elicitation = self
            .elicitation
            .clone()
            .or_else(crate::elicitation::current);
        let url = validated_url(config)?;
        let client = wire::Client::new(self.client.clone());
        let use_oauth = oauth_allowed(config, &url);
        let store = Store::new(&self.auth_directory, url.as_str());
        let result = if use_oauth && store.load().await.map_err(oauth::diagnostic)?.is_some() {
            let mut manager =
                oauth::manager(url.as_str(), store.clone(), self.oauth.clone(), None).await?;
            manager
                .initialize_from_store()
                .await
                .map_err(oauth::diagnostic)?;
            establish(
                id,
                config,
                AuthClient::new(client, manager),
                true,
                Diagnostics::new(id, self.diagnostics.clone()),
                elicitation,
                probe_rejection,
            )
            .await
        } else {
            establish(
                id,
                config,
                client,
                static_auth(config),
                Diagnostics::new(id, self.diagnostics.clone()),
                elicitation,
                probe_rejection,
            )
            .await
        };
        match result {
            Ok(connected) => Ok(connected),
            Err(SetupError::Initialize(error))
                if error.is_authorization_required() && use_oauth =>
            {
                oauth::manager(
                    url.as_str(),
                    store,
                    self.oauth.clone(),
                    error.auth_challenge(),
                )
                .await?;
                Err(ConnectError::authorization(
                    "Authenticate to use this MCP server",
                ))
            }
            Err(SetupError::Initialize(error))
                if error.is_authorization_required() && !use_oauth && !static_auth(config) =>
            {
                Err(ConnectError::new(
                    "MCP OAuth requires HTTPS; use HTTPS or configure http.headers authentication",
                ))
            }
            Err(SetupError::Initialize(_)) => Err(ConnectError::new(if static_auth(config) {
                "MCP HTTP connection failed; check the URL and configured authentication headers"
            } else {
                "MCP HTTP connection failed"
            })),
            Err(SetupError::Catalog(error)) => Err(error),
        }
    }
}
#[async_trait]
impl<C: Wire> Connector for HttpConnector<C> {
    async fn authorization_change(&self, config: &McpServer) -> Option<crate::RetrySignal> {
        let http = config.http.as_ref()?;
        let url = validated_url(http).ok()?;
        if !oauth_allowed(http, &url) {
            return None;
        }
        Store::new(&self.auth_directory, url.as_str())
            .changed()
            .await
    }

    async fn connect(
        &self,
        id: &str,
        config: &McpServer,
        _generation: u64,
        mut cancellation: Cancellation,
    ) -> Result<Connected, ConnectError> {
        let Some(http) = &config.http else {
            let elicitation = self
                .elicitation
                .clone()
                .or_else(crate::elicitation::current);
            return crate::stdio::connect_with_elicitation(id, config, cancellation, elicitation)
                .await;
        };
        let mut probe_rejection = None;
        let result = tokio::select! {
            _ = cancellation.cancelled() => return Err(ConnectError::new("MCP initialization cancelled")),
            result = tokio::time::timeout(CONNECT, self.setup(id, http, &mut probe_rejection)) => result,
        };
        match result {
            Ok(result) => result,
            Err(_) => {
                report_probe_rejection(probe_rejection).await;
                Err(ConnectError::new("MCP initialization timed out"))
            }
        }
    }
    async fn authorize(
        &self,
        id: &str,
        config: &McpServer,
        _generation: u64,
        mut cancellation: Cancellation,
        url: oneshot::Sender<String>,
    ) -> Result<Connected, ConnectError> {
        let http = config
            .http
            .as_ref()
            .ok_or_else(|| ConnectError::new("stdio MCP does not use OAuth"))?;
        if static_auth(http) {
            return Err(ConnectError::new(
                "Update the configured http.headers authentication instead",
            ));
        }
        let resource = validated_url(http)?;
        if resource.scheme() != "https" {
            return Err(ConnectError::new("MCP OAuth requires HTTPS"));
        }
        let mut probe_rejection = None;
        let flow = async {
            // Re-obtain the actual server challenge, not a URL from a stale panel.
            let challenge = match establish(
                id,
                http,
                wire::Client::new(self.client.clone()),
                false,
                Diagnostics::new(id, self.diagnostics.clone()),
                None,
                &mut probe_rejection,
            )
            .await
            {
                Err(SetupError::Initialize(error)) if error.is_authorization_required() => {
                    error.auth_challenge().map(str::to_string)
                }
                Ok(connected) => {
                    connected.connection.close().await;
                    return Err(ConnectError::new(
                        "MCP no longer requires authorization; reconnect instead",
                    ));
                }
                _ => {
                    return Err(ConnectError::new(
                        "MCP is disconnected; cannot start authorization",
                    ));
                }
            };
            let store = Store::new(&self.auth_directory, resource.as_str());
            let manager = oauth::manager(
                resource.as_str(),
                store.clone(),
                self.oauth.clone(),
                challenge.as_deref(),
            )
            .await?;
            oauth::login(manager, store, url).await
        };
        let result = tokio::select! {
            _ = cancellation.cancelled() => return Err(ConnectError::new("MCP authorization cancelled")),
            result = tokio::time::timeout(Duration::from_secs(300), flow) => result,
        };
        match result {
            Ok(result) => result?,
            Err(_) => {
                report_probe_rejection(probe_rejection).await;
                return Err(ConnectError::authorization(
                    "OAuth login timed out; authenticate again",
                ));
            }
        }
        self.connect(id, config, 0, cancellation).await
    }
}
fn static_auth(config: &HttpMcpServer) -> bool {
    config
        .headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("authorization"))
}
fn oauth_allowed(config: &HttpMcpServer, url: &url::Url) -> bool {
    url.scheme() == "https" && !static_auth(config)
}
fn validated_url(config: &HttpMcpServer) -> Result<url::Url, ConnectError> {
    config
        .validated_url()
        .map_err(|e| ConnectError::new(e.to_string()))
}
fn transport_config(
    config: &HttpMcpServer,
    url: &url::Url,
) -> Result<StreamableHttpClientTransportConfig, ConnectError> {
    let mut transport = StreamableHttpClientTransportConfig::with_uri(url.as_str());
    // A model-visible call must not silently replay after a session loss.
    transport.reinit_on_expired_session = false;
    transport.max_sse_event_size = MAX_SSE_EVENT_SIZE;
    transport.control_request_timeout = Duration::from_secs(2);
    for (name, value) in &config.headers {
        transport.custom_headers.insert(
            name.parse()
                .map_err(|_| ConnectError::new("Invalid MCP header name"))?,
            value
                .parse()
                .map_err(|_| ConnectError::new("Invalid MCP header value"))?,
        );
    }
    Ok(transport)
}
type ErrorReporter<E> = (
    Diagnostics,
    Arc<dyn Fn(&str, &E) -> Option<String> + Send + Sync>,
);

/// A transport that says when rmcp's serve loop lets go of it.
///
/// rmcp exposes closure only as a poll (`is_transport_closed`); its join
/// handle and peer sender are private. The loop owns the transport until it
/// finishes, so dropping the sender here is that event, with no timer.
struct Watched<T: Transport<RoleClient>> {
    inner: T,
    _dropped: oneshot::Sender<()>,
    on_send_error: Option<ErrorReporter<T::Error>>,
}
impl<T: Transport<RoleClient>> Transport<RoleClient> for Watched<T> {
    type Error = T::Error;
    fn name() -> std::borrow::Cow<'static, str> {
        T::name()
    }
    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let operation = diagnostics::operation(&item);
        let on_error = self.on_send_error.clone();
        let send = self.inner.send(item);
        async move {
            let result = send.await;
            if let Err(error) = &result
                && let Some((diagnostics, describe)) = on_error
                && let Some(detail) = describe(&operation, error)
            {
                diagnostics.transport(&operation, detail).await;
            }
            result
        }
    }
    fn receive(
        &mut self,
    ) -> impl Future<Output = Option<rmcp::service::RxJsonRpcMessage<RoleClient>>> + Send {
        self.inner.receive()
    }
    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}
// Only an HTTP rejection of the first initialize POST can select legacy
// framing. The SDK preserves raw HTTP failures in this variant; a JSON-RPC
// response is already evidence of a working Streamable HTTP endpoint.
fn transport_rejected<E: std::error::Error + Send + Sync + 'static>(
    error: &StreamableHttpError<E>,
) -> bool {
    let StreamableHttpError::UnexpectedServerResponse(detail) = error else {
        return false;
    };
    detail
        .strip_prefix("HTTP ")
        .and_then(|status| status.get(..3))
        .and_then(|status| status.parse::<u16>().ok())
        .is_some_and(|status| {
            (400..500).contains(&status) && !matches!(status, 401 | 403 | 407 | 429)
        })
}

fn initialize_rejection<E: std::error::Error + Send + Sync + 'static>(
    error: &ClientInitializeError,
) -> Option<&StreamableHttpError<E>> {
    match error {
        ClientInitializeError::TransportError { error, context }
            if context == "send initialize request" =>
        {
            error
                .error
                .downcast_ref()
                .filter(|error| transport_rejected(*error))
        }
        _ => None,
    }
}

// Suppress the expected probe rejection on successful fallback, but retain
// the server's evidence even if the outer deadline drops legacy setup.
type ProbeRejection = (Diagnostics, String);

async fn report_probe_rejection(rejection: Option<ProbeRejection>) {
    if let Some((diagnostics, detail)) = rejection {
        diagnostics
            .transport("initialize (Streamable HTTP)", detail)
            .await;
    }
}

enum SetupError {
    Initialize(Box<ClientInitializeError>),
    Catalog(ConnectError),
}
async fn establish<C: SelectLegacy>(
    id: &str,
    config: &HttpMcpServer,
    mut client: C,
    authenticated: bool,
    diagnostics: Diagnostics,
    elicitation: Option<Arc<crate::elicitation::ElicitationRouter>>,
    probe_rejection: &mut Option<ProbeRejection>,
) -> Result<Connected, SetupError> {
    let url = validated_url(config).map_err(SetupError::Catalog)?;
    let transport_config = transport_config(config, &url).map_err(SetupError::Catalog)?;
    if config.transport != HttpMcpTransport::Sse {
        let fallback = config.transport == HttpMcpTransport::Auto;
        let result = serve_http(
            id,
            StreamableHttpClientTransport::with_client(client.clone(), transport_config.clone()),
            authenticated,
            diagnostics.clone(),
            elicitation.clone(),
            fallback,
            None,
        )
        .await;
        match result {
            Err(SetupError::Initialize(error)) if fallback => {
                let Some(rejection) = initialize_rejection::<C::Error>(&error) else {
                    return Err(SetupError::Initialize(error));
                };
                *probe_rejection =
                    Some((diagnostics.clone(), diagnostics::transport_error(rejection)));
            }
            result => return result,
        }
    }
    client.use_legacy();
    let result = establish_legacy(
        id,
        client,
        url,
        transport_config.custom_headers,
        authenticated,
        diagnostics,
        elicitation,
    )
    .await;
    let rejection = probe_rejection.take();
    if result.is_err() {
        report_probe_rejection(rejection).await;
    }
    result
}

async fn establish_legacy<C: StreamableHttpClient>(
    id: &str,
    client: C,
    url: url::Url,
    headers: std::collections::HashMap<http::HeaderName, http::HeaderValue>,
    authenticated: bool,
    diagnostics: Diagnostics,
    elicitation: Option<Arc<crate::elicitation::ElicitationRouter>>,
) -> Result<Connected, SetupError> {
    let stop = CancellationToken::new();
    let transport =
        match legacy::Legacy::open(client, url, headers, stop.clone(), diagnostics.clone()).await {
            Ok(transport) => transport,
            Err(error) => {
                diagnostics
                    .transport("legacy SSE GET", diagnostics::transport_error(&error))
                    .await;
                return Err(SetupError::Initialize(Box::new(
                    ClientInitializeError::transport::<legacy::Legacy<C>>(
                        error,
                        "open legacy SSE stream",
                    ),
                )));
            }
        };
    serve_http(
        id,
        transport,
        authenticated,
        diagnostics,
        elicitation,
        false,
        Some(stop),
    )
    .await
}

async fn serve_http<T, E>(
    id: &str,
    inner: T,
    authenticated: bool,
    diagnostics: Diagnostics,
    elicitation: Option<Arc<crate::elicitation::ElicitationRouter>>,
    fallback: bool,
    legacy_stop: Option<CancellationToken>,
) -> Result<Connected, SetupError>
where
    T: Transport<RoleClient, Error = StreamableHttpError<E>> + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let (dropped, transport_closed) = oneshot::channel();
    let legacy = legacy_stop.is_some();
    let transport = Watched {
        inner,
        _dropped: dropped,
        on_send_error: Some((
            diagnostics.clone(),
            Arc::new(move |operation, error| {
                if (fallback && operation == "initialize" && transport_rejected(error))
                    || (legacy && matches!(error, StreamableHttpError::TransportChannelClosed))
                {
                    None
                } else {
                    Some(diagnostics::transport_error(error))
                }
            }),
        )),
    };
    let refresh = crate::catalog::Refresh::default();
    let (handler, mut changed) = match &elicitation {
        Some(router) => {
            crate::catalog::Handler::with_elicitation(id.to_string(), Arc::clone(router))
        }
        None => crate::catalog::Handler::new(),
    };
    let mut service = match handler.serve(transport).await {
        Ok(service) => service,
        Err(error) => {
            if !(diagnostics.transport_reported()
                || fallback && initialize_rejection::<E>(&error).is_some())
            {
                diagnostics.report("initialize", error.to_string()).await;
            }
            return Err(SetupError::Initialize(Box::new(error)));
        }
    };
    let discover = async {
        crate::catalog::uncached(service.peer()).await;
        refresh
            .listen(service.peer(), &mut changed, Some(&diagnostics))
            .await?;
        let definitions = list_with_diagnostics(id, service.peer(), Some(&diagnostics)).await?;
        changed.check()?;
        Ok::<_, ConnectError>(definitions)
    }
    .await;
    let definitions = match discover {
        Ok(definitions) => definitions,
        Err(error) => {
            refresh.close().await;
            let _ = service.close_with_timeout(Duration::from_secs(2)).await;
            return Err(SetupError::Catalog(error));
        }
    };
    let peer = service.peer().clone();
    let elicitation_guard = elicitation
        .as_ref()
        .map(|router| router.register_peer(id, peer.clone()));
    let (health_tx, health) = watch::channel(None);
    let (closed, _) = watch::channel(false);
    let connection = Arc::new(HttpConnection {
        revoked: AtomicBool::new(false),
        authenticated,
        diagnostics,
        closed,
        health: health_tx,
        cancel: std::sync::Mutex::new(Some(service.cancellation_token())),
        legacy_stop,
        peer,
        service: Mutex::new(service),
        monitor: std::sync::Mutex::new(None),
        refresh,
        publication: crate::PublicationFence::default(),
        elicitation: elicitation_guard,
    });
    let weak = Arc::downgrade(&connection);
    let monitor = tokio::spawn(async move {
        // Resolves (as an error) when the serve loop drops the transport, the
        // same moment `Peer::is_transport_closed` would start saying so.
        let _ = transport_closed.await;
        let Some(connection) = weak.upgrade() else {
            return;
        };
        if connection.revoked.load(Ordering::Acquire) {
            return;
        }
        connection.revoke();
        connection
            .health
            .send_replace(Some("MCP HTTP connection closed".into()));
        if !connection.diagnostics.transport_reported() {
            connection
                .diagnostics
                .report("connection", "MCP HTTP connection closed".into())
                .await;
        }
    });
    *connection.monitor.lock().unwrap() = Some(monitor);
    let ttl = definitions.ttl;
    let tools = connection.tools(definitions.tools.clone());
    let weak = Arc::downgrade(&connection);
    let failed = weak.clone();
    let catalogs = connection.refresh.start(
        id.to_string(),
        connection.peer.clone(),
        changed,
        Some(connection.diagnostics.clone()),
        definitions.tools,
        move |definitions| {
            let connection = weak.upgrade()?;
            (!connection.revoked.load(Ordering::Acquire)).then(|| connection.tools(definitions))
        },
        move |error| {
            if let Some(connection) = failed.upgrade() {
                connection.revoke();
                connection.health.send_replace(Some(error.to_string()));
            }
        },
    );
    Ok(Connected::new(tools, connection)
        .with_ttl(ttl)
        .with_health(health)
        .with_catalogs(catalogs))
}
pub(crate) async fn list(id: &str, peer: &Peer<RoleClient>) -> Result<Listing, ConnectError> {
    list_with_diagnostics(id, peer, None).await
}

/// One complete `tools/list`: every page's tools, and the shortest `ttlMs`
/// any page sent. `None` when no page sent one.
pub(crate) struct Listing {
    pub(crate) tools: Vec<crate::stdio::ListedTool>,
    pub(crate) ttl: Option<Duration>,
}

pub(crate) async fn list_with_diagnostics(
    id: &str,
    peer: &Peer<RoleClient>,
    diagnostics: Option<&Diagnostics>,
) -> Result<Listing, ConnectError> {
    let mut out = Vec::new();
    let mut ttl: Option<u64> = None;
    let mut cursor = None;
    let mut names = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    for _ in 0..100 {
        let page = match peer
            .list_tools(cursor.map(|c| PaginatedRequestParams::default().with_cursor(Some(c))))
            .await
        {
            Ok(page) => page,
            Err(error) => {
                if let Some(diagnostics) = diagnostics {
                    diagnostics.service_error("tools/list", &error).await;
                }
                return Err(ConnectError::new("MCP tools/list failed"));
            }
        };
        if let Some(page_ttl) = page.ttl_ms {
            ttl = Some(ttl.map_or(page_ttl, |ttl| ttl.min(page_ttl)));
        }
        let id = id.to_string();
        let (tools, next) = tokio::task::spawn_blocking(move || {
            let value = serde_json::to_value(page)
                .map_err(|_| ConnectError::new("MCP catalog conversion failed"))?;
            crate::stdio::translate_list_page(&id, value)
        })
        .await
        .map_err(|_| ConnectError::new("MCP catalog translator stopped"))??;
        for tool in tools {
            if out.len() >= 2000 || !names.insert(tool.def.name.clone()) {
                return Err(ConnectError::new(
                    "MCP catalog too large or duplicate tools",
                ));
            }
            out.push(tool);
        }
        let Some(next) = next else {
            out.sort_unstable_by(|a, b| a.def.name.cmp(&b.def.name));
            return Ok(Listing {
                tools: out,
                ttl: ttl.map(Duration::from_millis),
            });
        };
        if !cursors.insert(next.clone()) {
            return Err(ConnectError::new("MCP tools/list repeated a cursor"));
        }
        cursor = Some(next);
    }
    Err(ConnectError::new("MCP tools/list has too many pages"))
}
struct HttpConnection {
    authenticated: bool,
    diagnostics: Diagnostics,
    revoked: AtomicBool,
    closed: watch::Sender<bool>,
    health: watch::Sender<Option<String>>,
    peer: Peer<RoleClient>,
    service: Mutex<RunningService<RoleClient, crate::catalog::Handler>>,
    cancel: std::sync::Mutex<Option<RunningServiceCancellationToken>>,
    legacy_stop: Option<CancellationToken>,
    monitor: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    refresh: crate::catalog::Refresh,
    publication: crate::PublicationFence,
    elicitation: Option<crate::elicitation::PeerGuard>,
}
impl HttpConnection {
    fn tools(self: &Arc<Self>, definitions: Vec<crate::stdio::ListedTool>) -> ToolSet {
        let mut tools = ToolSet::new();
        for definition in definitions {
            tools.push(
                Arc::new(RemoteTool {
                    name: definition.remote_name,
                    output_schema: definition.output_schema,
                    effect: definition.effect,
                    connection: self.clone(),
                }),
                definition.def,
            );
        }
        tools
    }
}
#[async_trait]
impl Connection for HttpConnection {
    fn publication_fence(&self) -> Option<&crate::PublicationFence> {
        Some(&self.publication)
    }

    fn authenticated(&self) -> bool {
        self.authenticated
    }
    fn rediscover(&self) -> Option<crate::Rediscovery> {
        self.refresh.rediscover()
    }
    fn revoke(&self) {
        self.publication.revoke();
        self.revoked.store(true, Ordering::Release);
        if let Some(guard) = &self.elicitation {
            guard.revoke();
        }
        self.refresh.abort();
        self.closed.send_replace(true);
        if let Some(stop) = &self.legacy_stop {
            stop.cancel();
        }
        if let Some(cancel) = self.cancel.lock().unwrap().take() {
            cancel.cancel();
        }
    }
    async fn close(&self) {
        self.revoke();
        self.refresh.close().await;
        let _ = self
            .service
            .lock()
            .await
            .close_with_timeout(Duration::from_secs(2))
            .await;
        let monitor = self.monitor.lock().unwrap().take();
        if let Some(monitor) = monitor {
            monitor.abort();
            let _ = monitor.await;
        }
    }
}
impl Drop for HttpConnection {
    fn drop(&mut self) {
        if let Ok(monitor) = self.monitor.get_mut()
            && let Some(monitor) = monitor.take()
        {
            monitor.abort();
        }
    }
}
struct RemoteTool {
    name: String,
    output_schema: Option<Value>,
    effect: Effect,
    connection: Arc<HttpConnection>,
}
#[async_trait]
impl Tool for RemoteTool {
    fn effect(&self) -> Effect {
        self.effect
    }

    fn output_schema(&self) -> Option<Value> {
        self.output_schema.clone()
    }
    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        let connection = &self.connection;
        let mut closed = connection.closed.subscribe();
        if connection.revoked.load(Ordering::Acquire) {
            return ToolOut::Done(Done::err("MCP server was removed or reconfigured"));
        }
        let Some(args) = args.as_object() else {
            return ToolOut::Done(Done::err("MCP tool arguments must be an object"));
        };
        let _ordinary_guard = match &connection.elicitation {
            Some(guard) => match guard.begin_ordinary_call() {
                Ok(call_guard) => Some(call_guard),
                Err(msg) => return ToolOut::Done(Done::err(msg)),
            },
            None => None,
        };
        let request = CallToolRequestParams::new(self.name.clone()).with_arguments(args.clone());
        let result = tokio::select! {
            biased;
            _ = closed.changed() => return ToolOut::Done(Done::err("MCP server was removed or reconfigured")),
            result = tokio::time::timeout(CALL, connection.peer.call_tool(request)) => result,
        };
        let done = match result {
            Ok(Ok(value)) => {
                tokio::task::spawn_blocking(move || match serde_json::to_value(value) {
                    Ok(value) => crate::stdio::translate_result(value),
                    Err(_) => Done::err("MCP result conversion failed"),
                })
                .await
                .unwrap_or_else(|_| Done::err("MCP result translator stopped"))
            }
            Ok(Err(ServiceError::McpError(error))) => {
                connection
                    .diagnostics
                    .rpc(&format!("tools/call ({})", self.name), &error)
                    .await;
                // ErrorData::Display includes diagnostic `data`. Only the
                // protocol code/message belong in the model-facing result.
                Done::err(format!("MCP error {}: {}", error.code.0, error.message))
            }
            error => {
                let summary = if error.is_err() {
                    "MCP tool call timed out"
                } else {
                    "MCP HTTP call failed; reconnecting"
                };
                connection.revoke();
                connection.health.send_replace(Some(summary.into()));
                if !connection.diagnostics.transport_reported() {
                    let detail = match &error {
                        Err(error) => format!("MCP tool call timed out: {error}"),
                        Ok(Err(error)) => error.to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    connection
                        .diagnostics
                        .report(&format!("tools/call ({})", self.name), detail)
                        .await;
                }
                Done::err(summary)
            }
        };
        ToolOut::Done(crate::stdio::require_structured(
            done,
            self.output_schema.is_some(),
        ))
    }
}

#[cfg(test)]
mod tests {
    /// The shape that failed: a machine with no CA bundle, where the platform
    /// verifier refuses to build a client. Linux's verifier reads its roots
    /// from SSL_CERT_FILE/SSL_CERT_DIR when set, so a child test process with
    /// both pointed nowhere has none; `HttpConnector::new` must still succeed.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_connector_starts_on_a_machine_without_trust_roots() {
        const CHILD: &str = "BRUH_MCP_TEST_NO_TRUST_ROOTS";
        if std::env::var_os(CHILD).is_some() {
            let _ = rustls::crypto::ring::default_provider().install_default();
            assert!(
                reqwest::Client::builder().build().is_err(),
                "precondition: without trust roots a default client must fail to build"
            );
            let dir = tempfile::tempdir().unwrap();
            HttpConnector::new(dir.path().to_path_buf()).expect("connector without trust roots");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "http::tests::the_connector_starts_on_a_machine_without_trust_roots",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SSL_CERT_FILE", "/nonexistent/bruh-test-ca.pem")
            .env("SSL_CERT_DIR", "/nonexistent/bruh-test-certs")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// When the system-roots client cannot be built (here: a setting reqwest
    /// allows only with explicit roots; on a machine without a CA bundle: the
    /// platform verifier), `build_client` falls back to a client with no
    /// roots, which still speaks plain HTTP.
    #[tokio::test]
    async fn a_client_without_trust_roots_still_speaks_plain_http() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let _ = rustls::crypto::ring::default_provider().install_default();
        assert!(
            reqwest::Client::builder()
                .tls_danger_accept_invalid_hostnames(true)
                .build()
                .is_err()
        );
        let client =
            build_client(|| reqwest::Client::builder().tls_danger_accept_invalid_hostnames(true))
                .unwrap();
        let body = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
    }

    use super::*;
    use futures_util::stream::BoxStream;
    use http::{HeaderName, HeaderValue};
    use rmcp::{
        model::ClientJsonRpcMessage,
        transport::streamable_http_client::{
            AuthRequiredError, StreamableHttpError as Error, StreamableHttpPostResponse as Post,
        },
    };
    use serde_json::json;
    use sse_stream::{Error as SseError, Sse};
    use std::{
        collections::{BTreeMap, HashMap},
        io,
        sync::atomic::AtomicUsize,
    };
    #[derive(Clone, Default)]
    struct Recorded {
        posts: Arc<std::sync::Mutex<Vec<Value>>>,
        deleted: Arc<AtomicUsize>,
        auth: bool,
        sse: bool,
        fail_method: Option<&'static str>,
        fail_detail: String,
        /// `ttlMs` of the first and second `tools/list` page.
        ttls: Option<(u64, u64)>,
    }
    impl Wire for Recorded {}
    impl StreamableHttpClient for Recorded {
        type Error = io::Error;
        async fn post_message(
            &self,
            _uri: Arc<str>,
            message: ClientJsonRpcMessage,
            session: Option<Arc<str>>,
            token: Option<String>,
            headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<Post, Error<io::Error>> {
            if self.auth && token.is_none() {
                return Err(Error::AuthRequired(AuthRequiredError::new(
                    "Bearer token is not present".into(),
                )));
            }
            let message = serde_json::to_value(message).unwrap();
            self.posts.lock().unwrap().push(message.clone());
            let method = message["method"].as_str().unwrap();
            if self.fail_method == Some(method) {
                return Err(Error::UnexpectedServerResponse(
                    self.fail_detail.clone().into(),
                ));
            }
            if method == "tools/call" {
                assert!(
                    matches!(message["params"]["name"].as_str(), Some("first" | "second")),
                    "tools/call must use the discovered remote name: {message}"
                );
            }
            if method != "initialize" {
                assert_eq!(session.as_deref(), Some("recorded-session"));
                if !method.starts_with("notifications/") {
                    assert_eq!(
                        headers
                            .get(&HeaderName::from_static("mcp-protocol-version"))
                            .map(|v| v.to_str().unwrap()),
                        Some("2025-06-18"),
                        "{method}: {headers:?}"
                    );
                }
            }
            let mut result = match method {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"recorded","version":"1"}}),
                "notifications/initialized" => return Ok(Post::Accepted),
                "tools/list" if message["params"]["cursor"] == "next" => json!({"tools":[{"name":"second","inputSchema":{"type":"object"}}]}),
                "tools/list" => json!({"tools":[{"name":"first","inputSchema":{"type":"object"}}],"nextCursor":"next"}),
                "tools/call" if message["params"]["arguments"]["hang"] == true => return std::future::pending().await,
                "tools/call" if message["params"]["arguments"]["fail"] == true => return Ok(Post::Json(serde_json::from_value(json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32602,"message":"recorded tool failure","data":{"detail":"PRIVATE_RPC_DATA_SENTINEL"}}})).unwrap(), None)),
                "tools/call" => json!({"content":[{"type":"text","text":"recorded weather result"}],"structuredContent":{"ok":true}}),
                "notifications/cancelled" => return Ok(Post::Accepted),
                _ => panic!("unexpected fixture method: {method}"),
            };
            if let (Some((first, second)), "tools/list") = (self.ttls, method) {
                let ttl = if message["params"]["cursor"] == "next" {
                    second
                } else {
                    first
                };
                result["ttlMs"] = json!(ttl);
            }
            let response = json!({"jsonrpc":"2.0","id":message["id"],"result":result});
            let session = if method == "initialize" {
                Some("recorded-session".into())
            } else {
                None
            };
            if self.sse {
                Ok(Post::Sse(
                    Box::pin(futures_util::stream::iter([Ok(Sse {
                        data: Some(response.to_string()),
                        event: Some("message".into()),
                        ..Default::default()
                    })])),
                    session,
                ))
            } else {
                Ok(Post::Json(
                    serde_json::from_value(response).unwrap(),
                    session,
                ))
            }
        }
        async fn get_stream(
            &self,
            _uri: Arc<str>,
            _session: Option<Arc<str>>,
            _last: Option<String>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Error<io::Error>> {
            Err(Error::ServerDoesNotSupportSse)
        }
        async fn delete_session(
            &self,
            _uri: Arc<str>,
            session: Arc<str>,
            _auth: Option<String>,
            _headers: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), Error<io::Error>> {
            assert_eq!(&*session, "recorded-session");
            self.deleted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    fn config() -> McpServer {
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            stdio: None,
            http: Some(HttpMcpServer {
                url: "https://weather.example.com/mcp/v1/usa-national-weather-service".into(),
                headers: BTreeMap::new(),
                transport: bruh_config::HttpMcpTransport::Auto,
                allow_insecure_http: false,
            }),
        }
    }
    #[tokio::test]
    async fn sdk_json_and_sse_catalogs_calls_and_revocation() {
        for sse in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let recorded = Recorded {
                sse,
                ..Default::default()
            };
            let connector = HttpConnector {
                client: recorded.clone(),
                oauth: Arc::new(oauth::tests::Recorded::default()),
                auth_directory: temp.path().into(),
                diagnostics: None,
                elicitation: None,
            };
            let connected = connector
                .connect("weather", &config(), 1, Cancellation::pending())
                .await
                .unwrap();
            assert_eq!(connected.ttl, None, "no page sent ttlMs");
            let registry = bruh_core::Registry::new();
            let source = registry.register_set(connected.tools).unwrap();
            assert_eq!(registry.names(), ["weather.first", "weather.second"]);
            let tool = registry.get("weather.first").unwrap();
            let ctx = ToolCtx { cwd: "/tmp".into() };
            let ToolOut::Done(failed) = tool.run(json!({"fail":true}), &ctx).await else {
                panic!()
            };
            assert!(failed.is_error);
            let ToolOut::Done(done) = tool.run(json!({}), &ctx).await else {
                panic!()
            };
            assert!(!done.is_error);
            assert_eq!(done.text, r#"{"ok":true}"#);
            let ToolOut::Done(done) = registry
                .get("weather.second")
                .unwrap()
                .run(json!({}), &ctx)
                .await
            else {
                panic!()
            };
            assert!(!done.is_error);
            let calls: Vec<String> = recorded
                .posts
                .lock()
                .unwrap()
                .iter()
                .filter(|message| message["method"] == "tools/call")
                .map(|message| message["params"]["name"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(calls, ["first", "first", "second"]);
            source.close();
            connected.connection.revoke();
            connected.connection.close().await;
            let posts = recorded.posts.lock().unwrap().len();
            let ToolOut::Done(done) = tool.run(json!({}), &ctx).await else {
                panic!()
            };
            assert!(done.is_error);
            assert_eq!(recorded.posts.lock().unwrap().len(), posts);
            assert_eq!(recorded.deleted.load(Ordering::SeqCst), 1);
            assert!(!temp.path().join("auth").exists());
        }
    }
    #[tokio::test]
    async fn the_catalog_ttl_is_the_shortest_page_ttl() {
        let temp = tempfile::tempdir().unwrap();
        let connector = HttpConnector {
            client: Recorded {
                ttls: Some((30_000, 5_000)),
                ..Default::default()
            },
            oauth: Arc::new(oauth::tests::Recorded::default()),
            auth_directory: temp.path().into(),
            diagnostics: None,
            elicitation: None,
        };
        let connected = connector
            .connect("weather", &config(), 1, Cancellation::pending())
            .await
            .unwrap();
        assert_eq!(connected.ttl, Some(Duration::from_secs(5)));
        connected.connection.revoke();
        connected.connection.close().await;
    }
    #[tokio::test]
    async fn transport_body_is_human_diagnostics_only_and_saved_in_full() {
        let temp = tempfile::tempdir().unwrap();
        let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
        let body = format!(
            "HTTP 503 Service Unavailable: {}PRIVATE_HTTP_BODY_SENTINEL",
            "é".repeat(20_000)
        );
        let connector = HttpConnector {
            client: Recorded {
                fail_method: Some("tools/call"),
                fail_detail: body.clone(),
                ..Default::default()
            },
            oauth: Arc::new(oauth::tests::Recorded::default()),
            auth_directory: temp.path().into(),
            diagnostics: None,
            elicitation: None,
        }
        .with_diagnostics(move |report| {
            let _ = reports.send(report);
        });
        let connected = connector
            .connect("gateway", &config(), 1, Cancellation::pending())
            .await
            .unwrap();
        let health = connected.health.as_ref().unwrap().clone();
        let registry = bruh_core::Registry::new();
        let _source = registry.register_set(connected.tools).unwrap();
        let ToolOut::Done(done) = registry
            .get("gateway.first")
            .unwrap()
            .run(json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!()
        };
        assert!(done.is_error);
        assert!(!done.text.contains("PRIVATE_HTTP_BODY_SENTINEL"));
        assert!(!done.text.contains("HTTP 503"));
        let report = tokio::time::timeout(Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            report.starts_with("MCP gateway · tools/call (first)\n"),
            "{report}"
        );
        assert!(report.contains("HTTP 503 Service Unavailable"));
        let path = report
            .split("full output saved to ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.contains(&body));
        assert!(full.ends_with("PRIVATE_HTTP_BODY_SENTINEL"));
        assert!(
            !health
                .borrow()
                .as_ref()
                .unwrap()
                .contains("PRIVATE_HTTP_BODY_SENTINEL")
        );
        connected.connection.close().await;
        assert!(
            received.try_recv().is_err(),
            "duplicate transport diagnostic"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn rpc_diagnostic_data_is_not_model_text_and_does_not_revoke() {
        let temp = tempfile::tempdir().unwrap();
        let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
        let connector = HttpConnector {
            client: Recorded::default(),
            oauth: Arc::new(oauth::tests::Recorded::default()),
            auth_directory: temp.path().into(),
            diagnostics: None,
            elicitation: None,
        }
        .with_diagnostics(move |report| {
            let _ = reports.send(report);
        });
        let connected = connector
            .connect("gateway", &config(), 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let _source = registry.register_set(connected.tools).unwrap();
        let tool = registry.get("gateway.first").unwrap();
        let ctx = ToolCtx { cwd: "/tmp".into() };
        let ToolOut::Done(done) = tool.run(json!({"fail":true}), &ctx).await else {
            panic!()
        };
        assert_eq!(done.text, "MCP error -32602: recorded tool failure");
        let report = received.recv().await.unwrap();
        assert!(report.contains("MCP gateway · tools/call (first)"));
        assert!(report.contains("-32602"));
        assert!(report.contains("recorded tool failure"));
        assert!(report.contains("PRIVATE_RPC_DATA_SENTINEL"));
        assert!(connected.health.as_ref().unwrap().borrow().is_none());
        let ToolOut::Done(done) = tool.run(json!({}), &ctx).await else {
            panic!()
        };
        assert!(!done.is_error);
        connected.connection.close().await;
    }

    #[tokio::test]
    async fn first_setup_and_catalog_failures_reach_the_already_installed_sink() {
        for method in ["initialize", "tools/list"] {
            let temp = tempfile::tempdir().unwrap();
            let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
            let connector = HttpConnector {
                client: Recorded {
                    fail_method: Some(method),
                    fail_detail: "HTTP 502 Bad Gateway: PRIVATE_SETUP_BODY_SENTINEL".into(),
                    ..Default::default()
                },
                oauth: Arc::new(oauth::tests::Recorded::default()),
                auth_directory: temp.path().into(),
                diagnostics: None,
                elicitation: None,
            }
            .with_diagnostics(move |report| {
                let _ = reports.send(report);
            });
            let error = connector
                .connect("gateway", &config(), 1, Cancellation::pending())
                .await
                .err()
                .unwrap();
            assert!(!error.to_string().contains("PRIVATE_SETUP_BODY_SENTINEL"));
            let report = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(report.contains(&format!("MCP gateway · {method}")));
            assert!(report.contains("HTTP 502 Bad Gateway"));
            assert!(report.contains("PRIVATE_SETUP_BODY_SENTINEL"));
            assert!(received.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn shared_login_reconnects_waiting_instances_and_publishes_authenticated_tools() {
        use crate::{ApplyState, Reconciler};
        use bruh_config::{Config, ConfigHub, MemoryLoader};
        let temp = tempfile::tempdir().unwrap();
        let mut desired = Config {
            version: 1,
            ..Config::default()
        };
        desired.mcp.servers.insert("weather".into(), config());
        let hub = ConfigHub::start(MemoryLoader::new(desired)).await.unwrap();
        let mut instances = Vec::new();
        for _ in 0..2 {
            let registry = bruh_core::Registry::new();
            let connector = HttpConnector {
                client: Recorded {
                    auth: true,
                    ..Default::default()
                },
                oauth: Arc::new(oauth::tests::Recorded::default()),
                auth_directory: temp.path().into(),
                diagnostics: None,
                elicitation: None,
            };
            let reconciler =
                Reconciler::start(hub.handle(), registry.clone(), Arc::new(connector)).await;
            reconciler.settle().await;
            assert!(matches!(
                reconciler.runtime().current().servers[0].state,
                ApplyState::AuthorizationRequired { .. }
            ));
            assert!(registry.is_empty());
            instances.push((reconciler, registry));
        }
        // Recorded OAuth exchange writes through an independent credential
        // store; neither waiting reconciler receives an Authenticate command.
        oauth::tests::authorized(temp.path(), Arc::new(oauth::tests::Recorded::default())).await;
        for (reconciler, registry) in instances {
            let mut runtime = reconciler.runtime().subscribe();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if matches!(
                        runtime.borrow().servers[0].state,
                        ApplyState::Ready {
                            authenticated: true,
                            tools: 2,
                            ..
                        }
                    ) {
                        break;
                    }
                    runtime.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            assert_eq!(registry.names(), ["weather.first", "weather.second"]);
            reconciler.close().await;
        }
        hub.close().await;
    }

    /// The health monitor waits on this instead of polling: the peer hanging
    /// up has to end the serve loop and drop the transport.
    #[tokio::test]
    async fn watched_transport_reports_when_the_peer_hangs_up() {
        use rmcp::transport::IntoTransport;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(64 * 1024);
        let fake = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut lines = BufReader::new(read).lines();
            let init = lines.next_line().await.unwrap().unwrap();
            let id = serde_json::from_str::<Value>(&init).unwrap()["id"].clone();
            let reply = json!({"jsonrpc":"2.0","id":id,"result":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "serverInfo":{"name":"fake","version":"1"}}});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            lines.next_line().await.unwrap(); // notifications/initialized
            // Returning drops both halves: the client sees EOF.
        });
        let (dropped, closed) = oneshot::channel();
        let (read, write) = tokio::io::split(client);
        let transport = Watched {
            inner: IntoTransport::<RoleClient, _, _>::into_transport((read, write)),
            _dropped: dropped,
            on_send_error: None,
        };
        let service = rmcp::model::ClientInfo::default()
            .serve(transport)
            .await
            .unwrap();
        fake.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), closed)
            .await
            .expect("transport was never released")
            .expect_err("the sender is dropped, never used");
        assert!(service.peer().is_transport_closed());
    }

    #[tokio::test]
    async fn static_headers_and_stdio_do_not_watch_oauth_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let connector = HttpConnector {
            client: Recorded::default(),
            oauth: Arc::new(oauth::tests::Recorded::default()),
            auth_directory: temp.path().into(),
            diagnostics: None,
            elicitation: None,
        };
        let mut server = config();
        server
            .http
            .as_mut()
            .unwrap()
            .headers
            .insert("authorization".into(), "Bearer configured".into());
        assert!(connector.authorization_change(&server).await.is_none());
        server.http = None;
        assert!(connector.authorization_change(&server).await.is_none());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn unauthenticated_http_discovers_real_weather_metadata_but_never_registers() {
        let temp = tempfile::tempdir().unwrap();
        let connector = HttpConnector {
            client: Recorded {
                auth: true,
                ..Default::default()
            },
            oauth: Arc::new(oauth::tests::Recorded::default()),
            auth_directory: temp.path().into(),
            diagnostics: None,
            elicitation: None,
        };
        let error = connector
            .connect("weather", &config(), 1, Cancellation::pending())
            .await
            .err()
            .unwrap();
        assert!(error.authorization_required);
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            0,
            "startup persisted login without consent"
        );
        let mut static_config = config();
        static_config
            .http
            .as_mut()
            .unwrap()
            .headers
            .insert("Authorization".into(), "Bearer configured".into());
        let error = connector
            .connect("weather", &static_config, 1, Cancellation::pending())
            .await
            .err()
            .unwrap();
        assert!(
            !error.authorization_required,
            "DCR must not overwrite configured Authorization"
        );
    }
    #[tokio::test]
    async fn revoked_http_call_is_cancelled_without_inheriting_call_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let connector = HttpConnector {
            client: Recorded::default(),
            oauth: Arc::new(oauth::tests::Recorded::default()),
            auth_directory: temp.path().into(),
            diagnostics: None,
            elicitation: None,
        };
        let connected = connector
            .connect("weather", &config(), 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let _source = registry.register_set(connected.tools).unwrap();
        let tool = registry.get("weather.first").unwrap();
        let call = tokio::spawn(async move {
            tool.run(json!({"hang":true}), &ToolCtx { cwd: "/tmp".into() })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        connected.connection.revoke();
        let ToolOut::Done(done) = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!()
        };
        assert!(done.is_error);
        connected.connection.close().await;
    }
}
