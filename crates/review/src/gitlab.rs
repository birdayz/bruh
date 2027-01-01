//! GitLab REST API v4 client and merge request operations.
//!
//! Resolves a GitLab host and project from the target (`https://host/group/project` or
//! `group/project`), CI (`CI_PROJECT_PATH`, `CI_SERVER_URL`, `CI_API_V4_URL`) or the
//! repository's `origin` remote (`ssh://git@ssh.host:port/group/project.git`,
//! `git@host:group/project.git`, `https://host/group/project.git`), reads credentials from
//! `GITLAB_TOKEN` / `GLAB_TOKEN` / `CI_JOB_TOKEN` or `~/.config/glab-cli/config.yml`, and
//! implements the same tidy review protocol as GitHub PRs (RFC 0023): one summary note
//! edited in place, a `bruh/review` commit status, resolvable diff discussions as the live
//! finding list, and a one-line review note linking new inline discussions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::github::{
    CallError, CommitStatus, finding_marker, finding_text, is_bruh_review, neutralize, next_page,
    parse_finding_marker, review_marker,
};
use crate::json::nullable;
use crate::model::{Finding, Report, Target, short};
use crate::pr::{BruhThread, Comment, IssueComment};
use crate::target::git;
use crate::{Error, Result};

/// Where and as whom to reach GitLab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLab {
    /// The REST API v4 root, e.g. `https://gitlab.com/api/v4` or `https://gitlab.example.com/api/v4`.
    pub api: String,
    pub token: String,
    /// The project path (`group/subgroup/project`) when nothing else names it.
    pub project: Option<String>,
}

/// A parsed remote or repo identifier pointing to a GitLab project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitLabLocator {
    /// Host from the remote/URL, e.g. `gitlab.example.com` or `ssh.gitlab.example.com`.
    pub host: Option<String>,
    /// URL scheme when explicit (`http` or `https`).
    pub scheme: Option<String>,
    /// `group/project` or `group/sub/project`.
    pub project: String,
}

pub(crate) fn extract_host(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let without_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("ssh://"))
        .unwrap_or(s);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.split('@').next_back().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let host = host.trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn is_github_host(host: &str, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let Some(h) = extract_host(host) else {
        return false;
    };
    let stripped = h.strip_prefix("ssh.").unwrap_or(&h);
    if stripped == "github.com" || stripped.ends_with(".github.com") {
        return true;
    }
    for key in ["GH_HOST", "GITHUB_API_URL", "GITHUB_SERVER_URL"] {
        if let Some(val) = env(key)
            && let Some(env_h) = extract_host(&val)
            && (h == env_h || stripped == env_h)
        {
            return true;
        }
    }
    false
}

fn is_known_gitlab_host(
    host: &str,
    hosts: &[GlabHost],
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let Some(h) = extract_host(host) else {
        return false;
    };
    let stripped = h.strip_prefix("ssh.").unwrap_or(&h);
    if stripped.contains("gitlab") {
        return true;
    }
    for key in [
        "GITLAB_HOST",
        "CI_SERVER_URL",
        "GITLAB_API_URL",
        "CI_API_V4_URL",
    ] {
        if let Some(val) = env(key)
            && let Some(env_h) = extract_host(&val)
        {
            let env_stripped = env_h.strip_prefix("ssh.").unwrap_or(&env_h);
            if h == env_h || stripped == env_stripped {
                return true;
            }
        }
    }
    match_glab_host(hosts, host).is_some()
}

pub(crate) fn is_gitlab_with(
    repo: Option<&str>,
    origin: Option<&str>,
    hosts: &[GlabHost],
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if let Some(r) = repo.filter(|r| !r.is_empty()) {
        if r.contains("/-/merge_requests/") {
            return true;
        }
        if r.starts_with("http://") || r.starts_with("https://") {
            let Some(loc) = parse_remote_url(r) else {
                return false;
            };
            let Some(host) = loc.host.as_deref() else {
                return false;
            };
            if is_github_host(host, env) {
                return false;
            }
            return is_known_gitlab_host(host, hosts, env);
        }
        // More than one `/` (`group/sub/project`) is a GitLab namespace path unless github.
        if r.matches('/').count() > 1 {
            return r.split('/').next().is_none_or(|h| !is_github_host(h, env));
        }
    }
    if let Some(url) = origin.filter(|u| !u.is_empty())
        && let Some(loc) = parse_remote_url(url)
        && let Some(host) = loc.host.as_deref()
    {
        if is_github_host(host, env) {
            return false;
        }
        if is_known_gitlab_host(host, hosts, env) {
            return true;
        }
    }
    env("GITLAB_CI").as_deref() == Some("true")
}

/// Checks whether a remote URL or repo string points at GitLab rather than GitHub.
pub(crate) fn is_gitlab_repo_or_remote(repo: Option<&str>, root: Option<&Path>) -> bool {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let hosts = load_glab_hosts();
    let origin = origin_url(root);
    is_gitlab_with(repo, origin.as_deref(), &hosts, &env)
}

