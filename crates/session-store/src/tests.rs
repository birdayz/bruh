use super::*;
use crate::journal::{Journal, Record};
use bruh_core::session::{AuxiliaryCall, InUse, PostCommitError};
use bruh_core::{Cost, Item, Usage};

mod automatic_names;
mod automatic_names_contention;
#[cfg(target_os = "linux")]
mod inherited_leases;

fn meta(project: &str) -> Meta {
    Meta {
        provider: ProviderId::new("fixture", "default"),
        model: "model".into(),
        cwd: project.into(),
    }
}
fn setup() -> (tempfile::TempDir, LocalStore, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let path = store.0.sessions.join("one.jsonl");
    (dir, store, path)
}

fn unregistered(path: impl AsRef<Path>, meta: &Meta) -> Result<Journal> {
    Journal::create(private_file(path.as_ref())?, meta)
}

#[test]
fn metadata_names_are_durable_revisioned_and_do_not_touch_the_journal() {
    let (dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("hello")).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let fp = fingerprint(&path).unwrap();
    let original = store.metadata(&path).unwrap();
    let named = store
        .rename(&path, original.revision, Some("  investigate cache  "))
        .unwrap();
    assert_eq!(named.name.as_deref(), Some("investigate cache"));
    assert_eq!(named.activity, original.activity);
    assert_eq!(named.revision, 1);
    assert!(store.rename(&path, 0, Some("stale edit")).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(fingerprint(&path).unwrap() == fp);
    writer.append(&Item::assistant("answer")).unwrap();
    assert_eq!(store.metadata(&path).unwrap().revision, 1);
    drop(writer);
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    assert_eq!(store.metadata(&path).unwrap().name, named.name);
    assert_eq!(store.rename(&path, 1, None).unwrap().name, None);
}

#[test]
fn catalog_stores_structured_identity_and_upgrades_without_changing_the_instance() {
    let (dir, store, path) = setup();
    let mut meta = meta("project");
    meta.provider = ProviderId::new("fixture", "secondary");
    drop(store.create(&path, &meta).unwrap());
    let named = store.rename(&path, 0, Some("keep this instance")).unwrap();
    let encoded: String = store
        .db()
        .unwrap()
        .query_row("SELECT provider FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
        serde_json::json!({"type":"fixture","name":"secondary"})
    );
    store
        .db()
        .unwrap()
        .execute_batch("PRAGMA user_version=3;")
        .unwrap();
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let reopened = store.metadata(&path).unwrap();
    assert_eq!(reopened.meta.provider, meta.provider);
    assert_eq!(reopened.name, named.name);
    assert_eq!(reopened.revision, named.revision);
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions[0]
            .meta
            .provider,
        meta.provider
    );
    let version: u32 = store
        .db()
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 4);
}

#[test]
fn catalog_rejects_bare_or_incomplete_provider_identities_without_resetting_state() {
    for invalid in [
        "fixture",
        r#""fixture""#,
        r#"{"type":"fixture"}"#,
        r#"{"type":"fixture","name":3}"#,
    ] {
        let (dir, store, path) = setup();
        drop(store.create(&path, &meta("project")).unwrap());
        store.rename(&path, 0, Some("keep my metadata")).unwrap();
        store
            .db()
            .unwrap()
            .execute("UPDATE sessions SET provider=?1", [invalid])
            .unwrap();
        assert!(store.metadata(&path).is_err(), "{invalid}");
        assert!(store.list(&SessionQuery::default()).is_err(), "{invalid}");
        store
            .db()
            .unwrap()
            .execute_batch("PRAGMA user_version=3;")
            .unwrap();
        drop(store);
        let error = LocalStore::new(&dir.path().join(".bruh")).err().unwrap();
        assert!(
            error.to_string().contains("structured {type,name}"),
            "{error:#}"
        );
        let db = Connection::open(dir.path().join(".bruh/state.sqlite")).unwrap();
        let (provider, name): (String, String) = db
            .query_row("SELECT provider,name FROM sessions", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(provider, invalid);
        assert_eq!(name, "keep my metadata");
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            3
        );
    }
}

#[test]
fn invalid_names_and_overflowing_revisions_do_not_change_metadata() {
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    for name in ["", " ", "a\nb", "a\x1bb", &"x".repeat(257)] {
        assert!(store.rename(&path, 0, Some(name)).is_err(), "{name:?}");
    }
    assert!(
        store
            .rename(&path, u64::MAX, Some("invalid revision"))
            .is_err()
    );
    assert_eq!(store.metadata(&path).unwrap().revision, 0);
    assert_eq!(
        store
            .rename(&path, 0, Some("🦀 修复"))
            .unwrap()
            .name
            .as_deref(),
        Some("🦀 修复")
    );
}

