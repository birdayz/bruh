//! Codex provider — the ChatGPT backend's Responses route.
//!
//! Not `api.openai.com`. The subscription's OAuth token is refused there, and a
//! platform key is refused here. The two are different services that happen to
//! speak a similar protocol, and this crate speaks the one a `codex login`
//! entitles.

mod auth;
mod diagnostics;
mod gateway;
#[cfg(test)]
mod gateway_tests;
mod image;
mod quota;
#[cfg(test)]
mod quota_tests;
#[cfg(test)]
mod settings_tests;
pub use image::{GeneratedImage, IMAGE_ASPECT_RATIO_DESCRIPTION, IMAGE_MODEL_DESCRIPTION};
mod turn_state;

mod upstream;

pub mod wire;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::headers::HeaderTemplates;

use bruh_core::provider::{
    EffortOptions, Interrupted, Provider, Request, RequestLimits, Response, RetryDeadline,
    is_retryable_interrupted, retry_deadline, sse,
};
use futures_util::StreamExt;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use auth::test_support;
pub use auth::{Auth, Login, begin_login, begin_login_at};

pub const NAME: &str = "codex";
pub const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const MODELS_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/models";
pub const DEFAULT_MODEL: &str = "gpt-5.6-sol";

// The Responses request schema, not a per-model menu. Catalogs can advertise
// future levels that this endpoint still rejects.
const REASONING_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Startup-selected Responses implementation. Changing it requires rebuilding
/// the provider registry; an attempt never falls back to the other decoder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientBackend {
    #[default]
    Native,
    Upstream,
}

/// Startup transport policy. Auto prefers the official WebSocket client when
/// its typed request can represent the prompt; native always uses HTTP/SSE.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    #[default]
    Auto,
    Http,
    Websocket,
}

/// Construction settings for one Codex provider instance.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub client: ClientBackend,
    pub transport: TransportMode,
    /// An absolute credential-file path; omitted uses the Codex CLI login.
    pub auth_path: Option<PathBuf>,
    pub base_url: Option<String>,
    /// Prints the gateway's key, which `extra_headers` names as `{api_key}`.
    pub api_key_command: Vec<String>,
    /// Extra headers on every request to the Codex routes: header name to value
    /// template ([`HeaderTemplates`]).
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

impl Settings {
    fn header_templates(&self) -> Result<HeaderTemplates> {
        HeaderTemplates::parse_with_api_key(
            &self.extra_headers,
            &[
                "chatgpt-account-id",
                "openai-beta",
                "originator",
                "session-id",
                "user-agent",
                "x-codex-image-turn-id",
                turn_state::HEADER,
            ],
            !self.api_key_command.is_empty(),
        )
        .context("codex")
    }

    pub fn validate(&self) -> Result<()> {
        gateway::validate(self.base_url.as_deref(), &self.api_key_command)?;
        self.header_templates()?;
        anyhow::ensure!(
            self.base_url.is_none() || self.transport != TransportMode::Websocket,
            "codex: gateway routing supports HTTP only"
        );
        if let Some(path) = &self.auth_path {
            anyhow::ensure!(
                path.is_absolute(),
                "codex: auth_path must be an absolute path"
            );
        }
        anyhow::ensure!(
            self.client != ClientBackend::Native || self.transport != TransportMode::Websocket,
            "codex: transport `websocket` requires client `upstream`; native supports HTTP/SSE only"
        );
        Ok(())
    }
}

pub struct Codex {
    client_backend: ClientBackend,
    transport: TransportMode,
    websockets: upstream::websocket::Sessions,
    http: reqwest::Client,
    quota_http: reqwest::Client,
    quota_cache: bruh_core::provider::quota::QuotaCache<quota::Identity>,
    endpoint: String,
    /// Native backend origin for passive quota reads. Gateway routing does not
    /// change it: the gateway does not forward usage metadata.
    quota_endpoint: String,
    routed: bool,
    api_key_command: Vec<String>,
    extra_headers: HeaderTemplates,
    gateway_keys: gateway::KeyCache,
    auth_path: PathBuf,
    default_model: String,
    reasoning_effort: String,
    /// Fallback for standalone calls without a caller-owned conversation ID.
    /// Agent requests must use their own stable identity, not this client UUID.
    session_id: String,
    /// Where the model catalog lives.
    models_endpoint: String,
    /// The catalog, once fetched: model id and how much context it takes.
    models: tokio::sync::Mutex<Option<CatalogState>>,
    /// The access token OpenAI last refused outright. While the saved login
    /// still holds that token, the provider is not ready: only a new login
    /// can help, and saying so is what lets a frontend offer one.
    refused: std::sync::Arc<std::sync::Mutex<Option<auth::Fingerprint>>>,
    /// Why the last live catalog load failed; see [`Provider::catalog_error`].
    catalog_error: std::sync::Mutex<Option<String>>,
}

#[derive(Clone)]
struct ModelEntry {
    id: String,
    display_name: Option<String>,
    window: u64,
    efforts: Vec<String>,
    /// None means the catalog omitted the capability; Some(0) explicitly
    /// advertises no effort field. Count before filtering unsupported aliases.
    catalog_effort_count: Option<usize>,
    default_effort: Option<String>,
    supports_reasoning_summary: Option<bool>,
}

struct CatalogState {
    entries: Vec<ModelEntry>,
    /// Successful API fetch time. This cache is private to Bruh; CLI catalog
    /// files are version-filtered and cannot replace it.
    fetched_at: Instant,
}

#[derive(serde::Deserialize)]
struct CatalogBody {
    #[serde(default)]
    models: Vec<CatalogModel>,
}

#[derive(serde::Deserialize)]
struct CatalogModel {
    slug: String,
    #[serde(default, deserialize_with = "deserialize_display_name")]
    display_name: Option<String>,
    #[serde(default)]
    context_window: u64,
    #[serde(default)]
    supported_reasoning_levels: Option<Vec<ReasoningLevel>>,
    default_reasoning_level: Option<String>,
    supports_reasoning_summary_parameter: Option<bool>,
}

/// Cosmetic metadata cannot invalidate an otherwise usable model catalog.
fn deserialize_display_name<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value.as_str().map(str::to_owned))
}

#[derive(serde::Deserialize)]
struct ReasoningLevel {
    effort: String,
}

impl Codex {
    pub fn new() -> Self {
        Self::new_with_routing(false)
    }