pub(crate) fn origin_url(root: Option<&Path>) -> Option<String> {
    git(root, &["remote", "get-url", "origin"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parses a Git remote URL (`ssh://...`, `git@host:path`, `https://host/path`) into `(host, scheme, project)`.
pub(crate) fn parse_remote_url(url: &str) -> Option<GitLabLocator> {
    let url = url.trim().trim_end_matches('/');
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let scheme = if url.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let (host_port, path) = rest.split_once('/')?;
        let host = host_port.split('@').next_back().unwrap_or(host_port);
        let path = path.split("/-/").next().unwrap_or(path);
        let project = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
        if project.contains('/') {
            return Some(GitLabLocator {
                host: Some(host.to_string()),
                scheme: Some(scheme.to_string()),
                project: project.to_string(),
            });
        }
        return None;
    }
    if let Some(rest) = url.strip_prefix("ssh://") {
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.split('@').next_back().unwrap_or(authority);
        let host = host_port.split(':').next().unwrap_or(host_port);
        let project = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
        if !host.is_empty() && project.contains('/') {
            return Some(GitLabLocator {
                host: Some(host.to_string()),
                scheme: None,
                project: project.to_string(),
            });
        }
        return None;
    }
    // SCP-like syntax: `git@host:group/project.git`
    if !url.contains("://")
        && let Some((left, right)) = url.split_once(':')
    {
        let host = left.split('@').next_back().unwrap_or(left);
        let project = right
            .strip_suffix(".git")
            .unwrap_or(right)
            .trim_matches('/');
        if !host.is_empty() && !host.contains('/') && project.contains('/') {
            return Some(GitLabLocator {
                host: Some(host.to_string()),
                scheme: None,
                project: project.to_string(),
            });
        }
    }
    None
}

/// Resolves the GitLab host and project path from `given`, `rep`, CI, or `origin`.
pub(crate) fn locator_for(
    given: Option<&str>,
    rep_repo: Option<&str>,
    gl: Option<&GitLab>,
    root: Option<&Path>,
) -> Result<GitLabLocator> {
    let ci_project = std::env::var("CI_PROJECT_PATH")
        .ok()
        .filter(|s| !s.is_empty());
    let origin = origin_url(root).and_then(|u| parse_remote_url(&u));

    for candidate in [
        given,
        rep_repo,
        gl.and_then(|g| g.project.as_deref()),
        ci_project.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let c = candidate.trim();
        if c.is_empty() {
            continue;
        }
        if let Some(loc) = parse_remote_url(c) {
            return Ok(loc);
        }
        let project = c.strip_suffix(".git").unwrap_or(c).trim_matches('/');
        if project.contains('/') {
            return Ok(GitLabLocator {
                host: origin.as_ref().and_then(|o| o.host.clone()),
                scheme: origin.as_ref().and_then(|o| o.scheme.clone()),
                project: project.to_string(),
            });
        }
    }
    if let Some(loc) = origin {
        return Ok(loc);
    }
    Err(Error::from(
        "cannot tell the GitLab project: pass --repo group/project",
    ))
}

/// Entry from `~/.config/glab-cli/config.yml` under `hosts:`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GlabHost {
    pub host: String,
    pub api_host: Option<String>,
    pub api_protocol: Option<String>,
    pub ssh_host: Option<String>,
    pub token: Option<String>,
    pub job_token: Option<String>,
}

/// Parses the `hosts:` map of a `glab-cli/config.yml` file without pulling in a full YAML crate.
pub(crate) fn parse_glab_config(text: &str) -> Vec<GlabHost> {
    let mut hosts = Vec::new();
    let mut in_hosts = false;
    let mut current: Option<GlabHost> = None;

    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        if indent == 0 {
            if let Some(h) = current.take() {
                hosts.push(h);
            }
            in_hosts = trimmed == "hosts:" || trimmed.starts_with("hosts:");
            continue;
        }
        if !in_hosts {
            continue;
        }
        if indent == 4 && trimmed.ends_with(':') {
            if let Some(h) = current.take() {
                hosts.push(h);
            }
            let host_key = unquote_yaml(trimmed.trim_end_matches(':').trim());
            current = Some(GlabHost {
                host: host_key,
                ..GlabHost::default()
            });
            continue;
        }
        if indent >= 6
            && let Some(h) = current.as_mut()
            && let Some((k, v)) = trimmed.split_once(':')
        {
            let k = k.trim();
            let v = unquote_yaml(v.trim());
            if v.is_empty() || v == "~" || v == "null" {
                continue;
            }
            match k {
                "api_host" => h.api_host = Some(v),
                "api_protocol" => h.api_protocol = Some(v),
                "ssh_host" => h.ssh_host = Some(v),
                "token" => h.token = Some(v),
                "job_token" => h.job_token = Some(v),
                _ => {}
            }
        }
    }
    if let Some(h) = current.take() {
        hosts.push(h);
    }
    hosts
}

fn unquote_yaml(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

fn glab_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = std::env::var_os("GLAB_CONFIG_DIR").filter(|s| !s.is_empty()) {
        paths.push(PathBuf::from(dir).join("config.yml"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        paths.push(PathBuf::from(xdg).join("glab-cli").join("config.yml"));
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        paths.push(home.join(".config").join("glab-cli").join("config.yml"));
    }
    paths
}

fn load_glab_hosts() -> Vec<GlabHost> {
    for path in glab_config_paths() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let parsed = parse_glab_config(&text);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    Vec::new()
}

/// Matches a remote host (`gitlab.example.com` or `ssh.gitlab.example.com`) against `glab` host entries.
pub(crate) fn match_glab_host<'a>(
    hosts: &'a [GlabHost],
    remote_host: &str,
) -> Option<&'a GlabHost> {
    let stripped = remote_host.strip_prefix("ssh.").unwrap_or(remote_host);
    hosts
        .iter()
        .find(|h| {
            h.host.eq_ignore_ascii_case(remote_host)
                || h.api_host
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(remote_host))
                || h.ssh_host
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(remote_host))
        })
        .or_else(|| {
            hosts.iter().find(|h| {
                h.host.eq_ignore_ascii_case(stripped)
                    || h.api_host
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(stripped))
            })
        })
}