#[test]
fn full_load_preserves_projection_usage_opaque_and_auxiliary() {
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("old text")).unwrap();
    writer
        .append(&Item::Reasoning {
            text: "reason".into(),
            opaque: Some(bruh_core::Opaque::new(
                "fixture",
                "model",
                serde_json::json!({"state":"opaque"}),
            )),
        })
        .unwrap();
    let usage = Usage {
        input: 20,
        output: 5,
        ..Default::default()
    };
    writer.append_usage(&usage).unwrap();
    let aux = AuxiliaryCall {
        purpose: "compact".into(),
        provider: ProviderId::new("fixture", "default"),
        model: "model".into(),
        system_bytes: 3,
        request: Default::default(),
        elapsed_ms: 1,
        outcome: bruh_core::session::AuxiliaryOutcome::Completed {
            response: Default::default(),
            usage,
        },
    };
    writer.append_auxiliary(&aux).unwrap();
    writer.append_compaction(&[Item::user("summary")]).unwrap();
    writer.append(&Item::assistant("suffix")).unwrap();
    let loaded = store.load(&path).unwrap();
    let expected = load(&path).unwrap();
    assert_eq!(
        serde_json::to_value(&loaded.items).unwrap(),
        serde_json::to_value(&expected.items).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&loaded.usage).unwrap(),
        serde_json::to_value(&expected.usage).unwrap()
    );
    assert_eq!(loaded.auxiliary.len(), 1);
    let mut cost = Cost::default();
    for u in loaded.usage {
        cost.record(u);
    }
    let mut expected = Cost::default();
    expected.record(usage);
    assert_eq!(
        serde_json::to_value(cost).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn exclusive_writer_lease_and_non_destructive_create() {
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("do not truncate")).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let other = LocalStore::new(store.0.sessions.parent().unwrap()).unwrap();
    // Held elsewhere is its own error, which a frontend can tell apart.
    let held = |error: anyhow::Error| error.chain().any(|e| e.is::<InUse>());
    assert!(held(other.open(&path).err().unwrap()));
    assert!(held(other.open_and_load(&path).err().unwrap()));
    assert!(other.load(&path).is_ok(), "reading takes no lease");
    assert!(other.create(&path, &meta("other")).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    drop(writer);
    let mut next = other.open(&path).unwrap();
    next.append(&Item::assistant("continued")).unwrap();
    assert_eq!(store.load(&path).unwrap().items.len(), 2);
}

#[test]
fn unregistered_current_journals_are_discovered_and_missing_names_are_retained() {
    let (_dir, store, path) = setup();
    let mut old = unregistered(&path, &meta("old project")).unwrap();
    old.append(&Record::Item(Item::user("old log").into()))
        .unwrap();
    drop(old);
    let bytes = std::fs::read(&path).unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    store.rename(&path, 0, Some("keep my name")).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    std::fs::remove_file(&path).unwrap();
    store.reconcile().unwrap();
    assert!(
        store
            .list(&SessionQuery::default())
            .unwrap()
            .sessions
            .is_empty()
    );
    assert_eq!(
        store.metadata(&path).unwrap().name.as_deref(),
        Some("keep my name")
    );
    std::fs::write(&path, bytes).unwrap();
    store.reconcile().unwrap();
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    assert_eq!(store.metadata(&path).unwrap().revision, 1);
}

#[test]
fn malformed_headers_are_reported_but_torn_record_tails_are_recoverable() {
    let (_dir, store, path) = setup();
    std::fs::write(store.0.sessions.join("bad.jsonl"), "not a header\n").unwrap();
    let mut old = unregistered(&path, &meta("project")).unwrap();
    old.append(&Record::Item(Item::user("survives").into()))
        .unwrap();
    drop(old);
    use std::io::Write;
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"kind\":\"item\"")
        .unwrap();
    assert_eq!(store.reconcile().unwrap().len(), 1);
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    let mut writer = store.open(&path).unwrap();
    writer.append(&Item::assistant("next")).unwrap();
    assert_eq!(store.load(&path).unwrap().items.len(), 2);
    assert!(store.load(&store.0.sessions.join("bad.jsonl")).is_err());
}

