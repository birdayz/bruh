//! Sign in with Google for the Google AI plan.
//!
//! A loopback PKCE flow (RFC 8252, RFC 7636) on an OS-assigned `127.0.0.1`
//! port, with bruh's own Desktop OAuth client. Each sign-in generates a DPoP
//! key (RFC 9449) that Google binds the refresh token to, so the code exchange
//! and every refresh carry a signed proof, and refreshes answer Google's
//! `use_dpop_nonce` challenge. The credential file holds the refresh token,
//! its DPoP key and the latest refresh nonce, owner-only (0600), like every
//! other credential bruh stores. The grant ends when Google refuses a refresh
//! with `invalid_grant` or `unauthorized_client`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::dpop::{DpopKey, ProofClaims, random_token};

// bruh's own Desktop OAuth client (Google Cloud project `bruh-agent`), never
// another application's. Google treats a Desktop client secret as public
// (RFC 8252 section 8.5): it cannot be kept confidential in a distributed
// binary, so both halves ship here. Forks must register their own client and
// replace these, or set `client_id` / `client_secret` in the provider settings.
/// bruh's own Desktop OAuth client id; see the comment above.
pub const BRUH_CLIENT_ID: &str =
    "405980265830-1gjr0nqv4u4hc99jn8d0ovb4mk07f216.apps.googleusercontent.com";
/// Secret of [`BRUH_CLIENT_ID`]; public by design for a Desktop client.
pub const BRUH_CLIENT_SECRET: &str = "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";

pub const CLIENT_NOT_CONFIGURED: &str = "bruh's Google sign-in client is not configured yet; \
set `client_id` and `client_secret` in this provider's settings to use your own Desktop OAuth client";

/// Shown before the browser opens, so a user on confidential code can stop.
pub const DATA_USE_NOTICE: &str = "Google AI Ultra requests follow the Gemini API Unpaid Services Terms: \
Google may use your prompts, code and responses to improve its products, and human reviewers may read them. \
Don't use it for confidential code. Terms: https://ai.google.dev/gemini-api/terms#unpaid-services";

/// The scope that meters Gemini requests against the user's plan. Only this
/// one: other `generative-language.*` scopes bill the client's project.
pub const PLAN_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";
const SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
pub(crate) const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub(crate) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub(crate) const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
pub const CONNECTIONS_URL: &str = "https://myaccount.google.com/connections";
const CALLBACK_PATH: &str = "/oauth2callback";
const ID_TOKEN_SKEW_SECS: i64 = 60;
/// Room for the consent screen, including a plan upgrade checkout.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Google asks for a refresh with under five minutes left.
const REFRESH_EARLY_MS: u64 = 5 * 60 * 1000;
/// Token endpoint refusals that end the grant; every other failure keeps it.
const DEAD_GRANT_CODES: &[&str] = &["invalid_grant", "unauthorized_client"];
/// Token endpoint refusals that mean Google switched bruh's client off.
const CLIENT_DISABLED_CODES: &[&str] = &["disabled_client", "invalid_client", "deleted_client"];

static TOKEN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn relogin(provider: &str) -> String {
    format!("run `bruh providers {provider}/<name> login` to sign in again")
}

pub fn client_disabled_message() -> String {
    "Google has turned off Gemini access for bruh's Google sign-in client; signing in again will not help. \
Try again later, or use a Gemini API key (provider type `gemini`)."
        .into()
}

/// The plan method is hidden (404) or denied (403 ACCESS_DENIED) to a client
/// Google has not allowlisted. The sign-in itself is fine and stays.
pub fn client_not_approved_message() -> String {
    "google-ai-ultra: Google has not approved bruh's sign-in client for the Google AI Ultra plan yet; \
you stay signed in, but plan requests cannot be served until it is approved. \
Meanwhile, use a Gemini API key (provider type `gemini`)."
        .into()
}

pub fn plan_off_message() -> String {
    format!(
        "google-ai-ultra: your Google AI Ultra plan is off for this Google account (declined at sign-in \
or turned off at {CONNECTIONS_URL}); run `bruh providers google-ai-ultra/<name> login` to turn it on"
    )
}

/// The OAuth client bruh signs in with.
#[derive(Clone)]
pub struct OAuthClient {
    pub(crate) id: String,
    pub(crate) secret: String,
}

