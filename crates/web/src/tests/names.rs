//! Automatic titles are auxiliary maintenance: no model turn or input barrier.
use super::*;
use bruh_core::{Event, Item, item::Usage, provider};
use std::collections::VecDeque;
use tokio::sync::{Notify, Semaphore};

struct HeldTitle {
    started: Notify,
    release: Semaphore,
    dropped: Arc<Notify>,
}
impl HeldTitle {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            release: Semaphore::new(0),
            dropped: Arc::new(Notify::new()),
        })
    }
}
struct Dropped(Arc<Notify>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}
struct TitlePlan {
    name: Option<&'static str>,
    held: Option<Arc<HeldTitle>>,
}
struct TitleProvider {
    plans: Mutex<VecDeque<TitlePlan>>,
    names: AtomicUsize,
    main: AtomicUsize,
    settled: Notify,
}
#[async_trait]
impl Provider for TitleProvider {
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
        let title = matches!(request.items.last(), Some(Item::Message { text, .. }) if text.starts_with(bruh_core::agent::AUTOMATIC_NAME_PROMPT_PREFIX));
        let (text, usage) = if title {
            self.names.fetch_add(1, Ordering::SeqCst);
            let plan = self
                .plans
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected naming request");
            if let Some(held) = plan.held {
                let _drop = Dropped(held.dropped.clone());
                held.started.notify_one();
                let _permit = held.release.acquire().await.unwrap();
            }
            (
                json!({"name":plan.name}).to_string(),
                Usage {
                    input: 999,
                    output: 2,
                    ..Usage::default()
                },
            )
        } else {
            self.main.fetch_add(1, Ordering::SeqCst);
            (
                "Useful answer".into(),
                Usage {
                    input: 100,
                    output: 3,
                    ..Usage::default()
                },
            )
        };
        let _ = tx.send(Event::TextDelta(text.clone()));
        self.settled.notify_one();
        Ok(provider::Response {
            items: vec![Item::assistant(text)],
            usage,
            ttft: None,
        })
    }
}
struct NamesFactory {
    base: Fixture,
    provider: Arc<TitleProvider>,
}
#[async_trait]
impl Factory for NamesFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        let mut session = self.base.create(cwd).await?;
        session.agent.switch_provider(self.provider.clone())?;
        session.agent.set_automatic_names(true);
        Ok(session)
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        if id.is_none_or(|id| *id == ProviderId::default_instance("mock")) {
            Ok(self.provider.clone())
        } else {
            self.base.provider(id)
        }
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        self.base.providers()
    }
}
fn names_fixture(
    plans: Vec<TitlePlan>,
) -> (
    tempfile::TempDir,
    Arc<Server>,
    Arc<TitleProvider>,
    Arc<AtomicUsize>,
) {
    let directory = tempfile::tempdir().unwrap();
    let closed = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(TitleProvider {
        plans: Mutex::new(plans.into()),
        names: AtomicUsize::new(0),
        main: AtomicUsize::new(0),
        settled: Notify::new(),
    });
    let factory = Arc::new(NamesFactory {
        base: Fixture {
            script: json!({"steps":[]}),
            retry: bruh_core::retry::RetryPolicy::default(),
            closed: closed.clone(),
            agents: false,
            child_inboxes: Default::default(),
            extra_tool: None,
            browser: None,
            shared_browser: None,
        },
        provider: provider.clone(),
    });
    let store = Arc::new(bruh_session_store::LocalStore::new(directory.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        directory.path().into(),
        directory.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    (
        directory,
        Server::new(factory, store, options),
        provider,
        closed,
    )
}
fn plan(name: Option<&'static str>) -> TitlePlan {
    TitlePlan { name, held: None }
}
async fn signal(signal: &Notify) {
    tokio::time::timeout(Duration::from_secs(5), signal.notified())
        .await
        .unwrap();
}
async fn named(tab: &mut Tab, title: &str) -> Vec<Value> {
    until(tab, |event| {
        event.get("title").is_some() && event["title"]["title"].as_str().unwrap_or("") == title
    })
    .await
}
async fn close_tab(mut tab: Tab) {
    tab.reader.abort();
    let _ = (&mut tab.reader).await;
}

#[tokio::test]
async fn useful_first_turn_gets_a_revisioned_title_without_an_extra_turn_or_prompt_measurement() {
    let (_dir, server, provider, _) = names_fixture(vec![plan(Some("Reading the journal"))]);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "Please explain the journal format").await;
    let main = until(&mut tab, turn_ended("root")).await;
    assert!(!main.iter().any(|event| event.get("title").is_some()));
    let maintenance = named(&mut tab, "Reading the journal").await;
    assert!(
        !maintenance
            .iter()
            .any(|event| event["agent"].get("turnEnded").is_some())
    );
    assert!(
        !maintenance
            .iter()
            .any(|event| event["agent"]["status"]["state"] == "AGENT_STATE_RUNNING")
    );
    assert!(!maintenance.iter().any(
        |event| event["agent"].get("delta").is_some() || event["agent"].get("entry").is_some()
    ));
    assert_eq!(provider.main.load(Ordering::SeqCst), 1);
    assert_eq!(provider.names.load(Ordering::SeqCst), 1);
    let listed = ok(&server, "ListConversations", json!({})).await;
    let chat = &listed["conversations"][0];
    assert_eq!(chat["title"], "Reading the journal");
    assert_eq!(
        chat["revision"],
        maintenance.last().unwrap()["title"]["revision"]
    );
    let mut second = watch(&server, &id).await;
    let snapshot = next(&mut second).await;
    assert_eq!(snapshot["snapshot"]["titleRevision"], chat["revision"]);
    assert_eq!(
        snapshot["snapshot"]["agents"][0]["status"]["contextTokens"],
        "100"
    );
    let loaded = server.store.load(&server.path(&id).unwrap()).unwrap();
    assert_eq!(loaded.usage.len(), 2);
    assert_eq!(
        loaded
            .records
            .iter()
            .filter(|record| matches!(record, bruh_core::session::SessionRecord::Usage(_)))
            .count(),
        1
    );
    assert_eq!(loaded.auxiliary.len(), 1);
    assert_eq!(loaded.auxiliary[0].purpose, "session_name");
    assert!(!format!("{:?}", loaded.items).contains("Reading the journal"));
    server.close().await;
}

#[tokio::test]
async fn greeting_defers_then_useful_input_names_and_three_more_human_turns_refine() {
    let (_dir, server, provider, _) = names_fixture(vec![
        plan(None),
        plan(Some("Journal questions")),
        plan(Some("Journal replay repairs")),
    ]);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "hello").await;
    until(&mut tab, turn_ended("root")).await;
    // AuxiliaryUsage is emitted only after this declined attempt completed.
    until(&mut tab, |event| {
        event["agent"]["status"]["cost"]["output"] == "5"
    })
    .await;
    assert!(
        server
            .store
            .metadata(&server.path(&id).unwrap())
            .unwrap()
            .name
            .is_none()
    );
    send(&server, &id, "Explain the journal design").await;
    until(&mut tab, turn_ended("root")).await;
    named(&mut tab, "Journal questions").await;
    for question in [
        "What records are retained?",
        "What happens after interruption?",
    ] {
        send(&server, &id, question).await;
        until(&mut tab, turn_ended("root")).await;
    }
    assert_eq!(provider.names.load(Ordering::SeqCst), 2);
    send(&server, &id, "Focus this discussion on replay repairs").await;
    until(&mut tab, turn_ended("root")).await;
    named(&mut tab, "Journal replay repairs").await;
    assert_eq!(provider.names.load(Ordering::SeqCst), 3);
    let info = server.store.metadata(&server.path(&id).unwrap()).unwrap();
    assert_eq!(info.name.as_deref(), Some("Journal replay repairs"));
    assert_eq!(info.revision, 2);
    server.close().await;
}

