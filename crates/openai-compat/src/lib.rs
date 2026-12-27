//! Provider for OpenAI-compatible Chat Completions servers, including Ollama.

pub mod wire;

#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod stream_tests;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::headers::HeaderTemplates;
use bruh_core::provider::{
    EffortOptions, Interrupted, Provider, Request, RequestLimits, Response,
    is_retryable_interrupted, sse,
};
use futures_util::StreamExt;

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434/v1";
pub const DEFAULT_MODEL: &str = "qwen3.8:27b";
/// TCP/TLS connect deadline for provider HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// HTTP body read timeout and per-chunk SSE idle deadline.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Total deadline for `GET /models` catalog fetches.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
/// Deadline for reading a non-2xx chat-completion error body.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// How much of a catalog error body is read.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Construction settings for one OpenAI-compatible provider instance.
///
/// Omitted fields retain [`OpenAiCompat::new`]'s environment-backed defaults.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// An absolute HTTP(S) API URL; trailing slashes are removed.
    pub base_url: Option<String>,
    /// A bearer token; explicit blank values are rejected.
    pub api_key: Option<String>,
    /// The default model for this instance.
    pub model: Option<String>,
    /// Headers sent on every completion request. A value may use
    /// `{conversation_id}`; see [`HeaderTemplates`].
    pub extra_headers: std::collections::BTreeMap<String, String>,
    /// The reasoning efforts every model of this instance accepts. Unset
    /// offers none: `/models` does not list them.
    pub efforts: Option<EffortSettings>,
    /// Explicit context window in tokens for every model of this instance.
    /// Overrides any window advertised by `/models`.
    pub context_window: Option<u64>,
    /// Encoded request byte limit for compaction and image fitting.
    pub max_request_bytes: Option<u64>,
}

/// Configured reasoning efforts, sent as `reasoning_effort`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffortSettings {
    /// Accepted levels in increasing order; nonempty, unique, not blank.
    pub levels: Vec<String>,
    /// The level used when none is selected; one of `levels`.
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEntry {
    id: String,
    context_window: Option<u64>,
}

pub struct OpenAiCompat {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    default_model: String,
    extra_headers: HeaderTemplates,
    efforts: EffortOptions,
    context_window: Option<u64>,
    max_request_bytes: Option<u64>,
    models: tokio::sync::Mutex<Option<Vec<ModelEntry>>>,
    catalog_timeout: Duration,
    /// Why the last `/models` load failed; see [`Provider::catalog_error`].
    catalog_error: std::sync::Mutex<Option<String>>,
    /// When the last `/models` load failed, set and cleared with
    /// `catalog_error`: `context_window`, asked before every request, does
    /// not ask again until `catalog_retry` has passed.
    catalog_failed_at: std::sync::Mutex<Option<std::time::Instant>>,
    catalog_retry: Duration,
}

/// How long `context_window` trusts a failed `/models` load before asking
/// again. A gateway without `/models` would otherwise cost a request (or a
/// [`CATALOG_TIMEOUT`]) before every turn; an explicit model listing always asks.
const CATALOG_RETRY: Duration = Duration::from_secs(300);

impl EffortSettings {
    fn validate(self) -> Result<EffortOptions> {
        if self.levels.is_empty() {
            bail!("openai-compat: `efforts.levels` must not be empty");
        }
        for (i, level) in self.levels.iter().enumerate() {
            if level.trim().is_empty() {
                bail!("openai-compat: `efforts.levels` must not contain a blank level");
            }
            if self.levels[..i].contains(level) {
                bail!("openai-compat: `efforts.levels` lists `{level}` twice");
            }
        }
        if let Some(default) = &self.default
            && !self.levels.contains(default)
        {
            bail!(
                "openai-compat: `efforts.default` `{default}` is not one of `efforts.levels` ({})",
                self.levels.join(", ")
            );
        }
        Ok(EffortOptions {
            levels: self.levels,
            default: self.default,
        })
    }
}

