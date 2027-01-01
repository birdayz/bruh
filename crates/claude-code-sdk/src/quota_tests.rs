//! Offline: a shell bridge and a shell `claude`, never the SDK, a native
//! login or the network. Expected facts are written by hand, not by the parser.
use super::*;
use crate::{ClaudeCodeSdk, Settings};
use bruh_core::provider::Provider;
use bruh_core::provider::quota::QuotaStatus;
use bruh_core::provider::quota_test_support::assert_report_contract;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const RESET: &str = "2099-01-02T03:04:05.123456+00:00";

fn at(rfc3339: &str) -> SystemTime {
    SystemTime::from(chrono::DateTime::parse_from_rfc3339(rfc3339).unwrap())
}

fn signed_in(email: &str) -> Value {
    json!({"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
        "email": email, "orgId": "org", "subscriptionType": "max", "planTier": "max_5x",
        "configDirectory": "/native", "loginExpiresAt": "2099-01-01T00:00:00Z"})
}

/// The shape of a real reply (Claude Code 2.1.325), values replaced.
fn reply() -> Value {
    json!({
        "subscription_type": "max",
        "rate_limits_available": true,
        "rate_limits": {
            "five_hour": {"utilization": 4, "resets_at": RESET, "locked_reason": null},
            "seven_day": {"utilization": 42, "resets_at": RESET},
            "seven_day_opus": null,
            "extra_usage": {"is_enabled": false, "monthly_limit": null},
            "limits": [
                {"kind": "session", "group": "session", "percent": 4, "resets_at": RESET,
                 "severity": "normal", "is_active": false, "scope": null},
                {"kind": "weekly_all", "group": "weekly", "percent": 42, "resets_at": RESET,
                 "severity": "warning", "is_active": false, "scope": null},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 63, "resets_at": RESET,
                 "severity": "normal", "is_active": true,
                 "scope": {"model": {"display_name": "Fable", "id": null}, "surface": null}}
            ],
            "model_scoped": [{"display_name": "Fable", "utilization": 63, "resets_at": RESET}]
        }
    })
}

fn inventory_meters() -> Vec<QuotaMeter> {
    let row = |kind: &str, group: &str, used: f64, primary, severity, scope: &[&str]| {
        let mut meter = QuotaMeter::unknown();
        meter.source_window_label = Some(kind.into());
        meter.source_group_label = Some(group.into());
        meter.measure = QuotaMeasure::UsedFraction(used);
        meter.resets_at = Some(at(RESET));
        meter.source_primary = Some(primary);
        meter.source_severity = Some(severity);
        meter.source_scope_labels = scope.iter().map(|label| label.to_string()).collect();
        meter
    };
    vec![
        row(
            "session",
            "session",
            0.04,
            false,
            QuotaSourceSeverity::Normal,
            &[],
        ),
        row(
            "weekly_all",
            "weekly",
            0.42,
            false,
            QuotaSourceSeverity::Warning,
            &[],
        ),
        row(
            "weekly_scoped",
            "weekly",
            0.63,
            true,
            QuotaSourceSeverity::Normal,
            &["Fable"],
        ),
    ]
}

#[test]
fn inventory_is_authoritative_and_model_scoped_is_not_repeated() {
    assert_eq!(parse(&reply()), Ok(inventory_meters()));
    let mut empty = reply();
    empty["rate_limits"]["limits"] = json!([]);
    assert_eq!(parse(&empty), Ok(vec![]));
}

