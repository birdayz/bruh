//! Codex authentication and OAuth flow.
//!
//! A ChatGPT subscription provides an OAuth token for the ChatGPT backend,
//! stored at `~/.codex/auth.json`. This module supports interactive browser
//! login via PKCE, token refresh, and loading credentials compatible with the
//! official `codex` CLI.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use bruh_core::provider::Interrupted;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REFRESH_EARLY: u64 = 5 * 60 * 1000;
const SCOPES: &[&str] = &[
    "openid",
    "profile",
    "email",
    "offline_access",
    "api.connectors.read",
    "api.connectors.invoke",
];

static TOKEN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Serialize, Deserialize)]
struct AuthFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_mode: Option<String>,
    #[serde(
        rename = "OPENAI_API_KEY",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    openai_api_key: Option<String>,
    tokens: Option<Tokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_refresh: Option<String>,
    /// What else the Codex CLI keeps in its file, written back unchanged.
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct Tokens {
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<u64>,
    account_id: Option<String>,
}

/// OpenAI refused the saved credentials outright: a revoked or invalidated
/// token (enrolling a security key revokes every existing session), or a
/// refresh token that no longer works. Neither retrying nor refreshing can fix
/// it; only a new login can.
///
/// Carries a digest of the refused access token, never the token, so the
/// provider can tell whether the saved login has changed since.
#[derive(Debug)]
pub(crate) struct Refused {
    message: String,
    pub(crate) token: Fingerprint,
}

