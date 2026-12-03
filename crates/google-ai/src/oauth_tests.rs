//! Sign-in, refresh and sign-out against a local token endpoint that enforces
//! Google's DPoP rules: raw ES256 proofs with only kty/crv/x/y in the header, a
//! code-derived `jti` at sign-in, and the refresh nonce challenge.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::dpop::{self, DpopKey, ProofClaims};
use crate::oauth::{self, Credentials, Endpoints, OAuthClient, TokenEndpoint, Verdict};
use crate::test_server::{Recorded, Reply, serve};

const CLIENT_ID: &str = "test-client.apps.googleusercontent.com";
const SUB: &str = "109969486677617556451";
const EMAIL: &str = "me@example.com";

pub(crate) fn endpoint(origin: &str) -> TokenEndpoint {
    TokenEndpoint {
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        endpoints: Endpoints {
            authorize: format!("{origin}/authorize"),
            token: format!("{origin}/token"),
            revoke: format!("{origin}/revoke"),
        },
        client: Some(OAuthClient {
            id: CLIENT_ID.into(),
            secret: "test-secret".into(),
        }),
        clock_offset: Arc::new(AtomicI64::new(0)),
    }
}

fn tokens() -> Value {
    json!({ "access_token": "ya29.access", "expires_in": 3599, "token_type": "Bearer" })
}

/// The proof a token request carried, verified as Google verifies it.
fn proof(request: &Recorded) -> (Value, Value) {
    dpop::verify_proof(request.header("dpop").expect("DPoP header")).expect("valid proof")
}

fn stored(path: &Path, expires_at: u64) -> Credentials {
    let credentials = Credentials {
        access_token: "ya29.old".into(),
        refresh_token: "1//stored-refresh".into(),
        expires_at,
        scope: Some(format!("openid email {}", oauth::PLAN_SCOPE)),
        account_id: SUB.into(),
        email: Some(EMAIL.into()),
        refresh_expires_at: None,
        dpop_key: DpopKey::generate().unwrap().pkcs8().into(),
        dpop_nonce: None,
        ended: None,
    };
    oauth::save(path, &credentials).unwrap();
    credentials
}

#[test]
fn proof_carries_only_the_public_members_and_omits_an_absent_nonce() {
    let key = DpopKey::generate().unwrap();
    let signed = key
        .proof(&ProofClaims {
            htm: "POST",
            htu: oauth::TOKEN_URL,
            jti: "j",
            nonce: None,
            ath: None,
            iat: 1_800_000_000,
        })
        .unwrap();
    let (header, claims) = dpop::verify_proof(&signed).unwrap();
    assert_eq!(
        header,
        json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": key.public_jwk() })
    );
    let mut members: Vec<_> = key
        .public_jwk()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    members.sort();
    assert_eq!(members, ["crv", "kty", "x", "y"]);
    assert_eq!(
        claims,
        json!({ "jti": "j", "htm": "POST", "htu": oauth::TOKEN_URL, "iat": 1_800_000_000 })
    );
    // A stored key signs as the same public key.
    let reloaded = DpopKey::from_pkcs8(key.pkcs8()).unwrap();
    assert_eq!(reloaded.public_jwk(), key.public_jwk());
    // A tampered proof does not verify.
    let mut tampered = signed.clone();
    tampered.replace_range(signed.len() - 4.., "AAAA");
    assert!(dpop::verify_proof(&tampered).is_err());
}

#[test]
fn bruhs_own_client_is_built_in_and_overridable() {
    assert!(oauth::BRUH_CLIENT_ID.starts_with("405980265830-"));
    assert!(oauth::BRUH_CLIENT_SECRET.starts_with("GOCSPX-"));
    let built_in = OAuthClient::resolve(None, None).unwrap();
    assert_eq!(built_in.id, oauth::BRUH_CLIENT_ID);
    let own = OAuthClient::resolve(Some("mine"), Some("secret")).unwrap();
    assert_eq!((own.id.as_str(), own.secret.as_str()), ("mine", "secret"));
    assert!(OAuthClient::resolve(Some("mine"), None).is_err());
    // An unconfigured build says so instead of borrowing anyone's client.
    assert_eq!(
        OAuthClient::resolve_with(None, None, "", "").unwrap_err(),
        oauth::CLIENT_NOT_CONFIGURED
    );
}

