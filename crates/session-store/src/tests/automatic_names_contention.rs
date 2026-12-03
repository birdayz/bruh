use super::*;
use std::sync::mpsc;

fn busy_timeout(db: &Connection) -> u32 {
    db.pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap()
}

#[test]
fn automatic_claim_and_save_skip_an_external_writer_without_waiting_for_release() {
    let (dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    let external = Connection::open(dir.path().join(".bruh/state.sqlite")).unwrap();
    external.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let claim_skipped = store.claim_automatic_name(&path, 0, 2).unwrap().is_none();
            let after_claim = busy_timeout(&store.db().unwrap());
            let save_skipped = store
                .save_automatic_name(&path, 0, 1, "busy title")
                .unwrap()
                .is_none();
            let after_save = busy_timeout(&store.db().unwrap());
            done_tx
                .send((claim_skipped, after_claim, save_skipped, after_save))
                .unwrap();
        });
        // The receipt proves both operations completed while the external
        // transaction was still held. The deadline is only a deadlock guard;
        // release before asserting so regressions cannot strand the worker.
        let received = done_rx.recv_timeout(Duration::from_secs(1));
        external.execute_batch("ROLLBACK").unwrap();
        worker.join().unwrap();
        let (claim_skipped, after_claim, save_skipped, after_save) =
            received.expect("automatic metadata waited for the external SQLite writer");
        assert!(claim_skipped);
        assert!(save_skipped);
        assert_eq!(after_claim, 5000);
        assert_eq!(after_save, 5000);
    });
    let state = store.automatic_name_state(&path).unwrap().unwrap();
    assert_eq!(state.name, None);
    assert_eq!(state.revision, 0);
    assert_eq!(state.attempted_through_human_turn, 1);
    assert_eq!(busy_timeout(&store.db().unwrap()), 5000);
    assert!(
        store
            .save_automatic_name(&path, 0, 1, "available title")
            .unwrap()
            .is_some()
    );
    assert_eq!(busy_timeout(&store.db().unwrap()), 5000);
}

#[test]
fn every_automatic_hook_skips_a_held_shared_catalog_mutex() {
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    store.claim_automatic_name(&path, 0, 1).unwrap().unwrap();
    let held = store.db().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let state_skipped = store.automatic_name_state(&path).unwrap().is_none();
            let claim_skipped = store.claim_automatic_name(&path, 0, 2).unwrap().is_none();
            let save_skipped = store
                .save_automatic_name(&path, 0, 1, "busy title")
                .unwrap()
                .is_none();
            done_tx
                .send((state_skipped, claim_skipped, save_skipped))
                .unwrap();
        });
        let received = done_rx.recv_timeout(Duration::from_secs(1));
        assert_eq!(busy_timeout(&held), 5000);
        drop(held);
        worker.join().unwrap();
        let (state_skipped, claim_skipped, save_skipped) =
            received.expect("automatic metadata waited for the shared catalog mutex");
        assert!(state_skipped && claim_skipped && save_skipped);
    });
    let state = store.automatic_name_state(&path).unwrap().unwrap();
    assert_eq!(state.name, None);
    assert_eq!(state.attempted_through_human_turn, 1);
    assert_eq!(busy_timeout(&store.db().unwrap()), 5000);
}

#[test]
fn automatic_scope_restores_ordinary_timeout_and_only_swallows_busy_or_locked() {
    let (_dir, store, _path) = setup();
    for code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_LOCKED] {
        let result: Result<Option<()>> = store.automatic_db(|db| {
            assert_eq!(busy_timeout(db), 0);
            Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None).into())
        });
        assert!(result.unwrap().is_none());
        assert_eq!(busy_timeout(&store.db().unwrap()), 5000);
    }
    let result: Result<Option<()>> = store.automatic_db(|db| {
        assert_eq!(busy_timeout(db), 0);
        Err(rusqlite::Error::InvalidQuery.into())
    });
    assert!(matches!(
        result.unwrap_err().downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::InvalidQuery)
    ));
    assert_eq!(busy_timeout(&store.db().unwrap()), 5000);
}

#[test]
fn automatic_scope_restores_timeout_during_unwind() {
    let (_dir, store, _path) = setup();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<Option<()>> = store.automatic_db(|db| {
            assert_eq!(busy_timeout(db), 0);
            panic!("injected metadata panic");
        });
    }));
    assert!(panic.is_err());
    let poisoned = match store.0.db.lock() {
        Err(poisoned) => poisoned.into_inner(),
        Ok(_) => panic!("expected the unwound metadata mutex to be poisoned"),
    };
    assert_eq!(busy_timeout(&poisoned), 5000);
}
