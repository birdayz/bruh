//! Bitwarden Identity and API HTTP client.
//!
//! All transport enforces HTTPS (or plain HTTP strictly on loopback for local
//! tests) with redirects disabled and sanitized error messages that never
//! contain credentials, hashes, tokens, keys, or decrypted vault values.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::vault::{SecondFactorChallenge, SecondFactorProvider};

use super::crypto::KdfParams;

// Client registration, for self-hosted server compatibility. Self-hosted
// Bitwarden and Vaultwarden issue tokens only to the OAuth client ids the
// server software registers (`web`, `browser`, `desktop`, `mobile`, `cli`,
// `connector`); `cli` is the one whose password grant matches a headless
// program. The name header is kept consistent with that id, and servers use
// `Bitwarden-Client-Version` to decide which API features a client supports,
// so the version names the CLI release whose protocol this module speaks. The
// device itself is registered under its own name, `bruh`, which is what the
// account's device list and new-device notifications show.
//
// These ids belong to Bitwarden's own applications, so the hosted Bitwarden
// Cloud is refused rather than contacted under them: see [`hosted_cloud`].
const CLIENT_NAME: &str = "cli";
const CLIENT_VERSION: &str = "2025.1.0";
const DEVICE_NAME: &str = "bruh";

fn device_type() -> &'static str {
    if cfg!(target_os = "macos") {
        "22" // MacOsCLI
    } else if cfg!(target_os = "windows") {
        "21" // WindowsCLI
    } else {
        "23" // LinuxCLI
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitwardenEndpoints {
    pub identity: String,
    pub api: String,
}

impl BitwardenEndpoints {
    pub fn from_server_url(server: &str) -> Result<Self> {
        let trimmed = server.trim();
        let parsed = Url::parse(trimmed).map_err(|_| anyhow!("invalid Bitwarden server URL"))?;
        let is_https = parsed.scheme().eq_ignore_ascii_case("https");
        let is_http_loopback =
            parsed.scheme().eq_ignore_ascii_case("http") && is_loopback_url(&parsed);
        if !(is_https || is_http_loopback) || parsed.host().is_none() {
            bail!("Bitwarden server URL must use https:// (or http:// on loopback)");
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            bail!("Bitwarden server URL must not contain credentials, query strings, or fragments");
        }

        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if hosted_cloud(&host) {
            bail!("{HOSTED_CLOUD_UNSUPPORTED}");
        }
        let path = parsed.path().trim_end_matches('/');

        let mut base = format!("{}://{}", parsed.scheme().to_ascii_lowercase(), host);
        if let Some(port) = parsed.port() {
            base.push_str(&format!(":{port}"));
        }
        if !path.is_empty() {
            base.push_str(path);
        }

        Ok(Self {
            identity: format!("{base}/identity"),
            api: format!("{base}/api"),
        })
    }
}

/// Why a hosted Bitwarden Cloud server is refused.
pub const HOSTED_CLOUD_UNSUPPORTED: &str = "hosted Bitwarden Cloud (bitwarden.com, bitwarden.eu) is not supported by bruh's direct client: \
its password login would have to present the OAuth client identity of Bitwarden's official CLI, which Bitwarden registers for its own \
applications. Use a self-hosted Bitwarden or Vaultwarden server whose operator allows this client";

/// Whether `host` belongs to the hosted Bitwarden Cloud (its vault, identity
/// and API hosts in either region).
pub fn hosted_cloud(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ["bitwarden.com", "bitwarden.eu"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreloginResponse {
    #[serde(alias = "Kdf")]
    kdf: u8,
    #[serde(alias = "KdfIterations")]
    kdf_iterations: u32,
    #[serde(default, alias = "KdfMemory")]
    kdf_memory: Option<u32>,
    #[serde(default, alias = "KdfParallelism")]
    kdf_parallelism: Option<u32>,
}

#[derive(Deserialize)]
struct RawTokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default, alias = "Key")]
    key: Option<String>,
    #[serde(default, alias = "PrivateKey")]
    private_key: Option<String>,
}

pub struct TokenSuccess {
    pub access_token: Zeroizing<String>,
    pub refresh_token: Option<Zeroizing<String>>,
    pub expires_in_secs: u64,
    pub key: Option<String>,
    pub private_key: Option<String>,
}

