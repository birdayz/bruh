use super::*;
use crate::provider::Instance;
use crate::session::{Loaded, Meta};
use crate::session_store::{SessionInfo, SessionPage, SessionQuery, SessionStore};
use std::sync::Barrier;
use tokio::sync::Notify;

#[derive(Default)]
struct SavedEffort {
    provider: Option<ProviderId>,
    effort: Option<String>,
    fail: bool,
    gate: Option<(Arc<Notify>, Arc<Barrier>)>,
    context_start: usize,
    records: Option<Vec<SessionRecord>>,
}

impl SessionStore for SavedEffort {
    fn create(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        unimplemented!()
    }
    fn open(&self, _: &Path) -> Result<Box<dyn SessionWriter>> {
        Ok(Box::new(RecordingSession::default()))
    }
    fn load(&self, path: &Path) -> Result<Loaded> {
        let records = self
            .records
            .clone()
            .unwrap_or_else(|| vec![SessionRecord::Item(Item::user("saved history"))]);
        Ok(Loaded {
            meta: self.metadata(path)?.meta,
            items: records
                .iter()
                .filter_map(|record| match record {
                    SessionRecord::Item(item) => Some(item.clone()),
                    _ => None,
                })
                .collect(),
            usage: records
                .iter()
                .filter_map(|record| match record {
                    SessionRecord::Usage(sample) => Some(sample.usage),
                    _ => None,
                })
                .collect(),
            records,
            auxiliary: vec![],
        })
    }
    fn list(&self, _: &SessionQuery) -> Result<SessionPage> {
        unimplemented!()
    }
    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        Ok(SessionInfo {
            path: path.into(),
            name: None,
            meta: Meta {
                provider: self
                    .provider
                    .clone()
                    .unwrap_or_else(|| ProviderId::default_instance("script")),
                model: "saved-model".into(),
                cwd: "/tmp".into(),
            },
            activity: 0,
            revision: 0,
        })
    }
    fn saved_effort(&self, _: &Path) -> Result<Option<String>> {
        if let Some((entered, release)) = &self.gate {
            entered.notify_one();
            release.wait();
        }
        anyhow::ensure!(!self.fail, "saved effort metadata is invalid");
        Ok(self.effort.clone())
    }
    fn context_measurement_start(&self, _: &Path) -> Result<usize> {
        Ok(self.context_start)
    }
    fn rename(&self, _: &Path, _: u64, _: Option<&str>) -> Result<SessionInfo> {
        unimplemented!()
    }
    fn reconcile(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

#[test]
fn saved_effort_is_optional_and_deferred_views_preserve_the_backend_hook() {
    assert_eq!(
        NameStore::default()
            .saved_effort(Path::new("ordinary"))
            .unwrap(),
        None
    );
    let store = Arc::new(SavedEffort {
        effort: Some("high".into()),
        context_start: 7,
        ..SavedEffort::default()
    });
    let meta = store.metadata(Path::new("recording")).unwrap().meta;
    let (_writer, view) =
        crate::session_store::deferred(store, "/nonexistent-bruh-test/unsaved".into(), meta);
    assert_eq!(
        view.saved_effort(Path::new("recording"))
            .unwrap()
            .as_deref(),
        Some("high")
    );
    assert_eq!(
        NameStore::default()
            .context_measurement_start(Path::new("ordinary"))
            .unwrap(),
        0
    );
    assert_eq!(
        view.context_measurement_start(Path::new("recording"))
            .unwrap(),
        7
    );
}

#[tokio::test]
async fn resume_restores_saved_explicit_effort_and_ordinary_none() {
    for effort in [None, Some("high".into())] {
        let script = Script::new(vec![]);
        let mut source = agent(script.clone());
        source.set_effort(Some("old-effort".into())).unwrap();
        source.set_session_store(Some(Arc::new(SavedEffort {
            effort: effort.clone(),
            fail: false,
            ..SavedEffort::default()
        })));
        let snapshots = source.snapshots();
        let before = snapshots.capture().unwrap();
        let (tx, _rx) = crate::event::channel();
        let outcome = source
            .apply_action(
                &PendingAction {
                    id: 1,
                    generation: source.inbox.generation(),
                    action: Action::Resume("recording".into()),
                    running: true,
                },
                &tx,
            )
            .await
            .unwrap();
        let ActionOutcome::Resumed(resumed) = outcome else {
            panic!("wrong outcome")
        };
        assert_eq!(
            resumed.selection.settings.provider,
            ProviderId::default_instance("script")
        );
        assert_eq!(resumed.selection.settings.model, "saved-model");
        assert_eq!(resumed.selection.settings.effort, effort);
        let after = snapshots.capture().unwrap();
        assert_eq!(after.settings.effort, effort);
        assert_eq!(after.settings.model, "saved-model");
        assert_eq!(after.session_path, Some("recording".into()));
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!(script.requests(), 0, "resume launched inference");
        // The same-session path also reads saved metadata, while retaining the
        // existing records rather than reopening a writer.
        source.set_effort(Some("temporary-effort".into())).unwrap();
        source
            .apply_action(
                &PendingAction {
                    id: 2,
                    generation: source.inbox.generation(),
                    action: Action::Resume("recording".into()),
                    running: true,
                },
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(source.effort(), effort.as_deref());
        assert_eq!(source.items(), [Item::user("saved history")]);
    }
}

#[tokio::test]
async fn same_type_instances_survive_selection_snapshots_and_session_resume() {
    let first: Arc<dyn Provider> = Arc::new(Instance::new("first".into(), Script::new(vec![])));
    let second: Arc<dyn Provider> = Arc::new(Instance::new("second".into(), Script::new(vec![])));
    let mut source = Agent::new(
        first.clone(),
        Registry::new(),
        ToolCtx { cwd: "/tmp".into() },
    );
    let mut providers = Providers::new();
    providers.register(first.clone()).register(second.clone());
    source.set_providers(providers);
    let snapshots = source.snapshots();
    let initial = snapshots.capture().unwrap();
    let (tx, _rx) = crate::event::channel();
    let outcome = source
        .apply_action(
            &PendingAction {
                id: 1,
                generation: source.inbox.generation(),
                action: Action::Select {
                    provider: second.id(),
                    model: "test-model".into(),
                    effort: None,
                },
                running: true,
            },
            &tx,
        )
        .await
        .unwrap();
    let ActionOutcome::Selection(selection) = outcome else {
        panic!("wrong outcome")
    };
    assert_eq!(initial.settings.provider, first.id());
    assert_eq!(selection.settings.provider, second.id());
    assert_eq!(source.provider_id(), second.id());
    assert_eq!(snapshots.capture().unwrap().settings.provider, second.id());
    assert_eq!(
        source.inbox().snapshot().settings.unwrap().provider,
        second.id()
    );

    for provider in [first, second] {
        source.set_session_store(Some(Arc::new(SavedEffort {
            provider: Some(provider.id()),
            effort: Some("saved-effort".into()),
            ..SavedEffort::default()
        })));
        let outcome = source
            .apply_action(
                &PendingAction {
                    id: 2,
                    generation: source.inbox.generation(),
                    action: Action::Resume("recording".into()),
                    running: true,
                },
                &tx,
            )
            .await
            .unwrap();
        let ActionOutcome::Resumed(resumed) = outcome else {
            panic!("wrong outcome")
        };
        assert_eq!(resumed.selection.settings.provider, provider.id());
        assert_eq!(source.provider_id(), provider.id());
        let captured = snapshots.capture().unwrap();
        assert_eq!(captured.settings.provider, provider.id());
        assert_eq!(captured.settings.effort.as_deref(), Some("saved-effort"));
    }
}

#[tokio::test]
async fn session_resume_never_falls_back_to_another_instance_of_the_same_type() {
    let mut source = agent(Script::new(vec![]));
    source.set_session_store(Some(Arc::new(SavedEffort {
        provider: Some(ProviderId::new("script", "missing")),
        ..SavedEffort::default()
    })));
    let snapshots = source.snapshots();
    let before = snapshots.capture().unwrap();
    let (tx, _rx) = crate::event::channel();
    let error = source
        .apply_action(
            &PendingAction {
                id: 1,
                generation: source.inbox.generation(),
                action: Action::Resume("recording".into()),
                running: true,
            },
            &tx,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("script/missing"));
    let after = snapshots.capture().unwrap();
    assert_eq!(after.settings, before.settings);
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.session_path, before.session_path);
}

#[tokio::test]
async fn failed_saved_effort_read_does_not_replace_the_live_session() {
    let mut source = agent(Script::new(vec![]));
    source.seed_history(vec![Item::user("current history")]);
    source.set_effort(Some("current-effort".into())).unwrap();
    source.set_session_store(Some(Arc::new(SavedEffort {
        effort: None,
        fail: true,
        ..SavedEffort::default()
    })));
    let snapshots = source.snapshots();
    let before = snapshots.capture().unwrap();
    let (tx, _rx) = crate::event::channel();
    let error = source
        .apply_action(
            &PendingAction {
                id: 1,
                generation: source.inbox.generation(),
                action: Action::Resume("recording".into()),
                running: true,
            },
            &tx,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("saved effort metadata is invalid")
    );
    let after = snapshots.capture().unwrap();
    assert_eq!(after.records, before.records);
    assert_eq!(after.settings, before.settings);
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.incarnation, before.incarnation);
    assert_eq!(after.publication, before.publication);
    assert_eq!(after.session_path, None);
}

