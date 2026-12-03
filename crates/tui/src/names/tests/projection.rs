use super::*;
use crate::Ui;
use bruh_core::{Agent, Event, Registry, ToolCtx, driver};

fn agent(store: &LocalStore, path: &Path) -> Agent {
    let provider = bruh_core::mock::Mock::new(serde_json::from_str(r#"{"steps":[]}"#).unwrap());
    let writer = store
        .create(
            path,
            &Meta {
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: path.parent().unwrap().display().to_string(),
            },
        )
        .unwrap();
    Agent::new(
        Arc::new(provider),
        Registry::new(),
        ToolCtx {
            cwd: path.parent().unwrap().to_path_buf(),
        },
    )
    .with_session(writer)
}

fn ui(agent: &Agent, store: Arc<LocalStore>) -> Ui {
    let mut ui = crate::tests::ui(false);
    ui.inbox = Arc::new(agent.inbox());
    ui.commands = Arc::new(agent.commands());
    ui.opts.sessions = Some(store.clone());
    ui.name_saves = Saves::new(Some(store));
    ui
}

fn changed(ui: &mut Ui, path: &Path, generation: u64, revision: u64, name: Option<&str>) {
    ui.root_news(
        driver::News::Event(Event::SessionNameChanged {
            path: path.to_path_buf(),
            generation,
            revision,
            name: name.map(str::to_owned),
        }),
        100,
    )
    .unwrap();
}

#[tokio::test]
async fn automatic_names_are_owner_and_revision_guarded_metadata_not_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::new(dir.path()).unwrap());
    let path = dir.path().join("session.jsonl");
    let agent = agent(&store, &path);
    let mut ui = ui(&agent, store);
    let generation = ui.inbox.snapshot().generation;
    ui.input.insert_str("unsent draft");
    let transcript = ui.transcript.render(100);
    let cost = ui.cost;
    changed(
        &mut ui,
        &dir.path().join("other.jsonl"),
        generation,
        10,
        Some("Wrong owner"),
    );
    changed(&mut ui, &path, generation + 1, 11, Some("Wrong generation"));
    assert!(ui.session_name.is_none());
    assert_eq!(ui.session_name_revision, 0);
    changed(&mut ui, &path, generation, 2, Some("Correct owner"));
    assert_eq!(ui.session_name.as_deref(), Some("Correct owner"));
    assert_eq!(ui.session_name_revision, 2);
    assert!(ui.status_line(140).to_string().contains("Correct owner"));
    changed(&mut ui, &path, generation, 1, Some("Older event"));
    changed(&mut ui, &path, generation, 2, Some("Repeated event"));
    assert_eq!(ui.session_name.as_deref(), Some("Correct owner"));
    changed(&mut ui, &path, generation, 3, None);
    assert!(ui.session_name.is_none());
    assert_eq!(ui.session_name_revision, 3);
    assert_eq!(ui.input.text(), "unsent draft");
    assert_eq!(ui.transcript.render(100), transcript);
    assert_eq!(ui.cost.steps, cost.steps);
    assert_eq!(ui.cost.input(), cost.input());
    assert!(ui.running_turn.is_none());
    assert!(ui.turn_started.is_none());
    assert!(agent.items().is_empty());
}

#[tokio::test]
async fn optimistic_manual_names_and_clears_win_over_auto_events_and_confirmed_revisions_stick() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::new(dir.path()).unwrap());
    let path = dir.path().join("session.jsonl");
    let agent = agent(&store, &path);
    let mut ui = ui(&agent, store);
    let generation = ui.inbox.snapshot().generation;
    ui.name_session(Some("First manual".into()));
    ui.name_session(Some("Latest manual".into()));
    changed(&mut ui, &path, generation, 1, Some("Automatic"));
    assert_eq!(ui.session_name.as_deref(), Some("Latest manual"));
    let first = ui.name_saves.rx.recv().await.unwrap();
    assert_eq!(first.revision, Some(1));
    ui.fold_name_saved(first);
    assert_eq!(ui.session_name_revision, 1);
    assert_eq!(ui.session_name.as_deref(), Some("Latest manual"));
    changed(&mut ui, &path, generation, 2, Some("Another automatic"));
    assert_eq!(ui.session_name.as_deref(), Some("Latest manual"));
    let second = ui.name_saves.rx.recv().await.unwrap();
    assert_eq!(second.revision, Some(2));
    ui.fold_name_saved(second);
    assert_eq!(ui.session_name_revision, 2);
    assert!(ui.name_saves.desired(&path).is_none());
    changed(&mut ui, &path, generation, 1, Some("Late automatic"));
    changed(&mut ui, &path, generation, 2, Some("Equal revision"));
    assert_eq!(ui.session_name.as_deref(), Some("Latest manual"));
    ui.name_session(Some("-".into()));
    assert_eq!(ui.name_saves.desired(&path), Some(None));
    changed(&mut ui, &path, generation, 3, Some("Do not undo a clear"));
    assert!(ui.session_name.is_none());
    let clear = ui.name_saves.rx.recv().await.unwrap();
    assert_eq!(clear.revision, Some(3));
    ui.fold_name_saved(clear);
    changed(&mut ui, &path, generation, 2, Some("Older than the clear"));
    changed(&mut ui, &path, generation, 3, Some("Equal to the clear"));
    assert!(ui.session_name.is_none());
    assert_eq!(ui.session_name_revision, 3);
}

#[tokio::test]
async fn initial_name_cache_includes_its_confirmed_storage_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::new(dir.path()).unwrap());
    let path = dir.path().join("session.jsonl");
    let _agent = agent(&store, &path);
    store.rename(&path, 0, Some("Existing name")).unwrap();
    let (name, revision) = crate::sessions::session_name(Some(store), Some(path)).await;
    assert_eq!(name.as_deref(), Some("Existing name"));
    assert_eq!(revision, 1);
}