impl std::fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClient")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl OAuthClient {
    /// Settings override bruh's built-in client; both halves come from one place.
    pub fn resolve(id: Option<&str>, secret: Option<&str>) -> Result<Self, String> {
        Self::resolve_with(id, secret, BRUH_CLIENT_ID, BRUH_CLIENT_SECRET)
    }

    pub(crate) fn resolve_with(
        id: Option<&str>,
        secret: Option<&str>,
        built_in_id: &str,
        built_in_secret: &str,
    ) -> Result<Self, String> {
        match (id, secret) {
            (Some(id), Some(secret)) => Ok(Self {
                id: id.into(),
                secret: secret.into(),
            }),
            (Some(_), None) | (None, Some(_)) => {
                Err("google-ai-ultra: set both `client_id` and `client_secret`, or neither".into())
            }
            (None, None) if built_in_id.is_empty() || built_in_secret.is_empty() => {
                Err(CLIENT_NOT_CONFIGURED.into())
            }
            (None, None) => Ok(Self {
                id: built_in_id.into(),
                secret: built_in_secret.into(),
            }),
        }
    }
}

/// Google's endpoints; tests point them at a local server.
#[derive(Clone, Debug)]
pub(crate) struct Endpoints {
    pub authorize: String,
    pub token: String,
    pub revoke: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            authorize: AUTHORIZE_URL.into(),
            token: TOKEN_URL.into(),
            revoke: REVOKE_URL.into(),
        }
    }
}

/// Why a token endpoint call failed, which decides what happens to the grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Anything that may pass: the grant is kept.
    Transient,
    /// Google ended the grant; only a new sign-in helps.
    GrantEnded,
    /// Google switched bruh's OAuth client off; signing in again does not help.
    ClientDisabled,
    /// Google answered with something unusable.
    Invalid,
}

#[derive(Debug)]
pub struct OAuthError {
    pub message: String,
    pub code: Option<String>,
    pub status: Option<u16>,
    pub verdict: Verdict,
}

impl OAuthError {
    fn new(verdict: Verdict, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            status: None,
            verdict,
        }
    }
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OAuthError {}

/// Fields of a successful token response this provider uses.
#[derive(Debug, Clone)]
pub(crate) struct Tokens {
    pub access: String,
    pub expires_at: u64,
    pub refresh: Option<String>,
    pub scope: Option<String>,
    pub id_token: Option<String>,
    pub refresh_expires_at: Option<u64>,
}

