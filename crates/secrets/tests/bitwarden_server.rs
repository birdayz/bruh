//! End-to-end integration tests of `BitwardenVault` and `SecretBroker` against
//! a loopback HTTP/1.1 fake Bitwarden server using independently generated
//! Python oracle cryptographic fixtures (`tests/fixtures/vectors.json`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bruh_secrets::{
    BitwardenConfig, BitwardenVault, ExposeUsernames, ItemKind, ListFilter, SecondFactorProvider,
    SecretBroker, VaultHub, VaultProvider, VaultStatus,
};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

#[derive(Deserialize)]
struct Vectors {
    pbkdf2: Pbkdf2Vectors,
    argon2id: Argon2idVectors,
    vault: VaultVectors,
}

#[derive(Deserialize)]
struct Pbkdf2Vectors {
    email: String,
    password: String,
    iterations: u32,
    master_password_hash: String,
    user_key_enc: String,
    private_key_enc: String,
    org_key_enc_type4: String,
}

#[derive(Deserialize)]
struct Argon2idVectors {
    email: String,
    password: String,
    iterations: u32,
    memory_mib: u32,
    parallelism: u32,
    master_password_hash: String,
    user_key_enc: String,
    bob_item_name: String,
    bob_item_notes: String,
}

#[derive(Deserialize)]
struct VaultVectors {
    folder_work_name: String,
    personal_item_key_enc: String,
    gh_name: String,
    gh_user: String,
    gh_pass: String,
    gh_totp: String,
    gh_uri: String,
    gh_notes: String,
    gh_cf_hidden_name: String,
    gh_cf_hidden_val: String,
    gh_cf_text_name: String,
    gh_cf_text_val: String,
    gh_cf_bool_name: String,
    gh_cf_bool_val: String,
    org_item_key_enc: String,
    org_name: String,
    org_user: String,
    org_pass: String,
    org_uri: String,
    card_name: String,
    card_holder: String,
    card_number: String,
    card_exp_m: String,
    card_exp_y: String,
    card_code: String,
    note_name: String,
    note_body: String,
    id_name: String,
    id_first: String,
    id_email: String,
    id_ssn: String,
}

fn load_vectors() -> Vectors {
    serde_json::from_str(include_str!("fixtures/vectors.json")).unwrap()
}

#[derive(Default)]
struct ServerState {
    require_2fa_for_alice: bool,
    require_new_device_for_alice: bool,
    expire_next_sync: bool,
    include_undecryptable_entries: bool,
    /// Serve `card-1` with only the cardholder name, as before the human
    /// filled in number and expiry.
    card_details_missing: bool,
    refresh_status_override: Option<u16>,
    email_login_requests: usize,
    new_device_resend_requests: usize,
    refresh_requests: usize,
    sync_requests: usize,
    last_device_id: Option<String>,
    last_auth_email_header: Option<String>,
    current_access_token: String,
    current_refresh_token: String,
}

struct FakeBitwardenServer {
    base_url: String,
    state: Arc<Mutex<ServerState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeBitwardenServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl FakeBitwardenServer {
    async fn start(vectors: Arc<Vectors>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ServerState {
            current_access_token: "tok-initial".into(),
            current_refresh_token: "rt-initial".into(),
            ..Default::default()
        }));
        let state_bg = Arc::clone(&state);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state_bg);
                let vectors = Arc::clone(&vectors);
                tokio::spawn(async move {
                    let _ = handle_conn(stream, state, vectors).await;
                });
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            state,
            handle,
        }
    }
}

