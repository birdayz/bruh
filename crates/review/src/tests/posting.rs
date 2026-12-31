//! RFC 0023 against the fake GitHub: one summary comment, the `bruh/review` status, threads
//! as the finding list, a review only for new findings, nothing hidden; what bruh left on a
//! PR before RFC 0023 is left alone.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::github::{
    MARKER_PREFIX, ReviewComment, Thread, ThreadComment, ThreadComments, finding_marker,
    parse_finding_marker, review_marker,
};
use crate::model::{Finding, LensReport, RecheckThread, Report, Run, Target};
use crate::pr::{Hold, bruh_threads, holder};
use crate::report::{decide, merge, verify};
use crate::status::StatusFile;
use crate::testutil::*;
use crate::{
    PostOptions, Recheck, StatusOptions, Usage, fail, post, read_json, status, write_json,
};

const SUMMARY: &str = "<!-- bruh-code-review summary -->";

pub(super) fn finding(id: &str, rule: &str, line: i64, title: &str) -> Finding {
    Finding {
        id: id.into(),
        lenses: vec!["core".into()],
        rule: rule.into(),
        severity: "high".into(),
        status: "confirmed".into(),
        path: "pkg/a.go".into(),
        line: Some(line),
        title: title.into(),
        body: "b".into(),
        evidence: "e".into(),
        fix: "f".into(),
        ..Finding::default()
    }
}

fn pr_target(head: &str) -> Target {
    Target {
        kind: "pr".into(),
        pr: 7,
        repo: "o/r".into(),
        base: "b".into(),
        head: head.into(),
        ..Target::default()
    }
}

/// A finished run of PR 7 at `head` in a new directory: report.json and run.json, with
/// `rechecked` as the open threads its reviewer `core` was given (`None`: not planned for
/// posting).
pub(super) fn finished_run(
    id: &str,
    head: &str,
    findings: Vec<Finding>,
    rechecked: Option<Vec<RecheckThread>>,
) -> (tempfile::TempDir, PathBuf) {
    let mut rep = Report {
        version: 1,
        target: pr_target(head),
        blocking: "medium".into(),
        findings,
        verified: true,
        lenses: vec![LensReport {
            name: "core".into(),
            reviewer: "m".into(),
            complete: true,
            ..LensReport::default()
        }],
        ..Report::default()
    };
    decide(&mut rep);
    let dir = tempfile::tempdir().unwrap();
    write_json(&dir.path().join("report.json"), &rep).unwrap();
    let run = Run {
        version: 1,
        id: id.into(),
        target: pr_target(head),
        blocking: "medium".into(),
        threads: rechecked,
        ..Run::default()
    };
    write_json(&dir.path().join("run.json"), &run).unwrap();
    let path = dir.path().join("report.json");
    (dir, path)
}

/// Every open bruh thread on the fake, given to reviewer `core`.
pub(super) fn open_threads(fake: &FakeGitHub) -> Vec<RecheckThread> {
    fake.with(|s| {
        let mut out = Vec::new();
        for rv in &s.reviews {
            for (cid, c) in rv.comment_ids.iter().zip(&rv.comments) {
                let id = format!("T-{cid}");
                if s.resolved.get(&id).copied().unwrap_or(false) {
                    continue;
                }
                let m = parse_finding_marker(&c.body).unwrap();
                out.push(RecheckThread {
                    id,
                    rule: m.rule,
                    path: m.path,
                    line: m.line,
                    reviewer: "core".into(),
                    ..RecheckThread::default()
                });
            }
        }
        out
    })
}

pub(super) fn opts(fake: &FakeGitHub, report: &Path) -> PostOptions {
    PostOptions {
        report: report.to_path_buf(),
        github: Some(fake.github()),
        hold: Hold {
            limit: Duration::from_secs(3600),
            poll: Duration::from_millis(5),
        },
        ..PostOptions::default()
    }
}

pub(super) async fn start(head: &str) -> FakeGitHub {
    FakeGitHub::start(FakeState {
        head: head.into(),
        ..FakeState::default()
    })
    .await
}

