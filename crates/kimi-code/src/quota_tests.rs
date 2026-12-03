//! Offline quota conformance: synthetic payloads and loopback HTTP only.
use super::*;
use bruh_core::provider::quota::*;
use bruh_core::provider::quota_test_support::assert_report_contract;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SOURCE: &str = r#"{"usage":{"limit":"100","remaining":"100","resetTime":"2099-01-01T00:00:00Z"},"limits":[{"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"},"detail":{"limit":"100","used":"1","remaining":"99","resetTime":"2099-01-01T00:00:00Z"}}],"usages":{"limit_5h":{"used_ratio":0.125,"reset_time":"2099-01-01T00:00:00Z"},"limit_7d":{"used_ratio":0.375,"reset_time":"2099-01-02T00:00:00Z"}}}"#;

#[test]
fn precise_inventory_is_authoritative_not_rounded_legacy() {
    let meters = quota::parse(SOURCE.as_bytes()).unwrap();
    assert_eq!(meters.len(), 2);
    for (id, ratio, seconds) in [("limit_5h", 0.125, 18000), ("limit_7d", 0.375, 604800)] {
        let meter = meters.iter().find(|m| m.id.as_deref() == Some(id)).unwrap();
        assert_eq!(meter.source_window_label.as_deref(), Some(id));
        assert_eq!(meter.measure, QuotaMeasure::UsedFraction(ratio));
        assert_eq!(meter.duration, Some(Duration::from_secs(seconds)));
        assert_eq!(meter.applicability, QuotaApplicability::Unspecified);
        assert!(meter.resets_at.is_some());
    }
    assert_eq!(
        quota::parse(br#"{"usages":{},"usage":{"limit":100,"used":10}}"#),
        Ok(vec![])
    );
    assert_eq!(
        quota::parse(br#"{"usages":[],"usage":{"limit":100,"used":10}}"#),
        Err(QuotaErrorKind::InvalidResponse)
    );
}

#[test]
fn generic_windows_do_not_invent_model_or_duration_mapping() {
    let meters = quota::parse(br#"{"usages":{"model-future":{"used_ratio":0.25}}}"#).unwrap();
    assert_eq!(meters[0].id.as_deref(), Some("model-future"));
    assert_eq!(
        meters[0].source_window_label.as_deref(),
        Some("model-future")
    );
    assert_eq!(meters[0].duration, None);
    assert_eq!(meters[0].applicability, QuotaApplicability::Unspecified);
}

#[test]
fn malformed_measurements_are_unknown_but_bad_resets_reject_inventory() {
    for value in ["null", "-0.1", "1.1", "\"bad\"", "{}", "true"] {
        let source = format!(r#"{{"usages":{{"limit_5h":{{"used_ratio":{value}}}}}}}"#);
        assert_eq!(
            quota::parse(source.as_bytes()).unwrap()[0].measure,
            QuotaMeasure::Unknown
        );
    }
    assert_eq!(
        quota::parse(br#"{"usages":{"limit_5h":{}}}"#).unwrap()[0].measure,
        QuotaMeasure::Unknown
    );
    for source in [
        r#"{"usages":{"limit_5h":{"reset_time":"not-a-date"}}}"#,
        r#"{"usages":{"limit_5h":null}}"#,
        r#"{"usages":{"limit_5h":42}}"#,
        "not json",
    ] {
        assert_eq!(
            quota::parse(source.as_bytes()),
            Err(QuotaErrorKind::InvalidResponse),
            "{source}"
        );
    }
}

#[test]
fn legacy_numeric_strings_used_precedence_and_explicit_units() {
    let source = br#"{"usages":null,"usage":{"limit":"100","remaining":"75"},"limits":[{"window":{"duration":"300","timeUnit":"TIME_UNIT_MINUTE"},"detail":{"limit":"100","used":"10","remaining":"99"}},{"window":{"duration":7,"timeUnit":"TIME_UNIT_DAY"},"limit":80,"remaining":40},{"window":{"duration":3,"timeUnit":"TIME_UNIT_FORTNIGHT"},"limit":10,"used":1}]}"#;
    let meters = quota::parse(source).unwrap();
    assert_eq!(meters.len(), 4);
    let usage = meters
        .iter()
        .find(|m| m.id.as_deref() == Some("usage"))
        .unwrap();
    assert_eq!(usage.duration, None);
    assert_eq!(usage.measure, QuotaMeasure::UsedFraction(0.25));
    assert!(
        meters
            .iter()
            .any(|m| m.duration == Some(Duration::from_secs(18000))
                && m.measure == QuotaMeasure::UsedFraction(0.1))
    );
    assert!(
        meters
            .iter()
            .any(|m| m.duration == Some(Duration::from_secs(604800))
                && m.measure == QuotaMeasure::UsedFraction(0.5))
    );
    assert!(
        meters
            .iter()
            .any(|m| m.duration.is_none() && m.measure == QuotaMeasure::UsedFraction(0.1))
    );
}

#[test]
fn absent_inventory_and_projection_bounds() {
    for source in ["{}", "null", r#"{"usages":null}"#, r#"{"unrelated":true}"#] {
        assert_eq!(quota::parse(source.as_bytes()), Err(QuotaErrorKind::NoData));
    }
    for source in [r#"{"usage":[]}"#, r#"{"limits":{}}"#] {
        assert_eq!(
            quota::parse(source.as_bytes()),
            Err(QuotaErrorKind::InvalidResponse)
        );
    }
    assert_eq!(
        quota::parse(&vec![b' '; 1024 * 1024 + 1]),
        Err(QuotaErrorKind::InvalidResponse)
    );
    let rows = (0..257)
        .map(|i| format!(r#""window_{i}":{{"used_ratio":0.1}}"#))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(
        quota::parse(format!(r#"{{"usages":{{{rows}}}}}"#).as_bytes()),
        Err(QuotaErrorKind::InvalidResponse)
    );
    let label = "x".repeat(4097);
    assert_eq!(
        quota::parse(format!(r#"{{"usages":{{"{label}":{{}}}}}}"#).as_bytes()),
        Err(QuotaErrorKind::InvalidResponse)
    );
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Server {
    async fn new(replies: Vec<(u16, &'static str, &'static str)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/coding/v1", listener.local_addr().unwrap());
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
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                capture
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(request).unwrap());
                let (status, headers, body) = replies[count.min(replies.len() - 1)];
                count += 1;
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    fn provider(&self) -> KimiCode {
        KimiCode::new()
            .with_base_url(&self.url)
            .with_api_key("synthetic-test-key")
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn passive_request_is_bearer_authenticated_and_cached_without_affecting_readiness() {
    let server = Server::new(vec![(200, "", SOURCE)]).await;
    let provider = server.provider();
    assert!(provider.ready().is_ok());
    assert_eq!(server.count(), 0);
    for refresh in [
        QuotaRefresh::IfStale,
        QuotaRefresh::IfStale,
        QuotaRefresh::Refresh,
    ] {
        let report = provider.quota(refresh).await;
        assert_report_contract(&report);
        assert_eq!(report.status, QuotaStatus::Ready);
        assert_eq!(report.snapshot.unwrap().meters.len(), 2);
    }
    assert_eq!(server.count(), 1);
    let request = server.requests.lock().unwrap()[0].to_ascii_lowercase();
    assert!(request.starts_with("get /coding/v1/usages http/1.1\r\n"));
    assert!(request.contains("authorization: bearer synthetic-test-key\r\n"));
    assert!(provider.ready().is_ok());
}

#[tokio::test]
async fn http_errors_are_classified_and_redacted() {
    for (status, kind, unavailable) in [
        (401, QuotaErrorKind::AuthenticationRequired, true),
        (403, QuotaErrorKind::PermissionDenied, true),
        (404, QuotaErrorKind::NoData, true),
        (429, QuotaErrorKind::RateLimited, false),
        (503, QuotaErrorKind::Transport, false),
    ] {
        let server = Server::new(vec![(
            status,
            "Retry-After: 999999999\r\n",
            "secret-body https://secret.invalid synthetic-test-key",
        )])
        .await;
        let provider = server.provider();
        let report = provider.quota(QuotaRefresh::IfStale).await;
        assert_report_contract(&report);
        let error = match &report.status {
            QuotaStatus::Unavailable(error) => {
                assert!(unavailable);
                error
            }
            QuotaStatus::Failed(error) => {
                assert!(!unavailable);
                error
            }
            other => panic!("unexpected status {other:?}"),
        };
        assert_eq!(error.kind, kind);
        assert!(report.snapshot.is_none());
        let debug = format!("{report:?}");
        assert!(!debug.contains("secret-body"));
        assert!(!debug.contains("secret.invalid"));
        assert!(!debug.contains("synthetic-test-key"));
        assert!(provider.ready().is_ok());
    }
}

async fn elapse_cache_interval() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn stale_failure_retains_snapshot_then_auth_loss_clears_it() {
    let server = Server::new(vec![
        (200, "", SOURCE),
        (503, "", "private upstream failure"),
        (401, "", "private auth failure"),
    ])
    .await;
    let provider = server.provider();
    let first = provider.quota(QuotaRefresh::IfStale).await;
    assert_eq!(first.status, QuotaStatus::Ready);
    elapse_cache_interval().await;
    let stale = provider.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&stale);
    assert!(matches!(
        stale.status,
        QuotaStatus::Failed(QuotaError {
            kind: QuotaErrorKind::Transport,
            ..
        })
    ));
    assert_eq!(stale.snapshot, first.snapshot);
    assert_eq!(stale.fresh_for, Some(Duration::ZERO));
    elapse_cache_interval().await;
    let lost = provider.quota(QuotaRefresh::Refresh).await;
    assert_report_contract(&lost);
    assert!(matches!(
        lost.status,
        QuotaStatus::Unavailable(QuotaError {
            kind: QuotaErrorKind::AuthenticationRequired,
            ..
        })
    ));
    assert!(lost.snapshot.is_none());
    assert_eq!(server.count(), 3);
}

#[tokio::test]
async fn same_key_preserves_cache_but_key_or_endpoint_change_invalidates_it() {
    let server = Server::new(vec![(200, "", SOURCE)]).await;
    let provider = server.provider();
    assert_eq!(
        provider.quota(QuotaRefresh::IfStale).await.status,
        QuotaStatus::Ready
    );
    let provider = provider.with_api_key("synthetic-test-key");
    assert_eq!(
        provider.quota(QuotaRefresh::IfStale).await.status,
        QuotaStatus::Ready
    );
    assert_eq!(server.count(), 1);
    let provider = provider.with_api_key("other-synthetic-key");
    let invalidated = provider.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&invalidated);
    assert!(invalidated.snapshot.is_none());
    assert_eq!(server.count(), 1); // identity changes do not bypass attempt spacing
    elapse_cache_interval().await;
    assert_eq!(
        provider.quota(QuotaRefresh::IfStale).await.status,
        QuotaStatus::Ready
    );
    assert_eq!(server.count(), 2);
    let other = Server::new(vec![(200, "", SOURCE)]).await;
    let provider = provider.with_base_url(&other.url);
    let invalidated = provider.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&invalidated);
    assert!(invalidated.snapshot.is_none());
    assert_eq!(other.count(), 0);
    elapse_cache_interval().await;
    assert_eq!(
        provider.quota(QuotaRefresh::IfStale).await.status,
        QuotaStatus::Ready
    );
    assert_eq!(other.count(), 1);
    assert!(other.requests.lock().unwrap()[0].contains("other-synthetic-key"));
}

#[tokio::test]
async fn rate_limit_advice_is_capped_and_blocks_immediate_retries() {
    let server = Server::new(vec![(
        429,
        "Retry-After: 999999999\r\n",
        "private rate limit",
    )])
    .await;
    let provider = server.provider();
    let before = std::time::SystemTime::now();
    let first = provider.quota(QuotaRefresh::Refresh).await;
    assert_report_contract(&first);
    let QuotaStatus::Failed(error) = &first.status else {
        panic!("{first:?}")
    };
    assert_eq!(error.kind, QuotaErrorKind::RateLimited);
    let retry = error.retry_at.expect("bounded Retry-After advice");
    assert!(retry >= before);
    assert!(retry.duration_since(before).unwrap() <= Duration::from_secs(301));
    let again = provider.quota(QuotaRefresh::Refresh).await;
    assert_report_contract(&again);
    assert_eq!(again.status, first.status);
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn missing_configured_key_is_unavailable_without_io() {
    let server = Server::new(vec![(200, "", SOURCE)]).await;
    let mut provider = server.provider();
    provider.api_key = None;
    assert!(provider.ready().is_err());
    let report = provider.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&report);
    assert!(matches!(
        report.status,
        QuotaStatus::Unavailable(QuotaError {
            kind: QuotaErrorKind::AuthenticationRequired,
            ..
        })
    ));
    assert_eq!(server.count(), 0);
    assert!(provider.ready().is_err());
}

#[tokio::test]
async fn oversized_http_body_is_invalid_response() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).await.unwrap();
        let body = vec![b' '; 1024 * 1024 + 1];
        let headers = format!(
            "HTTP/1.1 200 Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(headers.as_bytes()).await;
        let _ = stream.write_all(&body).await;
    });
    let provider = KimiCode::new()
        .with_base_url(url)
        .with_api_key("synthetic-test-key");
    let report = provider.quota(QuotaRefresh::IfStale).await;
    assert_report_contract(&report);
    assert!(matches!(
        report.status,
        QuotaStatus::Failed(QuotaError {
            kind: QuotaErrorKind::InvalidResponse,
            ..
        })
    ));
    assert!(report.snapshot.is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn concurrent_readers_share_held_body_and_last_waiter_cancels_transport() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            let n = stream.read(&mut bytes).await.unwrap();
            assert!(n > 0);
            request.extend_from_slice(&bytes[..n]);
            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        // Hold a successful response mid-body, not merely before headers.
        stream
            .write_all(
                b"HTTP/1.1 200 Fixture\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n{",
            )
            .await
            .unwrap();
        seen_tx.send(()).unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
        closed_tx.send(()).unwrap();
        // A second admitted reader must have joined the original flight.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    });
    let provider = Arc::new(
        KimiCode::new()
            .with_base_url(url)
            .with_api_key("synthetic-test-key"),
    );
    let first_provider = provider.clone();
    let first = tokio::spawn(async move { first_provider.quota(QuotaRefresh::Refresh).await });
    seen_rx.await.unwrap();
    let second_provider = provider.clone();
    let second = tokio::spawn(async move { second_provider.quota(QuotaRefresh::Refresh).await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    // The surviving waiter keeps the shared HTTP body alive.
    let mut closed_rx = closed_rx;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut closed_rx)
            .await
            .is_err()
    );
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), closed_rx)
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
}
