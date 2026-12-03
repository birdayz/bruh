//! Fixtures shared by the tests ported from the Go tool: repositories, results, plans, and
//! a fake GitHub on a local port. Other crates' tests get the fake GitHub with the
//! `testutil` feature.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::github::{ReviewComment, ReviewRequest};
use crate::model::{Assignment, FindingInput, LensResult, NotReviewed, Report, ResultScope, Run};
use crate::plan::{PlanOptions, plan};
use crate::target::TargetSpec;
use crate::{GitHub, GitLab, Tooling, gofmt, read_json};

/// The directory the core lenses and schemas come from: this crate's.
pub(crate) fn skill_dir() -> PathBuf {
    gofmt::clean(Path::new(env!("CARGO_MANIFEST_DIR")))
}

pub(crate) fn tooling() -> Tooling {
    Tooling::skill(&skill_dir())
}

pub(crate) fn git_t(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs([
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@t"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@t"),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(crate) fn write(dir: &Path, path: &str, text: &str) {
    let full = dir.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

/// A repository with a base commit and one change to review: its directory and head.
pub(crate) fn new_repo() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git_t(dir, &["init", "-q", "-b", "main"]);
    write(
        dir,
        "pkg/client/a.go",
        "package client\n\nfunc A() int { return 1 }\n",
    );
    write(dir, "README.md", "hello\n");
    git_t(dir, &["add", "."]);
    git_t(dir, &["commit", "-q", "-m", "base"]);
    write(
        dir,
        "pkg/client/a.go",
        "package client\n\n// A returns two.\nfunc A() int { return 2 }\n",
    );
    write(
        dir,
        ".bruh/review/config.yaml",
        "combine_core_below_lines: 300\n",
    );
    write(
        dir,
        ".bruh/review/client.md",
        "---\nlens: client\napplies: [\"pkg/client/**\"]\nreferences: [the client spec]\n---\nClient rules.\n\n### client/spec — Matches the spec\nSeverity: high\nCheck: it matches.\n",
    );
    git_t(dir, &["add", "."]);
    git_t(
        dir,
        &[
            "commit",
            "-q",
            "-m",
            "Return two from A\n\nBecause the spec says so.",
        ],
    );
    let head = git_t(dir, &["rev-parse", "HEAD"]);
    (tmp, head)
}

pub(crate) fn commit(rev: &str) -> TargetSpec {
    TargetSpec::Commit {
        commit: rev.to_string(),
    }
}

pub(crate) fn range(r: &str) -> TargetSpec {
    TargetSpec::Range {
        range: r.to_string(),
    }
}

pub(crate) fn worktree(base: &str) -> TargetSpec {
    TargetSpec::Worktree {
        base: Some(base.to_string()),
    }
}

pub(crate) fn opts(repo: &Path, target: TargetSpec, out: &Path) -> PlanOptions {
    let mut o = PlanOptions::new(repo, target, tooling());
    o.out = Some(out.to_path_buf());
    o
}

/// Plans `target` in a new run directory and returns it with its run.json.
pub(crate) fn init(o: PlanOptions) -> (PathBuf, Run) {
    let out = o.out.clone().unwrap();
    plan(&o).unwrap_or_else(|e| panic!("init failed: {e}"));
    let run = read_run(&out);
    (out, run)
}

pub(crate) fn read_run(out: &Path) -> Run {
    read_json(&out.join("run.json")).unwrap()
}

pub(crate) fn read_report(out: &Path) -> Report {
    read_json(&out.join("report.json")).unwrap()
}

pub(crate) fn names(a: &[Assignment]) -> Vec<String> {
    a.iter().map(|a| a.name.clone()).collect()
}

pub(crate) fn lens_result(a: &Assignment, reviewed: &str, findings: &[FindingInput]) -> Vec<u8> {
    serde_json::to_vec(&LensResult {
        lens: a.name.clone(),
        reviewed: reviewed.to_string(),
        scope: ResultScope {
            reviewed: a.scope.clone(),
            not_reviewed: Vec::<NotReviewed>::new(),
        },
        summary: "Checked it.".to_string(),
        findings: findings.to_vec(),
    })
    .unwrap()
}

/// A finding with body, evidence and fix filled in.
pub(crate) fn finding(
    rule: &str,
    severity: &str,
    path: &str,
    line: Option<i64>,
    title: &str,
) -> FindingInput {
    FindingInput {
        rule: rule.into(),
        severity: severity.into(),
        path: path.into(),
        start_line: None,
        line,
        title: title.into(),
        body: "b".into(),
        evidence: "e".into(),
        fix: "f".into(),
    }
}

pub(crate) fn reviewers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub(crate) fn no_reviewers() -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// Writes verification.json from "F1 confirmed", "F2 duplicate F1" and so on.
pub(crate) fn write_verdicts(out: &Path, head: &str, verdicts: &[&str]) {
    let items: Vec<String> = verdicts
        .iter()
        .map(|v| {
            let f: Vec<&str> = v.split_whitespace().collect();
            let dup = if f.len() > 2 {
                gofmt::quote(f[2])
            } else {
                "null".to_string()
            };
            format!(
                r#"{{"id": {}, "status": {}, "duplicate_of": {dup}, "evidence": "Read it."}}"#,
                gofmt::quote(f[0]),
                gofmt::quote(f[1])
            )
        })
        .collect();
    let data = format!(
        r#"{{"reviewed": {}, "verdicts": [{}]}}"#,
        gofmt::quote(head),
        items.join(", ")
    );
    std::fs::write(out.join("verification.json"), data).unwrap();
}

/// A review on the fake PR.
#[derive(Clone, Debug, Default)]
pub struct FakeReview {
    /// The REST id; 0 means its position (1-based) in the list.
    pub id: i64,
    pub body: String,
    pub html_url: String,
    pub node_id: String,
    pub comment_ids: Vec<String>,
    /// The posted inline comments, in `comment_ids` order: each starts a thread.
    pub comments: Vec<ReviewComment>,
}

/// A `bruh/review` (or other) commit status the fake was sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetStatus {
    pub sha: String,
    pub state: String,
    pub description: String,
    pub target_url: String,
    pub context: String,
}

/// The fake GitHub's state: PR 7 of o/r.
#[derive(Debug, Default)]
pub struct FakeState {
    pub head: String,
    pub reviews: Vec<FakeReview>,
    pub posted: Vec<ReviewRequest>,
    /// Reject the first post with inline comments (422).
    pub reject: bool,
    /// Issue comments by id; a new one gets the next id from 101.
    pub comments: BTreeMap<i64, String>,
    /// The last issue comment id handed out: GitHub never reuses one.
    pub last_id: i64,
    pub creates: usize,
    pub edits: usize,
    /// Issue comments deleted, in order.
    pub deleted: Vec<i64>,
    /// Review threads resolved, by thread id (`T-<comment id>`).
    pub resolved: BTreeMap<String, bool>,
    /// Comment ids whose thread GitHub marks outdated (its code changed).
    pub outdated: std::collections::BTreeSet<String>,
    /// Comment ids whose thread has a person's reply.
    pub replied: std::collections::BTreeSet<String>,
    /// Replies posted through the API, by the comment id of the thread's first comment.
    pub replies: BTreeMap<String, Vec<String>>,
    /// Threads a person started, as (thread id, review body).
    pub human_threads: Vec<(String, String)>,
    /// Answer the review-threads query with a GraphQL error.
    pub threads_error: bool,
    /// Commit statuses set, in order.
    pub statuses: Vec<SetStatus>,
    /// The PR's files and patches; one change to `pkg/a.go` when empty.
    pub files: Vec<(String, String)>,
    /// Every request, as `METHOD path`, in order.
    pub log: Vec<String>,
    pub unexpected: Vec<String>,
    /// Every GraphQL document received.
    pub queries: std::collections::BTreeSet<String>,
}

impl FakeState {
    /// The REST id of review `i` (0-based).
    fn review_id(&self, i: usize) -> i64 {
        match self.reviews[i].id {
            0 => i as i64 + 1,
            id => id,
        }
    }

    /// The `bruh/review` statuses set, as (sha, state).
    pub fn bruh_statuses(&self) -> Vec<(String, String)> {
        self.statuses
            .iter()
            .filter(|s| s.context == "bruh/review")
            .map(|s| (s.sha.clone(), s.state.clone()))
            .collect()
    }

    /// Issue comments ending with bruh's summary marker.
    pub fn summaries(&self) -> Vec<(i64, String)> {
        self.comments
            .iter()
            .filter(|(_, b)| b.trim_end().ends_with("<!-- bruh-code-review summary -->"))
            .map(|(id, b)| (*id, b.clone()))
            .collect()
    }

    /// Every inline comment's (node id, REST id).
    fn inline_ids(&self) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        for (n, rv) in self.reviews.iter().enumerate() {
            for (i, c) in rv.comment_ids.iter().enumerate() {
                out.push((c.clone(), 1000 * (n as i64 + 1) + i as i64));
            }
        }
        out
    }
}

