//! Kimi Code subscription provider.
//!
//! Kimi Code Console keys are intended for third-party coding agents and spend
//! the same subscription quota as Kimi's own clients. This provider uses that
//! supported, revocable credential instead of borrowing browser or CLI OAuth
//! state.

mod quota;
pub mod wire;

#[cfg(test)]
mod quota_tests;
#[cfg(test)]
mod settings_tests;

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::headers::HeaderTemplates;
use bruh_core::provider::{
    EffortOptions, Interrupted, Provider, Request, Response, ResponseFailure, RetryDeadline,
    is_retryable_interrupted, parse_retry_after_secs, retry_deadline, sse,
};
use futures_util::StreamExt;

pub const DEFAULT_BASE_URL: &str = "https://api.kimi.ai/coding/v1";
pub const DEFAULT_MODEL: &str = "k3";
/// Kimi Code asks third-party tools to identify themselves truthfully in the
/// User-Agent; this one is bruh's own.
pub(crate) const USER_AGENT: &str = concat!("bruh/", env!("CARGO_PKG_VERSION"));
/// TCP/TLS connect timeout for inference, catalog, and quota HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-chunk SSE read-idle timeout while streaming `/chat/completions`.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Total request timeout for fetching `/models`.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
/// Server `Retry-After` integer-second delays above this are treated as
/// limits to report rather than wait out.
const MAX_RETRY_ADVICE: Duration = Duration::from_secs(300);
/// Maximum non-2xx HTTP error response bytes read before truncating diagnostics.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Construction settings for one Kimi Code provider instance.
///
/// Omitted fields retain [`KimiCode::new`]'s environment-backed defaults.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// An absolute HTTP(S) API URL; trailing slashes are removed.
    pub base_url: Option<String>,
    /// A Kimi Code Console key; explicit blank values are rejected.
    pub api_key: Option<String>,
    /// The default model for this instance.
    pub model: Option<String>,
    /// Headers sent on every completion request. A value may use
    /// `{conversation_id}`; see [`HeaderTemplates`].
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEntry {
    id: String,
    window: u64,
    efforts: Vec<String>,
    default_effort: Option<String>,
    thinking: bool,
}

pub struct KimiCode {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    default_model: String,
    extra_headers: HeaderTemplates,
    models: tokio::sync::Mutex<Option<Vec<ModelEntry>>>,
    quota_cache: bruh_core::provider::quota::QuotaCache<[u8; 32]>,
    /// Why the last catalog load failed; see [`Provider::catalog_error`].
    catalog_error: std::sync::Mutex<Option<String>>,
}

