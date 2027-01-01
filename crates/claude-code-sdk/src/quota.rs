//! Plan usage for a human quota view, read through the native CLI with its own
//! login: `claude auth status` identifies the account and a prompt-free SDK
//! actor asks for the structured `/usage` data. Bruh still never reads,
//! refreshes or forwards Claude credentials. No inference, login or billing
//! operation is performed. Source evidence and limits live in the README.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use bruh_core::provider::quota::{
    MAX_METERS, MAX_TEXT_BYTES, QuotaApplicability, QuotaAuth, QuotaError, QuotaErrorKind,
    QuotaFetch, QuotaMeasure, QuotaMeter, QuotaRefresh, QuotaReport, QuotaSourceSeverity,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::{Launcher, NAME};

const ID: &str = "usage";
const STATUS_LIMIT: u64 = 64 * 1024;
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const WEEK: u64 = 7 * 24 * 60 * 60;
/// Account and plan facts of `claude auth status --json`. Login expiry and
/// other volatile fields are left out: a refreshed token is the same account.
const IDENTITY: &[&str] = &[
    "authMethod",
    "apiProvider",
    "apiKeySource",
    "email",
    "orgId",
    "subscriptionType",
    "planTier",
    "configDirectory",
];
/// Fixed windows of the usage endpoint; their field names evidence durations.
const LEGACY: &[(&str, u64)] = &[
    ("five_hour", 5 * 60 * 60),
    ("seven_day", WEEK),
    ("seven_day_opus", WEEK),
    ("seven_day_sonnet", WEEK),
    ("seven_day_oauth_apps", WEEK),
];

type Parsed<T> = Result<T, QuotaErrorKind>;

/// Lean context for the cache's closures, never the provider owning the cache.
#[derive(Clone)]
struct Source {
    launcher: Launcher,
    claude: Option<PathBuf>,
}

impl crate::ClaudeCodeSdk {
    /// Ask the installed CLI, not a credential file. Never fetch plan usage
    /// or expose the account details to setup.
    pub(crate) async fn check_login(&self) -> anyhow::Result<()> {
        let source = Source {
            launcher: self.launcher(),
            claude: self.claude.clone(),
        };
        match source.identity().await {
            Ok(_) => Ok(()),
            Err(error) if error.kind == QuotaErrorKind::AuthenticationRequired => {
                anyhow::bail!("Claude Code is signed out")
            }
            Err(_) => anyhow::bail!("Could not check Claude Code sign-in"),
        }
    }

    pub(crate) async fn plan_quota(&self, refresh: QuotaRefresh) -> QuotaReport {
        let source = Source {
            launcher: self.launcher(),
            claude: self.claude.clone(),
        };
        let reader = source.clone();
        self.quota
            .read(
                refresh,
                move || {
                    let source = source.clone();
                    async move {
                        Ok(QuotaAuth {
                            identity: source.identity().await?,
                            credentials: (),
                        })
                    }
                },
                move |()| {
                    let reader = reader.clone();
                    async move { reader.fetch().await }
                },
            )
            .await
    }
}

