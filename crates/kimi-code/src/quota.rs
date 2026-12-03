//! Passive Kimi Code membership quota. No generation, browser login or billing
//! operation is performed. Source evidence and representation precedence live
//! in this provider's README; core owns caching policy, never vendor parsing.

use bruh_core::provider::quota::{
    MAX_METERS, MAX_TEXT_BYTES, QuotaAuth, QuotaError, QuotaErrorKind, QuotaFetch, QuotaMeasure,
    QuotaMeter, QuotaRefresh, QuotaReport,
};
use futures_util::StreamExt;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime};

const MAX_BODY: usize = 1024 * 1024;
type Parsed<T> = Result<T, QuotaErrorKind>;

impl crate::KimiCode {
    pub(crate) async fn subscription_quota(&self, refresh: QuotaRefresh) -> QuotaReport {
        let endpoint = format!("{}/usages", self.base_url);
        let key = self.api_key.clone();
        let http = self.http.clone();
        let identity_endpoint = endpoint.clone();
        self.quota_cache
            .read(
                refresh,
                move || {
                    let key = key.clone();
                    let endpoint = identity_endpoint.clone();
                    async move {
                        let key = key.filter(|key| !key.trim().is_empty()).ok_or_else(|| {
                            QuotaError::new(QuotaErrorKind::AuthenticationRequired)
                        })?;
                        // Console keys have no independently verifiable principal
                        // claim. Any credential/endpoint change invalidates data;
                        // never claim continuity across key rotation. No secret
                        // or private fingerprint leaves this provider's cache.
                        let mut digest = Sha256::new();
                        digest.update(endpoint.as_bytes());
                        digest.update([0]);
                        digest.update(key.as_bytes());
                        Ok(QuotaAuth {
                            identity: <[u8; 32]>::from(digest.finalize()),
                            credentials: key,
                        })
                    }
                },
                move |key: String| {
                    let http = http.clone();
                    let endpoint = endpoint.clone();
                    async move { fetch(&http, &endpoint, &key).await }
                },
            )
            .await
    }
}

async fn fetch(http: &reqwest::Client, endpoint: &str, key: &str) -> QuotaFetch {
    let response = match http
        .get(endpoint)
        .bearer_auth(key)
        .header(reqwest::header::USER_AGENT, crate::USER_AGENT)
        .header("accept", "application/json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => return failed(transport_kind(&error)),
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let kind = match status {
            401 => QuotaErrorKind::AuthenticationRequired,
            403 => QuotaErrorKind::PermissionDenied,
            404 => QuotaErrorKind::NoData,
            429 => QuotaErrorKind::RateLimited,
            _ => QuotaErrorKind::Transport,
        };
        let mut error = QuotaError::new(kind);
        if status == 429 {
            error.retry_at = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| retry_after(value, SystemTime::now()));
        }
        // Bodies, auth headers, URLs and backend banners are not diagnostics.
        return if matches!(status, 401 | 403 | 404) {
            QuotaFetch::Unavailable(error)
        } else {
            QuotaFetch::Failed(error)
        };
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_BODY as u64)
    {
        return failed(QuotaErrorKind::InvalidResponse);
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return failed(transport_kind(&error)),
        };
        if chunk.len() > MAX_BODY.saturating_sub(bytes.len()) {
            return failed(QuotaErrorKind::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    match parse(&bytes) {
        Ok(meters) => QuotaFetch::Success(meters),
        Err(QuotaErrorKind::NoData) => {
            QuotaFetch::Unavailable(QuotaError::new(QuotaErrorKind::NoData))
        }
        Err(kind) => failed(kind),
    }
}

fn failed(kind: QuotaErrorKind) -> QuotaFetch {
    QuotaFetch::Failed(QuotaError::new(kind))
}

fn transport_kind(error: &reqwest::Error) -> QuotaErrorKind {
    if error.is_timeout() {
        QuotaErrorKind::Timeout
    } else {
        QuotaErrorKind::Transport
    }
}

fn retry_after(value: &str, now: SystemTime) -> Option<SystemTime> {
    let delay = match value.trim().parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => SystemTime::from(chrono::DateTime::parse_from_rfc2822(value).ok()?)
            .duration_since(now)
            .unwrap_or_default(),
    };
    now.checked_add(delay.min(Duration::from_secs(300)))
}

