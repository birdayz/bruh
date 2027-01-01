use super::*;
use crate::{JsonlStore, LocalStore, create_unlisted};
use bruh_core::provider::ProviderId;
use bruh_core::session::{Meta, StoredInputKind};
use bruh_core::session_store::SessionStore;

fn meta() -> Meta {
    Meta {
        provider: ProviderId::new("fixture", "default"),
        model: "model".into(),
        cwd: "project".into(),
    }
}

fn input(id: &str, seq: u64) -> StoredInput {
    StoredInput {
        id: id.into(),
        seq,
        input: StoredInputKind::User {
            text: format!("text {id}"),
        },
    }
}

fn ids(inbox: &dyn DurableInbox) -> Vec<String> {
    inbox.list().unwrap().into_iter().map(|i| i.id).collect()
}

fn store() -> (tempfile::TempDir, LocalStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    (dir, store)
}

fn journal(
    store: &LocalStore,
    name: &str,
) -> (Box<dyn bruh_core::session::SessionWriter>, PathBuf) {
    let writer = store.create(&store.0.sessions.join(name), &meta()).unwrap();
    let path = writer.path().to_path_buf();
    (writer, path)
}

#[test]
fn put_list_remove_order_and_idempotence() {
    let (_dir, store) = store();
    let (writer, _) = journal(&store, "a.jsonl");
    let inbox = writer.durable_inbox().unwrap();
    assert!(inbox.list().unwrap().is_empty());
    inbox.put(&input("b", 2)).unwrap();
    inbox.put(&input("c", 1)).unwrap();
    inbox.put(&input("a", 2)).unwrap();
    assert_eq!(ids(&*inbox), ["c", "a", "b"]);
    // Insert-if-absent: a second put with the same id changes nothing.
    let mut again = input("a", 9);
    again.input = StoredInputKind::User {
        text: "other".into(),
    };
    inbox.put(&again).unwrap();
    assert_eq!(inbox.list().unwrap()[1], input("a", 2));
    inbox.remove(&["c".into(), "missing".into()]).unwrap();
    inbox.remove(&["c".into()]).unwrap();
    assert_eq!(ids(&*inbox), ["a", "b"]);
}

#[test]
fn store_and_writer_share_one_inbox() {
    let (_dir, store) = store();
    let (writer, path) = journal(&store, "a.jsonl");
    store
        .durable_inbox(&path)
        .unwrap()
        .put(&input("x", 1))
        .unwrap();
    assert_eq!(ids(&*writer.durable_inbox().unwrap()), ["x"]);
    assert!(store.0.sessions.join("a.jsonl.inbox/x.json").is_file());
}

#[test]
fn ids_are_validated() {
    let (_dir, store) = store();
    let (writer, _) = journal(&store, "a.jsonl");
    let inbox = writer.durable_inbox().unwrap();
    for bad in ["", "a/b", "../x", "a b", "é", &"x".repeat(129), "a\\0"] {
        assert!(inbox.put(&input(bad, 1)).is_err(), "{bad:?}");
        assert!(inbox.remove(&[bad.into()]).is_err(), "{bad:?}");
    }
    for good in ["a.b_c:d-E9", &"x".repeat(128), "msg:1.2"] {
        inbox.put(&input(good, 1)).unwrap();
    }
    assert_eq!(inbox.list().unwrap().len(), 3);
}

#[test]
fn staging_files_are_ignored_and_malformed_entries_are_named() {
    let (_dir, store) = store();
    let (writer, _) = journal(&store, "a.jsonl");
    let inbox = writer.durable_inbox().unwrap();
    inbox.put(&input("ok", 1)).unwrap();
    let dir = store.0.sessions.join("a.jsonl.inbox");
    // What a crash between write and link leaves behind.
    std::fs::write(dir.join("half.json.1.2.tmp"), b"{\"id\":\"ha").unwrap();
    assert_eq!(ids(&*inbox), ["ok"]);
    std::fs::write(dir.join("bad.json"), b"{").unwrap();
    let error = format!("{:#}", inbox.list().unwrap_err());
    assert!(error.contains("bad.json"), "{error}");
    std::fs::write(
        dir.join("bad.json"),
        serde_json::to_vec(&input("other", 1)).unwrap(),
    )
    .unwrap();
    assert!(inbox.list().is_err(), "an id that disagrees with its name");
}

#[cfg(unix)]
#[test]
fn inbox_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, store) = store();
    let (writer, _) = journal(&store, "a.jsonl");
    writer.durable_inbox().unwrap().put(&input("x", 1)).unwrap();
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(store.0.sessions.join("a.jsonl.inbox")), 0o700);
    assert_eq!(mode(store.0.sessions.join("a.jsonl.inbox/x.json")), 0o600);
    assert_eq!(mode(store.0.sessions.join(INDEX)), 0o700);
}

