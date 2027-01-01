//! Passive subscription metadata from the pinned backend usage schema.
//! This is deliberately independent of Responses/SSE/WebSocket projections.

use std::collections::HashSet;
use std::time::{Duration, UNIX_EPOCH};

use bruh_core::provider::quota::*;
use serde_json::{Map, Value};

const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Identity {
    account: String,
    access: super::auth::Fingerprint,
    refresh: Option<super::auth::Fingerprint>,
    auth_path: std::path::PathBuf,
    endpoint: String,
}

/// Credentials may only go to this explicitly allowlisted origin, never a
/// redirect or a host derived from response data. Loopback is test-only.
fn endpoint(responses: &str) -> Result<String, QuotaError> {
    let mut url = reqwest::Url::parse(responses).map_err(|_| error(QuotaErrorKind::NoData))?;
    let allowed = url.scheme() == "https"
        && matches!(url.host_str(), Some("chatgpt.com" | "chat.openai.com"))
        && url.port_or_known_default() == Some(443);
    #[cfg(test)]
    let allowed = allowed
        || (url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")));
    if !allowed || !url.username().is_empty() || url.password().is_some() {
        return Err(error(QuotaErrorKind::NoData));
    }
    url.set_path("/backend-api/wham/usage");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.into())
}

pub(super) fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .tls_built_in_webpki_certs(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Codex passive HTTP client")
}

pub(super) async fn read(provider: &super::Codex, refresh: QuotaRefresh) -> QuotaReport {
    let url = match endpoint(&provider.quota_endpoint) {
        Ok(url) => url,
        Err(error) => return QuotaReport::unavailable(error),
    };
    let path = provider.auth_path.clone();
    let http = provider.quota_http.clone();
    let refused = provider.refused.clone();
    let fetch_path = path.clone();
    let fetch_http = http.clone();
    let fetch_refused = refused.clone();
    let identity_url = url.clone();
    provider
        .quota_cache
        .read(
            refresh,
            move || {
                let path = path.clone();
                let http = http.clone();
                let refused = refused.clone();
                let endpoint = identity_url.clone();
                async move {
                    let auth = super::auth::subscription_auth_or_refresh(&path, &http)
                        .await
                        .map_err(|failure| {
                            if let Some(refusal) = failure.downcast_ref::<super::auth::Refused>() {
                                *refused
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(refusal.token);
                            }
                            error(QuotaErrorKind::AuthenticationRequired)
                        })?;
                    let access = super::auth::fingerprint(&auth.access_token);
                    if *refused
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        == Some(access)
                    {
                        return Err(error(QuotaErrorKind::AuthenticationRequired));
                    }
                    Ok(QuotaAuth {
                        identity: Identity {
                            account: auth.account_id.clone(),
                            access,
                            refresh: auth.refresh_token.as_deref().map(super::auth::fingerprint),
                            auth_path: path,
                            endpoint,
                        },
                        credentials: auth,
                    })
                }
            },
            move |auth| {
                let http = fetch_http.clone();
                let path = fetch_path.clone();
                let refused = fetch_refused.clone();
                let url = url.clone();
                async move { fetch(&http, &path, &url, auth, &refused).await }
            },
        )
        .await
}

async fn fetch(
    http: &reqwest::Client,
    path: &std::path::Path,
    url: &str,
    mut auth: super::Auth,
    refused: &std::sync::Mutex<Option<super::auth::Fingerprint>>,
) -> QuotaFetch {
    for attempt in 0..2 {
        let response = match http
            .get(url)
            .bearer_auth(&auth.access_token)
            .header("ChatGPT-Account-ID", &auth.account_id)
            .header("User-Agent", "bruh")
            .send()
            .await
        {
            Ok(response) => response,
            Err(failure) => {
                return QuotaFetch::Failed(error(if failure.is_timeout() {
                    QuotaErrorKind::Timeout
                } else {
                    QuotaErrorKind::Transport
                }));
            }
        };
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            && attempt == 0
            && auth.refresh_token.is_some()
        {
            match super::auth::refresh(path, http, Some(&auth.access_token)).await {
                Ok(updated) => {
                    auth = updated;
                    continue;
                }
                Err(failure) => {
                    if let Some(refusal) = failure.downcast_ref::<super::auth::Refused>() {
                        *refused
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(refusal.token);
                    }
                    return QuotaFetch::Unavailable(error(QuotaErrorKind::AuthenticationRequired));
                }
            }
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            // Metadata permission is not proof that generation credentials were
            // revoked. Only the existing OAuth refresh Refused verdict above
            // can change the provider's shared authentication readiness.
            return QuotaFetch::Unavailable(error(QuotaErrorKind::AuthenticationRequired));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return QuotaFetch::Unavailable(error(QuotaErrorKind::PermissionDenied));
        }
        if !status.is_success() {
            let mut failure = error(if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                QuotaErrorKind::RateLimited
            } else {
                QuotaErrorKind::Transport
            });
            failure.retry_at =
                codex_client::RetryAfter::from_headers(response.headers()).and_then(|retry| {
                    let delay = retry
                        .deadline()
                        .saturating_duration_since(tokio::time::Instant::now())
                        .min(Duration::from_secs(300));
                    std::time::SystemTime::now().checked_add(delay)
                });
            return QuotaFetch::Failed(failure);
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_BODY_BYTES as u64)
        {
            return QuotaFetch::Failed(error(QuotaErrorKind::InvalidResponse));
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(failure) => {
                    return QuotaFetch::Failed(error(if failure.is_timeout() {
                        QuotaErrorKind::Timeout
                    } else {
                        QuotaErrorKind::Transport
                    }));
                }
            };
            if chunk.len() > MAX_BODY_BYTES.saturating_sub(body.len()) {
                return QuotaFetch::Failed(error(QuotaErrorKind::InvalidResponse));
            }
            body.extend_from_slice(&chunk);
        }
        return match parse(&body, &auth.account_id) {
            Ok(meters) => QuotaFetch::Success(meters),
            Err(failure)
                if matches!(
                    failure.kind,
                    QuotaErrorKind::NoData | QuotaErrorKind::AuthenticationRequired
                ) =>
            {
                QuotaFetch::Unavailable(failure)
            }
            Err(failure) => QuotaFetch::Failed(failure),
        };
    }
    QuotaFetch::Unavailable(error(QuotaErrorKind::AuthenticationRequired))
}