impl KimiCode {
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
            base_url: std::env::var("KIMI_CODE_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_BASE_URL.into())
                .trim_end_matches('/')
                .into(),
            api_key: std::env::var("KIMI_CODE_API_KEY")
                .ok()
                .filter(|key| !key.is_empty()),
            default_model: std::env::var("KIMI_CODE_MODEL")
                .unwrap_or_else(|_| DEFAULT_MODEL.into()),
            extra_headers: HeaderTemplates::default(),
            models: tokio::sync::Mutex::new(None),
            quota_cache: bruh_core::provider::quota::QuotaCache::new(),
            catalog_error: std::sync::Mutex::new(None),
        }
    }

    /// Validate explicit settings and apply them to the ambient defaults.
    ///
    /// Validation is local: no catalog, credential, or quota request is made.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        for (field, value) in [
            ("base_url", settings.base_url.as_deref()),
            ("api_key", settings.api_key.as_deref()),
            ("model", settings.model.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                bail!("kimi-code: `{field}` must not be blank");
            }
        }
        if let Some(base_url) = &settings.base_url {
            let url = reqwest::Url::parse(base_url)
                .context("kimi-code: `base_url` must be an absolute HTTP(S) URL")?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                bail!("kimi-code: `base_url` must be an absolute HTTP(S) URL");
            }
        }

        let extra_headers = HeaderTemplates::parse(&settings.extra_headers, &["user-agent"])
            .context("kimi-code")?;
        let mut provider = Self::new();
        provider.extra_headers = extra_headers;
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
        let request = request.header(reqwest::header::USER_AGENT, USER_AGENT);
        match &self.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    async fn fetch_catalog(&self) -> Result<Vec<ModelEntry>> {
        let response = self
            .authorized(self.http.get(format!("{}/models", self.base_url)))
            .timeout(CATALOG_TIMEOUT)
            .send()
            .await
            .context("kimi-code: model catalog request failed")?;
        let status = response.status();
        if !status.is_success() {
            let detail = bruh_core::provider::error_body_message(
                &error_body(response).await,
                &[self.api_key.as_deref().unwrap_or_default()],
            );
            let hint = if matches!(status.as_u16(), 401 | 403) {
                "; create or replace KIMI_CODE_API_KEY at https://www.kimi.ai/code/console"
            } else {
                ""
            };
            bail!("kimi-code: model catalog returned {status}: {detail}{hint}");
        }
        let body: serde_json::Value = response
            .json()
            .await
            .context("kimi-code: model catalog was not JSON")?;
        let models = parse_catalog(&body)?;
        if models.is_empty() {
            bail!("kimi-code: model catalog listed no usable models");
        }
        Ok(models)
    }

    async fn catalog(&self) -> Vec<ModelEntry> {
        if let Some(models) = self.models.lock().await.as_ref() {
            return models.clone();
        }
        let models = match self.fetch_catalog().await {
            Ok(models) => models,
            Err(error) => {
                // Remembered under the catalog's lock, and only when no
                // concurrent load has succeeded.
                let cached = self.models.lock().await;
                if cached.is_none() {
                    self.remember_catalog_error(Some(format!("{error:#}")));
                }
                return Vec::new();
            }
        };
        let mut cached = self.models.lock().await;
        self.remember_catalog_error(None);
        if let Some(existing) = cached.as_ref() {
            return existing.clone();
        }
        *cached = Some(models.clone());
        models
    }

    fn remember_catalog_error(&self, error: Option<String>) {
        *self
            .catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }

    async fn model(&self, id: &str) -> Option<ModelEntry> {
        self.catalog()
            .await
            .into_iter()
            .find(|model| model.id == id)
    }
}