#[test]
fn without_inventory_fixed_windows_and_model_windows_remain_in_order() {
    let mut usage = reply();
    usage["rate_limits"]["limits"] = Value::Null;
    usage["rate_limits"]["seven_day_oauth_apps"] =
        json!({"utilization": 101, "resets_at": "not a time"});
    usage["rate_limits"]["model_scoped"] =
        json!([{"display_name": "Fable", "utilization": null, "resets_at": RESET}]);
    let legacy = |id: &str, seconds: u64, measure, reset: Option<SystemTime>| {
        let mut meter = QuotaMeter::unknown();
        meter.id = Some(id.into());
        meter.source_window_label = Some(id.into());
        meter.duration = Some(Duration::from_secs(seconds));
        meter.measure = measure;
        meter.resets_at = reset;
        meter
    };
    let mut scoped = QuotaMeter::unknown();
    scoped.source_scope_labels = vec!["Fable".into()];
    scoped.source_window_label = Some("model_scoped".into());
    scoped.duration = Some(Duration::from_secs(WEEK));
    scoped.resets_at = Some(at(RESET));
    assert_eq!(
        parse(&usage),
        Ok(vec![
            legacy(
                "five_hour",
                18_000,
                QuotaMeasure::UsedFraction(0.04),
                Some(at(RESET))
            ),
            legacy(
                "seven_day",
                WEEK,
                QuotaMeasure::UsedFraction(0.42),
                Some(at(RESET))
            ),
            // Out of range and unparseable stay unknown, never clamped or zero.
            legacy("seven_day_oauth_apps", WEEK, QuotaMeasure::Unknown, None),
            scoped,
        ])
    );
    let mut nothing = reply();
    nothing["rate_limits"] = json!({"limits": null, "five_hour": null, "model_scoped": []});
    assert_eq!(parse(&nothing), Err(QuotaErrorKind::NoData));
}

#[test]
fn availability_and_malformed_replies_keep_neutral_categories() {
    let cases = [
        (
            json!({"rate_limits_available": false, "subscription_type": "max"}),
            QuotaErrorKind::PermissionDenied,
        ),
        (
            json!({"rate_limits_available": false, "subscription_type": null}),
            QuotaErrorKind::NoData,
        ),
        (
            json!({"rate_limits_available": false}),
            QuotaErrorKind::NoData,
        ),
        (
            json!({"rate_limits_available": true, "rate_limits": null}),
            QuotaErrorKind::Transport,
        ),
        (
            json!({"rate_limits_available": "yes"}),
            QuotaErrorKind::InvalidResponse,
        ),
        (json!(null), QuotaErrorKind::InvalidResponse),
        (
            json!({"rate_limits_available": true, "rate_limits": []}),
            QuotaErrorKind::InvalidResponse,
        ),
        (
            json!({"rate_limits_available": true, "rate_limits": {"limits": {}}}),
            QuotaErrorKind::InvalidResponse,
        ),
        (
            json!({"rate_limits_available": true, "rate_limits": {"limits": [{"percent": 1}]}}),
            QuotaErrorKind::InvalidResponse,
        ),
        (
            json!({"rate_limits_available": true, "rate_limits": {"limits": [{"kind": "s", "scope": []}]}}),
            QuotaErrorKind::InvalidResponse,
        ),
        (
            json!({"rate_limits_available": true, "rate_limits": {"five_hour": 4}}),
            QuotaErrorKind::InvalidResponse,
        ),
        (
            json!({"rate_limits_available": true, "rate_limits": {"limits": [{"kind": "x".repeat(MAX_TEXT_BYTES + 1)}]}}),
            QuotaErrorKind::InvalidResponse,
        ),
    ];
    for (usage, kind) in cases {
        assert_eq!(parse(&usage), Err(kind), "{usage}");
    }
    let rows = vec![json!({"kind": "row"}); MAX_METERS + 1];
    let usage = json!({"rate_limits_available": true, "rate_limits": {"limits": rows}});
    assert_eq!(parse(&usage), Err(QuotaErrorKind::InvalidResponse));
}

