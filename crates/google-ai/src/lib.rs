//! Gemini for bruh, two ways:
//!
//! - `google-ai-ultra`: Gemini on the signed-in user's Google AI plan, through
//!   the Interactions API's per-user quota method. Sign-in is bruh's own
//!   Google OAuth client with PKCE and a DPoP-bound refresh token ([`oauth`]).
//! - `gemini`: the same Interactions API with a Gemini API key, or with
//!   `api: generate_content` the streamed `generateContent` method
//!   ([`generate`]) for endpoints that do not forward Interactions.
//!
//! Both share the wire ([`wire`]). The plan's model roster is fixed
//! ([`catalog`]): its scope cannot list models.

pub mod catalog;
pub mod dpop;
pub mod generate;
pub mod oauth;
pub mod wire;

#[cfg(test)]
mod generate_tests;
#[cfg(test)]
mod oauth_tests;
#[cfg(test)]
mod provider_tests;
#[cfg(test)]
mod test_server;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::headers::HeaderTemplates;
use bruh_core::provider::quota::{
    QuotaApplicability, QuotaError, QuotaErrorKind, QuotaMeasure, QuotaMeter, QuotaRefresh,
    QuotaReport, QuotaSnapshot,
};
use bruh_core::provider::{
    EffortOptions, Interrupted, Provider, Request, Response, ResponseFailure, RetryDeadline,
    is_retryable_interrupted, parse_retry_after_secs, retry_deadline, sse,
};
use futures_util::StreamExt;

pub use oauth::{
    BRUH_CLIENT_ID, BRUH_CLIENT_SECRET, DATA_USE_NOTICE, Login, PLAN_SCOPE, SignedIn, SignedOut,
};

/// Provider type of the Google AI plan sign-in.
pub const PLAN_PROVIDER: &str = "google-ai-ultra";
/// Provider type of the Gemini API key.
pub const API_KEY_PROVIDER: &str = "gemini";
/// bruh's own User-Agent; Google attributes plan traffic by it.
pub const USER_AGENT: &str = concat!("bruh/", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
/// How much of a catalog error body is read.
const MAX_CATALOG_ERROR_BODY: usize = 64 * 1024;
const MAX_ERROR_BODY: usize = 64 * 1024;
/// Google provisions a plan user's project on first use; for about a minute
/// the endpoint alternates successes with a 403 that clears by itself.
const PROPAGATION_DELAYS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Settings of one `google-ai-ultra` instance.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Absolute credential file; omitted is `~/.bruh/google-ai-ultra.json`.
    pub auth_path: Option<PathBuf>,
    /// Your own Desktop OAuth client, replacing bruh's built-in one. Set both.
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// Absolute HTTP(S) API base including the version.
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// How plan requests present the access token; default `bearer`.
    pub api_auth: ApiAuth,
    /// Headers sent on every generation request. A value may use
    /// `{conversation_id}`; see [`HeaderTemplates`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

/// How a plan request presents its access token to the Gemini API.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiAuth {
    /// `Authorization: Bearer <token>`, what an approved client sends on v1beta.
    #[default]
    Bearer,
    /// `Authorization: DPoP <token>` with a per-request proof (RFC 9449),
    /// signed with the grant's key. Accepted by v1alpha.
    Dpop,
}

impl ApiAuth {
    fn name(self) -> &'static str {
        match self {
            ApiAuth::Bearer => "bearer",
            ApiAuth::Dpop => "dpop",
        }
    }
}

/// Settings of one `gemini` (API key) instance.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiKeySettings {
    /// A Gemini API key; omitted reads `GEMINI_API_KEY`.
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// Which Gemini method turns go to; default `interactions`.
    pub api: Api,
    /// Headers sent on every generation request. A value may use
    /// `{conversation_id}`; see [`HeaderTemplates`].
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

/// The Gemini method an API-key instance sends turns to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Api {
    /// `POST /interactions`.
    #[default]
    Interactions,
    /// `POST /models/{model}:streamGenerateContent?alt=sse`.
    GenerateContent,
}