/// The REST requests the fake answers (`{n}` is a number, `{sha}` a hex sha), and the
/// contract fixture of GitHub's real answer to each (`tests/contract/rest/`). The fake
/// refuses any other REST request.
pub(crate) const REST_CONTRACT: &[(&str, &str, &str)] = &[
    ("GET", "/repos/o/r/pulls/7", "get_pull"),
    ("GET", "/repos/o/r/pulls/7/files", "get_files"),
    ("GET", "/repos/o/r/pulls/7/reviews", "get_reviews"),
    ("POST", "/repos/o/r/pulls/7/reviews", "post_review"),
    (
        "POST",
        "/repos/o/r/pulls/7/comments/{n}/replies",
        "post_reply",
    ),
    ("GET", "/repos/o/r/issues/7/comments", "get_issue_comments"),
    ("POST", "/repos/o/r/issues/7/comments", "post_issue_comment"),
    (
        "PATCH",
        "/repos/o/r/issues/comments/{n}",
        "patch_issue_comment",
    ),
    (
        "DELETE",
        "/repos/o/r/issues/comments/{n}",
        "delete_issue_comment",
    ),
    ("POST", "/repos/o/r/statuses/{sha}", "post_status"),
];

/// Whether `path` is an instance of `pattern`; the values of its placeholders.
pub(crate) fn rest_match(pattern: &str, path: &str) -> Option<Vec<String>> {
    let (p, a): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    if p.len() != a.len() {
        return None;
    }
    let mut vals = Vec::new();
    for (p, a) in p.iter().zip(&a) {
        match *p {
            "{n}" if !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit()) => {
                vals.push(a.to_string())
            }
            "{sha}" if !a.is_empty() && a.bytes().all(|b| b.is_ascii_hexdigit()) => {
                vals.push(a.to_string())
            }
            p if p == *a => {}
            _ => return None,
        }
    }
    Some(vals)
}