#[test]
fn identity_follows_account_selection_not_token_expiry() {
    let digest = |report: &Value, config: Option<&Path>, url: Option<&str>| {
        identity(report.to_string().as_bytes(), config, url)
    };
    let base = digest(&signed_in("a@example.invalid"), None, None).unwrap();
    let mut refreshed = signed_in("a@example.invalid");
    refreshed["loginExpiresAt"] = json!("2100-01-01T00:00:00Z");
    assert_eq!(digest(&refreshed, None, None), Ok(base));
    let mut changed = Vec::new();
    for (field, value) in [
        ("email", json!("b@example.invalid")),
        ("orgId", json!("other")),
        ("subscriptionType", json!("pro")),
        ("authMethod", json!("oauth_token")),
        ("configDirectory", json!("/other")),
        ("email", Value::Null),
    ] {
        let mut report = signed_in("a@example.invalid");
        report[field] = value;
        changed.push(digest(&report, None, None).unwrap());
    }
    let mut missing = signed_in("a@example.invalid");
    missing.as_object_mut().unwrap().remove("email");
    changed.push(digest(&missing, None, None).unwrap());
    changed.push(
        digest(
            &signed_in("a@example.invalid"),
            Some(Path::new("/native")),
            None,
        )
        .unwrap(),
    );
    changed.push(
        digest(
            &signed_in("a@example.invalid"),
            None,
            Some("https://gateway.invalid"),
        )
        .unwrap(),
    );
    for (n, other) in changed.iter().enumerate() {
        assert_ne!(*other, base, "case {n}");
        assert!(!changed[..n].contains(other), "case {n}");
    }
    assert_eq!(
        digest(
            &json!({"loggedIn": false, "authMethod": "none"}),
            None,
            None
        ),
        Err(QuotaErrorKind::AuthenticationRequired)
    );
    for report in [&b"not json"[..], b"[]", b"{}", br#"{"loggedIn":"yes"}"#] {
        assert_eq!(
            identity(report, None, None),
            Err(QuotaErrorKind::InvalidResponse)
        );
    }
    let oversized = vec![b' '; STATUS_LIMIT as usize + 1];
    assert_eq!(
        identity(&oversized, None, None),
        Err(QuotaErrorKind::InvalidResponse)
    );
}

struct Fixture {
    directory: TempDir,
    provider: ClaudeCodeSdk,
}

impl Fixture {
    fn new(settings: Settings) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let bridge = path.join("bridge.sh");
        std::fs::write(
            &bridge,
            r#"directory=$(dirname "$0")
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$directory/requests.jsonl"
  cat "$directory/usage.jsonl"
done
"#,
        )
        .unwrap();
        let claude = path.join("claude");
        std::fs::write(
            &claude,
            r#"#!/bin/sh
directory=$(dirname "$0")
printf '%s|%s|%s|%s\n' "$*" "$PWD" "${CLAUDE_CONFIG_DIR-unset}" "${ANTHROPIC_BASE_URL-unset}" >> "$directory/status-calls"
cat "$directory/status.json"
grep -q '"loggedIn":true' "$directory/status.json"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let workspace = path.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut provider = ClaudeCodeSdk::from_settings(settings).unwrap();
        provider.node = PathBuf::from("/bin/sh");
        provider.bridge = Some(bridge);
        provider.runtime_root = Some(path.join("runtime"));
        provider.workspace = Some(workspace);
        provider.claude = Some(claude);
        let fixture = Self {
            directory,
            provider,
        };
        fixture.status(&signed_in("a@example.invalid"));
        fixture.usage(json!({"v": 1, "id": ID, "type": "usage", "usage": reply()}));
        fixture
    }

    fn status(&self, report: &Value) {
        std::fs::write(
            self.directory.path().join("status.json"),
            report.to_string(),
        )
        .unwrap();
    }

    fn usage(&self, frame: Value) {
        std::fs::write(
            self.directory.path().join("usage.jsonl"),
            format!("{frame}\n"),
        )
        .unwrap();
    }

    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.directory.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn quota(&self, refresh: QuotaRefresh) -> QuotaReport {
        let report = tokio::time::timeout(Duration::from_secs(10), self.provider.quota(refresh))
            .await
            .expect("quota read hung");
        assert_report_contract(&report);
        report
    }
}

