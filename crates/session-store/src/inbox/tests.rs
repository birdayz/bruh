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
    // Not working, but the inbox still holds an entry: the marker stays.
    writer.set_working(false).unwrap();
    store.forget_working(&path).unwrap();
    assert_eq!(store.working().unwrap(), std::slice::from_ref(&path));
    writer
        .durable_inbox()
        .unwrap()
        .remove(&["m".into()])
        .unwrap();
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
    let jsonl = JsonlStore::new(&store.0.home).unwrap();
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