enum Access {
    Plan {
        path: PathBuf,
        endpoint: oauth::TokenEndpoint,
        client_error: Option<String>,
        api_auth: ApiAuth,
    },
    ApiKey {
        key: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct ApiModel {
    id: String,
    name: Option<String>,
    window: Option<u64>,
    /// `thinking` in `GET /models`: whether thought summaries can be asked for.
    thinking: bool,
}

/// A daily cap Google reported for one pool.
#[derive(Debug, Clone)]
struct Cap {
    model: String,
    observed: SystemTime,
    observed_at: Instant,
    resets_at: Option<SystemTime>,
}

pub struct GoogleAi {
    access: Access,
    api: Api,
    http: reqwest::Client,
    extra_headers: HeaderTemplates,
    base_url: String,
    default_model: String,
    caps: std::sync::Mutex<HashMap<String, Cap>>,
    api_models: tokio::sync::Mutex<Option<Vec<ApiModel>>>,
    /// Why the last API-key catalog load failed; see [`Provider::catalog_error`].
    catalog_error: std::sync::Mutex<Option<String>>,
    /// Latest `DPoP-Nonce` the Gemini API issued; separate from the token endpoint's.
    api_nonce: std::sync::Mutex<Option<String>>,
    propagation_delays: Vec<Duration>,
    idle_timeout: Duration,
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .tls_built_in_webpki_certs(true)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_IDLE_TIMEOUT)
        .build()
        .expect("Client::new()")
}

fn check_base_url(provider: &str, base_url: Option<&str>) -> Result<String> {
    match base_url {
        Some(url) => {
            let parsed = reqwest::Url::parse(url).with_context(|| {
                format!("{provider}: `base_url` must be an absolute HTTP(S) URL")
            })?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                bail!("{provider}: `base_url` must be an absolute HTTP(S) URL");
            }
            Ok(url.trim_end_matches('/').to_string())
        }
        None => Ok(DEFAULT_BASE_URL.into()),
    }
}

/// The only origin a plan instance sends the user's Google token to.
const PLAN_ORIGIN: &str = "https://generativelanguage.googleapis.com";

