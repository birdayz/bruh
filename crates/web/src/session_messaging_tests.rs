use super::*;
use bruh_core::item::MessageOrigin;
use bruh_core::provider::{Provider, Request, Response};
use bruh_core::session::Meta;
use bruh_core::{Agent, Item, Registry, ToolCtx};
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt as _;

#[path = "session_messaging_admission_tests.rs"]
mod admission;
#[path = "session_messaging_authority_tests.rs"]
mod authority;
#[path = "session_messaging_deadline_tests.rs"]
mod deadlines;
#[path = "session_messaging_durability_tests.rs"]
mod durability;
#[path = "session_messaging_lifecycle_tests.rs"]
mod lifecycle;
#[path = "session_messaging_path_tests.rs"]
mod paths;
#[path = "session_messaging_admission_process_tests.rs"]
mod process_authorization;

struct Script(Mutex<VecDeque<Vec<Item>>>);
#[async_trait]
impl Provider for Script {
    fn name(&self) -> &str {
        "script"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &bruh_core::EventTx) -> Result<Response> {
        Ok(Response {
            items: self.0.lock().unwrap().pop_front().expect("script step"),
            usage: Default::default(),
            ttft: None,
        })
    }
}

fn agent(directory: &Path, id: &str, steps: Vec<Vec<Item>>) -> Agent {
    let path = directory.join(format!("{id}.jsonl"));
    let provider = Arc::new(Script(Mutex::new(steps.into())));
    let agent = Agent::new(
        provider,
        Registry::new(),
        ToolCtx {
            cwd: directory.to_owned(),
        },
    );
    let meta = Meta {
        provider: agent.provider_id(),
        model: agent.model().to_owned(),
        cwd: directory.to_string_lossy().into_owned(),
    };
    agent.with_session(bruh_session_store::create_unlisted(&path, &meta).unwrap())
}

async fn run(agent: &mut Agent) {
    agent
        .run_pending(&bruh_core::event::channel().0)
        .await
        .unwrap();
}

async fn wait_for_rpc_gate(
    gate: &tokio::sync::Notify,
    waiter: &mut tokio::task::JoinHandle<std::result::Result<Outcome, String>>,
    stage: &str,
) {
    tokio::select! {
        biased;
        result = waiter => panic!("waiter completed before {stage}: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(30), gate.notified()) => {
            entered.unwrap_or_else(|_| panic!("timed out waiting for {stage}"));
        }
    }
}