/// Prefer the precise native inventory over the rounded legacy summary/windows
/// in the same reply. Never merge the two or fabricate a weekly/monthly window.
pub(crate) fn parse(body: &[u8]) -> Parsed<Vec<QuotaMeter>> {
    if body.len() > MAX_BODY {
        return Err(QuotaErrorKind::InvalidResponse);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| QuotaErrorKind::InvalidResponse)?;
    if value.is_null() {
        return Err(QuotaErrorKind::NoData);
    }
    let root = object(&value)?;
    if let Some(inventory) = root.get("usages").filter(|value| !value.is_null()) {
        let inventory = object(inventory)?;
        if inventory.len() > MAX_METERS {
            return Err(QuotaErrorKind::InvalidResponse);
        }
        return inventory
            .iter()
            .map(|(key, row)| {
                if key.is_empty() || key.len() > MAX_TEXT_BYTES {
                    return Err(QuotaErrorKind::InvalidResponse);
                }
                let row = object(row)?;
                let mut meter = QuotaMeter::unknown();
                meter.id = Some(key.clone());
                meter.source_window_label = Some(key.clone());
                meter.measure = fraction(row.get("used_ratio").and_then(Value::as_f64));
                meter.resets_at = reset(row)?;
                meter.duration = match key.as_str() {
                    "limit_5h" => Some(Duration::from_secs(5 * 60 * 60)),
                    "limit_7d" => Some(Duration::from_secs(7 * 24 * 60 * 60)),
                    _ => None,
                };
                Ok(meter)
            })
            .collect();
    }

    let mut meters = Vec::new();
    let mut recognized = false;
    if let Some(usage) = root.get("usage").filter(|value| !value.is_null()) {
        recognized = true;
        let mut meter = legacy_meter(object(usage)?, object(usage)?)?;
        meter.id = Some("usage".into());
        meter.source_window_label = Some("usage".into());
        meters.push(meter);
    }
    if let Some(limits) = root.get("limits").filter(|value| !value.is_null()) {
        recognized = true;
        let rows = limits.as_array().ok_or(QuotaErrorKind::InvalidResponse)?;
        if rows.len() > MAX_METERS.saturating_sub(meters.len()) {
            return Err(QuotaErrorKind::InvalidResponse);
        }
        for row in rows {
            let row = object(row)?;
            let detail = match row.get("detail").filter(|value| !value.is_null()) {
                Some(detail) => object(detail)?,
                None => row,
            };
            meters.push(legacy_meter(row, detail)?);
        }
    }
    if recognized {
        Ok(meters)
    } else {
        Err(QuotaErrorKind::NoData)
    }
}

fn object(value: &Value) -> Parsed<&Map<String, Value>> {
    value.as_object().ok_or(QuotaErrorKind::InvalidResponse)
}

fn fraction(value: Option<f64>) -> QuotaMeasure {
    match value {
        Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => {
            QuotaMeasure::UsedFraction(value)
        }
        _ => QuotaMeasure::Unknown,
    }
}

fn numeric(value: Option<&Value>) -> Option<f64> {
    let value = match value? {
        Value::Number(value) => value.as_f64()?,
        Value::String(value) if value.len() <= MAX_TEXT_BYTES => value.parse().ok()?,
        _ => return None,
    };
    value.is_finite().then_some(value)
}

fn legacy_meter(row: &Map<String, Value>, detail: &Map<String, Value>) -> Parsed<QuotaMeter> {
    let mut meter = QuotaMeter::unknown();
    meter.source_label = text_alias(row, &["name", "title"])?;
    if let Some(scope) = text_alias(row, &["scope"])? {
        meter.source_scope_labels.push(scope);
    }
    meter.resets_at = reset(detail)?;
    meter.duration = duration(row, detail)?;
    if let Some(limit) = numeric(detail.get("limit")).filter(|limit| *limit > 0.0) {
        let used = match detail.get("used").filter(|value| !value.is_null()) {
            Some(value) => numeric(Some(value)),
            None => numeric(detail.get("remaining")).map(|remaining| limit - remaining),
        };
        meter.measure = fraction(used.map(|used| used / limit));
    }
    Ok(meter)
}

fn text_alias(row: &Map<String, Value>, keys: &[&str]) -> Parsed<Option<String>> {
    for key in keys {
        match row.get(*key) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) if value.len() <= MAX_TEXT_BYTES => {
                if !value.is_empty() {
                    return Ok(Some(value.clone()));
                }
            }
            _ => return Err(QuotaErrorKind::InvalidResponse),
        }
    }
    Ok(None)
}

fn reset(row: &Map<String, Value>) -> Parsed<Option<SystemTime>> {
    text_alias(row, &["reset_at", "resetAt", "reset_time", "resetTime"])?
        .map(|value| {
            chrono::DateTime::parse_from_rfc3339(&value)
                .map(SystemTime::from)
                .map_err(|_| QuotaErrorKind::InvalidResponse)
        })
        .transpose()
}

fn duration(row: &Map<String, Value>, detail: &Map<String, Value>) -> Parsed<Option<Duration>> {
    let window = row
        .get("window")
        .filter(|value| !value.is_null())
        .map(object)
        .transpose()?;
    for source in window.into_iter().chain([row, detail]) {
        let Some(value) = source.get("duration").filter(|value| !value.is_null()) else {
            continue;
        };
        let unit = text_alias(source, &["timeUnit", "time_unit", "unit"])?;
        let multiplier = match unit.as_deref() {
            Some("SECOND" | "TIME_UNIT_SECOND") => 1,
            Some("MINUTE" | "TIME_UNIT_MINUTE") => 60,
            Some("HOUR" | "TIME_UNIT_HOUR") => 60 * 60,
            Some("DAY" | "TIME_UNIT_DAY") => 24 * 60 * 60,
            _ => return Ok(None),
        };
        let amount = match value {
            Value::Number(value) => value.as_u64(),
            Value::String(value) if value.len() <= MAX_TEXT_BYTES => value.parse::<u64>().ok(),
            _ => None,
        }
        .filter(|value| *value > 0)
        .ok_or(QuotaErrorKind::InvalidResponse)?;
        return amount
            .checked_mul(multiplier)
            .map(Duration::from_secs)
            .map(Some)
            .ok_or(QuotaErrorKind::InvalidResponse);
    }
    Ok(None)
}