impl GitLab {
    /// Resolves GitLab API root and token for `remote_host` from the environment
    /// (`GITLAB_TOKEN`, `GLAB_TOKEN`, `CI_JOB_TOKEN`, `GITLAB_API_URL`, `CI_API_V4_URL`,
    /// `CI_SERVER_URL`, `GITLAB_HOST`) or `~/.config/glab-cli/config.yml`.
    /// Environment tokens are used only when the resolved API host matches the host they
    /// belong to (`CI_SERVER_URL` / `GITLAB_HOST` / `GITLAB_API_URL` / `CI_API_V4_URL`,
    /// defaulting to `gitlab.com`).
    /// An explicit environment token for the API's host wins; `glab`'s login file
    /// is read only when there is none, and its token only for the same host.
    pub fn resolve(remote_host: Option<&str>, scheme: Option<&str>) -> Result<GitLab> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if ["GITLAB_TOKEN", "GLAB_TOKEN", "CI_JOB_TOKEN"]
            .iter()
            .any(|k| env(k).is_some())
            && let Ok(gitlab) = Self::resolve_with(remote_host, scheme, &[], &env)
        {
            return Ok(gitlab);
        }
        let hosts = load_glab_hosts();
        Self::resolve_with(remote_host, scheme, &hosts, &env)
    }

    pub(crate) fn resolve_with(
        remote_host: Option<&str>,
        scheme: Option<&str>,
        hosts: &[GlabHost],
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<GitLab> {
        let matched = remote_host
            .and_then(|h| match_glab_host(hosts, h))
            .or_else(|| {
                if remote_host.is_none() && hosts.len() == 1 {
                    hosts.first()
                } else {
                    None
                }
            });

        let gitlab_host_env = env("GITLAB_HOST").as_deref().and_then(extract_host);
        let api = if let Some(u) = env("GITLAB_API_URL").or_else(|| env("CI_API_V4_URL")) {
            u.trim_end_matches('/').to_string()
        } else if let Some(server) = env("CI_SERVER_URL") {
            format!("{}/api/v4", server.trim_end_matches('/'))
        } else if let Some(h) = matched {
            let proto = h
                .api_protocol
                .as_deref()
                .filter(|p| !p.is_empty())
                .or(scheme)
                .unwrap_or("https");
            let api_host = h
                .api_host
                .as_deref()
                .filter(|a| !a.is_empty())
                .unwrap_or(&h.host);
            format!("{proto}://{api_host}/api/v4")
        } else {
            let proto = scheme.unwrap_or("https");
            let host = remote_host
                .map(|h| h.strip_prefix("ssh.").unwrap_or(h))
                .or(gitlab_host_env.as_deref())
                .unwrap_or("gitlab.com");
            format!("{proto}://{host}/api/v4")
        };

        // The token is sent to this host only, and only over HTTPS.
        crate::github::endpoint_host(&api, "GitLab API")?;
        let api_host = extract_host(&api).unwrap_or_default();
        let env_host = env("CI_SERVER_URL")
            .as_deref()
            .and_then(extract_host)
            .or(gitlab_host_env)
            .or_else(|| env("GITLAB_API_URL").as_deref().and_then(extract_host))
            .or_else(|| env("CI_API_V4_URL").as_deref().and_then(extract_host))
            .unwrap_or_else(|| "gitlab.com".to_string());
        let env_token_allowed = !api_host.is_empty() && api_host.eq_ignore_ascii_case(&env_host);

        let env_token = if env_token_allowed {
            env("GITLAB_TOKEN")
                .or_else(|| env("GLAB_TOKEN"))
                .or_else(|| env("CI_JOB_TOKEN"))
        } else {
            None
        };

        // glab's token for the remote is used only when the API it will be sent
        // to is that same host, not an override pointing elsewhere.
        let matched = matched.filter(|h| {
            let glab_host = h
                .api_host
                .as_deref()
                .filter(|a| !a.is_empty())
                .unwrap_or(&h.host);
            extract_host(glab_host).is_some_and(|g| g.eq_ignore_ascii_case(&api_host))
        });
        let token = env_token
            .or_else(|| {
                matched.and_then(|h| {
                    h.token
                        .clone()
                        .filter(|t| !t.is_empty())
                        .or_else(|| h.job_token.clone().filter(|t| !t.is_empty()))
                })
            })
            .ok_or_else(|| {
                let host_msg = if !api_host.is_empty() {
                    api_host.as_str()
                } else {
                    remote_host.unwrap_or("gitlab.com")
                };
                Error::from(format!(
                    "no GitLab token for {host_msg}: set GITLAB_TOKEN or GLAB_TOKEN (with GITLAB_HOST={host_msg} if not gitlab.com), or log in with glab"
                ))
            })?;

        Ok(GitLab {
            api,
            token,
            project: env("CI_PROJECT_PATH"),
        })
    }
}

pub(crate) struct GitLabClient {
    pub api: String,
    /// The one host the token is sent to.
    pub host: String,
    pub token: String,
    pub http: reqwest::Client,
}

pub(crate) fn gitlab_client(gl: Option<&GitLab>, loc: &GitLabLocator) -> Result<GitLabClient> {
    let g = match gl {
        Some(g) => g.clone(),
        None => GitLab::resolve(loc.host.as_deref(), loc.scheme.as_deref())?,
    };
    let http = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(60))
        .user_agent("bruh-review")
        .build()
        .map_err(|e| Error::from(e.to_string()))?;
    let host = crate::github::endpoint_host(&g.api, "GitLab API")?;
    Ok(GitLabClient {
        api: g.api.trim_end_matches('/').to_string(),
        host,
        token: g.token,
        http,
    })
}

/// URL-encodes a GitLab project path (`example-group/device-demo` -> `example-group%2Fdevice-demo`).
pub(crate) fn encode_project(project: &str) -> String {
    let mut out = String::new();
    for b in project.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                out.push(b as char);
            }
            _ => out += &format!("%{b:02X}"),
        }
    }
    out
}

impl GitLabClient {
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(reqwest::header::HeaderMap, T), CallError> {
        let url = if path.starts_with("http://") || path.starts_with("https://") {
            if crate::github::endpoint_host(path, "GitLab").ok().as_deref()
                != Some(self.host.as_str())
            {
                return Err(CallError::Other(format!(
                    "refusing to send the GitLab token to {path}: not on {}",
                    self.host
                )));
            }
            path.to_string()
        } else {
            format!("{}{path}", self.api)
        };
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("Accept", "application/json")
            .header("PRIVATE-TOKEN", &self.token)
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(body) = body {
            req = req
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(body).unwrap_or_default());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CallError::Other(format!("{method} {url}: {e}")))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let data = resp
            .bytes()
            .await
            .map_err(|e| CallError::Other(e.to_string()))?;
        if status >= 300 {
            return Err(CallError::Api {
                status,
                body: String::from_utf8_lossy(&data).trim().to_string(),
            });
        }
        let data: &[u8] = if data.is_empty() { b"null" } else { &data };
        let v = serde_json::from_slice(data)
            .map_err(|e| CallError::Other(format!("{method} {path}: {e}")))?;
        Ok((headers, v))
    }

    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T, CallError> {
        Ok(self.call(method, path, body).await?.1)
    }

    pub(crate) async fn get_all<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, CallError> {
        let mut all = Vec::new();
        let mut url = path.to_string();
        while !url.is_empty() {
            let (headers, page) = self.call::<Option<Vec<T>>>(Method::GET, &url, None).await?;
            all.extend(page.unwrap_or_default());
            url = headers
                .get("Link")
                .or_else(|| headers.get("link"))
                .and_then(|l| l.to_str().ok())
                .and_then(next_page)
                .unwrap_or_default();
        }
        Ok(all)
    }
}

