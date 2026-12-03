use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

/// Paths name controller-owned credential files, not inline secrets. Control
/// credentials are never sent to actors. This config is frozen in each creation record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub api_url: String,
    pub gateway_url: String,
    pub atespace: String,
    pub template: String,
    pub api_token_file: PathBuf,
    pub sandbox_token_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// Explicit opt-in for HTTP on a trusted tailnet or loopback. Never disables
    /// certificate verification for HTTPS.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_http: bool,
    /// Requires the guest daemon's checkpoint gate and a live projected actor UID file.
    /// Idle logical connections own no transport; active operations block capture.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connected_snapshots: bool,
    /// Install HTTP:80 and TLS-passthrough:443 rules on new actors and clones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_egress: bool,
    /// Provider-resolved immutable sizing selection, frozen in creation records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<Sizing>,
    #[serde(default = "timeout")]
    pub timeout_secs: u64,
    /// Immutable tag identity, not a mutable name. Provider-resolved origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sizing {
    pub base_template: String,
    pub cpu_millis: Option<u32>,
    pub memory_bytes: Option<u64>,
}

pub(crate) fn validate_resources(cpu: Option<u32>, memory: Option<u64>) -> Result<()> {
    ensure!(
        cpu.is_none_or(|n| n > 0 && n < 1_000_000),
        "cpu_millis must be positive and below 1000000"
    );
    ensure!(
        memory.is_none_or(|n| n > 0 && n <= i64::MAX as u64),
        "memory_bytes must be positive and fit in signed 64 bits"
    );
    Ok(())
}

fn timeout() -> u64 {
    300
}
impl Config {
    pub fn validate(&self) -> Result<()> {
        for value in [&self.api_url, &self.gateway_url] {
            let url = url::Url::parse(value).context("invalid Substrate endpoint")?;
            ensure!(
                url.scheme() == "https" || (self.allow_http && url.scheme() == "http"),
                "Substrate endpoints require HTTPS (HTTP needs explicit allow_http for a trusted network)"
            );
            ensure!(
                url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/",
                "Substrate endpoints must be origins, without credentials, paths, queries or fragments"
            );
        }
        dns_name(&self.atespace)?;
        dns_name(&self.template)?;
        if let Some(size) = &self.sizing {
            dns_name(&size.base_template)?;
            validate_resources(size.cpu_millis, size.memory_bytes)?;
        }
        ensure!(
            (1..=1800).contains(&self.timeout_secs),
            "timeout_secs must be 1..1800"
        );
        for path in [&self.api_token_file, &self.sandbox_token_file] {
            ensure!(
                path.is_absolute(),
                "credential file paths must be absolute controller paths"
            );
        }
        ensure!(
            self.api_token_file != self.sandbox_token_file,
            "API and sandbox credentials must be separate files; API credentials must not reach actors"
        );
        if let Some(path) = &self.ca_file {
            ensure!(path.is_absolute(), "ca_file must be absolute");
        }
        Ok(())
    }
    /// Compare normalized API origins, not spelling (trailing slash, default
    /// port or hostname casing must not bypass saved snapshot-reference guards).
    pub fn same_snapshot_scope(&self, other: &Self) -> bool {
        self.atespace == other.atespace
            && match (
                url::Url::parse(&self.api_url),
                url::Url::parse(&other.api_url),
            ) {
                (Ok(a), Ok(b)) => a.origin() == b.origin(),
                _ => false,
            }
    }
    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}
pub(crate) fn dns_name(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 63
            && value.as_bytes()[0].is_ascii_alphanumeric()
            && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Substrate names must be lowercase DNS labels (1..63 characters)"
    );
    Ok(())
}
pub(crate) async fn token(path: &std::path::Path) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await
        .context("cannot read Substrate credential file")?
        .take(8193)
        .read_to_end(&mut bytes)
        .await
        .context("cannot read Substrate credential file")?;
    ensure!(bytes.len() <= 8192, "credential file exceeds 8 KiB");
    let value = std::str::from_utf8(&bytes)
        .context("credential is not UTF-8")?
        .trim();
    ensure!(
        !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()),
        "invalid bearer credential"
    );
    Ok(value.into())
}
