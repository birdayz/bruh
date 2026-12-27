//! The SDK owns OAuth. Bruh supplies private persistence, HTTP policy, and the
//! short-lived loopback listener; no browser or terminal assumptions live here.
use crate::ConnectError;
use async_trait::async_trait;
use futures_util::StreamExt;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession,
    CredentialRefreshGuard, CredentialStore, OAuthHttpClient, OAuthHttpClientFuture,
    OAuthHttpRequest, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{Notify, oneshot},
};

// A timed-out caller drops its wait, but a blocking filesystem operation can
// still be running. Hold the path reservation in the worker itself, with no
// duplicates, so retrying one stalled file cannot exhaust the whole budget.
const MAX_REVISION_READS: usize = 16;
static REVISION_READS: RevisionReads = RevisionReads::new();

struct RevisionReads {
    paths: Mutex<BTreeSet<PathBuf>>,
    released: Notify,
}

impl RevisionReads {
    const fn new() -> Self {
        Self {
            paths: Mutex::new(BTreeSet::new()),
            released: Notify::const_new(),
        }
    }

    async fn reserve(&'static self, path: PathBuf) -> RevisionRead {
        loop {
            let released = self.released.notified();
            {
                let mut paths = self.paths.lock().unwrap();
                if paths.len() < MAX_REVISION_READS && paths.insert(path.clone()) {
                    return RevisionRead { owner: self, path };
                }
            }
            released.await;
        }
    }

    async fn read<T: Send + 'static>(
        &'static self,
        path: PathBuf,
        read: impl FnOnce(&Path) -> Result<T, AuthError> + Send + 'static,
    ) -> Result<T, AuthError> {
        let slot = self.reserve(path).await;
        tokio::task::spawn_blocking(move || {
            let slot = slot;
            read(&slot.path)
        })
        .await
        .map_err(|_| store_error())?
    }
}

struct RevisionRead {
    owner: &'static RevisionReads,
    path: PathBuf,
}

impl Drop for RevisionRead {
    fn drop(&mut self) {
        self.owner.paths.lock().unwrap().remove(&self.path);
        self.owner.released.notify_waiters();
    }
}

pub(crate) fn diagnostic(error: AuthError) -> ConnectError {
    diagnostic_ref(&error)
}

pub(crate) fn diagnostic_ref(error: &AuthError) -> ConnectError {
    // SDK errors may embed provider response bodies or URLs. Classify rather
    // than copying credentials, callback codes or untrusted text to the UI.
    match error {
        AuthError::AuthorizationRequired
        | AuthError::TokenExpired
        | AuthError::TokenRefreshRejected(_) => ConnectError::authorization(
            "OAuth credentials expired or were rejected; authenticate again",
        ),
        AuthError::NoAuthorizationSupport => ConnectError::new(
            "No OAuth discovery metadata; configure authentication in http.headers",
        ),
        AuthError::RegistrationFailed(_) => ConnectError::authorization(
            "OAuth dynamic client registration failed; try authenticating again",
        ),
        AuthError::PkceUnsupported => ConnectError::new("OAuth server does not support S256 PKCE"),
        AuthError::CredentialStoreError(_) => {
            ConnectError::new("Could not read or write private MCP credentials")
        }
        AuthError::TokenRefreshFailed(_) => ConnectError::new("OAuth refresh temporarily failed"),
        AuthError::AuthorizationFailed(_) => ConnectError::authorization(
            "OAuth authorization failed or was denied; authenticate again",
        ),
        AuthError::TokenExchangeFailed(_) => {
            ConnectError::authorization("OAuth code exchange failed; authenticate again")
        }
        AuthError::MetadataError(_)
        | AuthError::AuthorizationServerMismatch { .. }
        | AuthError::AuthorizationServerMissingIssuer { .. } => ConnectError::new(
            "OAuth discovery metadata is invalid or its resource/issuer does not match",
        ),
        _ => ConnectError::new("OAuth request failed"),
    }
}

