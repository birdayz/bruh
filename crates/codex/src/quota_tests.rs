//! Offline adapter conformance: the real auth, passive transport, projection and
//! shared cache are exercised with dummy credentials and loopback HTTP only.
use super::*;
use bruh_core::provider::quota::*;
use bruh_core::provider::quota_test_support::assert_report_contract;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PUBLIC: &str = include_str!("../tests/fixtures/quota/public-test.json");
const OBSERVED: &str = include_str!("../tests/fixtures/quota/passive-sanitized.json");
const FUTURE: &str = r#"{"rate_limit":{"allowed":false,"limit_reached":true,"primary_window":{"used_percent":100,"limit_window_seconds":61,"reset_at":4102444800},"secondary_window":{"used_percent":5,"limit_window_seconds":121,"reset_at":4102444900}}}"#;

struct Server {
    endpoint: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Server {
    async fn new(replies: Vec<(u16, String, String)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/backend-api/codex/responses",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let capture = requests.clone();
        let task = tokio::spawn(async move {
            let mut count = 0;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut bytes = [0; 4096];
                    let n = stream.read(&mut bytes).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&bytes[..n]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                capture
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(request).unwrap());
                let (status, headers, body) = &replies[count.min(replies.len() - 1)];
                count += 1;
                let reply = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        Self {
            endpoint,
            requests,
            task,
        }
    }
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn held_server() -> (
    Server,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/backend-api/codex/responses",
        listener.local_addr().unwrap()
    );
    let requests = Arc::new(Mutex::new(Vec::new()));
    let capture = requests.clone();
    let seen = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let closed = Arc::new(tokio::sync::Notify::new());
    let (server_seen, server_release, server_closed) =
        (seen.clone(), release.clone(), closed.clone());
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            let n = stream.read(&mut bytes).await.unwrap();
            assert!(n > 0);
            request.extend_from_slice(&bytes[..n]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        capture
            .lock()
            .unwrap()
            .push(String::from_utf8(request).unwrap());
        server_seen.notify_one();
        let mut bytes = [0; 1];
        tokio::select! {
            _ = server_release.notified() => {
                let reply = format!("HTTP/1.1 200 Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{FUTURE}", FUTURE.len());
                let _ = stream.write_all(reply.as_bytes()).await;
            }
            result = stream.read(&mut bytes) => {
                assert_eq!(result.unwrap(), 0);
                server_closed.notify_one();
            }
        }
    });
    (
        Server {
            endpoint,
            requests,
            task,
        },
        seen,
        release,
        closed,
    )
}

fn login(path: &std::path::Path, account: &str, token: &str) {
    std::fs::write(
        path,
        serde_json::to_vec(&serde_json::json!({
            "auth_mode":"chatgpt", "tokens":{"access_token":token,"account_id":account}
        }))
        .unwrap(),
    )
    .unwrap();
}
async fn setup(replies: Vec<(u16, String, String)>) -> (tempfile::TempDir, Server, Codex) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    let server = Server::new(replies).await;
    let codex = Codex::new()
        .with_auth_path(path)
        .with_endpoint(&server.endpoint);
    (dir, server, codex)
}
fn reply(status: u16, body: &str) -> (u16, String, String) {
    (status, String::new(), body.into())
}
fn checked(report: &QuotaReport) -> &QuotaSnapshot {
    assert_report_contract(report);
    assert_eq!(report.status, QuotaStatus::Ready);
    report.snapshot.as_ref().unwrap()
}