impl Default for KimiCode {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for KimiCode {
    fn name(&self) -> &str {
        wire::PROVIDER
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn models(&self) -> Vec<String> {
        let models: Vec<String> = self.catalog().await.into_iter().map(|m| m.id).collect();
        if models.is_empty() {
            vec![self.default_model.clone()]
        } else {
            models
        }
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        self.model(model).await.map(|model| model.window)
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.model(model)
            .await
            .map(|model| EffortOptions {
                levels: model.efforts,
                default: model.default_effort,
            })
            .unwrap_or_default()
    }

    /// Set when `/models` fails, with the status, Moonshot's message and, for
    /// a refused key, where to replace it; cleared by a successful load.
    fn catalog_error(&self) -> Option<String> {
        self.catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn ready(&self) -> Result<()> {
        if self.api_key.as_deref().is_some_and(|key| !key.is_empty()) {
            Ok(())
        } else {
            bail!(
                "kimi-code: KIMI_CODE_API_KEY is not set; create a Kimi Code key at \
                 https://www.kimi.ai/code/console (it uses subscription quota)"
            )
        }
    }

    async fn quota(
        &self,
        refresh: bruh_core::provider::quota::QuotaRefresh,
    ) -> bruh_core::provider::quota::QuotaReport {
        self.subscription_quota(refresh).await
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        is_retryable_interrupted(error)
    }

    fn retry_at(&self, error: &anyhow::Error) -> Option<tokio::time::Instant> {
        retry_deadline(error)
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.validate_output(&req.output)?;
        let started = Instant::now();
        let thinking = self
            .model(req.model)
            .await
            .is_none_or(|model| model.thinking);
        let body = wire::request_body(&req, thinking);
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
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                let retryable = error.is_connect() || error.is_timeout() || error.is_request();
                let cause = anyhow::Error::new(error);
                anyhow::Error::new(Interrupted::new(
                    "kimi-code: request interrupted",
                    cause,
                    retryable,
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            let advice = retry_after(response.headers());
            let mut detail = error_detail(response).await;
            if let Some(key) = &self.api_key
                && !key.is_empty()
            {
                detail = detail.replace(key, "[redacted]");
            }
            return Err(http_failure(status, &detail, advice));
        }

        let accumulator = wire::Accumulator::new(req.model, started).with_request_tools(&req);
        read_stream(
            accumulator,
            response.bytes_stream().map(|part| part.map_err(Into::into)),
            tx,
            READ_IDLE_TIMEOUT,
        )
        .await
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()
        .and_then(parse_retry_after_secs)
}

async fn error_detail(response: reqwest::Response) -> String {
    String::from_utf8_lossy(&error_body(response).await)
        .trim()
        .chars()
        .take(600)
        .collect()
}

/// At most `MAX_ERROR_BODY` bytes of an error response.
async fn error_body(mut response: reqwest::Response) -> Vec<u8> {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY.saturating_sub(bytes.len());
        if remaining == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if bytes.len() >= MAX_ERROR_BODY {
            break;
        }
    }
    bytes
}

fn http_failure(
    status: reqwest::StatusCode,
    detail: &str,
    advice: Option<Duration>,
) -> anyhow::Error {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return anyhow::anyhow!(
            "kimi-code: API key refused ({status}); create or replace it at \
             https://www.kimi.ai/code/console. {detail}"
        );
    }
    let status_detail = if detail.is_empty() {
        format!("{status}")
    } else {
        format!("{status}: {detail}")
    };
    let advice = advice.filter(|advice| *advice <= MAX_RETRY_ADVICE);
    let retryable = status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
        || (status == reqwest::StatusCode::TOO_MANY_REQUESTS && advice.is_some());
    let error = if retryable {
        anyhow::Error::new(Interrupted::new(
            "kimi-code: request interrupted",
            anyhow::anyhow!(status_detail),
            true,
        ))
    } else {
        anyhow::anyhow!("kimi-code: {status_detail}")
    };
    match advice {
        Some(advice) => error.context(RetryDeadline::new(
            "kimi-code",
            tokio::time::Instant::now() + advice,
        )),
        None => error,
    }
}

fn sse_parser() -> sse::Parser {
    sse::Parser::new()
        .with_label("kimi-code")
        .with_done(sse::DoneSentinel::Stop)
}

async fn read_stream(
    mut accumulator: wire::Accumulator,
    stream: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Send,
    tx: &EventTx,
    idle_timeout: Duration,
) -> Result<Response> {
    futures_util::pin_mut!(stream);
    let mut parser = sse_parser();
    let mut interrupted = None;
    loop {
        let chunk = match tokio::time::timeout(idle_timeout, stream.next()).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                interrupted = Some(anyhow::anyhow!(
                    "no response data for {} seconds",
                    idle_timeout.as_secs()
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
            let value =
                serde_json::from_str(&payload).context("kimi-code: invalid stream event")?;
            accumulator.event(&value, tx)?;
            Ok(false)
        })? {
            break;
        }
    }
    if !parser.is_done() {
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
            match serde_json::from_str::<serde_json::Value>(&payload) {
                Ok(value) => accumulator.event(&value, tx)?,
                Err(error) if error.is_eof() => {
                    interrupted.get_or_insert_with(|| error.into());
                    break;
                }
                Err(error) => {
                    return Err(error).context("kimi-code: invalid stream event");
                }
            }
        }
    }
    if !parser.is_done() {
        let cause =
            interrupted.unwrap_or_else(|| anyhow::anyhow!("stream ended without the [DONE] event"));
        if let Some(usage) = accumulator.interruption_usage() {
            return Err(ResponseFailure::new(
                format!("kimi-code: stream interrupted: {cause:#}"),
                usage,
                accumulator.ttft,
            )
            .into());
        }
        return Err(Interrupted::new("kimi-code: stream interrupted", cause, true).into());
    }

    let usage = accumulator.usage;
    let ttft = accumulator.ttft;
    let items = accumulator.finish()?;
    Ok(Response { items, usage, ttft })
}

fn parse_catalog(body: &serde_json::Value) -> Result<Vec<ModelEntry>> {
    let Some(entries) = body["data"].as_array() else {
        bail!("kimi-code: model catalog has no data array");
    };
    entries
        .iter()
        .map(|entry| {
            let id = entry["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("kimi-code: catalog model has no id")?;
            let window = entry["context_length"]
                .as_u64()
                .filter(|window| *window > 0)
                .with_context(|| format!("kimi-code: model `{id}` has no context length"))?;
            let effort = entry
                .get("think_efforts")
                .filter(|value| value["support"] == true);
            let efforts = effort
                .and_then(|value| value["valid_efforts"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|level| level.as_str().map(str::to_owned))
                .collect();
            let default_effort = effort
                .and_then(|value| value["default_effort"].as_str())
                .map(str::to_owned);
            let thinking = match entry["supports_thinking_type"].as_str() {
                Some("no") => false,
                Some("only" | "both") => true,
                _ => entry["supports_reasoning"].as_bool().unwrap_or(true),
            };
            Ok(ModelEntry {
                id: id.into(),
                window,
                efforts,
                default_effort,
                thinking,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn an_empty_usage_object_does_not_make_an_interruption_measured() {
        let (tx, _rx) = bruh_core::event::channel();
        for (usage, measured) in [(json!({}), false), (json!({"completion_tokens":0}), true), (json!({"completion_tokens_details":{"reasoning_tokens":2},"prompt_tokens_details":{"cached_tokens":9}}), true)] {
            let payload = bytes::Bytes::from(format!("data: {{\"usage\":{usage}}}\n\n"));
            let error = read_stream(
                wire::Accumulator::new("kimi-code", Instant::now()),
                futures_util::stream::iter([Ok(payload)]),
                &tx,
                Duration::from_secs(1),
            )
            .await
            .err()
            .expect("a missing terminal marker cannot succeed");
            let failure = error.downcast_ref::<ResponseFailure>();
            assert_eq!(failure.is_some(), measured);
            if let Some(failure) = failure {
                assert_eq!(failure.usage(), bruh_core::item::Usage::default());
            }
            assert_eq!(is_retryable_interrupted(&error), !measured);
        }
    }

    #[tokio::test]
    async fn incomplete_streams_preserve_measured_usage() {
        let (tx, _rx) = bruh_core::event::channel();
        let payload = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":5}}\n\n",
        );
        let error = read_stream(
            wire::Accumulator::new("kimi-code", Instant::now()),
            futures_util::stream::iter([Ok(bytes::Bytes::from_static(payload.as_bytes()))]),
            &tx,
            Duration::from_secs(1),
        )
        .await
        .err()
        .expect("a missing terminal marker cannot succeed");
        let failure = error.downcast_ref::<bruh_core::provider::ResponseFailure>().unwrap();
        assert_eq!((failure.usage().input, failure.usage().output), (13, 5));
        assert!(!failure.is_silent());
        assert!(!is_retryable_interrupted(&error));
    }

    #[test]
    fn catalog_carries_live_windows_and_efforts() {
        let models = parse_catalog(&json!({
            "data": [{
                "id": "k3",
                "context_length": 1048576,
                "supports_thinking_type": "only",
                "think_efforts": {
                    "support": true,
                    "valid_efforts": ["low", "high", "max"],
                    "default_effort": "max"
                }
            }]
        }))
        .unwrap();

        assert_eq!(models[0].id, "k3");
        assert_eq!(models[0].window, 1_048_576);
        assert_eq!(models[0].efforts, ["low", "high", "max"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("max"));
        assert!(models[0].thinking);
    }

    #[test]
    fn malformed_catalog_does_not_invent_metadata() {
        assert!(parse_catalog(&json!({ "data": [{ "id": "k3" }] })).is_err());
        assert!(parse_catalog(&json!({})).is_err());
    }

    #[test]
    fn a_configured_key_is_ready() {
        let provider = KimiCode::new().with_api_key("sk-test");
        assert!(provider.ready().is_ok());
    }

    #[test]
    fn a_recorded_k3_stream_decodes_reasoning_text_and_usage() {
        let (tx, _) = bruh_core::event::channel();
        let mut parser = sse_parser();
        let mut accumulator = wire::Accumulator::new("k3", std::time::Instant::now());
        let fixture = include_bytes!("../tests/fixtures/k3-text.sse");

        // One byte at a time is deliberately meaner than TCP normally is.
        for byte in fixture.chunks(1) {
            for payload in parser.push(&bytes::Bytes::copy_from_slice(byte)).unwrap() {
                accumulator
                    .event(&serde_json::from_str(&payload).unwrap(), &tx)
                    .unwrap();
            }
        }
        for payload in parser.finish().unwrap() {
            accumulator
                .event(&serde_json::from_str(&payload).unwrap(), &tx)
                .unwrap();
        }

        assert!(parser.is_done());
        assert_eq!(accumulator.usage.input, 93);
        assert_eq!(accumulator.usage.output, 38);
        assert_eq!(accumulator.usage.reasoning, 20);
        let items = accumulator.finish().unwrap();
        assert!(matches!(
            &items[0],
            bruh_core::item::Item::Reasoning { text, opaque: Some(_), .. }
                if text.starts_with("The user explicitly")
        ));
        assert!(matches!(
            &items[1],
            bruh_core::item::Item::Message {
                role: bruh_core::item::Role::Assistant,
                text,
                ..
            } if text == "FIXTURE_OK"
        ));
    }

    #[test]
    fn http_failure_classifies_retryable_statuses_and_short_retry_after() {
        let provider = KimiCode::new();
        for status in [408, 500, 502, 503, 504] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let err = http_failure(status, "busy", None);
            assert!(provider.is_retryable(&err), "{status}");
            assert!(provider.retry_at(&err).is_none());
        }
        for status in [400, 401, 403, 404, 429] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let err = http_failure(status, "nope", None);
            assert!(!provider.is_retryable(&err), "{status}");
        }
        let short_429 = http_failure(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "slow down",
            Some(Duration::from_secs(5)),
        );
        assert!(provider.is_retryable(&short_429));
        assert!(provider.retry_at(&short_429).is_some());

        let long_429 = http_failure(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "quota",
            Some(Duration::from_secs(3600)),
        );
        assert!(!provider.is_retryable(&long_429));
        assert!(provider.retry_at(&long_429).is_none());
    }

    #[tokio::test]
    async fn idle_and_truncated_streams_are_retryable_interruptions() {
        let provider = KimiCode::new();
        let (tx, _rx) = bruh_core::event::channel();

        let err = read_stream(
            wire::Accumulator::new("k3", Instant::now()),
            futures_util::stream::empty::<Result<bytes::Bytes>>(),
            &tx,
            Duration::from_secs(1),
        )
        .await
        .err()
        .unwrap();
        assert!(provider.is_retryable(&err), "{err:#}");
        assert_eq!(
            format!("{err:#}"),
            "kimi-code: stream interrupted: stream ended without the [DONE] event"
        );

        let err = read_stream(
            wire::Accumulator::new("k3", Instant::now()),
            futures_util::stream::pending::<Result<bytes::Bytes>>(),
            &tx,
            Duration::from_millis(10),
        )
        .await
        .err()
        .unwrap();
        assert!(provider.is_retryable(&err), "{err:#}");
        assert_eq!(
            format!("{err:#}"),
            "kimi-code: stream interrupted: no response data for 0 seconds"
        );

        let err = http_failure(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "backend overloaded",
            None,
        );
        assert!(provider.is_retryable(&err), "{err:#}");
        assert_eq!(
            format!("{err:#}"),
            "kimi-code: request interrupted: 503 Service Unavailable: backend overloaded"
        );
    }

    #[tokio::test]
    async fn unreachable_connection_is_retryable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let mut provider = KimiCode::new().with_base_url(url).with_api_key("sk-test");
        provider.http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        // Seed catalog so stream skips /models.
        *provider.models.lock().await = Some(vec![ModelEntry {
            id: "k3".into(),
            window: 1000,
            efforts: vec![],
            default_effort: None,
            thinking: true,
        }]);
        let (tx, _rx) = bruh_core::event::channel();
        let err = provider
            .stream(
                Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: "k3",
                    effort: None,
                    system: "",
                    items: &[],
                    tools: &[],
                },
                &tx,
            )
            .await
            .err()
            .unwrap();
        assert!(provider.is_retryable(&err), "{err:#}");
        let rendered = format!("{err:#}");
        assert!(
            rendered.starts_with("kimi-code: request interrupted: "),
            "{rendered}"
        );
        assert_eq!(
            rendered.matches("error sending request").count(),
            1,
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn a_refused_catalog_reports_why_until_a_load_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (status, body) in [
                (
                    "401 Unauthorized",
                    include_str!("../tests/fixtures/catalog_401.json"),
                ),
                (
                    "200 OK",
                    r#"{"data":[{"id":"listed","context_length":1000}]}"#,
                ),
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let mut provider = KimiCode::new().with_base_url(url).with_api_key("revoked");
        provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
        assert!(provider.catalog().await.is_empty());
        assert_eq!(
            provider.catalog_error().as_deref(),
            Some(
                "kimi-code: model catalog returned 401 Unauthorized: Invalid Authentication; \
                 create or replace KIMI_CODE_API_KEY at https://www.kimi.ai/code/console"
            )
        );
        assert_eq!(provider.catalog().await.len(), 1);
        assert_eq!(provider.catalog_error(), None);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn catalog_does_not_hold_lock_across_slow_fetch() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx_accept, rx_accept) = tokio::sync::oneshot::channel();
        let (tx_release, rx_release) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = tx_accept.send(());
            let _ = rx_release.recv_timeout(Duration::from_secs(5));
        });
        let mut provider = KimiCode::new().with_base_url(url);
        provider.http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        let fetch = provider.catalog();
        let lock_probe = async {
            tokio::time::timeout(Duration::from_secs(2), rx_accept)
                .await
                .unwrap()
                .unwrap();
            let guard = tokio::time::timeout(Duration::from_millis(200), provider.models.lock())
                .await
                .expect("models lock must not be held during fetch_catalog");
            drop(guard);
            let _ = tx_release.send(());
        };
        let (models, ()) = tokio::join!(fetch, lock_probe);
        assert!(models.is_empty());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn history_only_escaped_tool_name_decodes_to_neutral_name() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let neutral = "server.tool";
        let escaped = wire::wire_tool_name(neutral);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "c2",
                            "function": { "name": escaped, "arguments": "{}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        });

        let mut provider = KimiCode::new().with_base_url(url).with_api_key("sk-test");
        provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
        *provider.models.lock().await = Some(vec![ModelEntry {
            id: "k3".into(),
            window: 1000,
            efforts: vec![],
            default_effort: None,
            thinking: true,
        }]);

        let items = [
            bruh_core::item::Item::ToolCall {
                id: "c1".into(),
                name: neutral.into(),
                args: "{}".into(),
                opaque: None,
            },
            bruh_core::item::Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "c1".into(),
                output: "ok".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];
        let (tx, _rx) = bruh_core::event::channel();
        let response = provider
            .stream(
                Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: "k3",
                    effort: None,
                    system: "",
                    items: &items,
                    tools: &[],
                },
                &tx,
            )
            .await
            .unwrap();
        server.await.unwrap();

        assert!(
            response.items.iter().any(|item| matches!(
                item,
                bruh_core::item::Item::ToolCall { name, .. } if name == neutral
            )),
            "expected decoded neutral name `{neutral}`, got {:?}",
            response.items
        );
    }
}