pub(crate) fn gitlab_error(e: CallError) -> Error {
    match e {
        CallError::Api { status, body } => Error::from(format!("GitLab API {status}: {body}")),
        other => other.into(),
    }
}

#[derive(Clone, Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct DiffRefs {
    #[serde(deserialize_with = "nullable")]
    pub base_sha: String,
    #[serde(deserialize_with = "nullable")]
    pub start_sha: String,
    #[serde(deserialize_with = "nullable")]
    pub head_sha: String,
}

#[derive(Clone, Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct MergeRequest {
    #[serde(deserialize_with = "nullable")]
    pub iid: i64,
    #[serde(deserialize_with = "nullable")]
    pub sha: String,
    #[serde(deserialize_with = "nullable")]
    pub source_branch: String,
    #[serde(deserialize_with = "nullable")]
    pub target_branch: String,
    #[serde(deserialize_with = "nullable")]
    pub title: String,
    #[serde(deserialize_with = "nullable")]
    pub description: String,
    #[serde(deserialize_with = "nullable")]
    pub web_url: String,
    #[serde(deserialize_with = "nullable")]
    pub diff_refs: DiffRefs,
}

impl MergeRequest {
    pub fn head_sha(&self) -> &str {
        if !self.diff_refs.head_sha.is_empty() {
            &self.diff_refs.head_sha
        } else {
            &self.sha
        }
    }

    pub fn base_sha(&self) -> &str {
        if !self.diff_refs.base_sha.is_empty() {
            &self.diff_refs.base_sha
        } else {
            &self.diff_refs.start_sha
        }
    }
}

#[derive(Clone, Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct MrDiffFile {
    #[serde(deserialize_with = "nullable")]
    pub old_path: String,
    #[serde(deserialize_with = "nullable")]
    pub new_path: String,
    #[serde(deserialize_with = "nullable")]
    pub diff: String,
}

#[derive(Clone, Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct MrNote {
    #[serde(deserialize_with = "nullable")]
    pub id: i64,
    #[serde(deserialize_with = "nullable")]
    pub body: String,
    #[serde(deserialize_with = "nullable")]
    pub system: bool,
    #[serde(deserialize_with = "nullable")]
    pub resolvable: bool,
    #[serde(deserialize_with = "nullable")]
    pub resolved: bool,
    pub position: Option<MrPosition>,
}

#[derive(Clone, Deserialize, Serialize, Default, Debug)]
#[serde(default)]
pub(crate) struct MrPosition {
    #[serde(deserialize_with = "nullable")]
    pub base_sha: String,
    #[serde(deserialize_with = "nullable")]
    pub start_sha: String,
    #[serde(deserialize_with = "nullable")]
    pub head_sha: String,
    #[serde(deserialize_with = "nullable")]
    pub old_path: String,
    #[serde(deserialize_with = "nullable")]
    pub new_path: String,
    #[serde(deserialize_with = "nullable")]
    pub position_type: String,
    pub old_line: Option<i64>,
    pub new_line: Option<i64>,
}

#[derive(Clone, Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct MrDiscussion {
    #[serde(deserialize_with = "nullable")]
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub individual_note: bool,
    #[serde(deserialize_with = "nullable")]
    pub notes: Vec<MrNote>,
}