async fn handle_conn(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<ServerState>>,
    vectors: Arc<Vectors>,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }
    let method = parts[0].to_string();
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }

    let (status, resp_body) = dispatch(&method, &path, &headers, &body, &state, &vectors);
    let status_text = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_body.len()
    );
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(resp_body.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

fn parse_form(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn dispatch(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
    state: &Arc<Mutex<ServerState>>,
    v: &Vectors,
) -> (u16, String) {
    match (method, path) {
        ("POST", "/identity/accounts/prelogin") => {
            let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let email = req["email"].as_str().unwrap_or("");
            if email == "bob@example.org" {
                (
                    200,
                    json!({
                        "kdf": 1,
                        "kdfIterations": v.argon2id.iterations,
                        "kdfMemory": v.argon2id.memory_mib,
                        "kdfParallelism": v.argon2id.parallelism,
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    json!({
                        "kdf": 0,
                        "kdfIterations": v.pbkdf2.iterations,
                        "kdfMemory": null,
                        "kdfParallelism": null,
                    })
                    .to_string(),
                )
            }
        }
        ("POST", "/identity/connect/token") => {
            assert!(headers.contains_key("bitwarden-client-name"));
            assert!(headers.contains_key("device-type"));
            let form = parse_form(body);
            let grant_type = form.get("grant_type").map(String::as_str).unwrap_or("");
            if grant_type == "refresh_token" {
                let mut st = state.lock().unwrap();
                st.refresh_requests += 1;
                if let Some(code) = st.refresh_status_override.take() {
                    return (
                        code,
                        json!({ "error": "server_error", "error_description": "temporary failure" })
                            .to_string(),
                    );
                }
                if form.get("refresh_token").map(String::as_str)
                    == Some(st.current_refresh_token.as_str())
                {
                    st.current_access_token = "tok-refreshed".into();
                    st.current_refresh_token = "rt-rotated".into();
                    return (
                        200,
                        json!({
                            "access_token": st.current_access_token,
                            "expires_in": 3600,
                            "token_type": "Bearer",
                            "refresh_token": st.current_refresh_token,
                        })
                        .to_string(),
                    );
                }
                return (
                    400,
                    json!({ "error": "invalid_grant", "error_description": "invalid refresh token" })
                        .to_string(),
                );
            }

            let username = form.get("username").map(String::as_str).unwrap_or("");
            let password = form.get("password").map(String::as_str).unwrap_or("");
            let mut st = state.lock().unwrap();
            st.last_device_id = form.get("deviceIdentifier").cloned();
            st.last_auth_email_header = headers.get("auth-email").cloned();

            if username == "bob@example.org" {
                if password != v.argon2id.master_password_hash {
                    return (
                        400,
                        json!({
                            "error": "invalid_grant",
                            "error_description": "Username or password is incorrect."
                        })
                        .to_string(),
                    );
                }
                st.current_access_token = "tok-bob".into();
                st.current_refresh_token = "rt-bob".into();
                return (
                    200,
                    json!({
                        "access_token": st.current_access_token,
                        "expires_in": 3600,
                        "token_type": "Bearer",
                        "refresh_token": st.current_refresh_token,
                        "Key": v.argon2id.user_key_enc,
                    })
                    .to_string(),
                );
            }

            if username != "alice@example.com" || password != v.pbkdf2.master_password_hash {
                return (
                    400,
                    json!({
                        "error": "invalid_grant",
                        "error_description": "Username or password is incorrect."
                    })
                    .to_string(),
                );
            }

            if st.require_new_device_for_alice {
                if form.get("newDeviceOtp").map(String::as_str) != Some("654321") {
                    return (
                        400,
                        json!({
                            "error": "invalid_grant",
                            "error_description": "New device verification required."
                        })
                        .to_string(),
                    );
                }
            } else if st.require_2fa_for_alice {
                let provider = form.get("twoFactorProvider").map(String::as_str);
                let token = form.get("twoFactorToken").map(String::as_str);
                match (provider, token) {
                    (Some("0"), Some("123456")) | (Some("1"), Some("999888")) => {}
                    (Some(_), Some(_)) => {
                        return (
                            400,
                            json!({
                                "error": "invalid_grant",
                                "error_description": "Two factor token is invalid."
                            })
                            .to_string(),
                        );
                    }
                    _ => {
                        return (
                            400,
                            json!({
                                "error": "invalid_grant",
                                "error_description": "Two factor required.",
                                "TwoFactorProviders": ["0", "1"],
                                "TwoFactorProviders2": {
                                    "0": null,
                                    "1": { "Email": "a***@example.com" }
                                }
                            })
                            .to_string(),
                        );
                    }
                }
            }

            st.current_access_token = "tok-alice".into();
            st.current_refresh_token = "rt-alice".into();
            (
                200,
                json!({
                    "access_token": st.current_access_token,
                    "expires_in": 3600,
                    "token_type": "Bearer",
                    "refresh_token": st.current_refresh_token,
                    "Key": v.pbkdf2.user_key_enc,
                    "PrivateKey": v.pbkdf2.private_key_enc,
                })
                .to_string(),
            )
        }
        ("POST", "/api/two-factor/send-email-login") => {
            let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            if req["email"].as_str() == Some("alice@example.com")
                && req["masterPasswordHash"].as_str()
                    == Some(v.pbkdf2.master_password_hash.as_str())
            {
                state.lock().unwrap().email_login_requests += 1;
                (200, "{}".to_string())
            } else {
                (400, json!({"message": "invalid"}).to_string())
            }
        }
        ("POST", "/api/accounts/resend-new-device-otp") => {
            let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            if req["email"].as_str() == Some("alice@example.com")
                && req["masterPasswordHash"].as_str()
                    == Some(v.pbkdf2.master_password_hash.as_str())
            {
                state.lock().unwrap().new_device_resend_requests += 1;
                (200, "{}".to_string())
            } else {
                (400, json!({"message": "invalid"}).to_string())
            }
        }
        ("GET", "/api/sync?excludeDomains=true") => {
            let mut st = state.lock().unwrap();
            st.sync_requests += 1;
            let expected_auth = format!("Bearer {}", st.current_access_token);
            let auth = headers.get("authorization").map(String::as_str);
            if auth != Some(expected_auth.as_str()) {
                return (401, "{}".to_string());
            }
            if st.expire_next_sync {
                st.expire_next_sync = false;
                return (401, "{}".to_string());
            }

            if st.current_access_token == "tok-bob" {
                return (
                    200,
                    json!({
                        "profile": {
                            "organizations": []
                        },
                        "folders": [],
                        "ciphers": [
                            {
                                "id": "bob-note-1",
                                "type": 2,
                                "name": v.argon2id.bob_item_name,
                                "notes": v.argon2id.bob_item_notes,
                            }
                        ]
                    })
                    .to_string(),
                );
            }

            let include_undecryptable = st.include_undecryptable_entries;
            let card = if st.card_details_missing {
                json!({ "cardholderName": v.vault.card_holder })
            } else {
                json!({
                    "cardholderName": v.vault.card_holder,
                    "number": v.vault.card_number,
                    "expMonth": v.vault.card_exp_m,
                    "expYear": v.vault.card_exp_y,
                    "code": v.vault.card_code
                })
            };
            let mut organizations = vec![json!({
                "id": "org-acme",
                "key": v.pbkdf2.org_key_enc_type4,
                "enabled": true
            })];
            let mut ciphers = vec![
                json!({
                    "id": "gh-1",
                    "folderId": "folder-work",
                    "type": 1,
                    "key": v.vault.personal_item_key_enc,
                    "name": v.vault.gh_name,
                    "notes": v.vault.gh_notes,
                    "login": {
                        "username": v.vault.gh_user,
                        "password": v.vault.gh_pass,
                        "totp": v.vault.gh_totp,
                        "uris": [{ "uri": v.vault.gh_uri }]
                    },
                    "fields": [
                        { "name": v.vault.gh_cf_hidden_name, "value": v.vault.gh_cf_hidden_val, "type": 1 },
                        { "name": v.vault.gh_cf_text_name, "value": v.vault.gh_cf_text_val, "type": 0 },
                        { "name": v.vault.gh_cf_bool_name, "value": v.vault.gh_cf_bool_val, "type": 2 }
                    ]
                }),
                json!({
                    "id": "aws-1",
                    "organizationId": "org-acme",
                    "type": 1,
                    "key": v.vault.org_item_key_enc,
                    "name": v.vault.org_name,
                    "login": {
                        "username": v.vault.org_user,
                        "password": v.vault.org_pass,
                        "uris": [{ "uri": v.vault.org_uri }]
                    }
                }),
                json!({
                    "id": "card-1",
                    "type": 3,
                    "name": v.vault.card_name,
                    "card": card
                }),
                json!({
                    "id": "note-1",
                    "type": 2,
                    "name": v.vault.note_name,
                    "notes": v.vault.note_body
                }),
                json!({
                    "id": "id-1",
                    "type": 4,
                    "name": v.vault.id_name,
                    "identity": {
                        "firstName": v.vault.id_first,
                        "email": v.vault.id_email,
                        "ssn": v.vault.id_ssn
                    }
                }),
                json!({
                    "id": "deleted-1",
                    "type": 1,
                    "deletedDate": "2025-01-01T00:00:00Z",
                    "name": v.vault.gh_name
                }),
            ];
            if include_undecryptable {
                organizations.push(json!({
                    "id": "org-broken",
                    "key": "4.not-valid-base64!",
                    "enabled": true
                }));
                ciphers.push(json!({
                    "id": "bad-org-item",
                    "organizationId": "org-broken",
                    "type": 2,
                    "name": "unused"
                }));
                ciphers.push(json!({
                    "id": "unsupported-enc-item",
                    "type": 2,
                    "key": "9.abc|def",
                    "name": "unused"
                }));
            }
            (
                200,
                json!({
                    "profile": {
                        "organizations": organizations
                    },
                    "folders": [
                        {
                            "id": "folder-work",
                            "name": v.vault.folder_work_name
                        }
                    ],
                    "ciphers": ciphers
                })
                .to_string(),
            )
        }
        _ => (404, json!({"error": "not found"}).to_string()),
    }
}

#[tokio::test]
async fn full_bitwarden_flow_pbkdf2_2fa_org_item_key_totp_refresh_and_lock() {
    let vectors = Arc::new(load_vectors());
    let server = FakeBitwardenServer::start(Arc::clone(&vectors)).await;
    server.state.lock().unwrap().require_2fa_for_alice = true;

    let tmp = tempfile::tempdir().unwrap();
    let device_id_path = tmp.path().join("secrets/bw.device-id");

    let vault = Arc::new(BitwardenVault::new(
        "bw",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.pbkdf2.email.clone(),
            expose_usernames: ExposeUsernames::Masked,
            device_id_path: Some(device_id_path.clone()),
        },
    ));

    let hub = Arc::new(VaultHub::new());
    hub.register(vault.clone());
    let broker = Arc::new(SecretBroker::new(hub.clone()));

    // Wrong password must fail without exposing password or secrets.
    let bad_pw = "wrong-super-secret-guess";
    let err = vault
        .unlock(Some(Zeroizing::new(bad_pw.into())))
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains(bad_pw), "error leaked password: {err}");
    assert!(
        !err.contains(&vectors.pbkdf2.master_password_hash),
        "error leaked hash: {err}"
    );
    assert!(matches!(
        vault.status().await.unwrap(),
        VaultStatus::Locked { .. }
    ));

    // Device ID was persisted with 0o600 permissions and reused across attempts.
    assert!(device_id_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&device_id_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let persisted_id = std::fs::read_to_string(&device_id_path).unwrap();
    assert_eq!(
        server.state.lock().unwrap().last_device_id.as_deref(),
        Some(persisted_id.trim())
    );
    assert_eq!(
        server
            .state
            .lock()
            .unwrap()
            .last_auth_email_header
            .as_deref(),
        Some("YWxpY2VAZXhhbXBsZS5jb20")
    );

    // Unlock via SecretBroker (simulating an agent's secrets.unlock request while human enters password + 2FA).
    let b2 = Arc::clone(&broker);
    let unlock_waiter =
        tokio::spawn(async move { b2.request_unlock("root", "bw", "need login").await });
    let mut sub = broker.subscribe();
    tokio::time::timeout(Duration::from_secs(2), async {
        while broker.pending_requests().is_empty() {
            sub.changed().await.unwrap();
        }
    })
    .await
    .unwrap();

    // Password step triggers 2FA challenge: vault stays Locked with second_factor populated,
    // and unlock_waiter does NOT unblock yet!
    broker
        .unlock_vault("bw", Some(Zeroizing::new(vectors.pbkdf2.password.clone())))
        .await
        .unwrap();
    assert!(!unlock_waiter.is_finished());

    let state = broker.state().await;
    assert_eq!(state.vaults.len(), 1);
    assert!(matches!(
        state.vaults[0].status,
        VaultStatus::Locked {
            can_unlock_interactive: true,
            ..
        }
    ));
    let challenge = state.vaults[0].second_factor.as_ref().unwrap();
    assert_eq!(
        challenge.providers,
        vec![
            SecondFactorProvider::Authenticator,
            SecondFactorProvider::Email
        ]
    );
    assert_eq!(challenge.email_hint.as_deref(), Some("a***@example.com"));

    // Request an email 2FA code.
    broker.request_second_factor_email("bw").await.unwrap();
    assert_eq!(server.state.lock().unwrap().email_login_requests, 1);

    // Wrong 2FA code fails cleanly and keeps challenge active.
    assert!(
        broker
            .submit_second_factor(
                "bw",
                SecondFactorProvider::Authenticator,
                Zeroizing::new("000000".into()),
            )
            .await
            .is_err()
    );
    assert!(vault.second_factor_challenge().await.is_some());

    // Valid authenticator code unlocks vault and unblocks request_unlock waiter!
    broker
        .submit_second_factor(
            "bw",
            SecondFactorProvider::Authenticator,
            Zeroizing::new("123456".into()),
        )
        .await
        .unwrap();
    unlock_waiter.await.unwrap().unwrap();

    let unlocked_state = broker.state().await;
    assert_eq!(unlocked_state.vaults[0].status, VaultStatus::Unlocked);
    assert!(unlocked_state.vaults[0].second_factor.is_none());

    // List metadata: no secret values in JSON summaries, deleted cipher excluded, URIs sanitized.
    let items = vault.list(&ListFilter::default()).await.unwrap();
    assert_eq!(items.len(), 5);
    let dumped = serde_json::to_string(&items).unwrap();
    for secret in [
        "gh-super-secret-pw!",
        "JBSWY3DPEHPK3PXP",
        "ghp_hidden_token_987",
        "org-root-secret-42!",
        "4111111111114242",
        "123-45-6789",
        "code-1111-2222",
        "badpass",
    ] {
        assert!(!dumped.contains(secret), "list leaked secret `{secret}`");
    }

    let gh = items.iter().find(|i| i.id == "gh-1").unwrap();
    assert_eq!(gh.name, "GitHub");
    assert_eq!(gh.folder.as_deref(), Some("Work"));
    assert_eq!(gh.hosts, vec!["https://github.com"]);
    assert_eq!(gh.username_hint.as_deref(), Some("a***@e***.com"));

    let aws = items.iter().find(|i| i.id == "aws-1").unwrap();
    assert_eq!(aws.name, "Acme AWS");
    assert_eq!(aws.hosts, vec!["https://console.aws.amazon.com"]);

    assert_eq!(
        items.iter().find(|i| i.id == "card-1").unwrap().kind,
        ItemKind::Card
    );
    assert_eq!(
        items.iter().find(|i| i.id == "note-1").unwrap().kind,
        ItemKind::Note
    );
    assert_eq!(
        items.iter().find(|i| i.id == "id-1").unwrap().kind,
        ItemKind::Identity
    );

    // inspect_for_approval shows plaintext username for human review.
    let approval = vault.inspect_for_approval("gh-1").await.unwrap();
    assert_eq!(approval.username.as_deref(), Some("alice@example.com"));

    // resolve_field decrypts personal + org + custom hidden + TOTP + card + identity on demand.
    assert_eq!(
        *vault.resolve_field("gh-1", "password").await.unwrap(),
        "gh-super-secret-pw!"
    );
    assert_eq!(
        *vault
            .resolve_field("gh-1", "field.0.api_token")
            .await
            .unwrap(),
        "ghp_hidden_token_987"
    );
    assert_eq!(
        *vault
            .resolve_field("gh-1", "field.2.sso_enabled")
            .await
            .unwrap(),
        "true"
    );
    let totp = vault.resolve_field("gh-1", "totp").await.unwrap();
    assert_eq!(totp.len(), 6);
    assert!(
        totp.chars().all(|c| c.is_ascii_digit()),
        "bad totp: {}",
        *totp
    );

    assert_eq!(
        *vault.resolve_field("aws-1", "password").await.unwrap(),
        "org-root-secret-42!"
    );
    assert_eq!(
        *vault.resolve_field("card-1", "card.number").await.unwrap(),
        "4111111111114242"
    );
    assert_eq!(
        *vault.resolve_field("id-1", "identity.ssn").await.unwrap(),
        "123-45-6789"
    );

    // Refresh on 401: force next /sync to return 401, sync() refreshes token and retries cleanly.
    server.state.lock().unwrap().expire_next_sync = true;
    vault.sync().await.unwrap();
    assert_eq!(server.state.lock().unwrap().refresh_requests, 1);
    assert_eq!(
        *vault.resolve_field("aws-1", "password").await.unwrap(),
        "org-root-secret-42!"
    );

    // Lock zeroizes session/keys/ciphers and subsequent list/resolve fail.
    vault.lock().await.unwrap();
    assert!(matches!(
        vault.status().await.unwrap(),
        VaultStatus::Locked { .. }
    ));
    assert!(vault.list(&ListFilter::default()).await.is_err());
    assert!(vault.resolve_field("gh-1", "password").await.is_err());
}

#[tokio::test]
async fn argon2id_direct_unlock_and_new_device_otp_flow() {
    let vectors = Arc::new(load_vectors());
    let server = FakeBitwardenServer::start(Arc::clone(&vectors)).await;

    let tmp = tempfile::tempdir().unwrap();
    // 1. Argon2id account (Bob) unlocks directly with prelogin kdf=1.
    let bob_vault = BitwardenVault::new(
        "bob",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.argon2id.email.clone(),
            expose_usernames: ExposeUsernames::False,
            device_id_path: Some(tmp.path().join("bob.device-id")),
        },
    );
    bob_vault
        .unlock(Some(Zeroizing::new(vectors.argon2id.password.clone())))
        .await
        .unwrap();
    assert_eq!(bob_vault.status().await.unwrap(), VaultStatus::Unlocked);
    let bob_items = bob_vault.list(&ListFilter::default()).await.unwrap();
    assert_eq!(bob_items.len(), 1);
    assert_eq!(bob_items[0].name, "Bob Note");
    assert_eq!(
        *bob_vault
            .resolve_field("bob-note-1", "notes")
            .await
            .unwrap(),
        "bob-secret-note"
    );

    // 2. New-device OTP challenge flow for Alice.
    server.state.lock().unwrap().require_new_device_for_alice = true;
    let alice_vault = BitwardenVault::new(
        "alice-nd",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.pbkdf2.email.clone(),
            expose_usernames: ExposeUsernames::False,
            device_id_path: Some(tmp.path().join("alice-nd.device-id")),
        },
    );
    alice_vault
        .unlock(Some(Zeroizing::new(vectors.pbkdf2.password.clone())))
        .await
        .unwrap();
    let challenge = alice_vault.second_factor_challenge().await.unwrap();
    assert_eq!(
        challenge.providers,
        vec![SecondFactorProvider::EmailNewDevice]
    );

    alice_vault.request_second_factor_email().await.unwrap();
    assert_eq!(server.state.lock().unwrap().new_device_resend_requests, 1);

    alice_vault
        .submit_second_factor(
            SecondFactorProvider::EmailNewDevice,
            Zeroizing::new("654321".into()),
        )
        .await
        .unwrap();
    assert_eq!(alice_vault.status().await.unwrap(), VaultStatus::Unlocked);
}

#[tokio::test]
async fn transient_refresh_failure_keeps_session_while_rejected_grant_clears_it() {
    let vectors = Arc::new(load_vectors());
    let server = FakeBitwardenServer::start(Arc::clone(&vectors)).await;
    let tmp = tempfile::tempdir().unwrap();

    let alice_vault = BitwardenVault::new(
        "alice",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.pbkdf2.email.clone(),
            expose_usernames: ExposeUsernames::False,
            device_id_path: Some(tmp.path().join("alice.device-id")),
        },
    );
    alice_vault
        .unlock(Some(Zeroizing::new(vectors.pbkdf2.password.clone())))
        .await
        .unwrap();
    assert_eq!(alice_vault.status().await.unwrap(), VaultStatus::Unlocked);

    // 1. Transient HTTP 503 during token refresh keeps the unlocked session and cached ciphers.
    {
        let mut st = server.state.lock().unwrap();
        st.expire_next_sync = true;
        st.refresh_status_override = Some(503);
    }
    let err = alice_vault.sync().await.unwrap_err().to_string();
    assert!(err.contains("503"), "{err}");
    assert_eq!(alice_vault.status().await.unwrap(), VaultStatus::Unlocked);
    assert_eq!(
        *alice_vault.resolve_field("gh-1", "password").await.unwrap(),
        "gh-super-secret-pw!"
    );

    // 2. Subsequent sync succeeds once the server recovers.
    {
        let mut st = server.state.lock().unwrap();
        st.expire_next_sync = true;
    }
    alice_vault.sync().await.unwrap();
    assert_eq!(alice_vault.status().await.unwrap(), VaultStatus::Unlocked);

    // 3. Definitive 400 invalid_grant rejection wipes the session and locks the vault.
    {
        let mut st = server.state.lock().unwrap();
        st.expire_next_sync = true;
        st.refresh_status_override = Some(400);
    }
    assert!(alice_vault.sync().await.is_err());
    assert!(matches!(
        alice_vault.status().await.unwrap(),
        VaultStatus::Locked { .. }
    ));
    assert!(alice_vault.resolve_field("gh-1", "password").await.is_err());
}