fn non_empty(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn parse_tokens(body: &Value, now_ms: u64) -> Option<Tokens> {
    let access = non_empty(&body["access_token"])?;
    let expires_in = body["expires_in"].as_f64().filter(|v| *v > 0.0)?;
    Some(Tokens {
        access,
        expires_at: now_ms.saturating_add((expires_in * 1000.0) as u64),
        refresh: non_empty(&body["refresh_token"]),
        scope: non_empty(&body["scope"]),
        id_token: non_empty(&body["id_token"]),
        refresh_expires_at: body["refresh_token_expires_in"]
            .as_f64()
            .filter(|v| *v > 0.0)
            .map(|v| now_ms.saturating_add((v * 1000.0) as u64)),
    })
}

/// Client of Google's token endpoint that signs every grant with a DPoP key.
/// Remembers the clock offset Google's `Date` header implied after a proof was
/// refused for skew, so later proofs are dated on Google's clock.
#[derive(Clone)]
pub(crate) struct TokenEndpoint {
    pub http: reqwest::Client,
    pub endpoints: Endpoints,
    pub client: Option<OAuthClient>,
    pub clock_offset: Arc<AtomicI64>,
}

impl TokenEndpoint {
    pub(crate) fn now_secs(&self) -> i64 {
        unix_secs() + self.clock_offset.load(Ordering::Relaxed)
    }

    fn client(&self) -> Result<&OAuthClient, OAuthError> {
        self.client
            .as_ref()
            .ok_or_else(|| OAuthError::new(Verdict::Invalid, CLIENT_NOT_CONFIGURED))
    }

    /// The DPoP `htu`: the token URL without query or fragment.
    fn htu(&self) -> String {
        match reqwest::Url::parse(&self.endpoints.token) {
            Ok(mut url) => {
                url.set_query(None);
                url.set_fragment(None);
                url.to_string()
            }
            Err(_) => self.endpoints.token.clone(),
        }
    }

    async fn post(
        &self,
        url: &str,
        form: &[(&str, &str)],
        proof: Option<&str>,
    ) -> Result<reqwest::Response, OAuthError> {
        let mut request = self
            .http
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, crate::USER_AGENT)
            .form(form);
        if let Some(proof) = proof {
            request = request.header("DPoP", proof);
        }
        request.send().await.map_err(|error| {
            OAuthError::new(
                Verdict::Transient,
                format!("Google token request failed: {error}"),
            )
        })
    }

    fn proof(&self, key: &DpopKey, jti: &str, nonce: Option<&str>) -> Result<String, OAuthError> {
        key.proof(&ProofClaims {
            htm: "POST",
            htu: &self.htu(),
            jti,
            nonce,
            ath: None,
            iat: self.now_secs(),
        })
        .map_err(|error| OAuthError::new(Verdict::Invalid, error.to_string()))
    }

    async fn tokens(response: reqwest::Response) -> Result<Tokens, OAuthError> {
        let body: Value = response.json().await.unwrap_or(Value::Null);
        parse_tokens(&body, unix_millis()).ok_or_else(|| {
            OAuthError::new(
                Verdict::Invalid,
                "Google returned an invalid token response",
            )
        })
    }

    /// Exchange an authorization code. The proof's `jti` is the code's
    /// SHA-256 (a random one fails and burns the code) and carries no nonce; a
    /// single-use code is never retried.
    pub async fn exchange_code(
        &self,
        key: &DpopKey,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<Tokens, OAuthError> {
        let client = self.client()?;
        let jti = URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()));
        let proof = self.proof(key, &jti, None)?;
        let response = self
            .post(
                &self.endpoints.token,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("code_verifier", verifier),
                    ("redirect_uri", redirect_uri),
                    ("client_id", &client.id),
                    ("client_secret", &client.secret),
                ],
                Some(&proof),
            )
            .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let (code, description) = error_code(response).await;
            let mut error = classify(status, code, description, "Google sign-in failed");
            if error.verdict == Verdict::GrantEnded {
                // A refused code is this sign-in failing, not a stored grant ending.
                error.verdict = Verdict::Invalid;
            }
            return Err(error);
        }
        Self::tokens(response).await
    }

    /// Redeem a refresh token. Each proof gets a fresh `jti` and the latest
    /// nonce; `use_dpop_nonce` (expected when the nonce is missing or stale)
    /// and a clock-skew `invalid_dpop_proof` are each retried once.
    pub async fn refresh(
        &self,
        key: &DpopKey,
        refresh_token: &str,
        nonce: Option<String>,
    ) -> Result<(Tokens, Option<String>), OAuthError> {
        let client = self.client()?;
        let mut nonce = nonce;
        let mut nonce_retried = false;
        let mut clock_retried = false;
        loop {
            let jti = random_token(24)
                .map_err(|error| OAuthError::new(Verdict::Invalid, error.to_string()))?;
            let proof = self.proof(key, &jti, nonce.as_deref())?;
            let response = self
                .post(
                    &self.endpoints.token,
                    &[
                        ("grant_type", "refresh_token"),
                        ("refresh_token", refresh_token),
                        ("client_id", &client.id),
                        ("client_secret", &client.secret),
                    ],
                    Some(&proof),
                )
                .await?;
            if let Some(issued) = header(&response, "dpop-nonce") {
                nonce = Some(issued);
            }
            let server_time = header(&response, "date")
                .and_then(|date| chrono::DateTime::parse_from_rfc2822(&date).ok())
                .map(|date| date.timestamp());
            let status = response.status().as_u16();
            if response.status().is_success() {
                return Ok((Self::tokens(response).await?, nonce));
            }
            let (code, description) = error_code(response).await;
            if status == 400
                && code.as_deref() == Some("use_dpop_nonce")
                && nonce.is_some()
                && !nonce_retried
            {
                nonce_retried = true;
                continue;
            }
            if status == 400
                && code.as_deref() == Some("invalid_dpop_proof")
                && !clock_retried
                && let Some(server) = server_time
            {
                clock_retried = true;
                self.clock_offset
                    .store(server - unix_secs(), Ordering::Relaxed);
                continue;
            }
            return Err(classify(
                status,
                code,
                description,
                "Google token refresh failed",
            ));
        }
    }

    /// Revoke a refresh token at Google (no DPoP proof), ending the grant on
    /// every device.
    pub async fn revoke(&self, token: &str) -> Result<(), OAuthError> {
        let response = self
            .post(&self.endpoints.revoke, &[("token", token)], None)
            .await?;
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status().as_u16();
        let (code, description) = error_code(response).await;
        let detail = description.as_deref().or(code.as_deref()).unwrap_or("");
        Err(OAuthError {
            message: format!(
                "Google did not confirm the revocation ({status} {detail}); remove bruh at {CONNECTIONS_URL}"
            ),
            code,
            status: Some(status),
            verdict: Verdict::Transient,
        })
    }
}