impl Refused {
    pub(crate) fn new(message: String, access_token: &str) -> Self {
        Refused {
            message,
            token: fingerprint(access_token),
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

pub(crate) type Fingerprint = [u8; 32];

pub(crate) fn fingerprint(access_token: &str) -> Fingerprint {
    Sha256::digest(access_token.as_bytes()).into()
}

#[derive(Debug, Clone)]
pub struct Auth {
    pub access_token: String,
    pub account_id: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
}

pub fn default_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".codex").join("auth.json")
}

pub fn load(path: &Path) -> Result<Auth> {
    let data = std::fs::read_to_string(path).with_context(|| {
        format!(
            "no Codex credentials at {}: run `bruh providers codex/<name> login`",
            path.display()
        )
    })?;
    let parsed: AuthFile = serde_json::from_str(&data)
        .with_context(|| format!("{} is not readable as Codex credentials", path.display()))?;
    auth_from_file(parsed, path)
}

fn auth_from_file(parsed: AuthFile, path: &Path) -> Result<Auth> {
    let tokens = parsed.tokens.unwrap_or_default();
    let access_token = tokens.access_token.unwrap_or_default();
    let refresh_token = tokens.refresh_token.filter(|t| !t.is_empty());
    let mut account_id = tokens.account_id.unwrap_or_default();

    if account_id.is_empty() {
        if let Some(id_token) = &tokens.id_token
            && let Some(extracted) = extract_account_id_from_jwt(id_token)
        {
            account_id = extracted;
        } else if let Some(extracted) = extract_account_id_from_jwt(&access_token) {
            account_id = extracted;
        }
    }

    if (access_token.is_empty() && refresh_token.is_none()) || account_id.is_empty() {
        bail!(
            "{} has no usable credentials: run `bruh providers codex/<name> login`",
            path.display()
        );
    }

    let expires_at = extract_exp_from_jwt(&access_token);

    Ok(Auth {
        access_token,
        account_id,
        refresh_token,
        expires_at,
    })
}

/// Quota reads require the saved subscription identity, not API-key mode. This
/// check does not alter generation authentication or launch a login flow.
pub(crate) async fn subscription_auth_or_refresh(
    path: &Path,
    http: &reqwest::Client,
) -> Result<Auth> {
    let data = std::fs::read(path)?;
    let file: AuthFile = serde_json::from_slice(&data)?;
    if file
        .auth_mode
        .as_deref()
        .is_some_and(|mode| mode != "chatgpt")
    {
        bail!("subscription authentication required");
    }
    // Mode and identity come from the same atomic file observation.
    let auth = refresh_if_needed(path, http, auth_from_file(file, path)?).await?;
    if extract_account_id_from_jwt(&auth.access_token)
        .is_some_and(|account| account != auth.account_id)
    {
        bail!("subscription identity mismatch");
    }
    Ok(auth)
}

pub async fn auth_or_refresh(path: &Path, http: &reqwest::Client) -> Result<Auth> {
    auth_or_refresh_at(path, http, TOKEN_URL).await
}

async fn auth_or_refresh_at(path: &Path, http: &reqwest::Client, token_url: &str) -> Result<Auth> {
    refresh_if_needed_at(path, http, token_url, load(path)?).await
}

async fn refresh_if_needed(path: &Path, http: &reqwest::Client, auth: Auth) -> Result<Auth> {
    refresh_if_needed_at(path, http, TOKEN_URL, auth).await
}

async fn refresh_if_needed_at(
    path: &Path,
    http: &reqwest::Client,
    token_url: &str,
    auth: Auth,
) -> Result<Auth> {
    let now = now_millis();
    let is_expired = match auth.expires_at {
        Some(exp) => exp <= now.saturating_add(REFRESH_EARLY),
        None => false,
    };
    if is_expired && auth.refresh_token.is_some() {
        refresh_at(path, http, token_url, Some(&auth.access_token)).await
    } else {
        Ok(auth)
    }
}

/// Refresh the saved credentials.
///
/// The lock acquisition, token exchange, and credential write run in a spawned
/// task so dropping the caller (e.g. turn cancellation or a quota deadline)
/// cannot abort an in-flight refresh-token rotation after the IdP spends it.
pub async fn refresh(
    path: &Path,
    http: &reqwest::Client,
    rejected_token: Option<&str>,
) -> Result<Auth> {
    refresh_at(path, http, TOKEN_URL, rejected_token).await
}

async fn refresh_at(
    path: &Path,
    http: &reqwest::Client,
    token_url: &str,
    rejected_token: Option<&str>,
) -> Result<Auth> {
    let path = path.to_path_buf();
    let http = http.clone();
    let token_url = token_url.to_string();
    let rejected_token = rejected_token.map(str::to_string);
    tokio::spawn(async move {
        refresh_locked(&path, &http, &token_url, rejected_token.as_deref()).await
    })
    .await
    .context("codex: token refresh task failed")?
}

async fn refresh_locked(
    path: &Path,
    http: &reqwest::Client,
    token_url: &str,
    rejected_token: Option<&str>,
) -> Result<Auth> {
    let _guard = TOKEN_LOCK.lock().await;
    let auth = load(path)?;
    if rejected_token.is_some_and(|rejected| rejected != auth.access_token) {
        return Ok(auth);
    }
    let Some(refresh_token) = &auth.refresh_token else {
        return Err(Refused::new(
            "codex: token expired and has no refresh token; run `bruh providers codex/<name> login`"
                .into(),
            &auth.access_token,
        )
        .into());
    };

    let response = http
        .post(token_url)
        .form(&[
            ("client_id", CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
        ])
        .send()
        .await
        .map_err(|error| {
            let retryable = error.is_connect() || error.is_timeout() || error.is_request();
            let error = anyhow::Error::new(error).context("codex: token refresh request failed");
            if retryable {
                Interrupted::new("codex: token refresh interrupted", error, true).into()
            } else {
                error
            }
        })?;

    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(refresh_failure(status, &text, &auth.access_token));
    }
    let refreshed: TokenResponse =
        serde_json::from_str(&text).context("codex: invalid token refresh response")?;
    if refreshed.access_token.is_empty() {
        bail!("codex: token refresh response omitted access_token");
    }

    let new_account_id = refreshed
        .account_id
        .or_else(|| {
            refreshed
                .id_token
                .as_deref()
                .and_then(extract_account_id_from_jwt)
        })
        .or_else(|| extract_account_id_from_jwt(&refreshed.access_token))
        .unwrap_or_else(|| auth.account_id.clone());

    let new_refresh = refreshed
        .refresh_token
        .unwrap_or_else(|| refresh_token.clone());
    let new_expires_at = extract_exp_from_jwt(&refreshed.access_token).or_else(|| {
        refreshed
            .expires_in
            .map(|s| now_millis().saturating_add(s.saturating_mul(1000)))
    });

    save_tokens(
        path,
        &Tokens {
            // The Codex CLI cannot read its file without one.
            id_token: refreshed.id_token.or_else(|| saved_id_token(path)),
            access_token: Some(refreshed.access_token.clone()),
            refresh_token: Some(new_refresh.clone()),
            account_id: Some(new_account_id.clone()),
        },
    )?;

    Ok(Auth {
        access_token: refreshed.access_token,
        account_id: new_account_id,
        refresh_token: Some(new_refresh),
        expires_at: new_expires_at,
    })
}

fn saved_id_token(path: &Path) -> Option<String> {
    let data = std::fs::read_to_string(path).ok()?;
    let saved: AuthFile = serde_json::from_str(&data).ok()?;
    saved.tokens?.id_token
}

/// Refresh after the backend answered 401. `None` means the login itself is
/// refused, so the 401 stands. A refresh that failed for another reason says
/// nothing about the login, and its error is returned as it is.
pub(crate) async fn refresh_rejected(
    path: &Path,
    http: &reqwest::Client,
    rejected_token: &str,
) -> Result<Option<Auth>> {
    refresh_rejected_at(path, http, TOKEN_URL, rejected_token).await
}

async fn refresh_rejected_at(
    path: &Path,
    http: &reqwest::Client,
    token_url: &str,
    rejected_token: &str,
) -> Result<Option<Auth>> {
    match refresh_at(path, http, token_url, Some(rejected_token)).await {
        Ok(auth) => Ok(Some(auth)),
        Err(error) if error.is::<Refused>() => Ok(None),
        Err(error) => Err(error),
    }
}

/// The response was already decoded by reqwest. Keep that complete private
/// text for human diagnostics, never label it as the raw received bytes.
fn refresh_failure(
    status: reqwest::StatusCode,
    decoded_text: &str,
    access_token: &str,
) -> anyhow::Error {
    let summary =
        format!("codex: token refresh failed ({status}); run `bruh providers codex/<name> login`");
    // 400/401 is OpenAI rejecting the refresh token itself (expired,
    // reused, invalidated). Anything else may pass, so it is not a verdict
    // on the login.
    let error = if matches!(status.as_u16(), 400 | 401) {
        Refused::new(summary.clone(), access_token).into()
    } else if status.is_server_error() {
        let error = anyhow::anyhow!(summary.clone());
        Interrupted::new(summary.clone(), error, true).into()
    } else {
        anyhow::anyhow!(summary.clone())
    };
    let report = format!(
        "codex: decoded OAuth refresh-response text (HTTP {status}; control characters escaped; not raw received bytes)\n\n{decoded_text:?}"
    );
    bruh_core::diagnostics::attach(error, summary, report)
}

/// A browser login whose loopback listener is already bound.
pub struct Login {
    url: String,
    listener: TcpListener,
    verifier: String,
    state: String,
    path: PathBuf,
    http: reqwest::Client,
    token_url: String,
}

#[derive(Debug)]
struct Authorization {
    code: String,
    callback: Option<TcpStream>,
}

impl Login {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn complete(self) -> Result<()> {
        let authorization = tokio::time::timeout(CALLBACK_TIMEOUT, self.callback())
            .await
            .context("codex: login timed out waiting for the browser")??;
        self.finish(authorization).await
    }

