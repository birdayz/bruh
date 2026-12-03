//! `execute(…, {post: true})` against the fake GitHub (RFC 0023): a posting run plans with
//! the PR's open bruh threads, shows its checklist in the one summary comment, sets the
//! `bruh/review` status, posts only new findings and resolves the fixed ones.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bruh_review::testutil::{FakeGitHub, FakeGitLab, FakeGitLabState, FakeState};
use bruh_review::{Hold, Run};

use super::{Behaviour, Session, decided, session};
use crate::{ExecuteOptions, Input, PlanRequest};

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Points the session at the fake: GitHub, a `gh` that resolves PR 7 of o/r to the
/// repository's last commit, and a short hold.
fn connect(s: &mut Session, fake: &FakeGitHub, bin: &Path) -> String {
    let head = git_out(s.repo.path(), &["rev-parse", "HEAD"]);
    let base = git_out(s.repo.path(), &["rev-parse", "HEAD~1"]);
    let gh = bin.join(format!("gh-{}", &head[..8]));
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho '{{\"number\": 7, \"headRefOid\": \"{head}\", \"baseRefOid\": \"{base}\", \"baseRefName\": \"main\", \"title\": \"Add two\", \"body\": \"\", \"url\": \"https://github.com/o/r/pull/7\"}}'\n"
        ),
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&gh)
        .status()
        .unwrap();
    s.env.github = Some(fake.github());
    s.env.gh = Some(gh);
    s.env.hold = Hold {
        limit: Duration::from_secs(3600),
        poll: Duration::from_millis(5),
    };
    head
}

fn pr7() -> PlanRequest {
    PlanRequest {
        target: Some("pr:7".into()),
        ..PlanRequest::default()
    }
}

const POST: ExecuteOptions = ExecuteOptions {
    verify: true,
    post: true,
};