/// Waits until the fake has seen `entry` `times`, while `task` runs; a task that ends early or
/// stops asking fails the test instead of hanging it.
pub(super) async fn seen<T>(fake: &FakeGitHub, task: &JoinHandle<T>, entry: &str, times: usize) {
    let log = || fake.with(|s| s.log.clone());
    let wait = async {
        while fake.with(|s| s.count(entry)) < times {
            assert!(!task.is_finished(), "ended early: {:?}", log());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    if tokio::time::timeout(PATIENCE, wait).await.is_err() {
        panic!("no {times} `{entry}`: {:?}", log());
    }
}

pub(super) async fn finished<T>(task: JoinHandle<T>) -> T {
    tokio::time::timeout(PATIENCE, task)
        .await
        .expect("the task hangs")
        .unwrap()
}

const PATIENCE: Duration = Duration::from_secs(30);

/// Makes the run's last summary write `secs` older.
pub(super) fn age(run_dir: &Path, secs: i64) {
    let path = run_dir.join("status.json");
    let mut st: StatusFile = read_json(&path).unwrap();
    st.edited -= secs;
    write_json(&path, &st).unwrap();
}

fn rule_of(c: &ReviewComment) -> String {
    parse_finding_marker(&c.body).unwrap().rule
}

// Several runs on a PR keep one summary comment, edited in place, its history one line per
// run; no other bruh issue comment appears.
#[tokio::test(flavor = "multi_thread")]
async fn one_summary_after_several_runs() {
    let fake = start("abc").await;
    for (i, id) in ["r1", "r2", "r3"].into_iter().enumerate() {
        let f = finding("F1", "correctness/logic", 1 + i as i64, "Wrong");
        let (_d, path) = finished_run(id, "abc", vec![f], Some(open_threads(&fake)));
        let o = post(&opts(&fake, &path), &mut String::new()).await.unwrap();
        assert!(
            o.summary_url.as_deref() == Some("https://example/comment/101"),
            "{o:?}"
        );
    }
    fake.with(|s| {
        assert_eq!(s.comments.len(), 1, "issue comments: {:?}", s.comments);
        assert_eq!(s.creates, 1, "the summary is created once");
        let body = &s.comments[&101];
        assert!(body.trim_end().ends_with(SUMMARY), "{body}");
        let lines: Vec<&str> = body
            .lines()
            .filter(|l| l.contains("bruh-code-review history"))
            .collect();
        assert_eq!(lines.len(), 3, "history:\n{body}");
        assert!(
            lines[0].contains("NAK · 1 new, 0 fixed, 0 still open")
                && lines[1].contains("NAK · 0 new, 0 fixed, 1 still open"),
            "{lines:?}"
        );
        assert!(
            holder(body).is_none(),
            "a finished summary holds nothing:\n{body}"
        );
        // One review, for the one new finding; later runs report it again.
        assert_eq!(s.posted.len(), 1);
    });
}

// The checklist shows in the summary while a run works and the status goes pending; the
// verdict sets success or failure; a failed run sets error.
#[tokio::test(flavor = "multi_thread")]
async fn status_follows_the_run_pending_then_verdict_or_error() {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (out, mut r) = init(crate::testutil::opts(
        repo.path(),
        commit("HEAD"),
        &tmp.path().join("run"),
    ));
    r.target.kind = "pr".into();
    r.target.pr = 7;
    r.target.repo = "o/r".into();
    write_json(&out.join("run.json"), &r).unwrap();
    let fake = start(&head).await;
    let usage = Usage {
        requests: 1,
        input: 100,
        output: 5,
        ..Usage::default()
    };
    let so = StatusOptions {
        run_dir: out.clone(),
        repo_root: Some(repo.path().to_path_buf()),
        reviewers: reviewers(&[("all", "test/model high")]),
        github: Some(fake.github()),
        usage: Some(usage),
        ..StatusOptions::default()
    };
    let summary = |fake: &FakeGitHub| fake.with(|s| s.summaries()[0].1.clone());
    status(&so, &mut String::new()).await.unwrap();
    let body = summary(&fake);
    for want in [
        "bruh code review: reviewing",
        "- [ ] Review: 0 of 2 reviewers done",
        "- [ ] `client/spec` Matches the spec",
        "test/model high",
        &format!("<!-- bruh-code-review live run={} since=", r.id),
    ] {
        assert!(
            body.contains(want),
            "started summary lacks {want:?}:\n{body}"
        );
    }
    assert!(!body.contains("bruh-code-review-status"), "{body}");
    let st = fake.with(|s| s.statuses.clone());
    assert!(
        st.len() == 1
            && st[0].sha == head
            && st[0].state == "pending"
            && st[0].context == "bruh/review"
            && st[0].target_url == "https://example/comment/101",
        "{st:?}"
    );
    // Results, merge, verify: still the one comment, still one pending status.
    let later = || age(&out, 61);
    let (core, client) = (r.reviewers[0].clone(), r.reviewers[1].clone());
    std::fs::write(out.join(&core.result), lens_result(&core, &head, &[])).unwrap();
    let f = crate::testutil::finding(
        "client/spec",
        "high",
        "pkg/client/a.go",
        Some(4),
        "Wrong, see @claude",
    );
    std::fs::write(out.join(&client.result), lens_result(&client, &head, &[f])).unwrap();
    merge(
        &[&out],
        &tooling(),
        &reviewers(&[("all", "test/model high")]),
        Some(usage),
    )
    .unwrap();
    later();
    status(&so, &mut String::new()).await.unwrap();
    assert!(summary(&fake).contains("bruh code review: verifying"));
    write_verdicts(&out, &head, &["F1 confirmed"]);
    verify(&out, "", Some(usage)).unwrap();
    later();
    status(&so, &mut String::new()).await.unwrap();
    assert!(summary(&fake).contains("- [x] Verify: 1 confirmed"));
    let po = PostOptions {
        repo_root: Some(repo.path().to_path_buf()),
        ..opts(&fake, &out.join("report.json"))
    };
    let o = post(&po, &mut String::new()).await.unwrap();
    let body = summary(&fake);
    for want in [
        "### bruh code review: NAK",
        "Findings not on a changed line:",
        "Wrong, see @\u{200b}claude",
        "Blocking:",
        "History:",
    ] {
        assert!(body.contains(want), "final summary lacks {want:?}:\n{body}");
    }
    assert!(
        holder(&body).is_none() && !body.contains("@claude"),
        "{body}"
    );
    assert_eq!(
        o.summary_url.as_deref(),
        Some("https://example/comment/101")
    );
    let states: Vec<(String, String)> = fake.with(|s| s.bruh_statuses());
    assert_eq!(
        states,
        [
            (head.clone(), "pending".into()),
            (head.clone(), "failure".into())
        ]
    );
    let desc = fake.with(|s| s.statuses[1].description.clone());
    assert_eq!(desc, "NAK: 1 blocking reason");
    // A later progress update leaves the finished summary alone, also once the hold would be
    // due for a refresh.
    age(&out, 7200);
    let mark = fake.with(|s| s.log.len());
    let url = status(&so, &mut String::new()).await.unwrap();
    assert_eq!(url, "https://example/comment/101");
    assert_eq!(summary(&fake), body);
    assert_eq!(fake.with(|s| s.log.len()), mark);
    let (creates, comments) = fake.with(|s| (s.creates, s.comments.len()));
    assert!(creates == 1 && comments == 1, "{creates} {comments}");

    // An ACK on the same PR: success.
    let (_d, path) = finished_run("ack1", &head, Vec::new(), Some(Vec::new()));
    post(&opts(&fake, &path), &mut String::new()).await.unwrap();
    let last = fake.with(|s| s.statuses.last().cloned().unwrap());
    assert!(
        last.state == "success" && last.description == "ACK: nothing blocking",
        "{last:?}"
    );

    // A run that fails after it took the summary: error, and the summary says so.
    let tmp2 = tempfile::tempdir().unwrap();
    let (out2, mut r2) = init(crate::testutil::opts(
        repo.path(),
        commit("HEAD"),
        &tmp2.path().join("run"),
    ));
    r2.target = r.target.clone();
    write_json(&out2.join("run.json"), &r2).unwrap();
    let so2 = StatusOptions {
        run_dir: out2.clone(),
        ..so.clone()
    };
    status(&so2, &mut String::new()).await.unwrap();
    fail(&so2, "the verifier crashed", &mut String::new())
        .await
        .unwrap();
    age(&out2, 7200);
    let mark = fake.with(|s| s.log.len());
    status(&so2, &mut String::new()).await.unwrap();
    assert_eq!(fake.with(|s| s.log.len()), mark);
    let last = fake.with(|s| s.statuses.last().cloned().unwrap());
    assert!(last.state == "error" && last.sha == head, "{last:?}");
    let body = summary(&fake);
    assert!(
        body.contains("### bruh code review: failed")
            && body.contains("The review failed: the verifier crashed")
            && holder(&body).is_none(),
        "{body}"
    );
    assert_eq!(fake.with(|s| s.comments.len()), 1);
}

// Re-running on an unchanged commit with nothing new edits the summary and the status and
// posts no review.
#[tokio::test(flavor = "multi_thread")]
async fn a_same_commit_rerun_with_no_new_finding_posts_no_review() {
    let fake = start("abc").await;
    let (_d1, first) = finished_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 2, "Wrong")],
        Some(Vec::new()),
    );
    let o1 = post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    assert!(o1.review_url.is_some());
    let (reviews, edits, statuses) = fake.with(|s| (s.posted.len(), s.edits, s.statuses.len()));
    assert_eq!(reviews, 1);
    // Another run of the same commit reports the same finding, a line further down.
    let (_d2, second) = finished_run(
        "r2",
        "abc",
        vec![finding("F1", "correctness/logic", 3, "Still wrong")],
        Some(open_threads(&fake)),
    );
    let mut log = String::new();
    let o2 = post(&opts(&fake, &second), &mut log).await.unwrap();
    fake.with(|s| {
        assert_eq!(s.posted.len(), 1, "a second review: {:?}", s.posted);
        assert!(s.edits > edits, "the summary was not edited");
        assert_eq!(s.statuses.len(), statuses + 1, "the status was not set");
        assert_eq!(s.comments.len(), 1);
        assert!(s.resolved.is_empty() && s.replies.is_empty());
    });
    assert!(o2.review_url.is_none(), "{o2:?}");
    // The same report posted twice: the marker finds the first review.
    let mut log = String::new();
    let o3 = post(&opts(&fake, &first), &mut log).await.unwrap();
    assert!(
        log.contains("already posted") && o3.review_url == o1.review_url,
        "{log}"
    );
    assert_eq!(fake.with(|s| s.posted.len()), 1);
}