#[tokio::test]
async fn code_exchange_derives_jti_from_the_code_sends_no_nonce_and_never_retries() {
    let (origin, requests) = serve(|_, _| {
        Reply::json(400, json!({ "error": "use_dpop_nonce" })).with_header("DPoP-Nonce", "n")
    })
    .await;
    let code = "4/0Ab_code+with/chars";
    let key = DpopKey::generate().unwrap();
    let error = endpoint(&origin)
        .exchange_code(&key, code, "verifier", "http://127.0.0.1:5/oauth2callback")
        .await
        .unwrap_err();
    assert_eq!(error.verdict, Verdict::Transient);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    let (_, claims) = proof(&requests[0]);
    assert_eq!(
        claims["jti"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()))
    );
    assert!(claims.get("nonce").is_none());
    assert_eq!(claims["htu"], format!("{origin}/token"));
    let form = requests[0].form();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], code);
    assert_eq!(form["code_verifier"], "verifier");
    assert_eq!(form["client_id"], CLIENT_ID);
    assert!(
        requests[0]
            .header("user-agent")
            .unwrap()
            .starts_with("bruh/")
    );
}

#[tokio::test]
async fn refresh_answers_the_nonce_challenge_once_then_reuses_the_rotated_nonce() {
    let server_nonce = Arc::new(std::sync::Mutex::new("nonce-1".to_string()));
    let current = server_nonce.clone();
    let (origin, requests) = serve(move |request, _| {
        let (_, claims) = proof(request);
        let mut nonce = current.lock().unwrap();
        if claims["nonce"].as_str() != Some(nonce.as_str()) {
            return Reply::json(400, json!({ "error": "use_dpop_nonce" }))
                .with_header("DPoP-Nonce", &nonce);
        }
        nonce.push('+');
        Reply::json(200, tokens()).with_header("DPoP-Nonce", &nonce)
    })
    .await;
    let key = DpopKey::generate().unwrap();
    let endpoint = endpoint(&origin);
    let (first, nonce) = endpoint.refresh(&key, "1//refresh", None).await.unwrap();
    assert_eq!(first.access, "ya29.access");
    assert!(first.refresh.is_none());
    assert_eq!(nonce.as_deref(), Some("nonce-1+"));
    endpoint.refresh(&key, "1//refresh", nonce).await.unwrap();
    let requests = requests.lock().unwrap();
    let nonces: Vec<Value> = requests
        .iter()
        .map(|r| proof(r).1["nonce"].clone())
        .collect();
    assert_eq!(nonces, [Value::Null, json!("nonce-1"), json!("nonce-1+")]);
    assert_ne!(proof(&requests[0]).1["jti"], proof(&requests[1]).1["jti"]);
    assert_eq!(requests[1].form()["refresh_token"], "1//refresh");
}

