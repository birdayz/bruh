//! Barrier-controlled live fork integration: no sleep arranges the cutoff.
use super::*;
use bruh_core::{Event, Item, item::Usage, provider};
use tokio::sync::{Notify, Semaphore};

mod replay;

struct BarrierProvider {
    started: Notify,
    release: Semaphore,
    requests: Mutex<Vec<Vec<Item>>>,
}
#[async_trait]
impl Provider for BarrierProvider {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(
        &self,
        request: provider::Request<'_>,
        tx: &bruh_core::event::EventTx,
    ) -> Result<provider::Response> {
        self.requests.lock().unwrap().push(request.items.to_vec());
        let _ = tx.send(Event::TextDelta("unfinished live draft".into()));
        self.started.notify_one();
        let _permit = self.release.acquire().await.unwrap();
        Ok(provider::Response {
            items: vec![Item::assistant("later source result")],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

struct ForkFactory {
    base: Fixture,
    source: Arc<BarrierProvider>,
    builds: AtomicUsize,
    fork_started: Notify,
    fork_release: Semaphore,
    gate_fork: bool,
    fail_fork: std::sync::atomic::AtomicBool,
    fork_resources: Arc<AtomicUsize>,
    fork_activity: Mutex<Option<bruh_core::task::Activity>>,
}
#[async_trait]
impl Factory for ForkFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        let number = self.builds.fetch_add(1, Ordering::SeqCst);
        let mut session = self.base.create(cwd).await?;
        if number == 0 {
            session.agent.switch_provider(self.source.clone())?;
        }
        Ok(session)
    }
    async fn create_for_fork(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        anyhow::ensure!(
            !self.fail_fork.swap(false, Ordering::SeqCst),
            "fixture fork setup failed"
        );
        let mut session = self.create(cwd).await?;
        *self.fork_activity.lock().unwrap() = Some(session.agent.tasks().activity());
        self.fork_resources.fetch_add(1, Ordering::SeqCst);
        session.resources = Some(Box::new(ForkResources {
            inner: session.resources.take(),
            active: self.fork_resources.clone(),
        }));
        self.fork_started.notify_one();
        if self.gate_fork {
            let _permit = self.fork_release.acquire().await.unwrap();
        }
        Ok(session)
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        self.base.provider(id)
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        self.base.providers()
    }
}

struct ForkResources {
    inner: Option<Box<dyn Resources>>,
    active: Arc<AtomicUsize>,
}
impl Drop for ForkResources {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Resources for ForkResources {
    async fn close(mut self: Box<Self>) {
        if let Some(inner) = self.inner.take() {
            inner.close().await;
        }
    }
}

fn barrier_fixture(
    gate_fork: bool,
) -> (
    tempfile::TempDir,
    Arc<Server>,
    Arc<ForkFactory>,
    Arc<AtomicUsize>,
) {
    let dir = tempfile::tempdir().unwrap();
    let closed = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(ForkFactory {
        base: Fixture {
            script: json!({"steps":[{"text":"independent destination reply","usage":{"input":123,"output":4}}]}),
            retry: bruh_core::retry::RetryPolicy::default(),
            closed: closed.clone(),
            agents: false,
            child_inboxes: Default::default(),
            extra_tool: None,
            browser: None,
            shared_browser: None,
        },
        source: Arc::new(BarrierProvider {
            started: Notify::new(),
            release: Semaphore::new(0),
            requests: Mutex::new(vec![]),
        }),
        builds: AtomicUsize::new(0),
        fork_started: Notify::new(),
        fork_release: Semaphore::new(0),
        gate_fork,
        fail_fork: std::sync::atomic::AtomicBool::new(false),
        fork_resources: Arc::new(AtomicUsize::new(0)),
        fork_activity: Mutex::new(None),
    });
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(factory.clone(), store, options);
    (dir, server, factory, closed)
}

fn fork_request(source: &str, key: &str) -> Value {
    json!({"sourceConversationId":source,"idempotencyKey":key})
}
async fn barrier(notify: &Notify) {
    tokio::time::timeout(Duration::from_secs(5), notify.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn provider_held_fork_answers_before_source_release_and_retries_recover_one_owner() {
    let (_dir, server, factory, closed) = barrier_fixture(false);
    let source = create(&server).await;
    let mut source_tab = watch(&server, &source).await;
    next(&mut source_tab).await;
    send(&server, &source, "source question").await;
    barrier(&factory.source.started).await;
    // Desired settings are queued behind the held request, not effective yet.
    ok(&server, "Configure", json!({"conversationId":source,"provider":{"type":"alternate","name":"default"},"model":"alternate-reasoning","effort":"low"})).await;
    let source_owner = server.hub.live(&source).unwrap();
    let cutoff = source_owner.capture().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(&server, "ForkConversation", fork_request(&source, &key)).await;
    let destination = reply["id"].as_str().unwrap();
    assert_ne!(source, destination);
    assert_eq!(reply["sourceIncarnation"], cutoff.incarnation);
    assert_eq!(reply["recordCount"], cutoff.records.len().to_string());
    assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
    let destination_owner = server.hub.live(destination).unwrap();
    assert_ne!(
        destination_owner.capture().unwrap().incarnation,
        cutoff.incarnation
    );
    let mut tab = watch(&server, destination).await;
    let initial = next(&mut tab).await;
    let root = &initial["snapshot"]["agents"][0];
    assert_eq!(root["status"]["state"], "AGENT_STATE_IDLE");
    assert_eq!(
        root["status"]["provider"],
        json!({"type":"mock","name":"default"})
    );
    assert!(root["status"].get("contextTokens").is_none());
    assert!(!initial.to_string().contains("unfinished live draft"));
    assert!(!initial.to_string().contains("later source result"));
    assert!(initial.to_string().contains("source question"));
    send(&server, destination, "alternative thought").await;
    let seen = until(&mut tab, turn_ended("root")).await;
    assert!(
        entries(&seen, "root")
            .iter()
            .any(|entry| entry["message"]["text"] == "independent destination reply")
    );
    assert_eq!(factory.source.requests.lock().unwrap().len(), 1);
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    assert_eq!(
        ok(&server, "ForkConversation", fork_request(&source, &key)).await,
        reply
    );
    assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
    let other = create(&server).await;
    assert_eq!(
        rpc(&server, "ForkConversation", fork_request(&other, &key))
            .await
            .unwrap_err(),
        "already_exists"
    );

    factory.source.release.add_permits(1);
    until(&mut source_tab, turn_ended("root")).await;
    let records = server
        .store
        .load(&server.path(destination).unwrap())
        .unwrap()
        .records;
    assert!(!format!("{records:?}").contains("later source result"));
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 3);

    // Durable idempotency survives a server restart and never needs the source
    // root again. It also preserves a new destination request's measurement.
    let options = Options::new(
        server.options.listen,
        server.options.cwd.clone(),
        server.options.directory.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let restarted = Server::new(server.factory.clone(), server.store.clone(), options);
    assert_eq!(
        ok(&restarted, "ForkConversation", fork_request(&source, &key)).await,
        reply
    );
    assert!(restarted.hub.live(&source).is_none());
    let mut reopened = watch(&restarted, destination).await;
    let snapshot = next(&mut reopened).await;
    assert_eq!(
        snapshot["snapshot"]["agents"][0]["status"]["contextTokens"],
        "123"
    );
    restarted.close().await;
}

#[tokio::test]
async fn lost_http_waiter_and_source_close_do_not_cancel_a_captured_fork_job() {
    let (_dir, server, factory, closed) = barrier_fixture(true);
    let source = create(&server).await;
    send(&server, &source, "source question").await;
    barrier(&factory.source.started).await;
    let cutoff = server.hub.live(&source).unwrap().capture().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let request = fork_request(&source, &key);
    let waiter = {
        let server = server.clone();
        let request = request.clone();
        tokio::spawn(async move { rpc(&server, "ForkConversation", request).await })
    };
    barrier(&factory.fork_started).await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    server.hub.live(&source).unwrap().close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    factory.fork_release.add_permits(1);
    let reply = ok(&server, "ForkConversation", request).await;
    assert_eq!(reply["recordCount"], cutoff.records.len().to_string());
    assert_eq!(reply["sourceIncarnation"], cutoff.incarnation);
    assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
    let destination = reply["id"].as_str().unwrap();
    let mut tab = watch(&server, destination).await;
    next(&mut tab).await;
    send(&server, destination, "works after source close").await;
    until(&mut tab, turn_ended("root")).await;
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unpublished_failed_keys_never_recapture_reassign_or_revive_after_expiry() {
    let (_dir, server, factory, _) = barrier_fixture(false);
    let source = create(&server).await;
    let mut tab = watch(&server, &source).await;
    next(&mut tab).await;
    send(&server, &source, "original prefix").await;
    barrier(&factory.source.started).await;
    let cutoff = server.hub.live(&source).unwrap().capture().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let destination = server.path(&format!("fork-{key}")).unwrap();
    // A deterministic prepublication collision fails before any metadata.
    // Remove it later so a buggy retry would successfully recapture/construct.
    std::fs::write(&destination, "unrelated destination collision").unwrap();
    assert_eq!(
        rpc(&server, "ForkConversation", fork_request(&source, &key))
            .await
            .unwrap_err(),
        "failed_precondition"
    );
    assert!(!destination.with_extension("fork.json").exists());
    std::fs::remove_file(&destination).unwrap();
    factory.source.release.add_permits(1);
    until(&mut tab, turn_ended("root")).await;
    ok(&server, "Configure", json!({"conversationId":source,"provider":{"type":"alternate","name":"default"},"model":"alternate-reasoning","effort":"low"})).await;
    until(&mut tab, |event| {
        event["agent"]["status"]["provider"] == json!({"type":"alternate","name":"default"})
    })
    .await;
    let advanced = server.hub.live(&source).unwrap().capture().unwrap();
    assert!(advanced.publication > cutoff.publication);
    assert!(advanced.records.len() > cutoff.records.len());
    assert_eq!(
        advanced.settings.provider,
        ProviderId::default_instance("alternate")
    );
    let error = server
        .forks
        .fork(&server, &source, &key)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("failed before publication"), "{error}");
    assert!(error.contains("new key"));
    assert!(!destination.exists());
    assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    let other = create(&server).await;
    assert_eq!(
        rpc(&server, "ForkConversation", fork_request(&other, &key))
            .await
            .unwrap_err(),
        "already_exists"
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3601)).await;
    let error = server
        .forks
        .fork(&server, &source, &key)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("expired"), "{error}");
    assert!(error.contains("new key"));
    assert!(!destination.exists());
    let error = server
        .forks
        .fork(&server, &other, &key)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("belongs to another source"));
    server.close().await;
}

#[tokio::test]
async fn published_fork_recovers_after_factory_failure_without_recapturing_later_source_records() {
    let (_dir, server, factory, _) = barrier_fixture(false);
    let source = create(&server).await;
    let mut tab = watch(&server, &source).await;
    next(&mut tab).await;
    send(&server, &source, "initial prefix").await;
    barrier(&factory.source.started).await;
    let snapshot = server.hub.live(&source).unwrap().capture().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    factory.fail_fork.store(true, Ordering::SeqCst);
    assert_eq!(
        rpc(&server, "ForkConversation", fork_request(&source, &key))
            .await
            .unwrap_err(),
        "failed_precondition"
    );
    let path = server.path(&format!("fork-{key}")).unwrap();
    assert!(path.is_file());
    let provenance = bruh_session_store::fork_metadata(&path).unwrap().unwrap();
    assert_eq!(provenance.provenance.record_count, snapshot.records.len());
    factory.source.release.add_permits(1);
    until(&mut tab, turn_ended("root")).await;
    server.hub.live(&source).unwrap().close().await;
    let reply = ok(&server, "ForkConversation", fork_request(&source, &key)).await;
    assert_eq!(reply["recordCount"], snapshot.records.len().to_string());
    let records = server.store.load(&path).unwrap().records;
    assert!(!format!("{records:?}").contains("later source result"));
    assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
    server.close().await;
}

#[tokio::test]
async fn shutdown_waits_for_owned_fork_installation_then_releases_its_writer() {
    let (_dir, server, factory, closed) = barrier_fixture(true);
    let source = create(&server).await;
    let key = uuid::Uuid::new_v4().to_string();
    let request = fork_request(&source, &key);
    let waiter = {
        let server = server.clone();
        tokio::spawn(async move { rpc(&server, "ForkConversation", request).await })
    };
    barrier(&factory.fork_started).await;
    let shutdown = {
        let server = server.clone();
        tokio::spawn(async move { server.close().await })
    };
    // Admission is stopped before draining jobs. The barrier is not timing:
    // cancellation is the first synchronous step of close().
    server.shutdown.cancelled().await;
    assert!(!shutdown.is_finished());
    factory.fork_release.add_permits(1);
    shutdown.await.unwrap();
    let reply = waiter.await.unwrap().unwrap();
    let destination = reply["id"].as_str().unwrap();
    assert!(server.hub.live(destination).is_none());
    assert_eq!(closed.load(Ordering::SeqCst), 2);
    let (_writer, loaded) = server
        .store
        .open_and_load(&server.path(destination).unwrap())
        .unwrap();
    assert!(loaded.records.is_empty());
}

#[tokio::test]
async fn shutdown_hard_aborts_a_never_ready_factory_and_revokes_its_unhosted_resources() {
    let (_dir, server, factory, closed) = barrier_fixture(true);
    let source = create(&server).await;
    let key = uuid::Uuid::new_v4().to_string();
    let request = fork_request(&source, &key);
    let waiter = {
        let server = server.clone();
        tokio::spawn(async move { rpc(&server, "ForkConversation", request).await })
    };
    barrier(&factory.fork_started).await;
    assert_eq!(factory.fork_resources.load(Ordering::SeqCst), 1);
    assert!(
        factory
            .fork_activity
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .alive()
    );
    // Pause only after blocking journal IO has finished; setup will NEVER be
    // released. A shutdown that merely awaits it cannot pass this test.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    server.close().await;
    assert!(started.elapsed() <= bruh_core::process::GRACE + Duration::from_millis(1));
    assert_eq!(waiter.await.unwrap().unwrap_err(), "failed_precondition");
    assert_eq!(factory.fork_release.available_permits(), 0);
    assert_eq!(factory.fork_resources.load(Ordering::SeqCst), 0);
    assert!(
        !factory
            .fork_activity
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .alive()
    );
    assert_eq!(
        closed.load(Ordering::SeqCst),
        1,
        "source closed gracefully; unhosted fork was revoked by Drop"
    );
    let destination = server.path(&format!("fork-{key}")).unwrap();
    assert!(server.hub.live(&format!("fork-{key}")).is_none());
    // Publication won before factory setup. The complete empty journal remains
    // recoverable, but no writer or live destination owner survives shutdown.
    let (_writer, loaded) = server.store.open_and_load(&destination).unwrap();
    assert!(loaded.records.is_empty());
}

#[tokio::test]
async fn held_tool_is_repaired_only_in_fork_and_later_result_stays_on_source() {
    let work = Arc::new(super::scheduling::HeldWork::new());
    let (_dir, server, closed) = fixture_using(
        json!([
            {"calls":[{"id":"held","name":"held_work","args":"{}"}]},
            {"text":"after held work"},
        ]),
        false,
        Some((work.clone(), super::scheduling::HeldWork::definition())),
    );
    let source = create(&server).await;
    send(&server, &source, "run tool").await;
    barrier(&work.started).await;
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(&server, "ForkConversation", fork_request(&source, &key)).await;
    let destination = reply["id"].as_str().unwrap();
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
    let mut tab = watch(&server, destination).await;
    let snapshot = next(&mut tab).await;
    let transcript = snapshot["snapshot"]["agents"][0]["transcript"]
        .as_array()
        .unwrap();
    assert!(
        transcript
            .iter()
            .any(|entry| entry["toolCall"]["id"] == "held")
    );
    assert!(
        transcript
            .iter()
            .any(|entry| entry["toolResult"]["id"] == "held"
                && entry["toolResult"]["isError"] == true)
    );
    assert!(!snapshot.to_string().contains("owned work completed"));
    ok(&server, "Configure", json!({"conversationId":destination,"provider":{"type":"alternate","name":"default"},"model":"alternate-reasoning","effort":"low"})).await;
    send(
        &server,
        destination,
        "alternative before source tool release",
    )
    .await;
    until(&mut tab, |event| {
        event["agent"]["entry"]["message"]["text"] == "alternate reply"
    })
    .await;
    until(&mut tab, turn_ended("root")).await;
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
    // Closing the destination cannot cancel the source's work.
    server.hub.live(destination).unwrap().close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    work.release.add_permits(1);
    let mut source_tab = watch(&server, &source).await;
    let initial = next(&mut source_tab).await;
    if initial["snapshot"]["agents"][0]["status"]["state"] != "AGENT_STATE_IDLE" {
        until(&mut source_tab, turn_ended("root")).await;
    }
    let records = server
        .store
        .load(&server.path(destination).unwrap())
        .unwrap()
        .records;
    assert!(!format!("{records:?}").contains("owned work completed"));
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
}
