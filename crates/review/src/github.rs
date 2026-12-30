//! GitHub: the client, and the pieces of a pull request bruh writes — inline comments with
//! their finding markers, the one-line review of new findings, and the GraphQL documents.
//! What is posted when is `pr.rs`'s (RFC 0023).

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use regex::Regex;
use reqwest::Method;
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gofmt;
use crate::json::nullable;
use crate::model::{Finding, Report, short};
use crate::pr::IssueComment;
use crate::target::{git, run_cmd};
use crate::{Error, Result};

pub(crate) const MARKER_PREFIX: &str = "<!-- bruh-code-review ";
/// With fewer GraphQL points left than this, progress edits are skipped.
const POINTS_FLOOR: i64 = 200;

/// Where and as whom to reach GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHub {
    /// The REST API root, `https://api.github.com` or a GitHub Enterprise Server's `/api/v3`.
    pub api: String,
    /// The GraphQL endpoint; derived from `api` when `None`.
    pub graphql: Option<String>,
    pub token: String,
    /// The repository (owner/name) when nothing else names it, as CI's `GITHUB_REPOSITORY`.
    pub repository: Option<String>,
}

impl GitHub {
    /// From the environment: an explicit `GH_TOKEN` or `GITHUB_TOKEN` first, else
    /// `gh auth token --hostname <host>` for the API's own host; `GITHUB_API_URL`,
    /// `GITHUB_GRAPHQL_URL` and `GITHUB_REPOSITORY`.
    pub fn from_env() -> Result<GitHub> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let api = env("GITHUB_API_URL")
            .map(|a| a.trim_end_matches('/').to_string())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| "https://api.github.com".to_string());
        let token = match env("GH_TOKEN").or_else(|| env("GITHUB_TOKEN")) {
            Some(t) => t,
            None => {
                let host = gh_host(&api)?;
                let out = run_cmd(None, "gh", &["auth", "token", "--hostname", &host]).map_err(
                    |e| {
                        Error::from(format!(
                            "no GitHub token for {host}: set GH_TOKEN or GITHUB_TOKEN, or log in with gh ({e})"
                        ))
                    },
                )?;
                String::from_utf8_lossy(&out).trim().to_string()
            }
        };
        Ok(GitHub {
            api,
            graphql: env("GITHUB_GRAPHQL_URL"),
            token,
            repository: env("GITHUB_REPOSITORY"),
        })
    }
}

/// The host `gh` keeps the login for an API root under: `github.com` for
/// `api.github.com`, the server's own host for GitHub Enterprise Server.
pub(crate) fn gh_host(api: &str) -> Result<String> {
    let host = endpoint_host(api, "GitHub API")?;
    Ok(if host == "api.github.com" {
        "github.com".into()
    } else {
        host
    })
}

/// The host of an API endpoint a token is sent to: HTTPS, or plain HTTP only
/// on a loopback host (local test servers).
pub(crate) fn endpoint_host(url: &str, what: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| Error::from(format!("{what} URL is not a valid URL: {url}")))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| Error::from(format!("{what} URL has no host: {url}")))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match parsed.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err(Error::from(format!("{what} URL must use https: {url}"))),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::from(format!(
            "{what} URL must not contain credentials"
        )));
    }
    Ok(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// The repository CI names, when no `GitHub` was given.
pub(crate) fn env_repository(gh: Option<&GitHub>) -> Option<String> {
    match gh {
        Some(g) => g.repository.clone(),
        None => std::env::var("GITHUB_REPOSITORY").ok(),
    }
}

pub(crate) fn github(gh: Option<&GitHub>) -> Result<Client> {
    let g = match gh {
        Some(g) => g.clone(),
        None => GitHub::from_env()?,
    };
    let graphql = match &g.graphql {
        Some(u) if !u.is_empty() => u.clone(),
        // GitHub Enterprise Server
        _ => match g.api.strip_suffix("/api/v3") {
            Some(host) => format!("{host}/api/graphql"),
            None => format!("{}/graphql", g.api),
        },
    };
    // The token goes to the API's host and nowhere else.
    let host = endpoint_host(&g.api, "GitHub API")?;
    if endpoint_host(&graphql, "GitHub GraphQL")? != host {
        return Err(Error::from(format!(
            "GitHub GraphQL URL {graphql} is not on the API's host {host}"
        )));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("bruh-review")
        .build()
        .map_err(|e| Error::from(e.to_string()))?;
    Ok(Client {
        api: g.api,
        graphql,
        host,
        token: g.token,
        http,
        remaining: AtomicI64::new(i64::MAX),
    })
}

fn remote_repo() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"github\.com[:/]+([^/]+/[^/]+?)(?:\.git)?/?$").unwrap())
}