#[test]
fn active_turn_keeps_each_journal_barrier_but_observes_catalog_once() {
    for marked in [false, true] {
        use bruh_core::durable::{Fact, Outcome};
        use bruh_core::session::SessionRecord;
        let (_dir, store, path) = setup();
        let mut writer = store.create(&path, &meta("project")).unwrap();
        store.rename(&path, 0, Some("durable name")).unwrap();
        store.db().unwrap().execute_batch(
            "CREATE TABLE observations (bytes INTEGER);\n         CREATE TRIGGER count_observations AFTER UPDATE OF bytes ON sessions BEGIN\n           INSERT INTO observations VALUES (NEW.bytes);\n         END;",
        ).unwrap();
        let observations = || {
            store
                .db()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM observations", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        if marked {
            writer.set_working(true).unwrap();
        }
        let input = Item::user("once");
        HOOK.set(Some(("journal sync", Box::new(|| Ok(())))));
        writer
            .append_records(&[
                SessionRecord::Durable(Fact::TurnStarted),
                SessionRecord::Item(input.clone()),
            ])
            .unwrap();
        assert!(
            HOOK.take().is_none(),
            "accepted input must sync independently"
        );
        assert_eq!(load(&path).unwrap().items, [input]);
        assert_eq!(observations(), 0);
        HOOK.set(Some(("journal sync", Box::new(|| Ok(())))));
        writer.append(&Item::assistant("settled")).unwrap();
        assert!(
            HOOK.take().is_none(),
            "the model response must sync independently"
        );
        assert_eq!(load(&path).unwrap().items.len(), 2);
        assert_eq!(observations(), 0);
        HOOK.set(Some(("journal sync", Box::new(|| Ok(())))));
        writer
            .append_records(&[SessionRecord::Durable(Fact::TurnEnded(Outcome::Done))])
            .unwrap();
        assert!(HOOK.take().is_none(), "turn settlement must sync");
        assert_eq!(observations(), 1);
        assert_eq!(!store.working().unwrap().is_empty(), marked);
        HOOK.set(Some(("journal sync", Box::new(|| Ok(())))));
        writer.append(&Item::assistant("outside the turn")).unwrap();
        assert!(HOOK.take().is_none(), "an idle append must sync");
        assert_eq!(
            observations(),
            2,
            "an owed-work marker does not extend batching"
        );
        if marked {
            writer.set_working(false).unwrap();
        }
        drop(writer);
        assert_eq!(observations(), 2);
        assert_eq!(
            store.metadata(&path).unwrap().name.as_deref(),
            Some("durable name")
        );
    }
}

