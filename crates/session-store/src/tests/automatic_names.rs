use super::*;

fn state(name: Option<&str>, revision: u64, turn: u64) -> AutoNameState {
    AutoNameState {
        name: name.map(str::to_owned),
        revision,
        attempted_through_human_turn: turn,
    }
}

#[test]
fn claims_are_durable_cas_without_public_revision_or_journal_changes() {
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("a concrete task")).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let before = fingerprint(&path).unwrap();
    let original = store.metadata(&path).unwrap();
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(None, 0, 0))
    );
    assert!(store.claim_automatic_name(&path, 0, 0).unwrap().is_none());
    assert!(
        store
            .save_automatic_name(&path, 0, 0, "not claimed")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.claim_automatic_name(&path, 0, 1).unwrap(),
        Some(state(None, 0, 1))
    );
    assert!(store.claim_automatic_name(&path, 0, 1).unwrap().is_none());
    assert!(store.claim_automatic_name(&path, 0, 0).unwrap().is_none());
    assert_eq!(store.metadata(&path).unwrap().revision, 0);

    let named = store
        .save_automatic_name(&path, 0, 1, "  Concrete task  ")
        .unwrap()
        .unwrap();
    assert_eq!(
        (named.name.as_deref(), named.revision),
        (Some("Concrete task"), 1)
    );
    assert_eq!(named.activity, original.activity);
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(Some("Concrete task"), 1, 1))
    );
    assert!(store.claim_automatic_name(&path, 0, 2).unwrap().is_none());
    assert_eq!(
        store.claim_automatic_name(&path, 1, 4).unwrap(),
        Some(state(Some("Concrete task"), 1, 4))
    );
    let unchanged = store
        .save_automatic_name(&path, 1, 4, "Concrete task")
        .unwrap()
        .unwrap();
    assert_eq!(
        unchanged.revision, 1,
        "an equal title is not a public rename"
    );
    assert_eq!(
        store.claim_automatic_name(&path, 1, 7).unwrap(),
        Some(state(Some("Concrete task"), 1, 7))
    );
    assert!(
        store
            .save_automatic_name(&path, 1, 4, "late older attempt")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .save_automatic_name(&path, 1, 8, "unclaimed future attempt")
            .unwrap()
            .is_none()
    );
    let changed = store
        .save_automatic_name(&path, 1, 7, "More specific task")
        .unwrap()
        .unwrap();
    assert_eq!(
        (changed.name.as_deref(), changed.revision),
        (Some("More specific task"), 2)
    );
    assert!(
        store
            .save_automatic_name(&path, 1, 7, "duplicate old save")
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(fingerprint(&path).unwrap() == before);
}

#[test]
fn manual_rename_and_clear_pin_even_an_unnamed_session_and_reject_late_results() {
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    store.rename(&path, 0, Some("Manual choice")).unwrap();
    assert!(store.automatic_name_state(&path).unwrap().is_none());
    assert!(
        store
            .save_automatic_name(&path, 0, 1, "late automatic result")
            .unwrap()
            .is_none()
    );
    assert!(store.claim_automatic_name(&path, 1, 2).unwrap().is_none());
    store.rename(&path, 1, None).unwrap();
    assert_eq!(store.metadata(&path).unwrap().name, None);
    assert!(store.automatic_name_state(&path).unwrap().is_none());
    assert!(store.claim_automatic_name(&path, 2, 3).unwrap().is_none());

    let path = path.with_file_name("clear-unnamed.jsonl");
    drop(store.create(&path, &meta("project")).unwrap());
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    store.rename(&path, 0, None).unwrap();
    assert!(store.automatic_name_state(&path).unwrap().is_none());
    assert!(
        store
            .save_automatic_name(&path, 0, 1, "late unnamed result")
            .unwrap()
            .is_none()
    );

    let path = path.with_file_name("clear-automatic.jsonl");
    drop(store.create(&path, &meta("project")).unwrap());
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    store
        .save_automatic_name(&path, 0, 1, "Automatic title")
        .unwrap()
        .unwrap();
    store.claim_automatic_name(&path, 1, 4).unwrap().unwrap();
    store.rename(&path, 1, None).unwrap();
    assert!(store.automatic_name_state(&path).unwrap().is_none());
    assert!(
        store
            .save_automatic_name(&path, 1, 4, "late replacement")
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_connections_cannot_claim_the_same_human_turn_twice() {
    let (dir, first, path) = setup();
    drop(first.create(&path, &meta("project")).unwrap());
    let second = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let handles: Vec<_> = [&first, &second]
            .into_iter()
            .map(|store| {
                let path = &path;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    store.claim_automatic_name(path, 0, 1).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|state| state.is_some()).count(), 1);
    });
    assert_eq!(
        first.automatic_name_state(&path).unwrap(),
        Some(state(None, 0, 1))
    );
    assert_eq!(second.metadata(&path).unwrap().revision, 0);
}

