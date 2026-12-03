use super::*;
use bruh_core::driver;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Holding {
    step: AtomicUsize,
    entered: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Provider for Holding {
    fn name(&self) -> &str {
        "script"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _: Request<'_>, _: &bruh_core::EventTx) -> Result<Response> {
        if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Response {
                items: vec![
                    Item::assistant("committed partial"),
                    Item::ToolCall {
                        id: "missing".into(),
                        name: "absent".into(),
                        args: "{}".into(),
                        opaque: None,
                    },
                ],
                usage: Default::default(),
                ttft: None,
            });
        }
        self.entered.notify_one();
        std::future::pending().await
    }
}

struct JoiningPartial {
    step: AtomicUsize,
    partial_committed: tokio::sync::Notify,
    release: tokio::sync::Notify,
    requests_submitted: tokio::sync::Notify,
}

#[async_trait]
impl Provider for JoiningPartial {
    fn name(&self) -> &str {
        "joining-partial"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, request: Request<'_>, _: &bruh_core::EventTx) -> Result<Response> {
        let items = match self.step.fetch_add(1, Ordering::SeqCst) {
            0 => vec![
                Item::assistant("committed shared partial"),
                Item::ToolCall {
                    id: "initial-call".into(),
                    name: "absent".into(),
                    args: "{}".into(),
                    opaque: None,
                },
            ],
            1 => {
                assert!(
                    request
                        .items
                        .contains(&Item::assistant("committed shared partial"))
                );
                self.partial_committed.notify_one();
                self.release.notified().await;
                vec![Item::ToolCall {
                    id: "joining-call".into(),
                    name: "absent".into(),
                    args: "{}".into(),
                    opaque: None,
                }]
            }
            2 => {
                for question in ["first question", "second question"] {
                    assert!(request.items.iter().any(|item| {
                        matches!(item, Item::Message { text, .. } if text.contains(question))
                    }));
                }
                self.requests_submitted.notify_one();
                return std::future::pending().await;
            }
            step => panic!("unexpected provider step {step}"),
        };
        Ok(Response {
            items,
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn joining_requests_recover_the_committed_turn_partial_after_owner_loss() {
    use bruh_core::delivery::State;
    use bruh_core::session::SessionRecord;

    for start in ["human", "note", "request"] {
        let temp = tempfile::tempdir().unwrap();
        let directory = Directory::new(temp.path()).unwrap();
        let provider = Arc::new(JoiningPartial {
            step: AtomicUsize::new(0),
            partial_committed: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            requests_submitted: tokio::sync::Notify::new(),
        });
        let target = Agent::new(
            provider.clone(),
            Registry::new(),
            ToolCtx {
                cwd: temp.path().into(),
            },
        );
        let path = temp.path().join("target.jsonl");
        let meta = Meta {
            provider: target.provider_id(),
            model: target.model().into(),
            cwd: temp.path().display().to_string(),
        };
        let target =
            target.with_session(bruh_session_store::create_unlisted(&path, &meta).unwrap());
        let inbox = target.inbox();
        let mut registration = directory.register(inbox.recipient()).await.unwrap();
        let endpoint = registration.endpoint.clone();
        let client = directory.external();
        match start {
            "human" => inbox.push_user("human question"),
            "note" => {
                client
                    .send_with_id("starter", "target", "note question", false)
                    .await
                    .unwrap();
            }
            "request" => {
                client
                    .send_with_id("first", "target", "first question", true)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let (root, running) = driver::start_owned(target);
        let running = tokio::spawn(running);
        tokio::time::timeout(
            Duration::from_secs(30),
            provider.partial_committed.notified(),
        )
        .await
        .unwrap();
        let committed = bruh_session_store::load(&path).unwrap();
        let partial = committed.records.iter().position(|record| {
                matches!(record, SessionRecord::Item(item) if item == &Item::assistant("committed shared partial"))
            })
            .expect("the first provider response must already be committed");
        assert!(committed.records[partial + 1..].iter().any(|record| {
            matches!(record, SessionRecord::Item(Item::ToolCall { id, .. }) if id == "initial-call")
        }));
        assert!(committed.records[partial + 1..].iter().any(|record| {
            matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == "initial-call")
        }));
        for id in ["first", "second"] {
            if start == "request" && id == "first" {
                continue;
            }
            client
                .send_with_id(id, "target", &format!("{id} question"), true)
                .await
                .unwrap();
            let entry = directory.entry(id).unwrap();
            assert!(entry.queued);
            assert!(entry.acceptance.is_none());
            assert!(entry.outcome.is_none());
            assert!(inbox.delivery().inputs.iter().any(|input| {
                input.preview.contains(&format!("{id} question")) && input.state == State::Queued
            }));
        }
        provider.release.notify_one();
        tokio::time::timeout(
            Duration::from_secs(30),
            provider.requests_submitted.notified(),
        )
        .await
        .unwrap();
        let journal = bruh_session_store::load(&path).unwrap();
        let delivery = inbox.delivery();
        for id in ["first", "second"] {
            let entry = directory.entry(id).unwrap();
            let acceptance = entry
                .acceptance
                .expect("Sink must persist real inbox acceptance");
            assert_eq!(acceptance.receipt, entry.receipt);
            assert!(entry.outcome.is_none());
            assert!(delivery.inputs.iter().any(|input| {
                input.id == acceptance.input_id
                    && input.record == Some(acceptance.record)
                    && input.state == State::Submitted
            }));
            assert!(matches!(
                &journal.records[acceptance.record as usize],
                SessionRecord::Item(Item::Message {
                    origin: Some(MessageOrigin::Agent), text, ..
                }) if text.contains(&format!("{id} question"))
            ));
            if start != "request" || id == "second" {
                assert!(acceptance.record > partial as u64);
            } else {
                assert!(acceptance.record < partial as u64);
            }
        }
        let gate = Arc::new(ReplyGate::default());
        *endpoint.reply_gate.lock().unwrap() = Some(gate.clone());
        let waiting = client.clone();
        let mut waiter = tokio::spawn(async move { waiting.wait("first").await });
        wait_for_rpc_gate(&endpoint.wait_entered, &mut waiter, "wait RPC entry").await;
        endpoint.recipient.revoke();
        wait_for_rpc_gate(&gate.entered, &mut waiter, "durable RPC reply").await;
        assert!(!waiter.is_finished());
        let mut durable = Vec::new();
        for id in ["first", "second"] {
            let outcome = directory.entry(id).unwrap().outcome.unwrap();
            assert_eq!(outcome.status, OutcomeStatus::Interrupted);
            assert!(
                outcome.text.contains("committed shared partial"),
                "{start}: {outcome:?}"
            );
            durable.push(outcome);
        }
        let serving = registration.task.take().unwrap();
        drop(registration);
        serving.abort();
        let _ = serving.await;
        assert!(!endpoint.owner.socket.exists());
        assert!(directory.owners().unwrap().is_empty());
        let outcome = tokio::time::timeout(Duration::from_secs(30), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(outcome, durable[0]);
        let reconnected = Directory::new(temp.path()).unwrap().external();
        for (id, expected) in ["first", "second"].into_iter().zip(durable) {
            assert_eq!(reconnected.wait(id).await.unwrap(), expected);
        }
        assert!(
            !running.is_finished(),
            "owner loss must not stop model work"
        );
        drop(root);
        drop(
            tokio::time::timeout(Duration::from_secs(30), running)
                .await
                .unwrap()
                .unwrap(),
        );
    }
}

#[tokio::test]
async fn active_wait_recovers_a_core_interruption_with_partial_output_after_disconnect() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let target = Agent::new(
        Arc::new(Holding {
            step: AtomicUsize::new(0),
            entered: entered.clone(),
        }),
        Registry::new(),
        ToolCtx {
            cwd: temp.path().into(),
        },
    );
    let meta = Meta {
        provider: target.provider_id(),
        model: target.model().into(),
        cwd: temp.path().display().to_string(),
    };
    let target = target.with_session(
        bruh_session_store::create_unlisted(&temp.path().join("target.jsonl"), &meta).unwrap(),
    );
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let endpoint = registration.endpoint.clone();
    let client = directory.external();
    client
        .send_with_id("partial", "target", "question", true)
        .await
        .unwrap();
    let (root, running) = driver::start_owned(target);
    let running = tokio::spawn(running);
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("provider did not reach the committed-partial gate");
    let mut waiter = tokio::spawn(async move { client.wait("partial").await });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut waiter, "wait RPC entry").await;
    drop(registration);
    let outcome = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Interrupted);
    assert!(outcome.text.contains("committed partial"), "{outcome:?}");
    assert_eq!(directory.entry("partial").unwrap().outcome, Some(outcome));
    assert!(
        !running.is_finished(),
        "revoking messaging must not stop model work"
    );
    drop(root);
    drop(running.await.unwrap());
}

#[tokio::test]
async fn active_wait_returns_the_durable_final_when_connection_is_aborted_before_reply() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("durable final")]],
    );
    let mut registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let endpoint = registration.endpoint.clone();
    let gate = Arc::new(ReplyGate::default());
    *endpoint.reply_gate.lock().unwrap() = Some(gate.clone());
    let client = directory.external();
    client
        .send_with_id("final", "target", "question", true)
        .await
        .unwrap();
    let mut waiter = tokio::spawn(async move { client.wait("final").await });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut waiter, "wait RPC entry").await;
    run(&mut target).await;
    wait_for_rpc_gate(&gate.entered, &mut waiter, "durable RPC reply").await;
    assert_eq!(
        directory.entry("final").unwrap().outcome.unwrap().text,
        "durable final"
    );
    assert!(
        !waiter.is_finished(),
        "the gated RPC has not returned its final"
    );
    let serving = registration.task.take().unwrap();
    serving.abort();
    let _ = serving.await;
    let outcome = tokio::time::timeout(Duration::from_secs(30), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "durable final");
    drop(registration);
}