#[tokio::test]
async fn passive_read_is_independent_of_generation_transport_and_uses_no_reserve() {
    for (backend, transport) in [
        (ClientBackend::Native, TransportMode::Http),
        (ClientBackend::Upstream, TransportMode::Http),
        (ClientBackend::Upstream, TransportMode::Websocket),
    ] {
        let (_dir, server, codex) = setup(vec![reply(200, PUBLIC)]).await;
        let codex = codex.with_client_backend(backend).with_transport(transport);
        assert_eq!(server.count(), 0);
        let report = codex.quota(QuotaRefresh::IfStale).await;
        let snapshot = checked(&report);
        assert_eq!(snapshot.meters.len(), 5);
        assert_eq!(
            snapshot
                .meters
                .iter()
                .map(|m| m.id.as_deref())
                .collect::<Vec<_>>(),
            vec![
                Some("codex:status"),
                Some("codex:primary"),
                Some("codex:secondary"),
                Some("codex_other:status"),
                Some("codex_other:primary")
            ]
        );
        assert_eq!(snapshot.meters[1].measure, QuotaMeasure::UsedFraction(0.42));
        assert_eq!(snapshot.meters[2].measure, QuotaMeasure::UsedFraction(0.05));
        assert_eq!(snapshot.meters[4].measure, QuotaMeasure::UsedFraction(0.88));
        assert_eq!(snapshot.meters[1].duration, Some(Duration::from_secs(3600)));
        assert_eq!(
            snapshot.meters[2].duration,
            Some(Duration::from_secs(86400))
        );
        assert_eq!(snapshot.meters[4].duration, Some(Duration::from_secs(1800)));
        assert_eq!(
            snapshot.meters[1].resets_at,
            Some(std::time::UNIX_EPOCH + Duration::from_secs(1735689720))
        );
        assert!(
            snapshot
                .meters
                .iter()
                .all(|m| m.applicability == QuotaApplicability::Unspecified)
        );
        assert_eq!(snapshot.meters[0].allowed, Some(true));
        for i in [1, 2, 4] {
            assert_eq!(snapshot.meters[i].allowed, None);
            assert_eq!(snapshot.meters[i].limit_reached, None);
        }
        assert_eq!(report.fresh_for, Some(Duration::ZERO)); // historical public resets
        for _ in 0..5 {
            assert_report_contract(&codex.quota(QuotaRefresh::Refresh).await);
        }
        assert_eq!(server.count(), 1);
        let requests = server.requests.lock().unwrap();
        let request = requests[0].to_ascii_lowercase();
        assert!(request.starts_with("get /backend-api/wham/usage http/1.1\r\n"));
        assert!(request.contains("authorization: bearer dummy-access-token\r\n"));
        assert!(request.contains("chatgpt-account-id: dummy-account\r\n"));
        assert!(request.contains("user-agent: bruh\r\n"));
        assert!(!request.contains("luna-reserve"));
        assert!(request.ends_with("\r\n\r\n"));
        assert!(!request.contains("content-length:"));
    }
}

#[tokio::test]
async fn routed_instances_read_native_usage_without_the_gateway_helper() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    let calls = dir.path().join("helper-calls");
    let server = Server::new(vec![reply(200, PUBLIC)]).await;
    let mut codex = Codex::from_settings(Settings {
        base_url: Some("https://gateway.example/llm/v1/providers/codex".into()),
        api_key_command: vec![
            "sh".into(),
            "-c".into(),
            "echo call >> \"$1\"; printf fixture-gateway-key".into(),
            "helper".into(),
            calls.to_str().unwrap().into(),
        ],
        extra_headers: [("x-gateway-key".into(), "{api_key}".into())].into(),
        auth_path: Some(path),
        ..Settings::default()
    })
    .unwrap();
    assert!(codex.routed);
    assert_eq!(codex.quota_endpoint, ENDPOINT);
    codex.quota_endpoint = server.endpoint.clone();
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 1);
    assert!(!calls.exists());
    let request = server.requests.lock().unwrap()[0].to_ascii_lowercase();
    assert!(request.starts_with("get /backend-api/wham/usage http/1.1\r\n"));
    assert!(request.contains("authorization: bearer dummy-access-token\r\n"));
    assert!(!request.contains("x-gateway-key"));
}