fn error(kind: QuotaErrorKind) -> QuotaError {
    QuotaError::new(kind)
}

/// Window facts tolerate invalid values individually. Unrecognizable inventory
/// structure and oversized metadata fail the whole observation instead.
pub(super) fn parse(body: &[u8], account_id: &str) -> Result<Vec<QuotaMeter>, QuotaError> {
    if body.len() > MAX_BODY_BYTES {
        return Err(error(QuotaErrorKind::InvalidResponse));
    }
    let value: Value =
        serde_json::from_slice(body).map_err(|_| error(QuotaErrorKind::InvalidResponse))?;
    let root = value
        .as_object()
        .ok_or_else(|| error(QuotaErrorKind::InvalidResponse))?;
    if let Some(id) = root.get("account_id").filter(|v| !v.is_null())
        && id.as_str() != Some(account_id)
    {
        return Err(error(QuotaErrorKind::AuthenticationRequired));
    }
    let mut meters = Vec::new();
    let mut ids = HashSet::new();
    let mut inventory = false;
    if let Some(pool) = root.get("rate_limit").filter(|v| !v.is_null()) {
        inventory = true;
        ids.insert("codex".to_string());
        append_pool(pool, Some("codex"), None, &mut meters)?;
    }
    if let Some(additional) = root.get("additional_rate_limits").filter(|v| !v.is_null()) {
        inventory = true;
        let rows = additional
            .as_array()
            .ok_or_else(|| error(QuotaErrorKind::InvalidResponse))?;
        if rows.len() > MAX_METERS {
            return Err(error(QuotaErrorKind::InvalidResponse));
        }
        for row in rows {
            let row = row
                .as_object()
                .ok_or_else(|| error(QuotaErrorKind::InvalidResponse))?;
            let id = text(row, "metered_feature")?;
            if let Some(id) = id.filter(|id| !id.is_empty())
                && !ids.insert(id.to_string())
            {
                return Err(error(QuotaErrorKind::InvalidResponse));
            }
            let label = text(row, "limit_name")?;
            match row.get("rate_limit").filter(|v| !v.is_null()) {
                Some(pool) => {
                    append_pool(pool, id.filter(|id| !id.is_empty()), label, &mut meters)?
                }
                None => meters.push(meter(id.filter(|id| !id.is_empty()), "status", label)),
            }
        }
    }
    if !inventory {
        return Err(error(QuotaErrorKind::NoData));
    }
    if meters.len() > MAX_METERS || meters.iter().any(|meter| meter.validate().is_err()) {
        return Err(error(QuotaErrorKind::InvalidResponse));
    }
    Ok(meters)
}

fn text<'a>(row: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, QuotaError> {
    let text = row.get(key).and_then(Value::as_str);
    if text.is_some_and(|text| text.len() > MAX_TEXT_BYTES) {
        return Err(error(QuotaErrorKind::InvalidResponse));
    }
    Ok(text)
}

fn meter(pool: Option<&str>, role: &str, label: Option<&str>) -> QuotaMeter {
    let mut meter = QuotaMeter::unknown();
    meter.id = pool.map(|pool| format!("{pool}:{role}"));
    meter.source_label = label.map(str::to_string);
    meter
}

fn append_pool(
    pool: &Value,
    id: Option<&str>,
    label: Option<&str>,
    meters: &mut Vec<QuotaMeter>,
) -> Result<(), QuotaError> {
    let pool = pool
        .as_object()
        .ok_or_else(|| error(QuotaErrorKind::InvalidResponse))?;
    if id.is_some_and(|id| id.len() + ":secondary".len() > MAX_TEXT_BYTES) {
        return Err(error(QuotaErrorKind::InvalidResponse));
    }
    let mut status = meter(id, "status", label);
    status.allowed = pool.get("allowed").and_then(Value::as_bool);
    status.limit_reached = pool.get("limit_reached").and_then(Value::as_bool);
    meters.push(status);
    for (field, role) in [
        ("primary_window", "primary"),
        ("secondary_window", "secondary"),
    ] {
        let Some(window) = pool.get(field).filter(|v| !v.is_null()) else {
            continue;
        };
        let window = window
            .as_object()
            .ok_or_else(|| error(QuotaErrorKind::InvalidResponse))?;
        let mut observation = meter(id, role, label);
        if let Some(percent) = window
            .get("used_percent")
            .and_then(Value::as_f64)
            .filter(|percent| percent.is_finite() && (0.0..=100.0).contains(percent))
        {
            observation.measure = QuotaMeasure::UsedFraction(percent / 100.0);
        }
        observation.duration = window
            .get("limit_window_seconds")
            .and_then(Value::as_u64)
            .filter(|seconds| *seconds > 0)
            .map(Duration::from_secs);
        observation.resets_at = window
            .get("reset_at")
            .and_then(Value::as_u64)
            .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)));
        meters.push(observation);
    }
    Ok(())
}