pub struct FakeGitHub {
    pub state: Arc<Mutex<FakeState>>,
    pub url: String,
}

impl FakeGitHub {
    pub async fn start(state: FakeState) -> FakeGitHub {
        let state = Arc::new(Mutex::new(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeGitHub { state, url }
    }

    pub fn github(&self) -> GitHub {
        GitHub {
            api: self.url.clone(),
            graphql: None,
            token: "secret".into(),
            repository: None,
        }
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
}

impl Drop for FakeGitHub {
    fn drop(&mut self) {
        let (unexpected, queries) = self
            .state
            .lock()
            .map(|s| (s.unexpected.clone(), s.queries.clone()))
            .unwrap_or_default();
        if !std::thread::panicking() {
            assert!(unexpected.is_empty(), "unexpected requests: {unexpected:?}");
            // Each has a recorded real answer (the contract tests check the recordings).
            for q in &queries {
                assert!(
                    crate::GRAPHQL_DOCUMENTS.iter().any(|(_, d)| d == q),
                    "GraphQL document not in GRAPHQL_DOCUMENTS, so never recorded:\n{q}"
                );
            }
        }
    }
}

fn json_response(v: Value) -> Response {
    ([("Content-Type", "application/json")], v.to_string()).into_response()
}

fn graphql(state: &mut FakeState, req: &Value) -> Response {
    let f = state;
    let query = req["query"].as_str().unwrap_or_default();
    f.queries.insert(query.to_string());
    let id = req["variables"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    // GitHub sends a null cursor for an empty connection.
    let page = json!({"hasNextPage": false, "endCursor": null});
    if query.contains("resolveReviewThread") {
        f.resolved.insert(id, true);
        json_response(json!({"data": {"resolveReviewThread": {"thread": {"isResolved": true}}}}))
    } else if query.contains("reviewThreads(") && f.threads_error {
        // As GitHub fails a query on a node it cannot resolve: partial data and errors.
        json_response(json!({"data": {"repository": {"pullRequest": null}},
            "errors": [{"type": "NOT_FOUND", "path": ["repository", "pullRequest"],
                "locations": [{"line": 2, "column": 44}],
                "message": "Could not resolve to a PullRequest with the number of 7."}]}))
    } else if query.contains("reviewThreads(") {
        // One thread per inline comment, started by its review; plus people's threads,
        // on line 1 of pkg/a.go. As on GitHub, an outdated thread has no line, only its
        // original line, and a resolved one cannot be resolved again.
        let ids: BTreeMap<String, i64> = f.inline_ids().into_iter().collect();
        let mut nodes: Vec<Value> = Vec::new();
        let thread = |f: &FakeState, cid: &str, review: &str, comment: Option<&ReviewComment>| {
            let id = format!("T-{cid}");
            let resolved = f.resolved.get(&id).copied().unwrap_or(false);
            let outdated = f.outdated.contains(cid);
            let line = comment.map_or(1, |c| c.line);
            let mut comments = vec![
                json!({"id": cid, "databaseId": ids.get(cid).copied().unwrap_or(1),
                "body": comment.map(|c| c.body.clone()).unwrap_or_default(),
                "url": format!("https://example/thread/{cid}"),
                "pullRequestReview": {"body": review}}),
            ];
            if f.replied.contains(cid) {
                comments.push(json!({"id": format!("{cid}-person"), "databaseId": 9,
                    "body": "I disagree.", "url": format!("https://example/thread/{cid}#person"),
                    "pullRequestReview": {"body": ""}}));
            }
            for (i, r) in f.replies.get(cid).into_iter().flatten().enumerate() {
                comments.push(
                    json!({"id": format!("{cid}-reply{i}"), "databaseId": 10 + i,
                    "body": r, "url": format!("https://example/thread/{cid}#reply{i}"),
                    "pullRequestReview": {"body": ""}}),
                );
            }
            json!({"id": id, "isResolved": resolved,
                   "isOutdated": outdated, "viewerCanResolve": !resolved, "viewerCanReply": true,
                   "path": comment.map_or("pkg/a.go".to_string(), |c| c.path.clone()),
                   "line": if outdated { None } else { Some(line) }, "originalLine": line,
                   "comments": {"totalCount": comments.len(), "nodes": comments}})
        };
        for rv in &f.reviews {
            for (i, c) in rv.comment_ids.iter().enumerate() {
                nodes.push(thread(f, c, &rv.body, rv.comments.get(i)));
            }
        }
        for (id, body) in &f.human_threads {
            nodes.push(thread(f, id, body, None));
        }
        json_response(
            json!({"data": {"repository": {"pullRequest": {"reviewThreads": {"pageInfo": page, "nodes": nodes}}}}}),
        )
    } else {
        f.unexpected.push(format!("GraphQL {query}"));
        json_response(json!({"errors": [{"message": "unexpected query"}]}))
    }
}

async fn handle(
    State(state): State<Arc<Mutex<FakeState>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer secret") {
        return (StatusCode::UNAUTHORIZED, "no auth").into_response();
    }
    let mut f = state.lock().unwrap();
    let path = uri.path().to_string();
    let query = uri.query().unwrap_or("");
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    f.log.push(format!("{method} {path}"));
    if path == "/graphql" && method == Method::POST {
        return graphql(&mut f, &req);
    }
    let Some((pattern, vals)) = REST_CONTRACT.iter().find_map(|(m, p, _)| {
        (*m == method.as_str())
            .then(|| rest_match(p, &path).map(|v| (*p, v)))
            .flatten()
    }) else {
        f.unexpected.push(format!("{method} {uri}"));
        return (StatusCode::NOT_FOUND, "unexpected").into_response();
    };
    let num = || {
        vals.first()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
    };
    let text = |k: &str| req[k].as_str().unwrap_or_default().to_string();
    match (method.as_str(), pattern) {
        ("GET", "/repos/o/r/pulls/7") => json_response(json!({"head": {"sha": f.head}})),
        ("GET", "/repos/o/r/pulls/7/reviews") => {
            if !query.split('&').any(|kv| kv.starts_with("page=")) {
                let host = headers
                    .get("host")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or_default();
                let link =
                    format!(r#"<http://{host}/repos/o/r/pulls/7/reviews?page=2>; rel="next""#);
                return (
                    [
                        ("Link", link.as_str()),
                        ("Content-Type", "application/json"),
                    ],
                    "[]",
                )
                    .into_response();
            }
            let list: Vec<Value> = (0..f.reviews.len())
                .map(|i| {
                    let r = &f.reviews[i];
                    json!({"id": f.review_id(i), "body": r.body, "html_url": r.html_url,
                        "node_id": r.node_id, "commit_id": f.head})
                })
                .collect();
            json_response(Value::Array(list))
        }
        ("POST", "/repos/o/r/pulls/7/comments/{n}/replies") => {
            let id = num();
            let Some((cid, _)) = f.inline_ids().into_iter().find(|(_, d)| *d == id) else {
                return (StatusCode::NOT_FOUND, r#"{"message": "Not Found"}"#).into_response();
            };
            let body = text("body");
            f.replies.entry(cid.clone()).or_default().push(body.clone());
            json_response(json!({"id": 5000 + id, "body": body,
                "html_url": format!("https://example/thread/{cid}#reply")}))
        }
        ("GET", "/repos/o/r/pulls/7/files") => {
            if f.files.is_empty() {
                return json_response(
                    json!([{"filename": "pkg/a.go", "patch": "@@ -1,2 +1,3 @@\n a\n+b\n c"}]),
                );
            }
            let list: Vec<Value> = f
                .files
                .iter()
                .map(|(name, patch)| json!({"filename": name, "patch": patch}))
                .collect();
            json_response(Value::Array(list))
        }
        ("GET", "/repos/o/r/issues/7/comments") => {
            let list: Vec<Value> = f
                .comments
                .iter()
                .map(|(id, body)| json!({"id": id, "body": body, "html_url": format!("https://example/comment/{id}")}))
                .collect();
            json_response(Value::Array(list))
        }
        ("POST", "/repos/o/r/issues/7/comments") => {
            f.creates += 1;
            let id = f
                .comments
                .keys()
                .max()
                .copied()
                .unwrap_or(0)
                .max(f.last_id)
                .max(100)
                + 1;
            f.last_id = id;
            f.comments.insert(id, text("body"));
            json_response(json!({"id": id, "html_url": format!("https://example/comment/{id}")}))
        }
        ("PATCH", "/repos/o/r/issues/comments/{n}") => {
            let id = num();
            if !f.comments.contains_key(&id) {
                return (StatusCode::NOT_FOUND, r#"{"message": "Not Found"}"#).into_response();
            }
            f.edits += 1;
            f.comments.insert(id, text("body"));
            json_response(json!({"id": id, "html_url": format!("https://example/comment/{id}")}))
        }
        ("DELETE", "/repos/o/r/issues/comments/{n}") => {
            let id = num();
            if f.comments.remove(&id).is_none() {
                return (StatusCode::NOT_FOUND, r#"{"message": "Not Found"}"#).into_response();
            }
            f.deleted.push(id);
            StatusCode::NO_CONTENT.into_response()
        }
        ("POST", "/repos/o/r/statuses/{sha}") => {
            let s = SetStatus {
                sha: vals[0].clone(),
                state: text("state"),
                description: text("description"),
                target_url: text("target_url"),
                context: text("context"),
            };
            let answer = json!({"id": f.statuses.len() + 1, "state": s.state, "description": s.description,
                "target_url": s.target_url, "context": s.context});
            f.statuses.push(s);
            json_response(answer)
        }
        ("POST", "/repos/o/r/pulls/7/reviews") => {
            let r: ReviewRequest = serde_json::from_value(req).unwrap();
            if f.reject && !r.comments.is_empty() {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    r#"{"message": "line must be part of the diff"}"#,
                )
                    .into_response();
            }
            let n = f.reviews.len() + 1;
            let ids = (0..r.comments.len())
                .map(|i| format!("RC{n}-{i}"))
                .collect();
            let html_url = format!("https://example/review/{n}");
            f.reviews.push(FakeReview {
                id: 0,
                body: r.body.clone(),
                html_url: html_url.clone(),
                node_id: format!("R{n}"),
                comment_ids: ids,
                comments: r.comments.clone(),
            });
            f.posted.push(r);
            json_response(json!({"id": n, "html_url": html_url}))
        }
        _ => {
            f.unexpected.push(format!("{method} {uri}"));
            (StatusCode::NOT_FOUND, "unexpected").into_response()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FakeGitLabNote {
    pub id: i64,
    pub body: String,
    pub system: bool,
    pub resolvable: bool,
    pub resolved: bool,
    pub position: Option<Value>,
}

#[derive(Clone, Debug, Default)]
pub struct FakeGitLabDiscussion {
    pub id: String,
    pub individual_note: bool,
    pub notes: Vec<FakeGitLabNote>,
}

#[derive(Debug, Default)]
pub struct FakeGitLabState {
    pub base_sha: String,
    pub head: String,
    pub source_branch: String,
    pub target_branch: String,
    pub title: String,
    pub description: String,
    pub notes: BTreeMap<i64, String>,
    pub last_note_id: i64,
    pub creates: usize,
    pub edits: usize,
    pub deleted: Vec<i64>,
    pub discussions: Vec<FakeGitLabDiscussion>,
    pub statuses: Vec<SetStatus>,
    pub diffs: Vec<(String, String)>,
    pub log: Vec<String>,
    pub unexpected: Vec<String>,
}

impl FakeGitLabState {
    pub fn bruh_statuses(&self) -> Vec<(String, String)> {
        self.statuses
            .iter()
            .filter(|s| s.context == "bruh/review")
            .map(|s| (s.sha.clone(), s.state.clone()))
            .collect()
    }

    pub fn summaries(&self) -> Vec<(i64, String)> {
        self.notes
            .iter()
            .filter(|(_, b)| b.trim_end().ends_with("<!-- bruh-code-review summary -->"))
            .map(|(id, b)| (*id, b.clone()))
            .collect()
    }
}

pub struct FakeGitLab {
    pub state: Arc<Mutex<FakeGitLabState>>,
    pub url: String,
}

impl FakeGitLab {
    pub async fn start(state: FakeGitLabState) -> FakeGitLab {
        let state = Arc::new(Mutex::new(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(handle_gitlab)
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeGitLab { state, url }
    }

    pub fn gitlab(&self) -> GitLab {
        GitLab {
            api: format!("{}/api/v4", self.url),
            token: "secret".into(),
            project: Some("example-group/device-demo".into()),
        }
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut FakeGitLabState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
}

impl Drop for FakeGitLab {
    fn drop(&mut self) {
        let unexpected = self
            .state
            .lock()
            .map(|s| s.unexpected.clone())
            .unwrap_or_default();
        if !std::thread::panicking() {
            assert!(
                unexpected.is_empty(),
                "unexpected GitLab requests: {unexpected:?}"
            );
        }
    }
}

async fn handle_gitlab(
    State(state): State<Arc<Mutex<FakeGitLabState>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let tok = headers
        .get("private-token")
        .or_else(|| headers.get("authorization"))
        .and_then(|v| v.to_str().ok());
    if tok != Some("secret") && tok != Some("Bearer secret") {
        return (StatusCode::UNAUTHORIZED, "no auth").into_response();
    }
    let mut f = state.lock().unwrap();
    let path = uri.path().to_string();
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    f.log.push(format!("{method} {path}"));
    let prefix = "/api/v4/projects/example-group%2Fdevice-demo";
    let Some(sub) = path.strip_prefix(prefix) else {
        f.unexpected.push(format!("{method} {uri}"));
        return (StatusCode::NOT_FOUND, "unexpected project").into_response();
    };
    let text = |k: &str| req[k].as_str().unwrap_or_default().to_string();
    match (method.as_str(), sub) {
        ("GET", "/merge_requests/7") => {
            let base = if f.base_sha.is_empty() {
                "b".into()
            } else {
                f.base_sha.clone()
            };
            json_response(json!({
                "iid": 7,
                "sha": f.head,
                "source_branch": if f.source_branch.is_empty() { "feat" } else { &f.source_branch },
                "target_branch": if f.target_branch.is_empty() { "main" } else { &f.target_branch },
                "title": if f.title.is_empty() { "Add two" } else { &f.title },
                "description": f.description,
                "web_url": "https://gitlab.example/example-group/device-demo/-/merge_requests/7",
                "diff_refs": {
                    "base_sha": base,
                    "start_sha": base,
                    "head_sha": f.head,
                }
            }))
        }
        ("GET", "/merge_requests/7/diffs") => {
            if f.diffs.is_empty() {
                return json_response(json!([{
                    "old_path": "pkg/a.go",
                    "new_path": "pkg/a.go",
                    "diff": "@@ -1,2 +1,3 @@\n a\n+b\n c"
                }]));
            }
            let list: Vec<Value> = f
                .diffs
                .iter()
                .map(|(p, diff)| json!({"old_path": p, "new_path": p, "diff": diff}))
                .collect();
            json_response(Value::Array(list))
        }
        ("GET", "/merge_requests/7/notes") => {
            let list: Vec<Value> = f
                .notes
                .iter()
                .map(|(id, body)| {
                    json!({
                        "id": id,
                        "body": body,
                        "system": false,
                        "resolvable": false,
                        "resolved": false
                    })
                })
                .collect();
            json_response(Value::Array(list))
        }
        ("POST", "/merge_requests/7/notes") => {
            f.creates += 1;
            let id = f
                .notes
                .keys()
                .max()
                .copied()
                .unwrap_or(0)
                .max(f.last_note_id)
                .max(100)
                + 1;
            f.last_note_id = id;
            let b = text("body");
            f.notes.insert(id, b.clone());
            json_response(json!({"id": id, "body": b, "system": false}))
        }
        ("PUT", s) if s.starts_with("/merge_requests/7/notes/") => {
            let id: i64 = s
                .trim_start_matches("/merge_requests/7/notes/")
                .parse()
                .unwrap_or(0);
            if !f.notes.contains_key(&id) {
                return (StatusCode::NOT_FOUND, r#"{"message":"404 Not found"}"#).into_response();
            }
            f.edits += 1;
            let b = text("body");
            f.notes.insert(id, b.clone());
            json_response(json!({"id": id, "body": b, "system": false}))
        }
        ("DELETE", s) if s.starts_with("/merge_requests/7/notes/") => {
            let id: i64 = s
                .trim_start_matches("/merge_requests/7/notes/")
                .parse()
                .unwrap_or(0);
            if f.notes.remove(&id).is_none() {
                return (StatusCode::NOT_FOUND, r#"{"message":"404 Not found"}"#).into_response();
            }
            f.deleted.push(id);
            StatusCode::NO_CONTENT.into_response()
        }
        ("GET", "/merge_requests/7/discussions") => {
            let list: Vec<Value> = f
                .discussions
                .iter()
                .map(|d| {
                    let notes: Vec<Value> = d
                        .notes
                        .iter()
                        .map(|n| {
                            json!({
                                "id": n.id,
                                "body": n.body,
                                "system": n.system,
                                "resolvable": n.resolvable,
                                "resolved": n.resolved,
                                "position": n.position,
                            })
                        })
                        .collect();
                    json!({
                        "id": d.id,
                        "individual_note": d.individual_note,
                        "notes": notes,
                    })
                })
                .collect();
            json_response(Value::Array(list))
        }
        ("POST", "/merge_requests/7/discussions") => {
            let n = f.discussions.len() + 1;
            let disc_id = format!("D{n}");
            let note_id = 1000 + n as i64;
            let note = FakeGitLabNote {
                id: note_id,
                body: text("body"),
                system: false,
                resolvable: true,
                resolved: false,
                position: req.get("position").cloned(),
            };
            f.discussions.push(FakeGitLabDiscussion {
                id: disc_id.clone(),
                individual_note: false,
                notes: vec![note.clone()],
            });
            json_response(json!({
                "id": disc_id,
                "individual_note": false,
                "notes": [{
                    "id": note.id,
                    "body": note.body,
                    "system": false,
                    "resolvable": true,
                    "resolved": false,
                    "position": note.position,
                }]
            }))
        }
        ("POST", s) if s.starts_with("/merge_requests/7/discussions/") && s.ends_with("/notes") => {
            let disc_id = s
                .trim_start_matches("/merge_requests/7/discussions/")
                .trim_end_matches("/notes")
                .to_string();
            let b = text("body");
            let Some(disc) = f.discussions.iter_mut().find(|d| d.id == disc_id) else {
                return (StatusCode::NOT_FOUND, r#"{"message":"404 Not found"}"#).into_response();
            };
            let nid = 5000 + disc.notes.len() as i64;
            disc.notes.push(FakeGitLabNote {
                id: nid,
                body: b.clone(),
                system: false,
                resolvable: true,
                resolved: disc.notes.first().is_some_and(|n| n.resolved),
                position: None,
            });
            json_response(json!({"id": nid, "body": b, "system": false}))
        }
        ("PUT", s) if s.starts_with("/merge_requests/7/discussions/") => {
            let disc_id = s
                .trim_start_matches("/merge_requests/7/discussions/")
                .to_string();
            let resolved = req["resolved"].as_bool().unwrap_or(false);
            let Some(disc) = f.discussions.iter_mut().find(|d| d.id == disc_id) else {
                return (StatusCode::NOT_FOUND, r#"{"message":"404 Not found"}"#).into_response();
            };
            for n in &mut disc.notes {
                n.resolved = resolved;
            }
            json_response(json!({"id": disc_id, "resolved": resolved}))
        }
        ("POST", s) if s.starts_with("/statuses/") => {
            let sha = s.trim_start_matches("/statuses/").to_string();
            let st = SetStatus {
                sha,
                state: text("state"),
                description: text("description"),
                target_url: text("target_url"),
                context: text("name"),
            };
            let answer = json!({"status": st.state, "name": st.context});
            f.statuses.push(st);
            json_response(answer)
        }
        _ => {
            f.unexpected.push(format!("{method} {uri}"));
            (StatusCode::NOT_FOUND, "unexpected").into_response()
        }
    }
}