#[tokio::test]
async fn successful_hits_ttl_cooldown_failure_and_atomic_empty_replacement() {
    let (_dir, server, codex) = setup(vec![
        reply(200, FUTURE),
        reply(500, "PRIVATE_BACKEND_BODY"),
        reply(200, r#"{"rate_limit":null,"additional_rate_limits":[]}"#),
    ])
    .await;
    let first = codex.quota(QuotaRefresh::IfStale).await;
    let snapshot = checked(&first);
    assert_eq!(snapshot.meters[0].allowed, Some(false));
    assert_eq!(snapshot.meters[0].limit_reached, Some(true));
    assert_eq!(snapshot.meters[1].measure, QuotaMeasure::UsedFraction(1.0));
    assert_eq!(snapshot.meters[2].measure, QuotaMeasure::UsedFraction(0.05));
    assert_eq!(snapshot.meters[1].duration, Some(Duration::from_secs(61)));
    assert_eq!(snapshot.meters[2].duration, Some(Duration::from_secs(121)));
    assert_eq!(snapshot.meters[1].allowed, None);
    for _ in 0..5 {
        checked(&codex.quota(QuotaRefresh::IfStale).await);
    }
    assert_eq!(server.count(), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let failed = codex.quota(QuotaRefresh::Refresh).await;
    assert_report_contract(&failed);
    assert!(matches!(
        failed.status,
        QuotaStatus::Failed(QuotaError {
            kind: QuotaErrorKind::Transport,
            ..
        })
    ));
    assert_eq!(failed.snapshot, first.snapshot);
    assert_eq!(failed.fresh_for, Some(Duration::ZERO));
    assert!(!format!("{failed:?}").contains("PRIVATE_BACKEND_BODY"));
    for _ in 0..5 {
        assert_eq!(
            codex.quota(QuotaRefresh::IfStale).await.status,
            failed.status
        );
    }
    assert_eq!(server.count(), 2);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let empty = codex.quota(QuotaRefresh::Refresh).await;
    assert!(checked(&empty).meters.is_empty());
    assert_eq!(server.count(), 3);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 4);
}

#[tokio::test]
async fn auth_checks_precede_cache_hits_and_identity_changes_do_not_retain_data() {
    let (dir, server, codex) = setup(vec![reply(200, FUTURE)]).await;
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    let path = dir.path().join("auth.json");
    std::fs::remove_file(&path).unwrap();
    let lost = codex.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&lost);
    assert!(lost.snapshot.is_none());
    assert!(matches!(
        lost.status,
        QuotaStatus::Unavailable(QuotaError {
            kind: QuotaErrorKind::AuthenticationRequired,
            ..
        })
    ));
    assert_eq!(server.count(), 1);
    login(&path, "different-account", "dummy-access-token");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 2);
    login(&path, "different-account", "rotated-token");
    let changed = codex.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&changed);
    assert!(changed.snapshot.is_none());
    assert_eq!(server.count(), 2);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 3);
    std::fs::write(&path, r#"{"auth_mode":"apikey","tokens":{"account_id":"different-account","access_token":"rotated-token"}}"#).unwrap();
    let keymode = codex.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&keymode);
    assert!(keymode.snapshot.is_none());
    assert_eq!(server.count(), 3);
}

#[tokio::test]
async fn rate_limited_refresh_retains_last_observation_and_retry_advice() {
    let (_dir, server, codex) = setup(vec![
        reply(200, FUTURE),
        (
            429,
            "Retry-After: 30\r\n".into(),
            "PRIVATE_ACCOUNT_AND_TOKEN".into(),
        ),
        reply(200, FUTURE),
    ])
    .await;
    let first = codex.quota(QuotaRefresh::IfStale).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let limited = codex.quota(QuotaRefresh::Refresh).await;
    assert_report_contract(&limited);
    let QuotaStatus::Failed(failure) = &limited.status else {
        panic!("expected failure")
    };
    assert_eq!(failure.kind, QuotaErrorKind::RateLimited);
    assert!(failure.retry_at.is_some());
    assert_eq!(limited.snapshot, first.snapshot);
    for _ in 0..5 {
        assert_eq!(
            codex.quota(QuotaRefresh::Refresh).await.status,
            limited.status
        );
    }
    assert_eq!(server.count(), 2);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    checked(&codex.quota(QuotaRefresh::Refresh).await);
    assert_eq!(server.count(), 3);
    assert!(!format!("{limited:?}").contains("PRIVATE_ACCOUNT_AND_TOKEN"));
}

#[tokio::test]
async fn quota_only_auth_and_permission_errors_do_not_change_generation_readiness() {
    for status in [403, 401] {
        let (_dir, server, codex) = setup(vec![reply(status, "SECRET_BACKEND_BANNER")]).await;
        assert!(codex.ready().is_ok());
        let report = codex.quota(QuotaRefresh::IfStale).await;
        assert_report_contract(&report);
        assert!(report.snapshot.is_none());
        assert!(codex.ready().is_ok());
        assert!(codex.refused.lock().unwrap().is_none());
        assert!(!format!("{report:?}").contains("SECRET_BACKEND_BANNER"));
        assert_eq!(server.count(), 1);
    }
}