fn classify(
    status: u16,
    code: Option<String>,
    description: Option<String>,
    prefix: &str,
) -> OAuthError {
    let detail = description
        .clone()
        .or_else(|| code.clone())
        .unwrap_or_default();
    let (verdict, message) = match code.as_deref() {
        Some(code) if CLIENT_DISABLED_CODES.contains(&code) => {
            (Verdict::ClientDisabled, client_disabled_message())
        }
        Some(code) if DEAD_GRANT_CODES.contains(&code) => (
            Verdict::GrantEnded,
            format!(
                "Google sign-in ended ({detail}); {}",
                relogin(crate::PLAN_PROVIDER)
            ),
        ),
        _ => (
            Verdict::Transient,
            format!("{prefix} ({status} {detail})").replace(" )", ")"),
        ),
    };
    OAuthError {
        message,
        code,
        status: Some(status),
        verdict,
    }
}

fn header(response: &reqwest::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

async fn error_code(response: reqwest::Response) -> (Option<String>, Option<String>) {
    let body: Value = response.json().await.unwrap_or(Value::Null);
    (
        non_empty(&body["error"]),
        non_empty(&body["error_description"]),
    )
}

/// Identity claims of a checked ID token.
#[derive(Debug)]
pub(crate) struct Identity {
    pub sub: String,
    pub email: Option<String>,
}

/// Check the ID token returned with the code exchange: issuer, audience,
/// expiry (60 s skew) and the sign-in `nonce`. It arrives over TLS straight
/// from the token endpoint, so its signature is not re-verified (OIDC Core
/// section 3.1.3.7).
pub(crate) fn verify_id_token(
    token: &str,
    client_id: &str,
    nonce: &str,
    now_secs: i64,
) -> Result<Identity, OAuthError> {
    let invalid = |reason: &str| {
        OAuthError::new(
            Verdict::Invalid,
            format!("Google returned an invalid ID token ({reason})"),
        )
    };
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| invalid("unreadable"))?;
    let claims: Value = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| invalid("unreadable"))?;
    if !matches!(
        claims["iss"].as_str(),
        Some("https://accounts.google.com" | "accounts.google.com")
    ) {
        return Err(invalid("issuer"));
    }
    if claims["aud"].as_str() != Some(client_id) {
        return Err(invalid("audience"));
    }
    match claims["exp"].as_i64() {
        Some(exp) if exp + ID_TOKEN_SKEW_SECS >= now_secs => {}
        _ => return Err(invalid("expired")),
    }
    if claims["nonce"].as_str() != Some(nonce) {
        return Err(invalid("nonce"));
    }
    let sub = non_empty(&claims["sub"]).ok_or_else(|| invalid("subject"))?;
    Ok(Identity {
        sub,
        email: non_empty(&claims["email"]),
    })
}

/// One Google account's sign-in, as stored.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credentials {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix milliseconds.
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The ID token's immutable `sub`.
    pub account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_expires_at: Option<u64>,
    /// The DPoP private key the refresh token is bound to (base64url PKCS#8).
    pub dpop_key: String,
    /// Latest `DPoP-Nonce` Google issued, so the next refresh skips its challenge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpop_nonce: Option<String>,
    /// Set when Google ended the grant; kept so readiness can say so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
}