#[tokio::test]
async fn refresh_gives_up_after_one_nonce_retry() {
    let (origin, requests) = serve(|_, index| {
        Reply::json(400, json!({ "error": "use_dpop_nonce" }))
            .with_header("DPoP-Nonce", &format!("n{index}"))
    })
    .await;
    let error = endpoint(&origin)
        .refresh(&DpopKey::generate().unwrap(), "1//refresh", None)
        .await
        .unwrap_err();
    assert_eq!(error.verdict, Verdict::Transient);
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_skewed_proof_is_re_signed_on_the_servers_clock() {
    let server_now = chrono::Utc::now().timestamp() + 7200;
    let (origin, requests) = serve(move |request, _| {
        let (_, claims) = proof(request);
        if (claims["iat"].as_i64().unwrap() - server_now).abs() > 10 {
            let date = chrono::DateTime::from_timestamp(server_now, 0)
                .unwrap()
                .to_rfc2822();
            return Reply::json(400, json!({ "error": "invalid_dpop_proof" }))
                .with_header("Date", &date);
        }
        Reply::json(200, tokens())
    })
    .await;
    endpoint(&origin)
        .refresh(&DpopKey::generate().unwrap(), "1//refresh", None)
        .await
        .unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!((proof(&requests[1]).1["iat"].as_i64().unwrap() - server_now).abs() <= 10);
}

#[tokio::test]
async fn refusals_are_classified_dead_grant_client_disabled_or_transient() {
    for (body, status, verdict) in [
        (
            json!({ "error": "invalid_grant", "error_description": "Token has been expired or revoked." }),
            400,
            Verdict::GrantEnded,
        ),
        (
            json!({ "error": "unauthorized_client" }),
            400,
            Verdict::GrantEnded,
        ),
        (
            json!({ "error": "disabled_client", "error_description": "The OAuth client was disabled." }),
            401,
            Verdict::ClientDisabled,
        ),
        (
            json!({ "error": "internal_failure" }),
            503,
            Verdict::Transient,
        ),
    ] {
        let reply = body.clone();
        let (origin, _) = serve(move |_, _| Reply::json(status, reply.clone())).await;
        let error = endpoint(&origin)
            .refresh(&DpopKey::generate().unwrap(), "1//refresh", None)
            .await
            .unwrap_err();
        assert_eq!(error.verdict, verdict, "{body}");
        if verdict == Verdict::ClientDisabled {
            assert!(error.message.contains("signing in again will not help"));
        }
        if verdict == Verdict::GrantEnded {
            assert!(error.message.contains("bruh providers google-ai-ultra"));
        }
    }
}

#[tokio::test]
async fn stored_sign_in_refreshes_with_its_key_and_keeps_googles_latest_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("google-ai-ultra.json");
    let original = stored(&path, 0);
    let (origin, requests) = serve(|request, _| {
        let (_, claims) = proof(request);
        match claims["nonce"].as_str() {
            None => Reply::json(400, json!({ "error": "use_dpop_nonce" }))
                .with_header("DPoP-Nonce", "n1"),
            Some("n1") => Reply::json(200, tokens()).with_header("DPoP-Nonce", "n2"),
            Some(_) => Reply::json(200, tokens()).with_header("DPoP-Nonce", "n3"),
        }
    })
    .await;
    let endpoint = endpoint(&origin);
    let token = oauth::access_token(&endpoint, &path, None).await.unwrap();
    assert_eq!(token, "ya29.access");
    let saved = oauth::load(&path).unwrap();
    assert_eq!(saved.dpop_nonce.as_deref(), Some("n2"));
    assert_eq!(saved.refresh_token, "1//stored-refresh");
    assert_eq!(saved.dpop_key, original.dpop_key);
    // The key that signed is the stored one.
    let stored_jwk = DpopKey::from_pkcs8(&original.dpop_key)
        .unwrap()
        .public_jwk();
    assert_eq!(proof(&requests.lock().unwrap()[1]).0["jwk"], stored_jwk);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // A fresh token is used as is.
    assert_eq!(
        oauth::access_token(&endpoint, &path, None).await.unwrap(),
        "ya29.access"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    // After a rejection, the next refresh starts from the stored nonce: no challenge.
    oauth::access_token(&endpoint, &path, Some("ya29.access"))
        .await
        .unwrap();
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert_eq!(
        oauth::load(&path).unwrap().dpop_nonce.as_deref(),
        Some("n3")
    );
}

#[tokio::test]
async fn an_ended_grant_is_recorded_and_asks_for_a_new_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    stored(&path, 0);
    let (origin, requests) =
        serve(|_, _| Reply::json(400, json!({ "error": "invalid_grant" }))).await;
    let endpoint = endpoint(&origin);
    let error = oauth::access_token(&endpoint, &path, None)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("sign-in ended"));
    assert!(oauth::load(&path).unwrap().ended.is_some());
    // No further refresh is attempted for an ended grant.
    assert!(oauth::access_token(&endpoint, &path, None).await.is_err());
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_sign_in_without_a_usable_key_asks_for_a_new_sign_in_without_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut credentials = stored(&path, 0);
    credentials.dpop_key = "not-a-key".into();
    oauth::save(&path, &credentials).unwrap();
    let (origin, requests) = serve(|_, _| Reply::json(200, tokens())).await;
    let error = oauth::access_token(&endpoint(&origin), &path, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("DPoP key"));
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_transient_refresh_failure_keeps_the_grant_and_is_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    stored(&path, 0);
    let (origin, _) = serve(|_, _| Reply::json(503, json!({ "error": "backend" }))).await;
    let error = oauth::access_token(&endpoint(&origin), &path, None)
        .await
        .unwrap_err();
    assert!(bruh_core::provider::is_retryable_interrupted(&error));
    assert!(oauth::load(&path).unwrap().ended.is_none());
}

#[tokio::test]
async fn signing_out_revokes_without_dpop_and_deletes_the_credential() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    stored(&path, 0);
    let (origin, requests) = serve(|_, _| Reply::json(200, json!({}))).await;
    let signed_out = oauth::sign_out(&endpoint(&origin), &path).await.unwrap();
    assert_eq!(signed_out.email.as_deref(), Some(EMAIL));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/revoke");
    assert_eq!(requests[0].form()["token"], "1//stored-refresh");
    assert!(requests[0].header("dpop").is_none());
    assert!(!path.exists());
}