// A fixed finding's thread is resolved with `Fixed in <sha>.`; the still-open one stays open
// and is not posted again; only the new finding is posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_resolves_its_thread_and_only_new_findings_are_posted() {
    let fake = start("abc").await;
    let (_d1, first) = finished_run(
        "r1",
        "abc",
        vec![
            finding("F1", "correctness/logic", 1, "Fixed later"),
            finding("F2", "tests/claim", 2, "Stays"),
        ],
        Some(Vec::new()),
    );
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let ids: Vec<(String, String)> = fake.with(|s| {
        s.reviews[0]
            .comment_ids
            .iter()
            .zip(&s.reviews[0].comments)
            .map(|(id, c)| (rule_of(c), id.clone()))
            .collect()
    });
    let id_of = |rule: &str| ids.iter().find(|(r, _)| r == rule).unwrap().1.clone();
    // The fix lands in def; the next run re-checks both threads.
    fake.with(|s| s.head = "def".into());
    let (_d2, second) = finished_run(
        "r2",
        "def",
        vec![
            finding("F1", "tests/claim", 2, "Stays"),
            finding("F2", "security/input", 3, "New"),
        ],
        Some(open_threads(&fake)),
    );
    let mut log = String::new();
    post(&opts(&fake, &second), &mut log).await.unwrap();
    let fixed = id_of("correctness/logic");
    let stays = id_of("tests/claim");
    fake.with(|s| {
        assert_eq!(s.posted.len(), 2, "{:?}", s.posted);
        let new = &s.posted[1];
        assert_eq!(
            new.comments.iter().map(rule_of).collect::<Vec<_>>(),
            ["security/input"],
            "only the new finding is posted"
        );
        assert!(
            new.body.starts_with("bruh code review: 1 new finding on `def` — see the [summary](https://example/comment/101).")
                && new.body.trim_end().ends_with("-->")
                && new.event == "COMMENT",
            "{}",
            new.body
        );
        assert_eq!(
            s.resolved.keys().cloned().collect::<Vec<_>>(),
            [format!("T-{fixed}")]
        );
        let reply = &s.replies[&fixed];
        assert!(
            reply.len() == 1 && reply[0].starts_with("Fixed in def.\n"),
            "{reply:?}"
        );
        assert!(!s.replies.contains_key(&stays));
        let body = &s.comments[&101];
        assert!(
            body.contains("1 new, 1 fixed, 1 still open")
                && body.contains("[thread](https://example/thread/")
                && body.contains("2 open findings"),
            "{body}"
        );
    });
    assert!(
        log.contains("resolved 1 bruh threads: Fixed in def."),
        "{log}"
    );
}

