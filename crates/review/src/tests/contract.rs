//! Contract tests: GitHub's real responses (`tests/contract/`, recorded by
//! `contract/record.sh`) against the client's deserializers and the fake GitHub.
//!
//! - The client parses every recording and extracts what it relies on.
//! - The fake answers every request in the shape GitHub does: the same keys at every
//!   object level for GraphQL (whose answers hold only what was asked for), a subset of
//!   GitHub's keys for REST, compatible types, and `null` only where GitHub sent one.
//! - Every GraphQL document the client sends has a recording of exactly that string.

use std::collections::BTreeMap;
use std::path::PathBuf;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::github::{
    CommitStatus, GraphqlResponse, PostedReview, PrFile, PrQueryData, Pull, RESOLVE_MUTATION,
    ReplyComment, THREADS_QUERY, commentable, github, is_bruh_review, next_page,
};
use crate::pr::{Comment, IssueComment, bruh_threads, is_summary};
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

fn pr_data(name: &str) -> PrQueryData {
    response::<GraphqlResponse<PrQueryData>>(name)
        .into_data()
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

// (a) The client's deserializers parse each real response and find what they rely on.

#[test]
fn rest_responses_parse() {
    let pull: Pull = response("rest/get_pull");
    assert!(
        pull.head.sha.len() == 40 && pull.head.sha.chars().all(|c| c.is_ascii_hexdigit()),
        "head sha {:?}",
        pull.head.sha
    );

    let files: Vec<PrFile> = response("rest/get_files");
    assert!(!files.is_empty());
    for f in &files {
        assert!(
            !f.filename.is_empty() && !commentable(&f.patch).is_empty(),
            "{}: no commentable lines in its patch",
            f.filename
        );
    }

    // bruh's reviews from before RFC 0023 end with the same review marker, which the
    // already-posted check looks for.
    let reviews: Vec<PostedReview> = response("rest/get_reviews");
    assert!(!reviews.is_empty());
    for r in &reviews {
        assert!(
            is_bruh_review(&r.body) && r.html_url.contains("/pull/42#pullrequestreview-"),
            "review {r:?}"
        );
    }

    let posted: PostedReview = response("rest/post_review");
    assert!(
        posted.html_url.contains("#pullrequestreview-"),
        "{posted:?}"
    );

    // The PR's issue comments are bruh status comments from before RFC 0023: no summary,
    // so a post leaves them alone.
    let comments: Vec<IssueComment> = response("rest/get_issue_comments");
    assert!(
        !comments.is_empty()
            && comments
                .iter()
                .all(|c| c.id > 0 && !is_summary(&c.body) && c.html_url.contains("#issuecomment-")),
        "{comments:?}"
    );
    for name in ["rest/patch_issue_comment", "rest/post_issue_comment"] {
        let c: Comment = response(name);
        assert!(
            c.id > 0 && c.html_url.contains("#issuecomment-"),
            "{name}: {c:?}"
        );
    }
    let edited: Comment = response("rest/patch_issue_comment");
    assert!(
        comments.iter().any(|c| c.id == edited.id),
        "the edited status comment is one of the listed ones"
    );
}

#[test]
fn new_rest_calls_parse() {
    // POST /statuses/{sha}: the state and context it set.
    let f = fixture("rest/post_status");
    assert_eq!(f["status"], 201);
    let s: CommitStatus = response("rest/post_status");
    assert!(
        s.state == "success" && s.context == "bruh/review-contract-probe",
        "{s:?}"
    );
    // POST pulls/{n}/comments/{id}/replies: a review comment.
    assert_eq!(fixture("rest/post_reply")["status"], 201);
    let reply: ReplyComment = response("rest/post_reply");
    assert!(
        reply.id > 0 && !reply.body.is_empty() && reply.html_url.contains("/pull/"),
        "{reply:?}"
    );
    // DELETE issues/comments/{id}: 204 and no body, which the client reads as null.
    let f = fixture("rest/delete_issue_comment");
    assert!(f["status"] == 204 && f["response"].is_null(), "{f}");
}

#[test]
fn link_header_names_the_next_page() {
    let f = fixture("rest/get_reviews_paged");
    let link = f["headers"]["link"].as_str().unwrap();
    let next = next_page(link).unwrap_or_else(|| panic!("no next page in {link:?}"));
    assert!(
        next.starts_with("https://api.github.com/") && next.ends_with("page=2"),
        "next page {next:?} from {link:?}"
    );
}

#[test]
fn threads_query_parses() {
    let threads = pr_data("graphql/threads_query")
        .repository
        .pull_request
        .review_threads;
    let t: Vec<_> = threads
        .nodes
        .iter()
        .map(|t| {
            (
                t.is_resolved,
                t.is_outdated,
                t.line.is_some(),
                t.original_line.is_some(),
                t.comments.total_count,
            )
        })
        .collect();
    // resolved and outdated (line null); open on current code.
    assert_eq!(
        t,
        [(true, true, false, true, 1), (false, false, true, true, 1)]
    );
    for th in &threads.nodes {
        let first = &th.comments.nodes[0];
        assert!(
            th.id.starts_with("PRRT_")
                && th.viewer_can_reply
                && !th.path.is_empty()
                && first.id.starts_with("PRRC_")
                && first.database_id > 0
                && first.url.contains("#discussion_r")
                && is_bruh_review(&first.pull_request_review.body),
            "thread {th:?}"
        );
    }
    // Their comments are from before finding markers: not threads this bruh manages, so a
    // post neither re-checks nor resolves them.
    assert!(bruh_threads(threads.nodes).is_empty());
}

#[test]
fn last_pages_have_a_null_cursor() {
    let name = "graphql/threads_query_last";
    let raw = fixture(name);
    let pr = &raw["response"]["data"]["repository"]["pullRequest"];
    let conn = pr.as_object().unwrap().values().next().unwrap();
    assert!(conn["pageInfo"]["endCursor"].is_null(), "{name}: {conn}");
    let pr = pr_data(name).repository.pull_request;
    let p = &pr.review_threads.page_info;
    assert!(!p.has_next_page && p.end_cursor.is_empty(), "{name}");
}

#[test]
fn mutations_parse() {
    let v = response::<GraphqlResponse<Value>>("graphql/resolve_mutation")
        .into_data()
        .unwrap();
    assert_eq!(v["resolveReviewThread"]["thread"]["isResolved"], true);
}

#[test]
fn graphql_errors_are_errors() {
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
        let err = response::<GraphqlResponse<PrQueryData>>(name)
            .into_data()
            .unwrap_err()
            .to_string();
        assert_eq!(err, format!("GitHub GraphQL: {want}"), "{name}");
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
            "{name} changed since it was recorded: run crates/review/contract/record.sh"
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

// (b) The fake answers in GitHub's shape.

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
        // A duplicate summary, for the list and DELETE.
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

#[tokio::test(flavor = "multi_thread")]
async fn fake_rest_answers_have_githubs_shape() {
    let (fake, _dir) = busy_fake().await;
    let g = github(Some(&fake.github())).unwrap();
    let get = |p: &'static str| {
        let g = &g;
        async move { g.json::<Value>(Method::GET, p, None).await.unwrap() }
    };
    assert_shape(
        "GET pull",
        &get("/repos/o/r/pulls/7").await,
        &["rest/get_pull"],
        Keys::Subset,
        &["/head/sha"],
    );
    assert_shape(
        "GET files",
        &get("/repos/o/r/pulls/7/files?per_page=100").await,
        &["rest/get_files"],
        Keys::Subset,
        &["/filename", "/patch"],
    );
    let reviews = Value::Array(
        g.get_all::<Value>("/repos/o/r/pulls/7/reviews?per_page=100")
            .await
            .unwrap(),
    );
    assert!(reviews.as_array().is_some_and(|a| !a.is_empty()));
    assert_shape(
        "GET reviews",
        &reviews,
        &["rest/get_reviews", "rest/get_reviews_paged"],
        Keys::Subset,
        &["/body", "/html_url"],
    );
    let comments = Value::Array(
        g.get_all::<Value>("/repos/o/r/issues/7/comments?per_page=100")
            .await
            .unwrap(),
    );
    assert!(
        comments.as_array().is_some_and(|a| a.len() >= 2),
        "{comments}"
    );
    assert_shape(
        "GET issue comments",
        &comments,
        &["rest/get_issue_comments"],
        Keys::Subset,
        &["/id", "/body", "/html_url"],
    );
    let body = json!({"body": "x"});
    let summary = fake.with(|s| s.summaries()[0].0);
    let patched: Value = g
        .json(
            Method::PATCH,
            &format!("/repos/o/r/issues/comments/{summary}"),
            Some(&body),
        )
        .await
        .unwrap();
    assert_shape(
        "PATCH issue comment",
        &patched,
        &["rest/patch_issue_comment", "rest/post_issue_comment"],
        Keys::Subset,
        &["/id", "/html_url"],
    );
    let created: Value = g
        .json(Method::POST, "/repos/o/r/issues/7/comments", Some(&body))
        .await
        .unwrap();
    assert_shape(
        "POST issue comment",
        &created,
        &["rest/post_issue_comment", "rest/patch_issue_comment"],
        Keys::Subset,
        &["/id", "/html_url"],
    );
    let deleted: Value = g
        .json(Method::DELETE, "/repos/o/r/issues/comments/150", None)
        .await
        .unwrap();
    assert_shape(
        "DELETE issue comment",
        &deleted,
        &["rest/delete_issue_comment"],
        Keys::Subset,
        &[],
    );
    let review = json!({"commit_id": "abc", "event": "COMMENT", "body": "b", "comments": []});
    let posted: Value = g
        .json(Method::POST, "/repos/o/r/pulls/7/reviews", Some(&review))
        .await
        .unwrap();
    assert_shape(
        "POST review",
        &posted,
        &["rest/post_review", "rest/get_reviews"],
        Keys::Subset,
        &["/html_url"],
    );
    let reply: Value = g
        .json(
            Method::POST,
            "/repos/o/r/pulls/7/comments/1000/replies",
            Some(&body),
        )
        .await
        .unwrap();
    assert_shape(
        "POST reply",
        &reply,
        &["rest/post_reply"],
        Keys::Subset,
        &["/id", "/body", "/html_url"],
    );
    let status = json!({"state": "pending", "context": "bruh/review", "description": "d", "target_url": "https://example/comment/1"});
    let set: Value = g
        .json(Method::POST, "/repos/o/r/statuses/abc", Some(&status))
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
        .get(format!(
            "{}/repos/o/r/pulls/7/reviews?per_page=100",
            fake.url
        ))
        .bearer_auth("secret")
        .send()
        .await
        .unwrap();
    let link = resp.headers()["link"].to_str().unwrap().to_string();
    let next = next_page(&link).unwrap_or_else(|| panic!("no next page in {link:?}"));
    assert!(next.starts_with(&fake.url), "{next:?}");
    let real = fixture("rest/get_reviews_paged")["headers"]["link"]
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
    let g = github(Some(&fake.github())).unwrap();
    let url = format!("{}/graphql", fake.url);
    let graphql = |query: &'static str, variables: Value| {
        let (g, url) = (&g, &url);
        async move {
            g.json::<Value>(
                Method::POST,
                url,
                Some(&json!({"query": query, "variables": variables})),
            )
            .await
            .unwrap()
        }
    };
    let vars = json!({"owner": "o", "name": "r", "pr": 7, "after": null});
    let fake_answer = graphql(THREADS_QUERY, vars.clone()).await;
    assert_shape(
        "threads_query",
        &fake_answer,
        &["graphql/threads_query", "graphql/threads_query_last"],
        Keys::Same,
        &[],
    );
    for (query, name, id) in [(RESOLVE_MUTATION, "resolve_mutation", "T-RC1-0")] {
        let fake_answer = graphql(query, json!({"id": id})).await;
        assert_shape(
            name,
            &fake_answer,
            &[format!("graphql/{name}")],
            Keys::Same,
            &[],
        );
    }
    fake.with(|s| s.threads_error = true);
    let fake_answer = graphql(THREADS_QUERY, vars).await;
    assert_shape(
        "a failed threads query",
        &fake_answer,
        &["graphql/error_not_found", "graphql/error_undefined_field"],
        Keys::Subset,
        &["/errors/0/message"],
    );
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
    assert!(found.len() >= 7, "{found:?}");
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