#[tokio::test]
async fn dropped_note_is_visible_over_the_socket_and_in_sessions_wait() {
    struct NoteVeto;
    impl bruh_core::plugin::SessionPlugin for NoteVeto {
        fn on_record(
            &mut self,
            record: &bruh_core::SessionRecord,
            _: &mut bruh_core::plugin::SessionCx<'_>,
        ) -> Result<()> {
            if matches!(record, bruh_core::SessionRecord::Item(Item::Message { text, .. }) if text.ends_with("\nunread note")) {
                return Err(bruh_core::diagnostics::attach(
                    anyhow::anyhow!("private cause"), "note refused", "private diagnostic",
                ));
            }
            Ok(())
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let mut target = agent(temp.path(), "target", vec![])
        .with_plugin("note-veto", |host| host.on_record(|| NoteVeto))
        .unwrap();
    let _source_owner = directory.register(source.inbox().recipient()).await.unwrap();
    let target_owner = directory.register(target.inbox().recipient()).await.unwrap();
    let endpoint = target_owner.endpoint.clone();
    let sender = directory.grant(source.inbox().sender("root")).unwrap();
    let receipt = sender.send_with_id("note", "target", "unread note", false).await.unwrap();
    let mut waiting = tokio::spawn({
        let sender = sender.clone();
        async move { sender.wait("note").await }
    });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut waiting, "note wait RPC entry").await;
    run(&mut target).await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await.unwrap().unwrap().unwrap();
    assert_eq!(outcome.receipt, receipt);
    assert_eq!(outcome.status, OutcomeStatus::Discarded);
    assert_eq!(outcome.text, "The note was dropped before acceptance.");
    assert!(target.inbox().is_empty());
    assert!(directory.external().wait("note").await.is_err());

    let host = Arc::new(bruh_script::HarnessHost::new(
        bruh_core::provider::Providers::new(), source.inbox(), None,
    ).with_messenger(Arc::new(sender)));
    let wait = || async {
        tokio::time::timeout(
            Duration::from_secs(5),
            bruh_script::execute(
                "return await sessions.wait({requestId:'note'});",
                host.clone(),
                bruh_script::Limits::default(),
            ),
        ).await.unwrap().unwrap().value
    };
    let expected = serde_json::json!({
        "requestId": "note", "status": "discarded", "text": "The note was dropped before acceptance.", "truncated": false,
    });
    assert_eq!(wait().await, expected);
    // Reconnection must preserve the discarded outcome after owner loss.
    target_owner.close().await;
    directory.transaction("note", |path| {
        let mut legacy: Entry = read(path)?;
        let outcome = legacy.outcome.as_mut().unwrap();
        outcome.text = "old writer leaked PRIVATE_DIAGNOSTIC_SENTINEL".into();
        directory.store(path, &legacy, Some(&legacy))
    }).unwrap();
    assert_eq!(wait().await, expected);
}

#[tokio::test]
async fn socket_notes_requests_durable_outcomes_and_idempotency() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("the answer")]],
    );
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.external();
    let note = client
        .send_with_id("note", "target", ":quit", false)
        .await
        .unwrap();
    let receipt = client
        .send_with_id("request", "target", "question", true)
        .await
        .unwrap();
    assert_eq!(
        client
            .send_with_id("request", "target", "question", true)
            .await
            .unwrap(),
        receipt
    );
    assert!(
        client
            .send_with_id("request", "target", "changed", true)
            .await
            .is_err()
    );
    assert!(
        client
            .send_with_id("request", "different", "question", true)
            .await
            .is_err()
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 2);
    assert!(directory.entry("request").unwrap().queued);
    assert!(directory.entry("request").unwrap().acceptance.is_none());
    run(&mut target).await;
    let accepted_note = tokio::time::timeout(Duration::from_secs(5), client.wait(&note.request_id))
        .await.unwrap().unwrap();
    assert_eq!(accepted_note.receipt, note);
    assert_eq!(accepted_note.status, OutcomeStatus::Completed);
    assert!(accepted_note.text.is_empty());
    let outcome = client.wait(&receipt.request_id).await.unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "the answer");
    assert_eq!(target.human_turns(), 0);
    assert_eq!(
        target
            .items()
            .iter()
            .filter(|item| matches!(
                item,
                Item::Message {
                    origin: Some(MessageOrigin::Agent),
                    ..
                }
            ))
            .count(),
        2
    );
    let saved = directory.entry("request").unwrap();
    assert!(saved.acceptance.is_some());
    assert_eq!(saved.outcome, Some(outcome.clone()));
    registration.close().await;
    let reopened = Directory::new(temp.path()).unwrap().external();
    assert_eq!(reopened.wait("request").await.unwrap(), outcome);
    assert_eq!(reopened.wait("note").await.unwrap(), accepted_note);
    assert!(directory.owners().unwrap().is_empty());
}

#[tokio::test]
async fn dropping_waiters_does_not_withdraw_work_or_lose_results() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("still ran")]],
    );
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.external();
    let receipt = client
        .send_with_id("request", "target", "question", true)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), client.wait(&receipt.request_id))
            .await
            .is_err()
    );
    assert!(!target.inbox().is_empty());
    run(&mut target).await;
    assert_eq!(client.wait("request").await.unwrap().text, "still ran");
    assert_eq!(client.wait("request").await.unwrap().text, "still ran");
    registration.close().await;
}