#[tokio::test]
async fn plan_usage_comes_from_one_prompt_free_actor_and_is_cached_per_account() {
    let fixture = Fixture::new(Settings::default());
    let report = fixture.quota(QuotaRefresh::IfStale).await;
    assert_eq!(report.status, QuotaStatus::Ready);
    assert_eq!(report.snapshot.unwrap().meters, inventory_meters());
    let requests: Vec<Value> = fixture
        .lines("requests.jsonl")
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests, [json!({"v": 1, "id": "usage", "op": "usage"})]);
    // Identity before and after the read, in the shared empty workspace.
    let workspace = fixture.provider.workspace.clone().unwrap();
    let call = format!("auth status --json|{}|", workspace.display());
    let calls = fixture.lines("status-calls");
    assert_eq!(calls.len(), 2);
    assert!(
        calls.iter().all(|line| line.starts_with(&call)),
        "{calls:?}"
    );
    // A fresh observation is reused for the same account, after re-checking it.
    let cached = fixture.quota(QuotaRefresh::IfStale).await;
    assert_eq!(cached.status, QuotaStatus::Ready);
    assert_eq!(cached.snapshot.unwrap().meters, inventory_meters());
    assert_eq!(fixture.lines("requests.jsonl").len(), 1);
    assert_eq!(fixture.lines("status-calls").len(), 3);
    assert_eq!(std::fs::read_dir(workspace).unwrap().count(), 0);
    assert_eq!(
        std::fs::read_dir(fixture.directory.path().join("runtime"))
            .unwrap()
            .count(),
        0
    );

    // Another account never sees the previous one's data.
    fixture.status(&signed_in("b@example.invalid"));
    let switched = fixture.quota(QuotaRefresh::IfStale).await;
    assert!(switched.snapshot.is_none());
    fixture.status(&json!({"loggedIn": false, "authMethod": "none"}));
    let signed_out = fixture.quota(QuotaRefresh::Refresh).await;
    assert_eq!(
        signed_out.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::AuthenticationRequired))
    );
    assert!(signed_out.snapshot.is_none());
    assert_eq!(fixture.lines("requests.jsonl").len(), 1);
}

#[tokio::test]
async fn instance_selection_reaches_the_status_command() {
    let fixture = Fixture::new(Settings {
        config_dir: Some(PathBuf::from("/selected config")),
        base_url: Some("https://gateway.invalid/v1".into()),
        ..Settings::default()
    });
    assert_eq!(
        fixture.quota(QuotaRefresh::IfStale).await.status,
        QuotaStatus::Ready
    );
    let calls = fixture.lines("status-calls");
    assert!(!calls.is_empty());
    for line in calls {
        assert!(
            line.ends_with("|/selected config|https://gateway.invalid/v1"),
            "{line}"
        );
    }
}

#[tokio::test]
async fn bridge_and_reply_failures_publish_no_measurement() {
    for (frame, status) in [
        (
            json!({"v": 1, "id": ID, "type": "error", "message": "Claude Agent SDK cannot report plan usage"}),
            QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::Transport)),
        ),
        (
            json!({"v": 1, "id": "other", "type": "usage", "usage": reply()}),
            QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::Transport)),
        ),
        (
            json!({"v": 1, "id": ID, "type": "usage", "usage": {"rate_limits_available": "maybe"}}),
            QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::InvalidResponse)),
        ),
        (
            json!({"v": 1, "id": ID, "type": "usage", "usage": {"rate_limits_available": false, "subscription_type": null}}),
            QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::NoData)),
        ),
    ] {
        let fixture = Fixture::new(Settings::default());
        fixture.usage(frame);
        let report = fixture.quota(QuotaRefresh::IfStale).await;
        assert_eq!(report.status, status);
        assert!(report.snapshot.is_none());
    }
    let mut fixture = Fixture::new(Settings::default());
    fixture.provider.claude = Some(PathBuf::from("/missing/claude"));
    let report = fixture.quota(QuotaRefresh::IfStale).await;
    assert_eq!(
        report.status,
        QuotaStatus::Unavailable(QuotaError::new(QuotaErrorKind::Transport))
    );
}