#[tokio::test]
async fn endpoint_allowlist_and_redirects_never_forward_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    for endpoint in [
        "https://api.openai.com/v1/responses",
        "https://evil.invalid/",
        "http://chatgpt.com/",
        "https://user@chatgpt.com/",
        "https://chatgpt.com:8443/",
    ] {
        let codex = Codex::new().with_auth_path(&path).with_endpoint(endpoint);
        let report = codex.quota(QuotaRefresh::IfStale).await;
        assert_report_contract(&report);
        assert!(report.snapshot.is_none());
    }
    let target = Server::new(vec![reply(200, FUTURE)]).await;
    let source = Server::new(vec![(
        302,
        format!("Location: {}\r\n", target.endpoint),
        String::new(),
    )])
    .await;
    let codex = Codex::new()
        .with_auth_path(&path)
        .with_endpoint(&source.endpoint);
    let report = codex.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&report);
    assert!(matches!(report.status, QuotaStatus::Failed(_)));
    assert_eq!(source.count(), 1);
    assert_eq!(target.count(), 0);
}

#[tokio::test]
async fn separate_instances_do_not_share_cache_and_existing_auth_refusal_clears_hits() {
    let (dir, server, first) = setup(vec![reply(200, FUTURE)]).await;
    let second = Codex::new()
        .with_auth_path(dir.path().join("auth.json"))
        .with_endpoint(&server.endpoint);
    checked(&first.quota(QuotaRefresh::IfStale).await);
    checked(&second.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 2);
    *first.refused.lock().unwrap() = Some(auth::fingerprint("dummy-access-token"));
    let refused = first.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&refused);
    assert!(refused.snapshot.is_none());
    assert!(matches!(
        refused.status,
        QuotaStatus::Unavailable(QuotaError {
            kind: QuotaErrorKind::AuthenticationRequired,
            ..
        })
    ));
    checked(&second.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 2);
}

#[tokio::test]
async fn concurrent_reads_share_transport_and_cancelling_one_keeps_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    let (server, seen, release, _closed) = held_server().await;
    let codex = Codex::new()
        .with_auth_path(&path)
        .with_endpoint(&server.endpoint);
    let mut first = Box::pin(codex.quota(QuotaRefresh::IfStale));
    tokio::select! { _ = seen.notified() => {}, _ = &mut first => panic!("source should be held") }
    let mut second = Box::pin(codex.quota(QuotaRefresh::Refresh));
    assert!(futures_util::poll!(&mut second).is_pending());
    assert_eq!(server.count(), 1);
    drop(first);
    release.notify_one();
    checked(&second.await);
    assert_eq!(server.count(), 1);
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn final_waiter_cancellation_drops_owned_http_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    let (server, seen, _release, closed) = held_server().await;
    let codex = Codex::new()
        .with_auth_path(&path)
        .with_endpoint(&server.endpoint);
    let mut read = Box::pin(codex.quota(QuotaRefresh::IfStale));
    tokio::select! { _ = seen.notified() => {}, _ = &mut read => panic!("source should be held") }
    drop(read);
    tokio::time::timeout(Duration::from_secs(1), closed.notified())
        .await
        .unwrap();
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn late_completion_from_changed_account_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    let (server, seen, release, _closed) = held_server().await;
    let codex = Codex::new()
        .with_auth_path(&path)
        .with_endpoint(&server.endpoint);
    let mut read = Box::pin(codex.quota(QuotaRefresh::IfStale));
    tokio::select! { _ = seen.notified() => {}, _ = &mut read => panic!("source should be held") }
    login(&path, "new-account", "new-token");
    release.notify_one();
    let report = read.await;
    assert_report_contract(&report);
    assert!(report.snapshot.is_none());
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn held_http_deadline_is_bounded_and_drops_transport_without_retry_loop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    login(&path, "dummy-account", "dummy-access-token");
    let (server, seen, _release, closed) = held_server().await;
    let codex = Codex::new()
        .with_auth_path(&path)
        .with_endpoint(&server.endpoint);
    let mut read = Box::pin(codex.quota(QuotaRefresh::IfStale));
    tokio::select! { _ = seen.notified() => {}, _ = &mut read => panic!("source should be held") }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    let report = read.await;
    tokio::time::resume();
    assert_report_contract(&report);
    assert!(matches!(
        report.status,
        QuotaStatus::Unavailable(QuotaError {
            kind: QuotaErrorKind::Timeout,
            ..
        }) | QuotaStatus::Failed(QuotaError {
            kind: QuotaErrorKind::Timeout,
            ..
        })
    ));
    tokio::time::timeout(Duration::from_secs(1), closed.notified())
        .await
        .unwrap();
    assert_eq!(server.count(), 1);
    for _ in 0..5 {
        assert_report_contract(&codex.quota(QuotaRefresh::Refresh).await);
    }
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn invalid_response_is_atomic_and_safe_but_auth_mismatch_clears_last_good() {
    for failure in [
        r#"{"rate_limit":false}"#.to_string(),
        "PRIVATE_TRUNCATED_BODY".to_string(),
        " ".repeat(1024 * 1024 + 1),
    ] {
        let (_dir, server, codex) = setup(vec![reply(200, FUTURE), reply(200, &failure)]).await;
        let first = codex.quota(QuotaRefresh::IfStale).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        let report = codex.quota(QuotaRefresh::Refresh).await;
        assert_report_contract(&report);
        assert!(matches!(
            report.status,
            QuotaStatus::Failed(QuotaError {
                kind: QuotaErrorKind::InvalidResponse,
                ..
            })
        ));
        assert_eq!(report.snapshot, first.snapshot);
        assert!(!format!("{report:?}").contains("PRIVATE_TRUNCATED_BODY"));
        for _ in 0..5 {
            assert_report_contract(&codex.quota(QuotaRefresh::Refresh).await);
        }
        assert_eq!(server.count(), 2);
    }
    let (_dir, server, codex) = setup(vec![
        reply(200, FUTURE),
        reply(
            200,
            r#"{"account_id":"PRIVATE_WRONG_ACCOUNT","rate_limit":{}}"#,
        ),
    ])
    .await;
    checked(&codex.quota(QuotaRefresh::IfStale).await);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    let report = codex.quota(QuotaRefresh::Refresh).await;
    assert_report_contract(&report);
    assert!(report.snapshot.is_none());
    assert!(codex.ready().is_ok());
    assert!(!format!("{report:?}").contains("PRIVATE_WRONG_ACCOUNT"));
    assert_eq!(server.count(), 2);
}