fn preparation_gated_agent(path: &Path) -> (Agent, Arc<tokio::sync::Notify>) {
    struct Preparing(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl Provider for Preparing {
        fn name(&self) -> &str {
            "preparing"
        }
        fn default_model(&self) -> &str {
            "test"
        }
        async fn context_window(&self, _: &str) -> Option<u64> {
            self.0.notify_one();
            std::future::pending().await
        }
        async fn stream(&self, _: Request<'_>, _: &bruh_core::EventTx) -> Result<Response> {
            panic!("the provider must not receive the queued input")
        }
    }

    let preparing = Arc::new(tokio::sync::Notify::new());
    let target = Agent::new(
        Arc::new(Preparing(preparing.clone())),
        Registry::new(),
        ToolCtx {
            cwd: path.to_owned(),
        },
    );
    let meta = Meta {
        provider: target.provider_id(),
        model: target.model().to_owned(),
        cwd: path.to_string_lossy().into_owned(),
    };
    let target = target.with_session(
        bruh_session_store::create_unlisted(&path.join("target.jsonl"), &meta).unwrap(),
    );
    (target, preparing)
}

#[tokio::test]
async fn fresh_wait_reads_idle_close_outcome_while_owner_is_registered() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let (target, preparing) = preparation_gated_agent(temp.path());
    let recipient = target.inbox().recipient();
    let registration = directory.register(recipient.clone()).await.unwrap();
    let client = directory.external();
    client
        .send_with_id("first", "target", "first question", true)
        .await
        .unwrap();
    let receipt = client
        .send_with_id("request", "target", "question", true)
        .await
        .unwrap();
    let (driver, run) = bruh_core::driver::start_owned(target);
    let run = tokio::spawn(run);
    tokio::time::timeout(Duration::from_secs(5), preparing.notified())
        .await
        .unwrap();
    drop(driver);
    let mut target = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap();
    assert!(
        recipient.validate().is_ok(),
        "the driver must leave admission to close-time repair"
    );
    assert!(!target.is_working());
    let first = directory.path("ledger", "first", "json");
    let publishing = Arc::new(tokio::sync::Notify::new());
    let entered = publishing.clone();
    let (release, blocker) = std::sync::mpsc::channel();
    let blocker = Mutex::new(blocker);
    *directory.storage_hook.lock().unwrap() = Some(Arc::new(move |stage, path, entry| {
        if path == first
            && matches!(stage, StorageStage::BeforeWrite)
            && entry.is_some_and(|entry| entry.outcome.is_some())
        {
            entered.notify_one();
            blocker
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))?;
        }
        Ok(())
    }));
    let closing = tokio::task::spawn_blocking(move || {
        target.close_conversation("Conversation closed").unwrap();
        target
    });
    tokio::time::timeout(Duration::from_secs(5), publishing.notified())
        .await
        .unwrap();
    assert!(recipient.validate().is_err());
    assert!(directory.entry("request").unwrap().outcome.is_none());
    // The second receipt is still pending while the first outcome is written.
    let mut pending = Box::pin(
        registration
            .endpoint
            .wait_message(pb::WaitSessionMessageRequest {
                request_id: receipt.request_id.clone(),
                owner_token: registration.endpoint.owner.token.clone(),
                external_receipt_token: Some(directory.external_token("request", false).unwrap()),
                ..Default::default()
            }),
    );
    let was_pending = futures_util::poll!(pending.as_mut()).is_pending();
    let duplicate = tokio::time::timeout(
        Duration::from_secs(5),
        client.send_with_id("request", "target", "question", true),
    )
    .await;
    release.send(()).unwrap();
    let _target = closing.await.unwrap();
    assert!(
        was_pending,
        "fresh wait must remain live during outcome publication"
    );
    assert_eq!(duplicate.unwrap().unwrap(), receipt);
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .expect("queued receipt did not settle after the close write resumed")
            .unwrap()
            .status, OutcomeStatus::Interrupted);
    assert!(
        client
            .send_with_id("late", "target", "too late", true)
            .await
            .is_err()
    );
    assert!(
        directory.entry("late").is_err(),
        "closed admission wrote a new receipt"
    );
    // Keep the socket and lease registered as during a gated resource close.
    let owner = directory.live_owner("target").unwrap().unwrap();
    assert_eq!(owner.identity, receipt.recipient);
    let outcome = tokio::time::timeout(Duration::from_secs(5), client.wait(&receipt.request_id))
        .await
        .expect("fresh wait did not read the close outcome")
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Interrupted);
    assert_eq!(outcome.text, "Conversation closed");
    registration.close().await;
}

