use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use reqwest::header::{HeaderMap, HeaderValue};
use tokio::io::AsyncReadExt;

pub(super) fn validate(base_url: Option<&str>, command: &[String]) -> Result<()> {
    if let Some(base) = base_url {
        let url =
            reqwest::Url::parse(base).map_err(|_| anyhow::anyhow!("codex: invalid base_url"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && base.starts_with(&format!("{}://", url.scheme()))
                && !base.chars().any(|c| c.is_control() || c.is_whitespace())
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && !base
                    .split("://")
                    .nth(1)
                    .unwrap_or_default()
                    .split('/')
                    .next()
                    .unwrap_or_default()
                    .contains('@')
                && url.query().is_none()
                && url.fragment().is_none(),
            "codex: base_url must be an absolute HTTP(S) API prefix without userinfo, query or fragment"
        );
    }
    ensure!(
        command.is_empty() || base_url.is_some(),
        "codex: api_key_command requires base_url"
    );
    ensure!(
        command.is_empty()
            || (!command[0].trim().is_empty() && command.iter().all(|arg| !arg.contains('\0'))),
        "codex: invalid api_key_command"
    );
    Ok(())
}

#[derive(Default)]
pub(super) struct KeyCache {
    value: tokio::sync::Mutex<Option<(tokio::time::Instant, HeaderValue)>>,
}

impl KeyCache {
    pub(super) async fn key(&self, command: &[String]) -> Result<Option<HeaderValue>> {
        let mut cached = self.value.lock().await;
        if let Some((created, key)) = cached.as_ref()
            && created.elapsed() < Duration::from_secs(300)
        {
            return Ok(Some(key.clone()));
        }
        *cached = None;
        let key = key(command).await?;
        if let Some(key) = &key {
            *cached = Some((tokio::time::Instant::now(), key.clone()));
        }
        Ok(key)
    }

    pub(super) async fn invalidate(&self) {
        *self.value.lock().await = None;
    }

    #[cfg(test)]
    pub(super) async fn expire(&self) {
        if let Some((created, _)) = self.value.lock().await.as_mut() {
            *created -= Duration::from_secs(300);
        }
    }
}

/// One request's rendered `extra_headers`, and the helper's key they carry.
#[derive(Clone, Default)]
pub(super) struct ExtraHeaders {
    pub(super) map: HeaderMap,
    pub(super) key: Option<HeaderValue>,
}

impl ExtraHeaders {
    /// The key and every value built from it, to be cut from error text.
    pub(super) fn secrets(&self) -> impl Iterator<Item = &str> {
        self.map
            .values()
            .filter(|value| value.is_sensitive())
            .chain(&self.key)
            .filter_map(|value| value.to_str().ok())
    }

    /// Mark response headers that echo the key, so diagnostics redact them.
    pub(super) fn redact(&self, response: &mut HeaderMap) {
        for (name, value) in response.iter_mut() {
            if self.map.get(name).is_some_and(HeaderValue::is_sensitive)
                || self.key.as_ref().is_some_and(|key| {
                    value
                        .as_bytes()
                        .windows(key.len())
                        .any(|part| part == key.as_bytes())
                })
            {
                value.set_sensitive(true);
            }
        }
    }
}

pub(super) async fn key(command: &[String]) -> Result<Option<HeaderValue>> {
    key_with_timeout(command, Duration::from_secs(10)).await
}

pub(super) async fn key_with_timeout(
    command: &[String],
    timeout: Duration,
) -> Result<Option<HeaderValue>> {
    if command.is_empty() {
        return Ok(None);
    }
    let result = tokio::time::timeout(timeout, async {
        let mut child = tokio::process::Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| anyhow::anyhow!("codex: gateway key helper could not start"))?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(16 * 1024 + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| anyhow::anyhow!("codex: gateway key helper output unavailable"))?;
        ensure!(
            output.len() <= 16 * 1024,
            "codex: gateway key helper output too large"
        );
        let status = child
            .wait()
            .await
            .map_err(|_| anyhow::anyhow!("codex: gateway key helper could not finish"))?;
        ensure!(status.success(), "codex: gateway key helper failed");
        let output = std::str::from_utf8(&output)
            .map_err(|_| anyhow::anyhow!("codex: gateway key helper output invalid"))?
            .trim();
        ensure!(
            !output.is_empty() && !output.contains(['\r', '\n']),
            "codex: gateway key helper output invalid"
        );
        let mut key = HeaderValue::from_str(output)
            .map_err(|_| anyhow::anyhow!("codex: gateway key helper output invalid"))?;
        key.set_sensitive(true);
        Ok(key)
    })
    .await;
    match result {
        Ok(key) => Ok(Some(key?)),
        Err(_) => bail!("codex: gateway key helper timed out"),
    }
}