impl OpenAiCompat {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .use_rustls_tls()
                .tls_built_in_root_certs(false)
                .tls_built_in_webpki_certs(true)
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_IDLE_TIMEOUT)
                .build()
                .expect("Client::new()"),
            base_url: std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_BASE_URL.into())
                .trim_end_matches('/')
                .into(),
            api_key: std::env::var("OPENAI_API_KEY")
                .ok()
                .filter(|s| !s.is_empty()),
            default_model: std::env::var("OPENAI_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into()),
            extra_headers: HeaderTemplates::default(),
            efforts: EffortOptions::default(),
            context_window: None,
            max_request_bytes: None,
            models: tokio::sync::Mutex::new(None),
            catalog_timeout: CATALOG_TIMEOUT,
            catalog_error: std::sync::Mutex::new(None),
            catalog_failed_at: std::sync::Mutex::new(None),
            catalog_retry: CATALOG_RETRY,
        }
    }

    /// Validate explicit settings and apply them to the ambient defaults.
    ///
    /// Validation is local: no catalog or credential request is made.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        for (field, value) in [
            ("base_url", settings.base_url.as_deref()),
            ("api_key", settings.api_key.as_deref()),
            ("model", settings.model.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                bail!("openai-compat: `{field}` must not be blank");
            }
        }
        if let Some(base_url) = &settings.base_url {
            let url = reqwest::Url::parse(base_url)
                .context("openai-compat: `base_url` must be an absolute HTTP(S) URL")?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                bail!("openai-compat: `base_url` must be an absolute HTTP(S) URL");
            }
        }

        let extra_headers =
            HeaderTemplates::parse(&settings.extra_headers, &[]).context("openai-compat")?;
        let efforts = match settings.efforts {
            Some(efforts) => efforts.validate()?,
            None => EffortOptions::default(),
        };
        if settings.context_window == Some(0) {
            bail!("openai-compat: `context_window` must be greater than 0");
        }
        if settings.max_request_bytes == Some(0) {
            bail!("openai-compat: `max_request_bytes` must be greater than 0");
        }
        let mut provider = Self::new();
        provider.extra_headers = extra_headers;
        provider.efforts = efforts;
        provider.context_window = settings.context_window;
        provider.max_request_bytes = settings.max_request_bytes;
        if let Some(base_url) = settings.base_url {
            provider = provider.with_base_url(base_url);
        }
        if let Some(api_key) = settings.api_key {
            provider = provider.with_api_key(api_key);
        }
        if let Some(model) = settings.model {
            provider = provider.with_model(model);
        }
        Ok(provider)
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').into();
        self
    }

    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    async fn fetch_models(&self) -> Result<Vec<ModelEntry>> {
        let timeout = self.catalog_timeout;
        tokio::time::timeout(timeout, async {
            let response = self
                .authorized(
                    self.http
                        .get(format!("{}/models", self.base_url))
                        .timeout(timeout),
                )
                .send()
                .await
                .context("openai-compat: model catalog request failed")?;
            let status = response.status();
            if !status.is_success() {
                let body = read_bounded(response, MAX_ERROR_BODY).await;
                let mut message = format!("openai-compat: model catalog returned {status}");
                let detail = bruh_core::provider::error_body_message(
                    &body,
                    &[self.api_key.as_deref().unwrap_or_default()],
                );
                if !detail.is_empty() {
                    message.push_str(": ");
                    message.push_str(&detail);
                }
                if matches!(status.as_u16(), 401 | 403) {
                    message.push_str(
                        "; check OPENAI_API_KEY or providers.openai-compat.<name>.api_key",
                    );
                }
                bail!(message);
            }
            let body: serde_json::Value = response
                .json()
                .await
                .context("openai-compat: invalid model catalog")?;
            Ok(body["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|model| {
                    let id = model["id"].as_str()?.to_owned();
                    Some(ModelEntry {
                        id,
                        context_window: parse_context_window(model),
                    })
                })
                .collect())
        })
        .await
        .context("openai-compat: model catalog request timed out")?
    }

    async fn catalog(&self) -> Option<Vec<ModelEntry>> {
        if let Some(models) = self.models.lock().await.as_ref() {
            return Some(models.clone());
        }
        let models = match self.fetch_models().await {
            Ok(models) => models,
            Err(error) => {
                // The list is advisory: the configured default stands in. The
                // failure is remembered under the catalog's lock, and only
                // when no concurrent load has succeeded.
                let cached = self.models.lock().await;
                if cached.is_none() {
                    self.remember_catalog_error(Some(format!("{error:#}")));
                }
                return None;
            }
        };
        let mut cached = self.models.lock().await;
        self.remember_catalog_error(None);
        if let Some(existing) = cached.as_ref() {
            return Some(existing.clone());
        }
        *cached = Some(models.clone());
        Some(models)
    }

    /// Records a failed `/models` load (why, and when) or clears it.
    fn remember_catalog_error(&self, error: Option<String>) {
        *self
            .catalog_failed_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            error.is_some().then(std::time::Instant::now);
        *self
            .catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }
}

fn positive_u64(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0)
}

fn parse_context_window(model: &serde_json::Value) -> Option<u64> {
    [
        "context_window",
        "context_length",
        "max_context_length",
        "max_input_tokens",
        "max_model_len",
    ]
    .into_iter()
    .find_map(|key| model.get(key).and_then(positive_u64))
    .or_else(|| {
        let limits = model.get("limits")?;
        ["context_window", "max_input_tokens"]
            .into_iter()
            .find_map(|key| limits.get(key).and_then(positive_u64))
    })
}

/// At most `limit` bytes of a response body; a read error ends it early.
async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while bytes.len() < limit
        && let Ok(Some(chunk)) = response.chunk().await
    {
        let room = limit - bytes.len();
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    bytes
}