#[tokio::test]
async fn explicit_stop_during_request_preparation_still_reports_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let (target, preparing) = preparation_gated_agent(temp.path());
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.external();
    let receipt = client
        .send_with_id("request", "target", "question", true)
        .await
        .unwrap();
    let (mut driver, run) = bruh_core::driver::start_owned(target);
    let run = tokio::spawn(run);
    tokio::time::timeout(Duration::from_secs(5), preparing.notified())
        .await
        .unwrap();
    let bruh_core::driver::News::Started(turn) = driver.news.recv().await.unwrap() else {
        panic!("the driver did not start preparing a request");
    };
    driver.stop(turn);
    let outcome = tokio::time::timeout(Duration::from_secs(5), client.wait(&receipt.request_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Stopped);
    drop(driver);
    let _target = run.await.unwrap();
    registration.close().await;
}

#[tokio::test]
async fn owner_loss_is_durable_interrupted_and_never_replayed() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.external();
    let receipt = client
        .send_with_id("request", "target", "question", true)
        .await
        .unwrap();
    drop(registration);
    assert_eq!(
        client.wait("request").await.unwrap().status,
        OutcomeStatus::Interrupted
    );
    assert_eq!(
        client
            .send_with_id("request", "target", "question", true)
            .await
            .unwrap(),
        receipt
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    assert!(
        client
            .send_with_id("new", "target", "question", true)
            .await
            .unwrap_err()
            .to_string()
            .contains("offline")
    );
    assert!(directory.entry("request").unwrap().outcome.is_some());
}

#[tokio::test]
async fn persisted_admission_without_queue_ack_is_uncertain_not_reenqueued() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let source = directory.source(None).await.unwrap();
    let receipt = Receipt {
        request_id: "uncertain".into(),
        recipient: target.inbox().recipient().identity().clone(),
        kind: Kind::Request,
    };
    let entry = Entry {
        target: "target".into(),
        envelope: Envelope {
            request_id: "uncertain".into(),
            source,
            kind: Kind::Request,
            message: "question".into(),
        },
        receipt,
        queued: false,
        acceptance: None,
        outcome: None,
        external_token: Some(directory.external_token("uncertain", true).unwrap()),
        storage_failed: false,
    };
    atomic(&directory.path("ledger", "uncertain", "json"), &entry).unwrap();
    assert!(
        directory
            .external()
            .send_with_id("uncertain", "target", "question", true)
            .await
            .unwrap_err()
            .to_string()
            .contains("uncertain")
    );
    assert!(target.inbox().is_empty());
    drop(registration);
    assert_eq!(
        directory.external().wait("uncertain").await.unwrap().status,
        OutcomeStatus::Interrupted
    );
}

#[tokio::test]
async fn grants_validate_source_and_receipt_authority_on_each_call() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let other = agent(temp.path(), "other", vec![]);
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("private answer")]],
    );
    let source_owner = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let other_owner = directory.register(other.inbox().recipient()).await.unwrap();
    let target_owner = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.grant(source.inbox().sender("root")).unwrap();
    let other_client = directory.grant(other.inbox().sender("root")).unwrap();
    let receipt = client
        .send_with_id("request", "target", "question", true)
        .await
        .unwrap();
    assert!(
        other_client
            .wait(&receipt.request_id)
            .await
            .unwrap_err()
            .contains("not authorized")
    );
    assert!(
        other_client
            .send_with_id("request", "target", "question", true)
            .await
            .is_err()
    );
    run(&mut target).await;
    assert_eq!(client.wait("request").await.unwrap().text, "private answer");
    drop(source_owner);
    assert!(client.send("target", "later", false).await.is_err());
    assert!(client.wait("request").await.is_err());
    assert!(client.snapshot().is_none());
    assert!(directory.external().wait("request").await.is_err());
    assert_eq!(
        directory.entry("request").unwrap().outcome.unwrap().text,
        "private answer"
    );
    drop(other_owner);
    drop(target_owner);
}