/// No redirects on any OAuth operation, no insecure endpoints, bounded bodies.
pub(crate) struct OAuthNetwork(pub reqwest::Client);
impl OAuthHttpClient for OAuthNetwork {
    fn execute(&self, operation: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let endpoint = bruh_config::mcp_url(&operation.request.uri().to_string())?;
            if endpoint.scheme() != "https" {
                return Err("OAuth endpoints must use HTTPS".into());
            }
            let request = reqwest::Request::try_from(operation.request)?;
            let response = self.0.execute(request).await?;
            let mut builder = http::Response::builder().status(response.status());
            *builder.headers_mut().unwrap() = response.headers().clone();
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                bytes.extend(chunk?);
                if bytes.len() > 1024 * 1024 {
                    return Err("OAuth response exceeds one MiB".into());
                }
            }
            Ok(builder.body(bytes)?)
        })
    }
}
#[derive(Clone)]
pub(crate) struct Store {
    path: PathBuf,
    resource: String,
}
#[derive(Serialize, Deserialize)]
struct Saved {
    resource: String,
    credentials: StoredCredentials,
}
fn store_error() -> AuthError {
    AuthError::CredentialStoreError("MCP credential I/O failed".into())
}
impl Store {
    pub fn new(root: &Path, resource: &str) -> Self {
        Self {
            path: root.join(format!("{:x}.json", Sha256::digest(resource.as_bytes()))),
            resource: resource.to_string(),
        }
    }

