//! Closing a conversation ends everything it started: the root's background
//! work, its agents, and their background work — gracefully, then for good.
use super::*;
use bruh_core::process::group_exists;
use std::path::Path;
use std::time::{Duration, Instant};

/// A background bash call whose group records its id, and whose TERM trap
/// leaves proof that it was asked to stop before it was killed.
fn background(id: &str, markers: &Path) -> Value {
    let pgid = markers.join(format!("{id}.pgid"));
    let termed = markers.join(format!("{id}.termed"));
    let command = format!(
        "trap 'touch \"{}\"; exit 143' TERM; sleep 300 & echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; wait",
        termed.display(),
        p = pgid.display(),
    );
    json!({
        "id": id,
        "name": "bash",
        "args": json!({ "command": command, "background": true }).to_string(),
    })
}

async fn group_of(markers: &Path, id: &str) -> i32 {
    let path = markers.join(format!("{id}.pgid"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{id} never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_conversation_terminates_the_roots_and_its_agents_processes() {
    let markers = tempfile::tempdir().unwrap();
    let create = json!({ "op": "agents.spawn", "args": { "name": "helper", "task": "start it" } })
        .to_string();
    let (_dir, server, closed) = fixture_with(
        json!([
            {"calls":[
                {"id":"c1","name":"script","args":create},
                background("root-bash", markers.path()),
            ]},
            {"agent":"helper","calls":[background("helper-bash", markers.path())]},
            {"agent":"helper","text":"started"},
            {"text":"delegated"},
            {"text":"noted"},
        ]),
        true,
    );
    let id = super::create(&server).await;
    send(&server, &id, "start everything").await;
    let root = group_of(markers.path(), "root-bash").await;
    let helper = group_of(markers.path(), "helper-bash").await;
    assert!(group_exists(root) && group_exists(helper));
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap().clone();
    assert!(agents.entry("helper").is_some());

    let started = Instant::now();
    server.close().await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    for (name, pgid) in [("root-bash", root), ("helper-bash", helper)] {
        assert!(!group_exists(pgid), "{name} survived the close");
        assert!(
            markers.path().join(format!("{name}.termed")).exists(),
            "{name} was killed without being asked to stop"
        );
    }
    assert!(
        agents.entries().is_empty(),
        "the helper outlived its conversation"
    );
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn closing_a_conversation_ends_watch_refuses_dead_inbox_writes_and_reap_respects_leases() {
    let (_dir, server, closed) = fixture(json!([]));
    let id = super::create(&server).await;

    // A request lease pins the conversation against idle reaping.
    let lease = server.hub.acquire(&server, &id).await.unwrap();
    server.hub.reap(Duration::ZERO).await;
    assert!(server.hub.live(&id).is_some());
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    drop(lease);

    // Watch ends promptly when the conversation closes rather than hanging on heartbeats.
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "persist journal").await;
    until(&mut tab, turn_ended("root")).await;
    let conversation = server.hub.live(&id).unwrap();
    conversation.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let ended = tokio::time::timeout(Duration::from_secs(3), async {
        while tab.rx.recv().await.is_some() {}
    })
    .await;
    assert!(
        ended.is_ok(),
        "watch stream did not end on conversation close"
    );

    // A closed conversation refuses sends and queued actions.
    assert!(
        conversation
            .send("", "lost message".into(), false)
            .await
            .is_err()
    );
    assert!(
        conversation
            .queue(bruh_core::action::Action::Compact, None)
            .is_err()
    );
    assert!(conversation.compact().is_err());

    // Acquiring after close reopens a fresh live instance instead of returning the dead one.
    let reopened = server.hub.acquire(&server, &id).await.unwrap();
    assert!(!reopened.is_closing());
    drop(reopened);

    server.close().await;
}

/// The context-window request never answers, and drops its sender only when
/// the watcher stops polling it.
struct HeldWindow {
    entered: tokio::sync::Notify,
    alive: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait]
impl Provider for HeldWindow {
    fn name(&self) -> &str {
        "mock"
    }

    fn default_model(&self) -> &str {
        "mock-2"
    }

    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        unreachable!("only the context-window lookup uses this provider")
    }

    async fn context_window(&self, _: &str) -> Option<u64> {
        let _alive = self.alive.lock().unwrap().take().unwrap();
        self.entered.notify_one();
        std::future::pending().await
    }
}

struct WindowFactory {
    inner: Arc<Fixture>,
    window: Arc<HeldWindow>,
}

#[async_trait]
impl Factory for WindowFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        self.inner.create(cwd).await
    }

    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        if id.is_some_and(|id| id.kind == "mock" && id.name == "work") {
            Ok(self.window.clone())
        } else {
            self.inner.provider(id)
        }
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        self.inner.providers()
    }
}

#[tokio::test(start_paused = true)]
async fn closing_a_conversation_cancels_the_agent_watcher_context_lookup() {
    let (dir, fixture, closed, factory) = fixture_with_factory(json!([]), true, None);
    let (alive, dropped) = tokio::sync::oneshot::channel();
    let window = Arc::new(HeldWindow {
        entered: tokio::sync::Notify::new(),
        alive: Mutex::new(Some(alive)),
    });
    let server = Server::new(
        Arc::new(WindowFactory {
            inner: factory,
            window: window.clone(),
        }),
        fixture.store.clone(),
        Options::new(
            "127.0.0.1:7777".parse().unwrap(),
            dir.path().into(),
            dir.path().join("sessions"),
            TOKEN.into(),
        )
        .unwrap(),
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    // Let the one-off open lookup finish before adding a new provider to the
    // view. The following lookup is the agent watcher's change branch.
    context_windows(&mut tab, &snapshot, &[("root", "128000")]).await;
    let conversation = server.hub.live(&id).unwrap();
    conversation
        .agents()
        .unwrap()
        .create(
            bruh_agents::ROOT,
            bruh_agents::Create {
                name: "helper".into(),
                provider: Some(ProviderId::new("mock", "work")),
                model: Some("mock-2".into()),
                effort: None,
                cwd: dir.path().into(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), window.entered.notified())
        .await
        .expect("the agent watcher never entered the provider lookup");

    tokio::time::timeout(crate::runtime::RESOURCES_DEADLINE * 3, conversation.close())
        .await
        .expect("conversation close waited for the stalled provider lookup");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), dropped)
            .await
            .expect("the provider lookup outlived the conversation")
            .is_err()
    );
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let unfinished = conversation.unfinished().unwrap();
    assert_eq!(unfinished.watchers, 1, "{unfinished:?}");
    assert!(!unfinished.messaging, "{unfinished:?}");
}