#[test]
fn concurrent_manual_and_automatic_saves_share_the_public_revision_cas() {
    let (dir, automatic, path) = setup();
    drop(automatic.create(&path, &meta("project")).unwrap());
    automatic
        .claim_automatic_name(&path, 0, 1)
        .unwrap()
        .unwrap();
    let manual = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let auto = scope.spawn(|| {
            start.wait();
            automatic
                .save_automatic_name(&path, 0, 1, "Automatic title")
                .unwrap()
        });
        let human = scope.spawn(|| {
            start.wait();
            manual.rename(&path, 0, Some("Manual title"))
        });
        let auto = auto.join().unwrap();
        let human = human.join().unwrap();
        assert_ne!(
            auto.is_some(),
            human.is_ok(),
            "exactly one matching revision can change"
        );
        let info = automatic.metadata(&path).unwrap();
        assert_eq!(info.revision, 1);
        if human.is_ok() {
            assert_eq!(info.name.as_deref(), Some("Manual title"));
            assert!(automatic.automatic_name_state(&path).unwrap().is_none());
        } else {
            assert_eq!(info.name.as_deref(), Some("Automatic title"));
            assert_eq!(
                automatic.automatic_name_state(&path).unwrap(),
                Some(state(Some("Automatic title"), 1, 1))
            );
        }
    });
}

#[test]
fn automatic_state_survives_appends_reconciliation_missing_files_and_reopening() {
    let (dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("task")).unwrap();
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    store
        .save_automatic_name(&path, 0, 1, "Task")
        .unwrap()
        .unwrap();
    store.claim_automatic_name(&path, 1, 4).unwrap().unwrap();
    writer.append(&Item::assistant("later answer")).unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(Some("Task"), 1, 4))
    );
    drop(writer);
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(Some("Task"), 1, 4))
    );
    let moved = path.with_extension("away");
    std::fs::rename(&path, &moved).unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    assert!(store.automatic_name_state(&path).unwrap().is_none());
    assert!(store.claim_automatic_name(&path, 1, 7).unwrap().is_none());
    assert!(
        store
            .save_automatic_name(&path, 1, 4, "Missing session")
            .unwrap()
            .is_none()
    );
    std::fs::rename(&moved, &path).unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(Some("Task"), 1, 4))
    );
    store.rename(&path, 1, None).unwrap();
    store
        .open(&path)
        .unwrap()
        .append(&Item::user("another turn"))
        .unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    assert!(
        store.automatic_name_state(&path).unwrap().is_none(),
        "observe upserts cannot unpin a manual clear"
    );
}

#[test]
fn schema_two_migration_pins_existing_names_and_enables_existing_unnamed_sessions() {
    let (dir, store, named) = setup();
    let unnamed = named.with_file_name("unnamed.jsonl");
    let cleared = named.with_file_name("cleared.jsonl");
    for path in [&named, &unnamed, &cleared] {
        store
            .create(path, &meta("project"))
            .unwrap()
            .append(&Item::user("saved task"))
            .unwrap();
    }
    let original = store
        .rename(&named, 0, Some("Existing manual title"))
        .unwrap();
    store.rename(&cleared, 0, None).unwrap();
    let bytes = std::fs::read(&named).unwrap();
    store
        .db()
        .unwrap()
        .execute_batch(
            "ALTER TABLE sessions DROP COLUMN auto_name_enabled;
         ALTER TABLE sessions DROP COLUMN auto_name_turn;
         PRAGMA user_version=2;",
        )
        .unwrap();
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let version: u32 = store
        .db()
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 4);
    assert!(store.automatic_name_state(&named).unwrap().is_none());
    assert_eq!(store.metadata(&named).unwrap().name, original.name);
    assert_eq!(store.metadata(&named).unwrap().revision, original.revision);
    assert_eq!(
        store.automatic_name_state(&unnamed).unwrap(),
        Some(state(None, 0, 0))
    );
    // Before this schema, an unnamed row cannot reveal whether it was cleared.
    assert_eq!(
        store.automatic_name_state(&cleared).unwrap(),
        Some(state(None, 1, 0))
    );
    assert_eq!(std::fs::read(&named).unwrap(), bytes);
    assert!(store.reconcile().unwrap().is_empty());
    assert!(store.automatic_name_state(&named).unwrap().is_none());
    store.claim_automatic_name(&unnamed, 0, 1).unwrap().unwrap();
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    assert_eq!(
        store.automatic_name_state(&unnamed).unwrap(),
        Some(state(None, 0, 1))
    );
}

