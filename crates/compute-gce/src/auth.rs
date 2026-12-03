//! Control-plane access tokens. They stay on the controller: never logged,
//! never sent into a VM.
use crate::Credentials;
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

const SCOPE: &str = "https://www.googleapis.com/auth/compute";
const METADATA_TOKEN: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
const GCLOUD_LIFETIME: Duration = Duration::from_secs(60);
/// Refresh this long before a token's reported expiry.
const MARGIN: Duration = Duration::from_secs(5 * 60);

/// The token endpoints' transport, replaced by a fake in tests.
#[async_trait::async_trait]
pub(crate) trait TokenHttp: Send + Sync {
    /// POSTs an `application/x-www-form-urlencoded` body; returns (status, body).
    async fn post_form(&self, url: &str, body: String) -> Result<(u16, String)>;
    async fn metadata(&self, url: &str) -> Result<(u16, String)>;
}

struct Reqwest;

fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("build the token HTTP client")
}

#[async_trait::async_trait]
impl TokenHttp for Reqwest {
    async fn post_form(&self, url: &str, body: String) -> Result<(u16, String)> {
        let response = http()?
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("token exchange: {}", e.without_url()))?;
        Ok((response.status().as_u16(), response.text().await?))
    }
    async fn metadata(&self, url: &str) -> Result<(u16, String)> {
        let response = http()?
            .get(url)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("GCE metadata server: {}", e.without_url()))?;
        Ok((response.status().as_u16(), response.text().await?))
    }
}

pub(crate) struct Auth {
    credentials: Credentials,
    pub(crate) gcloud: PathBuf,
    pub(crate) http: Arc<dyn TokenHttp>,
    /// `GOOGLE_APPLICATION_CREDENTIALS`, when set.
    pub(crate) adc_file: Option<PathBuf>,
    /// gcloud's `application_default_credentials.json`.
    pub(crate) adc_well_known: Option<PathBuf>,
    /// Held across a refresh, so concurrent callers share one fetch.
    cache: Mutex<Option<(String, Instant)>>,
}