impl Source {
    /// The CLI's own account report, run like an actor's CLI: same executable
    /// selection, configuration directory, route and empty working directory.
    async fn identity(&self) -> Result<[u8; 32], QuotaError> {
        let transport = || QuotaError::new(QuotaErrorKind::Transport);
        let program = match &self.claude {
            Some(path) => path.clone(),
            None => installed_claude().ok_or_else(transport)?,
        };
        let workspace = self.launcher.workspace().map_err(|_| transport())?;
        let config_dir = self.launcher.config_dir.as_deref();
        let base_url = self.launcher.gateway.base_url();
        let mut command = Command::new(program);
        command
            .args(["auth", "status", "--json"])
            .current_dir(workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        crate::process::native_environment(&mut command, config_dir).map_err(|_| transport())?;
        if let Some(url) = base_url {
            command.env("ANTHROPIC_BASE_URL", url);
        }
        let output = tokio::time::timeout(STATUS_TIMEOUT, async {
            let mut child = command.spawn().ok()?;
            let mut report = Vec::new();
            child
                .stdout
                .take()?
                .take(STATUS_LIMIT + 1)
                .read_to_end(&mut report)
                .await
                .ok()?;
            // Signed out exits nonzero with the same JSON report.
            child.wait().await.ok()?;
            Some(report)
        })
        .await;
        match output {
            Ok(Some(report)) => identity(&report, config_dir, base_url).map_err(QuotaError::new),
            Ok(None) => Err(transport()),
            Err(_) => Err(QuotaError::new(QuotaErrorKind::Timeout)),
        }
    }

    async fn fetch(&self) -> QuotaFetch {
        let frame = async {
            let mut actor = self.launcher.spawn(None).await?;
            actor
                .send(&json!({"v": 1, "id": ID, "op": "usage"}))
                .await?;
            let frame = actor.receive().await?;
            actor.shutdown().await?;
            crate::check_frame(&frame, ID)?;
            anyhow::ensure!(frame["type"] == "usage", "{NAME}: plan usage unavailable");
            Ok::<_, anyhow::Error>(frame)
        }
        .await;
        let Ok(frame) = frame else {
            return QuotaFetch::Failed(QuotaError::new(QuotaErrorKind::Transport));
        };
        match parse(&frame["usage"]) {
            Ok(meters) => QuotaFetch::Success(meters),
            Err(kind @ (QuotaErrorKind::NoData | QuotaErrorKind::PermissionDenied)) => {
                QuotaFetch::Unavailable(QuotaError::new(kind))
            }
            Err(kind) => QuotaFetch::Failed(QuotaError::new(kind)),
        }
    }
}

/// The bridge's resolution: an absolute `BRUH_CLAUDE_PATH`, else PATH.
pub(crate) fn installed_claude() -> Option<PathBuf> {
    match std::env::var_os("BRUH_CLAUDE_PATH") {
        Some(path) => Some(PathBuf::from(path)).filter(|path| path.is_absolute()),
        None => Some(PathBuf::from("claude")),
    }
}

/// A private digest of the selected configuration, route and reported account.
fn identity(report: &[u8], config_dir: Option<&Path>, base_url: Option<&str>) -> Parsed<[u8; 32]> {
    if report.len() as u64 > STATUS_LIMIT {
        return Err(QuotaErrorKind::InvalidResponse);
    }
    let report: Value =
        serde_json::from_slice(report).map_err(|_| QuotaErrorKind::InvalidResponse)?;
    let report = report.as_object().ok_or(QuotaErrorKind::InvalidResponse)?;
    match report.get("loggedIn") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return Err(QuotaErrorKind::AuthenticationRequired),
        _ => return Err(QuotaErrorKind::InvalidResponse),
    }
    let mut digest = Sha256::new();
    digest.update(NAME.as_bytes());
    digest.update([0]);
    match config_dir {
        Some(path) => {
            digest.update(b"explicit:");
            digest.update(path.as_os_str().as_encoded_bytes());
        }
        None => digest.update(b"ambient"),
    }
    digest.update([0]);
    digest.update(base_url.unwrap_or_default().as_bytes());
    for field in IDENTITY {
        digest.update([0]);
        digest.update(field.as_bytes());
        digest.update([0]);
        // Canonical JSON keeps absent, null and string values distinct.
        match report.get(*field) {
            Some(value) => digest.update(value.to_string().as_bytes()),
            None => digest.update([1]),
        }
    }
    Ok(digest.finalize().into())
}

