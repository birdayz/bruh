//! DeepSeek API provider.
//!
//! DeepSeek speaks OpenAI Chat Completions with two differences that matter
//! here: thinking mode returns `reasoning_content`, which must be handed back on
//! every assistant turn of a request that carries tools, and its catalog lists
//! bare ids without windows or capabilities. See `README.md`.

pub mod wire;

#[cfg(test)]
mod settings_tests;

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::headers::HeaderTemplates;
use bruh_core::provider::{
    EffortOptions, Interrupted, Provider, Request, Response, RetryDeadline,
    is_retryable_interrupted, parse_retry_after_secs, retry_deadline, sse,
};
use futures_util::StreamExt;

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEFAULT_MODEL: &str = "deepseek-v4-pro";
/// Used only when the catalog is unreachable or omits a model's window.
const FALLBACK_WINDOW: u64 = 1_048_576;
/// Used only when the catalog omits a model's efforts.
const FALLBACK_EFFORTS: &[&str] = &["low", "high", "max"];
const FALLBACK_DEFAULT_EFFORT: &str = "high";
/// TCP/TLS connect timeout for inference and catalog requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-chunk SSE read-idle timeout. DeepSeek sends `: keep-alive` comments
/// while a request is queued, which count as data.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Total request timeout for fetching `/models`.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
/// `Retry-After` delays above this are reported rather than waited out.
const MAX_RETRY_ADVICE: Duration = Duration::from_secs(300);
/// Maximum non-2xx HTTP error response bytes read for diagnostics.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Construction settings for one DeepSeek provider instance.
///
/// Omitted fields retain [`DeepSeek::new`]'s environment-backed defaults.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// An absolute HTTP(S) API URL; trailing slashes are removed.
    pub base_url: Option<String>,
    /// A DeepSeek platform API key; explicit blank values are rejected.
    pub api_key: Option<String>,
    /// The default model for this instance.
    pub model: Option<String>,
    /// Headers sent on every completion request. A value may use
    /// `{conversation_id}`; see [`HeaderTemplates`].
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

/// One `GET /models` entry. DeepSeek's catalog carries the window, input
/// modalities and effort levels per model.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEntry {
    id: String,
    name: Option<String>,
    window: Option<u64>,
    max_output: Option<u64>,
    vision: bool,
    efforts: Vec<String>,
    default_effort: Option<String>,
}

pub struct DeepSeek {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    default_model: String,
    extra_headers: HeaderTemplates,
    models: tokio::sync::Mutex<Option<Vec<ModelEntry>>>,
}

impl DeepSeek {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .use_rustls_tls()
                .tls_built_in_root_certs(false)
                .tls_built_in_webpki_certs(true)
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_IDLE_TIMEOUT)
                .user_agent(concat!("bruh/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("Client::new()"),
            base_url: std::env::var("DEEPSEEK_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_BASE_URL.into())
                .trim_end_matches('/')
                .into(),
            api_key: std::env::var("DEEPSEEK_API_KEY")
                .ok()
                .filter(|key| !key.is_empty()),
            default_model: std::env::var("DEEPSEEK_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into()),
            extra_headers: HeaderTemplates::default(),
            models: tokio::sync::Mutex::new(None),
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
                bail!("deepseek: `{field}` must not be blank");
            }
        }
        if let Some(base_url) = &settings.base_url {
            let url = reqwest::Url::parse(base_url)
                .context("deepseek: `base_url` must be an absolute HTTP(S) URL")?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                bail!("deepseek: `base_url` must be an absolute HTTP(S) URL");
            }
        }

        let extra_headers =
            HeaderTemplates::parse(&settings.extra_headers, &["user-agent"]).context("deepseek")?;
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
            .context("deepseek: model catalog request failed")?;
        let status = response.status();
        if !status.is_success() {
            let detail = error_detail(response).await;
            bail!("deepseek: model catalog returned {status}: {detail}");
        }
        let body: serde_json::Value = response
            .json()
            .await
            .context("deepseek: model catalog was not JSON")?;
        parse_catalog(&body)
    }

    async fn catalog(&self) -> Vec<ModelEntry> {
        if let Some(models) = self.models.lock().await.as_ref() {
            return models.clone();
        }
        // The lock is not held across the fetch.
        let Ok(models) = self.fetch_catalog().await else {
            return Vec::new();
        };
        let mut cached = self.models.lock().await;
        if let Some(existing) = cached.as_ref() {
            return existing.clone();
        }
        *cached = Some(models.clone());
        models
    }

    async fn model(&self, id: &str) -> Option<ModelEntry> {
        self.catalog()
            .await
            .into_iter()
            .find(|model| model.id == id)
    }

    /// Whether `model` takes images: from the catalog's `input_modalities`;
    /// without a catalog entry, only Flash is known to.
    async fn shape(&self, model: &str) -> wire::Shape {
        let entry = self.model(model).await;
        wire::Shape {
            vision: match &entry {
                Some(entry) => entry.vision,
                None => model.contains("flash"),
            },
            max_output: entry.and_then(|entry| entry.max_output),
        }
    }
}

