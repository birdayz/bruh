use super::*;
use crate::inbox::Inbox;
use crate::item::Role;
use crate::session::{SessionRecord, SessionWriter};
use anyhow::Result;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Clone, Copy)]
enum Reject {
    User,
    Assistant,
    Result,
}

struct RejectCommit {
    reject: Reject,
    queue_on_failure: Option<Inbox>,
    attempts: Arc<AtomicUsize>,
}

impl SessionWriter for RejectCommit {
    fn path(&self) -> &Path {
        Path::new("rejected-session")
    }

    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        let rejects = records.iter().any(|record| {
            matches!(
                (self.reject, record),
                (
                    Reject::User,
                    SessionRecord::Item(Item::Message {
                        role: Role::User,
                        ..
                    })
                ) | (
                    Reject::Assistant,
                    SessionRecord::Item(Item::Message {
                        role: Role::Assistant,
                        ..
                    })
                ) | (Reject::Result, SessionRecord::Item(Item::ToolResult { .. }))
            )
        });
        if rejects {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if let Some(inbox) = self.queue_on_failure.take() {
                inbox.push_user("queued during failure");
            }
            anyhow::bail!("deliberately rejected journal commit");
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

async fn quiet(root: &mut Root) {
    // This timer also proves a parked runner yields on a single-thread runtime.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), root.news.recv())
            .await
            .is_err(),
        "unchanged or terminal input must not generate another turn"
    );
}

async fn poisoned_journal_stays_parked(reject: Reject, queue_during_failure: bool) {
    let mut agent = agent(r#"{"steps":[{"text":"uncommitted answer"}]}"#);
    let inbox = agent.inbox();
    let attempts = Arc::new(AtomicUsize::new(0));
    agent = agent.with_session(Box::new(RejectCommit {
        reject,
        queue_on_failure: queue_during_failure.then(|| inbox.clone()),
        attempts: attempts.clone(),
    }));
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    inbox.push_user("first");
    let (id, _, ended) = turn(&mut root).await;
    let error = ended.error.unwrap();
    assert_messaging_revoked(&inbox);
    assert!(
        error.contains("deliberately rejected journal commit"),
        "{error}"
    );
    assert!(error.contains("close and reopen"), "{error}");
    assert_eq!(
        ended.phase,
        if matches!(reject, Reject::User) {
            Phase::Idle
        } else {
            Phase::AwaitingProvider
        }
    );
    let mut expected = Vec::new();
    if queue_during_failure {
        expected.push("queued during failure".to_string());
    }
    assert_eq!(inbox.pending_users(), expected);
    quiet(&mut root).await;

    inbox.push_user("queued after failure");
    expected.push("queued after failure".into());
    inbox.wake_observers();
    root.stop(id);
    quiet(&mut root).await;
    assert_eq!(inbox.pending_users(), expected);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    drop(root);
    let agent = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .unwrap()
        .unwrap();
    assert!(agent.ensure_ready_for_input().is_err());
    assert_eq!(agent.inbox().pending_users(), expected);

    // Recovery is an explicit fresh owner/replay, not another wake of the
    // poisoned runner. Its unsent queue remains available above for inspection.
    let mut reopened = super::agent(r#"{"steps":[{"text":"reopened"}]}"#);
    reopened.resume(agent.records().to_vec()).unwrap();
    assert!(reopened.ensure_ready_for_input().is_ok());
    let (tx, _rx) = event::channel();
    reopened
        .run("explicit retry after reopen", &tx)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn poisoned_response_commit_preserves_queued_input_and_single_thread_timer_fairness() {
    poisoned_journal_stays_parked(Reject::Assistant, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poisoned_response_commit_ignores_later_input_and_wakes_on_multiple_threads() {
    poisoned_journal_stays_parked(Reject::Assistant, false).await;
}

#[tokio::test(start_paused = true)]
async fn poisoned_input_commit_parks_even_when_phase_is_idle() {
    poisoned_journal_stays_parked(Reject::User, true).await;
}

struct GatedFailure {
    entered: Notify,
    release: Notify,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl crate::Provider for GatedFailure {
    fn name(&self) -> &str {
        "gated"
    }
    fn default_model(&self) -> &str {
        "gated"
    }
    async fn stream(
        &self,
        _: crate::provider::Request<'_>,
        _: &crate::EventTx,
    ) -> Result<crate::Response> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
            anyhow::bail!("ordinary provider failure");
        }
        Ok(crate::Response {
            items: vec![Item::assistant("recovered")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

fn gated() -> (Agent, Arc<GatedFailure>) {
    let provider = Arc::new(GatedFailure {
        entered: Notify::new(),
        release: Notify::new(),
        calls: AtomicUsize::new(0),
    });
    let agent = Agent::new(
        provider.clone(),
        crate::Registry::new(),
        crate::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    (agent, provider)
}

#[tokio::test(start_paused = true)]
async fn ordinary_provider_failure_processes_input_queued_during_and_after_failure() {
    let (agent, provider) = gated();
    let inbox = agent.inbox();
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    inbox.push_user("first");
    provider.entered.notified().await;
    inbox.push_user("during request");
    provider.release.notify_one();
    let (_, _, failed) = turn(&mut root).await;
    assert!(failed.error.unwrap().contains("ordinary provider failure"));
    assert_eq!(failed.phase, Phase::Idle);
    assert!(inbox.recipient().validate().is_ok());
    assert!(inbox.sender("root").source().is_ok());
    let (_, _, next) = turn(&mut root).await;
    assert!(next.error.is_none());
    quiet(&mut root).await;
    inbox.push_user("after failure");
    let (_, _, next) = turn(&mut root).await;
    assert!(next.error.is_none());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    drop(root);
    assert!(driver.await.unwrap().ensure_ready_for_input().is_ok());
}

#[tokio::test(start_paused = true)]
async fn provider_failure_does_not_strand_a_preexisting_bounded_queue_tail() {
    let agent = agent(r#"{"steps":[{"error":"ordinary failure"},{"text":"tail answered"}]}"#);
    let inbox = agent.inbox();
    for n in 0..=crate::inbox::MAX_DRAIN_ENTRIES {
        inbox.push_user(format!("queued {n}"));
    }
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    let (_, _, failed) = turn(&mut root).await;
    assert!(failed.error.unwrap().contains("ordinary failure"));
    let (_, _, next) = turn(&mut root).await;
    assert!(next.error.is_none());
    assert!(inbox.is_empty());
    drop(root);
    assert!(driver.await.unwrap().ensure_ready_for_input().is_ok());
}

#[tokio::test(start_paused = true)]
async fn no_progress_repair_waits_for_a_real_submission_not_stale_observer_wakes() {
    let (mut agent, provider) = gated();
    let inbox = agent.inbox();
    let (tx, _rx) = event::channel();
    let mut abandoned = Box::pin(agent.run("abandoned request", &tx));
    tokio::select! {
        _ = provider.entered.notified() => {},
        _ = &mut abandoned => panic!("provider is gated"),
    }
    drop(abandoned);
    inbox.push_user("kept pending");
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    let (_, _, failed) = turn(&mut root).await;
    assert!(failed.error.unwrap().contains("cannot run queued input"));
    assert_eq!(failed.phase, Phase::Idle, "one repair restores readiness");
    inbox.wake_observers();
    inbox.wake_observers();
    quiet(&mut root).await;
    assert_eq!(inbox.pending_users(), ["kept pending"]);
    inbox.push_user("new submission authorizes retry");
    let (_, _, next) = turn(&mut root).await;
    assert!(next.error.is_none());
    assert!(inbox.is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    drop(root);
    driver.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_cancellation_repair_parks_without_retrying_pending_input() {
    let provider = crate::mock::Mock::new(
        serde_json::from_str(
            r#"{"steps":[{"calls":[{"id":"wait","name":"sleep","args":"{\"ms\":60000}"}]}]}"#,
        )
        .unwrap(),
    );
    let mut agent = Agent::new(
        Arc::new(provider),
        crate::mock::tools(),
        crate::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let inbox = agent.inbox();
    let attempts = Arc::new(AtomicUsize::new(0));
    agent = agent.with_session(Box::new(RejectCommit {
        reject: Reject::Result,
        queue_on_failure: None,
        attempts: attempts.clone(),
    }));
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    inbox.push_user("wait");
    let News::Started(id) = next(&mut root).await else {
        panic!()
    };
    loop {
        if matches!(next(&mut root).await, News::Event(Event::ToolStart { .. })) {
            break;
        }
    }
    inbox.push_user("must remain pending");
    root.stop(id);
    loop {
        if let News::Ended(ended) = next(&mut root).await {
            assert!(ended.interrupted.is_some());
            assert!(ended.error.unwrap().contains("close and reopen"));
            assert_eq!(ended.phase, Phase::RunningTools);
            break;
        }
    }
    assert_messaging_revoked(&inbox);
    quiet(&mut root).await;
    assert_eq!(inbox.pending_users(), ["must remain pending"]);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    drop(root);
    assert!(driver.await.unwrap().ensure_ready_for_input().is_err());
}