#[tokio::test]
async fn active_wait_marks_confirmed_owner_loss_without_replaying_uncertain_work() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let mut registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let endpoint = registration.endpoint.clone();
    let client = directory.external();
    client
        .send_with_id("lost", "target", "question", true)
        .await
        .unwrap();
    let mut waiter = tokio::spawn(async move { client.wait("lost").await });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut waiter, "wait RPC entry").await;
    registration.task.take().unwrap().abort();
    let lease = registration.lease.take().unwrap();
    lease.unlock().unwrap();
    drop(lease);
    let outcome = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Interrupted);
    assert!(outcome.text.contains("will not be replayed"));
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    drop(registration);
}

#[tokio::test]
async fn scoped_bearers_and_pending_snapshots_revoke_with_the_unique_owner_scope() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut source = agent(temp.path(), "source", vec![]);
    let registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source.inbox());
    let root = scope.grant().unwrap();
    let frozen = root.snapshot().unwrap();
    let materialized = directory
        .grant_scoped(
            source.inbox().sender("root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    let bearer = materialized.grant.as_ref().unwrap().id.clone();
    let rpc = crate::socket::Channel::unix(registration.endpoint.owner.socket.clone()).client();
    assert!(
        rpc.validate_session_message_source(pb::ValidateSessionMessageSourceRequest {
            grant: bearer.clone(),
            ..Default::default()
        })
        .await
        .is_ok()
    );
    source.resume(vec![]).unwrap();
    drop(registration);
    let pending = root.snapshot().unwrap();
    assert!(frozen.snapshot().is_none());
    let registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let current = directory
        .grant_scoped(
            source.inbox().sender("root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    let current_bearer = current.grant.as_ref().unwrap().id.clone();
    let rpc = crate::socket::Channel::unix(registration.endpoint.owner.socket.clone()).client();
    drop(scope);
    assert!(root.snapshot().is_none());
    assert!(pending.snapshot().is_none());
    assert!(current.snapshot().is_none());
    assert!(pending.send("missing", "question", true).await.is_err());
    assert!(
        rpc.validate_session_message_source(pb::ValidateSessionMessageSourceRequest {
            grant: current_bearer,
            ..Default::default()
        })
        .await
        .is_err()
    );
    drop(registration);
}

#[tokio::test]
async fn unsupported_generations_do_not_expose_scoped_messaging() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut source = agent(temp.path(), "source", vec![]);
    let scope = directory.scope(source.inbox());
    let root = scope.grant().unwrap();
    assert!(root.snapshot().is_some());
    let meta = Meta {
        provider: source.provider_id(),
        model: source.model().into(),
        cwd: outside.path().display().to_string(),
    };
    let writer =
        bruh_session_store::create_unlisted(&outside.path().join("outside.jsonl"), &meta).unwrap();
    source.switch_session(vec![], writer).unwrap();
    assert!(!directory.supports(source.inbox().recipient().identity()));
    assert!(root.snapshot().is_none());
    assert!(scope.grant().is_err());
}

#[tokio::test]
async fn revoked_sources_cannot_read_a_durable_final_after_rpc_reply() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("private final")]],
    );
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
    let scope = directory.scope(source.inbox());
    let client = directory
        .grant_scoped(
            source.inbox().sender("root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    client
        .send_with_id("private", "target", "question", true)
        .await
        .unwrap();
    let mut waiter = tokio::spawn(async move { client.wait("private").await });
    wait_for_rpc_gate(&endpoint.wait_entered, &mut waiter, "wait RPC entry").await;
    run(&mut target).await;
    wait_for_rpc_gate(&gate.entered, &mut waiter, "durable RPC reply").await;
    assert!(!waiter.is_finished());
    scope.revoke();
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), waiter)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(directory.external().wait("private").await.is_err());
    assert_eq!(
        directory.entry("private").unwrap().outcome.unwrap().text,
        "private final"
    );
    drop(target_registration);
    drop(source_registration);
}