impl Credentials {
    /// A grant without the plan scope (declined, or turned off at Google)
    /// stays signed in but is off. An unreported scope is not evidence.
    pub fn plan_granted(&self) -> bool {
        self.scope
            .as_deref()
            .is_none_or(|scope| scope.split(' ').any(|s| s == PLAN_SCOPE))
    }
}

pub fn default_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".bruh").join("google-ai-ultra.json")
}

pub(crate) fn load(path: &Path) -> Result<Credentials> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "google-ai-ultra: not signed in (no credentials at {}); run `bruh providers google-ai-ultra/<name> login`",
            path.display()
        )
    })?;
    let credentials: Credentials = serde_json::from_str(&text).with_context(|| {
        format!(
            "google-ai-ultra: invalid credentials file {}",
            path.display()
        )
    })?;
    if credentials.access_token.is_empty() || credentials.refresh_token.is_empty() {
        bail!(
            "google-ai-ultra: credentials are incomplete; {}",
            relogin(crate::PLAN_PROVIDER)
        );
    }
    Ok(credentials)
}

pub(crate) fn save(path: &Path, credentials: &Credentials) -> Result<()> {
    write_private(path, &serde_json::to_vec_pretty(credentials)?)
}

/// Atomic owner-only (0600) write.
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("google-ai-ultra: credential path has no parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("google-ai-ultra: create {}", parent.display()))?;
    let temporary = parent.join(format!(".google-ai-ultra-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("google-ai-ultra: create {}", temporary.display()))?;
    use std::io::Write;
    if let Err(error) = file.write_all(data).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).context("google-ai-ultra: save credentials");
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("google-ai-ultra: replace {}", path.display()));
    }
    Ok(())
}

/// Machine-local request that the next sign-in force Google's consent screen.
///
/// Google asks that `prompt=consent` (and `login_hint`) be sent only when a
/// grant must be re-consented: the sign-in came back without the plan scope or
/// a refresh token, or Gemini refused a token for missing scopes. The request
/// sits beside the credential file and the next sign-in consumes it.
pub(crate) mod reconsent {
    use super::*;

    pub fn path(credentials: &Path) -> PathBuf {
        credentials.with_extension("reconsent.json")
    }

    /// Never fails: a lost request only means Google may not re-ask.
    pub fn request(credentials: &Path, email: Option<&str>) {
        let value = match email {
            Some(email) => serde_json::json!({ "email": email }),
            None => serde_json::json!({}),
        };
        let _ = write_private(&path(credentials), value.to_string().as_bytes());
    }

    /// `None` when no re-consent is pending; a damaged request still forces consent.
    pub fn read(credentials: &Path) -> Option<Option<String>> {
        let text = std::fs::read_to_string(path(credentials)).ok()?;
        Some(
            serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| non_empty(&value["email"])),
        )
    }

    pub fn clear(credentials: &Path) {
        let _ = std::fs::remove_file(path(credentials));
    }
}

/// The access token to send, refreshed when under five minutes remain or when
/// `rejected` is still the stored token.
///
/// The refresh runs in a spawned task so dropping the caller cannot abort it
/// after Google has answered and rotated the nonce.
#[cfg(test)]
pub(crate) async fn access_token(
    endpoint: &TokenEndpoint,
    path: &Path,
    rejected: Option<&str>,
) -> Result<String> {
    Ok(access_grant(endpoint, path, rejected).await?.token)
}

/// A usable access token and the DPoP key it is bound to.
pub(crate) struct Grant {
    pub token: String,
    /// Base64url PKCS#8, as stored.
    pub dpop_key: String,
}

/// [`access_token`] with the DPoP key API requests must prove possession of.
pub(crate) async fn access_grant(
    endpoint: &TokenEndpoint,
    path: &Path,
    rejected: Option<&str>,
) -> Result<Grant> {
    let endpoint = endpoint.clone();
    let path = path.to_path_buf();
    let rejected = rejected.map(str::to_string);
    tokio::spawn(async move { access_token_locked(&endpoint, &path, rejected.as_deref()).await })
        .await
        .context("google-ai-ultra: token refresh task failed")?
}