    pub async fn complete_with_manual<F>(self, manual: F) -> Result<()>
    where
        F: std::future::Future<Output = Result<Option<String>>>,
    {
        let authorization = tokio::time::timeout(CALLBACK_TIMEOUT, self.choose(manual))
            .await
            .context("codex: login timed out waiting for the browser or pasted code")??;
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
            bail!("codex: pasted authorization code is empty");
        }
        let code = if input.contains("://") {
            let url =
                reqwest::Url::parse(input).context("codex: pasted OAuth redirect is not a URL")?;
            let query: std::collections::HashMap<_, _> = url
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            if let Some(error) = query.get("error") {
                bail!("codex: OpenAI OAuth returned {error}");
            }
            if query.get("state").map(String::as_str) != Some(self.state.as_str()) {
                bail!(
                    "codex: pasted OAuth redirect belongs to a different login attempt; retry with the newly opened URL"
                );
            }
            query
                .get("code")
                .filter(|code| !code.is_empty())
                .context("codex: pasted OAuth redirect has no authorization code")?
                .clone()
        } else {
            if input.chars().any(char::is_whitespace) {
                bail!("codex: pasted authorization code contains whitespace");
            }
            input.to_string()
        };
        Ok(Authorization {
            code,
            callback: None,
        })
    }