    fn new_with_routing(routed: bool) -> Self {
        Codex {
            client_backend: ClientBackend::Native,
            transport: TransportMode::Auto,
            websockets: upstream::websocket::Sessions::default(),
            http: reqwest::Client::builder()
                // SDK dependencies also enable native TLS/native roots. Keep
                // this shared client on the original Rustls/webpki path.
                .use_rustls_tls()
                .tls_built_in_root_certs(false)
                .tls_built_in_webpki_certs(true)
                .redirect(if routed {
                    reqwest::redirect::Policy::none()
                } else {
                    reqwest::redirect::Policy::default()
                })
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(READ_IDLE_TIMEOUT)
                .build()
                .expect("Codex HTTP client"),
            quota_http: quota::client(),
            quota_cache: bruh_core::provider::quota::QuotaCache::new(),
            endpoint: ENDPOINT.to_string(),
            quota_endpoint: ENDPOINT.to_string(),
            routed: false,
            api_key_command: Vec::new(),
            extra_headers: HeaderTemplates::default(),
            gateway_keys: gateway::KeyCache::default(),
            auth_path: auth::default_path(),
            default_model: DEFAULT_MODEL.to_string(),
            reasoning_effort: "medium".to_string(),
            session_id: uuid::Uuid::new_v4().to_string(),
            models_endpoint: MODELS_ENDPOINT.to_string(),
            models: tokio::sync::Mutex::new(None),
            refused: std::sync::Arc::new(std::sync::Mutex::new(None)),
            catalog_error: std::sync::Mutex::new(None),
        }
    }

    /// Build an instance without reading credentials or contacting the backend.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        settings.validate()?;
        let extra_headers = settings.header_templates()?;
        let mut provider = Self::new_with_routing(settings.base_url.is_some())
            .with_client_backend(settings.client)
            .with_transport(settings.transport);
        if let Some(path) = settings.auth_path {
            provider = provider.with_auth_path(path);
        }
        if let Some(base) = settings.base_url {
            let base = reqwest::Url::parse(&base).expect("validated Codex base_url");
            let base = base.as_str().trim_end_matches('/');
            provider.endpoint = format!("{base}/responses");
            provider.models_endpoint = format!("{base}/models");
            provider.routed = true;
            provider.transport = TransportMode::Http;
        }
        provider.api_key_command = settings.api_key_command;
        provider.extra_headers = extra_headers;
        Ok(provider)
    }

    pub fn with_client_backend(mut self, backend: ClientBackend) -> Self {
        self.client_backend = backend;
        self
    }

    pub fn client_backend(&self) -> ClientBackend {
        self.client_backend
    }

    pub fn with_transport(mut self, transport: TransportMode) -> Self {
        self.transport = transport;
        self
    }

    pub fn transport(&self) -> TransportMode {
        self.transport
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = effort.into();
        self
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self.quota_endpoint = self.endpoint.clone();
        self
    }

    pub fn with_auth_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.auth_path = path.into();
        self
    }

    /// This request's `extra_headers`, running the key helper if they need it.
    async fn extra_headers(&self, conversation_id: Option<&str>) -> Result<gateway::ExtraHeaders> {
        let key = self.gateway_keys.key(&self.api_key_command).await?;
        let text = key.as_ref().and_then(|key| key.to_str().ok());
        let map = self
            .extra_headers
            .render_with_api_key(conversation_id, text)
            .into_iter()
            .collect();
        Ok(gateway::ExtraHeaders { map, key })
    }

    /// Check credentials without spending a request.
    pub fn auth(&self) -> Result<Auth> {
        auth::load(&self.auth_path)
    }

    fn remember_catalog_error(&self, error: Option<String>) {
        *self
            .catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }

    /// Note a refusal passing through, so `ready` stops vouching for the
    /// saved login until it changes.
    fn remember<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result
            && let Some(refused) = error.downcast_ref::<auth::Refused>().or_else(|| {
                error
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<auth::Refused>())
            })
        {
            *self
                .refused
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(refused.token);
        }
        result
    }

    async fn request_body(&self, req: &Request<'_>) -> Result<serde_json::Value> {
        self.validate_output(&req.output)?;
        // An unsupported explicit selection must fail before catalog/auth IO.
        if let Some(effort) = req.effort {
            validate_effort(effort)?;
        }
        let model = self.catalog().await.into_iter().find(|m| m.id == req.model);
        let requested = req
            .effort
            .or_else(|| model.as_ref().and_then(|m| m.default_effort.as_deref()))
            .unwrap_or(&self.reasoning_effort);
        validate_effort(requested)?;
        let effort = request_effort(model.as_ref(), requested)?;
        let req = Request {
            conversation_id: Some(req.conversation_id.unwrap_or(&self.session_id)),
            ..req.clone()
        };
        let mut body = wire::request_body(&req, effort.unwrap_or(requested));
        if effort.is_none() {
            body["reasoning"].as_object_mut().unwrap().remove("effort");
        }
        if model
            .as_ref()
            .is_some_and(|m| m.supports_reasoning_summary == Some(false))
        {
            body["reasoning"].as_object_mut().unwrap().remove("summary");
        }
        Ok(body)
    }
}

fn validate_effort(effort: &str) -> Result<()> {
    if !REASONING_EFFORTS.contains(&effort) {
        bail!(
            "codex: unsupported reasoning effort `{effort}` (supported: {})",
            REASONING_EFFORTS.join(", ")
        );
    }
    Ok(())
}

/// Catalog omissions retain the configured request shape. Explicit capability
/// data selects only advertised wire levels, or omits effort when there are none.
fn request_effort<'a>(
    model: Option<&'a ModelEntry>,
    requested: &'a str,
) -> Result<Option<&'a str>> {
    let Some(model) = model.filter(|model| model.catalog_effort_count.is_some()) else {
        return Ok(Some(requested));
    };
    if model.catalog_effort_count == Some(0) {
        return Ok(None);
    }
    if model.efforts.iter().any(|effort| effort == requested) {
        return Ok(Some(requested));
    }
    let compatible = model
        .default_effort
        .as_deref()
        .filter(|default| model.efforts.iter().any(|effort| effort == default))
        .or_else(|| model.efforts.first().map(String::as_str));
    compatible.map(Some).ok_or_else(|| {
        anyhow::anyhow!(
            "codex: model `{}` advertises no supported wire reasoning efforts",
            model.id
        )
    })
}