/// Fetches MR metadata synchronously for `pin_target`.
pub(crate) fn fetch_mr_sync(
    root: &Path,
    number: i64,
    repo: Option<&str>,
    gl: Option<&GitLab>,
) -> Result<(MergeRequest, String), String> {
    let loc = locator_for(repo, None, gl, Some(root)).map_err(|e| e.to_string())?;
    let client = gitlab_client(gl, &loc).map_err(|e| e.to_string())?;
    let encoded = encode_project(&loc.project);
    let path = format!("/projects/{encoded}/merge_requests/{number}");
    let fut = async move { client.json::<MergeRequest>(Method::GET, &path, None).await };
    let mr = match tokio::runtime::Handle::try_current() {
        Ok(h) => tokio::task::block_in_place(|| h.block_on(fut)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(fut),
    }
    .map_err(|e| gitlab_error(e).to_string())?;
    Ok((mr, loc.project))
}

/// Pins a GitLab MR to exact local commits, fetching `refs/merge-requests/<iid>/head` and the
/// target branch if needed.
pub(crate) fn pin_gitlab_mr(
    root: &Path,
    number: i64,
    repo: Option<&str>,
    gl: Option<&GitLab>,
) -> Result<(Target, String), String> {
    let (mr, project) = fetch_mr_sync(root, number, repo, gl)?;
    let mut head_oid = mr.head_sha().to_string();
    let base_oid = mr.base_sha().to_string();

    let branch = git(Some(root), &["symbolic-ref", "--short", "-q", "HEAD"]).unwrap_or_default();
    if !mr.source_branch.is_empty() && branch.trim() == mr.source_branch {
        head_oid = git(Some(root), &["rev-parse", "HEAD"])?.trim().to_string();
    }
    if git(
        Some(root),
        &["cat-file", "-e", &format!("{head_oid}^{{commit}}")],
    )
    .is_err()
    {
        git(
            Some(root),
            &[
                "fetch",
                "--no-tags",
                "--quiet",
                "origin",
                &format!("refs/merge-requests/{number}/head"),
            ],
        )
        .map_err(|e| format!("MR head {head_oid} is not available locally: {e}"))?;
    }
    let base = if !base_oid.is_empty()
        && git(
            Some(root),
            &["cat-file", "-e", &format!("{base_oid}^{{commit}}")],
        )
        .is_ok()
    {
        git(Some(root), &["merge-base", &base_oid, &head_oid])
            .unwrap_or(base_oid)
            .trim()
            .to_string()
    } else {
        if !mr.target_branch.is_empty() {
            let _ = git(
                Some(root),
                &["fetch", "--no-tags", "--quiet", "origin", &mr.target_branch],
            );
        }
        if !base_oid.is_empty()
            && git(
                Some(root),
                &["cat-file", "-e", &format!("{base_oid}^{{commit}}")],
            )
            .is_ok()
        {
            git(Some(root), &["merge-base", &base_oid, &head_oid])?
                .trim()
                .to_string()
        } else {
            let target_ref = format!("origin/{}", mr.target_branch);
            git(Some(root), &["merge-base", &target_ref, &head_oid])?
                .trim()
                .to_string()
        }
    };
    let intent = format!("{}\n\n{}", mr.title, mr.description)
        .trim()
        .to_string();
    let target = Target {
        kind: "pr".into(),
        pr: if mr.iid > 0 { mr.iid } else { number },
        repo: project,
        base,
        head: head_oid,
        title: mr.title,
        ..Target::default()
    };
    Ok((target, intent))
}

fn note_url(mr_web_url: &str, project: &str, api: &str, iid: i64, note_id: i64) -> String {
    if !mr_web_url.is_empty() {
        format!("{mr_web_url}#note_{note_id}")
    } else {
        let base = api.strip_suffix("/api/v4").unwrap_or(api);
        format!("{base}/{project}/-/merge_requests/{iid}#note_{note_id}")
    }
}

pub(crate) async fn get_mr(g: &GitLabClient, project: &str, mr: i64) -> Result<MergeRequest> {
    let encoded = encode_project(project);
    g.json(
        Method::GET,
        &format!("/projects/{encoded}/merge_requests/{mr}"),
        None,
    )
    .await
    .map_err(gitlab_error)
}

pub(crate) async fn list_mr_comments(
    g: &GitLabClient,
    project: &str,
    mr: i64,
    web_url: &str,
) -> Result<Vec<IssueComment>> {
    let encoded = encode_project(project);
    let notes: Vec<MrNote> = g
        .get_all(&format!(
            "/projects/{encoded}/merge_requests/{mr}/notes?per_page=100&sort=asc"
        ))
        .await
        .map_err(gitlab_error)?;
    Ok(notes
        .into_iter()
        .filter(|n| !n.system)
        .map(|n| IssueComment {
            id: n.id,
            body: n.body,
            html_url: note_url(web_url, project, &g.api, mr, n.id),
            ..IssueComment::default()
        })
        .collect())
}

pub(crate) async fn put_mr_summary(
    g: &GitLabClient,
    project: &str,
    mr: i64,
    id: i64,
    body: &str,
    web_url: &str,
) -> Result<Comment> {
    let encoded = encode_project(project);
    if id != 0 {
        let path = format!("/projects/{encoded}/merge_requests/{mr}/notes/{id}");
        match g
            .json::<MrNote>(Method::PUT, &path, Some(&json!({"body": body})))
            .await
        {
            Ok(n) => {
                return Ok(Comment {
                    id: n.id,
                    html_url: note_url(web_url, project, &g.api, mr, n.id),
                    ..Comment::default()
                });
            }
            Err(CallError::Api { status: 404, .. }) => {}
            Err(e) => return Err(gitlab_error(e)),
        }
    }
    let path = format!("/projects/{encoded}/merge_requests/{mr}/notes");
    let n: MrNote = g
        .json(Method::POST, &path, Some(&json!({"body": body})))
        .await
        .map_err(gitlab_error)?;
    Ok(Comment {
        id: n.id,
        html_url: note_url(web_url, project, &g.api, mr, n.id),
        ..Comment::default()
    })
}

pub(crate) async fn delete_mr_note(
    g: &GitLabClient,
    project: &str,
    mr: i64,
    id: i64,
) -> Result<()> {
    let encoded = encode_project(project);
    let path = format!("/projects/{encoded}/merge_requests/{mr}/notes/{id}");
    g.json::<Value>(Method::DELETE, &path, None)
        .await
        .map(|_| ())
        .map_err(gitlab_error)
}

/// Maps GitHub status state (`pending`, `success`, `failure`, `error`) to GitLab commit status state
/// (`running`, `success`, `failed`).
pub(crate) fn gitlab_status_state(state: &str) -> &'static str {
    match state {
        "pending" => "running",
        "success" => "success",
        _ => "failed",
    }
}

pub(crate) async fn set_mr_status(
    g: &GitLabClient,
    project: &str,
    sha: &str,
    state: &str,
    description: &str,
    url: &str,
) -> Result<()> {
    let encoded = encode_project(project);
    let gl_state = gitlab_status_state(state);
    let description: String = description.chars().take(140).collect();
    let mut body = json!({
        "state": gl_state,
        "name": crate::pr::STATUS_CONTEXT,
        "context": crate::pr::STATUS_CONTEXT,
        "description": description,
    });
    if !url.is_empty() {
        body["target_url"] = json!(url);
    }
    let path = format!("/projects/{encoded}/statuses/{sha}");
    match g
        .json::<CommitStatus>(Method::POST, &path, Some(&body))
        .await
    {
        Ok(_) => Ok(()),
        // GitLab returns 400 with "Cannot transition status via :run from :running" when
        // setting `running` a second time on the same commit.
        Err(CallError::Api { status: 400, body })
            if gl_state == "running" && body.contains("Cannot transition status") =>
        {
            Ok(())
        }
        // A token without Developer permission on the project may not set commit statuses (403);
        // keep the MR summary and discussions working.
        Err(CallError::Api { status: 403, .. }) => Ok(()),
        Err(e) => Err(gitlab_error(e)),
    }
}

fn heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\*\*<sub><sub>!\[([A-Z]+)\]\([^)]*\)</sub></sub> (.*?)( \(unverified\))?\*\*$",
        )
        .unwrap()
    })
}

fn last_line(body: &str) -> &str {
    body.trim_end()
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .trim()
}