/// A plan instance's API base: Google's Gemini API origin, any version path.
/// The access token is the user's Google grant, so it never goes elsewhere;
/// gateways and other origins are for the API-key `gemini` type.
fn check_plan_base_url(base_url: Option<&str>) -> Result<String> {
    let Some(url) = base_url else {
        return Ok(DEFAULT_BASE_URL.into());
    };
    let parsed = reqwest::Url::parse(url).ok();
    let allowed = parsed.as_ref().is_some_and(|parsed| {
        parsed.origin().ascii_serialization() == PLAN_ORIGIN
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
    });
    if !allowed {
        bail!(
            "{PLAN_PROVIDER}: `base_url` must be on {PLAN_ORIGIN}, because requests carry your Google sign-in; \
             use the `gemini` provider type with an API key for another endpoint"
        );
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// Marks that Google has answered a plan request from this credential's
/// sign-in client, so the client is enabled for the plan.
fn confirmed_path(credentials: &Path) -> PathBuf {
    credentials.with_extension("confirmed")
}

fn token_endpoint(settings: &Settings) -> (oauth::TokenEndpoint, Option<String>) {
    let client = oauth::OAuthClient::resolve(
        settings.client_id.as_deref(),
        settings.client_secret.as_deref(),
    );
    let (client, error) = match client {
        Ok(client) => (Some(client), None),
        Err(error) => (None, Some(error)),
    };
    (
        oauth::TokenEndpoint {
            http: http_client(),
            endpoints: oauth::Endpoints::default(),
            client,
            clock_offset: Arc::new(AtomicI64::new(0)),
        },
        error,
    )
}

fn auth_path(settings: &Settings) -> Result<PathBuf> {
    match &settings.auth_path {
        Some(path) if path.is_absolute() => Ok(path.clone()),
        Some(_) => bail!("google-ai-ultra: `auth_path` must be an absolute path"),
        None => Ok(oauth::default_path()),
    }
}

fn extra_headers(
    provider: &str,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<HeaderTemplates> {
    HeaderTemplates::parse(headers, &["x-goog-api-key", "dpop", "user-agent"])
        .context(provider.to_string())
}

fn blank(provider: &str, fields: &[(&str, Option<&str>)]) -> Result<()> {
    for (field, value) in fields {
        if value.is_some_and(|value| value.trim().is_empty()) {
            bail!("{provider}: `{field}` must not be blank");
        }
    }
    Ok(())
}

/// Start a Google sign-in for this instance. Print [`DATA_USE_NOTICE`] before
/// opening the returned URL.
pub async fn begin_login(settings: &Settings) -> Result<Login> {
    let (endpoint, error) = token_endpoint(settings);
    if let Some(error) = error {
        bail!(error);
    }
    oauth::begin_login(endpoint, auth_path(settings)?).await
}

/// Revoke this instance's grant at Google and delete its stored credential.
pub async fn sign_out(settings: &Settings) -> Result<SignedOut> {
    let (endpoint, _) = token_endpoint(settings);
    oauth::sign_out(&endpoint, &auth_path(settings)?).await
}

impl GoogleAi {
    /// A `google-ai-ultra` instance. Local validation only; no request is made.
    pub fn plan_from_settings(settings: Settings) -> Result<Self> {
        blank(
            PLAN_PROVIDER,
            &[
                ("client_id", settings.client_id.as_deref()),
                ("client_secret", settings.client_secret.as_deref()),
                ("model", settings.model.as_deref()),
            ],
        )?;
        let base_url = check_plan_base_url(settings.base_url.as_deref())?;
        let extra_headers = extra_headers(PLAN_PROVIDER, &settings.extra_headers)?;
        let path = auth_path(&settings)?;
        let (endpoint, client_error) = token_endpoint(&settings);
        let mut provider = Self::new(
            Access::Plan {
                path,
                endpoint,
                client_error,
                api_auth: settings.api_auth,
            },
            base_url,
            settings
                .model
                .unwrap_or_else(|| catalog::DEFAULT_PLAN_MODEL.into()),
        );
        provider.extra_headers = extra_headers;
        Ok(provider)
    }

    /// A `gemini` instance with an API key from settings or `GEMINI_API_KEY`.
    pub fn api_key_from_settings(settings: ApiKeySettings) -> Result<Self> {
        blank(
            API_KEY_PROVIDER,
            &[
                ("api_key", settings.api_key.as_deref()),
                ("model", settings.model.as_deref()),
            ],
        )?;
        let base_url = check_base_url(API_KEY_PROVIDER, settings.base_url.as_deref())?;
        let extra_headers = extra_headers(API_KEY_PROVIDER, &settings.extra_headers)?;
        let key = settings.api_key.or_else(|| {
            std::env::var("GEMINI_API_KEY")
                .ok()
                .filter(|key| !key.trim().is_empty())
        });
        let mut provider = Self::new(
            Access::ApiKey { key },
            base_url,
            settings
                .model
                .unwrap_or_else(|| catalog::DEFAULT_PLAN_MODEL.into()),
        );
        provider.api = settings.api;
        provider.extra_headers = extra_headers;
        Ok(provider)
    }

    /// Signed in with bruh's built-in client, and Google has not yet answered
    /// a plan request from it: requests may be refused until Google enables
    /// the client. A configured client of your own is not second-guessed.
    fn plan_unconfirmed(&self) -> bool {
        match &self.access {
            Access::Plan { path, endpoint, .. } => {
                endpoint
                    .client
                    .as_ref()
                    .is_some_and(|client| client.id == oauth::BRUH_CLIENT_ID)
                    && !confirmed_path(path).exists()
            }
            Access::ApiKey { .. } => false,
        }
    }

    fn confirm_plan(&self) {
        if let Access::Plan { path, .. } = &self.access {
            let marker = confirmed_path(path);
            if !marker.exists() {
                let _ = std::fs::write(marker, b"");
            }
        }
    }

    fn new(access: Access, base_url: String, default_model: String) -> Self {
        Self {
            access,
            api: Api::Interactions,
            http: http_client(),
            extra_headers: HeaderTemplates::default(),
            base_url,
            default_model,
            caps: std::sync::Mutex::new(HashMap::new()),
            api_models: tokio::sync::Mutex::new(None),
            catalog_error: std::sync::Mutex::new(None),
            api_nonce: std::sync::Mutex::new(None),
            propagation_delays: PROPAGATION_DELAYS.to_vec(),
            idle_timeout: READ_IDLE_TIMEOUT,
        }
    }

    fn is_plan(&self) -> bool {
        matches!(self.access, Access::Plan { .. })
    }

    async fn api_catalog(&self) -> Vec<ApiModel> {
        let Access::ApiKey { key: Some(key) } = &self.access else {
            return Vec::new();
        };
        if let Some(models) = self.api_models.lock().await.as_ref() {
            return models.clone();
        }
        let models = match self.fetch_api_catalog(key).await {
            Ok(models) => models,
            Err(error) => {
                // Remembered under the catalog's lock, and only when no
                // concurrent load has succeeded.
                let cached = self.api_models.lock().await;
                if cached.is_none() {
                    self.remember_catalog_error(Some(format!("{error:#}")));
                }
                return Vec::new();
            }
        };
        let mut cached = self.api_models.lock().await;
        self.remember_catalog_error(None);
        cached.get_or_insert(models).clone()
    }

    fn remember_catalog_error(&self, error: Option<String>) {
        *self
            .catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }

    async fn fetch_api_catalog(&self, key: &str) -> Result<Vec<ApiModel>> {
        let response = self
            .http
            .get(format!("{}/models?pageSize=1000", self.base_url))
            .header("x-goog-api-key", key)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .timeout(CATALOG_TIMEOUT)
            .send()
            .await
            .context("gemini: model catalog request failed")?;
        let status = response.status();
        if !status.is_success() {
            let mut response = response;
            let mut body = Vec::new();
            while body.len() < MAX_CATALOG_ERROR_BODY
                && let Ok(Some(chunk)) = response.chunk().await
            {
                let room = MAX_CATALOG_ERROR_BODY - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            let error: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let detail = bruh_core::provider::error_body_message(&body, &[key]);
            // Google answers a bad key with 400 and `API_KEY_INVALID`.
            let refused = matches!(status.as_u16(), 401 | 403)
                || error["error"]["details"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|detail| detail["reason"] == "API_KEY_INVALID");
            let hint = if refused {
                "; check GEMINI_API_KEY or providers.gemini.<name>.api_key \
                 (create one at https://aistudio.google.com/apikey)"
            } else {
                ""
            };
            bail!("gemini: model catalog returned {status}: {detail}{hint}");
        }
        let body: serde_json::Value = response
            .json()
            .await
            .context("gemini: invalid model catalog")?;
        let models = body["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| {
                model["supportedGenerationMethods"]
                    .as_array()
                    .is_some_and(|methods| methods.iter().any(|m| m == "generateContent"))
            })
            .filter_map(|model| {
                let id = model["name"].as_str()?.strip_prefix("models/")?;
                id.starts_with("gemini").then(|| ApiModel {
                    id: id.into(),
                    name: model["displayName"].as_str().map(str::to_string),
                    window: model["inputTokenLimit"].as_u64(),
                    thinking: model["thinking"].as_bool() == Some(true),
                })
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(!models.is_empty(), "gemini: model list was empty");
        Ok(models)
    }

    /// Whether the API-key catalog says this model thinks. Thought summaries are
    /// off unless asked for, and `includeThoughts` is an error on a model that
    /// does not think, so a model outside the plan table asks only on this word.
    async fn thinks(&self, model: &str) -> bool {
        self.api_catalog()
            .await
            .iter()
            .any(|m| m.id == model && m.thinking)
    }

    /// The wire thinking level for this turn, checked against the model.
    fn thinking_level<'a>(&self, req: &Request<'a>) -> Result<Option<&'a str>> {
        let Some(model) = catalog::plan_model(req.model) else {
            return Ok(req.effort);
        };
        match req.effort {
            Some(effort) if model.efforts.contains(&effort) => Ok(Some(effort)),
            Some(effort) => bail!(
                "{}: {} does not take effort `{effort}` (it takes {})",
                self.name(),
                req.model,
                model.efforts.join(", ")
            ),
            None => Ok(Some(model.default_effort)),
        }
    }

    /// Attach the credential. A plan token is DPoP-bound (RFC 9449): it goes
    /// out as `Authorization: DPoP <token>` beside a proof for this exact
    /// request (`htm`, `htu` without query, `ath`, fresh `jti`, the API's
    /// latest nonce), signed with the key the grant is bound to.
    async fn authorize(
        &self,
        request: reqwest::RequestBuilder,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<(reqwest::RequestBuilder, String)> {
        match &self.access {
            Access::Plan {
                path,
                endpoint,
                client_error,
                api_auth,
            } => {
                if let Some(error) = client_error {
                    bail!(error.clone());
                }
                let grant = oauth::access_grant(endpoint, path, rejected).await?;
                if *api_auth == ApiAuth::Bearer {
                    return Ok((request.bearer_auth(&grant.token), grant.token));
                }
                let key = dpop::DpopKey::from_pkcs8(&grant.dpop_key).with_context(|| {
                    format!(
                        "google-ai-ultra: this sign-in has no usable DPoP key; {}",
                        oauth::relogin(PLAN_PROVIDER)
                    )
                })?;
                let nonce = self.api_nonce.lock().unwrap().clone();
                let proof = key.proof(&dpop::ProofClaims {
                    htm: "POST",
                    htu: &dpop::htu(url),
                    jti: &dpop::random_token(24)?,
                    nonce: nonce.as_deref(),
                    ath: Some(&dpop::access_token_hash(&grant.token)),
                    iat: endpoint.now_secs(),
                })?;
                let request = request
                    .header(
                        reqwest::header::AUTHORIZATION,
                        format!("DPoP {}", grant.token),
                    )
                    .header("DPoP", proof);
                Ok((request, grant.token))
            }
            Access::ApiKey { key } => {
                let key = key.as_deref().context(
                    "gemini: no API key; set GEMINI_API_KEY or providers.gemini.<name>.api_key",
                )?;
                Ok((request.header("x-goog-api-key", key), key.to_string()))
            }
        }
    }

    fn record_cap(&self, model: &str, reset: Option<Duration>) {
        let pool = catalog::plan_model(model)
            .map(|m| m.pool)
            .unwrap_or(model)
            .to_string();
        let now = SystemTime::now();
        self.caps.lock().unwrap().insert(
            pool,
            Cap {
                model: model.into(),
                observed: now,
                observed_at: Instant::now(),
                resets_at: reset.and_then(|reset| now.checked_add(reset)),
            },
        );
    }

    /// Google publishes no plan usage, so the only quota facts are the daily
    /// caps Google reported, one pool per model family.
    fn observed_quota(&self) -> QuotaReport {
        let now = SystemTime::now();
        let mut caps: Vec<(String, Cap)> = self
            .caps
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, cap)| match cap.resets_at {
                Some(reset) => reset > now,
                None => cap.observed_at.elapsed() < DAY,
            })
            .map(|(pool, cap)| (pool.clone(), cap.clone()))
            .collect();
        if caps.is_empty() {
            let mut error = QuotaError::new(QuotaErrorKind::NoData);
            error.detail = Some(
                "Google publishes no usage for the plan's daily pools; a pool shows here once it is capped"
                    .into(),
            );
            return QuotaReport::unavailable(error);
        }
        caps.sort_by(|a, b| a.0.cmp(&b.0));
        let latest = caps
            .iter()
            .max_by_key(|(_, cap)| cap.observed)
            .map(|(_, cap)| cap.clone())
            .expect("nonempty");
        let fresh_for = caps
            .iter()
            .filter_map(|(_, cap)| cap.resets_at?.duration_since(now).ok())
            .min()
            .unwrap_or(Duration::ZERO)
            .min(Duration::from_secs(3600));
        let meters = caps
            .into_iter()
            .map(|(pool, cap)| {
                let mut meter = QuotaMeter::unknown();
                meter.id = Some(format!("daily:{pool}"));
                meter.source_label = Some(
                    catalog::plan_model(&cap.model)
                        .map(|m| m.name.to_string())
                        .unwrap_or(cap.model.clone()),
                );
                meter.applicability = QuotaApplicability::Models(vec![cap.model.clone()]);
                meter.source_window_label = Some("daily".into());
                meter.duration = Some(DAY);
                meter.resets_at = cap.resets_at;
                meter.measure = QuotaMeasure::Unknown;
                meter.allowed = Some(false);
                meter.limit_reached = Some(true);
                meter
            })
            .collect();
        QuotaReport::ready(
            QuotaSnapshot {
                observed_at: latest.observed,
                meters,
            },
            latest.observed_at.elapsed(),
            fresh_for,
        )
    }
}

#[async_trait]
impl Provider for GoogleAi {
    fn name(&self) -> &str {
        if self.is_plan() {
            PLAN_PROVIDER
        } else {
            API_KEY_PROVIDER
        }
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn models(&self) -> Vec<String> {
        let mut models: Vec<String> = if self.is_plan() {
            catalog::PLAN_MODELS
                .iter()
                .map(|m| m.id.to_string())
                .collect()
        } else {
            self.api_catalog().await.into_iter().map(|m| m.id).collect()
        };
        models.retain(|id| *id != self.default_model);
        models.insert(0, self.default_model.clone());
        models
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        if let Some(entry) = catalog::plan_model(model) {
            if self.plan_unconfirmed() {
                return Some(format!(
                    "{} (signed in; plan requests not yet enabled by Google)",
                    entry.name
                ));
            }
            return Some(entry.name.into());
        }
        self.api_catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .and_then(|m| m.name)
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        if let Some(entry) = catalog::plan_model(model) {
            return Some(entry.context_window);
        }
        self.api_catalog()
            .await
            .into_iter()
            .find(|m| m.id == model)
            .and_then(|m| m.window)
    }

    /// The API-key catalog's last failure, with Google's message and, for a
    /// refused key, where it comes from. The plan's catalog is built in.
    fn catalog_error(&self) -> Option<String> {
        self.catalog_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Efforts are the plan table's, built in; the API-key catalog only lists
    /// models.
    fn efforts_from_catalog(&self) -> bool {
        false
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        catalog::plan_model(model)
            .map(|m| EffortOptions {
                levels: m.efforts.iter().map(|e| e.to_string()).collect(),
                default: Some(m.default_effort.into()),
            })
            .unwrap_or_default()
    }

    fn ready(&self) -> Result<()> {
        match &self.access {
            Access::Plan {
                path, client_error, ..
            } => {
                if let Some(error) = client_error {
                    bail!(error.clone());
                }
                let credentials = oauth::load(path)?;
                if let Some(ended) = credentials.ended {
                    bail!("google-ai-ultra: {ended}");
                }
                if !credentials.plan_granted() {
                    bail!(oauth::plan_off_message());
                }
                Ok(())
            }
            Access::ApiKey { key: Some(_) } => Ok(()),
            Access::ApiKey { key: None } => bail!(
                "gemini: GEMINI_API_KEY is not set; create a key at https://aistudio.google.com/apikey"
            ),
        }
    }

    async fn quota(&self, _refresh: QuotaRefresh) -> QuotaReport {
        self.observed_quota()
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
        let level = self.thinking_level(&req)?;
        let summaries = level.is_some() || self.thinks(req.model).await;
        let (body, path) = match self.api {
            Api::Interactions if self.is_plan() => (
                wire::request_body(&req, self.name(), level, summaries),
                wire::PLAN_PATH.to_string(),
            ),
            Api::Interactions => (
                wire::request_body(&req, self.name(), level, summaries),
                wire::API_KEY_PATH.to_string(),
            ),
            Api::GenerateContent => (
                generate::request_body(&req, self.name(), level, summaries),
                generate::path(req.model),
            ),
        };
        let url = format!("{}{path}", self.base_url);
        let mut rejected: Option<String> = None;
        let extra_headers: reqwest::header::HeaderMap = self
            .extra_headers
            .render(req.conversation_id)
            .into_iter()
            .collect();
        let mut propagation = 0;
        let mut nonce_retried = false;
        let response = loop {
            let request = self
                .http
                .post(&url)
                .header(reqwest::header::USER_AGENT, USER_AGENT)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .headers(extra_headers.clone())
                .json(&body);
            let (request, credential) = self.authorize(request, &url, rejected.as_deref()).await?;
            let response = request.send().await.map_err(|error| {
                let retryable = error.is_connect() || error.is_timeout() || error.is_request();
                anyhow::Error::new(Interrupted::new(
                    format!("{}: request interrupted", self.name()),
                    anyhow::Error::new(error),
                    retryable,
                ))
            })?;
            let status = response.status().as_u16();
            let issued = response
                .headers()
                .get("dpop-nonce")
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            if self.is_plan()
                && let Some(issued) = &issued
            {
                *self.api_nonce.lock().unwrap() = Some(issued.clone());
            }
            if response.status().is_success() {
                self.confirm_plan();
                break response;
            }
            let challenged = response
                .headers()
                .get_all(reqwest::header::WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .any(|v| v.contains("use_dpop_nonce"));
            let advice = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after_secs);
            let text = error_body(response)
                .await
                .replace(&credential, "[redacted]");
            if self.is_plan()
                && matches!(status, 400 | 401)
                && issued.is_some()
                && !nonce_retried
                && (challenged || text.contains("use_dpop_nonce"))
            {
                // The API asked for a nonce: re-sign once with the one it issued.
                nonce_retried = true;
                continue;
            }
            let mut refusal = wire::classify(status, &text, advice, req.model, self.is_plan());
            if status == 401 && self.is_plan() && rejected.is_none() && !refusal.scheme_refused {
                // One refresh after a refused token, then the refusal stands.
                rejected = Some(credential);
                continue;
            }
            if refusal.scheme_refused
                && let Access::Plan { api_auth, .. } = &self.access
            {
                refusal.message =
                    format!("{} (sent api_auth: {})", refusal.message, api_auth.name());
            }
            if refusal.propagating
                && let Some(delay) = self.propagation_delays.get(propagation)
            {
                propagation += 1;
                tokio::time::sleep(*delay).await;
                continue;
            }
            if refusal.scope_insufficient
                && let Access::Plan { path, .. } = &self.access
            {
                // The next user-initiated sign-in must force Google's consent screen.
                oauth::reconsent::request(path, None);
            }
            if let Some(reset) = refusal.daily_cap {
                self.record_cap(req.model, reset);
            }
            return Err(refusal_error(self.name(), status, refusal));
        };

        let bytes = response.bytes_stream().map(|part| part.map_err(Into::into));
        let (items, usage, ttft) = match self.api {
            Api::Interactions => self.interaction(&req, started, bytes, tx).await?,
            Api::GenerateContent => self.generation(&req, started, bytes, tx).await?,
        };
        Ok(Response { items, usage, ttft })
    }
}

type Turn = (
    Vec<bruh_core::item::Item>,
    bruh_core::item::Usage,
    Option<Duration>,
);

impl GoogleAi {
    async fn interaction(
        &self,
        req: &Request<'_>,
        started: Instant,
        bytes: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Send,
        tx: &EventTx,
    ) -> Result<Turn> {
        let mut fold = wire::Fold::new(self.name(), req, started);
        let result = read_stream(&mut fold, bytes, tx, self.idle_timeout, self.name()).await;
        if let Some(error) = fold.malformed_call.take() {
            return Err(Self::measured_call_error(error, fold.measured_usage, fold.usage, fold.ttft));
        }
        result?;
        let Some(status) = fold.completed.clone() else {
            return Err(Interrupted::new(
                format!("{}: stream interrupted", self.name()),
                anyhow::anyhow!("stream ended before interaction.completed"),
                true,
            )
            .into());
        };
        let usage = fold.usage;
        let ttft = fold.ttft;
        match status.as_str() {
            "completed" | "requires_action" => {}
            "incomplete" => {
                return Err(self.output_limit(fold.measured_usage, usage, ttft));
            }
            other => {
                return Err(ResponseFailure::new(
                    format!(
                        "{}: Gemini interaction ended with status {other}",
                        self.name()
                    ),
                    usage,
                    ttft,
                )
                .into());
            }
        }
        let measured = fold.measured_usage;
        let items = fold.finish()
            .map_err(|error| Self::measured_call_error(error, measured, usage, ttft))?;
        self.finish_turn((items, usage, ttft), measured, status == "requires_action")
    }

    async fn generation(
        &self,
        req: &Request<'_>,
        started: Instant,
        bytes: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Send,
        tx: &EventTx,
    ) -> Result<Turn> {
        let mut fold = generate::Fold::new(self.name(), req, started);
        let result = read_stream(&mut fold, bytes, tx, self.idle_timeout, self.name()).await;
        if let Some(error) = fold.malformed_call.take() {
            return Err(Self::measured_call_error(error, fold.measured_usage, fold.usage, fold.ttft));
        }
        result?;
        let usage = fold.usage;
        let ttft = fold.ttft;
        if let Some(reason) = &fold.blocked {
            return Err(ResponseFailure::new(
                format!("{}: Gemini blocked the prompt ({reason})", self.name()),
                usage,
                ttft,
            )
            .into());
        }
        match fold.finish_reason.as_deref() {
            None => {
                return Err(Interrupted::new(
                    format!("{}: stream interrupted", self.name()),
                    anyhow::anyhow!("stream ended before a finish reason"),
                    true,
                )
                .into());
            }
            Some("STOP") => {}
            Some("MAX_TOKENS") => {
                return Err(self.output_limit(fold.measured_usage, usage, ttft));
            }
            Some(other) => {
                return Err(ResponseFailure::new(
                    format!("{}: Gemini stopped with finish reason {other}", self.name()),
                    usage,
                    ttft,
                )
                .into());
            }
        }
        let measured = fold.measured_usage;
        let items = fold.finish()
            .map_err(|error| Self::measured_call_error(error, measured, usage, ttft))?;
        self.finish_turn((items, usage, ttft), measured, false)
    }

    fn output_limit(
        &self,
        measured: bool,
        usage: bruh_core::item::Usage,
        ttft: Option<Duration>,
    ) -> anyhow::Error {
        let message = format!("{}: Gemini stopped at the output limit", self.name());
        if measured {
            ResponseFailure::truncated(message, usage, ttft).into()
        } else {
            ResponseFailure::new(message, usage, ttft).into()
        }
    }

    fn measured_call_error(
        error: anyhow::Error,
        measured: bool,
        usage: bruh_core::item::Usage,
        ttft: Option<Duration>,
    ) -> anyhow::Error {
        if measured {
            ResponseFailure::new(error.to_string(), usage, ttft).into()
        } else {
            error
        }
    }

    fn finish_turn(&self, turn: Turn, measured: bool, requires_call: bool) -> Result<Turn> {
        use bruh_core::item::Item;

        let (items, usage, ttft) = &turn;
        let usable = items.iter().any(|item| match item {
            Item::ToolCall { .. } => true,
            Item::Message { text, .. } => !requires_call && !text.trim().is_empty(),
            _ => false,
        });
        if usable {
            return Ok(turn);
        }
        let reason = if requires_call {
            "Gemini requires_action without a function call"
        } else {
            "Gemini returned no answer"
        };
        let message = format!("{}: {reason}", self.name());
        Err(if !measured {
            anyhow::anyhow!(message)
        } else if requires_call {
            ResponseFailure::new(message, *usage, *ttft).into()
        } else {
            ResponseFailure::silent(message, *usage, *ttft).into()
        })
    }
}

/// What [`read_stream`] needs from either wire's fold.
trait StreamFold {
    fn event(&mut self, event: &serde_json::Value, tx: &EventTx) -> Result<()>;
    /// The terminal event arrived; no further output belongs to this response.
    fn ended(&self) -> bool;
    fn has_malformed_call(&self) -> bool;
    fn awaits_usage(&self) -> bool {
        false
    }
}

impl StreamFold for wire::Fold {
    fn event(&mut self, event: &serde_json::Value, tx: &EventTx) -> Result<()> {
        self.event_for_accounting(event, tx)
    }

    fn has_malformed_call(&self) -> bool {
        self.malformed_call.is_some()
    }

    fn ended(&self) -> bool {
        self.completed.is_some()
    }
}

impl StreamFold for generate::Fold {
    fn event(&mut self, event: &serde_json::Value, tx: &EventTx) -> Result<()> {
        self.event_for_accounting(event, tx)
    }

    fn has_malformed_call(&self) -> bool {
        self.malformed_call.is_some()
    }

    fn ended(&self) -> bool {
        generate::Fold::ended(self)
    }

    fn awaits_usage(&self) -> bool {
        self.awaits_usage
    }
}

fn refusal_error(provider: &str, status: u16, mut refusal: wire::Refusal) -> anyhow::Error {
    // Shared messages (plan off, not approved) carry the provider prefix
    // themselves because they are also returned outside this path.
    if let Some(bare) = refusal.message.strip_prefix(&format!("{provider}: ")) {
        refusal.message = bare.to_string();
    }
    let error = if refusal.retryable {
        anyhow::Error::new(Interrupted::new(
            format!("{provider}: request interrupted"),
            anyhow::anyhow!(refusal.message),
            true,
        ))
    } else if status == 401 && !refusal.scheme_refused {
        anyhow::anyhow!(
            "{provider}: credential refused (401): {}; {}",
            refusal.message,
            if provider == PLAN_PROVIDER {
                oauth::relogin(PLAN_PROVIDER)
            } else {
                "check the API key".into()
            }
        )
    } else {
        anyhow::anyhow!("{provider}: {}", refusal.message)
    };
    match refusal.retry_after {
        Some(advice) if refusal.retryable => error.context(RetryDeadline::new(
            "google-ai",
            tokio::time::Instant::now() + advice,
        )),
        _ => error,
    }
}

async fn error_body(mut response: reqwest::Response) -> String {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if bytes.len() >= MAX_ERROR_BODY {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn read_stream(
    fold: &mut impl StreamFold,
    stream: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Send,
    tx: &EventTx,
    idle_timeout: Duration,
    provider: &str,
) -> Result<()> {
    futures_util::pin_mut!(stream);
    let mut parser = sse::Parser::new()
        .with_label("google-ai")
        .with_done(sse::DoneSentinel::Stop);
    let interrupted = |cause: anyhow::Error| -> anyhow::Error {
        Interrupted::new(format!("{provider}: stream interrupted"), cause, true).into()
    };
    let mut accounting_deadline = None;
    loop {
        let now = tokio::time::Instant::now();
        let deadline = accounting_deadline.unwrap_or(now + idle_timeout);
        if accounting_deadline.is_some() && now >= deadline {
            return Ok(());
        }
        let chunk = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(_))) | Err(_) if fold.ended() => return Ok(()),
            Ok(Some(Err(error))) => return Err(interrupted(error)),
            Ok(None) => break,
            Err(_) => {
                return Err(interrupted(anyhow::anyhow!(
                    "no response data for {} seconds",
                    idle_timeout.as_secs()
                )));
            }
        };
        match parser.push_until(&chunk, |payload| {
            let value: serde_json::Value = serde_json::from_str(&payload)
                .with_context(|| format!("{provider}: invalid stream event"))?;
            fold.event(&value, tx)?;
            Ok(fold.ended() && !fold.awaits_usage())
        }) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                if fold.awaits_usage() || fold.has_malformed_call() {
                    accounting_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + idle_timeout.min(Duration::from_secs(1))
                    });
                }
            }
            // A malformed optional trailer doesn't invalidate completed output.
            Err(_) if fold.ended() => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    if !parser.is_done() {
        for payload in parser.finish().unwrap_or_default() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) {
                fold.event(&value, tx)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
impl GoogleAi {
    pub(crate) fn plan_for_test(path: PathBuf, base_url: &str, token_origin: &str) -> Self {
        let mut provider = Self::new(
            Access::Plan {
                path,
                endpoint: oauth_tests::endpoint(token_origin),
                client_error: None,
                api_auth: ApiAuth::Bearer,
            },
            base_url.into(),
            catalog::DEFAULT_PLAN_MODEL.into(),
        );
        provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
        provider.propagation_delays = vec![Duration::ZERO; 5];
        provider.idle_timeout = Duration::from_secs(5);
        provider
    }

    pub(crate) fn api_key_for_test(key: &str, base_url: &str) -> Self {
        let mut provider = Self::new(
            Access::ApiKey {
                key: Some(key.into()),
            },
            base_url.into(),
            catalog::DEFAULT_PLAN_MODEL.into(),
        );
        provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
        provider.idle_timeout = Duration::from_secs(5);
        provider
    }
}

#[cfg(test)]
impl GoogleAi {
    pub(crate) fn with_api(mut self, api: Api) -> Self {
        self.api = api;
        self
    }

    pub(crate) fn with_api_auth(mut self, scheme: ApiAuth) -> Self {
        if let Access::Plan { api_auth, .. } = &mut self.access {
            *api_auth = scheme;
        }
        self
    }
}
