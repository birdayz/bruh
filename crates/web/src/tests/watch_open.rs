//! A cold Watch stays observable without detaching conversation construction.
use super::*;
use bruh_core::Item;
use std::io::Write;
use tokio::sync::{Notify, Semaphore};

struct OpeningFactory {
    base: Arc<Fixture>,
    started: Notify,
    release: Semaphore,
    builds: AtomicUsize,
    pending: Arc<AtomicUsize>,
    activity: Mutex<Option<bruh_core::task::Activity>>,
    fail: bool,
}

struct PendingSetup(Arc<AtomicUsize>);
impl Drop for PendingSetup {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Factory for OpeningFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        let session = self.base.create(cwd).await?;
        *self.activity.lock().unwrap() = Some(session.agent.tasks().activity());
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _pending = PendingSetup(self.pending.clone());
        self.started.notify_one();
        self.release.acquire().await.unwrap().forget();
        anyhow::ensure!(!self.fail, "fixture cold-open setup failed");
        Ok(session)
    }

    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        self.base.provider(id)
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        self.base.providers()
    }
}

fn opening_fixture(fail: bool) -> (tempfile::TempDir, Arc<Server>, Arc<OpeningFactory>, String) {
    let (dir, base, _, fixture) = fixture_with_factory(json!([]), false, None);
    let options = Options::new(
        base.options.listen,
        base.options.cwd.clone(),
        base.options.directory.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let factory = Arc::new(OpeningFactory {
        base: fixture,
        started: Notify::new(),
        release: Semaphore::new(0),
        builds: AtomicUsize::new(0),
        pending: Arc::new(AtomicUsize::new(0)),
        activity: Mutex::new(None),
        fail,
    });
    let server = Server::new(factory.clone(), base.store.clone(), options);
    let id = uuid::Uuid::new_v4().to_string();
    let mut writer = server
        .store
        .create(
            &server.path(&id).unwrap(),
            &bruh_core::session::Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: server.options.cwd.display().to_string(),
            },
        )
        .unwrap();
    writer.append(&Item::user("saved prompt")).unwrap();
    writer.append(&Item::assistant("saved answer")).unwrap();
    drop(writer);
    (dir, server, factory, id)
}

async fn started(factory: &OpeningFactory) {
    tokio::time::timeout(Duration::from_secs(5), factory.started.notified())
        .await
        .expect("cold-open setup never started");
    assert_eq!(factory.pending.load(Ordering::SeqCst), 1);
}

async fn raw_next(tab: &mut Tab) -> Value {
    tokio::time::timeout(Duration::from_secs(5), tab.rx.recv())
        .await
        .expect("Watch sent nothing while opening")
        .expect("Watch ended while opening")
}

