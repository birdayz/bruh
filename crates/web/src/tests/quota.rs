//! Offline RPC consumer contracts. All quota inputs are typed facts, not source JSON.
use super::*;
use crate::proto::bruh::web::v1 as pb;
use bruh_core::provider::quota as q;
use bruh_core::provider::quota_test_support::{
    ScriptedQuotaProvider, assert_report_contract, report_scenarios,
};
use std::time::{Duration, UNIX_EPOCH};

struct QuotaFactory {
    provider: Arc<dyn Provider>,
    creates: Arc<AtomicUsize>,
}
#[async_trait]
impl Factory for QuotaFactory {
    async fn create(&self, _: std::path::PathBuf) -> Result<SessionAgent> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("quota must not create a conversation")
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        anyhow::ensure!(
            id.is_none_or(|id| *id == self.provider.id()),
            "private factory error must not cross wire"
        );
        Ok(self.provider.clone())
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        vec![ProviderChoice {
            id: self.provider.id(),
            available: true,
        }]
    }
}

fn quota_server(provider: Arc<dyn Provider>) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    let dir = tempfile::tempdir().unwrap();
    let creates = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(
        Arc::new(QuotaFactory {
            provider,
            creates: creates.clone(),
        }),
        store,
        options,
    );
    (dir, server, creates)
}

struct TypedQuota {
    report: q::QuotaReport,
    calls: AtomicUsize,
    refresh: AtomicUsize,
}
#[async_trait]
impl Provider for TypedQuota {
    fn name(&self) -> &str {
        "quota-test"
    }
    fn default_model(&self) -> &str {
        "quota-test-model"
    }
    fn ready(&self) -> Result<()> {
        anyhow::bail!("quota must not check inference readiness")
    }
    async fn quota(&self, refresh: q::QuotaRefresh) -> q::QuotaReport {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if refresh == q::QuotaRefresh::Refresh {
            self.refresh.fetch_add(1, Ordering::SeqCst);
        }
        self.report.clone()
    }
    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        panic!("quota must not generate")
    }
}
fn provider(report: q::QuotaReport) -> Arc<TypedQuota> {
    Arc::new(TypedQuota {
        report,
        calls: AtomicUsize::new(0),
        refresh: AtomicUsize::new(0),
    })
}
fn snapshot(meters: Vec<q::QuotaMeter>) -> q::QuotaSnapshot {
    q::QuotaSnapshot {
        observed_at: UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
        meters,
    }
}

#[tokio::test]
async fn quota_is_authenticated_on_demand_and_uses_the_registered_instance() {
    let source = provider(q::QuotaReport::unsupported());
    let (_dir, server, creates) = quota_server(source.clone());
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    ok(&server, "ListProviders", json!({})).await;
    ok(&server, "GetAccount", json!({})).await;
    assert_eq!(
        rpc(&server, "GetModelInfo", json!({})).await.unwrap_err(),
        "invalid_argument"
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    let mut req = request("POST", &format!("{SERVICE}/GetProviderQuota"));
    req.headers_mut().remove("cookie");
    req.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    *req.body_mut() = Body::from("{}");
    assert!(!call(&server, req).await.status().is_success());
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    for input in [
        json!({"provider":{"type":"missing","name":"default"}}),
        json!({"provider":{}}),
        json!({"provider":{"type":"quota-test"}}),
        json!({"provider":{"name":"default"}}),
        json!({"provider":"quota-test"}),
        json!({"provider":"quota-test/default"}),
    ] {
        assert_eq!(
            rpc(&server, "GetProviderQuota", input).await.unwrap_err(),
            "invalid_argument"
        );
    }
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        ok(&server, "GetProviderQuota", json!({})).await,
        json!({"report":{"status":"QUOTA_STATUS_UNSUPPORTED"}})
    );
    ok(
        &server,
        "GetProviderQuota",
        json!({"provider":{"type":"quota-test","name":"default"},"refresh":true}),
    )
    .await;
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    assert_eq!(source.refresh.load(Ordering::SeqCst), 1);
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    server.close().await;
}

struct InstanceQuotaFactory(bruh_core::provider::Providers);
#[async_trait]
impl Factory for InstanceQuotaFactory {
    async fn create(&self, _: std::path::PathBuf) -> Result<SessionAgent> {
        anyhow::bail!("quota must not create a conversation")
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        let default = ProviderId::new("quota-test", "personal");
        self.0
            .get(id.unwrap_or(&default))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown provider"))
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        self.0
            .names()
            .into_iter()
            .map(|id| ProviderChoice {
                id: id.clone(),
                available: true,
            })
            .collect()
    }
}