#[tokio::test]
async fn observed_and_public_fixtures_preserve_exact_facts_and_unknown_membership() {
    let (_dir, server, codex) = setup(vec![reply(200, OBSERVED)]).await;
    let report = codex.quota(QuotaRefresh::IfStale).await;
    let observed = &checked(&report).meters;
    assert_eq!(server.count(), 1);
    assert_eq!(observed.len(), 2);
    assert_eq!(observed[0].measure, QuotaMeasure::Unknown);
    assert_eq!(observed[0].allowed, Some(true));
    assert_eq!(observed[0].limit_reached, Some(false));
    assert_eq!(observed[1].measure, QuotaMeasure::UsedFraction(0.94));
    assert_eq!(observed[1].duration, Some(Duration::from_secs(604800)));
    assert_eq!(
        observed[1].resets_at,
        Some(std::time::UNIX_EPOCH + Duration::from_secs(1792479187))
    );
    assert_eq!(observed[1].allowed, None);
    assert!(
        observed
            .iter()
            .all(|meter| meter.applicability == QuotaApplicability::Unspecified)
    );
}

#[test]
fn malformed_facts_do_not_erase_valid_facts_or_invent_credit_unlimited() {
    let body = serde_json::json!({"credits":{"unlimited":true},"rate_limit":{
        "allowed":"bad","limit_reached":false,
        "primary_window":{"used_percent":101,"limit_window_seconds":-1,"reset_at":"bad"},
        "secondary_window":{"used_percent":12.5,"limit_window_seconds":73,"reset_at":0}},
        "additional_rate_limits":[{"metered_feature":"gpt-looking-feature", "limit_name":"<script>\u{1b}\n", "normal_model_slug":"gpt-5.6-sol", "rate_limit":{"allowed":true,"primary_window":{"used_percent":null}}}]});
    let meters = quota::parse(&serde_json::to_vec(&body).unwrap(), "dummy-account").unwrap();
    assert_eq!(meters.len(), 5);
    assert_eq!(meters[0].allowed, None);
    assert_eq!(meters[0].limit_reached, Some(false));
    assert_eq!(meters[1].measure, QuotaMeasure::Unknown);
    assert_eq!(meters[1].duration, None);
    assert_eq!(meters[1].resets_at, None);
    assert_eq!(meters[2].measure, QuotaMeasure::UsedFraction(0.125));
    assert_eq!(meters[2].duration, Some(Duration::from_secs(73)));
    assert_eq!(meters[2].resets_at, Some(std::time::UNIX_EPOCH));
    assert_eq!(meters[3].source_label.as_deref(), Some("<script>\u{1b}\n"));
    assert!(
        meters
            .iter()
            .all(|meter| meter.applicability == QuotaApplicability::Unspecified)
    );
    assert!(
        meters
            .iter()
            .all(|meter| meter.measure != QuotaMeasure::Unlimited)
    );
}

