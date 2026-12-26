//! Anthropic provider for the Messages API, authenticated with an API key.
//!
//! The key comes from the instance settings or `ANTHROPIC_API_KEY`; requests
//! go to `{base_url}/v1/messages` with `x-api-key` and `anthropic-version`.

#[cfg(test)]
mod settings_tests;
mod transport;
pub mod wire;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::headers::HeaderTemplates;
use bruh_core::provider::{EffortOptions, Provider, Request, RequestLimits, Response, sse};
use futures_util::StreamExt;

/// The provider type, as configured under `providers:` and shown to users.
pub const NAME: &str = "anthropic";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-6";
/// The Messages API version this crate speaks.
const API_VERSION: &str = "2023-06-01";
/// Lets thinking continue between tool calls on models where it is not yet
/// the default.
const BETAS: &str = "interleaved-thinking-2025-05-14";
/// Sent beside `BETAS` with one-hour cache breakpoints.
const EXTENDED_CACHE_TTL: &str = "extended-cache-ttl-2025-04-11";
const USER_AGENT: &str = concat!("bruh/", env!("CARGO_PKG_VERSION"));
/// The output ceiling for a model the catalog names none for.
const FALLBACK_MAX_TOKENS: u64 = 32_000;
/// A catalog copy older than this is not used; startup fetches live instead.
const CATALOG_CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const CATALOG_CACHE_MAX_BYTES: u64 = 1024 * 1024;

/// Construction settings for one Anthropic provider instance.
///
/// Omitted fields keep [`Anthropic::new`]'s environment-backed defaults.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// An Anthropic API key. Without one, `ANTHROPIC_API_KEY` is used.
    pub api_key: Option<String>,
    /// An absolute HTTP(S) API origin, such as a gateway in front of the
    /// Anthropic API. Without one, `ANTHROPIC_BASE_URL` or
    /// [`DEFAULT_BASE_URL`].
    pub base_url: Option<String>,
    /// The default model for this instance.
    pub model: Option<String>,
    /// Headers sent on every messages request. A value may use
    /// `{conversation_id}`; see [`HeaderTemplates`].
    pub extra_headers: std::collections::BTreeMap<String, String>,
    /// Lifetime of every cache breakpoint. `None` keeps Anthropic's five minutes.
    pub cache_ttl: Option<CacheTtl>,
}

/// Anthropic prompt cache lifetime. A one-hour write bills at twice base
/// input, a five-minute one at 1.25 times; reads cost the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl CacheTtl {
    fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }
}

pub struct Anthropic {
    http: reqwest::Client,
    endpoint: String,
    api_key: Option<String>,
    default_model: String,
    extra_headers: HeaderTemplates,
    /// How to ask for thinking. One field, because the two modes exclude each
    /// other: naming an effort *is* choosing a budget, and a separate flag
    /// beside it would leave one of the two silently dead.
    thinking: Mode,
    /// A pinned output ceiling. `None` sends each model the one its catalog
    /// entry advertises.
    max_tokens: Option<u64>,
    /// Where the model catalog lives.
    models_endpoint: String,
    /// The catalog, once fetched: model id and how much context it takes.
    /// Shared with the background refresh that follows a cached start.
    models: Arc<tokio::sync::Mutex<Option<Vec<ModelEntry>>>>,
    /// Bruh's own copy of the last live catalog, so startup does not wait on
    /// a network round trip before the first frame. `None` disables it.
    catalog_cache: Option<PathBuf>,
    /// At most one background refresh per process.
    refreshing: Arc<AtomicBool>,
    /// Why the last live load failed; see [`Provider::catalog_error`].
    catalog_error: std::sync::Mutex<Option<String>>,
    cache_ttl: Option<CacheTtl>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct ModelEntry {
    id: String,
    #[serde(default, deserialize_with = "deserialize_display_name")]
    display_name: Option<String>,
    window: u64,
    efforts: Vec<String>,
    /// `capabilities.structured_outputs.supported`; `None` when the catalog
    /// does not say, which is left to the endpoint to decide.
    #[serde(default)]
    structured_outputs: Option<bool>,
    /// `max_tokens`: the most one reply may carry, thinking included. `None`
    /// when the catalog does not say, or the copy predates this field.
    #[serde(default)]
    max_output: Option<u64>,
    /// `capabilities.thinking`: which shapes of `thinking` the model takes.
    /// `None` when the catalog does not say, or the copy predates this field.
    #[serde(default)]
    thinking: Option<ThinkingSupport>,
}

/// Which `thinking` shapes a model accepts. They differ, and asking for the
/// wrong one is a 400 on every request: Opus 5.5 takes only `adaptive`, Haiku
/// 4.5 only `enabled` with a budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ThinkingSupport {
    adaptive: bool,
    enabled: bool,
}

/// The thinking mode this provider was built with.
///
/// Adaptive by default, and that default lives here rather than in a frontend:
/// which shape of `thinking` this vendor wants is provider knowledge, and a
/// caller that has no opinion should not have to have one. Measured over ten
/// Terminal-Bench tasks, adaptive matched a fixed `xhigh` budget's score using
/// 55% less input and a third fewer steps, and finished a task that `xhigh`
/// spent past its time limit.
enum Mode {
    Adaptive,
    Effort(String),
}

impl Mode {
    /// The configured shape when the model takes it, else the one it does,
    /// else none. Seen live: Haiku 4.5 refused every request with "adaptive
    /// thinking is not supported on this model" until this asked the catalog.
    /// A budget chosen in place of adaptive follows the turn's effort when it
    /// names one, and is `medium` otherwise.
    fn as_wire<'a>(
        &'a self,
        support: Option<ThinkingSupport>,
        effort: Option<&'a str>,
    ) -> wire::Thinking<'a> {
        let wanted = match self {
            Mode::Adaptive => wire::Thinking::Adaptive,
            Mode::Effort(e) => wire::Thinking::Effort(e),
        };
        let Some(support) = support else {
            return wanted;
        };
        match wanted {
            wire::Thinking::Adaptive if !support.adaptive && support.enabled => {
                wire::Thinking::Effort(effort.unwrap_or("medium"))
            }
            wire::Thinking::Effort(_) if !support.enabled && support.adaptive => {
                wire::Thinking::Adaptive
            }
            wire::Thinking::Adaptive if !support.adaptive => wire::Thinking::Off,
            wire::Thinking::Effort(_) if !support.enabled => wire::Thinking::Off,
            wanted => wanted,
        }
    }
}

