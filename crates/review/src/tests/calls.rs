//! What a posting run costs on GitHub: GraphQL for everything but the commit status, one
//! read before it writes, progress edits throttled, and rate limits reported, not retried.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::posting::{age, finding, finished, finished_run, open_threads, opts, seen, start};
use crate::github::{ReviewComment, finding_marker, github, review_marker};
use crate::model::{Finding, Run};
use crate::pr::{Hold, holder, list_threads};
use crate::report::{merge, verify};
use crate::status::{CONTENDED, StatusFile, lock};
use crate::testutil::*;
use crate::{PostOptions, StatusOptions, Usage, fail, post, read_json, status, write_json};

fn hold() -> Hold {
    Hold {
        limit: Duration::from_secs(3600),
        poll: Duration::from_millis(5),
    }
}

/// A planned run of PR 7 in a real repository, and the fake with its head and files.
struct Live {
    repo: tempfile::TempDir,
    _tmp: tempfile::TempDir,
    out: PathBuf,
    run: Run,
    fake: FakeGitHub,
}

async fn live() -> Live {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (out, mut run) = init(crate::testutil::opts(
        repo.path(),
        commit("HEAD"),
        &tmp.path().join("run"),
    ));
    run.target.kind = "pr".into();
    run.target.pr = 7;
    run.target.repo = "o/r".into();
    write_json(&out.join("run.json"), &run).unwrap();
    let patch =
        "@@ -1,3 +1,4 @@\n package client\n \n+// A returns two.\n+func A() int { return 2 }";
    let fake = FakeGitHub::start(FakeState {
        head,
        files: vec![("pkg/client/a.go".into(), patch.into())],
        ..FakeState::default()
    })
    .await;
    Live {
        repo,
        _tmp: tmp,
        out,
        run,
        fake,
    }
}

impl Live {
    fn status_opts(&self) -> StatusOptions {
        StatusOptions {
            run_dir: self.out.clone(),
            repo_root: Some(self.repo.path().to_path_buf()),
            reviewers: reviewers(&[("all", "test/model high")]),
            github: Some(self.fake.github()),
            usage: Some(Usage::default()),
            hold: hold(),
            ..StatusOptions::default()
        }
    }

    async fn status(&self) -> String {
        let mut log = String::new();
        status(&self.status_opts(), &mut log).await.unwrap();
        log
    }

    fn post_opts(&self) -> PostOptions {
        PostOptions {
            repo_root: Some(self.repo.path().to_path_buf()),
            ..opts(&self.fake, &self.out.join("report.json"))
        }
    }

    fn summary(&self) -> String {
        self.fake.with(|s| s.summaries()[0].1.clone())
    }

    /// (REST, GraphQL queries, GraphQL mutations) since `from`.
    fn calls(&self, from: usize) -> (usize, usize, usize) {
        self.fake.with(|s| s.calls(from))
    }

    fn mark(&self) -> usize {
        self.fake.with(|s| s.log.len())
    }

    /// Two open bruh threads of an earlier review, given to reviewer `core`.
    fn two_old_threads(&mut self) {
        let comment = |line: i64| {
            let f = Finding {
                rule: "correctness/logic".into(),
                path: "README.md".into(),
                line: Some(line),
                ..Finding::default()
            };
            ReviewComment {
                path: f.path.clone(),
                line,
                side: "RIGHT".into(),
                start_line: 0,
                start_side: String::new(),
                body: format!("old\n\n{}", finding_marker(&f)),
            }
        };
        self.fake.with(|s| {
            s.reviews.push(FakeReview {
                body: format!("old\n\n{}", review_marker("abc", "d")),
                html_url: "https://example/review/1".into(),
                comment_ids: vec!["RC1-0".into(), "RC1-1".into()],
                comments: vec![comment(1), comment(40)],
            });
        });
        self.run.threads = Some(open_threads(&self.fake));
        write_json(&self.out.join("run.json"), &self.run).unwrap();
    }

    /// The five progress updates of a run with two reviewers: start, each reviewer, merge,
    /// verify. `between` runs before each but the first.
    async fn five_updates(&self, between: impl Fn()) {
        let head = self.run.target.head.clone();
        let (core, client) = (&self.run.reviewers[0], &self.run.reviewers[1]);
        self.status().await;
        std::fs::write(self.out.join(&core.result), lens_result(core, &head, &[])).unwrap();
        between();
        self.status().await;
        let f =
            crate::testutil::finding("client/spec", "high", "pkg/client/a.go", Some(4), "Wrong");
        std::fs::write(
            self.out.join(&client.result),
            lens_result(client, &head, &[f]),
        )
        .unwrap();
        between();
        self.status().await;
        let labels = reviewers(&[("all", "test/model high")]);
        merge(&[&self.out], &tooling(), &labels, Some(Usage::default())).unwrap();
        between();
        self.status().await;
        write_verdicts(&self.out, &head, &["F1 confirmed"]);
        verify(&self.out, "", Some(Usage::default())).unwrap();
        between();
        self.status().await;
    }
}