#[tokio::test]
async fn quota_routes_same_type_instances_to_their_authoritative_arcs_without_fallback() {
    let personal = provider(q::QuotaReport::unsupported());
    let work = provider(q::QuotaReport::unavailable(q::QuotaError::new(
        q::QuotaErrorKind::NoData,
    )));
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(Arc::new(bruh_core::provider::Instance::new(
        "personal".into(),
        personal.clone(),
    )));
    providers.register(Arc::new(bruh_core::provider::Instance::new(
        "work".into(),
        work.clone(),
    )));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(Arc::new(InstanceQuotaFactory(providers)), store, options);
    let identity = |name| json!({"type":"quota-test","name":name});
    assert_eq!(
        ok(&server, "ListProviders", json!({})).await["providers"],
        json!([
            {"id":identity("personal"),"available":true,"defaultModel":"quota-test-model"},
            {"id":identity("work"),"available":true,"defaultModel":"quota-test-model"}
        ])
    );
    assert_eq!(
        ok(
            &server,
            "GetProviderQuota",
            json!({"provider":identity("personal")})
        )
        .await["report"]["status"],
        "QUOTA_STATUS_UNSUPPORTED"
    );
    assert_eq!(personal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(work.calls.load(Ordering::SeqCst), 0);
    for refresh in [false, true] {
        assert_eq!(
            ok(
                &server,
                "GetProviderQuota",
                json!({"provider":identity("work"),"refresh":refresh})
            )
            .await["report"]["status"],
            "QUOTA_STATUS_UNAVAILABLE"
        );
    }
    assert_eq!(personal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(work.calls.load(Ordering::SeqCst), 2);
    assert_eq!(work.refresh.load(Ordering::SeqCst), 1);
    assert_eq!(
        rpc(
            &server,
            "GetProviderQuota",
            json!({"provider":identity("default")})
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );
    assert_eq!(personal.calls.load(Ordering::SeqCst), 1);
    assert_eq!(work.calls.load(Ordering::SeqCst), 2);
    server.close().await;
}

#[tokio::test]
async fn quota_default_unsupported_needs_no_ready_auth_or_catalog() {
    let (_dir, server, _) = fixture(json!([]));
    for name in ["mock", "alternate", "unconfigured"] {
        assert_eq!(
            ok(
                &server,
                "GetProviderQuota",
                json!({"provider":{"type":name,"name":"default"}})
            )
            .await,
            json!({"report":{"status":"QUOTA_STATUS_UNSUPPORTED"}})
        );
    }
    server.close().await;
}

#[tokio::test]
async fn quota_wire_preserves_presence_exact_values_and_source_facts() {
    let mut meter = q::QuotaMeter::unknown();
    meter.source_label = Some("<img src=x onerror=alert(1)>\u{1b}[31m".into());
    meter.source_group_label = Some(String::new());
    meter.source_scope_labels = vec!["Shared".into(), "Shared".into()];
    meter.source_window_label = Some("arbitrary window".into());
    meter.applicability =
        q::QuotaApplicability::Models(vec!["exact-model".into(), "exact-alias".into()]);
    meter.duration = Some(Duration::new(37, 9));
    meter.resets_at = Some(UNIX_EPOCH - Duration::new(1, 1));
    meter.measure = q::QuotaMeasure::RemainingAmount {
        value: 9_007_199_254_740_993,
        unit: None,
    };
    meter.allowed = Some(false);
    meter.limit_reached = Some(false);
    meter.disabled = Some(true);
    meter.source_primary = Some(false);
    meter.source_severity = Some(q::QuotaSourceSeverity::Other("source-only".into()));
    let report = q::QuotaReport::ready(
        snapshot(vec![meter.clone()]),
        Duration::new(2, 4),
        Duration::new(3, 5),
    );
    assert_report_contract(&report);
    let (_dir, server, _) = quota_server(provider(report));
    let actual = ok(&server, "GetProviderQuota", json!({})).await;
    assert_eq!(
        actual,
        json!({"report":{
            "status":"QUOTA_STATUS_READY", "age":{"seconds":"2","nanos":4},"freshFor":{"seconds":"3","nanos":5},
            "snapshot":{"observedAt":"2023-11-14T22:13:20.123456789Z","meters":[{
                "sourceLabel":meter.source_label,"sourceGroupLabel":"", "sourceScopeLabels":["Shared","Shared"],
                "sourceWindowLabel":"arbitrary window","applicability":{"models":{"ids":["exact-model","exact-alias"]}},
                "duration":{"seconds":"37","nanos":9},"resetsAt":"1969-12-31T23:59:58.999999999Z",
                "measure":{"remainingAmount":{"value":"9007199254740993"}},"allowed":false,"limitReached":false,"disabled":true,"sourcePrimary":false,
                "sourceSeverity":{"other":"source-only"}
            }]}
        }})
    );
    // Rust protobuf binary and JSON preserve presence and exact amount, rather than Number.
    use buffa::Message;
    let decoded: pb::GetProviderQuotaResponse = serde_json::from_value(actual.clone()).unwrap();
    let binary = decoded.encode_to_vec();
    let roundtrip = pb::GetProviderQuotaResponse::decode(&mut &binary[..]).unwrap();
    assert_eq!(serde_json::to_value(roundtrip).unwrap(), actual);
    server.close().await;
}

#[tokio::test]
async fn quota_neutral_state_matrix_does_not_invent_measurements_or_freshness() {
    let mut unlimited = q::QuotaMeter::unknown();
    unlimited.measure = q::QuotaMeasure::Unlimited;
    unlimited.applicability = q::QuotaApplicability::AllModels;
    unlimited.source_severity = Some(q::QuotaSourceSeverity::Critical);
    let mut used = q::QuotaMeter::unknown();
    used.measure = q::QuotaMeasure::UsedFraction(1.25);
    used.allowed = Some(true);
    used.limit_reached = Some(false);
    let reports = [
        (
            q::QuotaReport::ready(snapshot(vec![]), Duration::ZERO, Duration::ZERO),
            "QUOTA_STATUS_READY",
            true,
            None,
        ),
        (
            q::QuotaReport::ready(
                snapshot(vec![q::QuotaMeter::unknown(), unlimited, used]),
                Duration::ZERO,
                Duration::ZERO,
            ),
            "QUOTA_STATUS_READY",
            true,
            None,
        ),
        (
            q::QuotaReport::unavailable(q::QuotaError::new(q::QuotaErrorKind::NoData)),
            "QUOTA_STATUS_UNAVAILABLE",
            false,
            Some("QUOTA_ERROR_KIND_NO_DATA"),
        ),
        (
            q::QuotaReport::failed(q::QuotaError::new(q::QuotaErrorKind::Timeout), None),
            "QUOTA_STATUS_FAILED",
            false,
            Some("QUOTA_ERROR_KIND_TIMEOUT"),
        ),
        (
            q::QuotaReport::failed(
                q::QuotaError {
                    kind: q::QuotaErrorKind::RateLimited,
                    detail: Some("safe detail".into()),
                    retry_at: Some(UNIX_EPOCH + Duration::new(1, 123)),
                },
                Some((snapshot(vec![]), Duration::from_secs(70))),
            ),
            "QUOTA_STATUS_FAILED",
            true,
            Some("QUOTA_ERROR_KIND_RATE_LIMITED"),
        ),
    ];
    for (report, status, has_snapshot, kind) in reports {
        assert_report_contract(&report);
        let (_dir, server, _) = quota_server(provider(report));
        let out = ok(&server, "GetProviderQuota", json!({})).await;
        assert_eq!(out["report"]["status"], status);
        assert_eq!(out["report"].get("snapshot").is_some(), has_snapshot);
        assert_eq!(out["report"].get("age").is_some(), has_snapshot);
        assert_eq!(out["report"].get("freshFor").is_some(), has_snapshot);
        if let Some(kind) = kind {
            assert_eq!(out["report"]["error"]["kind"], kind);
        }
        if status == "QUOTA_STATUS_FAILED" && has_snapshot {
            assert_eq!(out["report"]["freshFor"], json!({}));
            assert_eq!(
                out["report"]["error"]["retryAt"],
                "1970-01-01T00:00:01.000000123Z"
            );
        }
        server.close().await;
    }
}

#[tokio::test]
async fn quota_invalid_or_oversized_observations_fail_atomically_without_diagnostics() {
    let mut invalid = q::QuotaMeter::unknown();
    invalid.measure = q::QuotaMeasure::UsedFraction(f64::NAN);
    let mut huge = q::QuotaMeter::unknown();
    huge.source_scope_labels = vec!["x".repeat(q::MAX_TEXT_BYTES); q::MAX_SCOPE_LABELS];
    let reports = [
        q::QuotaReport {
            snapshot: None,
            status: q::QuotaStatus::Ready,
            age: None,
            fresh_for: None,
        },
        q::QuotaReport::ready(
            snapshot(vec![q::QuotaMeter::unknown(), invalid]),
            Duration::ZERO,
            Duration::ZERO,
        ),
        q::QuotaReport::ready(
            snapshot(vec![huge; q::MAX_METERS]),
            Duration::ZERO,
            Duration::ZERO,
        ),
        q::QuotaReport::failed(
            q::QuotaError {
                kind: q::QuotaErrorKind::Transport,
                detail: Some("secret".repeat(q::MAX_TEXT_BYTES)),
                retry_at: None,
            },
            None,
        ),
        q::QuotaReport::ready(
            q::QuotaSnapshot {
                observed_at: UNIX_EPOCH + Duration::from_secs(253_402_300_800),
                meters: vec![],
            },
            Duration::ZERO,
            Duration::ZERO,
        ),
    ];
    for report in reports {
        let (_dir, server, _) = quota_server(provider(report));
        assert_eq!(
            ok(&server, "GetProviderQuota", json!({})).await,
            json!({"report":{"status":"QUOTA_STATUS_FAILED","error":{"kind":"QUOTA_ERROR_KIND_INVALID_RESPONSE"}}})
        );
        server.close().await;
    }
}

#[tokio::test]
async fn quota_shared_typed_scenarios_reach_the_browser_without_hidden_fetches() {
    let source = Arc::new(ScriptedQuotaProvider::new());
    let scenarios = report_scenarios();
    for report in &scenarios {
        assert_report_contract(report);
        source.push(report.clone());
    }
    let (_dir, server, creates) = quota_server(source.clone());
    ok(&server, "ListProviders", json!({})).await;
    assert_eq!(source.call_count(), 0);
    for (index, report) in scenarios.into_iter().enumerate() {
        let out = ok(&server, "GetProviderQuota", json!({})).await;
        let expected_status = match report.status {
            q::QuotaStatus::Ready => "QUOTA_STATUS_READY",
            q::QuotaStatus::Unsupported => "QUOTA_STATUS_UNSUPPORTED",
            q::QuotaStatus::Unavailable(_) => "QUOTA_STATUS_UNAVAILABLE",
            q::QuotaStatus::Failed(_) => "QUOTA_STATUS_FAILED",
        };
        assert_eq!(out["report"]["status"], expected_status);
        assert_eq!(
            out["report"].get("snapshot").is_some(),
            report.snapshot.is_some()
        );
        assert_eq!(source.call_count(), index + 1);
    }
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    assert_eq!(source.active_count(), 0);
    server.close().await;
}

#[tokio::test]
async fn cancelling_the_rpc_drops_the_provider_quota_waiter() {
    let source = Arc::new(ScriptedQuotaProvider::new());
    let completion = source.push_held();
    let (_dir, server, _) = quota_server(source.clone());
    {
        let request = rpc(&server, "GetProviderQuota", json!({}));
        tokio::pin!(request);
        tokio::select! {
            biased;
            result = &mut request => panic!("held quota returned {result:?}"),
            _ = source.wait_for_calls(1) => {}
        }
        assert_eq!(source.active_count(), 1);
        // Leaving the scope drops router().oneshot; no work outlives HTTP.
    }
    assert_eq!(source.active_count(), 0);
    assert_eq!(source.drop_count(), 1);
    assert!(!completion.complete(q::QuotaReport::unsupported()));
    server.close().await;
}

/// Opt in after `npm ci`: keeps ordinary offline Rust tests independent of Node.
#[test]
#[ignore = "requires the web UI's installed Node/TypeScript toolchain"]
fn quota_rust_to_generated_typescript_schema_roundtrip() {
    use buffa::Message;
    use std::io::Write;
    let json = json!({"report":{
        "status":"QUOTA_STATUS_READY","age":{"seconds":"2","nanos":4},
        "snapshot":{"observedAt":"2023-11-14T22:13:20.123456789Z","meters":[{
            "sourceGroupLabel":"","sourceScopeLabels":["Shared","Shared"],"allowed":false,"sourcePrimary":false,
            "measure":{"remainingAmount":{"value":"9007199254740993"}},"sourceSeverity":{"other":"source-only"}
        }]}
    }});
    let message: pb::GetProviderQuotaResponse = serde_json::from_value(json.clone()).unwrap();
    let binary: String = message
        .encode_to_vec()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut child = std::process::Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/tests/quota_schema_decode.mjs"
        ))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("node toolchain");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(json!({"json":json,"binary":binary}).to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[derive(Default)]
struct SourceCounters {
    fetches: AtomicUsize,
    active: AtomicUsize,
    cancelled: AtomicUsize,
    entered: AtomicUsize,
    changed: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
struct CachedQuota {
    cache: q::QuotaCache<&'static str>,
    counters: Arc<SourceCounters>,
}
struct FetchGuard {
    counters: Arc<SourceCounters>,
    completed: bool,
}
impl Drop for FetchGuard {
    fn drop(&mut self) {
        self.counters.active.fetch_sub(1, Ordering::SeqCst);
        if !self.completed {
            self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
        }
    }
}
#[async_trait]
impl Provider for CachedQuota {
    fn name(&self) -> &str {
        "cached-quota"
    }
    fn default_model(&self) -> &str {
        "model-a"
    }
    async fn quota(&self, refresh: q::QuotaRefresh) -> q::QuotaReport {
        self.counters.entered.fetch_add(1, Ordering::SeqCst);
        self.counters.changed.notify_waiters();
        let counters = self.counters.clone();
        self.cache
            .read(
                refresh,
                || async {
                    Ok(q::QuotaAuth {
                        identity: "fake-private-scope",
                        credentials: (),
                    })
                },
                move |()| {
                    let counters = counters.clone();
                    async move {
                        counters.fetches.fetch_add(1, Ordering::SeqCst);
                        counters.active.fetch_add(1, Ordering::SeqCst);
                        let mut guard = FetchGuard {
                            counters: counters.clone(),
                            completed: false,
                        };
                        counters.release.notified().await;
                        guard.completed = true;
                        q::QuotaFetch::Success(vec![])
                    }
                },
            )
            .await
    }
    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        panic!("metadata must not infer")
    }
}
impl CachedQuota {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cache: q::QuotaCache::new(),
            counters: Arc::default(),
        })
    }
    async fn entered(&self, count: usize) {
        loop {
            let changed = self.counters.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.counters.entered.load(Ordering::SeqCst) >= count {
                return;
            }
            changed.await;
        }
    }
}