impl Default for OpenAiCompat {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for OpenAiCompat {
    fn name(&self) -> &str {
        "openai-compat"
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn models(&self) -> Vec<String> {
        let models: Vec<String> = self
            .catalog()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        if models.is_empty() {
            vec![self.default_model.clone()]
        } else {
            models
        }
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        if let Some(window) = self.context_window {
            return Some(window);
        }
        let failed_recently = self
            .catalog_failed_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < self.catalog_retry);
        if failed_recently {
            return None;
        }
        self.catalog()
            .await?
            .into_iter()
            .find(|entry| entry.id == model)
            .and_then(|entry| entry.context_window)
    }

    async fn request_limits(&self, _model: &str) -> RequestLimits {
        RequestLimits {
            bytes: self.max_request_bytes,
            ..Default::default()
        }
    }

    /// Set when `/models` fails, with the status, the server's message and,
    /// for a refused key, where it comes from; cleared by a successful load.
    fn catalog_error(&self) -> Option<String> {
        self.catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The configured levels, for every model; `/models` only lists models, so
    /// a failed catalog load is never why a model has none.
    async fn effort_options(&self, _model: &str) -> EffortOptions {
        self.efforts.clone()
    }

    fn efforts_from_catalog(&self) -> bool {
        false
    }

    fn supports_json_schema(&self) -> bool {
        true
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        is_retryable_interrupted(error)
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.validate_output(&req.output)?;
        let started = std::time::Instant::now();
        let response = self
            .authorized(
                self.http
                    .post(format!("{}/chat/completions", self.base_url)),
            )
            .header("accept", "text/event-stream")
            .headers(
                self.extra_headers
                    .render(req.conversation_id)
                    .into_iter()
                    .collect(),
            )
            .json(&wire::request_body(&req))
            .send()
            .await
            .map_err(|error| {
                let retryable = error.is_connect() || error.is_timeout() || error.is_request();
                if retryable {
                    Interrupted::new(
                        "openai-compat: request interrupted",
                        anyhow::Error::new(error),
                        true,
                    )
                    .into()
                } else {
                    anyhow::Error::new(error).context("openai-compat: request failed")
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            let detail = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.text())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
                .chars()
                .take(600)
                .collect::<String>();
            let status_detail = if detail.is_empty() {
                format!("{status}")
            } else {
                format!("{status}: {detail}")
            };
            if status.is_server_error()
                || matches!(
                    status,
                    reqwest::StatusCode::REQUEST_TIMEOUT | reqwest::StatusCode::TOO_MANY_REQUESTS
                )
            {
                return Err(Interrupted::new(
                    "openai-compat: request interrupted",
                    anyhow::anyhow!(status_detail),
                    true,
                )
                .into());
            }
            return Err(anyhow::anyhow!("openai-compat: {status_detail}"));
        }

        let acc = wire::Accumulator::new(req.model, started).with_request_tools(&req);
        read_stream(
            acc,
            response
                .bytes_stream()
                .map(|part| part.context("openai-compat: stream broke")),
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
    let mut parser = sse::Parser::new()
        .with_label("openai-compat")
        .with_done(sse::DoneSentinel::Pass);
    let mut interrupted = None;
    loop {
        let chunk = match tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(error))) => {
                interrupted = Some(error);
                break;
            }
            Ok(None) => break,
            Err(_) => {
                interrupted = Some(anyhow::anyhow!(
                    "no response data for {} seconds",
                    READ_IDLE_TIMEOUT.as_secs()
                ));
                break;
            }
        };
        if parser.push_until(&chunk, |payload| {
            let data = payload.trim();
            if data == "[DONE]" {
                acc.mark_done();
                return Ok(true);
            }
            accept_payload(&mut acc, data, tx)?;
            Ok(false)
        })? {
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
            interrupted.get_or_insert(error);
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    for payload in final_payloads {
        let data = payload.trim();
        if data == "[DONE]" {
            acc.mark_done();
            return acc.finish();
        }
        match serde_json::from_str::<serde_json::Value>(data) {
            Ok(value) => acc.event(&value, tx)?,
            Err(error) if error.is_eof() => {
                interrupted.get_or_insert_with(|| error.into());
                break;
            }
            Err(_) => {
                accept_payload(&mut acc, data, tx)?;
            }
        }
    }
    if acc.has_terminal_failure() {
        return acc.finish();
    }
    let cause = interrupted.unwrap_or_else(|| anyhow::anyhow!("stream ended before [DONE]"));
    if let Some(failure) = acc.measured_interruption(format!("openai-compat: stream interrupted: {cause:#}")) {
        return Err(failure);
    }
    Err(Interrupted::new("openai-compat: stream interrupted", cause, true).into())
}

fn accept_payload(acc: &mut wire::Accumulator, data: &str, tx: &EventTx) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let value = serde_json::from_str(data).context("openai-compat: invalid stream event")?;
    acc.event(&value, tx)
}