pub enum TokenOutcome {
    Success(TokenSuccess),
    SecondFactor(SecondFactorChallenge),
}

pub enum SecondFactorSubmission<'a> {
    None,
    Code {
        provider: SecondFactorProvider,
        code: &'a str,
    },
}

#[derive(Debug, Deserialize)]
struct RawTokenError {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default, alias = "TwoFactorProviders", alias = "twoFactorProviders")]
    two_factor_providers: Option<Vec<serde_json::Value>>,
    #[serde(default, alias = "TwoFactorProviders2", alias = "twoFactorProviders2")]
    two_factor_providers2: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default, alias = "ErrorModel", alias = "errorModel")]
    error_model: Option<RawErrorModel>,
}

#[derive(Debug, Deserialize)]
struct RawErrorModel {
    #[serde(default, alias = "Message", alias = "message")]
    message: Option<String>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResponse {
    #[serde(default, alias = "Profile")]
    pub profile: Option<SyncProfile>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        alias = "Folders"
    )]
    pub folders: Vec<SyncFolder>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        alias = "Ciphers"
    )]
    pub ciphers: Vec<SyncCipher>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProfile {
    #[serde(default, alias = "Key")]
    pub key: Option<String>,
    #[serde(default, alias = "PrivateKey")]
    pub private_key: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        alias = "Organizations"
    )]
    pub organizations: Vec<SyncOrganization>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOrganization {
    #[serde(alias = "Id")]
    pub id: String,
    #[serde(default, alias = "Key")]
    pub key: Option<String>,
    #[serde(default = "default_true", alias = "Enabled")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncFolder {
    #[serde(alias = "Id")]
    pub id: String,
    #[serde(default, alias = "Name")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCipher {
    #[serde(alias = "Id")]
    pub id: String,
    #[serde(default, alias = "OrganizationId")]
    pub organization_id: Option<String>,
    #[serde(default, alias = "FolderId")]
    pub folder_id: Option<String>,
    #[serde(rename = "type", alias = "Type")]
    pub cipher_type: u8,
    #[serde(default, alias = "Name")]
    pub name: Option<String>,
    #[serde(default, alias = "Notes")]
    pub notes: Option<String>,
    #[serde(default, alias = "Key")]
    pub key: Option<String>,
    #[serde(default, alias = "DeletedDate")]
    pub deleted_date: Option<String>,
    #[serde(default, alias = "Login")]
    pub login: Option<SyncLogin>,
    #[serde(default, alias = "Card")]
    pub card: Option<SyncCard>,
    #[serde(default, alias = "Identity")]
    pub identity: Option<SyncIdentity>,
    #[serde(default, alias = "Fields")]
    pub fields: Option<Vec<SyncCustomField>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLogin {
    #[serde(default, alias = "Username")]
    pub username: Option<String>,
    #[serde(default, alias = "Password")]
    pub password: Option<String>,
    #[serde(default, alias = "Totp")]
    pub totp: Option<String>,
    #[serde(default, alias = "Uris")]
    pub uris: Option<Vec<SyncUri>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncUri {
    #[serde(default, alias = "Uri")]
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCard {
    #[serde(default, alias = "CardholderName")]
    pub cardholder_name: Option<String>,
    #[serde(default, alias = "Brand")]
    pub brand: Option<String>,
    #[serde(default, alias = "Number")]
    pub number: Option<String>,
    #[serde(default, alias = "ExpMonth")]
    pub exp_month: Option<String>,
    #[serde(default, alias = "ExpYear")]
    pub exp_year: Option<String>,
    #[serde(default, alias = "Code")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncIdentity {
    #[serde(default, alias = "Title")]
    pub title: Option<String>,
    #[serde(default, alias = "FirstName")]
    pub first_name: Option<String>,
    #[serde(default, alias = "MiddleName")]
    pub middle_name: Option<String>,
    #[serde(default, alias = "LastName")]
    pub last_name: Option<String>,
    #[serde(default, alias = "Address1")]
    pub address1: Option<String>,
    #[serde(default, alias = "Address2")]
    pub address2: Option<String>,
    #[serde(default, alias = "Address3")]
    pub address3: Option<String>,
    #[serde(default, alias = "City")]
    pub city: Option<String>,
    #[serde(default, alias = "State")]
    pub state: Option<String>,
    #[serde(default, alias = "PostalCode")]
    pub postal_code: Option<String>,
    #[serde(default, alias = "Country")]
    pub country: Option<String>,
    #[serde(default, alias = "Company")]
    pub company: Option<String>,
    #[serde(default, alias = "Email")]
    pub email: Option<String>,
    #[serde(default, alias = "Phone")]
    pub phone: Option<String>,
    #[serde(default, alias = "SSN")]
    pub ssn: Option<String>,
    #[serde(default, alias = "Username")]
    pub username: Option<String>,
    #[serde(default, alias = "PassportNumber")]
    pub passport_number: Option<String>,
    #[serde(default, alias = "LicenseNumber")]
    pub license_number: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCustomField {
    #[serde(default, alias = "Name")]
    pub name: Option<String>,
    #[serde(default, alias = "Value")]
    pub value: Option<String>,
    #[serde(default, rename = "type", alias = "Type")]
    pub field_type: Option<u8>,
}

pub enum SyncOutcome {
    Ok(SyncResponse),
    Unauthorized,
}

pub enum RefreshOutcome {
    Ok(TokenSuccess),
    /// Definitively rejected by the identity server (HTTP 400/401); the caller
    /// must discard the session and ask the user to unlock again.
    Rejected(anyhow::Error),
}

#[derive(Clone)]
pub struct BitwardenApiClient {
    http: Client,
    endpoints: BitwardenEndpoints,
}

impl BitwardenApiClient {
    pub fn new(server: &str) -> Result<Self> {
        let endpoints = BitwardenEndpoints::from_server_url(server)?;
        let http = Client::builder()
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| anyhow!("failed to construct HTTP client"))?;
        Ok(Self { http, endpoints })
    }

    pub async fn prelogin(&self, email_norm: &str) -> Result<KdfParams> {
        #[derive(Serialize)]
        struct Req<'a> {
            email: &'a str,
        }
        let url = format!("{}/accounts/prelogin", self.endpoints.identity);
        let resp = self
            .http
            .post(&url)
            .header("Bitwarden-Client-Name", CLIENT_NAME)
            .header("Bitwarden-Client-Version", CLIENT_VERSION)
            .header("Device-Type", device_type())
            .json(&Req { email: email_norm })
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Bitwarden prelogin request failed: {}",
                    sanitize_reqwest_err(&e)
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            bail!("Bitwarden prelogin failed (HTTP {})", status.as_u16());
        }
        let body: PreloginResponse = resp
            .json()
            .await
            .map_err(|_| anyhow!("Bitwarden prelogin returned invalid JSON"))?;
        match body.kdf {
            0 => Ok(KdfParams::Pbkdf2Sha256 {
                iterations: body.kdf_iterations,
            }),
            1 => Ok(KdfParams::Argon2id {
                iterations: body.kdf_iterations,
                memory_mib: body
                    .kdf_memory
                    .ok_or_else(|| anyhow!("prelogin Argon2id missing kdfMemory"))?,
                parallelism: body
                    .kdf_parallelism
                    .ok_or_else(|| anyhow!("prelogin Argon2id missing kdfParallelism"))?,
            }),
            other => bail!("unsupported Bitwarden KDF type {other}"),
        }
    }

    pub async fn login_password(
        &self,
        email_norm: &str,
        master_password_hash: &str,
        device_id: &str,
        second_factor: SecondFactorSubmission<'_>,
    ) -> Result<TokenOutcome> {
        let url = format!("{}/connect/token", self.endpoints.identity);
        let auth_email = URL_SAFE_NO_PAD.encode(email_norm.as_bytes());
        let dev_type = device_type();

        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "password"),
            ("username", email_norm),
            ("password", master_password_hash),
            ("scope", "api offline_access"),
            ("client_id", CLIENT_NAME),
            ("deviceType", dev_type),
            ("deviceIdentifier", device_id),
            ("deviceName", DEVICE_NAME),
        ];

        let provider_code_str: String;
        match second_factor {
            SecondFactorSubmission::None => {}
            SecondFactorSubmission::Code {
                provider: SecondFactorProvider::EmailNewDevice,
                code,
            } => {
                form.push(("newDeviceOtp", code));
            }
            SecondFactorSubmission::Code { provider, code } => {
                let bw_code = provider.bw_code().ok_or_else(|| {
                    anyhow!("unsupported second-factor provider for token exchange")
                })?;
                provider_code_str = bw_code.to_string();
                form.push(("twoFactorToken", code));
                form.push(("twoFactorProvider", &provider_code_str));
                form.push(("twoFactorRemember", "0"));
            }
        }

        let resp = self
            .http
            .post(&url)
            .header("Bitwarden-Client-Name", CLIENT_NAME)
            .header("Bitwarden-Client-Version", CLIENT_VERSION)
            .header("Device-Type", dev_type)
            .header("Auth-Email", auth_email)
            .form(&form)
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Bitwarden login request failed: {}",
                    sanitize_reqwest_err(&e)
                )
            })?;

        let status = resp.status();
        if status.is_success() {
            let raw: RawTokenResponse = resp
                .json()
                .await
                .map_err(|_| anyhow!("Bitwarden token endpoint returned invalid JSON"))?;
            return Ok(TokenOutcome::Success(TokenSuccess {
                access_token: Zeroizing::new(raw.access_token),
                refresh_token: raw.refresh_token.map(Zeroizing::new),
                expires_in_secs: raw.expires_in,
                key: raw.key,
                private_key: raw.private_key,
            }));
        }

        if status == StatusCode::BAD_REQUEST
            && let Ok(err_body) = resp.json::<RawTokenError>().await
        {
            if let Some(challenge) = parse_second_factor_error(&err_body) {
                return Ok(TokenOutcome::SecondFactor(challenge));
            }
            let detail = err_body
                .error_model
                .as_ref()
                .and_then(|m| m.message.as_deref())
                .or(err_body.error_description.as_deref())
                .or(err_body.error.as_deref())
                .unwrap_or("invalid credentials");
            bail!(
                "Bitwarden authentication failed: {}",
                sanitize_server_text(detail)
            );
        }

        bail!("Bitwarden authentication failed (HTTP {})", status.as_u16());
    }

    pub async fn refresh_token(&self, refresh_token: &str) -> Result<RefreshOutcome> {
        let url = format!("{}/connect/token", self.endpoints.identity);
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_NAME),
        ];

        let resp = self
            .http
            .post(&url)
            .header("Bitwarden-Client-Name", CLIENT_NAME)
            .header("Bitwarden-Client-Version", CLIENT_VERSION)
            .header("Device-Type", device_type())
            .form(&form)
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Bitwarden token refresh request failed: {}",
                    sanitize_reqwest_err(&e)
                )
            })?;

        let status = resp.status();
        if status == StatusCode::BAD_REQUEST || status == StatusCode::UNAUTHORIZED {
            return Ok(RefreshOutcome::Rejected(anyhow!(
                "Bitwarden token refresh failed (HTTP {})",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            bail!("Bitwarden token refresh failed (HTTP {})", status.as_u16());
        }

        let raw: RawTokenResponse = resp
            .json()
            .await
            .map_err(|_| anyhow!("Bitwarden refresh response returned invalid JSON"))?;
        Ok(RefreshOutcome::Ok(TokenSuccess {
            access_token: Zeroizing::new(raw.access_token),
            refresh_token: raw.refresh_token.map(Zeroizing::new),
            expires_in_secs: raw.expires_in,
            key: raw.key,
            private_key: raw.private_key,
        }))
    }

    pub async fn send_second_factor_email(
        &self,
        email_norm: &str,
        master_password_hash: &str,
        new_device: bool,
    ) -> Result<()> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct EmailReq<'a> {
            email: &'a str,
            master_password_hash: &'a str,
        }

        let path = if new_device {
            "accounts/resend-new-device-otp"
        } else {
            "two-factor/send-email-login"
        };
        let url = format!("{}/{path}", self.endpoints.api);
        let resp = self
            .http
            .post(&url)
            .header("Bitwarden-Client-Name", CLIENT_NAME)
            .header("Bitwarden-Client-Version", CLIENT_VERSION)
            .header("Device-Type", device_type())
            .json(&EmailReq {
                email: email_norm,
                master_password_hash,
            })
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Bitwarden second-factor email request failed: {}",
                    sanitize_reqwest_err(&e)
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            bail!(
                "Bitwarden second-factor email request failed (HTTP {})",
                status.as_u16()
            );
        }
        Ok(())
    }

    pub async fn sync(&self, access_token: &str) -> Result<SyncOutcome> {
        let url = format!("{}/sync?excludeDomains=true", self.endpoints.api);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(access_token)
            .header("Bitwarden-Client-Name", CLIENT_NAME)
            .header("Bitwarden-Client-Version", CLIENT_VERSION)
            .header("Device-Type", device_type())
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Bitwarden sync request failed: {}",
                    sanitize_reqwest_err(&e)
                )
            })?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            return Ok(SyncOutcome::Unauthorized);
        }
        if !status.is_success() {
            bail!("Bitwarden sync failed (HTTP {})", status.as_u16());
        }
        let body: SyncResponse = resp
            .json()
            .await
            .map_err(|_| anyhow!("Bitwarden sync returned invalid JSON"))?;
        Ok(SyncOutcome::Ok(body))
    }
}