fn assert_setup_dropped(server: &Server, factory: &OpeningFactory, id: &str, permits: usize) {
    assert_eq!(factory.pending.load(Ordering::SeqCst), 0);
    assert!(!factory.activity.lock().unwrap().as_ref().unwrap().alive());
    assert!(server.hub.live(id).is_none());
    assert_eq!(server.watchers.available_permits(), permits);
    // The request owned the loaded writer too, not just the factory waiter.
    // The journal loads while the session is built, and a read already under
    // way finishes before its lease goes, so it may take that long.
    let path = server.path(id).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match server.store.open_and_load(&path) {
            Ok((writer, _)) => break drop(writer),
            Err(error) if std::time::Instant::now() < deadline => {
                assert!(
                    error.chain().any(|e| e.is::<bruh_core::session::InUse>()),
                    "{error:#}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("the cancelled open kept its lease: {error:#}"),
        }
    }
}

#[tokio::test]
async fn a_cold_watch_sends_heartbeats_until_its_first_snapshot() {
    let (_dir, server, factory, id) = opening_fixture(false);
    let permits = server.watchers.available_permits();
    let mut tab = tokio::time::timeout(Duration::from_secs(5), watch(&server, &id))
        .await
        .expect("Watch headers waited for cold-open setup");
    assert_eq!(raw_next(&mut tab).await, json!({"heartbeat": {}}));
    started(&factory).await;
    assert_eq!(server.watchers.available_permits(), permits - 1);
    assert!(server.hub.live(&id).is_none());

    // Pause only after the journal's blocking I/O has reached the factory gate.
    // Nothing releases setup: each heartbeat must arrive independently of it.
    tokio::time::pause();
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(raw_next(&mut tab).await, json!({"heartbeat": {}}));
        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
        assert_eq!(factory.pending.load(Ordering::SeqCst), 1);
    }
    tokio::time::resume();
    factory.release.add_permits(1);
    let snapshot = next(&mut tab).await;
    assert_eq!(snapshot["snapshot"]["conversationId"], id);
    assert!(snapshot.to_string().contains("saved answer"), "{snapshot}");
    assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    assert_eq!(factory.pending.load(Ordering::SeqCst), 0);
    assert_eq!(server.watchers.available_permits(), permits - 1);

    // A ready conversation still starts with its snapshot, not a gratuitous
    // heartbeat, and a second observer does not construct a second runtime.
    let mut hot = watch(&server, &id).await;
    assert!(raw_next(&mut hot).await.get("snapshot").is_some());
    assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    close_tab(hot).await;
    close_tab(tab).await;
    assert_eq!(server.watchers.available_permits(), permits);
    server.close().await;
}

#[tokio::test]
async fn cold_open_failure_is_a_terminal_watch_error_after_heartbeats() {
    let (_dir, server, factory, id) = opening_fixture(true);
    let permits = server.watchers.available_permits();
    let mut tab = watch(&server, &id).await;
    assert_eq!(raw_next(&mut tab).await, json!({"heartbeat": {}}));
    started(&factory).await;
    factory.release.add_permits(1);
    let error = next(&mut tab).await;
    assert_eq!(error["streamError"]["code"], "failed_precondition");
    assert!(
        error["streamError"]["message"]
            .as_str()
            .unwrap()
            .contains("fixture cold-open setup failed"),
        "{error}"
    );
    assert!(tab.rx.recv().await.is_none(), "setup failure was retried");
    assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    assert_setup_dropped(&server, &factory, &id, permits);
    close_tab(tab).await;
    server.close().await;
}

#[tokio::test]
async fn disconnect_cancels_cold_open_and_a_new_watch_can_retry_it() {
    let (_dir, server, factory, id) = opening_fixture(false);
    let permits = server.watchers.available_permits();
    let mut tab = watch(&server, &id).await;
    assert_eq!(raw_next(&mut tab).await, json!({"heartbeat": {}}));
    started(&factory).await;
    close_tab(tab).await;
    assert_setup_dropped(&server, &factory, &id, permits);

    // Releasing an abandoned setup must not publish a detached conversation.
    factory.release.add_permits(1);
    tokio::task::yield_now().await;
    assert!(server.hub.live(&id).is_none());
    assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    let mut retry = watch(&server, &id).await;
    assert_eq!(next(&mut retry).await["snapshot"]["conversationId"], id);
    assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
    close_tab(retry).await;
    assert_eq!(server.watchers.available_permits(), permits);
    server.close().await;
}

#[tokio::test]
async fn shutdown_cancels_pending_watch_setup_and_returns_its_permit() {
    let (_dir, server, factory, id) = opening_fixture(false);
    let permits = server.watchers.available_permits();
    let mut tab = watch(&server, &id).await;
    assert_eq!(raw_next(&mut tab).await, json!({"heartbeat": {}}));
    started(&factory).await;
    server.close().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), tab.rx.recv())
            .await
            .expect("Watch ignored shutdown")
            .is_none()
    );
    assert_setup_dropped(&server, &factory, &id, permits);
    factory.release.add_permits(1);
    tokio::task::yield_now().await;
    assert!(server.hub.live(&id).is_none());
    assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    close_tab(tab).await;
}

#[tokio::test]
async fn brotli_flushes_the_cold_open_heartbeat_before_setup_finishes() {
    let (_dir, server, factory, id) = opening_fixture(false);
    let permits = server.watchers.available_permits();
    let mut req = request("POST", &format!("{SERVICE}/Watch"));
    req.headers_mut()
        .insert("content-type", "application/connect+json".parse().unwrap());
    req.headers_mut()
        .insert("accept-encoding", "br".parse().unwrap());
    let message = json!({"conversationId": id}).to_string().into_bytes();
    let mut framed = vec![0u8];
    framed.extend((message.len() as u32).to_be_bytes());
    framed.extend(message);
    *req.body_mut() = Body::from(framed);
    let response = tokio::time::timeout(Duration::from_secs(5), call(&server, req))
        .await
        .expect("compressed Watch headers waited for setup");
    assert_eq!(response.headers()["content-encoding"], "br");
    let mut body = response.into_body();
    let mut decoder = brotli::DecompressorWriter::new(Vec::new(), 4096);
    let heartbeat = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = body.frame().await.expect("stream ended").unwrap();
            let Ok(data) = frame.into_data() else {
                continue;
            };
            decoder.write_all(&data).unwrap();
            decoder.flush().unwrap();
            let plain = decoder.get_ref();
            if plain.len() >= 5 {
                let len = u32::from_be_bytes(plain[1..5].try_into().unwrap()) as usize;
                if plain.len() >= 5 + len {
                    assert_eq!(plain[0], 0, "heartbeat must be a data envelope");
                    break serde_json::from_slice::<Value>(&plain[5..5 + len]).unwrap();
                }
            }
        }
    })
    .await
    .expect("compressed heartbeat was not flushed");
    assert_eq!(heartbeat, json!({"heartbeat": {}}));
    // Keep pulling, as fetch does, so the request-owned open can advance from
    // its blocking journal reads to the gate without needing another message.
    tokio::select! {
        () = started(&factory) => {}
        frame = body.frame() => panic!("unexpected frame before setup finished: {frame:?}"),
    }
    assert_eq!(server.watchers.available_permits(), permits - 1);
    drop(body);
    assert_setup_dropped(&server, &factory, &id, permits);
    server.close().await;
}