/// Extracts bruh's discussion threads from GitLab MR discussions.
/// A discussion is bruh's when its first note is not a system note, ends with bruh's
/// review marker, and has a finding marker on the preceding line.
pub(crate) fn bruh_gitlab_threads(
    discussions: Vec<MrDiscussion>,
    web_url: &str,
    project: &str,
    api: &str,
    mr: i64,
) -> Vec<BruhThread> {
    let mut out = Vec::new();
    for d in discussions {
        let Some(first) = d.notes.first() else {
            continue;
        };
        if first.system || !is_bruh_review(&first.body) {
            continue;
        }
        let Some((before_review, _)) = first.body.trim_end().rsplit_once('\n') else {
            continue;
        };
        let Some(marked) = parse_finding_marker(before_review) else {
            continue;
        };
        let (severity, title) = match heading().captures(first.body.lines().next().unwrap_or("")) {
            Some(c) => (c[1].to_lowercase(), c[2].to_string()),
            None => (String::new(), String::new()),
        };
        let later = &d.notes[1..];
        let replied = later
            .iter()
            .filter(|c| !c.system)
            .any(|c| last_line(&c.body) != "<!-- bruh-code-review fixed -->");
        let fixed_reply = later
            .iter()
            .filter(|c| !c.system)
            .any(|c| last_line(&c.body) == "<!-- bruh-code-review fixed -->");
        let pos_path = first
            .position
            .as_ref()
            .map(|p| {
                if !p.new_path.is_empty() {
                    p.new_path.clone()
                } else {
                    p.old_path.clone()
                }
            })
            .unwrap_or_default();
        let pos_line = first
            .position
            .as_ref()
            .and_then(|p| p.new_line.or(p.old_line));
        let resolved = d.notes.iter().filter(|n| n.resolvable).all(|n| n.resolved)
            && d.notes.iter().any(|n| n.resolvable);
        let can_resolve = d.notes.iter().any(|n| n.resolvable) && !resolved;
        out.push(BruhThread {
            id: d.id,
            comment: first.id.to_string(),
            url: note_url(web_url, project, api, mr, first.id),
            resolved,
            outdated: false,
            can_resolve,
            can_reply: true,
            rule: marked.rule,
            path: if !marked.path.is_empty() {
                marked.path
            } else {
                pos_path
            },
            line: marked.line.or(pos_line),
            severity,
            title,
            replied,
            fixed_reply,
        });
    }
    out
}

pub(crate) async fn list_mr_threads(
    g: &GitLabClient,
    project: &str,
    mr: i64,
    web_url: &str,
) -> Result<Vec<BruhThread>> {
    let encoded = encode_project(project);
    let discussions: Vec<MrDiscussion> = g
        .get_all(&format!(
            "/projects/{encoded}/merge_requests/{mr}/discussions?per_page=100"
        ))
        .await
        .map_err(gitlab_error)?;
    Ok(bruh_gitlab_threads(
        discussions,
        web_url,
        project,
        &g.api,
        mr,
    ))
}

/// Maps each right-side line of a diff patch to `(old_line_if_context, old_path)`.
#[derive(Clone, Debug)]
pub(crate) struct DiffFileMap {
    pub old_path: String,
    pub new_path: String,
    /// new_line -> `Some(old_line)` for context lines (` `), `None` for added lines (`+`).
    pub lines: HashMap<i64, Option<i64>>,
}

pub(crate) fn parse_gitlab_diff(old_path: &str, new_path: &str, patch: &str) -> DiffFileMap {
    let mut lines = HashMap::new();
    let (mut left, mut right, mut in_hunk) = (0i64, 0i64, false);
    for l in patch.split('\n') {
        if l.starts_with("@@") {
            in_hunk = true;
            if let Some(i) = l.find('-') {
                let rest = &l[i + 1..];
                let end = rest.find([',', ' ', '@']).unwrap_or(rest.len());
                left = rest[..end].parse().unwrap_or(0);
            }
            if let Some(i) = l.find('+') {
                let rest = &l[i + 1..];
                let end = rest.find([',', ' ', '@']).unwrap_or(rest.len());
                right = rest[..end].parse().unwrap_or(0);
            }
        } else if !in_hunk {
        } else if l.starts_with('+') {
            lines.insert(right, None);
            right += 1;
        } else if l.starts_with('-') {
            left += 1;
        } else if l.starts_with(' ') {
            lines.insert(right, Some(left));
            left += 1;
            right += 1;
        }
    }
    DiffFileMap {
        old_path: if old_path.is_empty() {
            new_path.to_string()
        } else {
            old_path.to_string()
        },
        new_path: new_path.to_string(),
        lines,
    }
}

pub(crate) async fn list_mr_diffs(
    g: &GitLabClient,
    project: &str,
    mr: i64,
) -> Result<HashMap<String, DiffFileMap>> {
    let encoded = encode_project(project);
    let diffs: Vec<MrDiffFile> = g
        .get_all(&format!(
            "/projects/{encoded}/merge_requests/{mr}/diffs?per_page=100"
        ))
        .await
        .map_err(gitlab_error)?;
    let mut map = HashMap::new();
    for f in diffs {
        if !f.new_path.is_empty() {
            let parsed = parse_gitlab_diff(&f.old_path, &f.new_path, &f.diff);
            map.insert(f.new_path, parsed);
        }
    }
    Ok(map)
}

/// Posts a new diff discussion for a finding on a commentable line, returning its note URL.
pub(crate) async fn post_mr_finding_discussion(
    g: &GitLabClient,
    project: &str,
    mr: &MergeRequest,
    f: &Finding,
    files: &HashMap<String, DiffFileMap>,
    digest: &str,
) -> Option<Result<String>> {
    let file = files.get(&f.path)?;
    let line = f.line?;
    let old_line = *file.lines.get(&line)?;
    let base_sha = mr.base_sha();
    let start_sha = if !mr.diff_refs.start_sha.is_empty() {
        &mr.diff_refs.start_sha
    } else {
        base_sha
    };
    let head_sha = mr.head_sha();
    if base_sha.is_empty() || head_sha.is_empty() {
        return None;
    }
    let body = neutralize(&format!(
        "{}\n\n{}\n{}",
        finding_text(f, true),
        finding_marker(f),
        review_marker(head_sha, digest)
    ));
    let mut position = json!({
        "position_type": "text",
        "base_sha": base_sha,
        "start_sha": start_sha,
        "head_sha": head_sha,
        "old_path": file.old_path,
        "new_path": file.new_path,
        "new_line": line,
    });
    if let Some(ol) = old_line {
        position["old_line"] = json!(ol);
    }
    let encoded = encode_project(project);
    let path = format!("/projects/{encoded}/merge_requests/{}/discussions", mr.iid);
    let payload = json!({
        "body": body,
        "position": position,
    });
    let res = g
        .json::<MrDiscussion>(Method::POST, &path, Some(&payload))
        .await;
    Some(match res {
        Ok(disc) => {
            let nid = disc.notes.first().map_or(0, |n| n.id);
            Ok(note_url(&mr.web_url, project, &g.api, mr.iid, nid))
        }
        Err(e) => Err(gitlab_error(e)),
    })
}