#[tokio::test]
async fn a_refused_revocation_is_reported_and_the_credential_still_goes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    stored(&path, 0);
    let (origin, _) = serve(|_, _| Reply::json(400, json!({ "error": "invalid_token" }))).await;
    let error = oauth::sign_out(&endpoint(&origin), &path)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains(oauth::CONNECTIONS_URL));
    assert!(!path.exists());
}

// ---------------------------------------------------------------------------
// Browser sign-in and re-consent
// ---------------------------------------------------------------------------

fn id_token(authorize: &reqwest::Url) -> String {
    let query: std::collections::HashMap<_, _> = authorize.query_pairs().into_owned().collect();
    let segment = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!(
        "{}.{}.sig",
        segment(json!({ "alg": "RS256" })),
        segment(json!({
            "iss": "https://accounts.google.com",
            "aud": query["client_id"],
            "exp": chrono::Utc::now().timestamp() + 3600,
            "nonce": query["nonce"],
            "sub": SUB,
            "email": EMAIL,
        }))
    )
}

struct Grant {
    scope: String,
    refresh: Option<&'static str>,
}

fn full_grant() -> Grant {
    Grant {
        scope: format!("openid email {}", oauth::PLAN_SCOPE),
        refresh: Some("1//refresh"),
    }
}

struct Attempt {
    authorize: reqwest::Url,
    result: anyhow::Result<oauth::SignedIn>,
}

impl Attempt {
    fn param(&self, name: &str) -> Option<String> {
        self.authorize
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }
}