#[tokio::test]
async fn undecryptable_org_keys_and_ciphers_are_skipped_and_diagnosed() {
    let vectors = Arc::new(load_vectors());
    let server = FakeBitwardenServer::start(Arc::clone(&vectors)).await;
    server.state.lock().unwrap().include_undecryptable_entries = true;
    let tmp = tempfile::tempdir().unwrap();

    let alice_vault = BitwardenVault::new(
        "alice",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.pbkdf2.email.clone(),
            expose_usernames: ExposeUsernames::False,
            device_id_path: Some(tmp.path().join("alice.device-id")),
        },
    );
    alice_vault
        .unlock(Some(Zeroizing::new(vectors.pbkdf2.password.clone())))
        .await
        .unwrap();
    assert_eq!(alice_vault.status().await.unwrap(), VaultStatus::Unlocked);

    let items = alice_vault.list(&ListFilter::default()).await.unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(
        *alice_vault.resolve_field("gh-1", "password").await.unwrap(),
        "gh-super-secret-pw!"
    );
    assert_eq!(alice_vault.skipped_counts(), (1, 2));
    assert_eq!(
        alice_vault.diagnostic().await.as_deref(),
        Some("skipped 1 undecryptable organization key(s) and 2 undecryptable vault item(s)")
    );

    // Verify the broker/tool surface exposes the diagnostic on both unlock and list.
    let broker_vault = Arc::new(BitwardenVault::new(
        "alice",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.pbkdf2.email.clone(),
            expose_usernames: ExposeUsernames::False,
            device_id_path: Some(tmp.path().join("alice-broker.device-id")),
        },
    ));
    let hub = Arc::new(VaultHub::new());
    hub.register(broker_vault);
    let broker = Arc::new(SecretBroker::new(hub));
    let registry = bruh_core::tool::Registry::new();
    broker.register_nested(&registry, "root").unwrap();
    let snap = registry.snapshot();
    let unlock_tool = snap.get("secrets.unlock").unwrap();
    let list_tool = snap.get("secrets.list").unwrap();
    let ctx = bruh_core::tool::ToolCtx {
        cwd: tmp.path().to_path_buf(),
    };

    let mut rx = broker.subscribe();
    let unlock_fut = unlock_tool.run(json!({ "vault": "alice", "reason": "check diag" }), &ctx);
    let pw = Zeroizing::new(vectors.pbkdf2.password.clone());
    let broker_for_unlock = Arc::clone(&broker);
    let ui_fut = async move {
        loop {
            if !broker_for_unlock.pending_requests().is_empty() {
                broker_for_unlock
                    .unlock_vault("alice", Some(pw))
                    .await
                    .unwrap();
                break;
            }
            rx.changed().await.unwrap();
        }
    };
    let (unlock_out, ()) = tokio::join!(unlock_fut, ui_fut);
    let bruh_core::tool::ToolOut::Done(unlock_done) = unlock_out else {
        panic!("expected immediate unlock result");
    };
    assert!(!unlock_done.is_error, "{}", unlock_done.text);
    let unlock_val = unlock_done.code_value(true).unwrap();
    assert_eq!(
        unlock_val["diagnostics"]["alice"],
        "skipped 1 undecryptable organization key(s) and 2 undecryptable vault item(s)"
    );

    let bruh_core::tool::ToolOut::Done(list_done) = list_tool.run(json!({}), &ctx).await else {
        panic!("expected immediate list result");
    };
    assert!(!list_done.is_error, "{}", list_done.text);
    let list_val = list_done.code_value(true).unwrap();
    assert_eq!(
        list_val["diagnostics"]["alice"],
        "skipped 1 undecryptable organization key(s) and 2 undecryptable vault item(s)"
    );

    // Lock and unlock again without specifying `vault` to cover the all-locked-vaults loop.
    broker.lock_vault("alice").await.unwrap();
    let mut rx_all = broker.subscribe();
    let unlock_all_fut = unlock_tool.run(json!({ "reason": "check diag without vault" }), &ctx);
    let pw_all = Zeroizing::new(vectors.pbkdf2.password.clone());
    let broker_for_all = Arc::clone(&broker);
    let ui_all_fut = async move {
        loop {
            if !broker_for_all.pending_requests().is_empty() {
                broker_for_all
                    .unlock_vault("alice", Some(pw_all))
                    .await
                    .unwrap();
                break;
            }
            rx_all.changed().await.unwrap();
        }
    };
    let (unlock_all_out, ()) = tokio::join!(unlock_all_fut, ui_all_fut);
    let bruh_core::tool::ToolOut::Done(unlock_all_done) = unlock_all_out else {
        panic!("expected immediate unlock result");
    };
    assert!(!unlock_all_done.is_error, "{}", unlock_all_done.text);
    let unlock_all_val = unlock_all_done.code_value(true).unwrap();
    assert_eq!(
        unlock_all_val["diagnostics"]["alice"],
        "skipped 1 undecryptable organization key(s) and 2 undecryptable vault item(s)"
    );

    // Unlocking again with every vault open succeeds without asking anyone.
    let bruh_core::tool::ToolOut::Done(again) = unlock_tool
        .run(json!({ "reason": "already open" }), &ctx)
        .await
    else {
        panic!("expected immediate unlock result");
    };
    assert!(!again.is_error, "{}", again.text);
    assert_eq!(
        again.code_value(true).unwrap(),
        json!({ "status": "unlocked", "vaults": ["alice"] })
    );
    assert!(broker.pending_requests().is_empty());
}