#[tokio::test]
async fn quota_tabs_share_the_authoritative_cache_and_cancel_only_the_final_waiter() {
    for complete in [false, true] {
        let source = CachedQuota::new();
        let (_dir, server, _) = quota_server(source.clone());
        let mut first = Box::pin(rpc(&server, "GetProviderQuota", json!({})));
        let mut second = Box::pin(rpc(&server, "GetProviderQuota", json!({"refresh":true})));
        tokio::select! {
            biased;
            result = &mut first => panic!("held source returned {result:?}"),
            result = &mut second => panic!("held source returned {result:?}"),
            _ = source.entered(2) => {}
        }
        assert_eq!(source.counters.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(source.counters.active.load(Ordering::SeqCst), 1);
        drop(first);
        assert_eq!(source.counters.active.load(Ordering::SeqCst), 1);
        assert_eq!(source.counters.cancelled.load(Ordering::SeqCst), 0);
        if complete {
            source.counters.release.notify_waiters();
            let result = second.await.unwrap();
            assert_eq!(result["report"]["status"], "QUOTA_STATUS_READY");
            let observed = result["report"]["snapshot"]["observedAt"].clone();
            for refresh in [false, true] {
                let hit = ok(&server, "GetProviderQuota", json!({"refresh":refresh})).await;
                assert_eq!(hit["report"]["snapshot"]["observedAt"], observed);
            }
            assert_eq!(source.counters.fetches.load(Ordering::SeqCst), 1);
            assert_eq!(source.counters.cancelled.load(Ordering::SeqCst), 0);
        } else {
            drop(second);
            assert_eq!(source.counters.cancelled.load(Ordering::SeqCst), 1);
        }
        assert_eq!(source.counters.active.load(Ordering::SeqCst), 0);
        server.close().await;
    }
}