// A finding reported again but refuted by the verifier is not a defect: its thread is
// resolved with a reply that says so, never `Fixed in`, and nothing is posted again.
#[tokio::test(flavor = "multi_thread")]
async fn a_refuted_finding_resolves_its_thread_as_not_a_defect() {
    let fake = start("abc").await;
    let (_d1, first) = finished_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 1, "Looks wrong")],
        Some(Vec::new()),
    );
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let thread = fake.with(|s| s.reviews[0].comment_ids[0].clone());
    fake.with(|s| s.head = "def".into());
    let mut refuted = finding("F1", "correctness/logic", 1, "Looks wrong");
    refuted.status = "refuted".into();
    let (_d2, second) = finished_run("r2", "def", vec![refuted], Some(open_threads(&fake)));
    let mut log = String::new();
    post(&opts(&fake, &second), &mut log).await.unwrap();
    fake.with(|s| {
        assert_eq!(s.posted.len(), 1, "no review for a refuted finding");
        assert!(
            s.resolved.contains_key(&format!("T-{thread}")),
            "{:?}",
            s.resolved
        );
        let reply = &s.replies[&thread];
        assert!(
            reply.len() == 1
                && reply[0].starts_with("Not a defect: the verifier refuted it on def.\n"),
            "{reply:?}"
        );
    });
}

// A finding reported again under its original rule, then marked duplicate of another
// rule's finding, keeps its thread open and does not re-post the kept finding as new.
#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_across_rules_keeps_its_thread_open_and_is_not_reposted() {
    let fake = start("abc").await;
    let (_d1, first) = finished_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 1, "Same bug")],
        Some(Vec::new()),
    );
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let thread = fake.with(|s| s.reviews[0].comment_ids[0].clone());
    fake.with(|s| s.head = "def".into());
    let kept = finding("F2", "security/input", 1, "Same bug under another rule");
    let mut dup = finding("F3", "correctness/logic", 1, "Same bug");
    dup.status = "duplicate".into();
    dup.duplicate_of = "F2".into();
    let (_d2, second) = finished_run("r2", "def", vec![kept, dup], Some(open_threads(&fake)));
    let mut log = String::new();
    let out = post(&opts(&fake, &second), &mut log).await.unwrap();
    assert!(out.review_url.is_none(), "{out:?}");
    fake.with(|s| {
        assert_eq!(s.posted.len(), 1, "kept finding must not be posted as new");
        assert!(
            !s.resolved.contains_key(&format!("T-{thread}")),
            "thread must stay open: {:?}",
            s.resolved
        );
        assert!(
            !s.replies.contains_key(&thread),
            "must not reply Fixed in: {:?}",
            s.replies
        );
        let body = &s.comments[&101];
        assert!(body.contains("0 new, 0 fixed, 1 still open"), "{body}");
    });
}

// A thread matched only by a duplicate of a refuted finding is not a defect either,
// so it resolves with the refuted reply instead of staying open forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_of_a_refuted_finding_resolves_its_thread_as_not_a_defect() {
    let fake = start("abc").await;
    let (_d1, first) = finished_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 1, "Same non-bug")],
        Some(Vec::new()),
    );
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let thread = fake.with(|s| s.reviews[0].comment_ids[0].clone());
    fake.with(|s| s.head = "def".into());
    let mut target = finding("F2", "security/input", 1, "Same non-bug under another rule");
    target.status = "refuted".into();
    let mut dup = finding("F3", "correctness/logic", 1, "Same non-bug");
    dup.status = "duplicate".into();
    dup.duplicate_of = "F2".into();
    let (_d2, second) = finished_run("r2", "def", vec![target, dup], Some(open_threads(&fake)));
    let mut log = String::new();
    let out = post(&opts(&fake, &second), &mut log).await.unwrap();
    assert!(out.review_url.is_none(), "{out:?}");
    fake.with(|s| {
        assert_eq!(
            s.posted.len(),
            1,
            "no review for a duplicate of a refuted finding"
        );
        assert!(
            s.resolved.contains_key(&format!("T-{thread}")),
            "thread must be resolved: {:?}",
            s.resolved
        );
        let reply = &s.replies[&thread];
        assert!(
            reply.len() == 1
                && reply[0].starts_with("Not a defect: the verifier refuted it on def.\n"),
            "{reply:?}"
        );
    });
}