fn parse_second_factor_error(err: &RawTokenError) -> Option<SecondFactorChallenge> {
    if let Some(raw_providers) = &err.two_factor_providers
        && !raw_providers.is_empty()
    {
        let mut providers = Vec::new();
        for val in raw_providers {
            let parsed_code = match val {
                serde_json::Value::Number(n) => n.as_u64().and_then(|v| u8::try_from(v).ok()),
                serde_json::Value::String(s) => s.trim().parse::<u8>().ok(),
                _ => None,
            };
            if let Some(code) = parsed_code {
                let p = SecondFactorProvider::from_bw_code(code);
                if !providers.contains(&p) {
                    providers.push(p);
                }
            }
        }
        if !providers.is_empty() {
            let email_hint = err
                .two_factor_providers2
                .as_ref()
                .and_then(|m| m.get("1"))
                .and_then(|v| v.get("Email").or_else(|| v.get("email")))
                .and_then(|v| v.as_str())
                .map(sanitize_server_text);
            let message = err.error_description.as_deref().map(sanitize_server_text);
            return Some(SecondFactorChallenge {
                providers,
                email_hint,
                message,
            });
        }
    }

    let desc = err
        .error_model
        .as_ref()
        .and_then(|m| m.message.as_deref())
        .or(err.error_description.as_deref())?;
    let lower = desc.to_ascii_lowercase();
    if lower.contains("new device") || lower.contains("newdevice") {
        return Some(SecondFactorChallenge {
            providers: vec![SecondFactorProvider::EmailNewDevice],
            email_hint: None,
            message: Some(sanitize_server_text(desc)),
        });
    }
    None
}