impl Anthropic {
    pub fn new() -> Self {
        let base_url = std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.into());
        Self {
            http: transport::client(),
            endpoint: String::new(),
            api_key: std::env::var("ANTHROPIC_API_KEY")
                .ok()
                .filter(|key| !key.trim().is_empty()),
            default_model: DEFAULT_MODEL.into(),
            extra_headers: HeaderTemplates::default(),
            thinking: Mode::Adaptive,
            max_tokens: None,
            models_endpoint: String::new(),
            models: Arc::new(tokio::sync::Mutex::new(None)),
            catalog_cache: default_catalog_cache(),
            refreshing: Arc::new(AtomicBool::new(false)),
            catalog_error: std::sync::Mutex::new(None),
            cache_ttl: None,
        }
        .with_base_url(base_url)
    }

    /// Validate explicit settings and apply them to the ambient defaults.
    ///
    /// Validation is local: no catalog or credential request is made.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        for (field, value) in [
            ("api_key", settings.api_key.as_deref()),
            ("base_url", settings.base_url.as_deref()),
            ("model", settings.model.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                bail!("anthropic: `{field}` must not be blank");
            }
        }
        if let Some(base_url) = &settings.base_url {
            let url = reqwest::Url::parse(base_url)
                .context("anthropic: `base_url` must be an absolute HTTP(S) URL")?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                bail!("anthropic: `base_url` must be an absolute HTTP(S) URL");
            }
        }
        let extra_headers = HeaderTemplates::parse(
            &settings.extra_headers,
            &[
                "x-api-key",
                "anthropic-version",
                "anthropic-beta",
                "user-agent",
            ],
        )
        .context("anthropic")?;
        let mut provider = Self::new();
        provider.extra_headers = extra_headers;
        provider.cache_ttl = settings.cache_ttl;
        // The default persisted catalog belongs to the ambient key and origin.
        // An instance with its own keeps its catalog in memory only.
        if settings.api_key.is_some() || settings.base_url.is_some() {
            provider = provider.with_catalog_cache(None);
        }
        if let Some(api_key) = settings.api_key {
            provider = provider.with_api_key(api_key);
        }
        if let Some(base_url) = settings.base_url {
            provider = provider.with_base_url(base_url);
        }
        if let Some(model) = settings.model {
            provider = provider.with_model(model);
        }
        Ok(provider)
    }

    /// Where to keep the catalog copy, or `None` to always fetch live.
    pub fn with_catalog_cache(mut self, path: Option<PathBuf>) -> Self {
        self.catalog_cache = path;
        self
    }
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }
    /// Send messages and catalog requests to another origin, such as a gateway.
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        let url = url.into();
        let base = url.trim_end_matches('/');
        self.endpoint = format!("{base}/v1/messages");
        self.models_endpoint = format!("{base}/v1/models?limit=100");
        self
    }
    /// Ask for a fixed thinking budget instead of letting the model choose.
    ///
    /// This turns adaptive off: a budget is a ceiling the model calibrates
    /// against, not merely a limit it respects, so one set high enough for the
    /// hardest turn also buys depth on middling work that did not need it.
    /// Reach for it when you want the depth pinned — a reproducible run, or a
    /// model whose adaptive behaviour you do not trust — not as a way to ask
    /// for "more".
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.thinking = Mode::Effort(effort.into());
        self
    }
    /// Let the model choose its own thinking depth per request. The default.
    pub fn with_adaptive_thinking(mut self) -> Self {
        self.thinking = Mode::Adaptive;
        self
    }
    /// Send messages to exactly this URL, leaving the catalog where it is.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }
    /// Pin the output ceiling instead of taking each model's own from the
    /// catalog.
    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }
    /// The configured API key, or why there is none.
    fn key(&self) -> Result<&str> {
        self.api_key.as_deref().context(
            "anthropic: no API key; set ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key \
             (create one at https://console.anthropic.com/settings/keys)",
        )
    }
}

impl Default for Anthropic {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for Anthropic {
    fn name(&self) -> &str {
        NAME
    }
    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn models(&self) -> Vec<String> {
        self.catalog().await.into_iter().map(|m| m.id).collect()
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

    async fn request_limits(&self, model: &str) -> RequestLimits {
        wire::request_limits(self.context_window(model).await)
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .map(|m| EffortOptions {
                levels: m.efforts,
                default: None,
            })
            .unwrap_or_default()
    }

    /// Set when a live load fails, with the status, Anthropic's own message and,
    /// for a refused key, where the key comes from; cleared by any catalog.
    fn catalog_error(&self) -> Option<String> {
        self.catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn ready(&self) -> anyhow::Result<()> {
        self.key().map(|_| ())
    }

    /// Encoded as `output_config.format`. Every model the catalog listed when
    /// this was written advertised it; one that says otherwise is refused in
    /// `stream` before the request is sent.
    fn supports_json_schema(&self) -> bool {
        true
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        error.downcast_ref::<Transient>().is_some()
    }

    /// A refusal (`stop_reason: refusal`) is the answer to this request: it is
    /// reported as such and never sent again, to this or any other model.
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.validate_output(&req.output)?;
        if req.output.json_schema.is_some()
            && self
                .catalog()
                .await
                .iter()
                .any(|m| m.id == req.model && m.structured_outputs == Some(false))
        {
            bail!(
                "anthropic: {} does not support structured output",
                req.model
            );
        }
        // At entry, not after setup, matching the whole call timed by
        // `Agent::run`. TTFT includes setup such as a catalog fetch, not just
        // the wait after HTTP headers arrive.
        let started = std::time::Instant::now();
        let key = self.key()?;
        let support = self
            .catalog()
            .await
            .into_iter()
            .find(|m| m.id == req.model)
            .and_then(|m| m.thinking);
        let mut body = wire::request_body_with_effort(
            &req,
            self.thinking.as_wire(support, req.effort),
            self.max_tokens(req.model).await,
            req.effort,
        );
        let mut betas = std::borrow::Cow::Borrowed(BETAS);
        if let Some(ttl) = self.cache_ttl {
            wire::set_cache_ttl(&mut body, ttl.as_str());
            if ttl == CacheTtl::OneHour {
                betas = format!("{BETAS},{EXTENDED_CACHE_TTL}").into();
            }
        }
        let resp = self
            .http
            .post(&self.endpoint)
            .header("x-api-key", key)
            .header("anthropic-version", API_VERSION)
            .header("anthropic-beta", betas.as_ref())
            .header("user-agent", USER_AGENT)
            .header("accept", "text/event-stream")
            .headers(
                self.extra_headers
                    .render(req.conversation_id)
                    .into_iter()
                    .collect(),
            )
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                let transient = error.is_connect() || error.is_timeout() || error.is_request();
                let error = anyhow::Error::new(error).context("anthropic: request failed");
                if transient {
                    Transient(error).into()
                } else {
                    error
                }
            })?;
        let status = resp.status();
        if !status.is_success() {
            let detail = match transport::read_body(resp, 64 * 1024).await {
                Ok(body) => String::from_utf8_lossy(&body)
                    .replace(key, "[redacted]")
                    .chars()
                    .take(600)
                    .collect::<String>(),
                Err(error) => format!("could not read error detail: {error}"),
            };
            if status == reqwest::StatusCode::UNAUTHORIZED {
                bail!("anthropic: API key refused ({status}). Check the configured key. {detail}");
            }
            return Err(http_failure(status, &detail));
        }

        let acc = wire::Accumulator::new(req.model)
            .with_tool_names(req.tools.iter().map(|tool| tool.name.as_str()))
            .since(started);
        read_stream(
            acc,
            resp.bytes_stream().map(|part| part.map_err(Into::into)),
            tx,
        )
        .await
    }
}