#[test]
fn invalid_names_cursors_and_schema_values_never_change_automatic_state() {
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    assert!(store.claim_automatic_name(&path, u64::MAX, 1).is_err());
    assert!(store.claim_automatic_name(&path, 0, u64::MAX).is_err());
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    for name in ["", " ", "bad\nname", &"x".repeat(257)] {
        assert!(store.save_automatic_name(&path, 0, 1, name).is_err());
        assert!(store.rename(&path, 0, Some(name)).is_err());
    }
    assert!(
        store
            .save_automatic_name(&path, u64::MAX, 1, "valid")
            .is_err()
    );
    assert!(
        store
            .save_automatic_name(&path, 0, u64::MAX, "valid")
            .is_err()
    );
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(None, 0, 1))
    );
    let db = store.db().unwrap();
    for assignment in [
        "auto_name_turn=-1",
        "auto_name_turn=1.5",
        "auto_name_enabled=2",
    ] {
        assert!(
            db.execute_batch(&format!("UPDATE sessions SET {assignment}"))
                .is_err()
        );
    }
    drop(db);
    assert_eq!(
        store.automatic_name_state(&path).unwrap(),
        Some(state(None, 0, 1))
    );
}

#[test]
fn absent_and_deferred_sessions_never_become_eligible_or_create_a_journal() {
    let (_dir, store, path) = setup();
    let store: Arc<dyn SessionStore> = Arc::new(store);
    let (mut writer, deferred) =
        bruh_core::session_store::deferred(store, path.clone(), meta("project"));
    assert!(deferred.automatic_name_state(&path).unwrap().is_none());
    assert!(
        deferred
            .claim_automatic_name(&path, 0, 1)
            .unwrap()
            .is_none()
    );
    assert!(
        deferred
            .save_automatic_name(&path, 0, 1, "uncreated")
            .unwrap()
            .is_none()
    );
    assert!(!path.exists());
    assert!(!writer.created());
    writer.append(&Item::user("first accepted input")).unwrap();
    assert_eq!(
        deferred.automatic_name_state(&path).unwrap(),
        Some(state(None, 0, 0))
    );
    assert_eq!(
        deferred.claim_automatic_name(&path, 0, 1).unwrap(),
        Some(state(None, 0, 1))
    );
}

#[test]
fn jsonl_hooks_are_unsupported_without_requests_or_extra_files() {
    let home = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(home.path()).unwrap();
    let path = home.path().join("sessions/unnamed.jsonl");
    for exists in [false, true] {
        if exists {
            store
                .create(&path, &meta("project"))
                .unwrap()
                .append(&Item::user("task"))
                .unwrap();
        }
        assert!(store.automatic_name_state(&path).unwrap().is_none());
        assert!(store.claim_automatic_name(&path, 0, 1).unwrap().is_none());
        assert!(
            store
                .save_automatic_name(&path, 0, 1, "unsupported")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            std::fs::read_dir(home.path().join("sessions"))
                .unwrap()
                .count(),
            usize::from(exists)
        );
    }
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1);
}

#[test]
fn a_fork_starts_automatically_eligible_without_inheriting_the_source_name() {
    let (_dir, store, source) = setup();
    let mut writer = store.create(&source, &meta("project")).unwrap();
    writer.append(&Item::user("source task")).unwrap();
    store.rename(&source, 0, Some("Source title")).unwrap();
    let prefix = store.load(&source).unwrap().records;
    let destination = source.with_file_name("fork.jsonl");
    let provenance = ForkProvenance {
        source_id: "source".into(),
        source_agent: None,
        source_incarnation: "incarnation".into(),
        source_generation: 0,
        source_publication: 1,
        record_count: prefix.len(),
        request_id: None,
        effort: None,
    };
    let forked = fork(&store, &destination, &meta("project"), &prefix, &provenance).unwrap();
    assert_eq!(
        store.automatic_name_state(&destination).unwrap(),
        Some(state(None, 0, 0))
    );
    assert_eq!(
        store.context_measurement_start(&destination).unwrap(),
        prefix.len()
    );
    assert_eq!(
        store.metadata(&source).unwrap().name.as_deref(),
        Some("Source title")
    );
    assert!(store.automatic_name_state(&source).unwrap().is_none());
    assert_eq!(forked.loaded.records, prefix);
}
