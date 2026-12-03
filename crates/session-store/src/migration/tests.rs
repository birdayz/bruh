use super::*;
use crate::{load, private_file};
use bruh_core::provider::ProviderId;
use bruh_core::session::AuxiliaryOutcome;
use bruh_core::session_store::{SessionQuery, SessionStore};
use serde_json::json;

fn setup() -> (tempfile::TempDir, LocalStore, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let path = store.0.sessions.join("historical.jsonl");
    (dir, store, path)
}

fn legacy(path: &Path, records: &[serde_json::Value]) -> Vec<u8> {
    let header = json!({"kind":"meta","version":1,"provider":{"type":"fixture","name":"default"},"model":"model","cwd":"project"});
    let bytes = std::iter::once(&header)
        .chain(records)
        .map(|v| format!("{v}\n"))
        .collect::<String>()
        .into_bytes();
    std::fs::write(path, &bytes).unwrap();
    bytes
}

#[test]
fn migration_preserves_history_accounting_diagnostics_and_both_kinds_of_opaque() {
    let (_dir, store, path) = setup();
    let original = legacy(
        &path,
        &[
            json!({"kind":"item","type":"reasoning","text":"old","raw":{"secret":"original"}}),
            json!({"kind":"usage","input":20,"output":5}),
            json!({"kind":"auxiliary","purpose":"compact","provider":{"type":"fixture","name":"default"},"model":"model","system_bytes":12,"request":{
            "items":0,"messages":0,"reasoning":0,"tool_calls":0,"tool_results":0,"serialized_bytes":2},"elapsed_ms":7,
            "outcome":{"status":"failed","error":"offline failure"}}),
            json!({"kind":"compacted","items":[{"type":"reasoning","raw":{"secret":"in summary"}}]}),
            json!({"kind":"item","type":"message","role":"assistant","text":"suffix","opaque":{
            "provider":"different provider","model":"different model","value":{"id":"keep provenance"}}}),
        ],
    );
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100))
        .unwrap();
    let old_time = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(load(&path).is_err());
    let report = migrate(&store, &[]).unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    let Outcome::Migrated {
        backup,
        omitted_tail,
    } = &report.completed[0].1
    else {
        panic!()
    };
    assert!(!omitted_tail);
    assert_eq!(std::fs::read(backup).unwrap(), original);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        old_time
    );
    let loaded = load(&path).unwrap();
    assert_eq!(loaded.items.len(), 2);
    assert_eq!(
        loaded.items[0].opaque().unwrap(),
        &Opaque::new("fixture", "model", json!({"secret":"in summary"}))
    );
    assert_eq!(
        loaded.items[1].opaque().unwrap().provider,
        "different provider"
    );
    assert_eq!(loaded.usage.len(), 1);
    assert_eq!(loaded.usage[0].input, 20);
    assert!(
        matches!(&loaded.auxiliary[0].outcome, AuxiliaryOutcome::Failed { error } if error=="offline failure")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 6, "migration collapsed discarded history");
    assert_eq!(
        records[1]["data"]["opaque"]["value"],
        json!({"secret":"original"})
    );
    let again = migrate(&store, &[]).unwrap();
    assert!(again.failed.is_empty());
    assert!(matches!(again.completed[0].1, Outcome::Current));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(std::fs::read(backup).unwrap(), original);
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn migration_preserves_instance_identity_but_tags_legacy_opaque_with_the_adapter_kind() {
    let (_dir, store, path) = setup();
    let header = json!({"kind":"meta","version":1,"provider":{"type":"fixture","name":"secondary"},"model":"model","cwd":"project"});
    let record = json!({"kind":"item","type":"reasoning","raw":{"secret":"original"}});
    std::fs::write(&path, format!("{header}\n{record}\n")).unwrap();
    let report = migrate(&store, &[]).unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    let loaded = load(&path).unwrap();
    let provider = ProviderId::new("fixture", "secondary");
    assert_eq!(loaded.meta.provider, provider);
    assert_eq!(store.metadata(&path).unwrap().meta.provider, provider);
    assert_eq!(loaded.items[0].opaque().unwrap().provider, "fixture");
}