async fn read_stream(
    mut acc: wire::Accumulator,
    stream: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Send,
    tx: &EventTx,
) -> Result<Response> {
    futures_util::pin_mut!(stream);
    let mut parser = sse::Parser::new().with_label("anthropic");
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| Transient(error.context("anthropic: stream broke")))?;
        if parser.push_until(&chunk, |payload| {
            accept_payload(&mut acc, &payload, tx)?;
            Ok(acc.is_completed())
        })? {
            // Terminal success is authoritative before later frames, even if
            // malformed trailing bytes arrived in this same network chunk.
            return acc.finish();
        }
    }
    let final_payloads = parser.finish().map_err(|error| {
        if error
            .downcast_ref::<std::str::Utf8Error>()
            .is_some_and(|error| error.error_len().is_none())
        {
            Transient(error.context("anthropic: truncated SSE data")).into()
        } else {
            error
        }
    })?;
    for payload in final_payloads {
        let value = match serde_json::from_str::<serde_json::Value>(&payload) {
            Ok(value) => value,
            Err(error) if error.is_eof() => {
                return Err(Transient(
                    anyhow::Error::new(error).context("anthropic: truncated SSE data"),
                )
                .into());
            }
            Err(_) => {
                accept_payload(&mut acc, &payload, tx)?;
                continue;
            }
        };
        acc.event(&value, tx)?;
        if acc.is_completed() {
            return acc.finish();
        }
    }
    if !acc.is_completed() {
        return Err(Transient(anyhow::anyhow!(acc.premature_eof_message())).into());
    }
    acc.finish()
}

#[cfg(test)]
mod stream_tests;

fn accept_payload(acc: &mut wire::Accumulator, payload: &str, tx: &EventTx) -> Result<()> {
    let value: serde_json::Value =
        serde_json::from_str(payload).context("anthropic: malformed SSE data")?;
    acc.event(&value, tx)
}

/// A failure the same request need not meet again: a rate limit, a busy or
/// failing server, a connection that never came up or broke off. Whether and
/// when to send it again is core's call; this only says that it may.
#[derive(Debug)]
struct Transient(anyhow::Error);

impl std::fmt::Display for Transient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The whole chain, as it would have read unclassified. No `source`
        // below, so it is not printed twice.
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for Transient {}

/// A refused request, classified. 529 is Anthropic's "overloaded".
fn http_failure(status: reqwest::StatusCode, detail: &str) -> anyhow::Error {
    let error = anyhow::anyhow!("anthropic: {status}: {detail}");
    if matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 529) {
        Transient(error).into()
    } else {
        error
    }
}

impl Anthropic {
    /// How much one reply may carry, thinking included.
    ///
    /// The model's own ceiling, not one of ours. Thinking is spent inside it,
    /// so a lower one is no saving at a high effort: the reply runs out before
    /// it answers, and the same request runs out the same way again.
    async fn max_tokens(&self, model: &str) -> u64 {
        if let Some(pinned) = self.max_tokens {
            return pinned;
        }
        self.catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .and_then(|m| m.max_output)
            .unwrap_or(FALLBACK_MAX_TOKENS)
    }

    /// Models this key can use, fetched once and remembered.
    ///
    /// The first call is on the startup path: the TUI needs the context window
    /// and effort choices before its first frame. A fresh copy of the last live
    /// catalog answers it without the network, and a background fetch then
    /// replaces both the copy and what this process sees.
    async fn catalog(&self) -> Vec<ModelEntry> {
        let mut cached = self.models.lock().await;
        if let Some(models) = cached.as_ref() {
            return models.clone();
        }
        if let Some(path) = &self.catalog_cache
            && let Some(models) = read_catalog_cache(path, SystemTime::now())
        {
            *cached = Some(models.clone());
            drop(cached);
            self.remember_catalog_error(None);
            self.refresh_in_background();
            return models;
        }
        let models = match self.fetch_catalog().await {
            Ok(models) => models,
            Err(error) => {
                // Catalog data is live provider truth. Do not synthesize a menu
                // or cache a transient auth/network failure; say why instead.
                self.remember_catalog_error(Some(format!("{error:#}")));
                return Vec::new();
            }
        };
        self.remember_catalog_error(None);
        *cached = Some(models.clone());
        if let Some(path) = self.catalog_cache.clone() {
            let copy = models.clone();
            tokio::task::spawn_blocking(move || write_catalog_cache(&path, &copy));
        }
        models
    }

    fn remember_catalog_error(&self, error: Option<String>) {
        *self
            .catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }

    fn refresh_in_background(&self) {
        if self.refreshing.swap(true, Ordering::AcqRel)
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        let fetch = CatalogFetch {
            http: self.http.clone(),
            api_key: self.api_key.clone(),
            endpoint: self.models_endpoint.clone(),
        };
        let (models, path) = (Arc::clone(&self.models), self.catalog_cache.clone());
        tokio::spawn(async move {
            // A failure keeps the cached copy: it is still the last thing the
            // endpoint said, and the next start tries again.
            let Ok(fresh) = fetch.run().await else {
                return;
            };
            *models.lock().await = Some(fresh.clone());
            if let Some(path) = path {
                let _ =
                    tokio::task::spawn_blocking(move || write_catalog_cache(&path, &fresh)).await;
            }
        });
    }

    async fn fetch_catalog(&self) -> Result<Vec<ModelEntry>> {
        CatalogFetch {
            http: self.http.clone(),
            api_key: self.api_key.clone(),
            endpoint: self.models_endpoint.clone(),
        }
        .run()
        .await
    }
}

/// What a catalog fetch needs, owned, so it can outlive the call that started it.
struct CatalogFetch {
    http: reqwest::Client,
    api_key: Option<String>,
    endpoint: String,
}

/// Fetches of the catalog that one failure does not end: a rate limit, an
/// overloaded server or a dropped connection. Effort and context window come
/// from the catalog, and a one-shot run with an explicit `--effort` refuses to
/// start without it, so a single 429 while many agents start at once must not
/// decide that.
const CATALOG_ATTEMPTS: u32 = 4;
#[cfg(not(test))]
const CATALOG_RETRY_BASE: Duration = Duration::from_millis(500);
#[cfg(test)]
const CATALOG_RETRY_BASE: Duration = Duration::from_millis(1);