/// Picks the repository: the caller's, the report's, CI's, then the origin remote's.
pub(crate) fn repo_for(
    given: Option<&str>,
    rep: &Report,
    ci: Option<&str>,
    root: Option<&Path>,
) -> Result<String> {
    for r in [given, Some(rep.target.repo.as_str()), ci]
        .into_iter()
        .flatten()
    {
        if !r.is_empty() {
            return Ok(r.to_string());
        }
    }
    if let Ok(out) = git(root, &["remote", "get-url", "origin"])
        && let Some(c) = remote_repo().captures(out.trim())
    {
        return Ok(c[1].to_string());
    }
    Err(Error::from(
        "cannot tell the repository: pass --repo owner/name",
    ))
}

pub(crate) struct Client {
    api: String,
    graphql: String,
    /// The one host the token is sent to.
    host: String,
    token: String,
    http: reqwest::Client,
    /// GraphQL points left, as the last read saw them.
    remaining: AtomicI64,
}

/// A failed GitHub call.
#[derive(Debug)]
pub(crate) enum CallError {
    /// An HTTP status GitHub answered with.
    Api {
        status: u16,
        body: String,
    },
    /// The errors of a GraphQL answer.
    Graphql(Vec<GraphqlError>),
    /// A primary or secondary rate limit.
    Limited(String),
    Other(String),
}

impl CallError {
    fn is_graphql(&self, kind: &str) -> bool {
        matches!(self, CallError::Graphql(errors) if errors.iter().all(|e| e.kind == kind))
    }

    /// GitHub rejected what was sent, as REST's 422.
    pub(crate) fn is_unprocessable(&self) -> bool {
        self.is_graphql("UNPROCESSABLE")
    }

    pub(crate) fn is_not_found(&self) -> bool {
        self.is_graphql("NOT_FOUND")
    }

    pub(crate) fn is_limited(&self) -> bool {
        matches!(self, CallError::Limited(_))
    }
}

impl From<CallError> for Error {
    fn from(e: CallError) -> Error {
        match e {
            CallError::Api { status, body } => Error::from(format!("GitHub API {status}: {body}")),
            CallError::Graphql(errors) => Error::from(graphql_message(&errors)),
            CallError::Limited(m) | CallError::Other(m) => Error::from(m),
        }
    }
}

fn graphql_message(errors: &[GraphqlError]) -> String {
    let msgs: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
    format!("GitHub GraphQL: {}", msgs.join("; "))
}

/// The error for a rate-limit answer, naming the limit and when to come back.
pub(crate) fn limited(api: &str, headers: &HeaderMap, message: &str) -> CallError {
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok())
    };
    let retry = number("retry-after");
    let secondary = retry.is_some()
        || message.contains("secondary rate limit")
        || message.contains("abuse detection");
    let kind = if secondary { "secondary" } else { "primary" };
    let reset = match (retry, number("x-ratelimit-reset")) {
        (Some(s), _) => format!("retry after {s} s"),
        (None, _) if secondary => "retry after a few minutes".to_string(),
        (None, Some(at)) => format!("resets at {}", gofmt::rfc3339(at)),
        (None, None) => "reset time unknown".to_string(),
    };
    CallError::Limited(format!(
        "GitHub {api} {kind} rate limit exceeded, {reset}: {message}"
    ))
}