// A thread a person answered in is never resolved, replied to, edited or hidden, whatever
// the run found; nor is a thread a person started.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_with_a_persons_reply_is_left_alone() {
    let fake = FakeGitHub::start(FakeState {
        head: "abc".into(),
        human_threads: vec![("T-person".into(), "a person's review".into())],
        ..FakeState::default()
    })
    .await;
    let (_d1, first) = finished_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 1, "Disputed")],
        Some(Vec::new()),
    );
    post(&opts(&fake, &first), &mut String::new())
        .await
        .unwrap();
    let cid = fake.with(|s| s.reviews[0].comment_ids[0].clone());
    fake.with(|s| {
        s.replied.insert(cid.clone());
    });
    // Re-checked and not reported again: it would be fixed, but someone answered.
    let (_d2, second) = finished_run("r2", "abc", Vec::new(), Some(open_threads(&fake)));
    let mut log = String::new();
    post(&opts(&fake, &second), &mut log).await.unwrap();
    // Reported again: still not posted again.
    let (_d3, third) = finished_run(
        "r3",
        "abc",
        vec![finding("F1", "correctness/logic", 1, "Disputed")],
        Some(open_threads(&fake)),
    );
    post(&opts(&fake, &third), &mut String::new())
        .await
        .unwrap();
    fake.with(|s| {
        assert!(s.resolved.is_empty(), "resolved {:?}", s.resolved);
        assert!(s.replies.is_empty(), "replied {:?}", s.replies);
        assert_eq!(s.posted.len(), 1);
        assert!(
            s.comments[&101].contains("in conversation"),
            "{}",
            s.comments[&101]
        );
    });
    assert!(
        log.contains("left 1 bruh threads with a reply alone"),
        "{log}"
    );
}

// What bruh left on a PR before RFC 0023 is left as it is: its status comments, its
// full-body review and that review's threads (no finding marker) are neither deleted,
// edited, re-checked nor resolved. A person's comment quoting a summary marker is not a
// summary. Only a duplicate summary, two runs racing to create it, is deleted, keeping the
// oldest.
#[tokio::test(flavor = "multi_thread")]
async fn old_items_are_left_alone_and_only_a_duplicate_summary_is_deleted() {
    let old_review = format!(
        "### bruh code review\n\n**NAK** on `abc`\n\n{}",
        review_marker("abc", "0123456789abcdef")
    );
    let old_inline = ReviewComment {
        path: "pkg/a.go".into(),
        line: 1,
        side: "RIGHT".into(),
        start_line: 0,
        start_side: String::new(),
        body: "**<sub><sub>![HIGH](x)</sub></sub> Old**\n\n`correctness/logic` · lens core · F1"
            .into(),
    };
    let old_status = "### bruh code review: NAK\n\n…\n\n<!-- bruh-code-review-status run=old1 -->";
    let fake = FakeGitHub::start(FakeState {
        head: "abc".into(),
        reviews: vec![FakeReview {
            body: old_review.clone(),
            html_url: "https://example/review/1".into(),
            comment_ids: vec!["RC1-0".into()],
            comments: vec![old_inline],
        }],
        comments: [
            (11, old_status.to_string()),
            (12, format!("> quoting\n> {SUMMARY}\n\nWhat is this?")),
            (
                14,
                format!("### bruh code review: ACK\n\nfirst\n\n{SUMMARY}"),
            ),
            (
                15,
                format!("### bruh code review: ACK\n\nduplicate\n\n{SUMMARY}"),
            ),
        ]
        .into_iter()
        .collect(),
        ..FakeState::default()
    })
    .await;
    // A run that would resolve the old thread if it were bruh's: nothing reported, and
    // told the old thread was re-checked.
    let rechecked = vec![RecheckThread {
        id: "T-RC1-0".into(),
        rule: "correctness/logic".into(),
        path: "pkg/a.go".into(),
        line: Some(1),
        reviewer: "core".into(),
        ..RecheckThread::default()
    }];
    let (_d, path) = finished_run("r1", "abc", Vec::new(), Some(rechecked));
    let mut log = String::new();
    let o = post(&opts(&fake, &path), &mut log).await.unwrap();
    assert_eq!(o.summary_url.as_deref(), Some("https://example/comment/14"));
    fake.with(|s| {
        assert_eq!(s.deleted, [15], "only the duplicate summary");
        assert_eq!(s.comments[&11], old_status);
        assert!(s.comments.contains_key(&12), "deleted a person's comment");
        assert_eq!(s.reviews[0].body, old_review, "the old review changed");
        assert!(
            s.resolved.is_empty() && s.replies.is_empty(),
            "touched the old thread"
        );
        assert!(s.posted.is_empty() && s.creates == 0);
        assert!(!s.comments[&14].contains("thread](https://example/thread/RC1-0)"));
        assert_eq!(s.summaries().len(), 1);
    });
    assert!(
        log.contains("deleted duplicate summary https://example/comment/15"),
        "{log}"
    );
}