async fn access_token_locked(
    endpoint: &TokenEndpoint,
    path: &Path,
    rejected: Option<&str>,
) -> Result<Grant> {
    let _guard = TOKEN_LOCK.lock().await;
    let mut credentials = load(path)?;
    if let Some(ended) = &credentials.ended {
        bail!("google-ai-ultra: {ended}");
    }
    if !credentials.plan_granted() {
        bail!(plan_off_message());
    }
    let fresh = credentials.expires_at > unix_millis().saturating_add(REFRESH_EARLY_MS);
    if rejected.is_some_and(|rejected| rejected != credentials.access_token)
        || (rejected.is_none() && fresh)
    {
        return Ok(Grant {
            token: credentials.access_token,
            dpop_key: credentials.dpop_key,
        });
    }
    let Ok(key) = DpopKey::from_pkcs8(&credentials.dpop_key) else {
        let message = format!(
            "this sign-in has no usable DPoP key; {}",
            relogin(crate::PLAN_PROVIDER)
        );
        mark_ended(path, &credentials, &message)?;
        bail!("google-ai-ultra: {message}");
    };
    let before = (
        credentials.access_token.clone(),
        credentials.refresh_token.clone(),
    );
    match endpoint
        .refresh(
            &key,
            &credentials.refresh_token,
            credentials.dpop_nonce.clone(),
        )
        .await
    {
        Ok((tokens, nonce)) => {
            credentials.access_token = tokens.access;
            credentials.expires_at = tokens.expires_at;
            if let Some(refresh) = tokens.refresh {
                credentials.refresh_token = refresh;
            }
            // Google reports the grant's current scopes: a plan turned off at
            // Google shows the provider as off.
            if tokens.scope.is_some() {
                credentials.scope = tokens.scope;
            }
            credentials.dpop_nonce = nonce;
            let latest = load(path)?;
            if (latest.access_token, latest.refresh_token) != before {
                bail!("google-ai-ultra: credentials changed during refresh");
            }
            save(path, &credentials)?;
            if !credentials.plan_granted() {
                bail!(plan_off_message());
            }
            Ok(Grant {
                token: credentials.access_token,
                dpop_key: credentials.dpop_key,
            })
        }
        Err(error) if error.verdict == Verdict::GrantEnded => {
            mark_ended(path, &credentials, &error.message)?;
            Err(anyhow::Error::new(error).context("google-ai-ultra: sign-in ended"))
        }
        Err(error) if error.verdict == Verdict::Transient => {
            Err(anyhow::Error::new(bruh_core::provider::Interrupted::new(
                "google-ai-ultra: token refresh interrupted",
                anyhow::Error::new(error),
                true,
            )))
        }
        Err(error) => Err(anyhow::Error::new(error).context("google-ai-ultra")),
    }
}

/// Record that Google ended the grant, unless another sign-in replaced it meanwhile.
fn mark_ended(path: &Path, credentials: &Credentials, message: &str) -> Result<()> {
    let latest = load(path)?;
    if latest.refresh_token == credentials.refresh_token {
        let mut ended = latest;
        ended.ended = Some(message.to_string());
        save(path, &ended)?;
    }
    Ok(())
}

/// What a completed sign-in produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedIn {
    pub email: Option<String>,
    /// False when the user declined the plan scope: signed in, plan off.
    pub plan_granted: bool,
}

/// A browser sign-in whose loopback listener is already bound, so a fast
/// redirect cannot race server startup.
pub struct Login {
    url: String,
    listener: TcpListener,
    verifier: String,
    state: String,
    nonce: String,
    redirect_uri: String,
    path: PathBuf,
    endpoint: TokenEndpoint,
}

struct Authorization {
    code: String,
    callback: Option<TcpStream>,
}

pub(crate) async fn begin_login(endpoint: TokenEndpoint, path: PathBuf) -> Result<Login> {
    anyhow::ensure!(
        path.is_absolute(),
        "google-ai-ultra: auth_path must be an absolute path"
    );
    let Some(client) = endpoint.client.clone() else {
        bail!(CLIENT_NOT_CONFIGURED);
    };
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("google-ai-ultra: cannot listen on 127.0.0.1 for the Google sign-in")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let verifier = random_token(32)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_token(32)?;
    let nonce = random_token(32)?;
    let mut url = reqwest::Url::parse(&endpoint.endpoints.authorize)
        .context("google-ai-ultra: invalid authorization endpoint")?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("client_id", &client.id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", SCOPES)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("access_type", "offline");
        // Only a grant that came back short, or was refused for missing
        // scopes, re-asks consent.
        if let Some(email) = reconsent::read(&path) {
            query.append_pair("prompt", "consent");
            if let Some(email) = email {
                query.append_pair("login_hint", &email);
            }
        }
    }
    Ok(Login {
        url: url.into(),
        listener,
        verifier,
        state,
        nonce,
        redirect_uri,
        path,
        endpoint,
    })
}