    async fn finish(self, mut authorization: Authorization) -> Result<()> {
        let result = exchange_code(
            &self.http,
            &self.token_url,
            &authorization.code,
            &self.verifier,
            &self.path,
        )
        .await;
        if let Some(callback) = authorization.callback.as_mut() {
            match &result {
                Ok(()) => {
                    respond(
                        callback,
                        "200 OK",
                        "<h1>Authentication complete</h1><p>You can close this window and return to Bruh.</p>",
                    )
                    .await;
                }
                Err(_) => {
                    respond(
                        callback,
                        "500 Internal Server Error",
                        "<h1>Authentication failed</h1><p>Return to Bruh for details.</p>",
                    )
                    .await;
                }
            }
        }
        result
    }

    async fn callback(&self) -> Result<Authorization> {
        loop {
            let (mut stream, _) = self
                .listener
                .accept()
                .await
                .context("codex: OAuth callback listener failed")?;
            let mut request = [0_u8; 8192];
            let read = stream
                .read(&mut request)
                .await
                .context("codex: OAuth callback was unreadable")?;
            let first = String::from_utf8_lossy(&request[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let Some(target) = first.split_whitespace().nth(1) else {
                respond(&mut stream, "400 Bad Request", "<h1>Bad request</h1>").await;
                continue;
            };
            let url = match reqwest::Url::parse(&format!("http://localhost{target}")) {
                Ok(url) => url,
                Err(_) => {
                    respond(&mut stream, "400 Bad Request", "<h1>Bad request</h1>").await;
                    continue;
                }
            };
            if url.path() != "/auth/callback" {
                respond(&mut stream, "404 Not Found", "<h1>Not found</h1>").await;
                continue;
            }
            let query: std::collections::HashMap<_, _> = url
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            if let Some(error) = query.get("error") {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "<h1>Authentication was not completed</h1>",
                )
                .await;
                bail!("codex: OpenAI OAuth returned {error}");
            }
            if query.get("state").map(String::as_str) != Some(self.state.as_str()) {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "<h1>Authentication state mismatch</h1>",
                )
                .await;
                bail!("codex: OAuth state mismatch");
            }
            let code = query
                .get("code")
                .filter(|code| !code.is_empty())
                .context("codex: OAuth callback omitted the authorization code")?
                .clone();
            return Ok(Authorization {
                code,
                callback: Some(stream),
            });
        }
    }
}

pub async fn begin_login() -> Result<Login> {
    begin_login_with_endpoints(default_path(), AUTH_URL, TOKEN_URL, "127.0.0.1:1455").await
}

/// Start a login that saves credentials to the selected absolute path.
pub async fn begin_login_at(path: PathBuf) -> Result<Login> {
    anyhow::ensure!(
        path.is_absolute(),
        "codex: auth_path must be an absolute path"
    );
    begin_login_with_endpoints(path, AUTH_URL, TOKEN_URL, "127.0.0.1:1455").await
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use std::future::Future;
    use std::path::{Path, PathBuf};

    #[derive(Clone)]
    pub(super) struct Transport {
        pub(super) auth_url: String,
        pub(super) token_url: String,
        pub(super) credential_paths: Vec<PathBuf>,
    }

    tokio::task_local! {
        pub(super) static TRANSPORT: Transport;
    }

    /// Redirect real public login calls to a loopback fixture in this task.
    /// Only the listed credential destinations may be written. This prevents a
    /// routing regression from touching the user's ambient credentials.
    pub async fn login_scope<F: Future>(
        origin: &str,
        credential_paths: &[impl AsRef<Path>],
        operation: F,
    ) -> F::Output {
        let origin = reqwest::Url::parse(origin).expect("valid test OAuth origin");
        assert_eq!(origin.scheme(), "http");
        assert_eq!(origin.host_str(), Some("127.0.0.1"));
        let credential_paths: Vec<_> = credential_paths
            .iter()
            .map(|path| path.as_ref().to_path_buf())
            .collect();
        assert!(credential_paths.iter().all(|path| path.is_absolute()));
        TRANSPORT
            .scope(
                Transport {
                    auth_url: origin.join("/authorize").unwrap().into(),
                    token_url: origin.join("/token").unwrap().into(),
                    credential_paths,
                },
                operation,
            )
            .await
    }
}