// A run whose head is no longer the PR's posts nothing and sets no status; a summary it
// held is released.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_head_posts_nothing_and_sets_no_status() {
    let fake = start("def").await;
    let (_d, path) = finished_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 1, "Wrong")],
        Some(Vec::new()),
    );
    let err = post(&opts(&fake, &path), &mut String::new())
        .await
        .unwrap_err();
    assert!(err.is_stale(), "{err}");
    fake.with(|s| {
        assert!(
            s.posted.is_empty()
                && s.statuses.is_empty()
                && s.comments.is_empty()
                && s.creates == 0
                && s.edits == 0
                && s.resolved.is_empty()
                && s.replies.is_empty(),
            "{s:?}"
        );
    });
    // A run holding the summary (its checklist) releases it, still setting no status.
    let (dir, path) = finished_run("r2", "abc", Vec::new(), Some(Vec::new()));
    let live = format!(
        "### bruh code review: reviewing\n\n<!-- bruh-code-review live run=r2 since={} -->\n{SUMMARY}",
        crate::gofmt::now().0
    );
    fake.with(|s| {
        s.comments.insert(101, live);
    });
    std::fs::write(
        dir.path().join("status.json"),
        r#"{"comment_id": 101, "url": "https://example/comment/101", "repo": "o/r", "started": "0001-01-01T00:00:00Z", "pending": true}"#,
    )
    .unwrap();
    let err = post(&opts(&fake, &path), &mut String::new())
        .await
        .unwrap_err();
    assert!(err.is_stale());
    fake.with(|s| {
        let body = &s.comments[&101];
        assert!(
            holder(body).is_none() && body.contains("was not posted: the PR head is now `def`"),
            "{body}"
        );
        assert!(s.posted.is_empty() && s.statuses.is_empty() && s.creates == 0);
    });
}

// Two runs on one PR: the second finds the summary held by the first's live checklist,
// waits for it to finish, then re-reads the threads, so it does not post the first's
// findings again.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_runs_serialize_on_the_summary() {
    let fake = start("abc").await;
    let f = || vec![finding("F1", "correctness/logic", 2, "Wrong")];
    // Run A holds the summary: its checklist is live.
    let (dir_a, path_a) = finished_run("runa", "abc", f(), Some(Vec::new()));
    let live = format!(
        "### bruh code review: reviewing\n\n<!-- bruh-code-review live run=runa since={} -->\n{SUMMARY}",
        crate::gofmt::now().0
    );
    fake.with(|s| {
        s.comments.insert(101, live);
    });
    std::fs::write(
        dir_a.path().join("status.json"),
        r#"{"comment_id": 101, "url": "https://example/comment/101", "repo": "o/r", "started": "0001-01-01T00:00:00Z", "pending": true}"#,
    )
    .unwrap();
    // Run B, planned from the same (empty) thread list, reports the same finding.
    let (_dir_b, path_b) = finished_run("runb", "abc", f(), Some(Vec::new()));
    let ob = opts(&fake, &path_b);
    let b = tokio::spawn(async move {
        let mut log = String::new();
        let o = post(&ob, &mut log).await;
        (o, log)
    });
    // B is waiting: it has looked at the comments again and again, and written nothing.
    seen(&fake, &b, "GraphQL comment_query", 3).await;
    fake.with(|s| {
        assert!(
            s.edits == 0 && s.creates == 0 && s.posted.is_empty() && s.statuses.is_empty(),
            "B wrote while A held the summary: {:?}",
            s.log
        );
    });
    // A finishes.
    post(&opts(&fake, &path_a), &mut String::new())
        .await
        .unwrap();
    let (ob, log) = finished(b).await;
    ob.unwrap();
    assert!(log.contains("waiting for run runa"), "{log}");
    fake.with(|s| {
        assert_eq!(
            s.posted.len(),
            1,
            "B posted A's finding again: {:?}",
            s.posted
        );
        assert_eq!(s.summaries().len(), 1);
        let body = &s.comments[&101];
        let order: Vec<bool> = body
            .lines()
            .filter(|l| l.contains("bruh-code-review history"))
            .map(|l| l.contains("run=runa"))
            .collect();
        assert_eq!(order, [true, false], "A then B:\n{body}");
        assert_eq!(s.bruh_statuses().len(), 2);
    });
    // A hold not refreshed within the limit is a gone run's, and is not waited for.
    fake.with(|s| {
        s.comments.insert(
            101,
            format!("x\n<!-- bruh-code-review live run=gone since=1 -->\n{SUMMARY}"),
        );
    });
    let (_d, path) = finished_run("runc", "abc", f(), Some(Vec::new()));
    let mut log = String::new();
    post(&opts(&fake, &path), &mut log).await.unwrap();
    assert!(!log.contains("waiting"), "{log}");
}