#[tokio::test]
async fn same_service_rejects_human_commands_and_forged_capabilities() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let owner = directory.owners().unwrap().remove(0);
    let rpc = crate::socket::Channel::unix(owner.socket).client();
    assert!(
        rpc.send(pb::SendRequest {
            conversation_id: "target".into(),
            text: ":quit".into(),
            ..Default::default()
        })
        .await
        .is_err()
    );
    assert!(
        rpc.send_session_message(pb::SendSessionMessageRequest {
            request_id: "forged".into(),
            target: "target".into(),
            owner_token: "forged".into(),
            message: "question".into(),
            request: true,
            ..Default::default()
        })
        .await
        .is_err()
    );
    assert!(
        rpc.send_session_message(pb::SendSessionMessageRequest {
            request_id: "forged-source".into(),
            target: "target".into(),
            owner_token: owner.token,
            source_grant: Some(uuid::Uuid::new_v4().to_string()),
            message: "question".into(),
            request: true,
            ..Default::default()
        })
        .await
        .is_err()
    );
    assert!(target.inbox().is_empty());
    drop(registration);
}

#[tokio::test]
async fn owner_registry_uses_secure_leases_and_never_opens_another_writer() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    assert!(
        directory
            .register(target.inbox().recipient())
            .await
            .is_err()
    );
    let owner = directory.owners().unwrap().remove(0);
    for path in [
        &directory.root,
        &directory.root.join("owners"),
        &directory.root.join("ledger"),
    ] {
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    assert_eq!(
        std::fs::metadata(owner.socket).unwrap().mode() & 0o777,
        0o600
    );
    assert!(bruh_session_store::open_unlisted(&temp.path().join("target.jsonl")).is_err());
    drop(registration);
    assert!(directory.owners().unwrap().is_empty());
    assert!(bruh_session_store::open_unlisted(&temp.path().join("target.jsonl")).is_err());
}

#[tokio::test]
async fn outside_directory_unsaved_and_symlink_storage_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    assert!(
        directory
            .register(bruh_core::Inbox::new().recipient())
            .await
            .is_err()
    );
    assert!(
        directory
            .external()
            .send("/elsewhere/session.jsonl", "message", false)
            .await
            .is_err()
    );
    let outside = tempfile::tempdir().unwrap();
    let target = agent(outside.path(), "target", vec![]);
    assert!(
        directory
            .register(target.inbox().recipient())
            .await
            .is_err()
    );
    let symlinked = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), symlinked.path().join(".messaging")).unwrap();
    assert!(Directory::new(symlinked.path()).is_err());
}

#[tokio::test]
async fn dead_core_owner_cannot_mint_or_use_a_grant() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let inbox = source.inbox();
    let sender = inbox.sender("root");
    let client = directory.grant(sender).unwrap();
    drop(source);
    assert!(directory.grant(inbox.sender("root")).is_err());
    assert!(client.snapshot().is_none());
    assert!(client.send("source", "message", false).await.is_err());
    registration.close().await;
}