async fn begin_login_with_endpoints(
    path: PathBuf,
    auth_url: &str,
    token_url: &str,
    bind: &str,
) -> Result<Login> {
    #[cfg(any(test, feature = "test-support"))]
    let transport = test_support::TRANSPORT.try_with(Clone::clone).ok();
    #[cfg(any(test, feature = "test-support"))]
    let (auth_url, token_url, bind) = if let Some(transport) = &transport {
        anyhow::ensure!(
            transport.credential_paths.contains(&path),
            "codex: test login destination is outside the fixture"
        );
        (
            transport.auth_url.as_str(),
            transport.token_url.as_str(),
            "127.0.0.1:0",
        )
    } else {
        (auth_url, token_url, bind)
    };
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("codex: cannot listen on localhost for OAuth ({bind})"))?;
    let verifier = random_urlsafe(32)?;
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let state = random_urlsafe(32)?;
    let mut url = reqwest::Url::parse(auth_url).context("codex: invalid OAuth endpoint")?;
    url.query_pairs_mut()
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", &SCOPES.join(" "))
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", &state);
    let http = reqwest::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .tls_built_in_webpki_certs(true);
    #[cfg(any(test, feature = "test-support"))]
    let http = if transport.is_some() {
        http.no_proxy()
    } else {
        http
    };
    Ok(Login {
        url: url.into(),
        listener,
        verifier,
        state,
        path,
        http: http.build().expect("Client::new()"),
        token_url: token_url.to_string(),
    })
}

async fn exchange_code(
    http: &reqwest::Client,
    token_url: &str,
    code: &str,
    verifier: &str,
    path: &Path,
) -> Result<()> {
    let response = http
        .post(token_url)
        .form(&[
            ("client_id", CLIENT_ID),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .context("codex: authorization code exchange failed")?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "codex: authorization code exchange failed ({status}): {}",
            text.chars().take(600).collect::<String>()
        );
    }
    let token: TokenResponse =
        serde_json::from_str(&text).context("codex: invalid authorization response")?;
    let refresh_token = token
        .refresh_token
        .filter(|t| !t.is_empty())
        .context("codex: OpenAI returned no refresh token; retry login")?;
    if token.access_token.is_empty() {
        bail!("codex: OpenAI returned no access token");
    }

    let account_id = token
        .account_id
        .or_else(|| {
            token
                .id_token
                .as_deref()
                .and_then(extract_account_id_from_jwt)
        })
        .or_else(|| extract_account_id_from_jwt(&token.access_token))
        .context("codex: cannot extract chatgpt_account_id from tokens")?;

    save_tokens(
        path,
        &Tokens {
            id_token: token.id_token,
            access_token: Some(token.access_token),
            refresh_token: Some(refresh_token),
            account_id: Some(account_id),
        },
    )
}

fn save_tokens(path: &Path, tokens: &Tokens) -> Result<()> {
    let parent = path
        .parent()
        .context("codex: credential path has no parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("codex: create {}", parent.display()))?;

    let mut auth_file = if let Ok(data) = std::fs::read_to_string(path) {
        serde_json::from_str::<AuthFile>(&data).unwrap_or(AuthFile {
            auth_mode: Some("chatgpt".into()),
            openai_api_key: None,
            tokens: None,
            last_refresh: None,
            other: Default::default(),
        })
    } else {
        AuthFile {
            auth_mode: Some("chatgpt".into()),
            openai_api_key: None,
            tokens: None,
            last_refresh: None,
            other: Default::default(),
        }
    };

    auth_file.auth_mode = Some("chatgpt".into());
    auth_file.tokens = Some(tokens.clone());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    auth_file.last_refresh = Some(format_iso(now_secs));

    let temporary = parent.join(format!(".codex-{}.tmp", uuid::Uuid::new_v4()));
    let data = serde_json::to_vec_pretty(&auth_file)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("codex: create {}", temporary.display()))?;
    use std::io::Write;
    if let Err(error) = file.write_all(&data).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).context("codex: save credentials");
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("codex: replace {}", path.display()));
    }
    Ok(())
}

fn decode_jwt_payload(jwt: &str) -> Option<serde_json::Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let bytes = engine
        .decode(payload.as_bytes())
        .or_else(|_| {
            let mut padded = payload.to_string();
            while padded.len() % 4 != 0 {
                padded.push('=');
            }
            base64::engine::general_purpose::URL_SAFE.decode(padded.as_bytes())
        })
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn extract_account_id_from_jwt(jwt: &str) -> Option<String> {
    let payload = decode_jwt_payload(jwt)?;
    if let Some(auth) = payload.get("https://api.openai.com/auth")
        && let Some(account_id) = auth.get("chatgpt_account_id").and_then(|v| v.as_str())
        && !account_id.is_empty()
    {
        return Some(account_id.to_string());
    }
    if let Some(account_id) = payload.get("chatgpt_account_id").and_then(|v| v.as_str())
        && !account_id.is_empty()
    {
        return Some(account_id.to_string());
    }
    if let Some(account_id) = payload.get("account_id").and_then(|v| v.as_str())
        && !account_id.is_empty()
    {
        return Some(account_id.to_string());
    }
    None
}