async fn list_card(
    tool: &Arc<dyn bruh_core::tool::Tool>,
    args: serde_json::Value,
    ctx: &bruh_core::tool::ToolCtx,
) -> serde_json::Value {
    let bruh_core::tool::ToolOut::Done(done) = tool.run(args, ctx).await else {
        panic!("expected immediate list result");
    };
    assert!(!done.is_error, "{}", done.text);
    done.code_value(true).unwrap()
}

#[tokio::test]
async fn list_resyncs_stale_unlocked_vault_without_relock() {
    let vectors = Arc::new(load_vectors());
    let server = FakeBitwardenServer::start(Arc::clone(&vectors)).await;
    server.state.lock().unwrap().card_details_missing = true;
    let tmp = tempfile::tempdir().unwrap();

    let vault = Arc::new(BitwardenVault::new(
        "personal",
        BitwardenConfig {
            server: server.base_url.clone(),
            email: vectors.pbkdf2.email.clone(),
            expose_usernames: ExposeUsernames::False,
            device_id_path: Some(tmp.path().join("personal.device-id")),
        },
    ));
    // Default threshold: a list right after unlock serves the cache.
    let hub = Arc::new(VaultHub::new());
    hub.register(vault.clone());
    let broker = Arc::new(SecretBroker::new(hub));
    broker
        .unlock_vault(
            "personal",
            Some(Zeroizing::new(vectors.pbkdf2.password.clone())),
        )
        .await
        .unwrap();
    let registry = bruh_core::tool::Registry::new();
    broker.register_nested(&registry, "root").unwrap();
    let list_tool = registry.snapshot().get("secrets.list").unwrap();
    let ctx = bruh_core::tool::ToolCtx {
        cwd: tmp.path().to_path_buf(),
    };
    let card_args = json!({ "kind": "card" });

    let before = list_card(&list_tool, card_args.clone(), &ctx).await;
    let fields = before["items"][0]["fields"].as_object().unwrap();
    assert_eq!(
        fields.keys().collect::<Vec<_>>(),
        ["card.cardholderName"],
        "{before}"
    );
    let holder_handle = fields["card.cardholderName"].as_str().unwrap().to_string();
    let syncs_after_unlock = server.state.lock().unwrap().sync_requests;

    // The human adds number and expiry in Bitwarden.
    server.state.lock().unwrap().card_details_missing = false;

    // Within the threshold the cache is served without a request…
    let cached = list_card(&list_tool, card_args.clone(), &ctx).await;
    assert!(cached["items"][0]["fields"].get("card.number").is_none());
    assert_eq!(
        server.state.lock().unwrap().sync_requests,
        syncs_after_unlock
    );

    // …and `refresh: true` syncs regardless of age, no relock needed.
    let refreshed = list_card(&list_tool, json!({ "kind": "card", "refresh": true }), &ctx).await;
    assert_eq!(
        server.state.lock().unwrap().sync_requests,
        syncs_after_unlock + 1
    );
    assert_eq!(refreshed["locked"], false);
    let fields = refreshed["items"][0]["fields"].as_object().unwrap();
    for key in ["card.number", "card.expMonth", "card.expYear", "card.code"] {
        assert!(fields.contains_key(key), "{key} missing: {refreshed}");
    }
    // The item keeps its handle token; the new field gets a fresh handle.
    assert_eq!(fields["card.cardholderName"], holder_handle.as_str());
    let number_handle = fields["card.number"].as_str().unwrap().to_string();
    assert!(broker.contains_active_handle_str(&number_handle));

    // The new handle resolves the synced value; approve with a lease.
    let target = bruh_secrets::SecretTarget::Tool {
        name: "bash".into(),
        summary: "pay".into(),
    };
    let b2 = Arc::clone(&broker);
    let (t2, h2) = (target.clone(), number_handle.clone());
    let resolve = tokio::spawn(async move { b2.authorize_and_resolve("root", t2, &[h2]).await });
    let mut sub = broker.subscribe();
    let req_id = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            sub.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    broker
        .resolve_request(
            &req_id,
            bruh_secrets::ApprovalDecision::ApproveLease { ttl_secs: None },
        )
        .unwrap();
    let resolved = resolve.await.unwrap().unwrap();
    assert_eq!(*resolved[0].value, "4111111111114242");

    // Automatic path: a hub with a zero threshold re-syncs on every list.
    let auto_hub = Arc::new(VaultHub::new().with_auto_sync_after(Duration::ZERO));
    auto_hub.register(vault.clone());
    let auto_broker = SecretBroker::new(auto_hub);
    let card_filter = ListFilter {
        kind: Some(ItemKind::Card),
        ..Default::default()
    };
    let syncs = server.state.lock().unwrap().sync_requests;
    let auto = auto_broker.list(None, &card_filter).await.unwrap();
    assert_eq!(server.state.lock().unwrap().sync_requests, syncs + 1);
    assert!(auto.items[0].fields.contains_key("card.number"));

    // The lease survives the sync and still resolves without a prompt.
    assert_eq!(broker.state().await.active_leases.len(), 1);
    let again = tokio::time::timeout(
        Duration::from_secs(2),
        broker.authorize_and_resolve("root", target.clone(), std::slice::from_ref(&number_handle)),
    )
    .await
    .expect("lease should cover the field without a prompt")
    .unwrap();
    assert_eq!(*again[0].value, "4111111111114242");

    // The human removes the number again: the next list drops the field and
    // its existing handle fails at resolve time instead of serving a stale value.
    server.state.lock().unwrap().card_details_missing = true;
    let auto = auto_broker.list(None, &card_filter).await.unwrap();
    assert!(auto.diagnostics.is_empty(), "{:?}", auto.diagnostics);
    assert!(!auto.items[0].fields.contains_key("card.number"));
    let gone = tokio::time::timeout(
        Duration::from_secs(2),
        broker.authorize_and_resolve("root", target, &[number_handle]),
    )
    .await
    .expect("lease should cover the field without a prompt");
    assert!(gone.is_err());

    // A failed sync is a diagnostic: the cached items are still listed.
    {
        let mut st = server.state.lock().unwrap();
        st.expire_next_sync = true;
        st.refresh_status_override = Some(503);
    }
    let failed = auto_broker
        .list(None, &ListFilter::default())
        .await
        .unwrap();
    assert!(!failed.locked);
    assert_eq!(failed.items.len(), 5);
    let diag = &failed.diagnostics["personal"];
    assert!(diag.starts_with("sync failed"), "{diag}");
    assert!(diag.contains("503"), "{diag}");
    assert_eq!(vault.status().await.unwrap(), VaultStatus::Unlocked);

    // The next list succeeds again and the diagnostic clears.
    let recovered = auto_broker
        .list(None, &ListFilter::default())
        .await
        .unwrap();
    assert!(
        recovered.diagnostics.is_empty(),
        "{:?}",
        recovered.diagnostics
    );
}