/// The CLI's structured `/usage` reply. Its `rate_limits` is the usage
/// endpoint's body as the CLI holds it, plus a derived `model_scoped` list.
fn parse(usage: &Value) -> Parsed<Vec<QuotaMeter>> {
    let usage = usage.as_object().ok_or(QuotaErrorKind::InvalidResponse)?;
    let available = usage
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        .ok_or(QuotaErrorKind::InvalidResponse)?;
    if !available {
        // Plan limits need a claude.ai login with the profile scope. A plan
        // reported without them is a scope denial; no plan is no data.
        return Err(match usage.get("subscription_type") {
            Some(Value::String(_)) => QuotaErrorKind::PermissionDenied,
            None | Some(Value::Null) => QuotaErrorKind::NoData,
            Some(_) => QuotaErrorKind::InvalidResponse,
        });
    }
    // Plan limits apply but the CLI's own endpoint read failed.
    let Some(body) = usage.get("rate_limits").filter(|v| !v.is_null()) else {
        return Err(QuotaErrorKind::Transport);
    };
    let body = body.as_object().ok_or(QuotaErrorKind::InvalidResponse)?;
    // Present inventory, even empty, is authoritative. `model_scoped` is the
    // CLI's projection of these same rows, not further meters.
    if let Some(inventory) = body.get("limits").filter(|v| !v.is_null()) {
        let rows = inventory
            .as_array()
            .ok_or(QuotaErrorKind::InvalidResponse)?;
        if rows.len() > MAX_METERS {
            return Err(QuotaErrorKind::InvalidResponse);
        }
        return rows.iter().map(row).collect();
    }
    let mut meters = Vec::new();
    for (key, seconds) in LEGACY {
        if let Some(window) = body.get(*key).filter(|v| !v.is_null()) {
            if !window.is_object() {
                return Err(QuotaErrorKind::InvalidResponse);
            }
            // Source field identity, not a label or an exact model mapping.
            let mut meter = QuotaMeter::unknown();
            meter.id = Some((*key).into());
            meter.source_window_label = Some((*key).into());
            meter.duration = Some(Duration::from_secs(*seconds));
            meter.measure = percent(window.get("utilization"));
            meter.resets_at = reset(window.get("resets_at"))?;
            meters.push(meter);
        }
    }
    // Without inventory (a CLI answering from rate-limit headers), the CLI's
    // per-model weekly windows are the only scoped rows it reports.
    if let Some(scoped) = body.get("model_scoped").filter(|v| !v.is_null()) {
        for window in scoped.as_array().ok_or(QuotaErrorKind::InvalidResponse)? {
            if !window.is_object() {
                return Err(QuotaErrorKind::InvalidResponse);
            }
            let mut meter = QuotaMeter::unknown();
            meter
                .source_scope_labels
                .extend(text(window.get("display_name"))?);
            meter.source_window_label = Some("model_scoped".into());
            meter.duration = Some(Duration::from_secs(WEEK));
            meter.measure = percent(window.get("utilization"));
            meter.resets_at = reset(window.get("resets_at"))?;
            meters.push(meter);
        }
    }
    if meters.len() > MAX_METERS {
        Err(QuotaErrorKind::InvalidResponse)
    } else if meters.is_empty() {
        Err(QuotaErrorKind::NoData)
    } else {
        Ok(meters)
    }
}

fn row(row: &Value) -> Parsed<QuotaMeter> {
    if !row.is_object() {
        return Err(QuotaErrorKind::InvalidResponse);
    }
    let kind = text(row.get("kind"))?.ok_or(QuotaErrorKind::InvalidResponse)?;
    let mut meter = QuotaMeter::unknown();
    meter.source_window_label = Some(kind);
    meter.source_group_label = text(row.get("group"))?;
    meter.source_label = text(row.get("display_name"))?;
    // The pinned SDK documents `percent` as "Share of the window used, 0-100".
    meter.measure = percent(row.get("percent"));
    meter.resets_at = reset(row.get("resets_at"))?;
    meter.source_primary = row.get("is_active").and_then(Value::as_bool);
    meter.source_severity = text(row.get("severity"))?.map(|value| match value.as_str() {
        "normal" => QuotaSourceSeverity::Normal,
        "warning" => QuotaSourceSeverity::Warning,
        "critical" => QuotaSourceSeverity::Critical,
        _ => QuotaSourceSeverity::Other(value),
    });
    if let Some(scope) = row.get("scope").filter(|v| !v.is_null()) {
        if !scope.is_object() {
            return Err(QuotaErrorKind::InvalidResponse);
        }
        for part in ["model", "surface"] {
            if let Some(part) = scope.get(part).filter(|v| !v.is_null()) {
                if !part.is_object() {
                    return Err(QuotaErrorKind::InvalidResponse);
                }
                meter
                    .source_scope_labels
                    .extend(text(part.get("display_name"))?);
            }
        }
    }
    // Headline, group and scope labels do not prove exact model membership.
    meter.applicability = QuotaApplicability::Unspecified;
    Ok(meter)
}

fn text(value: Option<&Value>) -> Parsed<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() <= MAX_TEXT_BYTES => Ok(Some(s.clone())),
        _ => Err(QuotaErrorKind::InvalidResponse),
    }
}

fn percent(value: Option<&Value>) -> QuotaMeasure {
    match value.and_then(Value::as_f64) {
        Some(value) if value.is_finite() && (0.0..=100.0).contains(&value) => {
            QuotaMeasure::UsedFraction(value / 100.0)
        }
        _ => QuotaMeasure::Unknown,
    }
}

fn reset(value: Option<&Value>) -> Parsed<Option<SystemTime>> {
    let Some(value) = value.and_then(Value::as_str) else {
        return Ok(None);
    };
    if value.len() > MAX_TEXT_BYTES {
        return Err(QuotaErrorKind::InvalidResponse);
    }
    Ok(chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(SystemTime::from))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "quota_tests.rs"]
mod tests;