fn extract_exp_from_jwt(jwt: &str) -> Option<u64> {
    let payload = decode_jwt_payload(jwt)?;
    let exp_sec = payload.get("exp")?.as_u64()?;
    Some(exp_sec.saturating_mul(1000))
}

fn random_urlsafe(bytes: usize) -> Result<String> {
    let mut random = vec![0_u8; bytes];
    getrandom::fill(&mut random)
        .map_err(|error| anyhow::anyhow!("codex: system random source failed: {error}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn format_iso(secs: u64) -> String {
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let days = (secs / 86400) as i64;
    let (y, mon, d) = days_to_ymd(days);
    format!("{y:04}-{mon:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn days_to_ymd(days: i64) -> (i32, u32, u32) {
    let z = days + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m, d)
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let body = format!("<!doctype html><meta charset=utf-8><title>Bruh login</title>{body}");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn explicit_login_rejects_relative_paths_before_binding() {
        for path in ["", "auth.json", "../auth.json"] {
            assert!(begin_login_at(PathBuf::from(path)).await.is_err());
        }
    }

    #[tokio::test]
    async fn public_login_saves_each_selected_path_without_changing_another_login() {
        use tokio::io::AsyncBufReadExt;

        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("first/auth.json");
        let second_path = dir.path().join("second/auth.json");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for token in ["first-fixture", "second-fixture"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = tokio::io::BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut request = vec![0; length];
                stream.read_exact(&mut request).await.unwrap();
                assert!(
                    String::from_utf8(request)
                        .unwrap()
                        .contains("code=fixture-code")
                );
                let body = serde_json::json!({
                    "access_token": token,
                    "refresh_token": "fixture-refresh",
                    "account_id": "fixture-account"
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        test_support::login_scope(&origin, &[&first_path, &second_path], async {
            for path in [&first_path, &second_path] {
                let login = begin_login_at(path.clone()).await.unwrap();
                assert_eq!(&login.path, path);
                login
                    .complete_with_manual(async { Ok(Some("fixture-code".into())) })
                    .await
                    .unwrap();
            }
        })
        .await;
        server.await.unwrap();
        assert_eq!(load(&first_path).unwrap().access_token, "first-fixture");
        assert_eq!(load(&second_path).unwrap().access_token, "second-fixture");
    }

    #[tokio::test]
    async fn login_url_has_pkce_and_query_params() {
        let dir = tempfile::tempdir().unwrap();
        let login = begin_login_with_endpoints(
            dir.path().join("auth.json"),
            "https://auth.example/authorize",
            "https://auth.example/token",
            "127.0.0.1:0",
        )
        .await
        .unwrap();
        let url = reqwest::Url::parse(login.url()).unwrap();
        let query: std::collections::HashMap<_, _> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(query["client_id"], CLIENT_ID);
        assert_eq!(query["redirect_uri"], REDIRECT_URI);
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["id_token_add_organizations"], "true");
        assert_eq!(query["codex_cli_simplified_flow"], "true");
        assert_ne!(query["state"], login.verifier);
        assert!(query["scope"].contains("api.connectors.read"));
    }

    #[tokio::test]
    async fn manual_login_accepts_the_redirect_or_code_and_validates_url_state() {
        let dir = tempfile::tempdir().unwrap();
        let login = begin_login_with_endpoints(
            dir.path().join("auth.json"),
            "https://auth.example/authorize",
            "https://auth.example/token",
            "127.0.0.1:0",
        )
        .await
        .unwrap();
        let redirect = format!(
            "http://localhost:1455/auth/callback?code=from-url&state={}",
            login.state
        );
        assert_eq!(
            login.manual_authorization(&redirect).unwrap().code,
            "from-url"
        );
        assert_eq!(
            login.manual_authorization("bare-code").unwrap().code,
            "bare-code"
        );
        assert!(
            login
                .manual_authorization("http://localhost:1455/auth/callback?code=wrong&state=wrong")
                .unwrap_err()
                .to_string()
                .contains("different login attempt")
        );
    }

    #[test]
    fn refresh_failure_keeps_complete_decoded_text_private_and_preserves_refusal_classification() {
        use bruh_core::diagnostics::{diagnostic_error, model_error};

        let text = format!(
            "REFRESH_BODY_SENTINEL\u{1b}\r\n\t\0{}REFRESH_BODY_TAIL",
            "héllo ".repeat(150)
        );
        assert!(text.chars().count() > 600);
        let token = "ACCESS_TOKEN_MUST_NOT_LEAK";
        for (status, refused) in [
            (reqwest::StatusCode::BAD_REQUEST, true),
            (reqwest::StatusCode::UNAUTHORIZED, true),
            (reqwest::StatusCode::INSUFFICIENT_STORAGE, false),
        ] {
            let error = refresh_failure(status, &text, token);
            let expected = format!(
                "codex: token refresh failed ({status}); run `bruh providers codex/<name> login`"
            );
            assert_eq!(model_error(&error), expected);
            assert_eq!(error.to_string(), expected);
            for rendered in [
                model_error(&error),
                format!("{error:#}"),
                format!("{error:?}"),
            ] {
                assert!(!rendered.contains("REFRESH_BODY_SENTINEL"), "{rendered}");
                assert!(!rendered.contains("REFRESH_BODY_TAIL"), "{rendered}");
                assert!(!rendered.contains(token), "{rendered}");
            }
            let human = diagnostic_error(&error);
            assert!(
                human.contains("decoded OAuth refresh-response text"),
                "{human}"
            );
            assert!(human.contains("not raw received bytes"), "{human}");
            assert_eq!(human.matches(&format!("{text:?}")).count(), 1);
            assert!(human.contains("REFRESH_BODY_TAIL"), "{human}");
            assert!(!human.contains('\u{1b}'), "{human}");
            assert!(!human.contains(token), "{human}");
            match error.downcast_ref::<Refused>() {
                Some(refusal) => {
                    assert!(refused, "{status}");
                    assert_eq!(refusal.token, fingerprint(token));
                }
                None => assert!(!refused, "{status}"),
            }
        }
    }

    #[test]
    fn extracts_account_id_and_exp_from_jwt() {
        let payload = serde_json::json!({
            "exp": 1789285420,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "test-account-id"
            }
        });
        let payload_bytes = serde_json::to_vec(&payload).unwrap();
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload_bytes);
        let jwt = format!("header.{encoded}.sig");

        assert_eq!(
            extract_account_id_from_jwt(&jwt),
            Some("test-account-id".to_string())
        );
        assert_eq!(extract_exp_from_jwt(&jwt), Some(1789285420 * 1000));
    }

    #[test]
    fn saved_credentials_are_private_and_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let tokens = Tokens {
            id_token: None,
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            account_id: Some("account-123".into()),
        };
        save_tokens(&path, &tokens).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.access_token, "access");
        assert_eq!(loaded.account_id, "account-123");
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    fn test_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .tls_built_in_webpki_certs(true)
            .no_proxy()
            .build()
            .unwrap()
    }

    /// A token endpoint that accepts exactly one connection. The listener is
    /// closed right after that accept, so a second refresh POST is refused.
    fn one_shot_token_server(
        status: u16,
        response: String,
    ) -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{BufRead, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
        let (tx_received, rx_received) = tokio::sync::oneshot::channel();
        let (tx_respond, rx_respond) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            drop(listener);
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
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
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut form = vec![0; length];
            reader.read_exact(&mut form).unwrap();
            let _ = tx_received.send(());
            rx_respond.recv_timeout(Duration::from_secs(5)).unwrap();
            write!(
                reader.into_inner(),
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
        });
        (url, rx_received, tx_respond, peer)
    }

    #[tokio::test]
    async fn dropping_refresh_mid_flight_still_persists_rotated_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_tokens(
            &path,
            &Tokens {
                id_token: None,
                access_token: Some("old-access".into()),
                refresh_token: Some("old-refresh".into()),
                account_id: Some("account-123".into()),
            },
        )
        .unwrap();

        let response = serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "account_id": "account-123",
            "expires_in": 3600,
        })
        .to_string();
        let (url, rx_received, tx_respond, peer) = one_shot_token_server(200, response);
        let http = test_http_client();
        {
            let mut refresh_fut =
                std::pin::pin!(refresh_at(&path, &http, &url, Some("old-access")));
            tokio::select! {
                res = &mut refresh_fut => panic!("refresh finished before server responded: {res:?}"),
                res = rx_received => res.unwrap(),
            }
        }
        tx_respond.send(()).unwrap();
        peer.join().unwrap();

        let current = refresh_at(&path, &http, &url, Some("old-access"))
            .await
            .unwrap();
        assert_eq!(current.access_token, "new-access");
        assert_eq!(current.refresh_token.as_deref(), Some("new-refresh"));
        let persisted = load(&path).unwrap();
        assert_eq!(persisted.access_token, "new-access");
        assert_eq!(persisted.refresh_token.as_deref(), Some("new-refresh"));
    }

    #[tokio::test]
    async fn concurrent_auth_or_refresh_with_expired_token_posts_once() {
        let payload = serde_json::json!({
            "exp": 1,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "account-123"
            }
        });
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).unwrap());
        let old_access = format!("header.{encoded}.sig");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_tokens(
            &path,
            &Tokens {
                id_token: None,
                access_token: Some(old_access),
                refresh_token: Some("old-refresh".into()),
                account_id: Some("account-123".into()),
            },
        )
        .unwrap();

        let response = serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "account_id": "account-123",
            "expires_in": 3600,
        })
        .to_string();
        // One connection only: a second refresh POST is refused.
        let (url, rx_received, tx_respond, peer) = one_shot_token_server(200, response);
        let http = test_http_client();

        let mut first = std::pin::pin!(auth_or_refresh_at(&path, &http, &url));
        tokio::select! {
            res = &mut first => panic!("first refresh finished before server responded: {res:?}"),
            res = rx_received => res.unwrap(),
        }
        let mut second = std::pin::pin!(auth_or_refresh_at(&path, &http, &url));
        tokio::select! {
            res = &mut second => panic!("second refresh finished while first held TOKEN_LOCK: {res:?}"),
            () = tokio::task::yield_now() => {}
        }
        tx_respond.send(()).unwrap();
        let (a, b) = tokio::join!(first, second);
        peer.join().unwrap();

        let a = a.unwrap();
        let b = b.unwrap();
        assert_eq!(a.access_token, "new-access");
        assert_eq!(b.access_token, "new-access");
        assert_eq!(a.refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(b.refresh_token.as_deref(), Some("new-refresh"));
    }

    #[tokio::test]
    async fn only_a_refused_refresh_is_a_verdict_on_the_login() {
        for (status, refused) in [(400, true), (401, true), (503, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("auth.json");
            std::fs::write(
                &path,
                r#"{"tokens":{"access_token":"old","refresh_token":"r","account_id":"a"}}"#,
            )
            .unwrap();
            let (url, _received, respond, peer) = one_shot_token_server(status, "{}".into());
            respond.send(()).unwrap();
            let http = test_http_client();
            let result = refresh_rejected_at(&path, &http, &url, "old").await;
            peer.join().unwrap();
            if refused {
                assert!(result.unwrap().is_none(), "{status}");
                continue;
            }
            let error = result.unwrap_err();
            assert!(!error.is::<Refused>(), "{error:#}");
            assert!(bruh_core::provider::is_retryable_interrupted(&error));
            // The listener is gone: a transport failure is just as transient.
            let error = refresh_rejected_at(&path, &http, &url, "old")
                .await
                .unwrap_err();
            assert!(!error.is::<Refused>(), "{error:#}");
            assert!(bruh_core::provider::is_retryable_interrupted(&error));
        }
    }

    #[tokio::test]
    async fn a_refresh_keeps_what_else_the_codex_cli_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"agent_identity":{"id":"kept"},"tokens":{"id_token":"saved-id","access_token":"old","refresh_token":"r","account_id":"a"}}"#,
        )
        .unwrap();
        let (url, _received, respond, peer) =
            one_shot_token_server(200, r#"{"access_token":"new"}"#.into());
        respond.send(()).unwrap();
        refresh_rejected_at(&path, &test_http_client(), &url, "old")
            .await
            .unwrap();
        peer.join().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["tokens"]["access_token"], "new");
        assert_eq!(saved["tokens"]["id_token"], "saved-id");
        assert_eq!(saved["agent_identity"]["id"], "kept");
    }
}