#[tokio::test]
async fn send_preempts_held_naming_instead_of_waiting_or_persisting_the_first_message() {
    let held = HeldTitle::new();
    let (_dir, server, provider, _) = names_fixture(vec![
        TitlePlan {
            name: Some("Must not land"),
            held: Some(held.clone()),
        },
        plan(Some("The useful follow-up")),
    ]);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "first question").await;
    until(&mut tab, turn_ended("root")).await;
    signal(&held.started).await;
    tokio::time::timeout(
        Duration::from_secs(1),
        send(&server, &id, "a more useful follow-up"),
    )
    .await
    .expect("Send blocked behind naming");
    signal(&held.dropped).await;
    until(&mut tab, turn_ended("root")).await;
    named(&mut tab, "The useful follow-up").await;
    assert_eq!(held.release.available_permits(), 0);
    assert_eq!(provider.main.load(Ordering::SeqCst), 2);
    assert_eq!(
        server
            .store
            .metadata(&server.path(&id).unwrap())
            .unwrap()
            .name
            .as_deref(),
        Some("The useful follow-up")
    );
    server.close().await;
}

#[tokio::test]
async fn manual_name_and_clear_win_late_automatic_results_and_stay_pinned_after_reopen() {
    for title in ["My explicit label", ""] {
        let held = HeldTitle::new();
        let (_dir, server, provider, closed) = names_fixture(vec![TitlePlan {
            name: Some("Late automatic label"),
            held: Some(held.clone()),
        }]);
        let id = create(&server).await;
        let mut tab = watch(&server, &id).await;
        next(&mut tab).await;
        send(&server, &id, "first useful question").await;
        until(&mut tab, turn_ended("root")).await;
        signal(&held.started).await;
        let info = server.store.metadata(&server.path(&id).unwrap()).unwrap();
        let saved = ok(
            &server,
            "RenameConversation",
            json!({"id":id,"title":title,"revision":info.revision}),
        )
        .await;
        let changes = named(&mut tab, title).await;
        assert_eq!(
            changes.last().unwrap()["title"]["revision"],
            saved["revision"]
        );
        held.release.add_permits(1);
        signal(&held.dropped).await;
        until(&mut tab, |event| {
            event["agent"]["status"]["cost"]["output"] == "5"
        })
        .await;
        let info = server.store.metadata(&server.path(&id).unwrap()).unwrap();
        assert_eq!(info.name.as_deref().unwrap_or(""), title);
        assert!(
            server
                .store
                .automatic_name_state(&info.path)
                .unwrap()
                .is_none()
        );
        close_tab(tab).await;
        server.hub.reap(Duration::ZERO).await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        let mut tab = watch(&server, &id).await;
        let replay = next(&mut tab).await;
        assert_eq!(replay["snapshot"]["title"].as_str().unwrap_or(""), title);
        assert_eq!(replay["snapshot"]["titleRevision"], saved["revision"]);
        send(&server, &id, "new task information").await;
        until(&mut tab, turn_ended("root")).await;
        assert_eq!(provider.names.load(Ordering::SeqCst), 1);
        server.close().await;
    }
}

#[tokio::test]
async fn idle_stop_cancels_automatic_maintenance_without_inventing_a_turn_end() {
    let held = HeldTitle::new();
    let (_dir, server, provider, _) = names_fixture(vec![TitlePlan {
        name: Some("Must not land"),
        held: Some(held.clone()),
    }]);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "first useful question").await;
    until(&mut tab, turn_ended("root")).await;
    signal(&held.started).await;
    ok(&server, "Stop", json!({"conversationId":id})).await;
    signal(&held.dropped).await;
    assert_eq!(provider.names.load(Ordering::SeqCst), 1);
    assert!(
        server
            .store
            .metadata(&server.path(&id).unwrap())
            .unwrap()
            .name
            .is_none()
    );
    close_tab(tab).await;
    server.hub.reap(Duration::ZERO).await;
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    assert_eq!(
        snapshot["snapshot"]["agents"][0]["status"]["state"],
        "AGENT_STATE_IDLE"
    );
    assert_eq!(
        provider.names.load(Ordering::SeqCst),
        1,
        "reopen retried the same durable cursor"
    );
    server.close().await;
}