#[tokio::test]
async fn generation_replacement_fences_routing_and_refreshes_only_new_grants() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut source = agent(temp.path(), "source", vec![]);
    let mut target = agent(temp.path(), "target", vec![vec![Item::assistant("answer")]]);
    let old_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.grant(source.inbox().sender("root")).unwrap();
    let scope = directory.scope(source.inbox());
    let root = scope.grant().unwrap();
    let old_owner = directory
        .owners()
        .unwrap()
        .into_iter()
        .find(|owner| owner.id == "source")
        .unwrap();
    source.resume(vec![]).unwrap();
    let old_rpc = crate::socket::Channel::unix(old_owner.socket).client();
    assert!(
        old_rpc
            .send_session_message(pb::SendSessionMessageRequest {
                request_id: "stale".into(),
                target: "source".into(),
                owner_token: old_owner.token,
                message: "not for replacement".into(),
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert!(source.inbox().is_empty());
    drop(old_registration);
    assert!(client.send("target", "old", false).await.is_err());
    assert!(client.snapshot().is_none());
    let refreshed = root.snapshot().unwrap();
    let send = refreshed.send("target", "new", true);
    tokio::pin!(send);
    assert!(futures_util::poll!(&mut send).is_pending());
    assert!(target.inbox().is_empty());
    let registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let receipt = send.await.unwrap();
    run(&mut target).await;
    assert_eq!(
        refreshed.wait(&receipt.request_id).await.unwrap().text,
        "answer"
    );
    assert!(client.wait(&receipt.request_id).await.is_err());
    drop(registration);
    drop(target_registration);
}

async fn assert_bounded_durable_reply(message: String, reply: String) {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant(reply.clone())]],
    );
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let endpoint = registration.endpoint.clone();
    let client = directory.external();
    let receipt = client
        .send_with_id("bounded", "target", &message, true)
        .await
        .unwrap();
    let mut waiter = tokio::spawn(async move { client.wait("bounded").await });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut waiter, "wait RPC entry").await;
    run(&mut target).await;
    let outcome = tokio::time::timeout(Duration::from_secs(30), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.receipt, receipt);
    assert!(outcome.text.len() <= 256 * 1024);
    if reply.len() > 256 * 1024 {
        let prefix = outcome
            .text
            .strip_suffix("\n\n[session reply truncated to 256 KiB]")
            .expect("oversized replies must explicitly report truncation");
        assert!(reply.starts_with(prefix));
        assert!(256 * 1024 - outcome.text.len() < 4);
    } else {
        assert_eq!(outcome.text, reply);
    }
    assert!(!outcome.text.contains(temp.path().to_str().unwrap()));
    assert!(target.items().iter().any(|item| {
        matches!(item, Item::Message { role: bruh_core::Role::Assistant, text, .. } if text == &reply)
    }));
    assert!(endpoint.errors.lock().unwrap().is_empty());
    let entry = directory.entry("bounded").unwrap();
    assert!(entry.acceptance.is_some());
    assert_eq!(entry.envelope.message, message);
    assert_eq!(entry.outcome, Some(outcome.clone()));
    let ledger = std::fs::read(directory.path("ledger", "bounded", "json")).unwrap();
    assert!(ledger.len() <= 8 * 1024 * 1024);
    let saved: Entry = serde_json::from_slice(&ledger).unwrap();
    assert_eq!(saved.outcome, Some(outcome.clone()));
    drop(registration);
    let reconnected = Directory::new(temp.path()).unwrap().external();
    assert_eq!(reconnected.wait("bounded").await.unwrap(), outcome);
}

#[tokio::test]
async fn large_unicode_final_is_bounded_for_active_wait_and_reconnect() {
    let reply = "界".repeat(3 * 1024 * 1024);
    assert!(reply.len() > 8 * 1024 * 1024);
    assert_bounded_durable_reply("question".into(), reply).await;
}

#[tokio::test]
async fn maximally_escaped_envelope_and_reply_remain_readable_after_reconnect() {
    let message = "\u{1}".repeat(1024 * 1024);
    let reply = "\u{2}".repeat(512 * 1024);
    assert!(serde_json::to_vec(&message).unwrap().len() > 6 * 1024 * 1024);
    assert!(
        serde_json::to_vec(&message).unwrap().len() + serde_json::to_vec(&reply).unwrap().len()
            > 8 * 1024 * 1024
    );
    assert_bounded_durable_reply(message, reply).await;
}

#[tokio::test]
async fn reply_at_256_kib_survives_active_wait_and_reconnect_unchanged() {
    let reply = format!("{}!", "界".repeat(87_381));
    assert_eq!(reply.len(), 256 * 1024);
    assert_bounded_durable_reply("question".into(), reply).await;
}