pub(crate) fn rate_limited(status: u16, headers: &HeaderMap, body: &str) -> bool {
    status == 429
        || status == 403
            && (headers.contains_key("retry-after")
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|v| v == "0")
                || body.to_ascii_lowercase().contains("rate limit"))
}

impl Client {
    fn note_rate_limit(&self, limit: Option<RateLimit>) {
        if let Some(limit) = limit {
            self.remaining.store(limit.remaining, Ordering::Relaxed);
        }
    }

    pub(crate) fn few_points_left(&self) -> bool {
        self.remaining.load(Ordering::Relaxed) < POINTS_FLOOR
    }

    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(HeaderMap, T), CallError> {
        let url = if path.starts_with("http") {
            if endpoint_host(path, "GitHub").ok().as_deref() != Some(self.host.as_str()) {
                return Err(CallError::Other(format!(
                    "refusing to send the GitHub token to {path}: not on {}",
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
            .header("Accept", "application/vnd.github+json")
            .header("Authorization", format!("Bearer {}", self.token))
            .header("X-GitHub-Api-Version", "2022-11-28");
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
            let body = String::from_utf8_lossy(&data).trim().to_string();
            if rate_limited(status, &headers, &body) {
                let api = if url == self.graphql {
                    "GraphQL"
                } else {
                    "REST"
                };
                return Err(limited(api, &headers, &body));
            }
            return Err(CallError::Api { status, body });
        }
        // 204 No Content (a deletion) reads as null.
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

    /// Follows Link pagination and returns the items of every page, in order.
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
                .and_then(|l| l.to_str().ok())
                .and_then(next_page)
                .unwrap_or_default();
        }
        Ok(all)
    }

    /// The whole answer, data and errors; a rate limit is an error.
    pub(crate) async fn graphql_answer<T: DeserializeOwned>(
        &self,
        query: &str,
        vars: Value,
    ) -> Result<GraphqlResponse<T>, CallError> {
        let (headers, resp): (_, GraphqlResponse<T>) = self
            .call(
                Method::POST,
                &self.graphql,
                Some(&json!({"query": query, "variables": vars})),
            )
            .await?;
        if let Some(e) = resp.errors.iter().find(|e| {
            matches!(e.kind.as_str(), "RATE_LIMITED" | "RATE_LIMIT")
                || e.message.contains("secondary rate limit")
        }) {
            return Err(limited("GraphQL", &headers, &e.message));
        }
        Ok(resp)
    }

    pub(crate) async fn graphql<T: DeserializeOwned + Default>(
        &self,
        query: &str,
        vars: Value,
    ) -> Result<T, CallError> {
        let resp = self.graphql_answer::<T>(query, vars).await?;
        if !resp.errors.is_empty() {
            return Err(CallError::Graphql(resp.errors));
        }
        Ok(resp.data.unwrap_or_default())
    }
}

/// A GraphQL answer. GitHub answers a query it rejects with status 200 and `errors`.
#[derive(Deserialize, Debug)]
pub(crate) struct GraphqlResponse<T> {
    pub data: Option<T>,
    #[serde(default = "Vec::new", deserialize_with = "nullable")]
    pub errors: Vec<GraphqlError>,
}

#[derive(Deserialize, Default, Debug)]
pub(crate) struct GraphqlError {
    #[serde(default, rename = "type", deserialize_with = "nullable")]
    pub kind: String,
    #[serde(default, deserialize_with = "nullable")]
    pub message: String,
}

impl<T: Default> GraphqlResponse<T> {
    /// The data, or the errors as one error.
    #[cfg(test)]
    pub(crate) fn into_data(self) -> Result<T> {
        if !self.errors.is_empty() {
            return Err(Error::from(graphql_message(&self.errors)));
        }
        Ok(self.data.unwrap_or_default())
    }
}

/// The next page's URL in a `Link` header.
pub(crate) fn next_page(link: &str) -> Option<String> {
    next_link().captures(link).map(|c| c[1].to_string())
}

fn next_link() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"<([^>]+)>;[\t\n\f\r ]*rel="next""#).unwrap())
}

/// Maps each right-side line in a file's patch to its hunk number.
pub(crate) fn commentable(patch: &str) -> HashMap<i64, i64> {
    let mut lines = HashMap::new();
    let (mut right, mut hunk) = (0i64, 0i64);
    for l in patch.split('\n') {
        if l.starts_with("@@") {
            hunk += 1;
            // @@ -a,b +c,d @@
            if let Some(i) = l.find('+') {
                let rest = &l[i + 1..];
                let end = rest.find([',', ' ', '@']).unwrap_or(rest.len());
                right = rest[..end].parse().unwrap_or(0);
            }
        } else if hunk == 0 {
        } else if l.starts_with('+') || l.starts_with(' ') {
            lines.insert(right, hunk);
            right += 1;
        }
        // "-" and "\" lines are not on the right side; an empty string is the final newline.
    }
    lines
}

// Code spans are not exempt: a workflow matching "@claude" in a comment body sees through backticks.
fn mention() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(^|[^A-Za-z0-9_])@([A-Za-z0-9])").unwrap())
}

/// Stops @name from pinging people or starting bots (the zero-width space breaks the mention).
pub(crate) fn neutralize(s: &str) -> String {
    let mut s = s.to_string();
    loop {
        let next = mention().replace_all(&s, "${1}@\u{200b}${2}").into_owned();
        if next == s {
            return s;
        }
        s = next;
    }
}

#[cfg(test)]
#[path = "tests/markdown.rs"]
mod markdown;

pub(crate) fn badge(sev: &str) -> String {
    let label = sev.to_uppercase();
    let color = match sev {
        "blocker" => "red",
        "high" => "orange",
        "medium" => "yellow",
        "low" | "nit" => "lightgrey",
        _ => "",
    };
    format!(
        "<sub><sub>![{label}](https://img.shields.io/badge/{label}-{color}?style=flat)</sub></sub>"
    )
}

/// GitHub parses Markdown inside details only with blank lines around the body.
/// Summary labels are HTML text, not Markdown or trusted markup.
pub(crate) fn markdown_details(summary: &str, body: &str) -> String {
    let summary = summary
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;");
    format!("<details>\n<summary>{summary}</summary>\n\n{body}\n\n</details>")
}

/// Error text is literal, including provider messages that contain Markdown.
/// Choose a fence longer than any embedded backtick run so nothing escapes it.
pub(crate) fn fenced_text(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    format!("{fence}text\n{text}\n{fence}")
}

pub(crate) fn finding_text(f: &Finding, heading: bool) -> String {
    let mut b = String::new();
    let status = if f.status == "unverified" {
        " (unverified)"
    } else {
        ""
    };
    if heading {
        b += &format!("**{} {}{status}**\n\n", badge(&f.severity), f.title);
    }
    b += &format!("{}\n\n**Fix:**\n\n{}", f.body, f.fix);
    for (label, text) in [("Evidence", &f.evidence), ("Verification", &f.verification)] {
        if !text.trim().is_empty() {
            b += &format!("\n\n{}", markdown_details(label, text));
        }
    }
    b += &format!("\n\n`{}` · lens {} · {}", f.rule, f.lenses.join(", "), f.id);
    neutralize(&b)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub path: String,
    pub line: i64,
    pub side: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub start_line: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_side: String,
    pub body: String,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub commit_id: String,
    pub event: String,
    pub body: String,
    #[serde(default)]
    pub comments: Vec<ReviewComment>,
}

/// Ends every inline comment: what the finding is about, so its thread is matched without
/// parsing the comment's text. A path is percent-encoded where it could end the comment
/// or split the fields (`%`, whitespace, `>`).
pub(crate) fn finding_marker(f: &Finding) -> String {
    let line = f.line.map(|l| l.to_string()).unwrap_or_default();
    format!(
        "{FINDING_PREFIX}rule={} path={} line={line} -->",
        encode(&f.rule),
        encode(&f.path)
    )
}

pub(crate) const FINDING_PREFIX: &str = "<!-- bruh-finding ";

fn encode(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '%' | '>' | ' ' | '\t' | '\n' | '\r' => out += &format!("%{:02X}", c as u32),
            c => out.push(c),
        }
    }
    out
}