impl Login {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub async fn complete(self) -> Result<SignedIn> {
        let authorization = tokio::time::timeout(CALLBACK_TIMEOUT, self.callback())
            .await
            .context("google-ai-ultra: sign-in timed out waiting for the browser")??;
        self.finish(authorization).await
    }

    /// Complete from the loopback callback or a pasted redirect URL / code,
    /// for a browser on another machine.
    pub async fn complete_with_manual<F>(self, manual: F) -> Result<SignedIn>
    where
        F: std::future::Future<Output = Result<Option<String>>>,
    {
        let authorization = tokio::time::timeout(CALLBACK_TIMEOUT, self.choose(manual))
            .await
            .context(
                "google-ai-ultra: sign-in timed out waiting for the browser or pasted code",
            )??;
        self.finish(authorization).await
    }

    async fn choose<F>(&self, manual: F) -> Result<Authorization>
    where
        F: std::future::Future<Output = Result<Option<String>>>,
    {
        tokio::pin!(manual);
        tokio::select! {
            callback = self.callback() => callback,
            input = &mut manual => match input? {
                Some(input) => self.manual_authorization(&input),
                None => self.callback().await,
            }
        }
    }

    fn manual_authorization(&self, input: &str) -> Result<Authorization> {
        let input = input.trim();
        if input.is_empty() {
            bail!("google-ai-ultra: pasted authorization code is empty");
        }
        let code = if input.contains("://") {
            let url = reqwest::Url::parse(input)
                .context("google-ai-ultra: pasted redirect is not a URL")?;
            let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            if let Some(error) = query.get("error") {
                return Err(authorization_error(error));
            }
            if query.get("state") != Some(&self.state) {
                bail!(
                    "google-ai-ultra: pasted redirect belongs to a different sign-in attempt; retry with the newly opened URL"
                );
            }
            query
                .get("code")
                .filter(|code| !code.is_empty())
                .context("google-ai-ultra: pasted redirect has no authorization code")?
                .clone()
        } else {
            if input.chars().any(char::is_whitespace) {
                bail!("google-ai-ultra: pasted authorization code contains whitespace");
            }
            input.to_string()
        };
        Ok(Authorization {
            code,
            callback: None,
        })
    }