#[test]
fn oversized_atomic_records_preserve_readable_state_and_leave_no_temporary() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("record.json");
    let at_limit = "x".repeat(8 * 1024 * 1024 - 2);
    atomic(&path, &at_limit).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 8 * 1024 * 1024);
    assert!(read::<String>(&path).unwrap() == at_limit);
    let one_byte_over = "x".repeat(8 * 1024 * 1024 - 1);
    let serialized = serde_json::to_vec(&one_byte_over).unwrap();
    assert_eq!(serialized.len(), 8 * 1024 * 1024 + 1);
    assert_eq!(
        atomic(&path, &one_byte_over).unwrap_err().to_string(),
        "messaging record exceeds storage limit"
    );
    assert!(read::<String>(&path).unwrap() == at_limit);
    let oversized_read = temp.path().join("oversized-read.json");
    std::fs::write(&oversized_read, &serialized).unwrap();
    std::fs::set_permissions(&oversized_read, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        read::<String>(&oversized_read).unwrap_err().to_string(),
        "messaging record exceeds storage limit"
    );
    std::fs::remove_file(oversized_read).unwrap();
    let oversized = "\u{0}".repeat(8 * 1024 * 1024 / 6 + 1);
    assert!(oversized.len() < 8 * 1024 * 1024);
    let error = atomic(&path, &oversized).unwrap_err();
    assert_eq!(error.to_string(), "messaging record exceeds storage limit");
    assert!(read::<String>(&path).unwrap() == at_limit);
    let missing = temp.path().join("oversized.json");
    assert!(atomic(&missing, &oversized).is_err());
    assert!(!missing.exists());
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn reply_metadata_budget_is_checked_before_inbox_admission() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory
        .grant(source.inbox().sender("s".repeat(600 * 1024)))
        .unwrap();
    let error = client
        .send_with_id(
            "too-wide",
            "target",
            &"\u{1}".repeat(MAX_MESSAGE_BYTES),
            true,
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("insufficient space for a durable outcome"));
    assert!(!format!("{error:#}").contains(temp.path().to_str().unwrap()));
    assert!(target.inbox().is_empty());
    assert!(!directory.path("ledger", "too-wide", "json").exists());
    drop(source_registration);
    drop(target_registration);
}

#[tokio::test]
async fn native_failures_hide_private_paths_and_capabilities() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.grant(source.inbox().sender("root")).unwrap();
    let receipt = client.send("target", "question", true).await.unwrap();
    let capability = client.grant.as_ref().unwrap().id.clone();
    let owner = directory
        .owners()
        .unwrap()
        .into_iter()
        .find(|owner| owner.id == "target")
        .unwrap();
    std::fs::remove_file(&owner.socket).unwrap();
    std::os::unix::fs::symlink(&owner.socket, &owner.socket).unwrap();
    let send_error = client.send("target", "later", true).await.unwrap_err();
    assert!(send_error.contains("request ") && send_error.contains("uncertain"));
    let wait_error = client.wait(&receipt.request_id).await.unwrap_err();
    for error in [&send_error, &wait_error] {
        assert!(!error.contains(temp.path().to_str().unwrap()));
        assert!(!error.contains(&capability));
        assert!(!error.contains(&owner.token));
        assert!(!error.contains(".jsonl") && !error.contains(".sock"));
    }
    drop(source_registration);
    drop(target_registration);
}

#[tokio::test]
async fn long_session_directories_use_private_short_sockets_and_clean_up() {
    let temp = tempfile::tempdir().unwrap();
    let sessions = temp.path().join("long-session-directory-".repeat(8));
    let directory = Directory::new(&sessions).unwrap();
    assert!(sessions.as_os_str().as_encoded_bytes().len() > 108);
    let source = agent(&sessions, "source", vec![]);
    let mut target = agent(
        &sessions,
        "target",
        vec![vec![Item::assistant("long-path answer")]],
    );
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let owners = directory.owners().unwrap();
    let expected_directory = PathBuf::from(format!("/tmp/bruh-session-messaging-{}", unsafe {
        libc::geteuid()
    }));
    let sockets: Vec<_> = owners.iter().map(|owner| owner.socket.clone()).collect();
    assert_ne!(sockets[0], sockets[1]);
    for owner in &owners {
        assert_eq!(owner.socket.parent(), Some(expected_directory.as_path()));
        assert!(owner.socket.as_os_str().as_encoded_bytes().len() < 100);
        assert!(!owner.socket.starts_with(&sessions));
        let metadata = std::fs::symlink_metadata(&owner.socket).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        assert!(directory.path("owners", &owner.id, "json").is_file());
    }
    let metadata = std::fs::symlink_metadata(&expected_directory).unwrap();
    assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
    assert_eq!(metadata.mode() & 0o777, 0o700);
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    let client = directory.grant(source.inbox().sender("root")).unwrap();
    let receipt = client.send("target", "question", true).await.unwrap();
    run(&mut target).await;
    assert_eq!(
        client.wait(&receipt.request_id).await.unwrap().text,
        "long-path answer"
    );
    assert!(
        directory
            .path("ledger", &receipt.request_id, "json")
            .is_file()
    );
    target_registration.close().await;
    source_registration.close().await;
    for socket in sockets {
        assert!(!socket.exists());
    }
    assert!(directory.owners().unwrap().is_empty());
    assert!(
        directory
            .path("ledger", &receipt.request_id, "json")
            .is_file()
    );
    assert!(
        directory
            .external()
            .wait(&receipt.request_id)
            .await
            .is_err()
    );
    assert_eq!(
        directory
            .entry(&receipt.request_id)
            .unwrap()
            .outcome
            .unwrap()
            .text,
        "long-path answer"
    );
}