impl Default for Codex {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for Codex {
    fn name(&self) -> &str {
        NAME
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn is_final_message(&self, model: &str, item: &bruh_core::Item) -> bool {
        wire::is_final_message(model, item)
    }

    async fn models(&self) -> Vec<String> {
        self.catalog().await.into_iter().map(|m| m.id).collect()
    }

    async fn quota(
        &self,
        refresh: bruh_core::provider::quota::QuotaRefresh,
    ) -> bruh_core::provider::quota::QuotaReport {
        quota::read(self, refresh).await
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .and_then(|m| m.display_name)
            .filter(|name| !name.trim().is_empty())
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        self.catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .map(|m| m.window)
            .filter(|w| *w > 0)
    }

    /// Measured, not documented: OpenAI's API documentation says 50 MB and 500
    /// images, and this backend takes far more. A request carrying 499 MiB of
    /// valid images was answered and one carrying 500 MiB was a Cloudflare
    /// 413; 6500 images in one request were answered, so the count is bounded
    /// only by the context window.
    ///
    /// Measuring it takes valid images: this backend refuses an invalid one
    /// ("The image data you provided does not represent a valid image") before
    /// it checks size or count, so invalid base64 shows no limit at all. A 1x1
    /// PNG padded with a `tEXt` chunk passes validation, weighs what it is
    /// padded to, and costs about 40 tokens.
    ///
    /// Per image: 2048 pixels on a side, the size the service scales a
    /// high-detail image to fit anyway, and the `MAX_DIMENSION` the official
    /// Codex CLI resizes to before upload (`codex-rs/utils/image`). Larger costs
    /// upload, every step, for nothing the model sees. No byte cap: a request
    /// carrying 62 MiB images was answered, and at 500 MiB per request the
    /// window binds long before the bytes do.
    async fn request_limits(&self, _model: &str) -> RequestLimits {
        RequestLimits {
            images: None,
            bytes: Some(500 * 1024 * 1024),
            image_edge: Some(2048),
            image_bytes: None,
        }
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .map(|m| EffortOptions {
                levels: m.efforts,
                default: m.default_effort,
            })
            .unwrap_or_default()
    }

    /// Set when a live load fails, with the status, OpenAI's own message and,
    /// for a refused login, how to sign in again; cleared by a successful load.
    fn catalog_error(&self) -> Option<String> {
        self.catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn ready(&self) -> anyhow::Result<()> {
        let auth = auth::load(&self.auth_path)?;
        let refused = *self
            .refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Compared with what is saved now, not remembered as a flag: a login
        // from anywhere, including the official `codex` CLI, clears it.
        if refused == Some(auth::fingerprint(&auth.access_token)) {
            bail!("codex: OpenAI refused the saved login; run `bruh providers codex/<name> login`");
        }
        Ok(())
    }

    fn supports_json_schema(&self) -> bool {
        true
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        is_retryable_interrupted(error)
    }

    fn retry_at(&self, error: &anyhow::Error) -> Option<tokio::time::Instant> {
        retry_deadline(error).or_else(|| {
            error.chain().find_map(|cause| {
                let advice = match cause.downcast_ref::<codex_api::ApiError>() {
                    Some(codex_api::ApiError::Transport(error)) => error.retry_after(),
                    Some(
                        codex_api::ApiError::Retryable { retry_after, .. }
                        | codex_api::ApiError::ServerOverloaded { retry_after }
                        | codex_api::ApiError::RateLimitExceeded { retry_after, .. },
                    ) => *retry_after,
                    _ => cause
                        .downcast_ref::<codex_client::TransportError>()
                        .and_then(codex_client::TransportError::retry_after),
                };
                advice.map(codex_client::RetryAfter::deadline)
            })
        })
    }

    fn retry_fallback(&self, error: &anyhow::Error) -> Option<&str> {
        (self.client_backend == ClientBackend::Upstream
            && self.transport == TransportMode::Auto
            && self.is_retryable(error)
            && error
                .downcast_ref::<upstream::websocket::SamplingFailure>()
                .is_some())
        .then_some("WebSocket retries exhausted; switching this conversation to HTTP")
    }

    async fn stream_fallback(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        anyhow::ensure!(
            self.client_backend == ClientBackend::Upstream && self.transport == TransportMode::Auto,
            "codex: HTTP retry fallback requires upstream Auto transport"
        );
        let started = Instant::now();
        let body = self.request_body(&req).await?;
        self.websockets
            .prefer_http(req.conversation_id.unwrap_or(&self.session_id));
        self.remember(upstream::http_attempt(self, &req, &body, tx, started).await)
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        anyhow::ensure!(
            !self.routed || self.transport != TransportMode::Websocket,
            "codex: gateway routing supports HTTP only"
        );
        Settings {
            client: self.client_backend,
            transport: self.transport,
            ..Settings::default()
        }
        .validate()?;
        let started = std::time::Instant::now();
        let body = self.request_body(&req).await?;
        let result = match self.client_backend {
            ClientBackend::Native => self.stream_attempt(&req, &body, tx, started).await,
            ClientBackend::Upstream => {
                upstream::stream_attempt(self, &req, &body, tx, started).await
            }
        };
        self.remember(result)
    }
}

impl Codex {
    // Shared by the transport and offline request-capture tests. Building does
    // not load credentials or send a request.
    fn http_request(&self, body: &serde_json::Value, auth: &Auth) -> reqwest::RequestBuilder {
        self.http
            .post(&self.endpoint)
            .bearer_auth(&auth.access_token)
            .header("chatgpt-account-id", &auth.account_id)
            // The backend checks this and refuses an unrecognised value, which
            // is why it names the CLI rather than this harness.
            .header("originator", "codex_cli_rs")
            .header(
                "session-id",
                body["prompt_cache_key"]
                    .as_str()
                    .unwrap_or(&self.session_id),
            )
            .header("Accept", "text/event-stream")
            .json(body)
    }

    async fn stream_attempt(
        &self,
        req: &Request<'_>,
        body: &serde_json::Value,
        tx: &EventTx,
        started: std::time::Instant,
    ) -> Result<Response> {
        let mut auth = auth::auth_or_refresh(&self.auth_path, &self.http).await?;

        let extra = self.extra_headers(req.conversation_id).await?;
        let mut resp = None;
        for attempt in 0..=1 {
            let state = turn_state::for_auth(self, req, &auth, &extra);
            let mut request = self.http_request(body, &auth).headers(extra.map.clone());
            if let Some(value) = turn_state::request_header(state.as_ref()) {
                request = request.header(turn_state::HEADER, value);
            }
            let r = request.send().await.map_err(|error| {
                if error.is_connect() || error.is_timeout() || error.is_request() {
                    anyhow::Error::new(Interrupted::new(
                        "codex: stream interrupted",
                        error.into(),
                        true,
                    ))
                } else {
                    anyhow::Error::new(error).context("codex: request failed")
                }
            })?;

            if r.status() == reqwest::StatusCode::UNAUTHORIZED && self.routed {
                self.gateway_keys.invalidate().await;
            }
            if r.status() == reqwest::StatusCode::UNAUTHORIZED
                && !self.routed
                && attempt == 0
                && let Ok(refreshed) =
                    auth::refresh(&self.auth_path, &self.http, Some(&auth.access_token)).await
            {
                auth = refreshed;
                continue;
            }
            if r.status().is_success() {
                turn_state::capture(state.as_ref(), r.headers());
            }
            resp = Some(r);
            break;
        }

        let mut resp = resp.unwrap();
        extra.redact(resp.headers_mut());
        let status = resp.status();
        let retry_at = status
            .is_server_error()
            .then(|| {
                codex_client::RetryAfter::from_headers(resp.headers())
                    .map(codex_client::RetryAfter::deadline)
            })
            .flatten();
        let mut dump = diagnostics::ResponseDump::new(&resp);
        if !status.is_success() {
            let mut stream = resp.bytes_stream();
            let mut detail = String::new();
            while let Some(part) = stream.next().await {
                match part {
                    Ok(bytes) => dump.record(&bytes),
                    Err(error) => {
                        // A diagnostic-body failure must not hide the HTTP
                        // status's authentication or retry classification.
                        detail = format!("response body read failed: {error}");
                        break;
                    }
                }
            }
            let error = if status == reqwest::StatusCode::UNAUTHORIZED && !self.routed {
                auth::Refused::new(
                    format!(
                        "codex: token refused ({status}); run `bruh providers codex/<name> login` to renew. {detail}"
                    ),
                    &auth.access_token,
                )
                .into()
            } else {
                http_failure(status, &detail)
            };
            let error = match retry_at {
                Some(at) => error.context(RetryDeadline::new("codex", at)),
                None => error,
            };
            return Err(dump.attach(error));
        }

        let acc = wire::Accumulator::new(req.model)
            .with_request_tools(req)
            .since(started);
        let result = read_stream(
            acc,
            resp.bytes_stream()
                .map(|part| part.map_err(Into::into))
                .inspect(|part| {
                    if let Ok(bytes) = part {
                        dump.record(bytes);
                    }
                }),
            tx,
        )
        .await;
        result.map_err(|error| dump.attach(error))
    }
}

fn http_failure(status: reqwest::StatusCode, detail: &str) -> anyhow::Error {
    let error = if detail.is_empty() {
        anyhow::anyhow!("codex: {status}")
    } else {
        anyhow::anyhow!("codex: {status}: {detail}")
    };
    // Match the official Codex HTTP transport's retry_5xx=true,
    // retry_429=false classification. Core owns the only retry loop.
    if status.is_server_error() {
        Interrupted::new("codex: stream interrupted", error, true).into()
    } else {
        error
    }
}

async fn read_stream(
    mut acc: wire::Accumulator,
    stream: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Send,
    tx: &EventTx,
) -> Result<Response> {
    futures_util::pin_mut!(stream);
    let mut parser = sse::Parser::new().with_label("codex");
    let mut interrupted = None;
    loop {
        let chunk = match tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next()).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                interrupted = Some(anyhow::anyhow!(
                    "no response data for {} seconds",
                    READ_IDLE_TIMEOUT.as_secs()
                ));
                break;
            }
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                interrupted = Some(error);
                break;
            }
        };
        if parser.push_until(&chunk, |payload| {
            accept_payload(&mut acc, &payload, tx)?;
            Ok(acc.is_complete())
        })? {
            // Completion is authoritative, including before malformed trailing
            // bytes in this chunk or a later HTTP read failure.
            return acc.finish();
        }
    }
    let final_payloads = match parser.finish() {
        Ok(payloads) => payloads,
        Err(error)
            if error
                .downcast_ref::<std::str::Utf8Error>()
                .is_some_and(|error| error.error_len().is_none()) =>
        {
            // EOF inside a multibyte character is truncated framing, not a
            // complete malformed UTF-8 event. Core owns recovery decisions.
            interrupted.get_or_insert(error);
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    for payload in final_payloads {
        match serde_json::from_str::<serde_json::Value>(&payload) {
            Ok(value) => acc.event(&value, tx)?,
            Err(error) if error.is_eof() => {
                interrupted.get_or_insert_with(|| error.into());
                break;
            }
            Err(_) => {
                accept_payload(&mut acc, &payload, tx)?;
            }
        }
        if acc.is_complete() {
            return acc.finish();
        }
    }
    let cause = interrupted
        .unwrap_or_else(|| anyhow::anyhow!("response stream ended before response.completed"));
    Err(Interrupted::new("codex: stream interrupted", cause, true).into())
}

fn accept_payload(acc: &mut wire::Accumulator, payload: &str, tx: &EventTx) -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(payload).with_context(|| {
        let preview: String = payload.chars().take(240).collect();
        format!("codex: malformed SSE data: {preview}")
    })?;
    acc.event(&value, tx)
}