fn sanitize_reqwest_err(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "request timed out"
    } else if err.is_connect() {
        "connection failed"
    } else if err.is_decode() {
        "response decode failed"
    } else {
        "network error"
    }
}

fn sanitize_server_text(text: &str) -> String {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).take(160).collect();
    cleaned.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_mapping_refuses_hosted_cloud_and_maps_self_hosted_and_loopback() {
        for hosted in [
            "https://vault.bitwarden.com/",
            "https://vault.bitwarden.eu",
            "https://identity.bitwarden.com",
            "https://api.bitwarden.eu/",
            "https://VAULT.Bitwarden.com.",
            "https://bitwarden.com",
        ] {
            let error = BitwardenEndpoints::from_server_url(hosted).unwrap_err();
            assert!(
                error.to_string().contains("hosted Bitwarden Cloud"),
                "{hosted}: {error}"
            );
        }
        assert!(!hosted_cloud("bitwarden.example.org"));
        assert!(!hosted_cloud("notbitwarden.com"));

        let self_hosted =
            BitwardenEndpoints::from_server_url("https://vault.example.invalid/").unwrap();
        assert_eq!(
            self_hosted.identity,
            "https://vault.example.invalid/identity"
        );
        assert_eq!(self_hosted.api, "https://vault.example.invalid/api");

        let loopback = BitwardenEndpoints::from_server_url("http://127.0.0.1:8080/").unwrap();
        assert_eq!(loopback.identity, "http://127.0.0.1:8080/identity");
        assert_eq!(loopback.api, "http://127.0.0.1:8080/api");

        assert!(BitwardenEndpoints::from_server_url("http://vault.example.org").is_err());
        assert!(BitwardenEndpoints::from_server_url("https://user:pw@vault.example.org").is_err());
    }
}