#[test]
fn reopen_reconciles_activity_if_no_deferred_observation_made_it_to_sqlite() {
    use bruh_core::durable::Fact;
    use bruh_core::session::SessionRecord;
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    store.rename(&path, 0, Some("kept name")).unwrap();
    assert!(store.working().unwrap().is_empty());
    writer.set_working(true).unwrap();
    let read_bytes = || {
        store
            .db()
            .unwrap()
            .query_row("SELECT bytes FROM sessions", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = read_bytes();
    let input = Item::user("must survive");
    writer
        .append_records(&[
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(input.clone()),
        ])
        .unwrap();
    assert_eq!(read_bytes(), before);
    // Force the best-effort close update to fail, leaving the same derived
    // catalog state as a crash without letting this test leak a live lease.
    store.db().unwrap().execute_batch("CREATE TRIGGER missed_batch BEFORE UPDATE OF bytes ON sessions BEGIN SELECT RAISE(ABORT,'not committed'); END;").unwrap();
    drop(writer);
    assert_eq!(read_bytes(), before);
    assert_eq!(
        store.working().unwrap().as_slice(),
        std::slice::from_ref(&path)
    );
    store
        .db()
        .unwrap()
        .execute_batch("DROP TRIGGER missed_batch;")
        .unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    assert!(read_bytes() > before);
    let saved = store.metadata(&path).unwrap();
    assert_eq!(saved.name.as_deref(), Some("kept name"));
    assert_eq!(saved.revision, 1);
    assert_eq!(store.load(&path).unwrap().items, [input]);
    let mut resumed = store.open(&path).unwrap();
    let before_progress = read_bytes();
    resumed.append(&Item::assistant("resumed")).unwrap();
    assert_eq!(
        read_bytes(),
        before_progress,
        "the reopened writer is still within the turn"
    );
    resumed.sync().unwrap();
    assert!(read_bytes() > before_progress);
    assert_eq!(
        store.working().unwrap().as_slice(),
        std::slice::from_ref(&path)
    );
}

#[test]
fn a_failed_journal_append_cannot_publish_its_uncertain_fingerprint_on_close() {
    use bruh_core::durable::Fact;
    use bruh_core::session::SessionRecord;
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    let read_bytes = || {
        store
            .db()
            .unwrap()
            .query_row("SELECT bytes FROM sessions", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = read_bytes();
    writer
        .append_records(&[SessionRecord::Durable(Fact::TurnStarted)])
        .unwrap();
    HOOK.set(Some((
        "journal sync",
        Box::new(|| anyhow::bail!("injected journal sync failure")),
    )));
    let error = writer.append(&Item::user("uncertain tail")).unwrap_err();
    assert!(error.downcast_ref::<PostCommitError>().is_none());
    drop(writer);
    assert_eq!(read_bytes(), before);
}

#[test]
fn pre_write_rejection_preserves_pending_committed_observation() {
    use bruh_core::durable::Fact;
    use bruh_core::plugin::PluginRecord;
    use bruh_core::session::SessionRecord;
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    let read_bytes = || {
        store
            .db()
            .unwrap()
            .query_row("SELECT bytes FROM sessions", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = read_bytes();
    writer
        .append_records(&[SessionRecord::Durable(Fact::TurnStarted)])
        .unwrap();
    let committed = std::fs::read(&path).unwrap();
    assert!(committed.len() as i64 > before);
    assert!(
        writer
            .append_records(&[SessionRecord::Plugin(PluginRecord::new(
                "probe",
                0,
                serde_json::Value::Null,
            ))])
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), committed);
    assert_eq!(read_bytes(), before);
    writer.sync().unwrap();
    assert_eq!(read_bytes(), committed.len() as i64);
}

#[test]
fn metadata_failure_reports_committed_journal_and_reconciliation_repairs_lag() {
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    store.rename(&path, 0, Some("durable name")).unwrap();
    store.db().unwrap().execute_batch("CREATE TRIGGER fail_update BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    let error = writer.append(&Item::user("exactly once")).unwrap_err();
    assert!(
        error.downcast_ref::<PostCommitError>().is_some(),
        "{error:#}"
    );
    assert_eq!(load(&path).unwrap().items.len(), 1);
    store
        .db()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_update;")
        .unwrap();
    store.reconcile().unwrap();
    assert_eq!(
        store.metadata(&path).unwrap().name.as_deref(),
        Some("durable name")
    );
    let indexed: i64 = store
        .db()
        .unwrap()
        .query_row(
            "SELECT bytes FROM sessions WHERE path=?",
            [path_text(&path).unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(indexed, std::fs::metadata(&path).unwrap().len() as i64);
}

#[test]
fn keysets_cover_ties_and_projects_without_duplicates_or_offsets() {
    let (_dir, store, _) = setup();
    for i in 0..123 {
        let path = store.0.sessions.join(format!("{i:03}.jsonl"));
        drop(
            store
                .create(&path, &meta(if i % 2 == 0 { "even" } else { "odd" }))
                .unwrap(),
        );
    }
    store
        .db()
        .unwrap()
        .execute("UPDATE sessions SET activity=7", [])
        .unwrap();
    for (project, expected) in [(None, 123), (Some("even".to_owned()), 62)] {
        let mut q = SessionQuery {
            project,
            limit: 11,
            ..Default::default()
        };
        let mut seen = Vec::new();
        loop {
            let page = store.list(&q).unwrap();
            assert!(page.sessions.len() <= 11);
            seen.extend(page.sessions.into_iter().map(|s| s.path));
            let Some(next) = page.next else { break };
            q.after = Some(next);
        }
        assert_eq!(seen.len(), expected);
        assert!(seen.windows(2).all(|w| w[0] > w[1]));
        let (sql, args) = list_sql(&q).unwrap();
        assert!(!sql.contains("OFFSET"));
        let db = store.db().unwrap();
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let plan = stmt
            .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(
            plan.contains(if q.project.is_some() {
                "sessions_project"
            } else {
                "sessions_recent"
            }),
            "{plan}"
        );
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    }
    let mut q = SessionQuery {
        limit: 1,
        ..Default::default()
    };
    q.after = store.list(&q).unwrap().next;
    q.project = Some("even".into());
    assert!(store.list(&q).is_err());
    q.after = None;
    q.limit = 201;
    assert!(store.list(&q).is_err());
}

#[test]
fn two_connections_cannot_both_commit_the_same_metadata_revision() {
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    let other = LocalStore::new(store.0.sessions.parent().unwrap()).unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b = barrier.clone();
    let p = path.clone();
    let thread = std::thread::spawn(move || {
        b.wait();
        other.rename(&p, 0, Some("second"))
    });
    barrier.wait();
    let first = store.rename(&path, 0, Some("first"));
    let second = thread.join().unwrap();
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(store.metadata(&path).unwrap().revision, 1);
}

#[test]
fn explicit_external_journals_are_reconciled_too() {
    let (dir, store, _) = setup();
    let path = dir.path().join("outside.jsonl");
    drop(store.create(&path, &meta("project")).unwrap());
    store.rename(&path, 0, Some("external")).unwrap();
    let mut old = Journal::open(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap(),
    )
    .map(|(writer, _)| writer)
    .unwrap();
    old.append(&Record::Item(Item::user("external append").into()))
        .unwrap();
    drop(old);
    store.reconcile().unwrap();
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    assert_eq!(
        store.metadata(&path).unwrap().name.as_deref(),
        Some("external")
    );
}

#[test]
fn future_schema_is_rejected_without_resetting_state() {
    let (dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    store.rename(&path, 0, Some("keep")).unwrap();
    store
        .db()
        .unwrap()
        .execute_batch("PRAGMA user_version=99;")
        .unwrap();
    assert!(LocalStore::new(&dir.path().join(".bruh")).is_err());
    assert_eq!(store.metadata(&path).unwrap().name.as_deref(), Some("keep"));
}

#[cfg(unix)]
#[test]
fn database_companions_journals_and_new_directories_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    let root = dir.path().join(".bruh");
    for p in [
        root.join("state.sqlite"),
        root.join("state.sqlite-wal"),
        root.join("state.sqlite-shm"),
        path,
    ] {
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600,
            "{}",
            p.display()
        );
    }
    for p in [root, store.0.sessions.clone()] {
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn a_stale_reconciliation_cannot_overwrite_a_newer_writer_observation() {
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("original")).unwrap());
    let old = fingerprint(&path).unwrap();
    std::fs::rename(&path, path.with_extension("saved")).unwrap();
    drop(store.create(&path, &meta("replacement")).unwrap());
    store.rename(&path, 0, Some("keep name")).unwrap();
    observe_db(
        &store.db().unwrap(),
        &path,
        &meta("stale"),
        &old,
        Observation::Reconcile(Some(&old)),
    )
    .unwrap();
    unavailable_db(&store.db().unwrap(), &path, &old).unwrap();
    observe_db(
        &store.db().unwrap(),
        &path,
        &meta("unknown when scanned"),
        &old,
        Observation::Reconcile(None),
    )
    .unwrap();
    let info = store.metadata(&path).unwrap();
    assert_eq!(info.meta.cwd, "replacement");
    assert_eq!(info.name.as_deref(), Some("keep name"));
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
}

#[test]
fn initial_import_spans_batches_and_can_resume_after_a_batch_failure() {
    let (_dir, store, _) = setup();
    for i in 0..503 {
        drop(
            unregistered(
                store.0.sessions.join(format!("{i:03}.jsonl")),
                &meta("project"),
            )
            .unwrap(),
        );
    }
    store.db().unwrap().execute_batch("CREATE TRIGGER fail_import BEFORE INSERT ON sessions WHEN NEW.path LIKE '%501.jsonl' BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(store.reconcile().is_err());
    let count: i64 = store
        .db()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 500, "the second batch should roll back atomically");
    let first = store.0.sessions.join("000.jsonl");
    store.rename(&first, 0, Some("kept across retry")).unwrap();
    store
        .db()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_import;")
        .unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    let count: i64 = store
        .db()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 503);
    assert_eq!(
        store.metadata(&first).unwrap().name.as_deref(),
        Some("kept across retry")
    );
}

#[test]
fn simultaneous_first_startups_share_one_schema_and_keep_both_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".bruh");
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let threads: Vec<_> = (0..4)
        .map(|i| {
            let root = root.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let store = LocalStore::new(&root).unwrap();
                drop(
                    store
                        .create(&root.join(format!("sessions/{i}.jsonl")), &meta("project"))
                        .unwrap(),
                );
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let store = LocalStore::new(&root).unwrap();
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        4
    );
}

#[cfg(unix)]
#[test]
fn an_external_path_replacement_is_refused_before_appending() {
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    let original = std::fs::read(&path).unwrap();
    let moved = path.with_extension("moved");
    std::fs::rename(&path, &moved).unwrap();
    drop(unregistered(&path, &meta("replacement")).unwrap());
    let replacement = std::fs::read(&path).unwrap();
    let error = writer
        .append(&Item::user("must not disappear"))
        .unwrap_err();
    assert!(error.to_string().contains("replaced while open"));
    assert_eq!(std::fs::read(&moved).unwrap(), original);
    assert_eq!(std::fs::read(&path).unwrap(), replacement);
    assert!(writer.sync().is_err());
    drop(writer);
    let mut reopened = store.open(&path).unwrap();
    reopened.append(&Item::user("new writer")).unwrap();
    assert_eq!(store.load(&path).unwrap().items.len(), 1);
}