fn thread(path: &str, line: Option<i64>, body: &str, review: &str, replies: &[&str]) -> Thread {
    let mut nodes = vec![ThreadComment {
        id: "C1".into(),
        body: body.into(),
        url: "u".into(),
        pull_request_review: crate::github::ReviewBody {
            body: review.into(),
        },
    }];
    for r in replies {
        nodes.push(ThreadComment {
            body: r.to_string(),
            ..ThreadComment::default()
        });
    }
    Thread {
        id: "T1".into(),
        path: path.into(),
        line,
        original_line: line,
        viewer_can_resolve: true,
        viewer_can_reply: true,
        comments: ThreadComments {
            total_count: nodes.len() as i64,
            nodes,
        },
        ..Thread::default()
    }
}

// Threads are matched by the finding marker. A comment without one (a person's, or bruh's
// from before RFC 0023) or under a review that merely quotes bruh's marker is no bruh thread.
#[test]
fn threads_are_matched_by_their_marker_only() {
    let f = Finding {
        rule: "correctness/logic".into(),
        path: "node_modules/@types/a b%.go".into(),
        line: Some(12),
        ..Finding::default()
    };
    let marker = crate::github::neutralize(&finding_marker(&f));
    assert!(
        !marker.contains(" b%") && !marker.contains("@types"),
        "{marker}"
    );
    let m = parse_finding_marker(&format!("text\n\n{marker}")).unwrap();
    assert_eq!(
        (m.rule.as_str(), m.path.as_str(), m.line),
        ("correctness/logic", f.path.as_str(), Some(12))
    );

    let review = review_marker("abc", "d");
    // The marker wins over the text and over the thread's own path.
    let t = bruh_threads(vec![thread(
        "elsewhere.go",
        Some(15),
        &format!("**x**\n\n`tests/claim` · lens core\n\n{marker}"),
        &format!("bruh code review: 1 new finding\n\n{review}"),
        &[],
    )]);
    assert_eq!(
        (t[0].rule.as_str(), t[0].path.as_str(), t[0].line),
        ("correctness/logic", f.path.as_str(), Some(15))
    );
    // Title and severity from the first line; bruh's own reply is no conversation.
    let t = bruh_threads(vec![thread(
        "pkg/a.go",
        None,
        &format!(
            "**<sub><sub>![MEDIUM](x)</sub></sub> A title**\n\n`correctness/logic` · lens core\n\n{marker}"
        ),
        &review,
        &["Fixed in abc.\n\n<!-- bruh-code-review fixed -->"],
    )]);
    assert_eq!(
        (t[0].severity.as_str(), t[0].title.as_str()),
        ("medium", "A title")
    );
    assert!(!t[0].replied && t[0].fixed_reply);
    // A person's reply is a conversation.
    let t = bruh_threads(vec![thread("p", None, &marker, &review, &["No."])]);
    assert!(t[0].replied);
    // From before RFC 0023: bruh's review, but no finding marker.
    let old = "**<sub><sub>![MEDIUM](x)</sub></sub> Old**\n\n`tests/claim` · lens core · F1";
    assert!(bruh_threads(vec![thread("p", None, old, &review, &[])]).is_empty());
    // Not bruh's review: one quoting the marker mid-text, a person's, a summary marker.
    let quoted = format!("> {review}\n\nWhat is this?");
    for r in [
        quoted.as_str(),
        "a person's review",
        &format!("{MARKER_PREFIX}summary -->"),
    ] {
        assert!(
            bruh_threads(vec![thread("p", None, &marker, r, &[])]).is_empty(),
            "{r}"
        );
    }
}