fn decode(s: &str) -> String {
    // A mention in a path was broken with a zero-width space (`neutralize`).
    let s = s.replace('\u{200b}', "");
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a finding marker says: rule, path and line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MarkedFinding {
    pub rule: String,
    pub path: String,
    pub line: Option<i64>,
}

pub(crate) fn parse_finding_marker(body: &str) -> Option<MarkedFinding> {
    let line = body.trim_end().rsplit('\n').next()?.trim();
    let rest = line.strip_prefix(FINDING_PREFIX)?.strip_suffix("-->")?;
    let mut m = MarkedFinding {
        rule: String::new(),
        path: String::new(),
        line: None,
    };
    for field in rest.split_whitespace() {
        match field.split_once('=') {
            Some(("rule", v)) => m.rule = decode(v),
            Some(("path", v)) => m.path = decode(v),
            Some(("line", v)) => m.line = decode(v).parse().ok(),
            _ => {}
        }
    }
    (!m.rule.is_empty()).then_some(m)
}

/// The inline comment for an open finding on a commentable line of the PR's diff.
pub(crate) fn inline_comment(
    f: &Finding,
    files: &HashMap<String, HashMap<i64, i64>>,
) -> Option<ReviewComment> {
    let hunks = files.get(&f.path)?;
    let line = f.line?;
    let h = hunks.get(&line)?;
    let mut c = ReviewComment {
        path: f.path.clone(),
        line,
        side: "RIGHT".into(),
        start_line: 0,
        start_side: String::new(),
        body: neutralize(&format!(
            "{}\n\n{}",
            finding_text(f, true),
            finding_marker(f)
        )),
    };
    if let Some(s) = f.start_line.filter(|&s| s < line)
        && hunks.get(&s) == Some(h)
    {
        c.start_line = s;
        c.start_side = "RIGHT".into();
    }
    Some(c)
}

/// A review of new findings: one line pointing at the summary, and the inline comments.
pub(crate) fn build_review(
    rep: &Report,
    digest: &str,
    summary_url: &str,
    comments: Vec<ReviewComment>,
) -> ReviewRequest {
    let n = comments.len();
    let noun = if n == 1 { "finding" } else { "findings" };
    let body = format!(
        "bruh code review: {n} new {noun} on `{}` — see the [summary]({summary_url}).\n\n{}",
        short(&rep.target.head),
        review_marker(&rep.target.head, digest)
    );
    ReviewRequest {
        commit_id: rep.target.head.clone(),
        event: "COMMENT".into(),
        body: neutralize(&body),
        comments,
    }
}

/// Ends a review's body and identifies the exact report it posts: post looks for it to
/// stay idempotent, and threads are told to be bruh's by it.
pub(crate) fn review_marker(head: &str, digest: &str) -> String {
    format!("{MARKER_PREFIX}sha={head} report={digest} -->")
}

/// A bruh review's body ends with its marker; a person quoting one does not.
pub(crate) fn is_bruh_review(body: &str) -> bool {
    let tail = body.trim_end();
    tail.ends_with("-->")
        && tail
            .rsplit('\n')
            .next()
            .is_some_and(|l| l.trim_start().starts_with(&format!("{MARKER_PREFIX}sha=")))
}

/// A review of a pull request.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct PostedReview {
    #[serde(deserialize_with = "nullable")]
    pub body: String,
    #[serde(deserialize_with = "nullable")]
    pub url: String,
    /// `PENDING` for the viewer's own unsubmitted review.
    #[serde(deserialize_with = "nullable")]
    pub state: String,
}