#[tokio::test]
async fn same_session_reload_keeps_controls_accepted_during_saved_effort_io() {
    struct Facts;
    impl crate::plugin::SessionPlugin for Facts {
        fn on_record(
            &mut self,
            _: &SessionRecord,
            _: &mut crate::plugin::SessionCx<'_>,
        ) -> Result<()> {
            Ok(())
        }
    }
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Barrier::new(2));
    let mut source = agent(Script::new(vec![]))
        .with_session(Box::new(RecordingSession::default()))
        .with_plugin("facts", |host| host.on_record(|| Facts))
        .unwrap();
    source.seed_history(vec![Item::user("current history")]);
    source.set_session_store(Some(Arc::new(SavedEffort {
        effort: Some("high".into()),
        fail: false,
        gate: Some((entered.clone(), release.clone())),
        ..SavedEffort::default()
    })));
    let inbox = source.inbox();
    let snapshots = source.snapshots();
    let before = snapshots.capture().unwrap();
    let mut changes = source.commands().subscribe();
    let (tx, _rx) = crate::event::channel();
    let action = PendingAction {
        id: 1,
        generation: before.generation,
        action: Action::Resume("recording".into()),
        running: true,
    };
    let mut reload = Box::pin(source.apply_action(&action, &tx));
    tokio::select! {
        _ = entered.notified() => {},
        result = &mut reload => panic!("metadata did not wait: {result:?}"),
    }
    let fact =
        crate::plugin::PluginRecord::new("facts", 1, serde_json::json!("accepted during IO"));
    let mut control = crate::plugin::PluginControl::new(vec![fact.clone()], false, "");
    control.owner = "facts".into();
    control.generation = before.generation;
    inbox.push_control(control);
    while snapshots.capture().unwrap().record_count() != 2 {
        tokio::select! {
            result = &mut reload => panic!("reload completed before release: {result:?}"),
            result = changes.changed() => result.unwrap(),
        }
    }
    let during = snapshots.capture().unwrap();
    assert_eq!(during.generation, before.generation);
    assert_eq!(
        during.records.last(),
        Some(&SessionRecord::Plugin(fact.clone()))
    );
    release.wait();
    reload.await.unwrap();
    let after = snapshots.capture().unwrap();
    assert_eq!(after.record_count(), 2);
    assert_eq!(after.records.last(), Some(&SessionRecord::Plugin(fact)));
    assert_eq!(after.generation, before.generation + 1);
    assert_eq!(after.settings.effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn resume_context_measurement_uses_only_own_main_usage_after_the_cutoff() {
    let inherited = SessionRecord::Usage(
        Usage {
            input: 100,
            output: 10,
            ..Usage::default()
        }
        .into(),
    );
    let own = SessionRecord::Usage(
        Usage {
            input: 200,
            output: 20,
            ..Usage::default()
        }
        .into(),
    );
    let item = SessionRecord::Item(Item::user("saved history"));
    for (cutoff, records, expected, expected_steps) in [
        (0, vec![inherited.clone(), item.clone()], Some(100), 1),
        (2, vec![inherited.clone(), item.clone()], None, 1),
        (
            2,
            vec![inherited.clone(), item.clone(), own.clone()],
            Some(200),
            2,
        ),
        (
            2,
            vec![
                inherited.clone(),
                item.clone(),
                SessionRecord::AuxiliaryUsage(
                    Usage {
                        input: 999,
                        output: 30,
                        ..Usage::default()
                    }
                    .into(),
                ),
            ],
            None,
            2,
        ),
        (
            2,
            vec![
                inherited,
                item,
                own,
                SessionRecord::Compacted(vec![Item::user("saved history")]),
            ],
            None,
            2,
        ),
    ] {
        let mut source = agent(Script::new(vec![]));
        source.set_session_store(Some(Arc::new(SavedEffort {
            context_start: cutoff,
            records: Some(records),
            ..SavedEffort::default()
        })));
        let (tx, _rx) = crate::event::channel();
        let outcome = source
            .apply_action(
                &PendingAction {
                    id: 1,
                    generation: source.inbox.generation(),
                    action: Action::Resume("recording".into()),
                    running: true,
                },
                &tx,
            )
            .await
            .unwrap();
        let ActionOutcome::Resumed(resumed) = outcome else {
            panic!("wrong outcome")
        };
        assert_eq!(resumed.context_measured, expected.is_some());
        assert_eq!(source.last_input_tokens(), expected);
        assert_eq!(
            source.cost().steps,
            expected_steps,
            "inherited costs were erased"
        );
        assert!(source.cost().context >= 100, "historical level was zeroed");
        assert_eq!(resumed.cost.context, source.cost().context);
    }
}

#[tokio::test]
async fn a_context_cutoff_beyond_the_history_rejects_before_installation() {
    let mut source = agent(Script::new(vec![]));
    source.seed_history(vec![Item::user("current history")]);
    source.set_session_store(Some(Arc::new(SavedEffort {
        context_start: 2,
        ..SavedEffort::default()
    })));
    let snapshots = source.snapshots();
    let before = snapshots.capture().unwrap();
    let (tx, _rx) = crate::event::channel();
    let error = source
        .apply_action(
            &PendingAction {
                id: 1,
                generation: source.inbox.generation(),
                action: Action::Resume("recording".into()),
                running: true,
            },
            &tx,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cutoff exceeds the session history")
    );
    let after = snapshots.capture().unwrap();
    assert_eq!(after.records, before.records);
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.incarnation, before.incarnation);
    assert_eq!(after.publication, before.publication);
}