/// One browser sign-in where Google grants `grant`, completed through the
/// loopback callback the way a browser would.
async fn sign_in(path: &Path, grant: Grant) -> Attempt {
    let authorize = Arc::new(std::sync::Mutex::new(None::<reqwest::Url>));
    let seen = authorize.clone();
    let (origin, _) = serve(move |request, _| {
        proof(request);
        let url = seen.lock().unwrap().clone().unwrap();
        let mut body = tokens();
        body["scope"] = json!(grant.scope);
        body["id_token"] = json!(id_token(&url));
        if let Some(refresh) = grant.refresh {
            body["refresh_token"] = json!(refresh);
        }
        Reply::json(200, body)
    })
    .await;
    let login = oauth::begin_login(endpoint(&origin), path.to_path_buf())
        .await
        .unwrap();
    let url = reqwest::Url::parse(login.url()).unwrap();
    *authorize.lock().unwrap() = Some(url.clone());
    let state = url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let callback = format!("{}?code=4/code&state={state}", login.redirect_uri());
    let browser = tokio::spawn(async move {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(callback)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    let result = login.complete().await;
    browser.await.unwrap();
    Attempt {
        authorize: url,
        result,
    }
}

fn temp_path() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("google-ai-ultra.json");
    (dir, path)
}

#[tokio::test]
async fn a_normal_sign_in_uses_loopback_pkce_and_keeps_the_grants_key() {
    let (_dir, path) = temp_path();
    let attempt = sign_in(&path, full_grant()).await;
    let signed_in = attempt.result.as_ref().unwrap();
    assert!(signed_in.plan_granted);
    assert_eq!(signed_in.email.as_deref(), Some(EMAIL));
    let redirect = reqwest::Url::parse(&attempt.param("redirect_uri").unwrap()).unwrap();
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    assert_ne!(redirect.port(), Some(0));
    assert_eq!(redirect.path(), "/oauth2callback");
    assert_eq!(
        attempt.param("scope").unwrap(),
        format!("openid email profile {}", oauth::PLAN_SCOPE)
    );
    assert_eq!(attempt.param("code_challenge_method").unwrap(), "S256");
    assert_eq!(attempt.param("access_type").unwrap(), "offline");
    assert_eq!(attempt.param("response_type").unwrap(), "code");
    assert!(attempt.param("nonce").is_some());
    assert!(attempt.param("prompt").is_none());
    assert!(attempt.param("login_hint").is_none());
    let saved = oauth::load(&path).unwrap();
    assert_eq!(saved.account_id, SUB);
    assert_eq!(saved.refresh_token, "1//refresh");
    assert!(DpopKey::from_pkcs8(&saved.dpop_key).is_ok());
    assert!(saved.plan_granted());
}

#[tokio::test]
async fn a_sign_in_without_the_plan_scope_stays_signed_in_with_the_plan_off_and_forces_consent_once()
 {
    let (_dir, path) = temp_path();
    let short = sign_in(
        &path,
        Grant {
            scope: "openid email".into(),
            refresh: Some("1//refresh"),
        },
    )
    .await;
    assert!(!short.result.unwrap().plan_granted);
    let saved = oauth::load(&path).unwrap();
    assert!(!saved.plan_granted());
    let provider =
        crate::GoogleAi::plan_for_test(path.clone(), "http://127.0.0.1:9", "http://127.0.0.1:9");
    let off = bruh_core::provider::Provider::ready(&provider).unwrap_err();
    assert!(off.to_string().contains("plan is off"), "{off}");

    let retry = sign_in(&path, full_grant()).await;
    assert_eq!(retry.param("prompt").as_deref(), Some("consent"));
    assert_eq!(retry.param("login_hint").as_deref(), Some(EMAIL));
    assert!(retry.result.unwrap().plan_granted);
    assert!(bruh_core::provider::Provider::ready(&provider).is_ok());

    let after = sign_in(&path, full_grant()).await;
    assert!(after.param("prompt").is_none());
    assert!(after.param("login_hint").is_none());
}

#[tokio::test]
async fn a_sign_in_without_a_refresh_token_fails_and_forces_consent_next_time() {
    let (_dir, path) = temp_path();
    let short = sign_in(
        &path,
        Grant {
            scope: format!("openid {}", oauth::PLAN_SCOPE),
            refresh: None,
        },
    )
    .await;
    assert!(
        short
            .result
            .unwrap_err()
            .to_string()
            .contains("refresh token")
    );
    assert!(!path.exists());
    let retry = sign_in(&path, full_grant()).await;
    assert_eq!(retry.param("prompt").as_deref(), Some("consent"));
    assert_eq!(retry.param("login_hint").as_deref(), Some(EMAIL));
}

#[tokio::test]
async fn an_id_token_for_another_client_or_sign_in_is_refused() {
    let now = chrono::Utc::now().timestamp();
    let token = |claims: Value| format!("h.{}.s", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let good = json!({ "iss": "accounts.google.com", "aud": CLIENT_ID, "exp": now + 60, "nonce": "n", "sub": SUB });
    assert!(oauth::verify_id_token(&token(good.clone()), CLIENT_ID, "n", now).is_ok());
    for (field, value) in [
        ("aud", json!("someone-else")),
        ("nonce", json!("other")),
        ("iss", json!("https://evil.example")),
        ("exp", json!(now - 3600)),
        ("sub", json!("")),
    ] {
        let mut claims = good.clone();
        claims[field] = value;
        assert!(
            oauth::verify_id_token(&token(claims), CLIENT_ID, "n", now).is_err(),
            "{field}"
        );
    }
}

#[tokio::test]
async fn canceling_on_the_consent_screen_cancels_the_sign_in() {
    let (_dir, path) = temp_path();
    let (origin, requests) = serve(|_, _| Reply::json(200, tokens())).await;
    let login = oauth::begin_login(endpoint(&origin), path.clone())
        .await
        .unwrap();
    let redirect = format!("{}?error=access_denied", login.redirect_uri());
    let error = login
        .complete_with_manual(async move { Ok(Some(redirect)) })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("canceled"));
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_pasted_redirect_from_another_attempt_is_refused() {
    let (_dir, path) = temp_path();
    let (origin, _) = serve(|_, _| Reply::json(200, tokens())).await;
    let login = oauth::begin_login(endpoint(&origin), path).await.unwrap();
    let redirect = format!("{}?code=c&state=wrong", login.redirect_uri());
    let error = login
        .complete_with_manual(async move { Ok(Some(redirect)) })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("different sign-in attempt"));
}

#[tokio::test]
async fn a_disabled_client_at_sign_in_is_reported_as_such() {
    let (_dir, path) = temp_path();
    let (origin, _) = serve(|_, _| Reply::json(200, tokens())).await;
    let login = oauth::begin_login(endpoint(&origin), path).await.unwrap();
    let redirect = format!("{}?error=disabled_client", login.redirect_uri());
    let error = login
        .complete_with_manual(async move { Ok(Some(redirect)) })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("signing in again will not help"));
}