#[test]
fn migration_rejects_bare_provider_identities_without_replacing_historical_sources() {
    for version in [1, 2] {
        let (_dir, store, path) = setup();
        let meta = json!({"provider":"fixture","model":"model","cwd":"project"});
        let header = if version == 1 {
            let mut header = meta;
            header["kind"] = json!("meta");
            header["version"] = json!(1);
            header
        } else {
            json!({"format":"bruh-session","version":2,"meta":meta})
        };
        let original = format!("{header}\n");
        std::fs::write(&path, &original).unwrap();
        let report = migrate(&store, &[]).unwrap();
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert!(report.completed.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(
            !path
                .with_file_name(format!("historical.jsonl.v{version}.bak"))
                .exists()
        );
        assert!(
            store
                .list(&SessionQuery::default())
                .unwrap()
                .sessions
                .is_empty()
        );
    }
}

#[test]
fn old_catalog_names_survive_schema_upgrade_and_explicit_conversion() {
    let (dir, store, path) = setup();
    let meta = Meta {
        provider: ProviderId::new("fixture", "default"),
        model: "model".into(),
        cwd: "project".into(),
    };
    drop(store.create(&path, &meta).unwrap());
    let named = store.rename(&path, 0, Some("do not lose my name")).unwrap();
    let original = legacy(&path, &[]);
    store
        .db()
        .unwrap()
        .execute_batch(
            "ALTER TABLE sessions DROP COLUMN auto_name_enabled;
             ALTER TABLE sessions DROP COLUMN auto_name_turn;
             UPDATE sessions SET version=1; PRAGMA user_version=1;",
        )
        .unwrap();
    drop(store);
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    assert!(
        store
            .list(&SessionQuery::default())
            .unwrap()
            .sessions
            .is_empty()
    );
    assert_eq!(store.metadata(&path).unwrap().name, named.name);
    let notes = store.reconcile().unwrap();
    assert!(notes[0].contains("storage migrate"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(migrate(&store, &[]).unwrap().failed.is_empty());
    let restored = store.metadata(&path).unwrap();
    assert_eq!(restored.name, named.name);
    assert_eq!(restored.revision, named.revision);
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
}

#[test]
fn complete_unterminated_records_survive_and_torn_tails_are_reported() {
    for torn in [false, true] {
        let (_dir, store, path) = setup();
        let mut original = legacy(
            &path,
            &[json!({"kind":"item","type":"message","role":"user","text":"kept"})],
        );
        if torn {
            original.extend_from_slice(br#"{"kind":"item","ty"#);
        } else {
            original.pop();
        }
        std::fs::write(&path, &original).unwrap();
        let report = migrate(&store, &[]).unwrap();
        assert!(report.failed.is_empty(), "{report:?}");
        let Outcome::Migrated {
            backup,
            omitted_tail,
        } = &report.completed[0].1
        else {
            panic!()
        };
        assert_eq!(*omitted_tail, torn);
        assert_eq!(std::fs::read(backup).unwrap(), original);
        assert_eq!(load(&path).unwrap().items, [Item::user("kept")]);
        let mut writer = store.open(&path).unwrap();
        writer.append(&Item::assistant("after")).unwrap();
        assert_eq!(load(&path).unwrap().items.len(), 2);
    }
}

#[test]
fn backup_conflicts_are_never_overwritten_and_matching_backups_allow_retry() {
    let (_dir, store, path) = setup();
    let original = legacy(&path, &[]);
    let backup = path.with_file_name("historical.jsonl.v1.bak");
    std::fs::write(&backup, b"different precious data").unwrap();
    let report = migrate(&store, &[]).unwrap();
    assert!(report.failed[0].1.contains("backup conflict"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(std::fs::read(&backup).unwrap(), b"different precious data");
    std::fs::write(&backup, &original).unwrap();
    assert!(migrate(&store, &[]).unwrap().failed.is_empty());
    assert_eq!(std::fs::read(&backup).unwrap(), original);
    assert!(load(&path).is_ok());
}

#[test]
fn malformed_complete_and_unknown_historical_records_leave_source_untouched() {
    for invalid in [
        "{\"kind\":\"item\"\n",
        "{\"kind\":\"future\",\"stuff\":42}\n",
        "{\"kind\":\"compacted\",\"items\":[{\"type\":\"unknown\"}]}\n",
        "{\"kind\":\"usage\",\"input\":\"bad\"}",
    ] {
        let (_dir, store, path) = setup();
        let mut original = legacy(&path, &[]);
        original.extend_from_slice(invalid.as_bytes());
        std::fs::write(&path, &original).unwrap();
        let report = migrate(&store, &[]).unwrap();
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(!path.with_file_name("historical.jsonl.v1.bak").exists());
    }
}

#[test]
fn a_failed_file_does_not_block_other_files_and_future_versions_are_not_downgraded() {
    let (_dir, store, path) = setup();
    legacy(&path, &[]);
    let future = path.with_file_name("future.jsonl");
    let bytes = b"{\"format\":\"bruh-session\",\"version\":99}\n";
    std::fs::write(&future, bytes).unwrap();
    let report = migrate(&store, &[]).unwrap();
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.completed.len(), 1);
    assert_eq!(std::fs::read(&future).unwrap(), bytes);
}

#[test]
fn metadata_failure_after_install_is_repaired_by_a_nonduplicating_rerun() {
    let (_dir, store, path) = setup();
    let original = legacy(
        &path,
        &[json!({"kind":"item","type":"message","role":"user","text":"once"})],
    );
    store.db().unwrap().execute_batch("CREATE TRIGGER fail_import BEFORE INSERT ON sessions BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    let report = migrate(&store, &[]).unwrap();
    assert!(
        report.failed[0]
            .1
            .contains("journal migrated; metadata update failed"),
        "{report:?}"
    );
    assert_eq!(load(&path).unwrap().items, [Item::user("once")]);
    let current = std::fs::read(&path).unwrap();
    store
        .db()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_import;")
        .unwrap();
    let report = migrate(&store, &[]).unwrap();
    assert!(report.failed.is_empty());
    assert!(matches!(report.completed[0].1, Outcome::Current));
    assert_eq!(std::fs::read(&path).unwrap(), current);
    assert_eq!(
        std::fs::read(path.with_file_name("historical.jsonl.v1.bak")).unwrap(),
        original
    );
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        1
    );
}

#[test]
fn migration_respects_writer_leases_even_for_already_current_files() {
    let (_dir, store, path) = setup();
    let original = legacy(&path, &[]);
    let lease = File::open(&path).unwrap();
    lease.try_lock().unwrap();
    assert!(migrate(&store, &[]).unwrap().failed[0].1.contains("writer"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    drop(lease);
    assert!(migrate(&store, &[]).unwrap().failed.is_empty());
    let writer = store.open(&path).unwrap();
    assert!(migrate(&store, &[]).unwrap().failed[0].1.contains("writer"));
    drop(writer);
}

#[cfg(unix)]
#[test]
fn source_and_backup_symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let (_dir, store, path) = setup();
    let original = legacy(&path, &[]);
    let link = path.with_file_name("link.jsonl");
    symlink(&path, &link).unwrap();
    assert_eq!(migrate(&store, &[link]).unwrap().failed.len(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let backup = path.with_file_name("historical.jsonl.v1.bak");
    symlink(&path, &backup).unwrap();
    assert_eq!(
        migrate(&store, std::slice::from_ref(&path))
            .unwrap()
            .failed
            .len(),
        1
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(
        std::fs::symlink_metadata(backup)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn migration_does_not_require_or_invent_usage_in_old_files() {
    let (_dir, store, path) = setup();
    legacy(
        &path,
        &[json!({"kind":"item","type":"message","role":"user","text":"old"})],
    );
    assert!(migrate(&store, &[]).unwrap().failed.is_empty());
    assert!(load(&path).unwrap().usage.is_empty());
    // New private files still use create-new even in the migration crate.
    assert!(private_file(&path).is_err());
}

#[test]
fn version_two_migrates_explicitly_with_an_exact_version_two_backup() {
    let (_dir, store, path) = setup();
    let original = concat!(
        "{\"format\":\"bruh-session\",\"version\":2,\"meta\":{\"provider\":{\"type\":\"fixture\",\"name\":\"default\"},\"model\":\"model\",\"cwd\":\"project\"}}\n",
        "{\"kind\":\"item\",\"data\":{\"type\":\"message\",\"role\":\"user\",\"text\":\"superseded\"}}\n",
        "{\"kind\":\"compacted\",\"data\":[]}\n",
        "{\"kind\":\"usage\",\"data\":{\"input\":20,\"output\":5}}\n"
    );
    std::fs::write(&path, original).unwrap();
    assert!(load(&path).is_err());
    let report = migrate(&store, std::slice::from_ref(&path)).unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    let Outcome::Migrated { backup, .. } = &report.completed[0].1 else {
        panic!()
    };
    assert!(backup.to_string_lossy().ends_with(".v2.bak"));
    assert_eq!(std::fs::read_to_string(backup).unwrap(), original);
    let loaded = load(&path).unwrap();
    assert!(loaded.items.is_empty());
    assert_eq!(loaded.records.len(), 3);
    assert_eq!(loaded.usage[0].input, 20);
    assert!(matches!(
        migrate(&store, &[path]).unwrap().completed[0].1,
        Outcome::Current
    ));
}