/// The version this backend is asked to serve a catalog for.
///
/// The endpoint rejects the request without SemVer and uses it as a minimum
/// client-version gate. Ask for every model rather than making this catalog
/// stale whenever the separately released Codex CLI advances.
const CLIENT_VERSION: &str = "999.0.0";
const CATALOG_CACHE_MAX_AGE: Duration = Duration::from_secs(60 * 60);

fn project_catalog(body: CatalogBody) -> Vec<ModelEntry> {
    body.models
        .into_iter()
        // Internal entries the picker has no business offering.
        .filter(|model| !model.slug.starts_with("codex-") && model.slug != "gpt-reserve")
        .map(|model| ModelEntry {
            id: model.slug,
            display_name: model.display_name,
            window: model.context_window,
            catalog_effort_count: model.supported_reasoning_levels.as_ref().map(Vec::len),
            efforts: model
                .supported_reasoning_levels
                .unwrap_or_default()
                .into_iter()
                .map(|level| level.effort)
                .filter(|effort| REASONING_EFFORTS.contains(&effort.as_str()))
                .collect(),
            default_effort: model
                .default_reasoning_level
                .filter(|effort| REASONING_EFFORTS.contains(&effort.as_str())),
            supports_reasoning_summary: model.supports_reasoning_summary_parameter,
        })
        .collect()
}

impl Codex {
    /// Models this account can use, fetched from the API and remembered for at
    /// most one hour. The picker asks every time it opens. Never borrow the
    /// CLI's disk cache: its client-version gate can hide models ours offers.
    async fn catalog(&self) -> Vec<ModelEntry> {
        let mut cached = self.models.lock().await;
        if let Some(state) = cached.as_ref()
            && state.fetched_at.elapsed() < CATALOG_CACHE_MAX_AGE
        {
            return state.entries.clone();
        }
        let models = match self.remember(self.fetch_catalog().await) {
            Ok(models) => models,
            Err(error) => {
                // A failed live catalog must not become a made-up menu. Do not
                // cache the failure, so reopening retries after credentials are
                // refreshed; say why instead.
                self.remember_catalog_error(Some(format!("{error:#}")));
                return Vec::new();
            }
        };
        self.remember_catalog_error(None);
        *cached = Some(CatalogState {
            entries: models.clone(),
            fetched_at: Instant::now(),
        });
        models
    }

    async fn fetch_catalog(&self) -> Result<Vec<ModelEntry>> {
        let mut auth = auth::auth_or_refresh(&self.auth_path, &self.http).await?;
        let extra = self.extra_headers(None).await?;
        let url = format!("{}?client_version={CLIENT_VERSION}", self.models_endpoint);
        let mut resp = None;
        for attempt in 0..=1 {
            let r = self
                .http
                .get(&url)
                .headers(extra.map.clone())
                .bearer_auth(&auth.access_token)
                .header("chatgpt-account-id", &auth.account_id)
                .header("originator", "codex_cli_rs")
                .send()
                .await
                .context("codex: catalog request failed")?;

            if r.status() == reqwest::StatusCode::UNAUTHORIZED && self.routed {
                self.gateway_keys.invalidate().await;
            }
            if r.status() == reqwest::StatusCode::UNAUTHORIZED
                && !self.routed
                && attempt == 0
                && let Ok(refreshed) =
                    auth::refresh(&self.auth_path, &self.http, Some(&auth.access_token)).await
            {
                auth = refreshed;
                continue;
            }
            let status = r.status();
            if !status.is_success() {
                let mut r = r;
                let mut body = Vec::new();
                while body.len() < MAX_CATALOG_ERROR_BODY
                    && let Ok(Some(chunk)) = r.chunk().await
                {
                    let room = MAX_CATALOG_ERROR_BODY - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                let mut message = format!("codex: model catalog returned {status}");
                // A gateway might echo its own key as well as the login's token.
                let mut secrets = vec![auth.access_token.as_str()];
                secrets.extend(extra.secrets());
                let detail = bruh_core::provider::error_body_message(&body, &secrets);
                if !detail.is_empty() {
                    message.push_str(": ");
                    message.push_str(&detail);
                }
                if status == reqwest::StatusCode::UNAUTHORIZED && !self.routed {
                    message.push_str("; run `bruh providers codex/<name> login` to sign in again");
                    return Err(auth::Refused::new(message, &auth.access_token).into());
                }
                bail!(message);
            }
            resp = Some(r);
            break;
        }

        let body: CatalogBody = resp
            .unwrap()
            .json()
            .await
            .context("codex: invalid model catalog")?;
        let models = project_catalog(body);

        if models.is_empty() {
            anyhow::bail!("codex: the catalog listed no usable models");
        }
        Ok(models)
    }
}

/// How much of a catalog error body is read.
const MAX_CATALOG_ERROR_BODY: usize = 64 * 1024;

#[cfg(test)]
mod transport_tests {
    use super::*;
    use std::path::Path;