// Five progress updates close together cost one read, one comment and the pending status;
// the post reads once, writes, and reads the threads once more for the summary. REST is the
// commit status, twice, and one page of files for the line the new finding names.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_quick_progress_updates_makes_few_calls() {
    let mut l = live().await;
    l.two_old_threads();
    l.five_updates(|| {}).await;
    assert_eq!(
        l.calls(0),
        (1, 1, 1),
        "{:?}",
        l.fake.with(|s| s.log.clone())
    );
    let mark = l.mark();
    post(&l.post_opts(), &mut String::new()).await.unwrap();
    // Writes: the posting checklist, the review, two threads, the outcome.
    assert_eq!(
        l.calls(mark),
        (2, 2, 5),
        "{:?}",
        l.fake.with(|s| s.log.clone())
    );
    l.fake.with(|s| {
        assert_eq!(s.posted.len(), 1);
        assert_eq!(s.posted[0].comments.len(), 1, "inline from the files");
        assert_eq!(s.resolved.len(), 2);
        assert_eq!(s.statuses.len(), 2);
        assert_eq!(s.count("GET /repos/o/r/pulls/7/files"), 1);
    });
}

// Updates a minute apart each look at the summary alone and edit it.
#[tokio::test(flavor = "multi_thread")]
async fn a_spaced_progress_update_reads_one_comment_and_edits_it() {
    let mut l = live().await;
    l.two_old_threads();
    l.five_updates(|| age(&l.out, 61)).await;
    assert_eq!(
        l.calls(0),
        (1, 5, 5),
        "{:?}",
        l.fake.with(|s| s.log.clone())
    );
    l.fake.with(|s| {
        assert_eq!(s.count("GraphQL read_query"), 1);
        assert_eq!(s.count("GraphQL comment_query"), 4);
        assert_eq!((s.creates, s.edits), (1, 4));
    });
    assert!(l.summary().contains("- [x] Verify: 1 confirmed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_checklist_is_not_edited_until_the_hold_needs_it() {
    let l = live().await;
    l.status().await;
    let mark = l.mark();
    age(&l.out, 61);
    l.status().await;
    assert_eq!(l.calls(mark), (0, 0, 0), "nothing new to show");
    // Spend alone is nothing new.
    age(&l.out, 61);
    let spent = StatusOptions {
        usage: Some(Usage {
            requests: 9,
            input: 9000,
            output: 90,
            ..Usage::default()
        }),
        ..l.status_opts()
    };
    status(&spent, &mut String::new()).await.unwrap();
    assert_eq!(l.calls(mark), (0, 0, 0), "only the spend changed");
    // A quarter of the hold limit: written again, so the hold stays fresh.
    age(&l.out, 900);
    l.status().await;
    assert_eq!(l.calls(mark), (0, 1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn few_points_left_skip_progress_edits_but_not_the_post() {
    let l = live().await;
    l.fake.with(|s| s.remaining = Some(100));
    l.five_updates(|| age(&l.out, 61)).await;
    l.fake.with(|s| assert_eq!((s.creates, s.edits), (1, 0)));
    // The hold is refreshed all the same once it is a quarter of its limit old.
    age(&l.out, 900);
    l.status().await;
    l.fake.with(|s| assert_eq!((s.creates, s.edits), (1, 1)));
    post(&l.post_opts(), &mut String::new()).await.unwrap();
    let body = l.summary();
    assert!(body.contains("### bruh code review: NAK"), "{body}");
}

// A waiting run polls the one comment, writes nothing, and reads the PR again once it is
// free.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_run_polls_only_the_summary() {
    let l = live().await;
    let other = format!(
        "x\n<!-- bruh-code-review live run=other since={} -->\n<!-- bruh-code-review summary -->",
        crate::gofmt::now().0
    );
    l.fake.with(|s| {
        s.comments.insert(101, other);
    });
    let so = l.status_opts();
    let waiting = tokio::spawn(async move {
        let mut log = String::new();
        status(&so, &mut log).await.unwrap();
        log
    });
    seen(&l.fake, &waiting, "GraphQL comment_query", 4).await;
    l.fake.with(|s| {
        let (rest, queries, mutations) = s.calls(0);
        assert_eq!((rest, mutations), (0, 0), "{:?}", s.log);
        assert_eq!(s.count("GraphQL read_query"), 1);
        assert_eq!(queries, 1 + s.count("GraphQL comment_query"));
        s.comments
            .insert(101, "x\n<!-- bruh-code-review summary -->".into());
    });
    let log = finished(waiting).await;
    assert!(log.contains("waiting for run other"), "{log}");
    l.fake.with(|s| {
        assert_eq!(s.count("GraphQL read_query"), 2);
        assert_eq!((s.creates, s.edits), (0, 1));
    });
}

// A run that lost the start race sees the other's hold at its next edit and waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_progress_update_waits_when_another_run_took_the_summary() {
    let l = live().await;
    l.status().await;
    let since = crate::gofmt::now().0;
    let other = format!(
        "x\n<!-- bruh-code-review live run=other since={since} -->\n<!-- bruh-code-review summary -->"
    );
    l.fake.with(|s| {
        s.comments.insert(101, other.clone());
    });
    let head = &l.run.target.head;
    let core = &l.run.reviewers[0];
    std::fs::write(l.out.join(&core.result), lens_result(core, head, &[])).unwrap();
    age(&l.out, 61);
    let so = l.status_opts();
    let waiting = tokio::spawn(async move { status(&so, &mut String::new()).await.unwrap() });
    seen(&l.fake, &waiting, "GraphQL comment_query", 3).await;
    assert_eq!(l.summary(), other, "overwrote the other run");
    l.fake.with(|s| {
        s.comments
            .insert(101, "x\n<!-- bruh-code-review summary -->".into());
    });
    finished(waiting).await;
    assert_eq!(holder(&l.summary()).unwrap().0, l.run.id);
}

// Deleted between the read and the edit, by progress and then by the post: each time the edit
// finds nothing and the summary is made anew.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_deleted_before_its_edit_is_created_again() {
    let l = live().await;
    l.status().await;
    let head = &l.run.target.head;
    let (core, client) = (&l.run.reviewers[0], &l.run.reviewers[1]);
    std::fs::write(l.out.join(&core.result), lens_result(core, head, &[])).unwrap();
    age(&l.out, 61);
    let go = Arc::new(tokio::sync::Notify::new());
    l.fake.with(|s| s.stall_edit = Some(go.clone()));
    let mark = l.mark();
    let so = l.status_opts();
    let progress = tokio::spawn(async move { status(&so, &mut String::new()).await.unwrap() });
    seen(&l.fake, &progress, "stalled", 1).await;
    l.fake.with(|s| s.comments.clear());
    go.notify_one();
    assert_eq!(finished(progress).await, "https://example/comment/102");
    l.fake.with(|s| {
        assert_eq!(
            s.log[mark..],
            [
                "GraphQL comment_query",
                "stalled",
                "GraphQL update_comment_mutation",
                "GraphQL read_query",
                "GraphQL add_comment_mutation",
            ]
        );
        assert_eq!(s.summaries().len(), 1);
    });
    let st: StatusFile = read_json(&l.out.join("status.json")).unwrap();
    assert_eq!((st.comment_id, st.node_id.as_str()), (102, "IC_102"));

    std::fs::write(l.out.join(&client.result), lens_result(client, head, &[])).unwrap();
    let labels = reviewers(&[("all", "test/model high")]);
    merge(&[&l.out], &tooling(), &labels, Some(Usage::default())).unwrap();
    l.fake.with(|s| s.stall_edit = Some(go.clone()));
    let po = l.post_opts();
    let posting = tokio::spawn(async move { post(&po, &mut String::new()).await.unwrap() });
    seen(&l.fake, &posting, "stalled", 2).await;
    l.fake.with(|s| s.comments.clear());
    go.notify_one();
    let posted = finished(posting).await;
    assert_eq!(
        posted.summary_url.as_deref(),
        Some("https://example/comment/103")
    );
    l.fake.with(|s| {
        assert_eq!(s.summaries().len(), 1);
        assert!(s.summaries()[0].1.contains("### bruh code review: ACK"));
    });
}

// The clock is read once the edit is done: what a slow call took does not count against the
// next one's throttle.
#[tokio::test(flavor = "multi_thread")]
async fn the_throttle_counts_from_the_finished_edit() {
    let l = live().await;
    let go = Arc::new(tokio::sync::Notify::new());
    l.status().await;
    let head = &l.run.target.head;
    let core = &l.run.reviewers[0];
    std::fs::write(l.out.join(&core.result), lens_result(core, head, &[])).unwrap();
    age(&l.out, 61);
    l.fake.with(|s| s.stall_edit = Some(go.clone()));
    let so = l.status_opts();
    let progress = tokio::spawn(async move { status(&so, &mut String::new()).await.unwrap() });
    seen(&l.fake, &progress, "stalled", 1).await;
    // The clock counts seconds, so one has to pass.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let released = crate::gofmt::now().0;
    go.notify_one();
    finished(progress).await;
    let st: StatusFile = read_json(&l.out.join("status.json")).unwrap();
    assert!(st.edited >= released, "{} < {released}", st.edited);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_on_a_read_is_named_and_not_retried() {
    let fake = start("abc").await;
    fake.with(|s| s.limit_graphql = Some(""));
    let (_d, path) = finished_run("r1", "abc", Vec::new(), Some(Vec::new()));
    let err = post(&opts(&fake, &path), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "GitHub GraphQL primary rate limit exceeded, resets at 2030-01-01T00:00:00Z: "
        ),
        "{err}"
    );
    fake.with(|s| assert_eq!(s.log, ["GraphQL read_query"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_status_warns_and_the_post_stands() {
    for (retry, want) in [
        (
            0,
            "primary rate limit exceeded, resets at 2030-01-01T00:00:00Z",
        ),
        (60, "secondary rate limit exceeded, retry after 60 s"),
    ] {
        let fake = start("abc").await;
        fake.with(|s| s.limit_statuses = Some(retry));
        let f = finding("F1", "correctness/logic", 1, "Wrong");
        let (_d, path) = finished_run("r1", "abc", vec![f], Some(Vec::new()));
        let mut log = String::new();
        let o = post(&opts(&fake, &path), &mut log).await.unwrap();
        assert!(o.summary_url.is_some() && o.review_url.is_some(), "{o:?}");
        assert!(
            log.contains("warning: the bruh/review status failure is not set: GitHub REST ")
                && log.contains(want),
            "{log}"
        );
        fake.with(|s| {
            assert!(s.statuses.is_empty());
            assert_eq!(s.count("POST /repos/o/r/statuses/abc"), 1);
            assert!(s.summaries()[0].1.contains("### bruh code review: NAK"));
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_pending_status_is_not_tried_again() {
    let l = live().await;
    l.fake.with(|s| s.limit_statuses = Some(0));
    l.five_updates(|| age(&l.out, 61)).await;
    l.fake.with(|s| {
        let head = s.head.clone();
        assert_eq!(s.count(&format!("POST /repos/o/r/statuses/{head}")), 1);
        assert_eq!((s.creates, s.edits), (1, 4));
    });
}

// Only GitHub refusing the review itself moves findings into the summary.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_position_lists_in_the_summary_but_a_rate_limit_fails() {
    let fake = start("abc").await;
    fake.with(|s| s.reject = true);
    let f = || vec![finding("F1", "correctness/logic", 1, "Wrong")];
    let (_d, path) = finished_run("r1", "abc", f(), Some(Vec::new()));
    let mut log = String::new();
    let o = post(&opts(&fake, &path), &mut log).await.unwrap();
    assert!(o.review_url.is_none(), "{o:?}");
    assert!(log.contains("Line could not be resolved"), "{log}");
    let body = fake.with(|s| s.summaries()[0].1.clone());
    assert!(body.contains("Findings not on a changed line:"), "{body}");

    let fake = start("abc").await;
    fake.with(|s| s.limit_graphql = Some("add_review"));
    let (_d, path) = finished_run("r2", "abc", f(), Some(Vec::new()));
    let err = post(&opts(&fake, &path), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("rate limit"), "{err}");
    fake.with(|s| {
        assert!(s.posted.is_empty());
        assert_eq!(s.count("GraphQL add_review_mutation"), 1);
        assert_eq!(s.bruh_statuses(), [("abc".into(), "error".into())]);
        assert!(
            !s.summaries()[0]
                .1
                .contains("Findings not on a changed line")
        );
    });
}

// GitHub puts a reply into the viewer's unsubmitted review, so none is sent then; and a
// reply that did not arrive is reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_would_not_show_is_reported() {
    for (pending, fails) in [(true, false), (false, true)] {
        let fake = start("abc").await;
        let f = vec![finding("F1", "correctness/logic", 1, "Wrong")];
        let (_d1, first) = finished_run("r1", "abc", f, Some(Vec::new()));
        post(&opts(&fake, &first), &mut String::new())
            .await
            .unwrap();
        fake.with(|s| {
            s.pending_review = pending;
            s.reply_fails = fails;
        });
        let (_d2, second) = finished_run("r2", "abc", Vec::new(), Some(open_threads(&fake)));
        let mut log = String::new();
        post(&opts(&fake, &second), &mut log).await.unwrap();
        let want = if pending {
            "you have a pending review on this PR, so thread T-RC1-0 stays open"
        } else {
            "warning: could not reply in thread T-RC1-0"
        };
        assert!(log.contains(want), "{log}");
        fake.with(|s| {
            assert!(s.replies.is_empty());
            assert_eq!(s.resolved.is_empty(), pending, "{:?}", s.resolved);
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spent_graphql_quota_still_releases_the_summary() {
    let l = live().await;
    l.five_updates(|| {}).await;
    l.fake.with(|s| s.limit_graphql = Some(""));
    let mark = l.mark();
    let err = post(&l.post_opts(), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("GraphQL primary rate limit"), "{err}");
    let body = l.summary();
    assert!(
        holder(&body).is_none()
            && body.contains("### bruh code review: failed")
            && body.contains("The open threads could not be listed."),
        "{body}"
    );
    let head = &l.run.target.head;
    l.fake.with(|s| {
        assert_eq!(s.bruh_statuses().pop().unwrap().1, "error");
        // The read, the cleanup's one attempt at GraphQL, then REST.
        assert_eq!(
            s.log[mark..],
            [
                "GraphQL read_query".to_string(),
                "GraphQL read_query".to_string(),
                "GET /repos/o/r/issues/7/comments".to_string(),
                "PATCH /repos/o/r/issues/comments/101".to_string(),
                format!("POST /repos/o/r/statuses/{head}"),
            ]
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_over_rest_leaves_another_runs_summary() {
    let l = live().await;
    l.five_updates(|| {}).await;
    let other =
        "x\n<!-- bruh-code-review live run=other since=1 -->\n<!-- bruh-code-review summary -->";
    l.fake.with(|s| {
        s.comments.insert(101, other.into());
        s.limit_graphql = Some("");
        s.statuses.clear();
    });
    let mark = l.mark();
    let err = post(&l.post_opts(), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("rate limit"), "{err}");
    assert_eq!(l.summary(), other);
    l.fake.with(|s| {
        assert!(s.statuses.is_empty());
        // REST looked, and wrote nothing.
        assert_eq!(
            s.log[mark..].last().unwrap(),
            "GET /repos/o/r/issues/7/comments"
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiter_stops_when_the_holder_loses_its_marker() {
    let l = live().await;
    let since = crate::gofmt::now().0;
    let held = format!(
        "x\n<!-- bruh-code-review live run=other since={since} -->\n<!-- bruh-code-review summary -->"
    );
    l.fake.with(|s| {
        s.comments.insert(101, held.clone());
    });
    let so = l.status_opts();
    let waiting = tokio::spawn(async move { status(&so, &mut String::new()).await.unwrap() });
    seen(&l.fake, &waiting, "GraphQL comment_query", 2).await;
    l.fake.with(|s| {
        s.comments.insert(101, format!("{held}\nA person's note."));
    });
    finished(waiting).await;
    assert_eq!(holder(&l.summary()).unwrap().0, l.run.id);
}

// A mutation that answers without the comment did not write it: the run fails, and the
// summary that is there is not taken for a duplicate.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_mutation_without_a_comment_is_an_error() {
    let empty = [
        serde_json::Value::Null,
        serde_json::json!({"id": "IC_101"}),
        serde_json::json!({"url": "https://example/comment/101"}),
    ]
    .into_iter()
    .flat_map(|c| {
        [
            (
                "update_comment",
                serde_json::json!({"data": {"updateIssueComment": {"issueComment": c}}}),
            ),
            (
                "add_comment",
                serde_json::json!({"data": {"addComment": {"commentEdge": {"node": c}}}}),
            ),
        ]
    });
    for (document, answer) in empty {
        let fake = start("abc").await;
        if document == "update_comment" {
            fake.with(|s| {
                s.comments
                    .insert(101, "x\n<!-- bruh-code-review summary -->".into());
            });
        }
        fake.with(|s| s.replay = Some((document, answer)));
        let (_d, path) = finished_run("r1", "abc", Vec::new(), Some(Vec::new()));
        let err = post(&opts(&fake, &path), &mut String::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("without the comment"), "{document}: {err}");
        fake.with(|s| {
            assert!(s.deleted.is_empty() && s.statuses.is_empty(), "{document}");
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_and_a_single_line_are_sent_as_threads() {
    let fake = start("abc").await;
    let mut range = finding("F1", "correctness/logic", 2, "Range");
    range.start_line = Some(1);
    let single = finding("F2", "tests/claim", 3, "Single");
    let (_d, path) = finished_run("r1", "abc", vec![range, single], Some(Vec::new()));
    // Paged, the files are on the second page.
    fake.with(|s| s.paged = true);
    post(&opts(&fake, &path), &mut String::new()).await.unwrap();
    fake.with(|s| {
        assert_eq!(s.count("GET /repos/o/r/pulls/7/files"), 2);
        let fields: Vec<_> = s
            .posted_threads
            .iter()
            .map(|t| {
                let mut t = t.as_object().unwrap().clone();
                t.remove("body");
                serde_json::Value::Object(t)
            })
            .collect();
        assert_eq!(
            fields,
            [
                serde_json::json!({"path": "pkg/a.go", "startLine": 1, "startSide": "RIGHT",
                    "line": 2, "side": "RIGHT"}),
                serde_json::json!({"path": "pkg/a.go", "line": 3, "side": "RIGHT"}),
            ]
        );
    });
}

/// The flags and cursors of each read: comments, reviews, threads.
fn pages(fake: &FakeGitHub) -> Vec<serde_json::Value> {
    fake.with(|s| {
        std::mem::take(&mut s.reads)
            .iter()
            .map(|v| {
                serde_json::json!([
                    v["comments"],
                    v["commentsAfter"],
                    v["reviews"],
                    v["reviewsAfter"],
                    v["threads"],
                    v["threadsAfter"]
                ])
            })
            .collect()
    })
}

// Three comments, five or six reviews and two threads, one item per page, with what matters
// on the last page of reviews: each connection is followed with its own cursor until it
// ends, and no further. Planning asks for the threads alone.
#[tokio::test(flavor = "multi_thread")]
async fn every_page_of_a_read_is_followed() {
    let fake = start("abc").await;
    fake.with(|s| {
        for id in [11, 12] {
            s.comments.insert(id, "A person's comment.".into());
        }
        for _ in 0..4 {
            s.reviews.push(FakeReview {
                body: "a person's review".into(),
                ..FakeReview::default()
            });
        }
    });
    let f = |line| finding("F1", "correctness/logic", line, "Wrong");
    let (_d1, first) = finished_run("r1", "abc", vec![f(1), f(2)], Some(Vec::new()));
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    fake.with(|s| s.paged = true);
    pages(&fake);

    // Posted before: only the fifth review says so.
    let mut log = String::new();
    post(&opts(&fake, &first), &mut log).await.unwrap();
    assert!(
        log.contains("already posted: https://example/review/5"),
        "{log}"
    );
    let (n, c1, c2) = (serde_json::Value::Null, "comment:1", "comment:2");
    let r = |i: i64| format!("review:{i}");
    let t = "thread:1";
    let want = [
        serde_json::json!([true, n, true, n, true, n]),
        serde_json::json!([true, c1, true, r(1), true, t]),
        serde_json::json!([true, c2, true, r(2), false, t]),
        serde_json::json!([false, c2, true, r(3), false, t]),
        serde_json::json!([false, c2, true, r(4), false, t]),
    ];
    assert_eq!(pages(&fake), want);

    // The viewer's pending review is on the sixth and last page.
    fake.with(|s| s.pending_review = true);
    let (_d2, second) = finished_run("r2", "abc", Vec::new(), Some(open_threads(&fake)));
    let mut log = String::new();
    post(&opts(&fake, &second), &mut log).await.unwrap();
    assert!(log.contains("you have a pending review"), "{log}");
    fake.with(|s| assert!(s.resolved.is_empty(), "{:?}", s.resolved));
    pages(&fake);

    let g = github(Some(&fake.github())).unwrap();
    assert_eq!(list_threads(&g, "o/r", 7).await.unwrap().len(), 2);
    assert_eq!(
        pages(&fake),
        [
            serde_json::json!([false, n, false, n, true, n]),
            serde_json::json!([false, n, false, n, true, t]),
        ]
    );
}

// The post's read fails while the run holds the summary: the hold is released all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_releases_the_summary() {
    let l = live().await;
    l.five_updates(|| {}).await;
    l.fake.with(|s| s.threads_error = true);
    // A dry run fails the same way and cleans up nothing.
    let held = l.summary();
    let status_file = std::fs::read(l.out.join("status.json")).unwrap();
    let mark = l.mark();
    let dry = PostOptions {
        dry_run: true,
        ..l.post_opts()
    };
    post(&dry, &mut String::new()).await.unwrap_err();
    assert_eq!(l.calls(mark), (0, 1, 0));
    assert_eq!(l.summary(), held);
    assert_eq!(
        std::fs::read(l.out.join("status.json")).unwrap(),
        status_file
    );
    let err = post(&l.post_opts(), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Could not resolve to a PullRequest"), "{err}");
    let body = l.summary();
    assert!(
        holder(&body).is_none() && body.contains("### bruh code review: failed"),
        "{body}"
    );
    let last = l.fake.with(|s| s.bruh_statuses().pop().unwrap().1);
    assert_eq!(last, "error");
}

// A comment that is no longer marked as the summary is someone's note now.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_without_its_marker_is_left_alone() {
    let l = live().await;
    l.status().await;
    l.fake.with(|s| {
        s.comments.insert(101, "A person's note.".into());
    });
    let head = &l.run.target.head;
    let core = &l.run.reviewers[0];
    std::fs::write(l.out.join(&core.result), lens_result(core, head, &[])).unwrap();
    age(&l.out, 61);
    l.status().await;
    l.fake.with(|s| {
        assert_eq!(s.comments[&101], "A person's note.");
        assert_eq!(s.summaries()[0].0, 102);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_first_updates_make_one_summary() {
    let l = live().await;
    // Both read the PR before either may write.
    let held = lock(&l.out).await.unwrap();
    let update = || {
        let so = l.status_opts();
        tokio::spawn(async move { status(&so, &mut String::new()).await.unwrap() })
    };
    let (first, second) = (update(), update());
    seen(&l.fake, &second, "GraphQL read_query", 2).await;
    drop(held);
    assert_eq!(finished(first).await, finished(second).await);
    l.fake.with(|s| {
        assert_eq!(s.creates, 1, "{:?}", s.log);
        assert_eq!(s.statuses.len(), 1);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_of_another_repository_is_not_used() {
    let l = live().await;
    l.status().await;
    let path = l.out.join("status.json");
    let mut st: StatusFile = read_json(&path).unwrap();
    st.repo = "o/other".into();
    st.url = "https://example/other".into();
    write_json(&path, &st).unwrap();
    l.fake.with(|s| {
        s.comments.clear();
        s.statuses.clear();
    });
    let log = l.status().await;
    assert_eq!(log, "status: https://example/comment/102\n");
    l.fake
        .with(|s| assert_eq!(s.statuses.len(), 1, "pending on this repository"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pending_status_is_set_by_the_next_update() {
    let l = live().await;
    l.fake.with(|s| s.failing_statuses = 1);
    let err = status(&l.status_opts(), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("503"), "{err}");
    let mark = l.mark();
    l.status().await;
    // Within the throttle: the status alone.
    assert_eq!(l.calls(mark), (1, 0, 0));
    l.fake
        .with(|s| assert_eq!(s.statuses.last().unwrap().state, "pending"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_shows_the_threads_a_pending_review_holds_back() {
    let fake = start("abc").await;
    let f = vec![finding("F1", "correctness/logic", 1, "Wrong")];
    let (_d1, first) = finished_run("r1", "abc", f, Some(Vec::new()));
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    fake.with(|s| s.pending_review = true);
    let (_d2, second) = finished_run("r2", "abc", Vec::new(), Some(open_threads(&fake)));
    let dry = PostOptions {
        dry_run: true,
        ..opts(&fake, &second)
    };
    let mut out = String::new();
    post(&dry, &mut out).await.unwrap();
    let plan: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(plan["resolve"], serde_json::json!([]), "{out}");
    assert_eq!(plan["still_open"], serde_json::json!(["T-RC1-0"]), "{out}");
}

// The stale refusal releases its hold through REST when the edit is rate limited.
#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_stale_release_goes_through_rest() {
    let l = live().await;
    l.five_updates(|| {}).await;
    l.fake.with(|s| {
        s.head = "0".repeat(40);
        s.limit_graphql = Some("update_comment");
        s.statuses.clear();
    });
    let mark = l.mark();
    let err = post(&l.post_opts(), &mut String::new()).await.unwrap_err();
    assert!(err.is_stale(), "{err}");
    let body = l.summary();
    assert!(
        holder(&body).is_none() && body.contains("was not posted: the PR head is now"),
        "{body}"
    );
    let st: StatusFile = read_json(&l.out.join("status.json")).unwrap();
    assert!(st.done);
    l.fake.with(|s| {
        assert!(s.statuses.is_empty(), "{:?}", s.statuses);
        // The first page says the PR moved; then the release reads the summary and the
        // threads, and writes through REST.
        assert_eq!(
            s.log[mark..],
            [
                "GraphQL read_query",
                "GraphQL read_query",
                "GraphQL read_query",
                "GraphQL update_comment_mutation",
                "GET /repos/o/r/issues/7/comments",
                "PATCH /repos/o/r/issues/comments/101",
            ]
        );
    });
}

// A finding about a whole file needs no patch at all.
#[tokio::test(flavor = "multi_thread")]
async fn findings_without_a_line_ask_for_no_patch() {
    let fake = start("abc").await;
    let mut whole = finding("F1", "correctness/logic", 1, "Whole file");
    whole.line = None;
    let (_d, path) = finished_run("r1", "abc", vec![whole], Some(Vec::new()));
    post(&opts(&fake, &path), &mut String::new()).await.unwrap();
    fake.with(|s| assert_eq!(s.count("GET /repos/o/r/pulls/7/files"), 0));
}

// The first page already says the PR moved: nothing more is read to refuse it, and a limit on
// the next page cannot turn the refusal into a failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_first_page_refuses_before_the_next_page() {
    let l = live().await;
    l.five_updates(|| {}).await;
    l.fake.with(|s| {
        s.head = "0".repeat(40);
        for _ in 0..2 {
            s.reviews.push(FakeReview::default());
        }
        s.paged = true;
        s.limit_next_pages = true;
        s.statuses.clear();
        s.reads.clear();
    });
    let err = post(&l.post_opts(), &mut String::new()).await.unwrap_err();
    assert!(err.is_stale(), "{err}");
    let body = l.summary();
    assert!(
        holder(&body).is_none() && body.contains("was not posted"),
        "{body}"
    );
    l.fake.with(|s| {
        assert!(s.statuses.is_empty(), "{:?}", s.statuses);
        assert!(
            s.reads.iter().all(|v| v["reviewsAfter"].is_null()),
            "{:?}",
            s.reads
        );
    });
}

// A progress edit in flight when the run is ended: the release finds the run locked and sends
// nothing until the edit has landed, so the edit cannot write the checklist over the outcome.
#[tokio::test(flavor = "multi_thread")]
async fn the_release_waits_for_a_progress_edit_in_flight() {
    let l = live().await;
    l.status().await;
    let head = &l.run.target.head;
    let core = &l.run.reviewers[0];
    std::fs::write(l.out.join(&core.result), lens_result(core, head, &[])).unwrap();
    age(&l.out, 61);
    let go = Arc::new(tokio::sync::Notify::new());
    l.fake.with(|s| s.stall_edit = Some(go.clone()));
    let so = l.status_opts();
    let progress = tokio::spawn(async move { status(&so, &mut String::new()).await.unwrap() });
    seen(&l.fake, &progress, "stalled", 1).await;
    // GraphQL reads fail from here on, so the release goes through REST.
    l.fake.with(|s| s.limit_graphql = Some("read_query"));
    let mark = l.mark();
    let so = l.status_opts();
    let ending = tokio::spawn(async move { fail(&so, "boom", &mut String::new()).await.unwrap() });
    let locked_out = async {
        while !CONTENDED.lock().unwrap().contains(&l.out) {
            assert!(!ending.is_finished(), "released past a progress edit");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), locked_out)
        .await
        .expect("the release never asked for the lock");
    go.notify_one();
    finished(progress).await;
    finished(ending).await;
    let body = l.summary();
    assert!(
        holder(&body).is_none() && body.contains("### bruh code review: failed"),
        "{body}"
    );
    let st: StatusFile = read_json(&l.out.join("status.json")).unwrap();
    assert!(st.done);
    l.fake.with(|s| {
        let error = format!("POST /repos/o/r/statuses/{}", s.head);
        assert_eq!(
            s.log[mark..],
            [
                "GraphQL update_comment_mutation",
                "GraphQL read_query",
                "GET /repos/o/r/issues/7/comments",
                "PATCH /repos/o/r/issues/comments/101",
                &error,
            ]
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_mutation_without_a_review_is_an_error() {
    let fake = start("abc").await;
    let empty = serde_json::json!({"data": {"addPullRequestReview": {"pullRequestReview": null}}});
    fake.with(|s| s.replay = Some(("add_review", empty)));
    let f = finding("F1", "correctness/logic", 1, "Wrong");
    let (_d, path) = finished_run("r1", "abc", vec![f], Some(Vec::new()));
    let err = post(&opts(&fake, &path), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("GitHub posted no review"), "{err}");
    fake.with(|s| {
        assert_eq!(s.bruh_statuses(), [("abc".into(), "error".into())]);
        assert!(s.summaries()[0].1.contains("### bruh code review: failed"));
    });
}

/// A posted review with two open threads, and the run that finds both fixed.
async fn two_fixed_threads() -> (FakeGitHub, tempfile::TempDir, PathBuf) {
    let fake = start("abc").await;
    let f = |line| finding("F1", "correctness/logic", line, "Wrong");
    let (_d, first) = finished_run("r1", "abc", vec![f(1), f(20)], Some(Vec::new()));
    fake.with(|s| {
        s.files = vec![(
            "pkg/a.go".into(),
            "@@ -1,1 +1,1 @@\n a\n@@ -20,1 +20,1 @@\n b".into(),
        )];
    });
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let (dir, second) = finished_run("r2", "abc", Vec::new(), Some(open_threads(&fake)));
    (fake, dir, second)
}

// Reply and resolve succeed or fail each on its own, data beside errors.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_done_thread_is_counted_by_what_happened() {
    let resolved = serde_json::json!({"thread": {"isResolved": true}});
    let replied = serde_json::json!({"comment": {"state": "SUBMITTED"}});
    let null = serde_json::Value::Null;
    for (reply, resolve, warning, count) in [
        (&null, &resolved, "could not reply", "2 fixed, 0 still open"),
        (
            &replied,
            &null,
            "could not resolve",
            "0 fixed, 2 still open",
        ),
    ] {
        let (fake, _dir, second) = two_fixed_threads().await;
        let answer = serde_json::json!({
            "data": {"addPullRequestReviewThreadReply": reply, "resolveReviewThread": resolve},
            "errors": [{"type": "FORBIDDEN", "message": "not this half"}],
        });
        fake.with(|s| s.replay = Some(("finish_thread", answer)));
        let mut log = String::new();
        post(&opts(&fake, &second), &mut log).await.unwrap();
        let want = format!("warning: {warning} ");
        assert!(
            log.contains(&want) && log.contains("not this half"),
            "{log}"
        );
        let body = fake.with(|s| s.summaries()[0].1.clone());
        assert!(body.contains(count), "{count}:\n{body}");
    }
}

// The reply that did arrive is not sent again when the resolve is retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_with_its_reply_is_only_resolved() {
    let (fake, _dir, second) = two_fixed_threads().await;
    fake.with(|s| {
        for id in ["RC1-0", "RC1-1"] {
            let reply = "Fixed in abc.\n\n<!-- bruh-code-review fixed -->";
            s.replies.insert(id.into(), vec![reply.into()]);
        }
    });
    post(&opts(&fake, &second), &mut String::new())
        .await
        .unwrap();
    fake.with(|s| {
        assert_eq!(s.resolved.len(), 2);
        assert!(s.replies.values().all(|r| r.len() == 1), "{:?}", s.replies);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_on_a_thread_fails_the_post_at_once() {
    let (fake, _dir, second) = two_fixed_threads().await;
    fake.with(|s| s.limit_graphql = Some("finish_thread"));
    let err = post(&opts(&fake, &second), &mut String::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("rate limit"), "{err}");
    fake.with(|s| {
        assert_eq!(s.count("GraphQL finish_thread_mutation"), 1);
        assert_eq!(s.bruh_statuses().pop().unwrap().1, "error");
    });
}

// A draft the read did not see. Refused for it, the review shows it before any reply: nothing
// is sent. Found in a reply's answer, that one reply is in the draft and its thread closed;
// the later ones wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_draft_found_while_posting_holds_the_threads_back() {
    // GitHub refuses the review for it: no reply at all.
    let (fake, _dir, second) = two_fixed_threads().await;
    let refused = serde_json::json!({"data": {"addPullRequestReview": null},
        "errors": [{"type": "UNPROCESSABLE",
            "message": "User can only have one pending review per pull request"}]});
    let new = finding("F2", "tests/claim", 1, "New");
    let (_d, third) = finished_run("r3", "abc", vec![new], Some(open_threads(&fake)));
    fake.with(|s| s.replay = Some(("add_review", refused)));
    let mut log = String::new();
    post(&opts(&fake, &third), &mut log).await.unwrap();
    assert!(log.contains("you have a pending review"), "{log}");
    fake.with(|s| assert_eq!(s.count("GraphQL finish_thread_mutation"), 0));

    // A reply that lands in it: the next thread is left alone.
    let pending = serde_json::json!({"data": {
        "addPullRequestReviewThreadReply": {"comment": {"state": "PENDING"}},
        "resolveReviewThread": {"thread": {"isResolved": true}}}});
    fake.with(|s| s.replay = Some(("finish_thread", pending)));
    post(&opts(&fake, &second), &mut String::new())
        .await
        .unwrap();
    fake.with(|s| assert_eq!(s.count("GraphQL finish_thread_mutation"), 1));
}

// A single thread: no later one would mention the draft, so the reply that went there says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_put_into_a_draft_is_reported_at_once() {
    let fake = start("abc").await;
    let f = vec![finding("F1", "correctness/logic", 1, "Wrong")];
    let (_d1, first) = finished_run("r1", "abc", f, Some(Vec::new()));
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let (_d2, second) = finished_run("r2", "abc", Vec::new(), Some(open_threads(&fake)));
    let pending = serde_json::json!({"data": {
        "addPullRequestReviewThreadReply": {"comment": {"state": "PENDING"}},
        "resolveReviewThread": {"thread": {"isResolved": true}}}});
    fake.with(|s| s.replay = Some(("finish_thread", pending)));
    let mut log = String::new();
    post(&opts(&fake, &second), &mut log).await.unwrap();
    let want = "warning: GitHub put the reply in thread T-RC1-0 into your pending review: it is not public\n";
    assert!(log.contains(want), "{log}");
    assert!(!log.contains("could not reply"), "{log}");
}

// A bare report has no progress to lock out, so releasing its hold writes nothing beside it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_report_in_a_read_only_directory_is_released() {
    use std::os::unix::fs::PermissionsExt;
    let fake = start("abc").await;
    let f = vec![finding("F1", "correctness/logic", 1, "Wrong")];
    let (dir, path) = finished_run("r1", "abc", f, Some(Vec::new()));
    std::fs::remove_file(dir.path().join("run.json")).unwrap();
    let mode = |m| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m));
    mode(0o555).unwrap();
    fake.with(|s| s.failing_files = true);
    let err = post(&opts(&fake, &path), &mut String::new()).await;
    mode(0o755).unwrap();
    let err = err.unwrap_err().to_string();
    assert!(err.contains("503"), "{err}");
    fake.with(|s| {
        let body = &s.summaries()[0].1;
        assert!(
            holder(body).is_none() && body.contains("### bruh code review: failed"),
            "{body}"
        );
        assert_eq!(s.bruh_statuses(), [("abc".into(), "error".into())]);
    });
}