impl CatalogFetch {
    async fn run(&self) -> Result<Vec<ModelEntry>> {
        let mut attempt = 0;
        loop {
            match self.once().await {
                Err(error) if attempt + 1 < CATALOG_ATTEMPTS && catalog_retryable(&error) => {
                    tokio::time::sleep(CATALOG_RETRY_BASE * 2u32.pow(attempt)).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn once(&self) -> Result<Vec<ModelEntry>> {
        let key = self
            .api_key
            .as_deref()
            .context("anthropic: no API key for the model catalog")?;
        let response = self
            .http
            .get(&self.endpoint)
            .header("x-api-key", key)
            .header("anthropic-version", API_VERSION)
            .header("user-agent", USER_AGENT)
            .send()
            .await
            .context("anthropic: model catalog request failed")?;
        let status = response.status();
        if !status.is_success() {
            let body = transport::read_body(response, 64 * 1024)
                .await
                .unwrap_or_default();
            return Err(catalog_failure(status, &body, key));
        }
        let bytes = transport::read_body(response, CATALOG_CACHE_MAX_BYTES as usize).await?;
        let body = serde_json::from_slice(&bytes).context("anthropic: invalid catalog response")?;

        let models = project_catalog(&body);
        if models.is_empty() {
            anyhow::bail!("anthropic: the catalog listed no models");
        }
        Ok(models)
    }
}

/// A catalog request the API refused: its status, Anthropic's own message and,
/// for a refused key, where the key comes from. A rate limit or a server error
/// stays retryable.
fn catalog_failure(status: reqwest::StatusCode, body: &[u8], key: &str) -> anyhow::Error {
    let mut message = format!("anthropic: model catalog returned {status}");
    let detail = bruh_core::provider::error_body_message(body, &[key]);
    if !detail.is_empty() {
        message.push_str(": ");
        message.push_str(&detail);
    }
    if matches!(status.as_u16(), 401 | 403) {
        message.push_str("; check ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key");
    }
    let error = anyhow::anyhow!(message);
    if status.as_u16() == 429 || status.is_server_error() {
        Transient(error).into()
    } else {
        error
    }
}

/// A rate limit, a server error or a connection that failed: worth another try.
/// A refused key or a malformed answer is not.
fn catalog_retryable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|e| {
            e.is_connect()
                || e.is_timeout()
                || e.is_request()
                || e.status()
                    .is_some_and(|s| s.as_u16() == 429 || s.is_server_error())
        }) || cause.downcast_ref::<Transient>().is_some()
    })
}