#[tokio::test]
async fn source_revocation_during_wait_does_not_disclose_the_result() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut source = agent(temp.path(), "source", vec![]);
    let mut target = agent(temp.path(), "target", vec![vec![Item::assistant("answer")]]);
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let endpoint = target_registration.endpoint.clone();
    let gate = Arc::new(ReplyGate::default());
    *endpoint.reply_gate.lock().unwrap() = Some(gate.clone());
    let client = directory.grant(source.inbox().sender("root")).unwrap();
    let receipt = client.send("target", "question", true).await.unwrap();
    let waiting = client.clone();
    let id = receipt.request_id.clone();
    let mut wait = tokio::spawn(async move { waiting.wait(&id).await });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut wait, "wait RPC entry").await;
    run(&mut target).await;
    wait_for_rpc_gate(&gate.entered, &mut wait, "durable RPC reply").await;
    assert!(!wait.is_finished());
    source.resume(vec![]).unwrap();
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(
        directory
            .external()
            .wait(&receipt.request_id)
            .await
            .is_err()
    );
    assert_eq!(
        directory
            .entry(&receipt.request_id)
            .unwrap()
            .outcome
            .unwrap()
            .text,
        "answer"
    );
    drop(source_registration);
    drop(target_registration);
}

#[test]
fn sweep_stale_sockets_reclaims_dead_sockets_and_preserves_live_and_recent_ones() {
    let dir = tempfile::tempdir().unwrap();
    let dead = dir.path().join("dead.sock");
    let live = dir.path().join("live.sock");
    let keep = dir.path().join("keep.sock");
    let regular = dir.path().join("regular.sock");
    let other = dir.path().join("notes.txt");

    bruh_testkit::stale_unix_socket(&dead);
    let _live_listener = std::os::unix::net::UnixListener::bind(&live).unwrap();
    let keep_listener = std::os::unix::net::UnixListener::bind(&keep).unwrap();
    drop(keep_listener);
    std::fs::write(&regular, "not a socket").unwrap();
    std::fs::write(&other, "unrelated").unwrap();

    // Respect min_age so a concurrently binding socket is never touched.
    sweep_stale_sockets(dir.path(), &keep, Duration::from_secs(60));
    assert!(dead.exists());
    assert!(live.exists());
    assert!(keep.exists());

    sweep_stale_sockets(dir.path(), &keep, Duration::ZERO);
    assert!(!dead.exists(), "dead socket should be unlinked");
    assert!(live.exists(), "live listening socket must remain");
    assert!(keep.exists(), "kept socket path must remain");
    assert!(regular.exists(), "regular file must not be unlinked");
    assert!(other.exists(), "non-.sock file must not be unlinked");
}

#[tokio::test]
async fn close_within_aborts_a_server_that_does_not_end() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", Vec::new());
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    assert!(registration.close_within(Duration::from_secs(5)).await);

    let other = agent(temp.path(), "other", Vec::new());
    let mut registration = directory.register(other.inbox().recipient()).await.unwrap();
    let (alive, dropped) = tokio::sync::oneshot::channel::<()>();
    let server = registration.task.replace(tokio::spawn(async move {
        let _alive = alive;
        std::future::pending::<Result<()>>().await
    }));
    let started = tokio::time::Instant::now();
    assert!(!registration.close_within(Duration::from_millis(200)).await);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        tokio::time::timeout(Duration::from_secs(5), dropped)
            .await
            .expect("the server outlived its close")
            .is_err()
    );
    // The real server stops on the revocation.
    tokio::time::timeout(Duration::from_secs(5), server.unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
