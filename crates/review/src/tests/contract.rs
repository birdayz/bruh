//! Contract tests: GitHub's real responses (`tests/contract/`, its README says how each
//! was recorded) against the client's deserializers and the fake GitHub.
//!
//! - The client parses every recording and extracts what it relies on.
//! - The fake answers every request in the shape GitHub does: the same keys at every
//!   object level for GraphQL (whose answers hold only what was asked for), a subset of
//!   GitHub's keys for REST, compatible types, and `null` only where GitHub sent one.
//! - Every GraphQL document the client sends has a recording of exactly that string.

use std::collections::BTreeMap;
use std::path::PathBuf;

use reqwest::header::{HeaderMap, HeaderName};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::github::{
    ADD_COMMENT_MUTATION, ADD_REVIEW_MUTATION, AddedComment, AddedReview, COMMENT_QUERY, CallError,
    CommentData, CommitStatus, DELETE_COMMENT_MUTATION, FINISH_THREAD_MUTATION, FinishedThread,
    GraphqlResponse, PrFile, READ_QUERY, ReadData, UPDATE_COMMENT_MUTATION, UpdatedComment,
    commentable, github, is_bruh_review, limited, next_page, rate_limited,
};
use crate::pr::{RestComment, bruh_threads, is_summary};
use crate::testutil::*;
use crate::{GRAPHQL_DOCUMENTS, Report};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/contract")
}