impl Default for DeepSeek {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for DeepSeek {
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

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.model(model).await.and_then(|entry| entry.name)
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        match self.model(model).await {
            Some(entry) => entry.window.or(Some(FALLBACK_WINDOW)),
            None => model.starts_with("deepseek").then_some(FALLBACK_WINDOW),
        }
    }

    /// The catalog's levels, plus `none`, which is ours: thinking off.
    async fn effort_options(&self, model: &str) -> EffortOptions {
        let (mut levels, default) = match self.model(model).await {
            Some(entry) if !entry.efforts.is_empty() => (entry.efforts, entry.default_effort),
            _ => (
                FALLBACK_EFFORTS.iter().map(|l| (*l).to_string()).collect(),
                Some(FALLBACK_DEFAULT_EFFORT.into()),
            ),
        };
        levels.insert(0, wire::NO_THINKING.into());
        EffortOptions { levels, default }
    }

    fn ready(&self) -> Result<()> {
        if self.api_key.as_deref().is_some_and(|key| !key.is_empty()) {
            Ok(())
        } else {
            bail!(
                "deepseek: no API key; set DEEPSEEK_API_KEY or providers.deepseek.<name>.api_key \
                 (create one at https://platform.deepseek.com/api_keys)"
            )
        }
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
        let body = wire::request_body(&req, self.shape(req.model).await);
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
                anyhow::Error::new(Interrupted::new(
                    "deepseek: request interrupted",
                    anyhow::Error::new(error),
                    retryable,
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            let advice = retry_after(response.headers());
            let mut detail = error_detail(response).await;
            if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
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

async fn error_detail(mut response: reqwest::Response) -> String {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY.saturating_sub(bytes.len());
        if remaining == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    String::from_utf8_lossy(&bytes)
        .trim()
        .chars()
        .take(600)
        .collect()
}

fn http_failure(
    status: reqwest::StatusCode,
    detail: &str,
    advice: Option<Duration>,
) -> anyhow::Error {
    match status.as_u16() {
        401 => {
            return anyhow::anyhow!(
                "deepseek: API key refused ({status}); create or replace it at \
                 https://platform.deepseek.com/api_keys. {detail}"
            );
        }
        402 => {
            return anyhow::anyhow!(
                "deepseek: insufficient balance ({status}); top up at \
                 https://platform.deepseek.com/top_up. {detail}"
            );
        }
        _ => {}
    }
    let status_detail = if detail.is_empty() {
        format!("{status}")
    } else {
        format!("{status}: {detail}")
    };
    // DeepSeek's 429 is a concurrency limit, not a spent allowance: it clears
    // as soon as in-flight requests finish, so it is retried even unadvised.
    let advice = advice.filter(|advice| *advice <= MAX_RETRY_ADVICE);
    let retryable = matches!(status.as_u16(), 408 | 429) || status.is_server_error();
    let error = if retryable {
        anyhow::Error::new(Interrupted::new(
            "deepseek: request interrupted",
            anyhow::anyhow!(status_detail),
            true,
        ))
    } else {
        anyhow::anyhow!("deepseek: {status_detail}")
    };
    match advice {
        Some(advice) if retryable => error.context(RetryDeadline::new(
            "deepseek",
            tokio::time::Instant::now() + advice,
        )),
        _ => error,
    }
}

fn sse_parser() -> sse::Parser {
    sse::Parser::new()
        .with_label("deepseek")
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
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(error))) => {
                interrupted = Some(error);
                break;
            }
            Ok(None) => break,
            Err(_) => {
                interrupted = Some(anyhow::anyhow!(
                    "no response data for {} seconds",
                    idle_timeout.as_secs()
                ));
                break;
            }
        };
        if parser.push_until(&chunk, |payload| {
            let value = serde_json::from_str(&payload).context("deepseek: invalid stream event")?;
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
                Err(error) => return Err(error).context("deepseek: invalid stream event"),
            }
        }
    }
    if !parser.is_done() {
        let cause =
            interrupted.unwrap_or_else(|| anyhow::anyhow!("stream ended without the [DONE] event"));
        return Err(Interrupted::new("deepseek: stream interrupted", cause, true).into());
    }

    let usage = accumulator.usage;
    let ttft = accumulator.ttft;
    let items = accumulator.finish()?;
    Ok(Response { items, usage, ttft })
}

