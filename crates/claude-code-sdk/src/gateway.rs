use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use bruh_core::headers::HeaderTemplates;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::Instant;

#[cfg(all(test, target_os = "linux"))]
#[path = "gateway_tests.rs"]
mod tests;

const KEY_LIMIT: u64 = 8192;
/// The helper is typically a network call, such as a gateway's CLI: about 0.5 s
/// warm, 2 s cold, more while it refreshes a login or the host is loaded.
const KEY_TIMEOUT: Duration = Duration::from_secs(20);
const KEY_TTL: Duration = Duration::from_secs(5 * 60);
const HELPER_ERROR: &str = "claude-code-sdk: gateway key helper failed";

#[derive(Default)]
pub(crate) struct Gateway {
    base_url: Option<String>,
    command: Vec<String>,
    extra_headers: HeaderTemplates,
    cached_key: Mutex<Option<(Instant, String)>>,
}

impl Gateway {
    pub(crate) fn new(
        base_url: Option<String>,
        command: Vec<String>,
        extra_headers: &BTreeMap<String, String>,
    ) -> Result<Self> {
        if let Some(value) = &base_url {
            let valid = url::Url::parse(value).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && !value
                        .split("://")
                        .nth(1)
                        .unwrap_or("")
                        .split('/')
                        .next()
                        .unwrap_or("")
                        .contains('@')
                    && !value.chars().any(|c| c.is_control() || c.is_whitespace())
                    && value.starts_with(&format!("{}://", url.scheme()))
            });
            ensure!(valid, "claude-code-sdk: invalid gateway base_url");
        }
        ensure!(
            command.is_empty() || base_url.is_some(),
            "claude-code-sdk: api_key_command requires base_url"
        );
        ensure!(
            command
                .iter()
                .all(|arg| !arg.is_empty() && !arg.contains('\0')),
            "claude-code-sdk: api_key_command requires nonempty argv"
        );
        let extra_headers = HeaderTemplates::parse_with_api_key(
            extra_headers,
            &[
                "x-api-key",
                "anthropic-version",
                "anthropic-beta",
                "user-agent",
            ],
            !command.is_empty(),
        )
        .context("claude-code-sdk")?;
        Ok(Self {
            base_url,
            command,
            extra_headers,
            cached_key: Mutex::default(),
        })
    }

    async fn key(&self, timeout: Duration) -> Result<Option<String>> {
        let Some(program) = self.command.first() else {
            return Ok(None);
        };
        let mut cached_key = self.cached_key.lock().await;
        if let Some((created, key)) = cached_key.as_ref()
            && created.elapsed() < KEY_TTL
        {
            return Ok(Some(key.clone()));
        }
        *cached_key = None;
        let result = tokio::time::timeout(timeout, async {
            let mut child = Command::new(program)
                .args(&self.command[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let mut bytes = Vec::new();
            child
                .stdout
                .take()
                .unwrap()
                .take(KEY_LIMIT + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() as u64 > KEY_LIMIT {
                return Err(anyhow!(HELPER_ERROR));
            }
            let status = child.wait().await?;
            let output = String::from_utf8(bytes)?;
            let key = output.trim();
            ensure!(
                status.success()
                    && !key.is_empty()
                    && key.bytes().all(|b| (b' '..=b'~').contains(&b)),
                HELPER_ERROR
            );
            Ok(key.to_owned())
        })
        .await;
        match result {
            Ok(Ok(key)) => {
                *cached_key = Some((Instant::now(), key.clone()));
                Ok(Some(key))
            }
            _ => Err(anyhow!(HELPER_ERROR)),
        }
    }

    pub(crate) fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref()
    }

    /// This gateway for an actor that serves `conversation_id`, if any.
    pub(crate) fn route<'a>(&'a self, conversation_id: Option<&'a str>) -> Route<'a> {
        Route {
            gateway: self,
            conversation_id,
        }
    }

    async fn apply(&self, child: &mut Command, conversation_id: Option<&str>) -> Result<()> {
        // One transient helper failure must not fail the turn.
        let key = match self.key(KEY_TIMEOUT).await {
            Ok(key) => key,
            Err(_) => self.key(KEY_TIMEOUT).await?,
        };
        if let Some(url) = &self.base_url {
            child.env("ANTHROPIC_BASE_URL", url);
        }
        let extra = self
            .extra_headers
            .render_with_api_key(conversation_id, key.as_deref());
        if !extra.is_empty() {
            let ambient = std::env::var("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default();
            let mut headers: Vec<_> = ambient
                .lines()
                .filter(|line| {
                    !line.split_once(':').is_some_and(|(name, _)| {
                        extra
                            .iter()
                            .any(|(own, _)| name.trim().eq_ignore_ascii_case(own.as_str()))
                    })
                })
                .map(str::to_owned)
                .collect();
            for (name, value) in &extra {
                headers.push(format!("{name}: {}", value.to_str()?));
            }
            child.env("ANTHROPIC_CUSTOM_HEADERS", headers.join("\n"));
        }
        Ok(())
    }
}

/// What one actor's environment is built from.
pub(crate) struct Route<'a> {
    gateway: &'a Gateway,
    conversation_id: Option<&'a str>,
}

impl Route<'_> {
    pub(crate) async fn apply(&self, child: &mut Command) -> Result<()> {
        self.gateway.apply(child, self.conversation_id).await
    }
}