/// Posts a one-line review note linking the summary and carrying the review marker so
/// re-posting the same report is idempotent.
pub(crate) async fn post_mr_review_note(
    g: &GitLabClient,
    project: &str,
    mr: &MergeRequest,
    rep: &Report,
    digest: &str,
    summary_url: &str,
    count: usize,
) -> Result<String> {
    let noun = if count == 1 { "finding" } else { "findings" };
    let body = neutralize(&format!(
        "bruh code review: {count} new {noun} on `{}` — see the [summary]({summary_url}).\n\n{}",
        short(&rep.target.head),
        review_marker(&rep.target.head, digest)
    ));
    let encoded = encode_project(project);
    let path = format!("/projects/{encoded}/merge_requests/{}/notes", mr.iid);
    let n: MrNote = g
        .json(Method::POST, &path, Some(&json!({"body": body})))
        .await
        .map_err(gitlab_error)?;
    Ok(note_url(&mr.web_url, project, &g.api, mr.iid, n.id))
}

pub(crate) fn find_already_posted_note<'a>(
    comments: &'a [IssueComment],
    head: &str,
    digest: &str,
) -> Option<&'a IssueComment> {
    let marker = review_marker(head, digest);
    comments
        .iter()
        .find(|c| is_bruh_review(&c.body) && c.body.contains(&marker))
}