    async fn callback(&self) -> Result<Authorization> {
        loop {
            let (mut stream, _) = self
                .listener
                .accept()
                .await
                .context("google-ai-ultra: sign-in callback listener failed")?;
            let mut request = [0_u8; 8192];
            let read = stream
                .read(&mut request)
                .await
                .context("google-ai-ultra: sign-in callback was unreadable")?;
            let first = String::from_utf8_lossy(&request[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let Some(target) = first.split_whitespace().nth(1) else {
                respond(&mut stream, "400 Bad Request", "<h1>Bad request</h1>").await;
                continue;
            };
            let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
                respond(&mut stream, "400 Bad Request", "<h1>Bad request</h1>").await;
                continue;
            };
            if url.path() != CALLBACK_PATH {
                respond(&mut stream, "404 Not Found", "<h1>Not found</h1>").await;
                continue;
            }
            let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            if let Some(error) = query.get("error") {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "<h1>Sign-in was not completed</h1><p>Return to bruh for details.</p>",
                )
                .await;
                return Err(authorization_error(error));
            }
            if query.get("state") != Some(&self.state) {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "<h1>Sign-in state mismatch</h1>",
                )
                .await;
                bail!("google-ai-ultra: sign-in state mismatch");
            }
            let code = query
                .get("code")
                .filter(|code| !code.is_empty())
                .context("google-ai-ultra: sign-in callback omitted the authorization code")?
                .clone();
            return Ok(Authorization {
                code,
                callback: Some(stream),
            });
        }
    }

    async fn finish(self, mut authorization: Authorization) -> Result<SignedIn> {
        let result = self.exchange(&authorization.code).await;
        if let Some(callback) = authorization.callback.as_mut() {
            let (status, body) = match &result {
                Ok(signed_in) if signed_in.plan_granted => (
                    "200 OK",
                    "<h1>Signed in</h1><p>You can close this window and return to bruh.</p>",
                ),
                Ok(_) => (
                    "200 OK",
                    "<h1>Signed in, plan not granted</h1><p>Return to bruh for details.</p>",
                ),
                Err(_) => (
                    "500 Internal Server Error",
                    "<h1>Sign-in failed</h1><p>Return to bruh for details.</p>",
                ),
            };
            respond(callback, status, body).await;
        }
        result
    }

    async fn exchange(&self, code: &str) -> Result<SignedIn> {
        let client = self.endpoint.client()?.clone();
        // A key per sign-in: the grant Google binds to it lives and dies with
        // this stored credential.
        let key = DpopKey::generate()?;
        let tokens = self
            .endpoint
            .exchange_code(&key, code, &self.verifier, &self.redirect_uri)
            .await
            .map_err(|error| anyhow::Error::new(error).context("google-ai-ultra"))?;
        let id_token = tokens
            .id_token
            .as_deref()
            .context("google-ai-ultra: Google did not return an ID token")?;
        let identity = verify_id_token(id_token, &client.id, &self.nonce, unix_secs())
            .map_err(|error| anyhow::Error::new(error).context("google-ai-ultra"))?;
        let plan_granted = tokens
            .scope
            .as_deref()
            .is_some_and(|scope| scope.split(' ').any(|s| s == PLAN_SCOPE));
        // A short grant only heals through Google's consent screen: the next
        // sign-in forces it for this account. A user who declined the plan
        // stays signed in with the plan off.
        if !plan_granted || tokens.refresh.is_none() {
            reconsent::request(&self.path, identity.email.as_deref());
        }
        let Some(refresh) = tokens.refresh else {
            bail!(
                "google-ai-ultra: Google did not return a refresh token; {}",
                relogin(crate::PLAN_PROVIDER)
            );
        };
        if plan_granted {
            reconsent::clear(&self.path);
        }
        let credentials = Credentials {
            access_token: tokens.access,
            refresh_token: refresh,
            expires_at: tokens.expires_at,
            scope: tokens.scope,
            account_id: identity.sub,
            email: identity.email.clone(),
            refresh_expires_at: tokens.refresh_expires_at,
            dpop_key: key.pkcs8().to_string(),
            dpop_nonce: None,
            ended: None,
        };
        let _guard = TOKEN_LOCK.lock().await;
        save(&self.path, &credentials)?;
        Ok(SignedIn {
            email: identity.email,
            plan_granted,
        })
    }
}

fn authorization_error(error: &str) -> anyhow::Error {
    match error {
        "access_denied" => anyhow::anyhow!("google-ai-ultra: Google sign-in was canceled"),
        code if CLIENT_DISABLED_CODES.contains(&code) || code == "unauthorized_client" => {
            anyhow::anyhow!("google-ai-ultra: {}", client_disabled_message())
        }
        other => anyhow::anyhow!("google-ai-ultra: Google sign-in returned {other}"),
    }
}

/// What signing out did.
#[derive(Debug)]
pub struct SignedOut {
    pub email: Option<String>,
}

/// Revoke the grant at Google, signing bruh out of that account everywhere,
/// and delete the stored credential (refresh token and DPoP key) even when
/// Google does not confirm the revocation.
pub(crate) async fn sign_out(endpoint: &TokenEndpoint, path: &Path) -> Result<SignedOut> {
    let _guard = TOKEN_LOCK.lock().await;
    let credentials = load(path)?;
    std::fs::remove_file(path)
        .with_context(|| format!("google-ai-ultra: remove {}", path.display()))?;
    endpoint
        .revoke(&credentials.refresh_token)
        .await
        .map_err(|error| {
            anyhow::Error::new(error)
                .context("google-ai-ultra: signed out on this machine, but the revocation failed")
        })?;
    Ok(SignedOut {
        email: credentials.email,
    })
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let body = format!("<!doctype html><meta charset=utf-8><title>bruh sign-in</title>{body}");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub(crate) fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn unix_secs() -> i64 {
    (unix_millis() / 1000) as i64
}