fn parse_catalog(body: &serde_json::Value) -> Result<Vec<ModelEntry>> {
    let Some(entries) = body["data"].as_array() else {
        bail!("deepseek: model catalog has no data array");
    };
    let strings = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    let models: Vec<ModelEntry> = entries
        .iter()
        .filter_map(|entry| {
            let id = entry["id"].as_str().filter(|id| !id.is_empty())?;
            Some(ModelEntry {
                id: id.into(),
                name: entry["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .map(Into::into),
                window: entry["context_window"].as_u64().filter(|w| *w > 0),
                max_output: entry["max_output_tokens"].as_u64().filter(|n| *n > 0),
                vision: strings(&entry["input_modalities"])
                    .iter()
                    .any(|m| m == "image"),
                efforts: strings(&entry["effort"]["supported_levels"]),
                default_effort: entry["effort"]["default_level"].as_str().map(Into::into),
            })
        })
        .collect();
    if models.is_empty() {
        bail!("deepseek: model catalog listed no models");
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shape recorded from the live catalog on 2026-12-05.
    #[test]
    fn catalog_carries_windows_modalities_and_efforts() {
        let models = parse_catalog(&json!({"object":"list","data":[
            {"id":"deepseek-flash","object":"model","owned_by":"deepseek","name":"DeepSeek-V4.1-Flash",
             "context_window":1048576,"max_output_tokens":393216,"input_modalities":["text","image"],
             "output_modalities":["text"],"effort":{"supported_levels":["low","high","max"],"default_level":"high"}},
            {"id":"deepseek-v4-pro","object":"model","owned_by":"deepseek","name":"DeepSeek-V4-Pro",
             "context_window":1048576,"input_modalities":["text"]},
            {"id":"bare"},
        ]}))
        .unwrap();
        assert_eq!(models[0].window, Some(1_048_576));
        assert_eq!(models[0].max_output, Some(393_216));
        assert_eq!(models[1].max_output, None);
        assert!(models[0].vision);
        assert_eq!(models[0].efforts, ["low", "high", "max"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("high"));
        assert_eq!(models[1].name.as_deref(), Some("DeepSeek-V4-Pro"));
        assert!(!models[1].vision);
        assert!(models[1].efforts.is_empty());
        assert_eq!(models[2].window, None);
        assert!(parse_catalog(&json!({"data":[]})).is_err());
        assert!(parse_catalog(&json!({})).is_err());
    }

    #[test]
    fn readiness_needs_a_key() {
        let provider = DeepSeek::new().with_api_key("sk-test");
        assert!(provider.ready().is_ok());
    }

    #[tokio::test]
    async fn efforts_and_vision_come_from_the_catalog() {
        let provider = DeepSeek::new();
        *provider.models.lock().await = Some(vec![ModelEntry {
            id: "deepseek-v4-pro".into(),
            name: None,
            window: Some(1000),
            max_output: Some(4096),
            vision: false,
            efforts: vec!["low".into(), "max".into()],
            default_effort: Some("max".into()),
        }]);
        let options = provider.effort_options("deepseek-v4-pro").await;
        assert_eq!(options.levels, ["none", "low", "max"]);
        assert_eq!(options.default.as_deref(), Some("max"));
        assert_eq!(provider.context_window("deepseek-v4-pro").await, Some(1000));
        assert!(!provider.shape("deepseek-v4-pro").await.vision);
        assert_eq!(provider.shape("deepseek-v4-pro").await.max_output, Some(4096));
        assert_eq!(provider.shape("deepseek-flash").await.max_output, None);
        // Not in the catalog: only Flash is known to take images.
        assert!(provider.shape("deepseek-flash").await.vision);
    }

    #[test]
    fn http_failures_classify() {
        let provider = DeepSeek::new();
        for status in [408, 429, 500, 503] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            assert!(
                provider.is_retryable(&http_failure(status, "busy", None)),
                "{status}"
            );
        }
        for status in [400, 401, 402, 422] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            assert!(
                !provider.is_retryable(&http_failure(status, "nope", None)),
                "{status}"
            );
        }
        let advised = http_failure(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "slow down",
            Some(Duration::from_secs(5)),
        );
        assert!(provider.retry_at(&advised).is_some());
        let balance = http_failure(reqwest::StatusCode::PAYMENT_REQUIRED, "", None);
        assert!(format!("{balance:#}").contains("insufficient balance"));
    }

    /// Keep-alive comments arrive while a request is queued and are not events.
    #[tokio::test]
    async fn a_stream_with_keepalives_decodes() {
        let sse = concat!(
            ": keep-alive\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n",
            "data: [DONE]\n\n",
        );
        let (tx, _rx) = bruh_core::event::channel();
        let chunks: Vec<Result<bytes::Bytes>> = sse
            .as_bytes()
            .chunks(7)
            .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
            .collect();
        let response = read_stream(
            wire::Accumulator::new("deepseek-v4-pro", Instant::now()),
            futures_util::stream::iter(chunks),
            &tx,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(response.usage.input, 10);
        assert_eq!(response.items.len(), 2);
    }

    #[tokio::test]
    async fn a_truncated_stream_is_a_retryable_interruption() {
        let provider = DeepSeek::new();
        let (tx, _rx) = bruh_core::event::channel();
        let err = read_stream(
            wire::Accumulator::new("deepseek-v4-pro", Instant::now()),
            futures_util::stream::empty::<Result<bytes::Bytes>>(),
            &tx,
            Duration::from_secs(1),
        )
        .await
        .err()
        .unwrap();
        assert!(provider.is_retryable(&err), "{err:#}");
    }
}
