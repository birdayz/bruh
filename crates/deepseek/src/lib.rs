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
    EffortOptions, Interrupted, Provider, Request, RequestLimits, Response, ResponseFailure,
    RetryDeadline, is_retryable_interrupted, parse_retry_after_secs, retry_deadline, sse,
};
use futures_util::StreamExt;

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEFAULT_MODEL: &str = "deepseek-v4-pro";
/// Default per-request reply budget, including thinking. See the provider README.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 128_000;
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
/// The models DeepInfra was seen to refuse a 31st image for (README, Request limits).
const DEEPINFRA_IMAGE_LIMITED: [&str; 3] = [
    "deepseek-ai/DeepSeek-V4.1-Flash",
    "zai-org/GLM-5.3-Flash",
    "thinkingmachines/Inkling-2-Mini",
];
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
    /// Per-request `max_tokens`, including thinking. Defaults to 128,000;
    /// the provider sends at most the model's advertised output limit.
    pub max_output_tokens: Option<u64>,
}

/// One `GET /models` entry. DeepSeek's catalog carries the window, input
/// modalities and effort levels per model; DeepInfra's only the window and
/// tags.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEntry {
    id: String,
    name: Option<String>,
    window: Option<u64>,
    max_output: Option<u64>,
    /// `None` when the entry says nothing about input modalities.
    vision: Option<bool>,
    efforts: Vec<String>,
    default_effort: Option<String>,
}

pub struct DeepSeek {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    default_model: String,
    extra_headers: HeaderTemplates,
    /// An explicit instance budget in place of `DEFAULT_MAX_OUTPUT_TOKENS`.
    max_output: Option<u64>,
    models: tokio::sync::Mutex<Option<Vec<ModelEntry>>>,
    /// Why the last catalog load failed; see [`Provider::catalog_error`].
    catalog_error: std::sync::Mutex<Option<String>>,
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
            max_output: None,
            models: tokio::sync::Mutex::new(None),
            catalog_error: Default::default(),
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

        if settings.max_output_tokens == Some(0) {
            bail!("deepseek: `max_output_tokens` must be positive");
        }