#[test]
fn marker_lifecycle() {
    let (_dir, store) = store();
    let (mut writer, path) = journal(&store, "a.jsonl");
    assert!(store.working().unwrap().is_empty());
    writer.set_working(true).unwrap();
    writer.set_working(true).unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    writer.set_working(false).unwrap();
    writer.set_working(false).unwrap();
    assert!(store.working().unwrap().is_empty());

    // A put marks the journal, even from a producer without the lease.
    store
        .durable_inbox(&path)
        .unwrap()
        .put(&input("m", 1))
        .unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    // Not working, but the inbox still holds an entry: the marker stays,
    // including when forget really acquires the writer lease.
    writer.set_working(false).unwrap();
    drop(writer);
    store.forget_working(&path).unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    let writer = store.open(&path).unwrap();
    writer
        .durable_inbox()
        .unwrap()
        .remove(&["m".into()])
        .unwrap();
    // Forgetting decides under the lease: the writer holding it is left alone.
    store.forget_working(&path).unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    drop(writer);
    store.forget_working(&path).unwrap();
    assert!(store.working().unwrap().is_empty());
    store.forget_working(&path).unwrap();
}

#[test]
fn working_skips_and_removes_markers_of_missing_journals() {
    let (_dir, store) = store();
    let (mut a, a_path) = journal(&store, "a.jsonl");
    let (mut b, b_path) = journal(&store, "b.jsonl");
    a.set_working(true).unwrap();
    b.set_working(true).unwrap();
    drop((a, b));
    std::fs::remove_file(&a_path).unwrap();
    assert_eq!(store.working().unwrap(), [b_path]);
    let markers = std::fs::read_dir(store.0.sessions.join(INDEX))
        .unwrap()
        .count();
    assert_eq!(markers, 1);
}

#[test]
fn marker_names_are_stable() {
    assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(marker_name(Path::new("/a")).unwrap().len(), 16);
}

#[test]
fn catalog_ignores_the_index_and_inboxes() {
    let (_dir, store) = store();
    let (mut writer, _) = journal(&store, "a.jsonl");
    writer.set_working(true).unwrap();
    writer.durable_inbox().unwrap().put(&input("x", 1)).unwrap();
    assert!(store.reconcile().unwrap().is_empty());
    assert_eq!(store.list(&Default::default()).unwrap().sessions.len(), 1);
    let jsonl = JsonlStore::new(store.0.sessions.parent().unwrap()).unwrap();
    assert!(jsonl.reconcile().unwrap().is_empty());
    assert_eq!(jsonl.list(&Default::default()).unwrap().sessions.len(), 1);
    // The same journal, seen through the other backend, shares index and inbox.
    assert_eq!(jsonl.working().unwrap().len(), 1);
}

#[test]
fn unlisted_journals_use_the_index_of_the_sessions_root_they_live_under() {
    let (_dir, store) = store();
    let agents = store.0.sessions.join("agents/root");
    let mut writer = create_unlisted(&agents.join("child.jsonl"), &meta()).unwrap();
    writer.durable_inbox().unwrap().put(&input("x", 1)).unwrap();
    assert_eq!(store.working().unwrap(), [writer.path().to_path_buf()]);
    writer.set_working(true).unwrap();
    assert_eq!(ids(&*writer.durable_inbox().unwrap()), ["x"]);

    // Outside any sessions directory the index sits beside the journal.
    let other = tempfile::tempdir().unwrap();
    let mut loose = create_unlisted(&other.path().join("j.jsonl"), &meta()).unwrap();
    loose.set_working(true).unwrap();
    assert!(other.path().join(INDEX).is_dir());
}

/// Run `run` the next time this thread reaches `point` ([`crate::reach`]).
fn at(point: &'static str, run: impl FnOnce() -> Result<()> + 'static) {
    crate::HOOK.set(Some((point, Box::new(run))));
}

/// #98 (a): whoever forgets a journal it found settled decides again under its
/// lease. A turn that started after the look (its marker "already there") is
/// not forgotten.
#[test]
fn forgetting_a_journal_found_settled_keeps_a_turn_that_started_since() {
    use bruh_core::Item;
    use bruh_core::durable::{Durable, Fact, Outcome};
    use bruh_core::session::SessionRecord;
    let (_dir, store) = store();
    let (mut writer, path) = journal(&store, "b.jsonl");
    // An earlier turn ended; its marker was left behind (the process died
    // between `TurnEnded` and the unmark).
    writer
        .append_records(&[
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(Item::user("hi")),
            SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
        ])
        .unwrap();
    writer.set_working(true).unwrap();
    drop(writer);
    // A scan looks without the lease and finds nothing to do.
    let loaded = store.load(&path).unwrap();
    assert!(!Durable::fold(&loaded.records).needs_work_at(&path));
    // Meanwhile another executor starts a turn (the marker is already there)
    // and dies.
    let (mut writer, _) = store.open_and_load(&path).unwrap();
    writer
        .append_records(&[
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(Item::user("again")),
        ])
        .unwrap();
    writer.set_working(true).unwrap();
    drop(writer);
    // The scan now forgets what it found settled.
    store.forget_working(&path).unwrap();
    assert!(Durable::fold(&store.load(&path).unwrap().records).working);
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));

    // Once the turn has ended, forgetting does forget.
    let (mut writer, _) = store.open_and_load(&path).unwrap();
    writer
        .append_records(&[SessionRecord::Durable(Fact::TurnEnded(Outcome::Done))])
        .unwrap();
    drop(writer);
    store.forget_working(&path).unwrap();
    assert!(store.working().unwrap().is_empty());
}