/// A recording: `{recorded, source, request, status, headers?, response}`.
fn fixture(name: &str) -> Value {
    let path = dir().join(format!("{name}.json"));
    let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_slice(&data).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn response<T: DeserializeOwned>(name: &str) -> T {
    let v = fixture(name)["response"].clone();
    serde_json::from_value(v).unwrap_or_else(|e| panic!("{name}: the client cannot parse it: {e}"))
}

fn data<T: DeserializeOwned>(name: &str) -> T {
    let answer: GraphqlResponse<T> = response(name);
    assert!(answer.errors.is_empty(), "{name}: {:?}", answer.errors);
    answer.data.unwrap_or_else(|| panic!("{name}: no data"))
}

/// The one kind of the errors GitHub answered `name` with.
fn error_kind(name: &str) -> String {
    let answer: GraphqlResponse<Value> = response(name);
    assert_eq!(answer.errors.len(), 1, "{name}");
    answer.errors[0].kind.clone()
}

// (a) The client's deserializers parse each real response and find what they rely on.

#[test]
fn rest_responses_parse() {
    let files: Vec<PrFile> = response("rest/get_files");
    assert!(!files.is_empty());
    for f in &files {
        assert!(
            !f.filename.is_empty() && !commentable(&f.patch, |_| true).is_empty(),
            "{}: no commentable lines in its patch",
            f.filename
        );
    }
    let comments: Vec<RestComment> = response("rest/get_issue_comments");
    assert!(
        !comments.is_empty()
            && comments
                .iter()
                .all(|c| c.id > 0 && !c.body.is_empty() && c.html_url.contains("#issuecomment-")),
        "{comments:?}"
    );
    let edited: RestComment = response("rest/patch_issue_comment");
    assert!(
        edited.id > 0 && edited.html_url.contains("#issuecomment-"),
        "{edited:?}"
    );
    assert_eq!(fixture("rest/post_status")["status"], 201);
    let s: CommitStatus = response("rest/post_status");
    assert!(
        s.state == "success" && s.context == "bruh/review-contract-probe",
        "{s:?}"
    );
}

#[test]
fn a_rest_rate_limit_is_recognised() {
    let f = fixture("rest/post_status_rate_limited");
    let mut headers = HeaderMap::new();
    for (k, v) in f["headers"].as_object().unwrap() {
        headers.insert(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.as_str().unwrap().parse().unwrap(),
        );
    }
    let status = f["status"].as_u64().unwrap() as u16;
    let body = f["response"].to_string();
    assert!(rate_limited(status, &headers, &body), "{f}");
    let CallError::Limited(message) = limited("REST", &headers, &body) else {
        panic!("not a rate limit");
    };
    assert!(
        message.starts_with("GitHub REST primary rate limit exceeded, resets at 20"),
        "{message}"
    );
    // A refusal that is no rate limit.
    let refused = r#"{"message": "Resource not accessible by integration"}"#;
    assert!(!rate_limited(403, &HeaderMap::new(), refused));
}

#[test]
fn link_header_names_the_next_page() {
    let f = fixture("rest/get_files_paged");
    let link = f["headers"]["link"].as_str().unwrap();
    let next = next_page(link).unwrap_or_else(|| panic!("no next page in {link:?}"));
    assert!(
        next.starts_with("https://api.github.com/") && next.ends_with("page=2"),
        "next page {next:?} from {link:?}"
    );
}

#[test]
fn read_query_parses() {
    let read: ReadData = data("graphql/read_query");
    assert!(read.rate_limit.unwrap().remaining > 0);
    let pr = read.repository.pull_request;
    assert!(pr.id.starts_with("PR_"), "{}", pr.id);
    assert!(pr.head_ref_oid.len() == 40 && pr.base_ref_oid.len() == 40);
    let comments = pr.comments.unwrap().nodes;
    assert!(
        comments
            .iter()
            .any(|c| c.id > 0 && c.node_id.starts_with("IC_") && is_summary(&c.body))
            && comments
                .iter()
                .all(|c| c.html_url.contains("#issuecomment-")),
        "{comments:?}"
    );
    let reviews = pr.reviews.unwrap().nodes;
    assert!(
        reviews.iter().any(|r| is_bruh_review(&r.body)
            && r.state == "COMMENTED"
            && r.url.contains("#pullrequestreview-")),
        "{reviews:?}"
    );
    let threads = pr.review_threads.unwrap().nodes;
    // One whose code changed since has no line.
    assert!(
        threads
            .iter()
            .any(|t| t.is_outdated && t.line.is_none() && t.original_line.is_some()),
        "no outdated thread"
    );
    let current = threads
        .iter()
        .find(|t| !t.is_outdated && !t.is_resolved)
        .unwrap();
    assert!(
        current.line.is_some()
            && !current.path.is_empty()
            && current.comments.total_count == 1
            && current.comments.nodes[0].id.starts_with("PRRC_"),
        "{current:?}"
    );
    let managed = bruh_threads(threads);
    assert!(
        managed.len() == 1
            && managed[0].id.starts_with("PRRT_")
            && managed[0].can_reply
            && managed[0].rule == "correctness/logic"
            && managed[0].url.contains("#discussion_r"),
        "{managed:?}"
    );
    let resolved: ReadData = data("graphql/read_query_resolved");
    let threads = resolved.repository.pull_request.review_threads.unwrap();
    assert!(
        bruh_threads(threads.nodes)
            .iter()
            .any(|t| t.resolved && t.fixed_reply && !t.replied)
    );
}

#[test]
fn last_pages_have_a_null_cursor() {
    let raw = fixture("graphql/read_query_last");
    for c in ["comments", "reviews", "reviewThreads"] {
        let info = &raw["response"]["data"]["repository"]["pullRequest"][c]["pageInfo"];
        assert_eq!(info.get("endCursor"), Some(&Value::Null), "{c}");
    }
    let pr = data::<ReadData>("graphql/read_query_last")
        .repository
        .pull_request;
    let infos = [
        pr.comments.unwrap().page_info,
        pr.reviews.unwrap().page_info,
        pr.review_threads.unwrap().page_info,
    ];
    for p in infos {
        assert!(!p.has_next_page && p.end_cursor.is_empty());
    }
}

#[test]
fn comment_answers_parse() {
    // The read is recorded by the script, the two writes together by hand.
    let node = data::<CommentData>("graphql/comment_query").node.unwrap();
    assert!(node.id > 0 && node.node_id.starts_with("IC_") && !node.body.is_empty());
    assert!(node.html_url.contains("#issuecomment-"), "{node:?}");
    let added = data::<AddedComment>("graphql/add_comment_mutation")
        .add_comment
        .comment_edge
        .node;
    assert!(
        added.id > 0 && added.node_id.starts_with("IC_"),
        "{added:?}"
    );
    assert!(added.html_url.contains("#issuecomment-"), "{added:?}");
    let edited = data::<UpdatedComment>("graphql/update_comment_mutation")
        .update_issue_comment
        .issue_comment;
    assert_eq!(
        (edited.id, edited.node_id, edited.html_url),
        (added.id, added.node_id, added.html_url)
    );
    let _: Value = data("graphql/delete_comment_mutation");
    for name in [
        "graphql/comment_query_deleted",
        "graphql/update_comment_deleted",
    ] {
        assert_eq!(error_kind(name), "NOT_FOUND", "{name}");
    }
}

#[test]
fn review_and_thread_mutations_parse() {
    let review = data::<AddedReview>("graphql/add_review_mutation")
        .add_pull_request_review
        .pull_request_review;
    assert!(review.url.contains("#pullrequestreview-"), "{review:?}");
    assert_eq!(error_kind("graphql/add_review_rejected"), "UNPROCESSABLE");
    let done: FinishedThread = data("graphql/finish_thread_mutation");
    let reply = done.add_pull_request_review_thread_reply.unwrap().comment;
    assert_eq!(reply.unwrap().state, "SUBMITTED");
    assert!(done.resolve_review_thread.unwrap().thread.is_resolved);
}

#[test]
fn graphql_rate_limit_is_recorded() {
    assert_eq!(error_kind("graphql/error_rate_limited"), "RATE_LIMITED");
}

// The recorded failures through the client, as a post meets them.
#[tokio::test(flavor = "multi_thread")]
async fn graphql_errors_fail_a_post_and_write_nothing() {
    for (name, want) in [
        (
            "graphql/error_undefined_field",
            "Field 'bogusField' doesn't exist on type 'PullRequestReviewThread'",
        ),
        (
            "graphql/error_not_found",
            "Could not resolve to a PullRequest with the number of 999999999.",
        ),
    ] {
        let fake = FakeGitHub::start(FakeState {
            replay: Some(("", fixture(name)["response"].clone())),
            ..FakeState::default()
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let rep = Report {
            version: 1,
            target: crate::Target {
                kind: "pr".into(),
                pr: 7,
                repo: "o/r".into(),
                head: "abc".into(),
                ..crate::Target::default()
            },
            ..Report::default()
        };
        crate::write_json(&tmp.path().join("report.json"), &rep).unwrap();
        let opts = crate::PostOptions {
            report: tmp.path().join("report.json"),
            github: Some(fake.github()),
            ..crate::PostOptions::default()
        };
        let err = crate::post(&opts, &mut String::new())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, format!("GitHub GraphQL: {want}"), "{name}");
        fake.with(|s| assert_eq!(s.log, ["GraphQL read_query"], "{name}"));
    }
}

// (c) Every GraphQL document the client sends has a recording of exactly that string.

#[test]
fn every_graphql_document_is_recorded() {
    // Every query or mutation constant in the client is listed…
    let source = include_str!("../github.rs");
    let re = regex::Regex::new(r#"const ([A-Z_]+): &str =\s*"(query|mutation)\b"#).unwrap();
    let declared: Vec<String> = re
        .captures_iter(source)
        .map(|c| c[1].to_lowercase())
        .collect();
    let listed: Vec<String> = GRAPHQL_DOCUMENTS
        .iter()
        .map(|(n, _)| n.to_string())
        .collect();
    let mut a = declared.clone();
    let mut b = listed.clone();
    a.sort();
    b.sort();
    assert_eq!(
        a, b,
        "GRAPHQL_DOCUMENTS must list every document in github.rs"
    );
    // …and recorded as it is now.
    for (name, doc) in GRAPHQL_DOCUMENTS {
        let f = fixture(&format!("graphql/{name}"));
        assert_eq!(
            f["request"]["query"].as_str(),
            Some(*doc),
            "{name} changed since it was recorded: see tests/contract/README.md#re-recording"
        );
    }
    // Every recording of a document is of its current text.
    for entry in std::fs::read_dir(dir().join("graphql")).unwrap() {
        let path = entry.unwrap().path();
        let f: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let name = f["request"]["document"].as_str().unwrap();
        let doc = GRAPHQL_DOCUMENTS
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap()
            .1;
        let q = f["request"]["query"].as_str().unwrap();
        assert!(
            q == doc || path.ends_with("error_undefined_field.json"),
            "{}: recorded query differs from {name}: re-record",
            path.display()
        );
    }
    for (_, _, name) in REST_CONTRACT {
        assert!(
            dir().join(format!("rest/{name}.json")).exists(),
            "no recording for {name}"
        );
    }
}

/// What a set of JSON values looked like: which types occurred, and inside them.
#[derive(Default, Debug)]
struct Shape {
    seen: usize,
    null: bool,
    bool: bool,
    number: bool,
    string: bool,
    array: Option<Box<Shape>>,
    object: Option<(usize, BTreeMap<String, Shape>)>,
}

impl Shape {
    fn learn(&mut self, v: &Value) {
        self.seen += 1;
        match v {
            Value::Null => self.null = true,
            Value::Bool(_) => self.bool = true,
            Value::Number(_) => self.number = true,
            Value::String(_) => self.string = true,
            Value::Array(items) => {
                let elem = self.array.get_or_insert_with(Box::default);
                for i in items {
                    elem.learn(i);
                }
            }
            Value::Object(m) => {
                let (n, keys) = self.object.get_or_insert_with(Default::default);
                *n += 1;
                for (k, v) in m {
                    keys.entry(k.clone()).or_default().learn(v);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Keys {
    /// GraphQL: the same keys as GitHub (those it always sent).
    Same,
    /// REST: a subset of GitHub's.
    Subset,
}

/// Where `fake` does not look like `real`.
fn mismatches(fake: &Value, real: &Shape, keys: Keys, path: &str, out: &mut Vec<String>) {
    if real.seen == 0 {
        out.push(format!("{path}: GitHub sent no example to compare with"));
        return;
    }
    let ok = match fake {
        Value::Null => real.null,
        Value::Bool(_) => real.bool,
        Value::Number(_) => real.number,
        Value::String(_) => real.string,
        Value::Array(_) => real.array.is_some(),
        Value::Object(_) => real.object.is_some(),
    };
    if !ok {
        out.push(format!(
            "{path}: the fake sends {fake}, GitHub never such a type"
        ));
        return;
    }
    match fake {
        Value::Array(items) => {
            let elem = real.array.as_ref().unwrap();
            for (i, v) in items.iter().enumerate() {
                mismatches(v, elem, keys, &format!("{path}[{i}]"), out);
            }
        }
        Value::Object(m) => {
            let (n, real_keys) = real.object.as_ref().unwrap();
            for (k, v) in m {
                match real_keys.get(k) {
                    Some(s) => mismatches(v, s, keys, &format!("{path}.{k}"), out),
                    None => out.push(format!("{path}.{k}: GitHub has no such key")),
                }
            }
            if keys == Keys::Same {
                for (k, s) in real_keys {
                    if s.seen == *n && !m.contains_key(k) {
                        out.push(format!("{path}.{k}: the fake lacks it"));
                    }
                }
            }
        }
        _ => {}
    }
}

fn shape_of<S: AsRef<str>>(names: &[S]) -> Shape {
    let mut s = Shape::default();
    for n in names {
        s.learn(&fixture(n.as_ref())["response"]);
    }
    s
}

fn assert_shape<S: AsRef<str> + std::fmt::Debug>(
    what: &str,
    fake: &Value,
    real: &[S],
    keys: Keys,
    read: &[&str],
) {
    let mut out = Vec::new();
    mismatches(fake, &shape_of(real), keys, "", &mut out);
    // What the client reads must be there, in every item.
    for p in read {
        let items: Vec<&Value> = match fake {
            Value::Array(a) => a.iter().collect(),
            v => vec![v],
        };
        for it in items {
            if it.pointer(p).is_none() {
                out.push(format!(
                    "{p}: the client reads it, the fake does not send it"
                ));
            }
        }
    }
    assert!(
        out.is_empty(),
        "{what}: the fake differs from GitHub ({real:?}):\n{}",
        out.join("\n")
    );
}

/// A fake PR with something in every list: a bruh review with inline comments (one thread
/// replied to, one outdated with bruh's fixed reply), a person's thread, a person's
/// comment, the summary and a duplicate of it.
async fn busy_fake() -> (FakeGitHub, tempfile::TempDir) {
    let fake = FakeGitHub::start(FakeState {
        head: "abc".into(),
        comments: [(11, "A person's comment.".to_string())]
            .into_iter()
            .collect(),
        human_threads: vec![("T-person".into(), "a person's review".into())],
        ..FakeState::default()
    })
    .await;
    let dir = post_fixture_report(&fake).await;
    fake.with(|s| {
        let ids = s.reviews[0].comment_ids.clone();
        s.replied.insert(ids[0].clone());
        s.outdated.insert(ids[1].clone());
        s.replies.insert(
            ids[1].clone(),
            vec!["Fixed in abc.\n\n<!-- bruh-code-review fixed -->".into()],
        );
        assert!(s.deleted.is_empty(), "{:?}", s.deleted);
        s.comments.insert(
            150,
            "### bruh code review: ACK\n\n<!-- bruh-code-review summary -->".into(),
        );
    });
    (fake, dir)
}

/// Posts a report with two inline findings to the fake and returns its directory.
async fn post_fixture_report(fake: &FakeGitHub) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut rep = Report {
        version: 1,
        target: crate::Target {
            kind: "pr".into(),
            pr: 7,
            repo: "o/r".into(),
            base: "b".into(),
            head: "abc".into(),
            ..crate::Target::default()
        },
        blocking: "medium".into(),
        verified: true,
        ..Report::default()
    };
    for (i, line) in [1, 2].into_iter().enumerate() {
        rep.findings.push(crate::Finding {
            id: format!("F{i}"),
            lenses: vec!["core".into()],
            rule: "correctness/logic".into(),
            severity: "high".into(),
            status: "confirmed".into(),
            path: "pkg/a.go".into(),
            line: Some(line),
            title: "t".into(),
            ..crate::Finding::default()
        });
    }
    crate::decide(&mut rep);
    crate::write_json(&dir.join("report.json"), &rep).unwrap();
    let opts = crate::PostOptions {
        report: dir.join("report.json"),
        github: Some(fake.github()),
        ..crate::PostOptions::default()
    };
    crate::post(&opts, &mut String::new()).await.unwrap();
    tmp
}

async fn ask(fake: &FakeGitHub, query: &str, variables: Value) -> Value {
    let g = github(Some(&fake.github())).unwrap();
    g.json::<Value>(
        reqwest::Method::POST,
        &format!("{}/graphql", fake.url),
        Some(&json!({"query": query, "variables": variables})),
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_rest_answers_have_githubs_shape() {
    let (fake, _dir) = busy_fake().await;
    let g = github(Some(&fake.github())).unwrap();
    let files = Value::Array(
        g.get_all::<Value>("/repos/o/r/pulls/7/files?per_page=100")
            .await
            .unwrap(),
    );
    assert!(files.as_array().is_some_and(|a| !a.is_empty()));
    assert_shape(
        "GET files",
        &files,
        &["rest/get_files", "rest/get_files_paged"],
        Keys::Subset,
        &["/filename", "/patch"],
    );
    let comments: Value = g
        .json(
            reqwest::Method::GET,
            "/repos/o/r/issues/7/comments?per_page=100",
            None,
        )
        .await
        .unwrap();
    assert!(
        comments.as_array().is_some_and(|a| a.len() >= 3),
        "{comments}"
    );
    assert_shape(
        "GET issue comments",
        &comments,
        &["rest/get_issue_comments"],
        Keys::Subset,
        &["/id", "/body", "/html_url"],
    );
    let summary = fake.with(|s| s.summaries()[0].0);
    let patched: Value = g
        .json(
            reqwest::Method::PATCH,
            &format!("/repos/o/r/issues/comments/{summary}"),
            Some(&json!({"body": "x"})),
        )
        .await
        .unwrap();
    assert_shape(
        "PATCH issue comment",
        &patched,
        &["rest/patch_issue_comment"],
        Keys::Subset,
        &["/id", "/html_url"],
    );
    let status = json!({"state": "pending", "context": "bruh/review", "description": "d", "target_url": "https://example/comment/1"});
    let set: Value = g
        .json(
            reqwest::Method::POST,
            "/repos/o/r/statuses/abc",
            Some(&status),
        )
        .await
        .unwrap();
    assert_shape(
        "POST status",
        &set,
        &["rest/post_status", "rest/post_status_documented"],
        Keys::Subset,
        &["/state", "/context"],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_pagination_matches_githubs() {
    // GitHub's Link header holds absolute URLs, next before last; so does the fake's.
    let (fake, _dir) = busy_fake().await;
    let resp = reqwest::Client::new()
        .get(format!("{}/repos/o/r/pulls/7/files?per_page=100", fake.url))
        .bearer_auth("secret")
        .send()
        .await
        .unwrap();
    let link = resp.headers()["link"].to_str().unwrap().to_string();
    let next = next_page(&link).unwrap_or_else(|| panic!("no next page in {link:?}"));
    assert!(next.starts_with(&fake.url), "{next:?}");
    let real = fixture("rest/get_files_paged")["headers"]["link"]
        .as_str()
        .unwrap()
        .to_string();
    let form =
        regex::Regex::new(r#"^<[^>]+>; rel="next"(, <[^>]+>; rel="(last|first|prev)")*$"#).unwrap();
    assert!(form.is_match(&real), "GitHub's Link header: {real:?}");
    assert!(form.is_match(&link), "the fake's Link header: {link:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_graphql_answers_have_githubs_shape() {
    let (fake, _dir) = busy_fake().await;
    let summary = fake.with(|s| s.summaries()[0].0);
    let read = json!({"owner": "o", "name": "r", "pr": 7, "comments": true, "commentsAfter": null,
        "reviews": true, "reviewsAfter": null, "threads": true, "threadsAfter": null});
    let by_id = json!({"id": format!("IC_{summary}")});
    let review = json!({"input": {"pullRequestId": "PR_7", "commitOID": "abc", "event": "COMMENT",
        "body": "b", "threads": []}});
    let same = |name: &'static str, answer: Value, fixtures: &[&str]| {
        assert_shape(name, &answer, fixtures, Keys::Same, &[]);
    };
    let failed = |name: &'static str, answer: Value, fixtures: &[&str]| {
        let read = &["/errors/0/type", "/errors/0/message"];
        assert_shape(name, &answer, fixtures, Keys::Subset, read);
    };
    same(
        "read",
        ask(&fake, READ_QUERY, read.clone()).await,
        &[
            "graphql/read_query",
            "graphql/read_query_resolved",
            "graphql/read_query_last",
        ],
    );
    same(
        "comment",
        ask(&fake, COMMENT_QUERY, by_id.clone()).await,
        &["graphql/comment_query"],
    );
    let answer = ask(
        &fake,
        ADD_COMMENT_MUTATION,
        json!({"subject": "PR_7", "body": "x"}),
    )
    .await;
    same("add comment", answer, &["graphql/add_comment_mutation"]);
    let edit = json!({"id": format!("IC_{summary}"), "body": "x"});
    let answer = ask(&fake, UPDATE_COMMENT_MUTATION, edit.clone()).await;
    same(
        "update comment",
        answer,
        &["graphql/update_comment_mutation"],
    );
    let answer = ask(&fake, DELETE_COMMENT_MUTATION, by_id.clone()).await;
    same(
        "delete comment",
        answer,
        &["graphql/delete_comment_mutation"],
    );
    let answer = ask(&fake, UPDATE_COMMENT_MUTATION, edit).await;
    failed(
        "update deleted",
        answer,
        &["graphql/update_comment_deleted"],
    );
    let answer = ask(&fake, COMMENT_QUERY, by_id).await;
    failed("deleted", answer, &["graphql/comment_query_deleted"]);
    let answer = ask(&fake, ADD_REVIEW_MUTATION, review.clone()).await;
    same("add review", answer, &["graphql/add_review_mutation"]);
    fake.with(|s| s.pending_review = true);
    let answer = ask(&fake, ADD_REVIEW_MUTATION, review).await;
    failed("refused review", answer, &["graphql/add_review_rejected"]);
    let finish = json!({"id": "T-RC1-0", "body": "b", "reply": true});
    let answer = ask(&fake, FINISH_THREAD_MUTATION, finish).await;
    same("finish thread", answer, &["graphql/finish_thread_mutation"]);
    fake.with(|s| s.threads_error = true);
    failed(
        "a failed read",
        ask(&fake, READ_QUERY, read.clone()).await,
        &["graphql/error_not_found"],
    );
    fake.with(|s| s.limit_graphql = Some(""));
    failed(
        "a rate-limited read",
        ask(&fake, READ_QUERY, read).await,
        &["graphql/error_rate_limited"],
    );
}

// The recorder only reads. A copy runs against stand-ins for `gh`, which notes what it is
// asked to send, and `jq`, which hands its arguments on: the test needs neither.
#[test]
fn the_recorder_sends_only_reads() {
    // `gh api -i graphql --input FILE`: the query is what `jq` was given after `--arg q`.
    let gh = r#"#!/bin/sh
case "$*" in
"api -i graphql --input "*) awk 'p=="q" {print "graphql " $0; exit} {p=$0}' "$5" >>"$SENT" ;;
"api -i repos/"*) if [ $# = 3 ]; then echo "GET $3"; else echo "OTHER $*"; fi >>"$SENT" ;;
*) echo "OTHER $*" >>"$SENT" ;;
esac
printf 'HTTP/2.0 200 OK\n\n{}\n'
"#;
    let jq = "#!/bin/sh\nprintf '%s\\n' \"$@\"\n";
    let curl = "#!/bin/sh\necho \"OTHER curl $*\" >>\"$SENT\"\n";
    // Runs the script with `name`'s document replaced by `text`; what it sent.
    let run = |replace: Option<(&str, &str)>| {
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join(p);
        for dir in ["contract", "queries", "bin"] {
            std::fs::create_dir(at(dir)).unwrap();
        }
        for (name, document) in GRAPHQL_DOCUMENTS {
            let text = match replace {
                Some((n, text)) if n == *name => text,
                _ => document,
            };
            std::fs::write(at("queries").join(name), text).unwrap();
        }
        let script = include_str!("../../contract/record.sh");
        std::fs::write(at("contract/record.sh"), script).unwrap();
        for (name, stub) in [("gh", gh), ("jq", jq), ("curl", curl)] {
            bruh_testkit::write_executable(&at("bin").join(name), stub, 0o755);
        }
        let path = std::env::var("PATH").unwrap_or_default();
        let out = std::process::Command::new("bash")
            .arg(at("contract/record.sh"))
            .args(["o/r", "7"])
            .env("PATH", format!("{}:{path}", at("bin").display()))
            .env("BRUH_QUERIES", at("queries"))
            .env("SENT", at("sent"))
            .output()
            .unwrap();
        let sent = std::fs::read_to_string(at("sent")).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), sent, stderr)
    };
    let read =
        |line: &str| line.starts_with("GET repos/o/r/") || line.starts_with("graphql query(");

    let (ok, sent, stderr) = run(None);
    assert!(ok, "{stderr}");
    assert!(sent.lines().all(read), "{sent}");
    let graphql = sent.lines().filter(|l| l.starts_with("graphql ")).count();
    assert_eq!((graphql, sent.lines().count()), (5, 8), "{sent}");

    // A mutation saved under a query's name is refused before anything sends it.
    for name in ["read_query", "comment_query"] {
        let (ok, sent, stderr) = run(Some((name, DELETE_COMMENT_MUTATION)));
        assert!(!ok && stderr.contains("not a query"), "{name}: {stderr}");
        assert!(sent.lines().all(read), "{name}: {sent}");
    }
}

// Every REST call the client makes is one the fake answers, so has a recording: the paths
// in the client's source are among REST_CONTRACT's.
#[test]
fn every_rest_call_is_in_the_contract() {
    let source = [include_str!("../pr.rs"), include_str!("../status.rs")].concat();
    let re = regex::Regex::new(r#"format!\(\s*"(/repos/\{repo\}[^"?]*)"#).unwrap();
    let mut found: Vec<String> = re
        .captures_iter(&source)
        .map(|c| c[1].to_string())
        .collect();
    found.sort();
    found.dedup();
    assert_eq!(found.len(), 4, "{found:?}");
    for path in found {
        // /repos/{repo}/pulls/{pr}/reviews/{} → /repos/o/r/pulls/7/reviews/1
        let concrete = path
            .replace("{repo}", "o/r")
            .replace("{pr}", "7")
            .replace("{sha}", "abc")
            .replace("{}", "1")
            .replace("{id}", "1");
        assert!(
            REST_CONTRACT
                .iter()
                .any(|(_, p, _)| rest_match(p, &concrete).is_some()),
            "{path} ({concrete}) is not in REST_CONTRACT, so has no recording"
        );
    }
}