/// Replies to and resolves each fixed/refuted discussion thread on GitLab.
pub(crate) async fn resolve_mr_threads(
    g: &GitLabClient,
    project: &str,
    mr: i64,
    fixed: &[&BruhThread],
    reply: &str,
    out: &mut String,
) -> usize {
    let encoded = encode_project(project);
    let mut resolved = 0;
    for t in fixed {
        if !t.can_resolve {
            *out += &format!("warning: this token may not resolve thread {}\n", t.id);
            continue;
        }
        if !t.fixed_reply && t.can_reply {
            let body = format!("{reply}\n\n<!-- bruh-code-review fixed -->");
            let path = format!(
                "/projects/{encoded}/merge_requests/{mr}/discussions/{}/notes",
                t.id
            );
            if let Err(e) = g
                .json::<MrNote>(Method::POST, &path, Some(&json!({"body": body})))
                .await
            {
                *out += &format!(
                    "warning: could not reply in thread {}: {}\n",
                    t.id,
                    gitlab_error(e)
                );
                continue;
            }
        }
        let path = format!(
            "/projects/{encoded}/merge_requests/{mr}/discussions/{}",
            t.id
        );
        match g
            .json::<Value>(Method::PUT, &path, Some(&json!({"resolved": true})))
            .await
        {
            Ok(_) => resolved += 1,
            Err(e) => {
                *out += &format!(
                    "warning: could not resolve thread {}: {}\n",
                    t.id,
                    gitlab_error(e)
                )
            }
        }
    }
    if resolved > 0 {
        *out += &format!("resolved {resolved} bruh threads: {reply}\n");
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gitlab_remote_urls() {
        assert_eq!(
            parse_remote_url("ssh://git@ssh.gitlab.example.com:2222/example-group/device-demo.git"),
            Some(GitLabLocator {
                host: Some("ssh.gitlab.example.com".into()),
                scheme: None,
                project: "example-group/device-demo".into(),
            })
        );
        assert_eq!(
            parse_remote_url("https://gitlab.example.com/example-group/sub/device-demo.git"),
            Some(GitLabLocator {
                host: Some("gitlab.example.com".into()),
                scheme: Some("https".into()),
                project: "example-group/sub/device-demo".into(),
            })
        );
        assert_eq!(
            parse_remote_url("git@gitlab.com:group/sub/repo.git"),
            Some(GitLabLocator {
                host: Some("gitlab.com".into()),
                scheme: None,
                project: "group/sub/repo".into(),
            })
        );
        assert_eq!(
            encode_project("example-group/sub/device-demo"),
            "example-group%2Fsub%2Fdevice-demo"
        );
    }

    #[test]
    fn parses_glab_cli_config_and_matches_ssh_host() {
        let cfg = "\
git_protocol: ssh
hosts:
    gitlab.com:
        api_protocol: https
        api_host: gitlab.com
        token: glpat-default
    gitlab.example.com:
        api_host: gitlab.example.com
        api_protocol: https
        git_protocol: ssh
        ssh_host: ssh.gitlab.example.com
        token: glpat-example-secret
";
        let hosts = parse_glab_config(cfg);
        assert_eq!(hosts.len(), 2);
        let m = match_glab_host(&hosts, "ssh.gitlab.example.com").unwrap();
        assert_eq!(m.host, "gitlab.example.com");
        assert_eq!(m.token.as_deref(), Some("glpat-example-secret"));
        let m2 = match_glab_host(&hosts, "gitlab.example.com").unwrap();
        assert_eq!(m2.token.as_deref(), Some("glpat-example-secret"));
    }

    #[test]
    fn parses_gitlab_diff_hunks() {
        let patch = "@@ -10,4 +10,5 @@\n context1\n-old\n+new1\n+new2\n context2";
        let m = parse_gitlab_diff("a.rs", "a.rs", patch);
        assert_eq!(m.lines.get(&10), Some(&Some(10)));
        assert_eq!(m.lines.get(&11), Some(&None));
        assert_eq!(m.lines.get(&12), Some(&None));
        assert_eq!(m.lines.get(&13), Some(&Some(12)));
    }

    #[test]
    fn detects_gitlab_without_claiming_github_enterprise_or_other_forges() {
        let no_env = |_: &str| None;
        let glab_hosts = vec![GlabHost {
            host: "git.internal.corp".into(),
            token: Some("tok".into()),
            ..GlabHost::default()
        }];

        // GitHub Enterprise, Codeberg, Bitbucket fall back to GitHub (false).
        assert!(!is_gitlab_with(
            None,
            Some("git@github.mycorp.com:org/repo.git"),
            &[],
            &no_env
        ));
        assert!(!is_gitlab_with(
            None,
            Some("git@codeberg.org:me/x.git"),
            &[],
            &no_env
        ));
        assert!(!is_gitlab_with(
            Some("https://github.mycorp.com/org/repo"),
            None,
            &[],
            &no_env
        ));

        // Positively identified GitLab hosts.
        assert!(is_gitlab_with(
            None,
            Some("ssh://git@ssh.gitlab.example.com:2222/group/proj.git"),
            &[],
            &no_env
        ));
        assert!(is_gitlab_with(
            None,
            Some("git@git.internal.corp:group/proj.git"),
            &glab_hosts,
            &no_env
        ));
        assert!(is_gitlab_with(
            Some("https://git.other.corp/g/p/-/merge_requests/1"),
            None,
            &[],
            &no_env
        ));

        // Env vars: GITLAB_HOST / CI_SERVER_URL -> GitLab; GITHUB_API_URL / GH_HOST -> GitHub.
        let gl_env = |k: &str| match k {
            "GITLAB_HOST" => Some("git.custom.corp".into()),
            _ => None,
        };
        assert!(is_gitlab_with(
            None,
            Some("git@git.custom.corp:group/proj.git"),
            &[],
            &gl_env
        ));
        let ghe_env = |k: &str| match k {
            "GITHUB_API_URL" => Some("https://git.custom.corp/api/v3".into()),
            "GITLAB_HOST" => Some("git.custom.corp".into()),
            _ => None,
        };
        assert!(!is_gitlab_with(
            None,
            Some("git@git.custom.corp:org/repo.git"),
            &glab_hosts,
            &ghe_env
        ));
    }

    #[test]
    fn resolves_env_tokens_only_for_matching_host() {
        let gl_com_token = |k: &str| match k {
            "GITLAB_TOKEN" => Some("glpat-secret".into()),
            _ => None,
        };
        let hosts = vec![GlabHost {
            host: "gitlab.example.com".into(),
            token: Some("glpat-example".into()),
            ..GlabHost::default()
        }];

        // Default GITLAB_TOKEN belongs to gitlab.com: accepted for gitlab.com and ssh.gitlab.com.
        let ok =
            GitLab::resolve_with(Some("gitlab.com"), Some("https"), &[], &gl_com_token).unwrap();
        assert_eq!(ok.api, "https://gitlab.com/api/v4");
        assert_eq!(ok.token, "glpat-secret");

        let ok_ssh =
            GitLab::resolve_with(Some("ssh.gitlab.com"), None, &[], &gl_com_token).unwrap();
        assert_eq!(ok_ssh.api, "https://gitlab.com/api/v4");
        assert_eq!(ok_ssh.token, "glpat-secret");

        // Never sent to another host without matching GITLAB_HOST / CI_SERVER_URL / GITLAB_API_URL.
        let err = GitLab::resolve_with(Some("evil.example"), Some("https"), &[], &gl_com_token)
            .unwrap_err()
            .to_string();
        assert!(err.contains("evil.example"), "{err}");

        // Self-hosted entry in glab-cli uses its own token rather than gitlab.com's env token.
        let self_hosted =
            GitLab::resolve_with(Some("gitlab.example.com"), None, &hosts, &gl_com_token).unwrap();
        assert_eq!(self_hosted.api, "https://gitlab.example.com/api/v4");
        assert_eq!(self_hosted.token, "glpat-example");

        // Binding via GITLAB_HOST allows the env token for that host, still rejects others.
        let bound_env = |k: &str| match k {
            "GITLAB_TOKEN" => Some("glpat-bound-host".into()),
            "GITLAB_HOST" => Some("gitlab.corp.com".into()),
            _ => None,
        };
        let corp = GitLab::resolve_with(Some("gitlab.corp.com"), None, &[], &bound_env).unwrap();
        assert_eq!(corp.token, "glpat-bound-host");
        assert!(GitLab::resolve_with(Some("evil.example"), None, &[], &bound_env).is_err());
    }

    #[test]
    fn tokens_go_only_to_an_https_api_on_their_own_host() {
        let hosts = vec![GlabHost {
            host: "gitlab.example.com".into(),
            token: Some("glpat-example".into()),
            ..GlabHost::default()
        }];
        // An API override on another host never receives glab's token for the remote.
        let elsewhere = |k: &str| match k {
            "GITLAB_API_URL" => Some("https://other.example/api/v4".into()),
            _ => None,
        };
        let err = GitLab::resolve_with(Some("gitlab.example.com"), None, &hosts, &elsewhere)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no GitLab token"), "{err}");
        // Plain HTTP is refused off loopback, even when glab says so.
        let insecure = vec![GlabHost {
            host: "gitlab.example.com".into(),
            api_protocol: Some("http".into()),
            token: Some("glpat-example".into()),
            ..GlabHost::default()
        }];
        let none = |_: &str| None;
        let err = GitLab::resolve_with(Some("gitlab.example.com"), None, &insecure, &none)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must use https"), "{err}");
    }

    #[tokio::test]
    async fn absolute_urls_on_another_host_never_get_the_token() {
        let client = gitlab_client(
            Some(&GitLab {
                api: "https://gitlab.example.com/api/v4".into(),
                token: "glpat-secret".into(),
                project: None,
            }),
            &GitLabLocator {
                host: None,
                scheme: None,
                project: "group/project".into(),
            },
        )
        .unwrap();
        let err = client
            .call::<Value>(Method::GET, "https://evil.example/api/v4/user", None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, CallError::Other(m) if m.contains("refusing to send")));
    }

    #[test]
    fn gitlab_threads_require_trailing_finding_and_review_markers() {
        let f = Finding {
            rule: "correctness/logic".into(),
            path: "a.rs".into(),
            line: Some(10),
            ..Finding::default()
        };
        let fm = finding_marker(&f);
        let rm = review_marker("abc", "def");
        let disc = |id: &str, body: String| MrDiscussion {
            id: id.into(),
            individual_note: false,
            notes: vec![MrNote {
                id: 1,
                body,
                system: false,
                resolvable: true,
                resolved: false,
                position: None,
            }],
        };

        let threads = bruh_gitlab_threads(
            vec![
                // Valid bruh discussion
                disc("valid", format!("**issue**\n\n{fm}\n{rm}")),
                // Quoted markers in a human discussion
                disc("quoted", format!("> {fm}\n> {rm}\n\nWhat about this?")),
                // Finding marker without review marker
                disc("no-review", format!("**issue**\n\n{fm}")),
                // Quoted finding marker before a trailing review marker
                disc("quoted-fm", format!("> {fm}\n\n{rm}")),
            ],
            "https://gitlab.example/g/p/-/merge_requests/1",
            "g/p",
            "https://gitlab.example/api/v4",
            1,
        );
        let ids: Vec<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["valid"]);
    }
}