/// A file of `GET pulls/{n}/files`; `patch` is absent for a binary or huge diff.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct PrFile {
    #[serde(deserialize_with = "nullable")]
    pub filename: String,
    #[serde(deserialize_with = "nullable")]
    pub patch: String,
}

/// The answer to `POST /statuses/{sha}`.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct CommitStatus {
    #[serde(deserialize_with = "nullable")]
    pub state: String,
    #[serde(deserialize_with = "nullable")]
    pub context: String,
}

// GraphQL: the review threads, the live finding list.

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct PageInfo {
    #[serde(deserialize_with = "nullable")]
    pub has_next_page: bool,
    /// GitHub sends `null` for an empty connection.
    #[serde(deserialize_with = "nullable")]
    pub end_cursor: String,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
#[serde(bound(deserialize = "T: Deserialize<'de> + Default"))]
pub(crate) struct Page<T> {
    #[serde(deserialize_with = "nullable")]
    pub page_info: PageInfo,
    #[serde(deserialize_with = "nullable")]
    pub nodes: Vec<T>,
}

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub(crate) struct ReviewBody {
    #[serde(deserialize_with = "nullable")]
    pub body: String,
}

/// A comment of a review thread in `READ_QUERY`.
#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ThreadComment {
    #[serde(deserialize_with = "nullable")]
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub body: String,
    #[serde(deserialize_with = "nullable")]
    pub url: String,
    #[serde(deserialize_with = "nullable")]
    pub pull_request_review: ReviewBody,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ThreadComments {
    /// Every comment in the thread, also those past the listed ones.
    #[serde(deserialize_with = "nullable")]
    pub total_count: i64,
    #[serde(deserialize_with = "nullable")]
    pub nodes: Vec<ThreadComment>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Thread {
    #[serde(deserialize_with = "nullable")]
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub is_resolved: bool,
    #[serde(deserialize_with = "nullable")]
    pub is_outdated: bool,
    #[serde(deserialize_with = "nullable")]
    pub viewer_can_resolve: bool,
    #[serde(deserialize_with = "nullable")]
    pub viewer_can_reply: bool,
    #[serde(deserialize_with = "nullable")]
    pub path: String,
    /// `null` once the thread is outdated.
    pub line: Option<i64>,
    pub original_line: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub comments: ThreadComments,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct RateLimit {
    #[serde(deserialize_with = "nullable")]
    pub remaining: i64,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct PullRequestData {
    #[serde(deserialize_with = "nullable")]
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub head_ref_oid: String,
    #[serde(deserialize_with = "nullable")]
    pub base_ref_oid: String,
    pub comments: Option<Page<IssueComment>>,
    pub reviews: Option<Page<PostedReview>>,
    pub review_threads: Option<Page<Thread>>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct RepositoryData {
    #[serde(deserialize_with = "nullable")]
    pub pull_request: PullRequestData,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ReadData {
    /// `null` on a GitHub Enterprise Server without rate limits.
    pub rate_limit: Option<RateLimit>,
    #[serde(deserialize_with = "nullable")]
    pub repository: RepositoryData,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct CommentData {
    pub rate_limit: Option<RateLimit>,
    pub node: Option<IssueComment>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AddedComment {
    #[serde(deserialize_with = "nullable")]
    pub add_comment: CommentEdgeData,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct CommentEdgeData {
    #[serde(deserialize_with = "nullable")]
    pub comment_edge: CommentEdge,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct CommentEdge {
    #[serde(deserialize_with = "nullable")]
    pub node: IssueComment,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct UpdatedComment {
    #[serde(deserialize_with = "nullable")]
    pub update_issue_comment: UpdatedCommentData,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct UpdatedCommentData {
    #[serde(deserialize_with = "nullable")]
    pub issue_comment: IssueComment,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AddedReview {
    #[serde(deserialize_with = "nullable")]
    pub add_pull_request_review: AddedReviewData,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AddedReviewData {
    #[serde(deserialize_with = "nullable")]
    pub pull_request_review: PostedReview,
}

/// The answer to `FINISH_THREAD_MUTATION`: GitHub runs the resolve even when the reply
/// before it failed, and can fail a reply with a `null` comment and no error.
#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct FinishedThread {
    pub add_pull_request_review_thread_reply: Option<ReplyData>,
    pub resolve_review_thread: Option<ResolveData>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct ReplyData {
    pub comment: Option<ReplyComment>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct ReplyComment {
    #[serde(deserialize_with = "nullable")]
    pub state: String,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct ResolveData {
    #[serde(deserialize_with = "nullable")]
    pub thread: ResolvedThread,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ResolvedThread {
    #[serde(deserialize_with = "nullable")]
    pub is_resolved: bool,
}

/// The pull request, and each connection asked for, from its cursor.
pub(crate) const READ_QUERY: &str = "query($owner: String!, $name: String!, $pr: Int!, $comments: Boolean!, $commentsAfter: String, $reviews: Boolean!, $reviewsAfter: String, $threads: Boolean!, $threadsAfter: String) {
  rateLimit { remaining resetAt }
  repository(owner: $owner, name: $name) { pullRequest(number: $pr) {
    id headRefOid baseRefOid
    comments(first: 100, after: $commentsAfter) @include(if: $comments) {
      pageInfo { hasNextPage endCursor }
      nodes { id databaseId body url } }
    reviews(first: 100, after: $reviewsAfter) @include(if: $reviews) {
      pageInfo { hasNextPage endCursor }
      nodes { body url state } }
    reviewThreads(first: 100, after: $threadsAfter) @include(if: $threads) {
      pageInfo { hasNextPage endCursor }
      nodes { id isResolved isOutdated viewerCanResolve viewerCanReply path line originalLine
        comments(first: 50) { totalCount
          nodes { id body url pullRequestReview { body } } } }
    } } } }";

/// One issue comment: what a run that waits, or updates its progress, looks at.
pub(crate) const COMMENT_QUERY: &str = "query($id: ID!) {
  rateLimit { remaining resetAt }
  node(id: $id) { ... on IssueComment { id databaseId body url } } }";

pub(crate) const ADD_COMMENT_MUTATION: &str = "mutation($subject: ID!, $body: String!) {
  addComment(input: {subjectId: $subject, body: $body}) { commentEdge { node { id databaseId url } } } }";

pub(crate) const UPDATE_COMMENT_MUTATION: &str = "mutation($id: ID!, $body: String!) {
  updateIssueComment(input: {id: $id, body: $body}) { issueComment { id databaseId url } } }";

pub(crate) const DELETE_COMMENT_MUTATION: &str = "mutation($id: ID!) {
  deleteIssueComment(input: {id: $id}) { clientMutationId } }";

pub(crate) const ADD_REVIEW_MUTATION: &str = "mutation($input: AddPullRequestReviewInput!) {
  addPullRequestReview(input: $input) { pullRequestReview { url } } }";

pub(crate) const FINISH_THREAD_MUTATION: &str = "mutation($id: ID!, $body: String!, $reply: Boolean!) {
  addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $id, body: $body}) @include(if: $reply) { comment { url state } }
  resolveReviewThread(input: {threadId: $id}) { thread { isResolved } } }";

/// Every GraphQL document the client sends, by name. Each has a recorded response in
/// `tests/contract/`; the recorder (`contract/record.sh`) reads them from here.
#[doc(hidden)]
pub const GRAPHQL_DOCUMENTS: &[(&str, &str)] = &[
    ("read_query", READ_QUERY),
    ("comment_query", COMMENT_QUERY),
    ("add_comment_mutation", ADD_COMMENT_MUTATION),
    ("update_comment_mutation", UPDATE_COMMENT_MUTATION),
    ("delete_comment_mutation", DELETE_COMMENT_MUTATION),
    ("add_review_mutation", ADD_REVIEW_MUTATION),
    ("finish_thread_mutation", FINISH_THREAD_MUTATION),
];

/// Which of the pull request's connections to read.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Want {
    pub comments: bool,
    pub reviews: bool,
    pub threads: bool,
}

impl Want {
    pub(crate) const ALL: Want = Want {
        comments: true,
        reviews: true,
        threads: true,
    };
    pub(crate) const COMMENTS: Want = Want {
        comments: true,
        reviews: false,
        threads: false,
    };
    pub(crate) const THREADS: Want = Want {
        comments: false,
        reviews: false,
        threads: true,
    };
}

/// A pull request as one read saw it, every page of what was asked for.
#[derive(Default, Debug)]
pub(crate) struct PullRequest {
    pub id: String,
    pub head: String,
    pub base: String,
    pub comments: Vec<IssueComment>,
    pub reviews: Vec<PostedReview>,
    pub threads: Vec<Thread>,
}

fn take<T>(page: Option<Page<T>>, into: &mut Vec<T>, more: &mut bool, after: &mut Value) {
    let Some(page) = page else {
        *more = false;
        return;
    };
    into.extend(page.nodes);
    let info = page.page_info;
    *more = info.has_next_page && !info.end_cursor.is_empty();
    if *more {
        *after = Value::String(info.end_cursor);
    }
}

pub(crate) async fn read_pull_request(
    g: &Client,
    repo: &str,
    pr: i64,
    mut want: Want,
) -> Result<PullRequest> {
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(Error::from(format!(
            "repository {} is not owner/name",
            crate::gofmt::quote(repo)
        )));
    };
    let mut out = PullRequest::default();
    let (mut comments, mut reviews, mut threads) = (Value::Null, Value::Null, Value::Null);
    while want.comments || want.reviews || want.threads {
        let vars = json!({"owner": owner, "name": name, "pr": pr,
            "comments": want.comments, "commentsAfter": comments,
            "reviews": want.reviews, "reviewsAfter": reviews,
            "threads": want.threads, "threadsAfter": threads});
        let data: ReadData = g.graphql(READ_QUERY, vars).await?;
        g.note_rate_limit(data.rate_limit);
        let p = data.repository.pull_request;
        out.id = p.id;
        out.head = p.head_ref_oid;
        out.base = p.base_ref_oid;
        take(
            p.comments,
            &mut out.comments,
            &mut want.comments,
            &mut comments,
        );
        take(p.reviews, &mut out.reviews, &mut want.reviews, &mut reviews);
        take(
            p.review_threads,
            &mut out.threads,
            &mut want.threads,
            &mut threads,
        );
    }
    Ok(out)
}

/// One issue comment by node id; `None` once it is deleted.
pub(crate) async fn read_comment(g: &Client, id: &str) -> Result<Option<IssueComment>> {
    match g
        .graphql::<CommentData>(COMMENT_QUERY, json!({"id": id}))
        .await
    {
        Ok(data) => {
            g.note_rate_limit(data.rate_limit);
            Ok(data.node.filter(|c| !c.node_id.is_empty()))
        }
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    #[test]
    fn the_token_host_comes_from_the_api_and_must_be_https() {
        assert_eq!(gh_host("https://api.github.com").unwrap(), "github.com");
        assert_eq!(
            gh_host("https://ghe.example.com/api/v3").unwrap(),
            "ghe.example.com"
        );
        assert!(gh_host("http://ghe.example.com/api/v3").is_err());
        assert!(gh_host("https://user:pw@ghe.example.com/api/v3").is_err());
        assert_eq!(
            endpoint_host("http://127.0.0.1:8080", "test").unwrap(),
            "127.0.0.1:8080"
        );
    }

    #[test]
    fn graphql_must_be_on_the_apis_host() {
        let gh = |graphql: &str| GitHub {
            api: "https://ghe.example.com/api/v3".into(),
            graphql: Some(graphql.into()),
            token: "secret".into(),
            repository: None,
        };
        assert!(github(Some(&gh("https://ghe.example.com/api/graphql"))).is_ok());
        let err = github(Some(&gh("https://evil.example/graphql")))
            .err()
            .unwrap();
        assert!(err.to_string().contains("not on the API's host"), "{err}");
        assert!(github(Some(&gh("http://ghe.example.com/api/graphql"))).is_err());
    }

    #[tokio::test]
    async fn absolute_urls_on_another_host_never_get_the_token() {
        let client = github(Some(&GitHub {
            api: "https://api.github.com".into(),
            graphql: None,
            token: "secret".into(),
            repository: None,
        }))
        .unwrap();
        let err = client
            .call::<Value>(Method::GET, "https://evil.example/repos", None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, CallError::Other(m) if m.contains("refusing to send")));
    }
}