#[test]
fn permission_fraction_and_labels_remain_independent_without_fabricated_ids() {
    let body = serde_json::json!({"rate_limit":{"allowed":true,"limit_reached":false,"primary_window":{"used_percent":100}},
    "additional_rate_limits":[
        {"metered_feature":"pool-a", "limit_name":"duplicate", "rate_limit":{"allowed":false,"limit_reached":true,"primary_window":{"used_percent":0}}},
        {"metered_feature":"pool-b", "limit_name":"duplicate", "rate_limit":{"secondary_window":{"used_percent":0}}},
        {"rate_limit":{"allowed":false,"limit_reached":false}}
    ]});
    let meters = quota::parse(&serde_json::to_vec(&body).unwrap(), "dummy-account").unwrap();
    assert_eq!(meters.len(), 7);
    assert_eq!(meters[0].allowed, Some(true));
    assert_eq!(meters[1].measure, QuotaMeasure::UsedFraction(1.0));
    assert_eq!(meters[1].allowed, None);
    assert_eq!(meters[2].allowed, Some(false));
    assert_eq!(meters[2].limit_reached, Some(true));
    assert_eq!(meters[3].measure, QuotaMeasure::UsedFraction(0.0));
    assert_eq!(meters[3].allowed, None);
    assert_eq!(meters[3].id.as_deref(), Some("pool-a:primary"));
    assert_eq!(meters[5].id.as_deref(), Some("pool-b:secondary"));
    assert_eq!(meters[3].source_label, meters[5].source_label);
    assert_eq!(meters[6].id, None);
    assert_eq!(meters[6].source_label, None);
    assert_eq!(meters[6].allowed, Some(false));
    assert_eq!(meters[6].limit_reached, Some(false));
    for meter in meters {
        meter.validate().unwrap();
        assert_eq!(meter.applicability, QuotaApplicability::Unspecified);
    }
}

#[test]
fn malformed_inventory_and_bounds_fail_atomically_but_empty_and_missing_differ() {
    for body in [
        r#"{}"#,
        r#"{"rate_limit":null,"additional_rate_limits":null}"#,
    ] {
        assert_eq!(
            quota::parse(body.as_bytes(), "dummy-account")
                .unwrap_err()
                .kind,
            QuotaErrorKind::NoData
        );
    }
    assert!(
        quota::parse(br#"{"additional_rate_limits":[]}"#, "dummy-account")
            .unwrap()
            .is_empty()
    );
    for body in [
        r#"[]"#,
        r#"{"rate_limit":false}"#,
        r#"{"rate_limit":{"primary_window":[]}}"#,
        r#"{"additional_rate_limits":[null]}"#,
        r#"{"rate_limit":{},"additional_rate_limits":[{"metered_feature":"codex"}]}"#,
    ] {
        assert_eq!(
            quota::parse(body.as_bytes(), "dummy-account")
                .unwrap_err()
                .kind,
            QuotaErrorKind::InvalidResponse
        );
    }
    let body = serde_json::json!({"additional_rate_limits":[{"limit_name":"x".repeat(MAX_TEXT_BYTES + 1)}]});
    assert_eq!(
        quota::parse(&serde_json::to_vec(&body).unwrap(), "dummy-account")
            .unwrap_err()
            .kind,
        QuotaErrorKind::InvalidResponse
    );
    let body =
        serde_json::json!({"additional_rate_limits":vec![serde_json::json!({});MAX_METERS + 1]});
    assert_eq!(
        quota::parse(&serde_json::to_vec(&body).unwrap(), "dummy-account")
            .unwrap_err()
            .kind,
        QuotaErrorKind::InvalidResponse
    );
    assert_eq!(
        quota::parse(&vec![b' '; 1024 * 1024 + 1], "dummy-account")
            .unwrap_err()
            .kind,
        QuotaErrorKind::InvalidResponse
    );
    assert_eq!(
        quota::parse(
            br#"{"account_id":"another-account","rate_limit":{}}"#,
            "dummy-account"
        )
        .unwrap_err()
        .kind,
        QuotaErrorKind::AuthenticationRequired
    );
}
