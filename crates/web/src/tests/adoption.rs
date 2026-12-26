//! Durable execution in the host (RFC 0035): a shutdown suspends a running
//! turn, and a later host adopts it with no client attached.
use super::*;
use crate::adopt::Adoption;
use bruh_core::durable::{Durable, Fact, Outcome};
use bruh_core::session::SessionRecord;
use bruh_core::tool::{Async, Concurrency, Effect, ToolDef};

/// A read-only tool, safe to run again, that counts its runs and optionally
/// never returns.
struct Probe {
    runs: AtomicUsize,
    hang: bool,
}

#[async_trait]
impl Tool for Probe {
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            std::future::pending::<()>().await;
        }
        ToolOut::ok("probed")
    }
}

/// A host over the session directory under `dir`: a new one each time, as
/// after a restart.
fn host(dir: &std::path::Path, steps: Value, hang: bool, adopt: bool) -> (Arc<Server>, Arc<Probe>) {
    adoption_host(dir, steps, hang, adopt, false)
}

fn adoption_host(
    dir: &std::path::Path,
    steps: Value,
    hang: bool,
    adopt: bool,
    agents: bool,
) -> (Arc<Server>, Arc<Probe>) {
    let probe = Arc::new(Probe {
        runs: AtomicUsize::new(0),
        hang,
    });
    let factory = Arc::new(Fixture {
        script: json!({"models":["mock-2"], "efforts":["high"], "window":128000, "steps":steps}),
        retry: Default::default(),
        closed: Default::default(),
        agents,
        child_inboxes: Default::default(),
        extra_tool: Some((
            probe.clone(),
            ToolDef {
                name: "probe".into(),
                description: "probe".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )),
        browser: None,
        shared_browser: None,
    });
    let store = Arc::new(bruh_session_store::LocalStore::new(dir).unwrap());
    let mut options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.into(),
        dir.join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    options.adopt = adopt;
    (Server::new(factory, store, options), probe)
}

fn working(server: &Server, path: &std::path::Path) -> bool {
    Durable::fold(&server.store.load(path).unwrap().records).working
}

async fn until_true(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A host that is closed in the middle of a tool call, and the journal it left.
async fn suspended(dir: &std::path::Path) -> std::path::PathBuf {
    let (server, probe) = host(
        dir,
        json!([{"calls":[{"id":"c1","name":"probe","args":"{}"}]}]),
        true,
        true,
    );
    let id = create(&server).await;
    send(&server, &id, "go").await;
    until_true("the tool started", || probe.runs.load(Ordering::SeqCst) > 0).await;
    let path = server.path(&id).unwrap();
    server.close().await;
    path
}

fn finished(server: &Server, path: &std::path::Path) -> bool {
    !working(server, path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_mid_call_leaves_the_turn_running_and_a_new_host_adopts_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = suspended(dir.path()).await;

    let (server, probe) = host(dir.path(), json!([{"text":"finished"}]), false, true);
    let fold = Durable::fold(&server.store.load(&path).unwrap().records);
    assert!(fold.working, "the shutdown ended the turn");
    assert_eq!(fold.last, None);
    assert!(server.store.working().unwrap().contains(&path));

    let mut adoption = Adoption::default();
    assert_eq!(server.adopt(&mut adoption).await, 1);
    until_true("the turn finished", || finished(&server, &path)).await;
    let loaded = server.store.load(&path).unwrap();
    assert_eq!(Durable::fold(&loaded.records).last, Some(Outcome::Done));
    assert_eq!(probe.runs.load(Ordering::SeqCst), 1, "read-only runs again");
    assert!(loaded.records.iter().any(|record| matches!(
        record,
        SessionRecord::Item(bruh_core::Item::Message { role: bruh_core::Role::Assistant, text, .. }) if text == "finished"
    )));
    let id = server.id_for(&path).unwrap();
    assert!(server.hub.live(&id).is_some(), "the conversation is hosted");
    until_true("the index forgot it", || {
        !server.store.working().unwrap().contains(&path)
    })
    .await;

    // Hosted, so another scan has nothing to do.
    assert_eq!(server.adopt(&mut adoption).await, 0);
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adoption_job_continues_the_turn_without_a_client() {
    let dir = tempfile::tempdir().unwrap();
    let path = suspended(dir.path()).await;
    let (server, _) = host(dir.path(), json!([{"text":"finished"}]), false, true);
    server.start_adoption();
    until_true("the turn finished", || finished(&server, &path)).await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_resume_adopts_nothing_but_a_client_opening_it_still_continues_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = suspended(dir.path()).await;
    let (server, _) = host(dir.path(), json!([{"text":"finished"}]), false, false);
    server.start_adoption();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let id = server.id_for(&path).unwrap();
    assert!(server.hub.live_any(&id).is_none());
    assert!(working(&server, &path));

    server.hub.acquire(&server, &id).await.unwrap();
    until_true("the turn finished", || finished(&server, &path)).await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_journal_another_writer_holds_is_skipped_and_stays_listed() {
    let dir = tempfile::tempdir().unwrap();
    let path = suspended(dir.path()).await;
    let (server, _) = host(dir.path(), json!([{"text":"finished"}]), false, true);

    let held = server.store.open(&path).unwrap();
    let mut adoption = Adoption::default();
    assert_eq!(server.adopt(&mut adoption).await, 0);
    let id = server.id_for(&path).unwrap();
    assert!(server.hub.live_any(&id).is_none());
    assert!(server.store.working().unwrap().contains(&path));
    assert!(working(&server, &path));

    drop(held);
    assert_eq!(server.adopt(&mut adoption).await, 1);
    until_true("the turn finished", || finished(&server, &path)).await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_older_than_a_day_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = suspended(dir.path()).await;
    let old = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let (server, _) = host(dir.path(), json!([{"text":"finished"}]), false, true);
    let mut adoption = Adoption::default();
    assert_eq!(server.adopt(&mut adoption).await, 0);
    assert!(working(&server, &path));
    assert!(server.store.working().unwrap().contains(&path));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_index_entry_is_forgotten_without_opening_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _) = host(dir.path(), json!([{"text":"hello"}]), false, true);
    let id = create(&server).await;
    send(&server, &id, "hi").await;
    let path = server.path(&id).unwrap();
    until_true("the turn finished", || {
        server
            .store
            .load(&path)
            .is_ok_and(|l| Durable::fold(&l.records).last == Some(Outcome::Done))
    })
    .await;
    server.close().await;
    let (next, _) = host(dir.path(), json!([]), false, true);
    // An index that was not cleaned up after the turn ended.
    next.store.open(&path).unwrap().set_working(true).unwrap();
    assert!(next.store.working().unwrap().contains(&path));
    let mut adoption = Adoption::default();
    assert_eq!(next.adopt(&mut adoption).await, 0);
    assert!(next.hub.live_any(&id).is_none());
    assert!(!next.store.working().unwrap().contains(&path));
}

/// A listed journal with no live conversation or running turn.
fn indexed_journal(server: &Server) -> std::path::PathBuf {
    let path = server.options.directory.join("race.jsonl");
    let meta = bruh_core::session::Meta {
        provider: bruh_core::provider::ProviderId::default_instance("mock"),
        model: "mock-2".into(),
        cwd: server.options.directory.to_string_lossy().into_owned(),
    };
    let mut writer = server.store.create(&path, &meta).unwrap();
    writer.set_working(true).unwrap();
    writer.path().to_path_buf()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_started_after_the_stale_check_is_adopted_on_the_next_scan() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _) = host(dir.path(), json!([{"text":"finished"}]), false, true);
    let path = indexed_journal(&server);
    let mut adoption = Adoption::default();
    let store = server.store.clone();
    let journal = path.clone();
    adoption.after_settled_check(move |settled| {
        assert!(settled);
        let mut writer = store.open(&journal).unwrap();
        writer.set_working(true).unwrap();
        writer
            .append_records(&[
                SessionRecord::Durable(Fact::TurnStarted),
                SessionRecord::Item(bruh_core::Item::user("go")),
            ])
            .unwrap();
    });
    assert_eq!(server.adopt(&mut adoption).await, 0);
    assert!(working(&server, &path), "the interleaved start ran");
    assert!(server.store.working().unwrap().contains(&path));
    assert_eq!(server.adopt(&mut adoption).await, 1);
    until_true("the recovered turn finished", || finished(&server, &path)).await;
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_listed_only_for_its_owed_reply_is_adopted_and_answers() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = adoption_host(dir.path(), json!([{"text":"ready"}]), false, false, true);
    let id = create(&first).await;
    send(&first, &id, "wake up").await;
    let root = first.path(&id).unwrap();
    until_true("the root turn finished", || {
        first
            .store
            .load(&root)
            .is_ok_and(|loaded| Durable::fold(&loaded.records).last == Some(Outcome::Done))
    })
    .await;
    let conversation = first.hub.live(&id).unwrap();
    let child = conversation
        .agents()
        .unwrap()
        .create(
            bruh_agents::ROOT,
            bruh_agents::Create {
                name: "worker".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: dir.path().into(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap()
        .journal
        .unwrap();
    drop(conversation);
    first.close().await;

    // Run the child up to the durable TurnEnded, with no agents host to
    // deliver the reply. Dropping its writer is the crash before Replied.
    let child_provider = Arc::new(Mock::new(
        serde_json::from_value(json!({
            "models":["mock-2"], "steps":[{"text":"the answer"}]
        }))
        .unwrap(),
    ));
    let (writer, loaded) = bruh_session_store::open_unlisted(&child).unwrap();
    let mut worker = Agent::new(
        child_provider,
        bruh_core::mock::tools(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_session(writer);
    worker.recover(loaded.records).unwrap();
    let mut input =
        bruh_core::plugin::PluginInput::new("[request #7 from root]\nwork".into(), Vec::new());
    input.origin = Some(bruh_core::item::MessageOrigin::Agent);
    worker.inbox().push_request(
        input,
        bruh_core::session::StoredRequest {
            from: bruh_agents::ROOT.into(),
            id: "7".into(),
        },
    );
    let (tx, _rx) = bruh_core::event::channel();
    assert!(worker.run_pending(&tx).await.unwrap());
    drop(worker);

    let (next, _) = adoption_host(
        dir.path(),
        json!([{"text":"reply received"}]),
        false,
        true,
        true,
    );
    let owed = Durable::fold(&next.store.load(&child).unwrap().records);
    assert!(!owed.working);
    assert_eq!(
        owed.owed.get("7").map(String::as_str),
        Some(bruh_agents::ROOT)
    );
    assert_eq!(next.store.working().unwrap(), std::slice::from_ref(&child));
    assert_eq!(next.adopt(&mut Adoption::default()).await, 1);
    until_true("the idle root received its reply", || {
        next.store.load(&root).unwrap().items.iter().any(|item| matches!(
            item,
            bruh_core::Item::Message { text, .. } if text == "[reply from worker to #7]\nthe answer"
        ))
    })
    .await;
    assert!(
        Durable::fold(&next.store.load(&child).unwrap().records)
            .owed
            .is_empty()
    );
    assert!(!next.store.working().unwrap().contains(&child));
    next.close().await;
}

/// In-process background work that never ends, as a script's may.
struct Background;

#[async_trait]
impl Tool for Background {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::deferred(std::future::pending())
    }
}

/// A host whose one extra tool is `background`.
fn background_host(dir: &std::path::Path, steps: Value) -> Arc<Server> {
    let factory = Arc::new(Fixture {
        script: json!({"models":["mock-2"], "efforts":["high"], "window":128000, "steps":steps}),
        retry: Default::default(),
        closed: Default::default(),
        agents: false,
        child_inboxes: Default::default(),
        extra_tool: Some((
            Arc::new(Background),
            ToolDef {
                name: "background".into(),
                description: "background".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Always,
                concurrency: Concurrency::Parallel,
            },
        )),
        browser: None,
        shared_browser: None,
    });
    let store = Arc::new(bruh_session_store::LocalStore::new(dir).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.into(),
        dir.join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    Server::new(factory, store, options)
}

fn mentions(server: &Server, path: &std::path::Path, text: &str) -> bool {
    server.store.load(path).is_ok_and(|loaded| {
        loaded.records.iter().any(|record| matches!(
            record,
            SessionRecord::Item(bruh_core::Item::Message { role: bruh_core::Role::User, text: t, .. }) if t.contains(text)
        ))
    })
}

/// A session whose turn ended while background work it started was still
/// open is adopted by the next host, which takes the task back and tells the
/// model: open tasks keep it listed and count as work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_session_with_an_open_background_task_is_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let server = background_host(
        dir.path(),
        json!([{"calls":[{"id":"c1","name":"background","args":"{}"}]}, {"text":"started"}]),
    );
    let id = create(&server).await;
    send(&server, &id, "go").await;
    let path = server.path(&id).unwrap();
    until_true("the turn ended with the task open", || {
        server.store.load(&path).is_ok_and(|loaded| {
            let fold = Durable::fold(&loaded.records);
            fold.last == Some(Outcome::Done) && fold.tasks.len() == 1
        })
    })
    .await;
    server.close().await;
    let next = background_host(dir.path(), json!([{"text":"noted"}]));
    assert!(
        next.store.working().unwrap().contains(&path),
        "a journal with an open task left the index"
    );

    let mut adoption = Adoption::default();
    assert_eq!(next.adopt(&mut adoption).await, 1);
    until_true("the model was told of the lost task", || {
        mentions(&next, &path, bruh_core::durable::TASK_LOST)
    })
    .await;
    until_true("the settled journal stayed listed", || {
        !next.store.working().unwrap().contains(&path)
    })
    .await;
    assert!(
        Durable::fold(&next.store.load(&path).unwrap().records)
            .tasks
            .is_empty()
    );
    next.close().await;
}

/// A host shutdown suspends every conversation's running turn, however many
/// close at once (#109): both journals still say their turn is running, and
/// neither recorded an outcome.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_suspends_every_running_turn_of_concurrent_closes() {
    let dir = tempfile::tempdir().unwrap();
    let (server, probe) = host(
        dir.path(),
        json!([{"calls":[{"id":"c1","name":"probe","args":"{}"}]}]),
        true,
        false,
    );
    let (first, second) = (create(&server).await, create(&server).await);
    send(&server, &first, "go").await;
    send(&server, &second, "go").await;
    until_true("both tools started", || probe.runs.load(Ordering::SeqCst) >= 2).await;
    let paths = [server.path(&first).unwrap(), server.path(&second).unwrap()];
    server.close().await;
    for path in &paths {
        let fold = Durable::fold(&server.store.load(path).unwrap().records);
        assert!(fold.working, "the shutdown ended a turn: {path:?}");
        assert_eq!(fold.last, None);
    }
}