fn run_json(dir: &str) -> Run {
    serde_json::from_slice(&std::fs::read(PathBuf::from(dir).join("run.json")).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_posted_run_rechecks_the_open_threads_and_resolves_the_fixed() {
    let bin = tempfile::tempdir().unwrap();
    let fake = FakeGitHub::start(FakeState {
        files: vec![(
            "src/lib.rs".into(),
            "@@ -1,3 +1,7 @@\n pub fn one() -> u32 {\n     1\n }\n+\n+pub fn two() -> u32 {\n+    3\n+}".into(),
        )],
        ..FakeState::default()
    })
    .await;
    // The first run finds a problem on line 1.
    let mut s1 = session(
        Behaviour {
            finding: Some("high"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        false,
    );
    let head1 = connect(&mut s1, &fake, bin.path());
    fake.with(|f| f.head = head1.clone());
    let first = decided(s1.execute(Input::Request(pr7()), POST).await.unwrap());
    assert_eq!(first.verdict, "NAK", "{}", first.log);
    assert!(
        first.post_error.is_none(),
        "{:?}\n{}",
        first.post_error,
        first.log
    );
    assert_eq!(
        first.summary_url.as_deref(),
        Some("https://example/comment/101")
    );
    assert_eq!(
        first.review_url.as_deref(),
        Some("https://example/review/1")
    );
    assert_eq!(run_json(&first.run).threads, Some(Vec::new()));
    fake.with(|f| {
        assert_eq!(f.posted.len(), 1);
        assert_eq!(f.posted[0].comments.len(), 1);
        assert!(
            f.posted[0].comments[0]
                .body
                .contains("<!-- bruh-finding rule=")
        );
        assert_eq!(
            f.bruh_statuses(),
            [
                (head1.clone(), "pending".to_string()),
                (head1.clone(), "failure".to_string())
            ]
        );
        assert_eq!(f.summaries().len(), 1);
    });

    // A later commit fixes it: the next run re-checks the thread, reports nothing.
    let mut s2 = session(Behaviour::default(), false);
    let head2 = connect(&mut s2, &fake, bin.path());
    fake.with(|f| f.head = head2.clone());
    let second = decided(s2.execute(Input::Request(pr7()), POST).await.unwrap());
    assert_eq!(second.verdict, "ACK", "{}", second.log);
    assert!(second.post_error.is_none(), "{:?}", second.post_error);
    assert!(second.review_url.is_none(), "a review with nothing new");
    let threads = run_json(&second.run).threads.unwrap();
    assert!(
        threads.len() == 1 && threads[0].id == "T-RC1-0" && threads[0].reviewer.ends_with("core"),
        "{threads:?}"
    );
    let prompt = std::fs::read_to_string(
        PathBuf::from(&second.run).join(&run_json(&second.run).reviewers[0].prompt),
    )
    .unwrap();
    assert!(
        prompt.contains("## Open findings on this pull request")
            && prompt.contains(&format!("`{}` src/lib.rs:1", threads[0].rule)),
        "{prompt}"
    );
    fake.with(|f| {
        assert_eq!(f.posted.len(), 1, "posted again");
        assert_eq!(f.resolved.keys().collect::<Vec<_>>(), ["T-RC1-0"]);
        let reply = &f.replies["RC1-0"];
        assert!(
            reply.len() == 1 && reply[0].starts_with(&format!("Fixed in {}.", &head2[..12])),
            "{reply:?}"
        );
        assert_eq!(
            f.bruh_statuses()[2..],
            [
                (head2.clone(), "pending".to_string()),
                (head2.clone(), "success".to_string())
            ]
        );
        assert_eq!(f.summaries().len(), 1);
        assert_eq!(f.comments.len(), 1);
    });
    assert!(
        second.log.contains("resolved 1 bruh threads: Fixed in"),
        "{}",
        second.log
    );
}

// The PR moved while the run worked: nothing is posted, no verdict status is set (only
// the start's `pending`), exit 3's `stale`.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_pr_moved_posts_nothing() {
    let bin = tempfile::tempdir().unwrap();
    let fake = FakeGitHub::start(FakeState::default()).await;
    let mut s = session(
        Behaviour {
            finding: Some("high"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        false,
    );
    let head = connect(&mut s, &fake, bin.path());
    fake.with(|f| f.head = "0123456789abcdef0123456789abcdef01234567".into());
    let review = decided(s.execute(Input::Request(pr7()), POST).await.unwrap());
    assert!(review.stale && review.post_error.is_some(), "{review:?}");
    fake.with(|f| {
        assert!(f.posted.is_empty() && f.resolved.is_empty());
        assert_eq!(f.bruh_statuses(), [(head.clone(), "pending".to_string())]);
        assert!(f.summaries()[0].1.contains("was not posted"));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gitlab_mr_posted_run_rechecks_and_resolves_discussions() {
    let fake = FakeGitLab::start(FakeGitLabState {
        diffs: vec![(
            "src/lib.rs".into(),
            "@@ -1,3 +1,7 @@\n pub fn one() -> u32 {\n     1\n }\n+\n+pub fn two() -> u32 {\n+    3\n+}".into(),
        )],
        ..FakeGitLabState::default()
    })
    .await;

    let mut s1 = session(
        Behaviour {
            finding: Some("high"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        false,
    );
    let head1 = git_out(s1.repo.path(), &["rev-parse", "HEAD"]);
    let base1 = git_out(s1.repo.path(), &["rev-parse", "HEAD~1"]);
    fake.with(|f| {
        f.head = head1.clone();
        f.base_sha = base1;
    });
    s1.env.gitlab = Some(fake.gitlab());
    s1.env.hold = Hold {
        limit: Duration::from_secs(3600),
        poll: Duration::from_millis(5),
    };

    let mr7 = || PlanRequest {
        target: Some("!7".into()),
        ..PlanRequest::default()
    };
    let first = decided(s1.execute(Input::Request(mr7()), POST).await.unwrap());
    assert_eq!(first.verdict, "NAK", "{}", first.log);
    assert!(
        first.post_error.is_none(),
        "{:?}\n{}",
        first.post_error,
        first.log
    );
    assert_eq!(
        first.summary_url.as_deref(),
        Some("https://gitlab.example/example-group/device-demo/-/merge_requests/7#note_101")
    );
    assert!(first.review_url.is_some());
    fake.with(|f| {
        assert_eq!(f.discussions.len(), 1);
        assert!(
            f.discussions[0].notes[0]
                .body
                .contains("<!-- bruh-finding rule=")
        );
        assert_eq!(
            f.bruh_statuses(),
            [
                (head1.clone(), "running".to_string()),
                (head1.clone(), "failed".to_string())
            ]
        );
        assert_eq!(f.summaries().len(), 1);
    });

    let mut s2 = session(Behaviour::default(), false);
    let head2 = git_out(s2.repo.path(), &["rev-parse", "HEAD"]);
    let base2 = git_out(s2.repo.path(), &["rev-parse", "HEAD~1"]);
    fake.with(|f| {
        f.head = head2.clone();
        f.base_sha = base2;
    });
    s2.env.gitlab = Some(fake.gitlab());
    s2.env.hold = Hold {
        limit: Duration::from_secs(3600),
        poll: Duration::from_millis(5),
    };
    let second = decided(s2.execute(Input::Request(mr7()), POST).await.unwrap());
    assert_eq!(second.verdict, "ACK", "{}", second.log);
    assert!(second.post_error.is_none(), "{:?}", second.post_error);
    assert!(second.review_url.is_none());
    let threads = run_json(&second.run).threads.unwrap();
    assert!(
        threads.len() == 1 && threads[0].id == "D1" && threads[0].reviewer.ends_with("core"),
        "{threads:?}"
    );
    fake.with(|f| {
        assert!(f.discussions[0].notes[0].resolved);
        assert_eq!(f.discussions[0].notes.len(), 2);
        assert!(
            f.discussions[0].notes[1]
                .body
                .starts_with(&format!("Fixed in {}.", &head2[..12]))
        );
        assert_eq!(
            f.bruh_statuses()[2..],
            [
                (head2.clone(), "running".to_string()),
                (head2.clone(), "success".to_string())
            ]
        );
        assert_eq!(f.summaries().len(), 1);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_rejects_post_without_verify() {
    let fake = FakeGitHub::start(FakeState::default()).await;
    let bin = tempfile::tempdir().unwrap();
    let mut s = session(Behaviour::default(), false);
    connect(&mut s, &fake, bin.path());
    let err = s
        .execute(
            Input::Request(pr7()),
            ExecuteOptions {
                verify: false,
                post: true,
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("post: true") && err.contains("verify: false"),
        "{err}"
    );
    fake.with(|st| {
        assert!(st.comments.is_empty(), "must not take the PR summary");
        assert!(st.statuses.is_empty(), "must not set pending status");
    });
}