    /// A private content fingerprint, never runtime status or diagnostics. Read
    /// the opened file with a bound so atomic replacement is a coherent version.
    async fn revision(&self) -> Result<[u8; 32], AuthError> {
        REVISION_READS
            .read(self.path.clone(), |path| {
                let file = match std::fs::File::open(path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Sha256::digest([0]).into());
                    }
                    Err(_) => return Err(store_error()),
                };
                let mut bytes = vec![1];
                file.take(1024 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| store_error())?;
                if bytes.len() > 1024 * 1024 + 1 {
                    return Err(store_error());
                }
                Ok(Sha256::digest(bytes).into())
            })
            .await
    }

    pub async fn changed(&self) -> Option<crate::RetrySignal> {
        let before = self.revision().await.ok()?;
        let store = self.clone();
        Some(Box::pin(async move {
            loop {
                // Check immediately: a different process may have saved during
                // the connection attempt, before this future was first polled.
                if store.revision().await.is_ok_and(|now| now != before) {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }))
    }
}
#[async_trait]
impl CredentialStore for Store {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let file = match std::fs::File::open(&this.path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(store_error()),
            };
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| store_error())?;
            if bytes.len() > 1024 * 1024 {
                return Err(store_error());
            }
            // One read, not `from_reader` on a bare `File`: that is one
            // syscall per byte of token.
            let saved: Saved = serde_json::from_slice(&bytes).map_err(|_| store_error())?;
            if saved.resource != this.resource {
                return Err(store_error());
            }
            Ok(Some(saved.credentials))
        })
        .await
        .map_err(|_| store_error())?
    }
    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let parent = this.path.parent().unwrap();
            private_dir(parent)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| store_error())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tmp.as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|_| store_error())?;
            }
            let bytes = serde_json::to_vec(&Saved {
                resource: this.resource,
                credentials,
            })
            .map_err(|_| store_error())?;
            tmp.write_all(&bytes)
                .and_then(|_| tmp.as_file().sync_all())
                .map_err(|_| store_error())?;
            tmp.persist(&this.path).map_err(|_| store_error())?;
            std::fs::File::open(parent)
                .and_then(|f| f.sync_all())
                .map_err(|_| store_error())?;
            Ok(())
        })
        .await
        .map_err(|_| store_error())?
    }
    async fn clear(&self) -> Result<(), AuthError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(store_error()),
        })
        .await
        .map_err(|_| store_error())?
    }
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let path = self.path.with_extension("lock");
        tokio::task::spawn_blocking(move || {
            private_dir(path.parent().unwrap())?;
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(path).map_err(|_| store_error())?;
            file.lock().map_err(|_| store_error())?;
            Ok(Some(CredentialRefreshGuard::new(file)))
        })
        .await
        .map_err(|_| store_error())?
    }
}
fn private_dir(path: &Path) -> Result<(), AuthError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|_| store_error())
}
pub(crate) async fn manager(
    resource: &str,
    store: Store,
    network: Arc<dyn OAuthHttpClient>,
    challenge: Option<&str>,
) -> Result<AuthorizationManager, ConnectError> {
    let mut manager = AuthorizationManager::new_with_oauth_http_client(resource, network)
        .await
        .map_err(diagnostic)?;
    manager.set_credential_store(store);
    let resolution = manager
        .resolve_metadata_from_challenge(challenge)
        .await
        .map_err(diagnostic)?;
    if !resolution.source.is_discovered() {
        return Err(diagnostic(AuthError::NoAuthorizationSupport));
    }
    if resolution.metadata.registration_endpoint.is_none() {
        return Err(ConnectError::new(
            "OAuth server does not advertise dynamic client registration",
        ));
    }
    manager.set_metadata(resolution.metadata);
    Ok(manager)
}
pub(crate) async fn login(
    manager: AuthorizationManager,
    store: Store,
    url: oneshot::Sender<String>,
) -> Result<(), ConnectError> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| ConnectError::new("Could not bind OAuth loopback callback"))?;
    let redirect = format!(
        "http://127.0.0.1:{}/callback",
        listener
            .local_addr()
            .map_err(|_| ConnectError::new("Could not inspect OAuth callback"))?
            .port()
    );
    let session = AuthorizationSession::new(
        manager,
        AuthorizationRequest::new(redirect).with_client_name("bruh"),
    )
    .await
    .map_err(|(_, e)| diagnostic(e))?;
    let expected_state = url::Url::parse(session.get_authorization_url())
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.to_string())
        })
        .ok_or_else(|| ConnectError::new("OAuth SDK did not produce a state parameter"))?;
    url.send(session.get_authorization_url().to_string())
        .map_err(|_| ConnectError::new("OAuth login cancelled"))?;
    let callback = callback(&listener, &expected_state).await?;
    // Publish a new login under the same cross-process guard as refreshes.
    let _guard = store.acquire_refresh_guard().await.map_err(diagnostic)?;
    session
        .handle_callback_url(&callback)
        .await
        .map(|_| ())
        .map_err(diagnostic)
}
fn callback_url(target: &str, state: &str) -> Result<Option<String>, ConnectError> {
    if !target.starts_with("/callback?") {
        return Ok(None);
    }
    let url = url::Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|_| ConnectError::new("Invalid OAuth callback"))?;
    let params: Vec<_> = url.query_pairs().collect();
    let get = |name: &str| {
        let mut values = params.iter().filter(|(k, _)| k == name);
        let first = values.next().map(|(_, v)| v.to_string());
        if values.next().is_some() { None } else { first }
    };
    if get("state").as_deref() != Some(state) {
        return Ok(None);
    }
    if get("error").is_some() {
        return Err(ConnectError::authorization("OAuth consent was denied"));
    }
    if get("code").is_none_or(|code| code.is_empty()) {
        return Ok(None);
    }
    Ok(Some(url.to_string()))
}
async fn callback(listener: &TcpListener, state: &str) -> Result<String, ConnectError> {
    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|_| ConnectError::new("OAuth callback listener failed"))?;
        if !peer.ip().is_loopback() {
            continue;
        }
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(2), async {
            while line.len() < 8192 {
                let byte = stream.read_u8().await?;
                if byte == b'\n' {
                    break;
                }
                line.push(byte as char);
            }
            Ok::<(), std::io::Error>(())
        })
        .await;
        if !matches!(read, Ok(Ok(()))) {
            continue;
        }
        let parts: Vec<_> = line.split_whitespace().collect();
        let result = if parts.len() == 3 && parts[0] == "GET" {
            callback_url(parts[1], state)
        } else {
            Ok(None)
        };
        let (status, body) = match &result {
            Ok(Some(_)) => (
                "200 OK",
                "Consent received. Return to bruh to finish connecting; you can close this tab.",
            ),
            Err(_) => (
                "400 Bad Request",
                "Authorization denied. Return to bruh to try again.",
            ),
            Ok(None) => (
                "400 Bad Request",
                "Invalid callback. Return to the original authorization tab.",
            ),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
            body.len()
        );
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            stream.get_mut().write_all(response.as_bytes()),
        )
        .await;
        let _ = stream.get_mut().shutdown().await;
        if let Some(url) = result? {
            return Ok(url);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};
    use std::{collections::HashMap, sync::Mutex};
    const RESOURCE: &str = "https://weather.example.com/mcp/v1/usa-national-weather-service";
    const RESOURCE_DOC: &str = include_str!("../tests/fixtures/weather-resource.json");
    const AUTH_DOC: &str = include_str!("../tests/fixtures/weather-authorization.json");
    #[derive(Default)]
    pub(crate) struct Recorded {
        requests: Mutex<Vec<http::Request<Vec<u8>>>>,
        challenge: Mutex<Option<String>>,
        reject_refresh: std::sync::atomic::AtomicBool,
        no_metadata: bool,
        wrong_resource: bool,
    }
    impl OAuthHttpClient for Recorded {
        fn execute(&self, operation: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(async move {
                let request = operation.request;
                assert!(
                    request.headers().get("authorization").is_none(),
                    "bearer leaked to discovery or public-client OAuth"
                );
                let path = request.uri().path();
                let (status, body) = if self.no_metadata {
                    (404, json!({}))
                } else if path.ends_with(
                    "/.well-known/oauth-protected-resource/mcp/v1/usa-national-weather-service",
                ) {
                    let mut doc: Value = serde_json::from_str(RESOURCE_DOC).unwrap();
                    if self.wrong_resource {
                        doc["resource"] = json!("https://elsewhere.example/mcp");
                    }
                    (200, doc)
                } else if path == "/.well-known/oauth-authorization-server" {
                    (200, serde_json::from_str(AUTH_DOC).unwrap())
                } else if path == "/oauth/idp/register" {
                    let registration: Value = serde_json::from_slice(request.body()).unwrap();
                    assert_eq!(registration["client_name"], "bruh");
                    assert_eq!(registration["token_endpoint_auth_method"], "none");
                    assert_eq!(
                        registration["redirect_uris"],
                        json!(["http://127.0.0.1:49152/callback"])
                    );
                    (
                        201,
                        json!({"client_id":"recorded-public-client", "redirect_uris":registration["redirect_uris"], "token_endpoint_auth_method":"none"}),
                    )
                } else if path == "/oauth/idp/token" {
                    let form: HashMap<_, _> = url::form_urlencoded::parse(request.body())
                        .into_owned()
                        .collect();
                    assert_eq!(form["resource"], RESOURCE);
                    assert_eq!(form["client_id"], "recorded-public-client");
                    let refresh = form["grant_type"] == "refresh_token";
                    if !refresh {
                        assert_eq!(form["code"], "recorded-code");
                        assert_eq!(form["redirect_uri"], "http://127.0.0.1:49152/callback");
                        assert_eq!(
                            URL_SAFE_NO_PAD
                                .encode(Sha256::digest(form["code_verifier"].as_bytes())),
                            self.challenge.lock().unwrap().clone().unwrap()
                        );
                    }
                    if refresh
                        && self
                            .reject_refresh
                            .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        (400, json!({"error":"invalid_grant"}))
                    } else {
                        (
                            200,
                            json!({"access_token":if refresh {"refreshed-test-token"} else {"test-token"}, "refresh_token":if refresh {"rotated-refresh"} else {"test-refresh"}, "token_type":"Bearer", "expires_in":3600, "scope":"mcp offline_access"}),
                        )
                    }
                } else {
                    (404, json!({}))
                };
                self.requests.lock().unwrap().push(request);
                Ok(http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(serde_json::to_vec(&body).unwrap())
                    .unwrap())
            })
        }
    }
    pub(crate) async fn authorized(root: &Path, recorded: Arc<Recorded>) -> Store {
        let store = Store::new(root, RESOURCE);
        let manager = manager(
            RESOURCE,
            store.clone(),
            recorded.clone(),
            Some("Bearer token is not present"),
        )
        .await
        .unwrap();
        let session = AuthorizationSession::new(
            manager,
            AuthorizationRequest::new("http://127.0.0.1:49152/callback").with_client_name("bruh"),
        )
        .await
        .map_err(|(_, e)| e)
        .unwrap();
        let url = url::Url::parse(session.get_authorization_url()).unwrap();
        let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["resource"], RESOURCE);
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(query["scope"].contains("mcp"));
        assert!(query["scope"].contains("offline_access"));
        *recorded.challenge.lock().unwrap() = Some(query["code_challenge"].clone());
        assert!(
            session
                .handle_callback("recorded-code", "wrong-state")
                .await
                .is_err()
        );
        session
            .handle_callback("recorded-code", &query["state"])
            .await
            .unwrap();
        store
    }
    #[tokio::test]
    async fn weather_fixture_dcr_pkce_resource_and_persistent_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let recorded = Arc::new(Recorded::default());
        let store = authorized(temp.path(), recorded.clone()).await;
        assert!(store.load().await.unwrap().is_some());
        let mut saved = store.load().await.unwrap().unwrap();
        saved.token_received_at = Some(0);
        store.save(saved).await.unwrap();
        let mut manager = manager(RESOURCE, store.clone(), recorded.clone(), None)
            .await
            .unwrap();
        assert!(manager.initialize_from_store().await.unwrap());
        assert_eq!(
            manager.get_access_token().await.unwrap(),
            "refreshed-test-token"
        );
        let persisted = serde_json::to_value(store.load().await.unwrap().unwrap()).unwrap();
        assert!(persisted.to_string().contains("rotated-refresh"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(
            Store::new(temp.path(), "https://unrelated.example/mcp")
                .load()
                .await
                .unwrap()
                .is_none()
        );
        let mut saved = store.load().await.unwrap().unwrap();
        saved.token_received_at = Some(0);
        store.save(saved).await.unwrap();
        recorded
            .reject_refresh
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(diagnostic(manager.get_access_token().await.unwrap_err()).authorization_required);
    }
    #[tokio::test]
    async fn no_oauth_or_mismatched_resource_is_not_a_login_prompt() {
        let temp = tempfile::tempdir().unwrap();
        for recorded in [
            Recorded {
                no_metadata: true,
                ..Default::default()
            },
            Recorded {
                wrong_resource: true,
                ..Default::default()
            },
        ] {
            let error = manager(
                RESOURCE,
                Store::new(temp.path(), RESOURCE),
                Arc::new(recorded),
                None,
            )
            .await
            .err()
            .unwrap();
            assert!(!error.authorization_required);
        }
    }
    #[tokio::test]
    async fn retrying_a_stalled_snapshot_does_not_block_another_file() {
        static READS: RevisionReads = RevisionReads::new();
        let stalled = PathBuf::from("stalled.json");
        let (entered, entered_rx) = oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let attempt = tokio::spawn(READS.read(stalled.clone(), move |_| {
            entered.send(()).unwrap();
            // Dropping the sender also lets this worker exit if the test fails.
            let _ = release_rx.recv();
            Ok(())
        }));
        let bound = Duration::from_secs(5);
        tokio::time::timeout(bound, entered_rx)
            .await
            .unwrap()
            .unwrap();
        attempt.abort(); // As when the preflight deadline drops its wait.
        assert!(attempt.await.unwrap_err().is_cancelled());

        let mut retry = Box::pin(READS.reserve(stalled));
        assert!(futures_util::poll!(&mut retry).is_pending());
        let other = READS.read(PathBuf::from("other.json"), |_| Ok(9));
        assert_eq!(
            tokio::time::timeout(bound, other).await.unwrap().unwrap(),
            9
        );
        assert!(futures_util::poll!(&mut retry).is_pending());

        release.send(()).unwrap();
        tokio::time::timeout(bound, retry)
            .await
            .expect("read slot is released");
    }

    #[tokio::test]
    async fn credential_signal_detects_atomic_cross_instance_login_before_waiting() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("not-created-yet");
        let reader = Store::new(&root, RESOURCE);
        let changed = reader.changed().await.unwrap();
        assert!(!root.exists(), "watching created credential storage");
        // A distinct store instance, as in a different running process.
        authorized(&root, Arc::new(Recorded::default())).await;
        tokio::time::timeout(Duration::from_secs(1), changed)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn credential_signal_ignores_unrelated_and_identical_writes_but_detects_replacement_and_deletion()
     {
        let temp = tempfile::tempdir().unwrap();
        let store = authorized(temp.path(), Arc::new(Recorded::default())).await;
        let credentials = store.load().await.unwrap().unwrap();
        let mut changed = store.changed().await.unwrap();
        Store::new(temp.path(), "https://unrelated.example/mcp")
            .save(credentials.clone())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1100), &mut changed)
                .await
                .is_err()
        );
        Store::new(temp.path(), RESOURCE)
            .save(credentials.clone())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1100), &mut changed)
                .await
                .is_err()
        );
        let mut replacement = credentials;
        replacement.token_received_at = Some(0);
        Store::new(temp.path(), RESOURCE)
            .save(replacement)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), changed)
            .await
            .unwrap();
        let changed = store.changed().await.unwrap();
        Store::new(temp.path(), RESOURCE).clear().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), changed)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn credential_revision_is_bounded_and_errors_do_not_expose_file_contents() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path(), RESOURCE);
        std::fs::write(&store.path, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(store.revision().await.is_err());
        assert!(store.changed().await.is_none());
        // Malformed credentials are still a stable version, not a reason to
        // repeatedly attempt authorization or publish their contents.
        std::fs::write(&store.path, "secret-invalid-json").unwrap();
        assert!(store.revision().await.is_ok());
        assert!(
            !diagnostic(store.load().await.unwrap_err())
                .to_string()
                .contains("secret-invalid-json")
        );
    }

    #[tokio::test]
    async fn credential_refresh_lock_coordinates_independent_managers() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path(), RESOURCE);
        let guard = store.acquire_refresh_guard().await.unwrap();
        let second = store.clone();
        let mut waiting = tokio::spawn(async move { second.acquire_refresh_guard().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut waiting)
                .await
                .is_err()
        );
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    #[test]
    fn callback_rejects_bad_paths_states_duplicates_and_consent_denial() {
        assert!(
            callback_url("/callback?code=x&state=s", "s")
                .unwrap()
                .is_some()
        );
        for path in [
            "/other?code=x&state=s",
            "/callback?code=x&state=bad",
            "/callback?code=x&state=s&state=s",
            "/callback?code=x&code=y&state=s",
            "/callback?state=s",
        ] {
            assert!(callback_url(path, "s").unwrap().is_none(), "{path}");
        }
        assert!(
            callback_url("/callback?state=s&error=access_denied", "s")
                .unwrap_err()
                .authorization_required
        );
        let error = diagnostic(AuthError::TokenExchangeFailed(
            "secret-response-body".into(),
        ));
        assert!(!error.to_string().contains("secret-response-body"));
    }
}