struct PausedOwnerProbe {
    entered: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    result: std::sync::mpsc::Receiver<Result<Option<Owner>>>,
    worker: std::thread::JoinHandle<()>,
}

impl PausedOwnerProbe {
    fn start(directory: &Directory, phase: OwnerReadPhase) -> Self {
        let (entered, paused) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        *directory.owner_read_hook.lock().unwrap() = Some(Arc::new(move |observed| {
            if observed == phase {
                entered.send(()).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .expect("owner probe was not released");
            }
        }));
        let (returned, result) = std::sync::mpsc::channel();
        let directory = directory.clone();
        let worker = std::thread::spawn(move || {
            returned.send(directory.live_owner("target")).unwrap();
        });
        Self {
            entered: paused,
            release,
            result,
            worker,
        }
    }

    fn wait_until_paused(&self, directory: &Directory) {
        self.entered
            .recv_timeout(Duration::from_secs(30))
            .expect("owner probe did not reach its read gate");
        *directory.owner_read_hook.lock().unwrap() = None;
    }

    fn finish(self) -> Option<Owner> {
        self.release.send(()).unwrap();
        let result = self
            .result
            .recv_timeout(Duration::from_secs(30))
            .expect("owner probe did not return after release");
        self.worker.join().unwrap();
        result.unwrap()
    }
}