    const CLI_CACHE_FILE: &str = "models_cache.json";

    fn catalog_body() -> serde_json::Value {
        serde_json::json!({
            "models": [
                {
                    "slug": "gpt-reserve",
                    "context_window": 1,
                    "supported_reasoning_levels": []
                },
                {
                    "slug": "codex-auto-review",
                    "context_window": 2,
                    "supported_reasoning_levels": []
                },
                {
                    "slug": "gpt-test",
                    "context_window": 272_000,
                    "supported_reasoning_levels": [
                        { "effort": "low" },
                        { "effort": "high" }
                    ],
                    "default_reasoning_level": "high"
                }
            ]
        })
    }

    #[tokio::test]
    async fn catalog_display_names_preserve_labels_and_require_exact_ids() {
        let dir = tempfile::TempDir::new().unwrap();
        let codex = Codex::new().with_auth_path(dir.path().join("missing-auth.json"));
        codex.models.lock().await.replace(CatalogState {
            entries: project_catalog(
                serde_json::from_value(serde_json::json!({
                    "models": [
                        { "slug": "gpt-label", "display_name": "  GPT Label (High)  " },
                        { "slug": "gpt-missing" },
                        { "slug": "gpt-null", "display_name": null },
                        { "slug": "gpt-empty", "display_name": "" },
                        { "slug": "gpt-blank", "display_name": " \t\n " }
                    ]
                }))
                .unwrap(),
            ),
            fetched_at: Instant::now(),
        });

        assert_eq!(
            codex.models().await,
            [
                "gpt-label",
                "gpt-missing",
                "gpt-null",
                "gpt-empty",
                "gpt-blank"
            ]
        );
        assert_eq!(
            codex.model_display_name("gpt-label").await.as_deref(),
            Some("  GPT Label (High)  ")
        );
        for id in [
            "gpt-missing",
            "gpt-null",
            "gpt-empty",
            "gpt-blank",
            "gpt-label-high",
            "GPT-LABEL",
            "unknown",
        ] {
            assert_eq!(codex.model_display_name(id).await, None, "{id}");
        }
    }

    #[tokio::test]
    async fn malformed_display_names_do_not_discard_model_ids_or_capabilities() {
        let dir = tempfile::TempDir::new().unwrap();
        for value in [
            serde_json::json!(42),
            serde_json::json!(true),
            serde_json::json!({ "name": "Not a display string" }),
            serde_json::json!(["Not a display string"]),
        ] {
            let mut body = catalog_body();
            body["models"][2]["display_name"] = value;
            let codex = Codex::new().with_auth_path(dir.path().join("missing-auth.json"));
            codex.models.lock().await.replace(CatalogState {
                entries: project_catalog(serde_json::from_value(body).unwrap()),
                fetched_at: Instant::now(),
            });

            assert_eq!(codex.models().await, ["gpt-test"]);
            assert_eq!(codex.model_display_name("gpt-test").await, None);
            assert_eq!(codex.context_window("gpt-test").await, Some(272_000));
            assert_eq!(
                codex.effort_options("gpt-test").await,
                EffortOptions {
                    levels: ["low", "high"].map(String::from).to_vec(),
                    default: Some("high".into()),
                }
            );
        }
    }

    #[tokio::test]
    async fn catalog_efforts_must_also_be_supported_by_the_responses_endpoint() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "valid");
        let (endpoint, _) = catalog_endpoint(vec![
            serde_json::from_str(include_str!("../tests/fixtures/catalog.json")).unwrap(),
        ])
        .await;
        let mut codex = Codex::new().with_auth_path(auth_path);
        codex.models_endpoint = endpoint;