#[test]
fn forgetting_rechecks_replies_and_task_notices_even_with_no_running_turn() {
    use bruh_core::durable::{Fact, StartedTask};
    use bruh_core::session::SessionRecord;
    for reply in [false, true] {
        let (_dir, store) = store();
        let (mut writer, path) = journal(&store, "idle.jsonl");
        writer.set_working(true).unwrap();
        let (started, done) = if reply {
            (
                Fact::RequestAccepted {
                    from: "root".into(),
                    id: "7".into(),
                },
                Fact::Replied { id: "7".into() },
            )
        } else {
            (
                Fact::TaskStarted(StartedTask {
                    id: "task-1".into(),
                    tool: "wait".into(),
                    args: "{}".into(),
                    call: None,
                    nested_job: None,
                    journal: path.to_string_lossy().into_owned(),
                }),
                Fact::TaskNotified {
                    ids: vec!["task-1".into()],
                },
            )
        };
        writer
            .append_records(&[SessionRecord::Durable(started)])
            .unwrap();
        drop(writer);
        store.forget_working(&path).unwrap();
        assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
        let mut writer = store.open(&path).unwrap();
        writer
            .append_records(&[SessionRecord::Durable(done)])
            .unwrap();
        drop(writer);
        store.forget_working(&path).unwrap();
        assert!(store.working().unwrap().is_empty());
    }
}

#[test]
fn forgetting_does_not_repair_a_torn_journal_tail() {
    let (_dir, store) = store();
    let (mut writer, path) = journal(&store, "idle.jsonl");
    writer.set_working(true).unwrap();
    drop(writer);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"{\"kind\":").unwrap();
    drop(file);
    let before = std::fs::read(&path).unwrap();
    store.forget_working(&path).unwrap();
    assert!(store.working().unwrap().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn forgetting_keeps_the_writer_lease_until_the_marker_is_removed() {
    let (_dir, store) = store();
    let (mut writer, path) = journal(&store, "idle.jsonl");
    writer.set_working(true).unwrap();
    drop(writer);
    let competing_store = store.clone();
    let competing_path = path.clone();
    at("unmark checked", move || {
        let error = competing_store
            .open(&competing_path)
            .err()
            .expect("lease is still held");
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<bruh_core::session::InUse>())
        );
        Ok(())
    });
    store.forget_working(&path).unwrap();
    assert!(crate::HOOK.take().is_none(), "never reached marker removal");
    assert!(store.working().unwrap().is_empty());
}

/// #98 (a): a journal whose lease another writer holds is that writer's to
/// list or not, whatever it folds to now: it may be starting a turn.
#[test]
fn forgetting_leaves_a_journal_another_writer_holds() {
    let (_dir, store) = store();
    let (mut writer, path) = journal(&store, "a.jsonl");
    writer.set_working(true).unwrap();
    store.forget_working(&path).unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    drop(writer);
    store.forget_working(&path).unwrap();
    assert!(store.working().unwrap().is_empty());
    // A journal that is gone has nothing to forget; `working` drops its marker.
    let (mut writer, path) = journal(&store, "c.jsonl");
    writer.set_working(true).unwrap();
    drop(writer);
    std::fs::remove_file(&path).unwrap();
    let marker = store
        .0
        .sessions
        .join(INDEX)
        .join(marker_name(&path).unwrap());
    store.forget_working(&path).unwrap();
    assert!(marker.exists());
    assert!(store.working().unwrap().is_empty());
    assert!(!marker.exists());
}

/// At either race point the competing operation cannot enter its critical
/// section, even through a separately opened descriptor (as in another process).
#[test]
fn inbox_publication_and_working_marker_removal_share_a_lock() {
    let (_dir, store) = store();
    let (writer, path) = journal(&store, "a.jsonl");
    drop(writer);
    let producer = store.durable_inbox(&path).unwrap();
    let assert_locked = || {
        let dir = inbox_dir(&path);
        move || {
            assert!(matches!(
                std::fs::File::open(dir)?.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            Ok(())
        }
    };
    at("put marked", assert_locked());
    producer.put(&input("x", 1)).unwrap();
    assert!(crate::HOOK.take().is_none(), "put missed lock probe");
    let mut writer = store.open(&path).unwrap();
    writer.set_working(false).unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    producer.remove(&["x".into()]).unwrap();
    at("unmark checked", assert_locked());
    writer.set_working(false).unwrap();
    assert!(crate::HOOK.take().is_none(), "unmark missed lock probe");
    assert!(store.working().unwrap().is_empty());
}