#[tokio::test]
async fn owner_discovery_rejects_a_foreign_peer_uid() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let identity = target.inbox().recipient().identity().clone();
    let owners = directory.owners().unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].identity, identity);
    let ours = unsafe { libc::geteuid() };
    let foreign_uid = ours.wrapping_add(1);
    let mut foreign = directory.clone();
    foreign.probe_peer_uid = Some(foreign_uid);
    let error = foreign.owners().unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("messaging socket is served by UID {foreign_uid}, not {ours}")
    );
    assert!(foreign.clone().owners().is_err());
    let owners = directory.owners().unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].identity, identity);
    assert_eq!(
        read::<Owner>(&directory.path("owners", "target", "json"))
            .unwrap()
            .identity,
        identity
    );
    drop(registration);
}

#[tokio::test]
async fn stale_discovery_probes_never_claim_ownership_or_fail_on_unlink() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let socket = temp.path().join("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let stale = Owner {
        id: "target".into(),
        identity: Identity {
            owner: "stale".into(),
            generation: 0,
            session: Some(temp.path().join("target.jsonl")),
        },
        socket,
        token: "stale".into(),
    };
    let path = directory.path("owners", "target", "json");
    atomic(&path, &stale).unwrap();
    let lock = secure_file(&directory.path("owners", "target", "lock")).unwrap();
    lock.lock_shared().unwrap();
    assert!(
        directory.live_owner("target").unwrap().is_none(),
        "a reader lock is not a live owner"
    );
    lock.unlock().unwrap();
    let stale_probe = PausedOwnerProbe::start(&directory, OwnerReadPhase::After);
    stale_probe.wait_until_paused(&directory);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    assert_eq!(
        directory.live_owner("target").unwrap().unwrap().identity,
        *target.inbox().recipient().identity()
    );
    assert!(stale_probe.finish().is_none());
    let unlink_probe = PausedOwnerProbe::start(&directory, OwnerReadPhase::Before);
    unlink_probe.wait_until_paused(&directory);
    drop(registration);
    assert!(!path.exists());
    assert!(unlink_probe.finish().is_none());
    assert!(directory.live_owner("target").unwrap().is_none());
    assert!(directory.owners().unwrap().is_empty());
}