impl Auth {
    pub(crate) fn new(credentials: Credentials) -> Self {
        let env = |name| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let well_known = env("CLOUDSDK_CONFIG")
            .or_else(|| env("HOME").map(|home| home.join(".config/gcloud")))
            .map(|dir| dir.join("application_default_credentials.json"));
        Self {
            credentials,
            gcloud: "gcloud".into(),
            http: Arc::new(Reqwest),
            adc_file: env("GOOGLE_APPLICATION_CREDENTIALS"),
            adc_well_known: well_known,
            cache: Mutex::new(None),
        }
    }
    pub(crate) async fn token(&self) -> Result<String> {
        let mut cache = self.cache.lock().await;
        if let Some((token, expires)) = cache.as_ref()
            && Instant::now() < *expires
        {
            return Ok(token.clone());
        }
        let (token, lifetime) = match &self.credentials {
            Credentials::ApplicationDefault => self.application_default().await?,
            Credentials::Gcloud => (self.gcloud_token().await?, GCLOUD_LIFETIME),
            Credentials::ServiceAccountFile { path } => self.file_token(path).await?,
            Credentials::Metadata => self.metadata_token().await?,
        };
        *cache = Some((token.clone(), Instant::now() + lifetime));
        Ok(token)
    }
    pub(crate) async fn invalidate_if(&self, token: &str) {
        let mut cache = self.cache.lock().await;
        if cache.as_ref().is_some_and(|(cached, _)| cached == token) {
            *cache = None;
        }
    }
    /// Google's Application Default Credentials order:
    /// `GOOGLE_APPLICATION_CREDENTIALS`, gcloud's ADC file, the metadata server.
    async fn application_default(&self) -> Result<(String, Duration)> {
        if let Some(path) = &self.adc_file {
            return self
                .file_token(path)
                .await
                .context("GOOGLE_APPLICATION_CREDENTIALS");
        }
        if let Some(path) = self.adc_well_known.as_ref().filter(|p| p.is_file()) {
            return self
                .file_token(path)
                .await
                .context("gcloud application default credentials");
        }
        self.metadata_token().await.context(
            "no application default credentials file (run gcloud auth application-default login) and no metadata server",
        )
    }
    async fn file_token(&self, path: &Path) -> Result<(String, Duration)> {
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("read credentials {}", path.display()))?;
        let file: Value = serde_json::from_slice(&bytes).context("parse credentials file")?;
        match file["type"].as_str() {
            Some("service_account") | None => {
                let key: KeyFile =
                    serde_json::from_value(file).context("parse service account key")?;
                ensure!(
                    key.token_uri.starts_with("https://"),
                    "service account token_uri must be https"
                );
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs();
                let body = format!(
                    "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={}",
                    jwt(&key, now)?
                );
                self.exchange(&key.token_uri, body, "service account token exchange")
                    .await
            }
            Some("authorized_user") => {
                let user: AuthorizedUser =
                    serde_json::from_value(file).context("parse authorized_user credentials")?;
                ensure!(
                    user.token_uri.starts_with("https://"),
                    "authorized_user token_uri must be https"
                );
                let body = format!(
                    "grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
                    form(&user.client_id),
                    form(&user.client_secret),
                    form(&user.refresh_token)
                );
                self.exchange(&user.token_uri, body, "refresh token exchange")
                    .await
            }
            Some(other) => bail!(
                "unsupported credentials file type {other:?} (service_account or authorized_user)"
            ),
        }
    }
    async fn exchange(&self, url: &str, body: String, what: &str) -> Result<(String, Duration)> {
        let (status, text) = self.http.post_form(url, body).await?;
        if !(200..300).contains(&status) {
            let reason = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v["error_description"]
                        .as_str()
                        .or(v["error"].as_str())
                        .map(String::from)
                })
                .unwrap_or_default();
            bail!("{what}: HTTP {status}: {reason}");
        }
        let token: TokenResponse =
            serde_json::from_str(&text).with_context(|| format!("{what}: parse token response"))?;
        Ok((token.access_token, lifetime(token.expires_in)))
    }
    async fn metadata_token(&self) -> Result<(String, Duration)> {
        let (status, text) = self.http.metadata(METADATA_TOKEN).await?;
        ensure!(
            (200..300).contains(&status),
            "GCE metadata server token: HTTP {status}"
        );
        let token: TokenResponse = serde_json::from_str(&text).context("parse metadata token")?;
        Ok((token.access_token, lifetime(token.expires_in)))
    }
    async fn gcloud_token(&self) -> Result<String> {
        let mut command = tokio::process::Command::new(&self.gcloud);
        command
            .args(["auth", "print-access-token", "--verbosity=error"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .context("gcloud auth print-access-token timed out")?
            .context("run gcloud (install the Google Cloud CLI or configure other credentials)")?;
        if !output.status.success() {
            bail!(
                "gcloud auth print-access-token: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let token = String::from_utf8(output.stdout)?.trim().to_string();
        ensure!(
            !token.is_empty() && !token.chars().any(char::is_whitespace),
            "gcloud printed no access token"
        );
        Ok(token)
    }
}

/// `application/x-www-form-urlencoded` value encoding.
fn form(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize)]
struct KeyFile {
    client_email: String,
    private_key: String,
    #[serde(default)]
    private_key_id: Option<String>,
    #[serde(default = "token_uri")]
    token_uri: String,
}

#[derive(Deserialize)]
struct AuthorizedUser {
    client_id: String,
    client_secret: String,
    refresh_token: String,
    #[serde(default = "token_uri")]
    token_uri: String,
}

fn token_uri() -> String {
    "https://oauth2.googleapis.com/token".into()
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

fn lifetime(expires_in: Option<u64>) -> Duration {
    Duration::from_secs(expires_in.unwrap_or(3600)).saturating_sub(MARGIN)
}

/// An RS256 JWT bearer assertion for the compute scope.
fn jwt(key: &KeyFile, now: u64) -> Result<String> {
    use ring::{rand::SystemRandom, signature};
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut header = json!({"alg": "RS256", "typ": "JWT"});
    if let Some(kid) = &key.private_key_id {
        header["kid"] = kid.clone().into();
    }
    let claims = json!({
        "iss": key.client_email,
        "scope": SCOPE,
        "aud": key.token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let message = format!(
        "{}.{}",
        b64.encode(serde_json::to_vec(&header)?),
        b64.encode(serde_json::to_vec(&claims)?)
    );
    let pair = signature::RsaKeyPair::from_pkcs8(&pem_der(&key.private_key)?).map_err(|e| {
        anyhow::anyhow!("service account private_key is not an RSA PKCS#8 key: {e}")
    })?;
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| anyhow::anyhow!("sign the service account assertion"))?;
    Ok(format!("{message}.{}", b64.encode(signature)))
}

fn pem_der(pem: &str) -> Result<Vec<u8>> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "-----BEGIN PRIVATE KEY-----")
        .skip(1)
        .take_while(|l| *l != "-----END PRIVATE KEY-----")
        .collect();
    ensure!(
        !body.is_empty(),
        "service account private_key is not a PKCS#8 PEM"
    );
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .context("decode service account private_key")
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    const KEY: &str = include_str!("testdata/test-rsa-pkcs8.pem");

    #[test]
    fn service_account_assertion_is_a_verifiable_rs256_jwt() {
        let key = KeyFile {
            client_email: "bruh@example.iam.gserviceaccount.com".into(),
            private_key: KEY.into(),
            private_key_id: Some("kid-1".into()),
            token_uri: token_uri(),
        };
        let token = jwt(&key, 1_700_000_000).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: serde_json::Value =
            serde_json::from_slice(&b64.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header, json!({"alg":"RS256","typ":"JWT","kid":"kid-1"}));
        let claims: serde_json::Value =
            serde_json::from_slice(&b64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["iss"], "bruh@example.iam.gserviceaccount.com");
        assert_eq!(claims["aud"], "https://oauth2.googleapis.com/token");
        assert_eq!(claims["scope"], SCOPE);
        assert_eq!(claims["exp"], 1_700_003_600u64);
        let pair = ring::signature::RsaKeyPair::from_pkcs8(&pem_der(KEY).unwrap()).unwrap();
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            ring::signature::KeyPair::public_key(&pair).as_ref(),
        )
        .verify(
            format!("{}.{}", parts[0], parts[1]).as_bytes(),
            &b64.decode(parts[2]).unwrap(),
        )
        .unwrap();
        assert!(pem_der("not a key").is_err());
    }

    #[tokio::test]
    async fn gcloud_tokens_are_cached_and_fetched_once_under_concurrency() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("gcloud");
        let count = dir.path().join("count");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n[ \"$1\" = auth ] || exit 0\necho x >> {}\nsleep 0.2\necho ya29.token\n", count.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A concurrent test's fork may briefly hold the write descriptor (ETXTBSY).
        while std::process::Command::new(&script).status().is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut auth = Auth::new(Credentials::Gcloud);
        auth.gcloud = script;
        let (a, b) = tokio::join!(auth.token(), auth.token());
        assert_eq!(a.unwrap(), "ya29.token");
        assert_eq!(b.unwrap(), "ya29.token");
        assert_eq!(auth.token().await.unwrap(), "ya29.token");
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
    }

    #[derive(Default)]
    struct FakeTokens {
        posts: std::sync::Mutex<Vec<(String, String)>>,
        metadata: std::sync::Mutex<u32>,
    }
    #[async_trait::async_trait]
    impl TokenHttp for FakeTokens {
        async fn post_form(&self, url: &str, body: String) -> Result<(u16, String)> {
            self.posts.lock().unwrap().push((url.into(), body));
            Ok((
                200,
                r#"{"access_token":"ya29.exchanged","expires_in":3599}"#.into(),
            ))
        }
        async fn metadata(&self, _: &str) -> Result<(u16, String)> {
            *self.metadata.lock().unwrap() += 1;
            Ok((
                200,
                r#"{"access_token":"ya29.metadata","expires_in":3599}"#.into(),
            ))
        }
    }

    fn adc(adc_file: Option<PathBuf>, well_known: Option<PathBuf>) -> (Arc<FakeTokens>, Auth) {
        let fake = Arc::new(FakeTokens::default());
        let mut auth = Auth::new(Credentials::ApplicationDefault);
        auth.http = fake.clone();
        auth.adc_file = adc_file;
        auth.adc_well_known = well_known;
        (fake, auth)
    }

    #[tokio::test]
    async fn application_default_credentials_follow_googles_lookup_order() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("application_default_credentials.json");
        std::fs::write(
            &user,
            json!({"type": "authorized_user", "client_id": "id.apps", "client_secret": "s/e+c", "refresh_token": "1//r&t"}).to_string(),
        )
        .unwrap();
        let (fake, auth) = adc(None, Some(user.clone()));
        assert_eq!(auth.token().await.unwrap(), "ya29.exchanged");
        assert_eq!(auth.token().await.unwrap(), "ya29.exchanged");
        assert_eq!(
            *fake.posts.lock().unwrap(),
            [(
                "https://oauth2.googleapis.com/token".to_string(),
                "grant_type=refresh_token&client_id=id.apps&client_secret=s%2Fe%2Bc&refresh_token=1%2F%2Fr%26t".to_string()
            )]
        );

        let key = dir.path().join("key.json");
        std::fs::write(
            &key,
            json!({"type": "service_account", "client_email": "sa@p.iam.gserviceaccount.com", "private_key": KEY}).to_string(),
        )
        .unwrap();
        let (fake, auth) = adc(Some(key), Some(user.clone()));
        assert_eq!(auth.token().await.unwrap(), "ya29.exchanged");
        assert!(fake.posts.lock().unwrap()[0].1.starts_with(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion=ey"
        ));

        let (fake, auth) = adc(None, Some(dir.path().join("absent.json")));
        assert_eq!(auth.token().await.unwrap(), "ya29.metadata");
        assert_eq!(*fake.metadata.lock().unwrap(), 1);
        assert!(fake.posts.lock().unwrap().is_empty());

        let (_, auth) = adc(Some(dir.path().join("missing.json")), Some(user));
        assert!(
            format!("{:#}", auth.token().await.unwrap_err())
                .contains("GOOGLE_APPLICATION_CREDENTIALS")
        );
        let other = dir.path().join("external.json");
        std::fs::write(&other, json!({"type": "external_account"}).to_string()).unwrap();
        let (_, auth) = adc(Some(other), None);
        assert!(
            format!("{:#}", auth.token().await.unwrap_err())
                .contains("unsupported credentials file type")
        );
    }

    #[tokio::test]
    async fn a_failing_gcloud_reports_its_stderr() {
        let mut auth = Auth::new(Credentials::Gcloud);
        auth.gcloud = "/bin/false".into();
        assert!(
            auth.token()
                .await
                .unwrap_err()
                .to_string()
                .contains("print-access-token")
        );
    }

    #[tokio::test]
    async fn invalidate_if_clears_only_the_matching_cached_token() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("gcloud");
        let count = dir.path().join("count");
        std::fs::write(&count, "0\n").unwrap();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"$1\" = auth ] || exit 0\nn=$(($(cat {c}) + 1))\necho \"$n\" > {c}\necho \"ya29.$n\"\n",
                c = count.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        while std::process::Command::new(&script).status().is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut auth = Auth::new(Credentials::Gcloud);
        auth.gcloud = script;
        let first = auth.token().await.unwrap();
        assert_eq!(first, "ya29.1");
        auth.invalidate_if("ya29.other").await;
        assert_eq!(auth.token().await.unwrap(), "ya29.1");
        auth.invalidate_if(&first).await;
        assert_eq!(auth.token().await.unwrap(), "ya29.2");
    }
}