/// What this provider keeps of a `/v1/models` response.
fn project_catalog(body: &serde_json::Value) -> Vec<ModelEntry> {
    body["data"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|m| {
                    let effort = &m["capabilities"]["effort"];
                    let levels = ["low", "medium", "high", "xhigh", "max"]
                        .into_iter()
                        .filter(|level| effort[*level]["supported"].as_bool() == Some(true))
                        .map(String::from)
                        .collect();
                    Some(ModelEntry {
                        id: m["id"].as_str()?.to_string(),
                        display_name: m["display_name"].as_str().map(str::to_owned),
                        window: m["max_input_tokens"].as_u64().unwrap_or(0),
                        efforts: levels,
                        structured_outputs: m["capabilities"]["structured_outputs"]["supported"]
                            .as_bool(),
                        max_output: m["max_tokens"].as_u64().filter(|n| *n > 0),
                        thinking: m["capabilities"]["thinking"].as_object().map(|_| {
                            let thinking = &m["capabilities"]["thinking"];
                            let on = thinking["supported"].as_bool() != Some(false);
                            let types = &thinking["types"];
                            ThinkingSupport {
                                adaptive: on
                                    && types["adaptive"]["supported"].as_bool() == Some(true),
                                enabled: on
                                    && types["enabled"]["supported"].as_bool() == Some(true),
                            }
                        }),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Cosmetic cache metadata cannot invalidate an otherwise usable catalog.
fn deserialize_display_name<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value.as_str().map(str::to_owned))
}

fn default_catalog_cache() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".bruh/cache/anthropic-models.json"))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CatalogCache {
    /// Bumped when an entry gains a field a request depends on, so a copy
    /// written before it is fetched again rather than trusted: a copy without
    /// `thinking` would keep sending Haiku the shape it refuses.
    #[serde(default)]
    version: u32,
    models: Vec<ModelEntry>,
}

const CATALOG_CACHE_VERSION: u32 = 2;

/// The copy, if it is fresh, bounded and well formed. Anything else is a miss.
fn read_catalog_cache(path: &Path, now: SystemTime) -> Option<Vec<ModelEntry>> {
    let metadata = std::fs::metadata(path).ok()?;
    let age = now
        .duration_since(metadata.modified().ok()?)
        .unwrap_or_default();
    if !metadata.is_file()
        || metadata.len() > CATALOG_CACHE_MAX_BYTES
        || age > CATALOG_CACHE_MAX_AGE
    {
        return None;
    }
    let cache: CatalogCache = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (cache.version == CATALOG_CACHE_VERSION && !cache.models.is_empty()).then_some(cache.models)
}

/// Replace the copy atomically, so a concurrent start never reads half of one.
fn write_catalog_cache(path: &Path, models: &[ModelEntry]) {
    let Some(dir) = path.parent() else { return };
    let Ok(body) = serde_json::to_vec(&CatalogCache {
        version: CATALOG_CACHE_VERSION,
        models: models.to_vec(),
    }) else {
        return;
    };
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("catalog"),
        std::process::id()
    ));
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, body))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            display_name: None,
            window: 1_000_000,
            efforts: vec!["low".into(), "high".into()],
            structured_outputs: Some(true),
            max_output: Some(128_000),
            thinking: None,
        }
    }

    /// No login and no reachable endpoint: anything returned came from disk.
    fn offline(cache: &Path) -> Anthropic {
        let mut provider = Anthropic::new()
            .with_catalog_cache(Some(cache.to_path_buf()))
            .with_endpoint("http://127.0.0.1:9/unreachable");
        provider.api_key = None;
        provider.models_endpoint = "http://127.0.0.1:9/unreachable".into();
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        provider
    }

    #[tokio::test]
    async fn a_fresh_catalog_copy_answers_startup_without_the_network() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache/models.json");
        write_catalog_cache(&cache, &[entry("claude-opus-5-5")]);
        let provider = offline(&cache);
        assert_eq!(provider.models().await, vec!["claude-opus-5-5"]);
        assert_eq!(
            provider.context_window("claude-opus-5-5").await,
            Some(1_000_000)
        );
        assert_eq!(
            provider.effort_options("claude-opus-5-5").await.levels,
            ["low", "high"]
        );
        // The failed background refresh keeps the copy rather than erasing it.
        tokio::task::yield_now().await;
        assert_eq!(
            read_catalog_cache(&cache, SystemTime::now()).unwrap(),
            [entry("claude-opus-5-5")]
        );
    }

    #[tokio::test]
    async fn a_stale_or_malformed_copy_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("models.json");
        write_catalog_cache(&cache, &[entry("old")]);
        let later = SystemTime::now() + CATALOG_CACHE_MAX_AGE + Duration::from_secs(60);
        assert!(read_catalog_cache(&cache, later).is_none());
        std::fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(SystemTime::now() - CATALOG_CACHE_MAX_AGE - Duration::from_secs(60))
            .unwrap();
        assert!(
            offline(&cache).models().await.is_empty(),
            "a stale copy was used"
        );

        for body in ["not json", r#"{"models":[]}"#, r#"{"models":[{"id":1}]}"#] {
            std::fs::write(&cache, body).unwrap();
            assert!(
                read_catalog_cache(&cache, SystemTime::now()).is_none(),
                "{body}"
            );
        }
        // Written before the cache had a version — before `thinking` existed —
        // is a miss: trusting it kept sending Haiku a shape it refuses.
        std::fs::write(&cache, r#"{"models":[{"id":"m","window":5,"efforts":[]}]}"#).unwrap();
        assert!(read_catalog_cache(&cache, SystemTime::now()).is_none());
        // A current copy whose catalog said nothing about the optional fields
        // is still a valid copy.
        std::fs::write(
            &cache,
            format!(
                r#"{{"version":{CATALOG_CACHE_VERSION},"models":[{{"id":"m","window":5,"efforts":[]}}]}}"#
            ),
        )
        .unwrap();
        let current = &read_catalog_cache(&cache, SystemTime::now()).unwrap()[0];
        assert_eq!(current.display_name, None);
        assert_eq!(current.structured_outputs, None);
        assert_eq!(current.max_output, None);
        assert_eq!(current.thinking, None);
    }

    #[tokio::test]
    async fn a_model_the_catalog_says_lacks_structured_output_is_refused_before_the_request() {
        let mut provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_endpoint("http://127.0.0.1:9/unreachable");
        provider.api_key = None;
        *provider.models.lock().await = Some(vec![
            ModelEntry {
                id: "old".into(),
                display_name: None,
                window: 0,
                efforts: Vec::new(),
                structured_outputs: Some(false),
                max_output: None,
                thinking: None,
            },
            ModelEntry {
                id: "new".into(),
                display_name: None,
                window: 0,
                efforts: Vec::new(),
                structured_outputs: Some(true),
                max_output: None,
                thinking: None,
            },
        ]);
        let output = bruh_core::provider::OutputOptions {
            tool_choice: bruh_core::provider::ToolChoice::None,
            json_schema: Some(bruh_core::provider::JsonSchema {
                name: "goal_check".into(),
                schema: serde_json::json!({"type": "object"}),
            }),
        };
        let request = |model| Request {
            conversation_id: None,
            model,
            effort: None,
            system: "",
            items: &[],
            tools: &[],
            output: output.clone(),
        };
        let (tx, _rx) = bruh_core::event::channel();
        assert!(provider.supports_json_schema());
        let refused = provider.stream(request("old"), &tx).await.err().unwrap();
        assert!(
            refused
                .to_string()
                .contains("old does not support structured output"),
            "{refused}"
        );
        // A supporting model gets past the check and fails later, on the
        // missing key, which proves the check did not refuse it.
        let later = provider.stream(request("new"), &tx).await.err().unwrap();
        assert!(later.to_string().contains("no API key"), "{later}");
    }

    /// `/v1/models`, recorded and cut to two models.
    const MODELS: &str = include_str!("../tests/fixtures/models.json");
    /// A recorded stream: thinking, then a tool call.
    const THINKING_TOOL_CALL: &str = include_str!("../tests/fixtures/thinking_tool_call.sse");
    /// The 429 that ended a 65-step tool loop, word for word.
    const RATE_LIMITED: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your account's rate limit. Please try again later."},"request_id":"req_01FixtureRateLimited"}"#;

    fn recorded_catalog() -> Vec<ModelEntry> {
        project_catalog(&serde_json::from_str(MODELS).unwrap())
    }

    #[tokio::test]
    async fn catalog_display_names_preserve_labels_and_require_exact_ids() {
        let mut body: serde_json::Value = serde_json::from_str(MODELS).unwrap();
        body["data"][0]["display_name"] = "  Claude Opus 5.5 (High)  ".into();
        body["data"].as_array_mut().unwrap().extend([
            serde_json::json!({ "id": "missing" }),
            serde_json::json!({ "id": "null", "display_name": null }),
            serde_json::json!({ "id": "empty", "display_name": "" }),
            serde_json::json!({ "id": "blank", "display_name": " \t\n " }),
        ]);
        let models = project_catalog(&body);
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("models.json");
        write_catalog_cache(&cache, &models);
        assert_eq!(
            read_catalog_cache(&cache, SystemTime::now()).unwrap(),
            models
        );
        let provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("unused-fixture-key");
        *provider.models.lock().await = Some(models);

        assert_eq!(
            provider.models().await,
            [
                "claude-opus-5-5",
                "claude-haiku-4-5-20251001",
                "missing",
                "null",
                "empty",
                "blank",
            ]
        );
        assert_eq!(
            provider
                .model_display_name("claude-opus-5-5")
                .await
                .as_deref(),
            Some("  Claude Opus 5.5 (High)  ")
        );
        assert_eq!(
            provider
                .model_display_name("claude-haiku-4-5-20251001")
                .await
                .as_deref(),
            Some("Claude Haiku 4.5")
        );
        for id in [
            "missing",
            "null",
            "empty",
            "blank",
            "claude-opus-5-5-high",
            "CLAUDE-OPUS-5-5",
            "unknown",
        ] {
            assert_eq!(provider.model_display_name(id).await, None, "{id}");
        }
    }

    #[tokio::test]
    async fn malformed_cached_display_names_keep_model_ids_and_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("models.json");
        let models = recorded_catalog();
        let mut expected = models.clone();
        expected[0].display_name = None;
        for value in [
            serde_json::json!(42),
            serde_json::json!(true),
            serde_json::json!({ "name": "Not a display string" }),
            serde_json::json!(["Not a display string"]),
        ] {
            let mut body = serde_json::json!({
                "version": CATALOG_CACHE_VERSION,
                "models": models,
            });
            body["models"][0]["display_name"] = value;
            std::fs::write(&cache, serde_json::to_vec(&body).unwrap()).unwrap();
            let restored = read_catalog_cache(&cache, SystemTime::now()).unwrap();
            assert_eq!(restored, expected);
            let provider = Anthropic::new()
                .with_catalog_cache(None)
                .with_api_key("unused-fixture-key");
            *provider.models.lock().await = Some(restored);

            assert_eq!(
                provider.models().await,
                ["claude-opus-5-5", "claude-haiku-4-5-20251001"]
            );
            assert_eq!(provider.model_display_name("claude-opus-5-5").await, None);
            assert_eq!(
                provider.context_window("claude-opus-5-5").await,
                Some(1_000_000)
            );
            assert_eq!(
                provider.effort_options("claude-opus-5-5").await.levels,
                ["low", "medium", "high", "xhigh", "max"]
            );
        }
    }

    #[test]
    fn the_catalog_says_how_much_each_model_may_reply() {
        let models = recorded_catalog();
        assert_eq!(
            models,
            [
                ModelEntry {
                    id: "claude-opus-5-5".into(),
                    display_name: Some("Claude Opus 5.5".into()),
                    window: 1_000_000,
                    efforts: ["low", "medium", "high", "xhigh", "max"]
                        .map(String::from)
                        .into(),
                    structured_outputs: Some(true),
                    max_output: Some(128_000),
                    thinking: Some(ThinkingSupport {
                        adaptive: true,
                        enabled: false,
                    }),
                },
                ModelEntry {
                    id: "claude-haiku-4-5-20251001".into(),
                    display_name: Some("Claude Haiku 4.5".into()),
                    window: 200_000,
                    efforts: Vec::new(),
                    structured_outputs: Some(true),
                    max_output: Some(64_000),
                    thinking: Some(ThinkingSupport {
                        adaptive: false,
                        enabled: true,
                    }),
                },
            ]
        );
    }

    /// Seen live: Haiku 4.5 refused every request with "adaptive thinking is
    /// not supported on this model", because the shape was never asked about.
    #[test]
    fn thinking_takes_the_shape_the_model_supports() {
        use wire::Thinking::*;
        let support = |adaptive, enabled| Some(ThinkingSupport { adaptive, enabled });
        let adaptive = Mode::Adaptive;
        let budget = Mode::Effort("high".into());
        let shape = |mode: &Mode, s, effort| format!("{:?}", mode.as_wire(s, effort));

        assert_eq!(
            shape(&adaptive, support(true, false), None),
            format!("{Adaptive:?}")
        );
        assert_eq!(
            shape(&adaptive, support(false, true), None),
            format!("{:?}", Effort("medium"))
        );
        assert_eq!(
            shape(&adaptive, support(false, true), Some("low")),
            format!("{:?}", Effort("low")),
            "a budget in place of adaptive follows the turn's effort"
        );
        assert_eq!(
            shape(&budget, support(true, false), None),
            format!("{Adaptive:?}")
        );
        assert_eq!(
            shape(&budget, support(true, true), None),
            format!("{:?}", Effort("high"))
        );
        assert_eq!(
            shape(&adaptive, support(false, false), None),
            format!("{Off:?}")
        );
        assert_eq!(
            shape(&budget, support(false, false), None),
            format!("{Off:?}")
        );
        assert_eq!(
            shape(&adaptive, None, None),
            format!("{Adaptive:?}"),
            "a catalog that does not say leaves the configured shape"
        );
    }

    #[test]
    fn a_model_that_takes_no_thinking_gets_no_thinking_field() {
        let body = wire::request_body(
            &Request {
                conversation_id: None,
                model: "m",
                effort: None,
                system: "",
                items: &[],
                tools: &[],
                output: Default::default(),
            },
            wire::Thinking::Off,
            1_000,
        );
        assert!(body.get("thinking").is_none(), "{body}");
    }

    #[tokio::test]
    async fn a_reply_may_be_as_long_as_the_model_allows() {
        let provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("unused-fixture-key");
        *provider.models.lock().await = Some(recorded_catalog());
        assert_eq!(provider.max_tokens("claude-opus-5-5").await, 128_000);
        assert_eq!(
            provider.max_tokens("claude-haiku-4-5-20251001").await,
            64_000
        );
        // Neither listed nor reachable: the old fixed ceiling.
        assert_eq!(
            provider.max_tokens("claude-unlisted").await,
            FALLBACK_MAX_TOKENS
        );

        let pinned = Anthropic::new()
            .with_catalog_cache(None)
            .with_max_tokens(4096);
        *pinned.models.lock().await = Some(recorded_catalog());
        assert_eq!(pinned.max_tokens("claude-opus-5-5").await, 4096);
    }

    struct CapturedRequest {
        start_line: String,
        headers: std::collections::BTreeMap<String, String>,
        body: serde_json::Value,
    }

    /// A loopback endpoint answering its requests with `responses`, in order,
    /// and handing back the HTTP request it read.
    fn serve(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, std::sync::mpsc::Receiver<CapturedRequest>) {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let (seen, bodies) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream);
                let mut start_line = String::new();
                reader.read_line(&mut start_line).unwrap();
                let mut headers = std::collections::BTreeMap::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                    }
                }
                let mut request = vec![0; length];
                reader.read_exact(&mut request).unwrap();
                let _ = seen.send(CapturedRequest {
                    start_line: start_line.trim_end().to_string(),
                    headers,
                    // A GET, such as the catalog's, has no body.
                    body: if request.is_empty() {
                        serde_json::Value::Null
                    } else {
                        serde_json::from_slice(&request).unwrap()
                    },
                });
                let kind = if status == 200 {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let _ = write!(
                    reader.into_inner(),
                    "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, bodies)
    }

    #[tokio::test]
    async fn the_catalog_outlasts_a_rate_limit_and_a_server_error() {
        let catalog = r#"{"data":[{"id":"claude-test","max_input_tokens":200000,"capabilities":{"effort":{"low":{"supported":true},"medium":{"supported":true}}}}]}"#;
        let (url, _seen) = serve(vec![
            (429, r#"{"type":"error"}"#),
            (529, r#"{"type":"error"}"#),
            (200, catalog),
        ]);
        let mut provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("test");
        provider.models_endpoint = url;
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        assert_eq!(
            provider.effort_options("claude-test").await.levels,
            ["low", "medium"]
        );
    }

    #[tokio::test]
    async fn a_refused_key_is_not_retried_for_the_catalog() {
        let (url, seen) = serve(vec![(401, r#"{"type":"error"}"#), (200, "{}")]);
        let mut provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("test");
        provider.models_endpoint = url;
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        assert!(provider.models().await.is_empty());
        assert_eq!(seen.try_iter().count(), 1);
    }

    /// A revoked key reads as a revoked key, not as a model without efforts:
    /// the status, Anthropic's own message and where the key comes from.
    #[tokio::test]
    async fn a_refused_catalog_reports_why_until_a_load_succeeds() {
        let catalog = r#"{"data":[{"id":"claude-test","capabilities":{"effort":{"max":{"supported":true}}}}]}"#;
        let (url, _seen) = serve(vec![
            (401, include_str!("../tests/fixtures/catalog_401.json")),
            (200, catalog),
        ]);
        let mut provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("test");
        provider.models_endpoint = url;
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        assert_eq!(provider.catalog_error(), None);
        assert!(
            provider
                .effort_options("claude-test")
                .await
                .levels
                .is_empty()
        );
        assert_eq!(
            provider.catalog_error().as_deref(),
            Some(
                "anthropic: model catalog returned 401 Unauthorized: invalid x-api-key; \
                 check ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key"
            )
        );
        assert_eq!(provider.effort_options("claude-test").await.levels, ["max"]);
        assert_eq!(provider.catalog_error(), None);
    }

    #[tokio::test]
    async fn an_unreachable_catalog_reports_the_connection_failure() {
        let mut provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("test");
        // Nothing listens on the discard port.
        provider.models_endpoint = "http://127.0.0.1:9/v1/models".into();
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        assert!(provider.models().await.is_empty());
        let error = provider.catalog_error().unwrap();
        assert!(
            error.starts_with("anthropic: model catalog request failed: "),
            "{error}"
        );
    }

    /// Keyed, aimed at `endpoint`, with the recorded catalog and no way to
    /// fetch another.
    async fn against(endpoint: &str) -> Anthropic {
        let mut provider = Anthropic::new()
            .with_catalog_cache(None)
            .with_api_key("test")
            .with_endpoint(endpoint);
        provider.models_endpoint = "http://127.0.0.1:9/must-not-be-called".into();
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        *provider.models.lock().await = Some(recorded_catalog());
        provider
    }

    fn request(model: &str) -> Request<'_> {
        Request {
            conversation_id: None,
            model,
            effort: Some("max"),
            system: "",
            items: &[],
            tools: &[],
            output: Default::default(),
        }
    }

    /// A refusal with nothing of the model's own, as the wire carries it.
    const CYBER_REFUSAL: &str = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"model":"claude-opus-5-5","id":"msg_refused","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":12,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}"#,
        "\n\nevent: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":"Cyber safeguards flagged this message."}},"usage":{"output_tokens":0}}"#,
        "\n\nevent: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n"
    );

    /// A refusal that cut a tool call off midway.
    const CUT_OFF_CALL: &str = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"model":"claude-opus-5-5","id":"msg_cut","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":12,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}"#,
        "\n\nevent: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_cut","name":"bash","input":{}}}"#,
        "\n\nevent: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"7z"}}"#,
        "\n\nevent: content_block_stop\n",
        r#"data: {"type":"content_block_stop","index":0}"#,
        "\n\nevent: message_delta\n",
        r#"data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":"Cyber safeguards flagged this message."}},"usage":{"output_tokens":16}}"#,
        "\n\nevent: message_stop\n",
        r#"data: {"type":"message_stop"}"#,
        "\n\n"
    );

    /// A refusal is the answer: reported with the service's category and
    /// explanation, and never sent again, to this model or another one.
    #[tokio::test]
    async fn a_refusal_is_reported_and_no_second_request_is_sent() {
        let (url, bodies) = serve(vec![(200, CYBER_REFUSAL), (200, THINKING_TOOL_CALL)]);
        let provider = against(&url).await;
        let (tx, mut rx) = bruh_core::event::channel();

        let response = provider
            .stream(request("claude-opus-5-5"), &tx)
            .await
            .unwrap();

        assert!(
            matches!(
                &response.items[..],
                [bruh_core::item::Item::Message { text, .. }]
                    if text == "The model refused this request (category: cyber): Cyber safeguards flagged this message."
            ),
            "{:?}",
            response.items
        );
        assert_eq!(bodies.try_iter().count(), 1, "the refusal was sent again");
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .all(|event| !matches!(event, bruh_core::event::Event::Notice { .. }))
        );
    }

    /// A refusal that cut off a tool call executes nothing and is not retried.
    #[tokio::test]
    async fn a_refusal_that_cut_off_a_tool_call_is_an_error_and_is_not_retried() {
        let (url, bodies) = serve(vec![(200, CUT_OFF_CALL), (200, THINKING_TOOL_CALL)]);
        let provider = against(&url).await;
        let (tx, _rx) = bruh_core::event::channel();

        let Err(error) = provider.stream(request("claude-opus-5-5"), &tx).await else {
            panic!("a cut-off call is not an answer");
        };
        assert!(format!("{error:#}").contains("without authorizing client calls"));
        assert!(!provider.is_retryable(&error));
        assert_eq!(bodies.try_iter().count(), 1, "the refusal was sent again");
    }

    #[tokio::test]
    async fn a_rate_limited_request_is_sent_again_rather_than_ending_the_turn() {
        let (url, bodies) = serve(vec![(429, RATE_LIMITED), (200, THINKING_TOOL_CALL)]);
        let provider = against(&url).await;
        let policy = bruh_core::retry::RetryPolicy {
            max_retries: 1,
            initial_backoff_ms: 1,
            max_backoff_ms: 1,
        };
        let (tx, mut rx) = bruh_core::event::channel();

        let response = policy
            .stream(&provider, request("claude-opus-5-5"), &tx, &tx)
            .await
            .expect("the second attempt succeeds");

        assert!(
            response
                .items
                .iter()
                .any(|item| matches!(item, bruh_core::item::Item::ToolCall { .. }))
        );
        let mut retried = None;
        while let Ok(event) = rx.try_recv() {
            if let bruh_core::event::Event::Retry { error, .. } = event {
                retried = Some(error);
            }
        }
        let retried = retried.expect("a retry notice");
        assert!(
            retried.contains("anthropic: 429 Too Many Requests: ")
                && retried.contains("rate_limit_error"),
            "{retried}"
        );
        // Both attempts asked for the model's whole ceiling, not 32000.
        for _ in 0..2 {
            assert_eq!(bodies.recv().unwrap().body["max_tokens"], 128_000);
        }
    }

    /// The `anthropic-beta` header and every `cache_control` mark of one request
    /// sent with `cache_ttl`.
    async fn sent_with_cache_ttl(ttl: Option<CacheTtl>) -> (String, Vec<serde_json::Value>) {
        let (url, seen) = serve(vec![(200, THINKING_TOOL_CALL)]);
        let mut provider = against(&url).await;
        provider.cache_ttl = ttl;
        let (tx, _rx) = bruh_core::event::channel();
        let items = [bruh_core::item::Item::user("hello")];
        provider
            .stream(
                Request {
                    system: "You are bruh, a coding agent.",
                    items: &items,
                    ..request("claude-opus-5-5")
                },
                &tx,
            )
            .await
            .unwrap();
        let sent = seen.recv_timeout(Duration::from_secs(1)).unwrap();
        let marks = sent.body["system"]
            .as_array()
            .unwrap()
            .iter()
            .chain(
                sent.body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["content"].as_array().unwrap().iter()),
            )
            .filter_map(|block| block.get("cache_control").cloned())
            .collect();
        (sent.headers["anthropic-beta"].clone(), marks)
    }

    #[tokio::test]
    async fn a_five_minute_cache_ttl_marks_every_breakpoint_without_the_beta() {
        let (beta, marks) = sent_with_cache_ttl(Some(CacheTtl::FiveMinutes)).await;
        assert_eq!(beta, BETAS);
        assert_eq!(marks.len(), 2, "{marks:?}");
        for mark in marks {
            assert_eq!(mark, serde_json::json!({"type": "ephemeral", "ttl": "5m"}));
        }
        let (beta, marks) = sent_with_cache_ttl(None).await;
        assert_eq!(beta, BETAS);
        assert_eq!(marks.len(), 2, "{marks:?}");
        for mark in marks {
            assert_eq!(mark, serde_json::json!({"type": "ephemeral"}));
        }
    }

    #[tokio::test]
    async fn a_one_hour_cache_ttl_marks_every_breakpoint_and_sends_its_beta() {
        let (url, seen) = serve(vec![(200, THINKING_TOOL_CALL)]);
        let mut provider = against(&url).await;
        provider.cache_ttl = Some(CacheTtl::OneHour);
        let (tx, _rx) = bruh_core::event::channel();
        let items = [bruh_core::item::Item::user("hello")];
        provider
            .stream(
                Request {
                    system: "You are bruh, a coding agent.",
                    items: &items,
                    ..request("claude-opus-5-5")
                },
                &tx,
            )
            .await
            .unwrap();
        let sent = seen.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            sent.headers["anthropic-beta"],
            format!("{BETAS},{EXTENDED_CACHE_TTL}")
        );
        let marks: Vec<_> = sent.body["system"]
            .as_array()
            .unwrap()
            .iter()
            .chain(
                sent.body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["content"].as_array().unwrap().iter()),
            )
            .filter_map(|block| block.get("cache_control"))
            .collect();
        assert_eq!(marks.len(), 2, "{marks:?}");
        for mark in marks {
            assert_eq!(*mark, serde_json::json!({"type": "ephemeral", "ttl": "1h"}));
        }
    }

    #[tokio::test]
    async fn requests_carry_the_api_key_and_bruhs_own_identity() {
        let (url, seen) = serve(vec![(200, THINKING_TOOL_CALL)]);
        let provider = against(&url).await;
        let (tx, _rx) = bruh_core::event::channel();
        provider
            .stream(
                Request {
                    system: "You are bruh, a coding agent.",
                    ..request("claude-opus-5-5")
                },
                &tx,
            )
            .await
            .unwrap();
        let sent = seen.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(sent.start_line, "POST /v1/messages HTTP/1.1");
        assert_eq!(sent.headers["x-api-key"], "test");
        assert!(!sent.headers.contains_key("authorization"));
        assert_eq!(sent.headers["anthropic-version"], API_VERSION);
        assert_eq!(sent.headers["anthropic-beta"], BETAS);
        assert_eq!(sent.headers["content-type"], "application/json");
        assert!(sent.headers["user-agent"].starts_with("bruh/"));
        assert_eq!(
            sent.body["system"],
            serde_json::json!([{
                "type": "text",
                "text": "You are bruh, a coding agent.",
                "cache_control": { "type": "ephemeral" },
            }])
        );
    }

    #[test]
    fn the_base_url_names_both_endpoints() {
        let provider = Anthropic::new().with_base_url("https://gateway.example/anthropic/");
        assert_eq!(
            provider.endpoint,
            "https://gateway.example/anthropic/v1/messages"
        );
        assert_eq!(
            provider.models_endpoint,
            "https://gateway.example/anthropic/v1/models?limit=100"
        );
    }

    #[tokio::test]
    async fn error_details_are_bounded_and_do_not_echo_the_access_token() {
        let (url, _seen) = serve(vec![(403, r#"{"error":"Key test was refused"}"#)]);
        let (tx, _rx) = bruh_core::event::channel();
        let error = against(&url)
            .await
            .stream(request("claude-opus-5-5"), &tx)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("Key [redacted]"), "{error}");
        assert!(!error.to_string().contains("Key test"));

        let (url, _seen) = serve(vec![(529, "busy")]);
        let provider = against(&url).await;
        let error = provider
            .stream(request("claude-opus-5-5"), &tx)
            .await
            .err()
            .unwrap();
        assert!(provider.is_retryable(&error));
    }

    #[tokio::test]
    async fn busy_is_worth_another_try_and_refused_is_not() {
        let provider = Anthropic::new();
        for status in [408, 429, 500, 502, 503, 504, 529] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            assert!(provider.is_retryable(&http_failure(status, "")), "{status}");
        }
        for status in [400, 403, 404, 413] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            assert!(
                !provider.is_retryable(&http_failure(status, "")),
                "{status}"
            );
        }

        let (url, _bodies) = serve(vec![(401, r#"{"type":"error"}"#)]);
        let (tx, _rx) = bruh_core::event::channel();
        let refused = against(&url)
            .await
            .stream(request("claude-opus-5-5"), &tx)
            .await
            .err()
            .unwrap();
        assert!(refused.to_string().contains("API key refused"), "{refused}");
        assert!(!provider.is_retryable(&refused));

        // Nothing listening: never reached, so nothing was spent.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages", closed.local_addr().unwrap());
        drop(closed);
        let unreached = against(&url)
            .await
            .stream(request("claude-opus-5-5"), &tx)
            .await
            .err()
            .unwrap();
        assert!(
            format!("{unreached:#}").starts_with("anthropic: request failed: "),
            "{unreached:#}"
        );
        assert!(provider.is_retryable(&unreached));
    }

    #[tokio::test]
    async fn message_stop_finishes_before_http_eof() {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let (release, hold_open) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let mut stream = reader.into_inner();
            // Deliberately incomplete HTTP body, but complete SSE response.
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                THINKING_TOOL_CALL.len() + 100, THINKING_TOOL_CALL).unwrap();
            stream.flush().unwrap();
            let _ = hold_open.recv_timeout(Duration::from_secs(5));
        });
        let (tx, _rx) = bruh_core::event::channel();
        let provider = against(&url).await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            provider.stream(request("claude-opus-5-5"), &tx),
        )
        .await;
        let _ = release.send(());
        peer.join().unwrap();
        assert!(
            result
                .expect("message_stop must not wait for HTTP EOF")
                .is_ok()
        );
    }

    #[test]
    fn malformed_sse_is_an_error_not_a_dropped_event() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = wire::Accumulator::new(DEFAULT_MODEL);

        let error = accept_payload(&mut acc, r#"{"type":"message_stop""#, &tx).unwrap_err();

        assert!(
            format!("{error:#}").contains("malformed SSE data"),
            "{error:#}"
        );
    }

    fn with_headers(pairs: &[(&str, &str)]) -> Result<Anthropic> {
        Anthropic::from_settings(Settings {
            api_key: Some("test".into()),
            extra_headers: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Settings::default()
        })
    }

    async fn sent_headers(
        conversation_id: Option<&str>,
    ) -> std::collections::BTreeMap<String, String> {
        let (url, seen) = serve(vec![(400, "{}")]);
        let mut provider = with_headers(&[
            ("X-Claude-Code-Session-Id", "{conversation_id}"),
            ("X-Team", "core"),
        ])
        .unwrap();
        provider.endpoint = url;
        provider.models_endpoint = "http://127.0.0.1:9/must-not-be-called".into();
        provider.http = transport::client_builder().no_proxy().build().unwrap();
        *provider.models.lock().await = Some(recorded_catalog());
        let (tx, _rx) = bruh_core::event::channel();
        let _ = provider
            .stream(
                Request {
                    conversation_id,
                    ..request("claude-opus-5-5")
                },
                &tx,
            )
            .await;
        seen.recv().unwrap().headers
    }

    #[tokio::test]
    async fn extra_headers_carry_the_conversation_id_and_are_omitted_without_one() {
        let sent = sent_headers(Some("session-1")).await;
        assert_eq!(sent["x-claude-code-session-id"], "session-1");
        assert_eq!(sent["x-team"], "core");
        assert_eq!(sent["x-api-key"], "test");
        let sent = sent_headers(None).await;
        assert!(!sent.contains_key("x-claude-code-session-id"));
        assert_eq!(sent["x-team"], "core");
    }

    #[test]
    fn extra_headers_reject_unknown_variables_and_reserved_names() {
        for pairs in [
            &[("X-A", "{session}")][..],
            &[("X-Api-Key", "k")][..],
            &[("Anthropic-Version", "1")][..],
            &[("anthropic-beta", "x")][..],
            &[("Authorization", "Bearer x")][..],
            &[("User-Agent", "x")][..],
        ] {
            let error = with_headers(pairs).err().expect("must fail");
            assert!(format!("{error:#}").contains("extra_headers"), "{error:#}");
        }
    }
}