        let extra_headers =
            HeaderTemplates::parse(&settings.extra_headers, &["user-agent"]).context("deepseek")?;
        let mut provider = Self::new();
        provider.extra_headers = extra_headers;
        provider.max_output = settings.max_output_tokens;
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
            let detail = bruh_core::provider::error_body_message(
                &error_body(response).await,
                &[self.api_key.as_deref().unwrap_or_default()],
            );
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(http_failure(status, &detail, None));
            }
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
        let fetched = self.fetch_catalog().await;
        let mut cached = self.models.lock().await;
        let failure = match &fetched {
            Err(error) if cached.is_none() => Some(format!("{error:#}")),
            _ => None,
        };
        *self.catalog_error.lock().unwrap() = failure;
        let Ok(models) = fetched else {
            return Vec::new();
        };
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

    /// Whether `model` takes images: from the catalog's `input_modalities`
    /// (or tags); where it says nothing, only Flash is known to. The reply
    /// limit is the instance budget, clamped to the model limit when known.
    async fn shape(&self, model: &str) -> wire::Shape {
        let entry = self.model(model).await;
        let budget = self.max_output.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        wire::Shape {
            vision: entry
                .as_ref()
                .and_then(|entry| entry.vision)
                .unwrap_or_else(|| model.to_ascii_lowercase().contains("flash")),
            max_output: Some(
                entry
                    .and_then(|entry| entry.max_output)
                    .map_or(budget, |limit| limit.min(budget)),
            ),
        }
    }

    async fn send(&self, req: &Request<'_>, body: &serde_json::Value) -> Result<reqwest::Response> {
        self.authorized(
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
        .json(body)
        .send()
        .await
        .map_err(|error| {
            let retryable = error.is_connect() || error.is_timeout() || error.is_request();
            anyhow::Error::new(Interrupted::new(
                "deepseek: request interrupted",
                anyhow::Error::new(error),
                retryable,
            ))
        })
    }

    /// A non-2xx response's failure, the key redacted from its body.
    async fn failure(
        &self,
        response: reqwest::Response,
    ) -> (reqwest::StatusCode, String, Option<Duration>) {
        let status = response.status();
        let advice = retry_after(response.headers());
        let mut detail = error_detail(response).await;
        if let Some(key) = self.api_key.as_deref().filter(|key| !key.is_empty()) {
            detail = detail.replace(key, "[redacted]");
        }
        (status, detail, advice)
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

    /// DeepInfra rejected a chat request with 33 images (limit 30), and one
    /// with 18 PNGs totaling 48,492,484 base64 bytes (HTTP 413, limit 45 MB).
    /// Use decimal MB conservatively; acceptance at the byte boundary is unverified.
    async fn request_limits(&self, model: &str) -> RequestLimits {
        let matches_route = reqwest::Url::parse(&self.base_url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("api.deepinfra.com")
                && url.port().is_none()
                && url.path().trim_end_matches('/') == "/v1/openai"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        });
        RequestLimits {
            images: (matches_route && DEEPINFRA_IMAGE_LIMITED.contains(&model)).then_some(30),
            bytes: (matches_route && model == "deepseek-ai/DeepSeek-V4.1-Flash")
                .then_some(45_000_000),
            ..Default::default()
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

    fn catalog_error(&self) -> Option<String> {
        self.catalog_error.lock().unwrap().clone()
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
        let mut body = wire::request_body(&req, self.shape(req.model).await);
        let mut response = self.send(&req, &body).await?;
        if !response.status().is_success() {
            let (status, detail, advice) = self.failure(response).await;
            // A strict host refuses input plus max_tokens past the window:
            // the same request goes once more without the limit (README).
            let refused_limit = status == reqwest::StatusCode::BAD_REQUEST
                && wire::is_window_refusal(&detail)
                && body
                    .as_object_mut()
                    .and_then(|b| b.remove("max_tokens"))
                    .is_some();
            if !refused_limit {
                return Err(http_failure(status, &detail, advice));
            }
            response = self.send(&req, &body).await?;
        }
        if !response.status().is_success() {
            let (status, detail, advice) = self.failure(response).await;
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

async fn error_body(mut response: reqwest::Response) -> Vec<u8> {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY.saturating_sub(bytes.len());
        if remaining == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    bytes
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
        if let Some(usage) = accumulator.interruption_usage() {
            return Err(ResponseFailure::new(
                format!("deepseek: stream interrupted: {cause:#}"),
                usage,
                accumulator.ttft,
            )
            .into());
        }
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
            // DeepInfra: window and tags under `metadata` (README, Models).
            let metadata = &entry["metadata"];
            let vision = if entry["input_modalities"].is_array() {
                Some(
                    strings(&entry["input_modalities"])
                        .iter()
                        .any(|m| m == "image"),
                )
            } else if metadata["tags"].is_array() {
                Some(strings(&metadata["tags"]).iter().any(|t| t == "vision"))
            } else {
                None
            };
            Some(ModelEntry {
                id: id.into(),
                name: entry["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .map(Into::into),
                window: entry["context_window"]
                    .as_u64()
                    .or_else(|| metadata["context_length"].as_u64())
                    .filter(|w| *w > 0),
                max_output: entry["max_output_tokens"].as_u64().filter(|n| *n > 0),
                vision,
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

    #[tokio::test]
    async fn an_empty_usage_object_does_not_make_an_interruption_measured() {
        let (tx, _rx) = bruh_core::event::channel();
        for (usage, measured) in [(json!({}), false), (json!({"completion_tokens":0}), true), (json!({"completion_tokens_details":{"reasoning_tokens":2},"prompt_tokens_details":{"cached_tokens":9}}), true)] {
            let payload = bytes::Bytes::from(format!("data: {{\"usage\":{usage}}}\n\n"));
            let error = read_stream(
                wire::Accumulator::new("deepseek", Instant::now()),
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
            wire::Accumulator::new("deepseek", Instant::now()),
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
        assert_eq!(models[0].vision, Some(true));
        assert_eq!(models[0].efforts, ["low", "high", "max"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("high"));
        assert_eq!(models[1].name.as_deref(), Some("DeepSeek-V4-Pro"));
        assert_eq!(models[1].vision, Some(false));
        assert!(models[1].efforts.is_empty());
        assert_eq!(models[2].window, None);
        assert_eq!(models[2].vision, None);
        assert!(parse_catalog(&json!({"data":[]})).is_err());
        assert!(parse_catalog(&json!({})).is_err());
    }

    /// DeepInfra's `GET /v1/openai/models` entry, recorded 2026-12-22.
    #[test]
    fn deepinfra_catalog_carries_window_and_vision_under_metadata() {
        let models = parse_catalog(&json!({"object":"list","data":[
            {"id":"deepseek-ai/DeepSeek-V4.1-Flash","object":"model","created":0,"owned_by":"deepinfra",
             "root":"deepseek-ai/DeepSeek-V4.1-Flash","parent":null,"metadata":{"description":"...",
             "context_length":1048576,"max_tokens":1048576,
             "pricing":{"input_tokens":0.2,"output_tokens":0.6,"cache_read_tokens":0.006},"discount":0.3,
             "tags":["chat","vlm","vision","prompt_cache","reasoning"]}},
            {"id":"some/text-model","metadata":{"context_length":131072,"max_tokens":131072,"tags":["chat"]}},
        ]}))
        .unwrap();
        assert_eq!(models[0].window, Some(1_048_576));
        // metadata.max_tokens is the window again, not a reply limit.
        assert_eq!(models[0].max_output, None);
        assert_eq!(models[0].vision, Some(true));
        assert!(models[0].efforts.is_empty());
        assert_eq!(models[1].window, Some(131_072));
        assert_eq!(models[1].vision, Some(false));
    }

    #[tokio::test]
    async fn reply_budget_is_bounded_by_the_catalog() {
        let mut provider = DeepSeek::new();
        let entry = |id: &str, max_output| ModelEntry {
            id: id.into(),
            name: None,
            window: Some(1_048_576),
            max_output,
            vision: None,
            efforts: Vec::new(),
            default_effort: None,
        };
        *provider.models.lock().await = Some(vec![
            entry("deepseek-ai/DeepSeek-V4.1-Flash", None),
            entry("deepseek-flash", Some(393_216)),
            entry("small-model", Some(1000)),
        ]);
        for model in [
            "deepseek-ai/DeepSeek-V4.1-Flash",
            "deepseek-flash",
            "unlisted",
        ] {
            assert_eq!(provider.shape(model).await.max_output, Some(128_000));
        }
        assert_eq!(provider.shape("small-model").await.max_output, Some(1000));

        provider.max_output = Some(393_216);
        let shape = provider.shape("deepseek-ai/DeepSeek-V4.1-Flash").await;
        assert_eq!(shape.max_output, Some(393_216));
        // Silent catalog entry: the id decides, in any case.
        assert!(shape.vision);
        assert_eq!(
            provider.shape("deepseek-flash").await.max_output,
            Some(393_216)
        );
        assert_eq!(provider.shape("small-model").await.max_output, Some(1000));
        assert_eq!(provider.shape("unlisted").await.max_output, Some(393_216));

        provider.max_output = Some(32_000);
        assert_eq!(
            provider.shape("deepseek-flash").await.max_output,
            Some(32_000)
        );
    }

    #[tokio::test]
    async fn request_limits_belong_only_to_the_observed_route() {
        const MODEL: &str = "deepseek-ai/DeepSeek-V4.1-Flash";
        for (base, model, expected) in [
            ("https://api.deepinfra.com/v1/openai", MODEL, Some(30)),
            ("https://API.DEEPINFRA.COM:443/v1/openai/", MODEL, Some(30)),
            (
                "https://api.deepinfra.com/v1/openai",
                "zai-org/GLM-5.3-Flash",
                Some(30),
            ),
            (
                "https://api.deepinfra.com/v1/openai",
                "thinkingmachines/Inkling-2-Mini",
                Some(30),
            ),
            (DEFAULT_BASE_URL, "zai-org/GLM-5.3-Flash", None),
            (
                "https://api.deepinfra.com/v1/openai",
                "deepseek-flash",
                None,
            ),
            (
                "https://api.deepinfra.com/v1/openai",
                "deepseek-ai/DeepSeek-V4-Flash",
                None,
            ),
            ("https://api.deepinfra.com/v1/openai-proxy", MODEL, None),
            (
                "https://api.deepinfra.com.example.com/v1/openai",
                MODEL,
                None,
            ),
            ("https://api.deepinfra.com:444/v1/openai", MODEL, None),
            ("http://api.deepinfra.com/v1/openai", MODEL, None),
            (DEFAULT_BASE_URL, MODEL, None),
        ] {
            let limits = DeepSeek::new()
                .with_base_url(base)
                .request_limits(model)
                .await;
            assert_eq!(limits.images, expected, "{base} {model}");
            let bytes = expected.filter(|_| model == MODEL).map(|_| 45_000_000);
            assert_eq!(limits.bytes, bytes, "{base} {model}");
        }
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
            vision: Some(false),
            efforts: vec!["low".into(), "max".into()],
            default_effort: Some("max".into()),
        }]);
        let options = provider.effort_options("deepseek-v4-pro").await;
        assert_eq!(options.levels, ["none", "low", "max"]);
        assert_eq!(options.default.as_deref(), Some("max"));
        assert_eq!(provider.context_window("deepseek-v4-pro").await, Some(1000));
        assert!(!provider.shape("deepseek-v4-pro").await.vision);
        assert_eq!(
            provider.shape("deepseek-v4-pro").await.max_output,
            Some(4096)
        );
        assert_eq!(
            provider.shape("deepseek-flash").await.max_output,
            Some(128_000)
        );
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