// A posting run's plan lists the PR's open bruh threads once the target is pinned, gives
// each to the reviewer with its rule, and records which reviewer re-checks it.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_for_posting_rechecks_the_open_threads() {
    let (repo, head) = new_repo();
    let base = git_t(repo.path(), &["rev-parse", "HEAD~1"]);
    let gh = repo.path().join("fake-gh");
    bruh_testkit::write_executable(
        &gh,
        format!(
            "#!/bin/sh\necho '{{\"number\": 7, \"headRefOid\": \"{head}\", \"baseRefOid\": \"{base}\", \"baseRefName\": \"main\", \"title\": \"T\", \"body\": \"\", \"url\": \"https://github.com/o/r/pull/7\"}}'\n"
        ),
        0o755,
    );
    let on = |rule: &str, path: &str, line: i64| {
        let f = Finding {
            rule: rule.into(),
            path: path.into(),
            line: Some(line),
            title: format!("Open {rule}"),
            severity: "high".into(),
            ..Finding::default()
        };
        ReviewComment {
            path: path.into(),
            line,
            side: "RIGHT".into(),
            start_line: 0,
            start_side: String::new(),
            body: format!(
                "**<sub><sub>![HIGH](x)</sub></sub> Open {rule}**\n\n`{rule}` · lens\n\n{}",
                finding_marker(&f)
            ),
        }
    };
    let fake = FakeGitHub::start(FakeState {
        head: head.clone(),
        reviews: vec![FakeReview {
            body: format!(
                "bruh code review: 2 new findings\n\n{}",
                review_marker("abc", "d")
            ),
            html_url: "https://example/review/1".into(),
            comment_ids: vec!["RC1-0".into(), "RC1-1".into(), "RC1-2".into()],
            comments: vec![
                on("client/spec", "pkg/client/a.go", 4),
                on("nobody/has-this", "pkg/client/a.go", 3),
                on("client/spec", "pkg/client/a.go", 1),
            ],
        }],
        resolved: [("T-RC1-2".to_string(), true)].into_iter().collect(),
        ..FakeState::default()
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut o = crate::testutil::opts(
        repo.path(),
        crate::TargetSpec::Pr {
            number: 7,
            repo: None,
        },
        &tmp.path().join("run"),
    );
    o.gh = Some(gh);
    o.recheck = Some(Recheck {
        github: Some(fake.github()),
        gitlab: None,
        repo: None,
    });
    let out = tmp.path().join("run");
    tokio::task::spawn_blocking(move || crate::plan(&o).unwrap())
        .await
        .unwrap();
    let run = read_run(&out);
    let threads = run.threads.clone().unwrap();
    let got: Vec<(&str, &str, &str)> = threads
        .iter()
        .map(|t| (t.id.as_str(), t.rule.as_str(), t.reviewer.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("T-RC1-0", "client/spec", "client"),
            ("T-RC1-1", "nobody/has-this", "")
        ],
        "the resolved thread is not re-checked"
    );
    let prompt = std::fs::read_to_string(out.join("prompts/client.md")).unwrap();
    assert!(
        prompt.contains("## Open findings on this pull request")
            && prompt.contains("- [high] `client/spec` pkg/client/a.go:4: Open client/spec"),
        "{prompt}"
    );
    let core = std::fs::read_to_string(out.join("prompts/core.md")).unwrap();
    assert!(
        !core.contains("Open findings on this pull request"),
        "{core}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn gitlab_mr_summary_threads_and_status_lifecycle() {
    let fake = FakeGitLab::start(FakeGitLabState {
        base_sha: "b".into(),
        head: "abc".into(),
        ..FakeGitLabState::default()
    })
    .await;

    let mr_target = |head: &str| Target {
        kind: "pr".into(),
        pr: 7,
        repo: "example-group/device-demo".into(),
        base: "b".into(),
        head: head.into(),
        ..Target::default()
    };
    let make_run =
        |id: &str, head: &str, findings: Vec<Finding>, rechecked: Option<Vec<RecheckThread>>| {
            let mut rep = Report {
                version: 1,
                target: mr_target(head),
                blocking: "medium".into(),
                findings,
                verified: true,
                lenses: vec![LensReport {
                    name: "core".into(),
                    reviewer: "m".into(),
                    complete: true,
                    ..LensReport::default()
                }],
                ..Report::default()
            };
            decide(&mut rep);
            let dir = tempfile::tempdir().unwrap();
            write_json(&dir.path().join("report.json"), &rep).unwrap();
            let run = Run {
                version: 1,
                id: id.into(),
                target: mr_target(head),
                blocking: "medium".into(),
                threads: rechecked,
                ..Run::default()
            };
            write_json(&dir.path().join("run.json"), &run).unwrap();
            let path = dir.path().join("report.json");
            (dir, path)
        };
    let gl_opts = |report: &Path| PostOptions {
        report: report.to_path_buf(),
        gitlab: Some(fake.gitlab()),
        hold: Hold {
            limit: Duration::from_secs(3600),
            poll: Duration::from_millis(5),
        },
        ..PostOptions::default()
    };

    // First run posts summary, one discussion thread, one review note, and failed status.
    let (_d1, p1) = make_run(
        "r1",
        "abc",
        vec![finding("F1", "correctness/logic", 2, "Wrong on MR")],
        Some(Vec::new()),
    );
    let o1 = post(&gl_opts(&p1), &mut String::new()).await.unwrap();
    assert_eq!(
        o1.summary_url.as_deref(),
        Some("https://gitlab.example/example-group/device-demo/-/merge_requests/7#note_101")
    );
    assert!(o1.review_url.is_some());
    fake.with(|s| {
        assert_eq!(s.discussions.len(), 1);
        assert!(!s.discussions[0].notes[0].resolved);
        assert_eq!(s.summaries().len(), 1);
        assert_eq!(s.bruh_statuses(), [("abc".into(), "failed".into())]);
    });

    // Second run on a new commit fixes F1: resolves D1 with "Fixed in def." and sets success.
    fake.with(|s| s.head = "def".into());
    let rechecked = vec![RecheckThread {
        id: "D1".into(),
        rule: "correctness/logic".into(),
        path: "pkg/a.go".into(),
        line: Some(2),
        reviewer: "core".into(),
        ..RecheckThread::default()
    }];
    let (_d2, p2) = make_run("r2", "def", Vec::new(), Some(rechecked));
    let mut log = String::new();
    let o2 = post(&gl_opts(&p2), &mut log).await.unwrap();
    assert!(o2.review_url.is_none());
    assert!(
        log.contains("resolved 1 bruh threads: Fixed in def."),
        "{log}"
    );
    fake.with(|s| {
        assert!(s.discussions[0].notes[0].resolved);
        assert_eq!(s.discussions[0].notes.len(), 2);
        assert!(s.discussions[0].notes[1].body.starts_with("Fixed in def."));
        assert_eq!(s.summaries().len(), 1);
        assert_eq!(
            s.bruh_statuses(),
            [
                ("abc".into(), "failed".into()),
                ("def".into(), "success".into())
            ]
        );
    });
}