        assert_eq!(codex.models().await, ["gpt-5.6-sol"]);
        assert_eq!(
            codex.effort_options("gpt-5.6-sol").await,
            EffortOptions {
                levels: ["low", "medium", "high", "xhigh", "max"]
                    .map(String::from)
                    .to_vec(),
                default: Some("low".into()),
            }
        );
    }

    #[test]
    fn unsupported_catalog_defaults_are_not_used() {
        let mut body = catalog_body();
        body["models"][2]["default_reasoning_level"] = "ultra".into();
        let models = project_catalog(serde_json::from_value(body).unwrap());

        assert_eq!(models[0].efforts, ["low", "high"]);
        assert_eq!(models[0].default_effort, None);
    }

    #[test]
    fn projection_keeps_all_wire_levels_without_inventing_or_aliasing_any() {
        let mut body = catalog_body();
        body["models"][2]["supported_reasoning_levels"] = serde_json::json!([
            { "effort": "none" },
            { "effort": "minimal" },
            { "effort": "low" },
            { "effort": "medium" },
            { "effort": "high" },
            { "effort": "xhigh" },
            { "effort": "max" },
            { "effort": "ultra" },
            { "effort": "future" },
            { "effort": "" }
        ]);
        let models = project_catalog(serde_json::from_value(body).unwrap());
        assert_eq!(
            models[0].efforts,
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[tokio::test]
    async fn supported_explicit_efforts_reach_the_wire_unchanged() {
        let dir = tempfile::TempDir::new().unwrap();
        let codex = Codex::new()
            .with_auth_path(dir.path().join("missing-auth.json"))
            .with_reasoning_effort("ultra");
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            let body = codex
                .request_body(&Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: DEFAULT_MODEL,
                    effort: Some(effort),
                    system: "",
                    items: &[],
                    tools: &[],
                })
                .await
                .unwrap();
            assert_eq!(body["reasoning"]["effort"], effort);
        }
    }

    #[tokio::test]
    async fn defaults_and_configured_fallbacks_cannot_send_unsupported_efforts() {
        let dir = tempfile::TempDir::new().unwrap();
        let req = Request {
            conversation_id: None,
            output: Default::default(),
            model: "gpt-test",
            effort: None,
            system: "",
            items: &[],
            tools: &[],
        };
        for default in ["high", "ultra"] {
            let mut body = catalog_body();
            body["models"][2]["default_reasoning_level"] = default.into();
            for fallback in ["medium", "ultra"] {
                let auth_path = dir.path().join("auth.json");
                save_login(&auth_path, "valid");
                let (endpoint, _) = catalog_endpoint(vec![body.clone()]).await;
                let mut codex = Codex::new()
                    .with_auth_path(auth_path)
                    .with_reasoning_effort(fallback);
                codex.models_endpoint = endpoint;
                let result = codex.request_body(&req).await;
                if default == "high" {
                    assert_eq!(result.unwrap()["reasoning"]["effort"], "high");
                } else if fallback == "medium" {
                    assert_eq!(result.unwrap()["reasoning"]["effort"], "low");
                } else {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("unsupported reasoning effort `ultra`")
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn model_catalog_controls_supported_effort_and_summary_request_fields() {
        let dir = tempfile::TempDir::new().unwrap();
        for (levels, default, summary, selected, expected) in [
            (
                Some(serde_json::json!([{"effort":"low"},{"effort":"high"}])),
                Some("high"),
                Some(false),
                Some("max"),
                Some("high"),
            ),
            (
                Some(serde_json::json!([{"effort":"low"},{"effort":"high"}])),
                None,
                None,
                Some("max"),
                Some("low"),
            ),
            (
                Some(serde_json::json!([{"effort":"low"},{"effort":"high"}])),
                Some("high"),
                Some(true),
                Some("low"),
                Some("low"),
            ),
            (
                Some(serde_json::json!([])),
                None,
                Some(false),
                Some("medium"),
                None,
            ),
            (None, None, None, Some("max"), Some("max")),
            (None, None, None, None, Some("medium")),
        ] {
            let codex = Codex::new().with_auth_path(dir.path().join("no-auth.json"));
            let mut model = serde_json::json!({"slug":"gpt-test","context_window":272000});
            if let Some(levels) = levels {
                model["supported_reasoning_levels"] = levels;
            }
            if let Some(default) = default {
                model["default_reasoning_level"] = default.into();
            }
            if let Some(summary) = summary {
                model["supports_reasoning_summary_parameter"] = summary.into();
            }
            codex.models.lock().await.replace(CatalogState {
                entries: project_catalog(
                    serde_json::from_value(serde_json::json!({"models":[model]})).unwrap(),
                ),
                fetched_at: Instant::now(),
            });
            let body = codex
                .request_body(&Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: "gpt-test",
                    effort: selected,
                    system: "",
                    items: &[],
                    tools: &[],
                })
                .await
                .unwrap();
            assert_eq!(
                body["reasoning"]
                    .get("effort")
                    .and_then(serde_json::Value::as_str),
                expected
            );
            assert_eq!(
                body["reasoning"]
                    .get("summary")
                    .and_then(serde_json::Value::as_str),
                if summary == Some(false) {
                    None
                } else {
                    Some("auto")
                }
            );
        }
    }

    #[tokio::test]
    async fn unsupported_only_catalog_efforts_cannot_invent_a_fallback() {
        let dir = tempfile::TempDir::new().unwrap();
        let codex = Codex::new().with_auth_path(dir.path().join("no-auth.json"));
        let mut body = catalog_body();
        body["models"][2]["supported_reasoning_levels"] = serde_json::json!([{"effort":"ultra"}]);
        body["models"][2]["default_reasoning_level"] = "ultra".into();
        codex.models.lock().await.replace(CatalogState {
            entries: project_catalog(serde_json::from_value(body).unwrap()),
            fetched_at: Instant::now(),
        });
        let error = codex
            .request_body(&Request {
                conversation_id: None,
                output: Default::default(),
                model: "gpt-test",
                effort: Some("medium"),
                system: "",
                items: &[],
                tools: &[],
            })
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("advertises no supported wire reasoning efforts")
        );
    }

    #[tokio::test]
    async fn unsupported_explicit_effort_is_rejected_before_auth_or_network() {
        let dir = tempfile::TempDir::new().unwrap();
        let codex = Codex::new().with_auth_path(dir.path().join("missing-auth.json"));
        let (tx, _rx) = bruh_core::event::channel();
        let result = codex
            .stream(
                Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: DEFAULT_MODEL,
                    effort: Some("ultra"),
                    system: "",
                    items: &[],
                    tools: &[],
                },
                &tx,
            )
            .await;
        let error = result
            .err()
            .expect("unsupported effort must fail")
            .to_string();
        assert!(
            error.contains("unsupported reasoning effort `ultra`"),
            "{error}"
        );
        assert!(
            error.contains("none, minimal, low, medium, high, xhigh, max"),
            "{error}"
        );
    }

    /// Each request consumes the next catalog; unexpected requests fail.
    async fn catalog_endpoint(
        bodies: Vec<serde_json::Value>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::{Arc, atomic::AtomicUsize};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/models", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        tokio::spawn(async move {
            let mut bodies = bodies.into_iter();
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0_u8; 65536];
                let mut read = 0;
                while !request[..read].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let n = stream.read(&mut request[read..]).await.unwrap();
                    assert!(n > 0, "catalog request headers must fit and be complete");
                    read += n;
                }
                assert!(
                    String::from_utf8_lossy(&request[..read])
                        .starts_with("GET /models?client_version=999.0.0 HTTP/1.1\r\n"),
                    "catalog requests must bypass the CLI's minimum-version gate"
                );
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body) = match bodies.next() {
                    Some(body) => (200, body.to_string()),
                    None => (500, "unexpected catalog request".into()),
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, requests)
    }

    /// A revoked login reads as a revoked login, not as a model without
    /// efforts: the status, OpenAI's own message and how to sign in again.
    #[tokio::test]
    async fn a_refused_catalog_reports_why_until_a_load_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/models", listener.local_addr().unwrap());
        let catalog = catalog_body().to_string();
        tokio::spawn(async move {
            for (status, body) in [
                (
                    "401 Unauthorized",
                    include_str!("../tests/fixtures/catalog_401.json").to_string(),
                ),
                ("200 OK", catalog),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 65536];
                let _ = stream.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "revoked");
        let mut codex = Codex::new().with_auth_path(&auth_path);
        codex.models_endpoint = url;

        assert_eq!(codex.catalog_error(), None);
        assert!(codex.effort_options("gpt-new").await.levels.is_empty());
        assert_eq!(
            codex.catalog_error().as_deref(),
            Some(
                "codex: model catalog returned 401 Unauthorized: Your authentication token has \
                 been invalidated. Please try signing in again.; run `bruh providers \
                 codex/<name> login` to sign in again"
            )
        );
        assert!(codex.ready().is_err());

        save_login(&auth_path, "renewed");
        assert!(!codex.models().await.is_empty());
        assert_eq!(codex.catalog_error(), None);
    }

    #[tokio::test]
    async fn the_cli_cache_never_seeds_or_replaces_bruhs_api_catalog() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "valid");
        let cache_path = dir.path().join(CLI_CACHE_FILE);
        let old = serde_json::to_vec(&catalog_body()).unwrap();
        std::fs::write(&cache_path, &old).unwrap();
        let mut live = catalog_body();
        live["models"][2]["slug"] = "gpt-new".into();
        let mut newer = live.clone();
        newer["models"][2]["slug"] = "gpt-newer".into();
        let (endpoint, requests) = catalog_endpoint(vec![live, newer.clone(), newer]).await;
        let mut codex = Codex::new().with_auth_path(&auth_path);
        codex.models_endpoint = endpoint.clone();

        // A fresh vendor cache is not authoritative, even at startup.
        assert_eq!(codex.models().await, ["gpt-new"]);
        assert_eq!(std::fs::read(&cache_path).unwrap(), old);
        // A CLI refresh must not replace the fuller live list mid-session.
        let mut vendor = catalog_body();
        vendor["client_version"] = "0.155.1".into();
        let rewritten = serde_json::to_vec(&vendor).unwrap();
        std::fs::write(&cache_path, &rewritten).unwrap();
        assert_eq!(codex.models().await, ["gpt-new"]);
        assert_eq!(codex.context_window("gpt-new").await, Some(272_000));
        assert_eq!(
            codex.effort_options("gpt-new").await.default.as_deref(),
            Some("high")
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Expiry still fetches the API, despite the fresh CLI cache.
        codex.models.lock().await.as_mut().unwrap().fetched_at =
            Instant::now() - Duration::from_secs(60 * 60);
        assert_eq!(codex.models().await, ["gpt-newer"]);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A new provider instance must also fetch its own catalog.
        let mut restarted = Codex::new().with_auth_path(auth_path);
        restarted.models_endpoint = endpoint;
        assert_eq!(restarted.models().await, ["gpt-newer"]);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(std::fs::read(cache_path).unwrap(), rewritten);
    }

    #[tokio::test]
    async fn a_live_catalog_refreshes_after_one_hour() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "valid");
        let mut replacement = catalog_body();
        replacement["models"][2]["slug"] = "gpt-new".into();
        let (endpoint, requests) = catalog_endpoint(vec![catalog_body(), replacement]).await;
        let mut codex = Codex::new().with_auth_path(auth_path);
        codex.models_endpoint = endpoint;

        let (models, window, efforts) = tokio::join!(
            codex.models(),
            codex.context_window("gpt-test"),
            codex.effort_options("gpt-test")
        );
        assert_eq!(models, ["gpt-test"]);
        assert_eq!(window, Some(272_000));
        assert_eq!(efforts.default.as_deref(), Some("high"));
        assert_eq!(codex.models().await, ["gpt-test"]);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        codex.models.lock().await.as_mut().unwrap().fetched_at =
            Instant::now() - Duration::from_secs(60 * 60);

        assert_eq!(codex.models().await, ["gpt-new"]);
        assert_eq!(codex.models().await, ["gpt-new"]);
        assert_eq!(codex.context_window("gpt-new").await, Some(272_000));
        assert_eq!(
            codex.effort_options("gpt-new").await.default.as_deref(),
            Some("high")
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(!dir.path().join(CLI_CACHE_FILE).exists());
    }

    #[tokio::test]
    async fn a_failed_catalog_refresh_is_retried_on_the_next_lookup() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "valid");
        let mut codex = Codex::new().with_auth_path(auth_path);
        codex.models_endpoint = answering(503).await;
        codex.models.lock().await.replace(CatalogState {
            entries: project_catalog(serde_json::from_value(catalog_body()).unwrap()),
            fetched_at: Instant::now() - Duration::from_secs(60 * 60),
        });

        assert!(codex.models().await.is_empty());
        codex.ready().unwrap();
        let (endpoint, requests) = catalog_endpoint(vec![catalog_body()]).await;
        codex.models_endpoint = endpoint;
        assert_eq!(codex.models().await, ["gpt-test"]);
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A loopback endpoint answering every request with `status`.
    async fn answering(status: u16) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/responses", listener.local_addr().unwrap());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0_u8; 65536];
                let _ = stream.read(&mut request).await;
                let body = r#"{"error":{"code":"token_revoked"}}"#;
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        url
    }

    fn save_login(path: &Path, access_token: &str) {
        // No refresh token: a refusal must not reach the real OAuth endpoint.
        std::fs::write(
            path,
            serde_json::json!({
                "tokens": { "access_token": access_token, "account_id": "account" }
            })
            .to_string(),
        )
        .unwrap();
    }

    async fn send(codex: &Codex) -> Result<Response> {
        // This helper tests response transport/auth, not live catalog discovery.
        codex.models.lock().await.replace(CatalogState {
            entries: project_catalog(serde_json::from_value(catalog_body()).unwrap()),
            fetched_at: Instant::now(),
        });
        let (tx, _rx) = bruh_core::event::channel();
        codex
            .stream(
                Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: "gpt-test",
                    effort: Some("low"),
                    system: "",
                    items: &[],
                    tools: &[],
                },
                &tx,
            )
            .await
    }

    #[tokio::test]
    async fn a_refused_login_stays_unready_until_a_new_login_is_saved() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "revoked");
        let mut codex = Codex::new()
            .with_auth_path(&auth_path)
            .with_endpoint(answering(401).await);
        codex.models_endpoint = "http://127.0.0.1:1/must-not-be-called".into();
        codex.ready().unwrap();

        let error = send(&codex).await.err().expect("401 must fail");
        assert!(format!("{error:#}").contains("token refused"), "{error:#}");
        assert!(!codex.is_retryable(&error));
        let unready = codex.ready().unwrap_err().to_string();
        assert!(
            unready.contains("bruh providers codex/<name> login"),
            "{unready}"
        );

        // Any new login clears it, whoever wrote it.
        save_login(&auth_path, "fresh");
        codex.ready().unwrap();
    }

    #[tokio::test]
    async fn a_failing_service_is_not_a_refused_login() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "valid");
        let mut codex = Codex::new()
            .with_auth_path(&auth_path)
            .with_endpoint(answering(503).await);
        codex.models_endpoint = "http://127.0.0.1:1/must-not-be-called".into();

        assert!(send(&codex).await.is_err());
        codex.ready().unwrap();
    }

    #[tokio::test]
    async fn a_refused_catalog_request_also_asks_for_login() {
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "revoked");
        let mut codex = Codex::new().with_auth_path(&auth_path);
        codex.models_endpoint = answering(401).await;

        assert!(codex.models().await.is_empty());
        assert!(codex.ready().is_err());
    }

    // Omitting the terminating HTTP chunk distinguishes protocol completion
    // from a clean body shutdown. No live service is contacted.
    async fn diagnostic_endpoint(
        status: u16,
        body: Vec<u8>,
        hold_open: bool,
        finish_body: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/responses", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            let header_end = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap()
                + 4;
            let content_length: usize = std::str::from_utf8(&request[..header_end])
                .unwrap()
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|length| length.trim().parse().unwrap())
                })
                .unwrap();
            while request.len() < header_end + content_length {
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            stream.write_all(format!("HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nX-Request-Id: request-diagnostic\r\nSet-Cookie: session=response-secret\r\n\r\n").as_bytes()).await.unwrap();
            stream
                .write_all(format!("{:x}\r\n", body.len()).as_bytes())
                .await
                .unwrap();
            stream.write_all(&body).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
            if finish_body {
                stream.write_all(b"0\r\n\r\n").await.unwrap();
            }
            if hold_open {
                std::future::pending::<()>().await;
            }
        });
        (url, task)
    }

    #[tokio::test]
    async fn empty_output_diagnostics_include_the_entire_received_http_response() {
        let source = include_str!("../tests/fixtures/text_reasoning.sse").replace("seventeen", "");
        let body = format!(": keepalive\nevent: ignored\nid: wire-123\n\n{source}");
        let (endpoint, server) =
            diagnostic_endpoint(200, body.as_bytes().to_vec(), true, false).await;
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "request-secret");
        let codex = Codex::new()
            .with_auth_path(&auth_path)
            .with_endpoint(endpoint);
        let error = tokio::time::timeout(Duration::from_secs(2), send(&codex))
            .await
            .expect("diagnostics must not drain the HTTP body")
            .err()
            .expect("empty output must fail");
        server.abort();
        let diagnostic = bruh_core::diagnostics::diagnostic_error(&error);
        assert!(bruh_core::diagnostics::model_error(&error).contains("terminal response"));
        assert!(
            diagnostic.contains("completed without usable output"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("HTTP/1.1 200 OK"), "{diagnostic}");
        assert!(
            diagnostic.contains("x-request-id: request-diagnostic"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("set-cookie: <redacted>"),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains("response-secret"), "{diagnostic}");
        assert!(!diagnostic.contains("request-secret"), "{diagnostic}");
        assert!(body.len() > 600);
        assert!(
            diagnostic.contains(&body),
            "received SSE body was truncated or normalized"
        );
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .unwrap();
        assert_eq!(failure.usage().input, 31);
        assert_eq!(failure.usage().output, 6);
        assert!(failure.ttft().is_some());
        assert!(!codex.is_retryable(&error));
    }

    #[tokio::test]
    async fn interrupted_http_response_dumps_preserve_the_received_prefix_and_retry_guard() {
        let body = b": keepalive\r\ndata: {\"type\":\"response.created\"}\r\n\r\n: \x1b]52;c;unsafe\x07\r\n";
        let (endpoint, server) = diagnostic_endpoint(200, body.to_vec(), false, false).await;
        let dir = tempfile::TempDir::new().unwrap();
        let auth_path = dir.path().join("auth.json");
        save_login(&auth_path, "request-secret");
        let codex = Codex::new()
            .with_auth_path(&auth_path)
            .with_endpoint(endpoint);
        let mut error = send(&codex)
            .await
            .err()
            .expect("truncated HTTP body must fail");
        server.await.unwrap();
        let diagnostic = bruh_core::diagnostics::diagnostic_error(&error);
        assert!(
            diagnostic.starts_with("codex: stream interrupted"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("HTTP/1.1 200 OK"), "{diagnostic}");
        assert!(
            diagnostic.contains("data: {\"type\":\"response.created\"}\\r\n"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("\\u{1b}]52;c;unsafe\\u{7}"),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains('\u{1b}'), "{diagnostic}");
        assert!(codex.is_retryable(&error));
        assert!(error.downcast_mut::<Interrupted>().unwrap().retryable);
    }

    #[tokio::test]
    async fn http_error_diagnostics_keep_full_bodies_and_typed_classification() {
        for status in [401, 408, 429, 501, 507, 599] {
            let body = format!("error-start\n{}\nerror-end", "detail ".repeat(1000));
            let (endpoint, server) =
                diagnostic_endpoint(status, body.as_bytes().to_vec(), false, true).await;
            let dir = tempfile::TempDir::new().unwrap();
            let auth_path = dir.path().join("auth.json");
            save_login(&auth_path, "request-secret");
            let codex = Codex::new()
                .with_auth_path(&auth_path)
                .with_endpoint(endpoint);
            let error = send(&codex).await.err().expect("HTTP error must fail");
            server.await.unwrap();
            let diagnostic = bruh_core::diagnostics::diagnostic_error(&error);
            assert!(
                diagnostic.contains(&format!("HTTP/1.1 {status}")),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("x-request-id: request-diagnostic"),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("set-cookie: <redacted>"),
                "{diagnostic}"
            );
            assert!(!diagnostic.contains("response-secret"), "{diagnostic}");
            assert!(!diagnostic.contains("request-secret"), "{diagnostic}");
            assert_eq!(
                diagnostic.matches(&body).count(),
                1,
                "full body must appear once"
            );
            assert_eq!(codex.is_retryable(&error), status >= 500);
            if status == 401 {
                assert!(error.downcast_ref::<auth::Refused>().is_some());
                assert!(codex.ready().is_err());
            } else {
                codex.ready().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn truncated_http_error_bodies_preserve_status_and_received_prefix() {
        for status in [401, 429, 507] {
            let body = "partial-error-detail";
            let (endpoint, server) =
                diagnostic_endpoint(status, body.as_bytes().to_vec(), false, false).await;
            let dir = tempfile::TempDir::new().unwrap();
            let auth_path = dir.path().join("auth.json");
            save_login(&auth_path, "request-secret");
            let codex = Codex::new()
                .with_auth_path(&auth_path)
                .with_endpoint(endpoint);
            let error = send(&codex).await.err().expect("HTTP error must fail");
            server.await.unwrap();
            let diagnostic = bruh_core::diagnostics::diagnostic_error(&error);
            assert!(
                diagnostic.contains(&format!("HTTP/1.1 {status}")),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("response body read failed"),
                "{diagnostic}"
            );
            assert_eq!(
                diagnostic.matches(body).count(),
                1,
                "received prefix was lost"
            );
            assert_eq!(codex.is_retryable(&error), status == 507);
            if status == 401 {
                assert!(error.downcast_ref::<auth::Refused>().is_some());
                assert!(codex.ready().is_err());
            } else {
                codex.ready().unwrap();
            }
        }
    }

    #[test]
    fn malformed_sse_is_an_error_not_a_dropped_event() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = wire::Accumulator::new(DEFAULT_MODEL);

        let error = accept_payload(&mut acc, r#"{"type":"response.completed"#, &tx).unwrap_err();

        assert!(
            format!("{error:#}").contains("malformed SSE data"),
            "{error:#}"
        );
    }

    #[test]
    fn retry_classification_searches_the_error_chain() {
        #[derive(Debug)]
        struct SourceWrapper(Box<dyn std::error::Error + Send + Sync>);

        impl std::fmt::Display for SourceWrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("wrapped")
            }
        }

        impl std::error::Error for SourceWrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(self.0.as_ref())
            }
        }

        let codex = Codex::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(7);

        let wrapped_retryable = anyhow::Error::new(SourceWrapper(Box::new(Interrupted::new(
            "codex: stream interrupted",
            anyhow::anyhow!("eof"),
            true,
        ))));
        assert!(codex.is_retryable(&wrapped_retryable));

        let wrapped_non_retryable = anyhow::Error::new(SourceWrapper(Box::new(Interrupted::new(
            "codex: stream interrupted",
            anyhow::anyhow!("bad request"),
            false,
        ))));
        assert!(!codex.is_retryable(&wrapped_non_retryable));

        let wrapped_deadline = anyhow::Error::new(SourceWrapper(Box::new(RetryDeadline::new(
            "codex", deadline,
        ))));
        assert_eq!(codex.retry_at(&wrapped_deadline), Some(deadline));
    }
}

#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod stream_tests;
