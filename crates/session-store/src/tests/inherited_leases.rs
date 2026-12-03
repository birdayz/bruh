//! A lease ends when its owner lets go, even while a forked child still holds
//! a copy of the descriptor, as every child does between fork and exec.
use super::*;
use bruh_core::session::SessionRecord;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

/// Run the test `name` alone in a fresh copy of this binary; true in that copy.
/// A fork here would copy the descriptors of every test running beside it,
/// leases included, and so fail those tests with exactly this bug.
fn isolated(name: &str) -> bool {
    const HELPER: &str = "BRUH_TEST_INHERITED_LEASES";
    if std::env::var_os(HELPER).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1"])
        .env(HELPER, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// A forked child holding a copy of every descriptor this process has, the way
/// a command a tool starts holds them until it execs, until dropped.
struct ForkedChild {
    stream: Option<UnixStream>,
    pid: libc::pid_t,
}
impl ForkedChild {
    fn hold() -> Self {
        let (mut parent, child) = UnixStream::pair().unwrap();
        let (parent_fd, child_fd) = (parent.as_raw_fd(), child.as_raw_fd());
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // Only async-signal-safe calls after a fork, and no destructors for
            // the copies this child holds.
            unsafe {
                libc::close(parent_fd);
                let byte = 1u8;
                libc::write(child_fd, (&byte as *const u8).cast(), 1);
                let mut release = 0u8;
                libc::read(child_fd, (&mut release as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        drop(child);
        parent.read_exact(&mut [0]).unwrap();
        Self {
            stream: Some(parent),
            pid,
        }
    }
}
impl Drop for ForkedChild {
    fn drop(&mut self) {
        drop(self.stream.take());
        unsafe {
            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
        }
    }
}

fn in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<InUse>())
}

#[test]
fn a_closed_writer_can_be_reopened_while_a_forked_child_holds_its_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_closed_writer_can_be_reopened_while_a_forked_child_holds_its_descriptor",
    ) {
        return;
    }
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    writer.append(&Item::user("before the fork")).unwrap();
    let child = ForkedChild::hold();
    drop(writer);
    let reopened = store.open_and_load(&path);
    drop(child);
    let (writer, loaded) = reopened.unwrap();
    assert_eq!(loaded.items, [Item::user("before the fork")]);
    assert!(in_use(&store.open_and_load(&path).err().unwrap()));
    drop(writer);
}

/// Fork a one-item prefix to `destination`, and a child once its staging is
/// complete and leased, as a command starting then would be.
fn fork_with_a_forked_child(
    store: &LocalStore,
    cwd: &Path,
    destination: &Path,
) -> (Result<Forked>, Option<ForkedChild>) {
    let records = [SessionRecord::Item(Item::user("prefix"))];
    let provenance = ForkProvenance {
        source_id: "source".into(),
        source_agent: Some("root".into()),
        source_incarnation: "incarnation".into(),
        source_generation: 1,
        source_publication: 1,
        record_count: records.len(),
        request_id: Some("request".into()),
        effort: None,
    };
    let mut child = None;
    let forked = fork_with_prepublication(
        store,
        destination,
        &meta(&cwd.display().to_string()),
        &records,
        &provenance,
        || {
            // Staging is complete and leased: a command starting now copies it.
            child = Some(ForkedChild::hold());
            Ok(())
        },
    );
    (forked, child)
}

#[test]
fn a_fork_is_adopted_while_a_forked_child_holds_its_staging_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_fork_is_adopted_while_a_forked_child_holds_its_staging_descriptor",
    ) {
        return;
    }
    let (dir, store, _) = setup();
    let destination = store.0.sessions.join("fork.jsonl");
    let (forked, child) = fork_with_a_forked_child(&store, dir.path(), &destination);
    drop(child);
    let forked = forked.unwrap();
    assert_eq!(forked.loaded.items, [Item::user("prefix")]);
    assert!(in_use(&store.open_and_load(&destination).err().unwrap()));
}

#[test]
fn a_fork_that_fails_after_publishing_ends_its_lease_while_a_forked_child_holds_its_staging_descriptor()
 {
    if !isolated(
        "tests::inherited_leases::a_fork_that_fails_after_publishing_ends_its_lease_while_a_forked_child_holds_its_staging_descriptor",
    ) {
        return;
    }
    let (dir, store, _) = setup();
    let destination = store.0.sessions.join("fork.jsonl");
    // Published, and then its directory fails to sync.
    at("fork published", || anyhow::bail!("sync failed"));
    let (forked, child) = fork_with_a_forked_child(&store, dir.path(), &destination);
    let reopened = store.open_and_load(&destination);
    drop(child);
    let error = forked.err().unwrap();
    assert!(error.is::<ForkPublished>(), "{error:#}");
    assert_eq!(reopened.unwrap().1.items, [Item::user("prefix")]);
}

#[test]
fn a_writer_that_fails_to_open_ends_its_lease_while_a_forked_child_holds_its_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_writer_that_fails_to_open_ends_its_lease_while_a_forked_child_holds_its_descriptor",
    ) {
        return;
    }
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    let mut child = None;
    let failed = FileWriter::lease(&path, |_| -> Result<(Journal, Meta, ())> {
        // Leased, but no writer owns it yet: a command starting now copies it.
        child = Some(ForkedChild::hold());
        anyhow::bail!("replay failed")
    });
    assert!(failed.is_err());
    let reopened = store.open_and_load(&path);
    drop(child);
    reopened.unwrap();
}

/// Run `run` the next time this thread reaches `point` ([`reach`]).
fn at(point: &'static str, run: impl FnOnce() -> Result<()> + 'static) {
    HOOK.set(Some((point, Box::new(run))));
}

#[test]
fn a_journal_that_fails_to_create_ends_its_lease_while_a_forked_child_holds_its_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_journal_that_fails_to_create_ends_its_lease_while_a_forked_child_holds_its_descriptor",
    ) {
        return;
    }
    let (_dir, store, path) = setup();
    let child = std::rc::Rc::new(std::cell::Cell::new(None));
    at("create leased", {
        let child = child.clone();
        move || {
            // Leased, but no writer owns it yet: a command starting now copies it.
            child.set(Some(ForkedChild::hold()));
            Ok(())
        }
    });
    // Its header is over the 1 MiB limit, so the journal is never written.
    let failed = store.create(&path, &meta(&"x".repeat(1 << 20)));
    let released = lease(&File::open(&path).unwrap());
    let child = child.take().expect("create never took its lease");
    drop(child);
    let error = failed.err().unwrap();
    assert!(format!("{error:#}").contains("journal header exceeds 1 MiB"));
    released.unwrap();
}

/// Fork once `load_inactive` holds its shared lease on `path`; whether the
/// child forked before the read let go, so it holds a copy of the descriptor.
fn fork_during_load_inactive(path: &Path) -> Option<ForkedChild> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let done = Arc::new(AtomicBool::new(false));
    let reader = std::thread::spawn({
        let (path, done) = (path.to_path_buf(), done.clone());
        move || {
            loop {
                match load_inactive(&path) {
                    // This probe held its lock for a moment.
                    Err(error) if in_use(&error) => continue,
                    result => {
                        done.store(true, Ordering::SeqCst);
                        return result;
                    }
                }
            }
        }
    });
    // The probe never holds its lock when the child forks.
    let probe = File::open(path).unwrap();
    let mut leased = false;
    while !done.load(Ordering::SeqCst) {
        match probe.try_lock() {
            Ok(()) => probe.unlock().unwrap(),
            Err(std::fs::TryLockError::WouldBlock) => {
                leased = true;
                break;
            }
            Err(std::fs::TryLockError::Error(error)) => panic!("{error}"),
        }
    }
    let child = leased.then(ForkedChild::hold);
    let copied = !done.load(Ordering::SeqCst);
    let loaded = reader.join().unwrap().unwrap();
    assert_eq!(loaded.items.len(), 20_000);
    child.filter(|_| copied)
}

#[test]
fn a_session_read_inactive_can_be_reopened_while_a_forked_child_holds_its_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_session_read_inactive_can_be_reopened_while_a_forked_child_holds_its_descriptor",
    ) {
        return;
    }
    let (_dir, store, path) = setup();
    let mut writer = store.create(&path, &meta("project")).unwrap();
    // Long enough to replay that a child forks while it is read.
    let records: Vec<_> = (0..20_000)
        .map(|n| SessionRecord::Item(Item::user(format!("{n:>200}"))))
        .collect();
    writer.append_records(&records).unwrap();
    drop(writer);
    for _ in 0..20 {
        let Some(child) = fork_during_load_inactive(&path) else {
            continue;
        };
        let reopened = store.open_and_load(&path);
        drop(child);
        reopened.unwrap();
        return;
    }
    panic!("never forked while load_inactive held its lease");
}

/// Migrate `path`, forking a child while migration holds its leases.
fn migrate_with_a_forked_child(path: &Path) -> (migration::Outcome, ForkedChild) {
    let child = std::sync::Mutex::new(None);
    let mut report = migration::migrate_paths(vec![path.to_path_buf()], &|_, _, _| {
        // Registration runs under the leases: a command starting now copies them.
        *child.lock().unwrap() = Some(ForkedChild::hold());
        Ok(())
    })
    .unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    let (_, outcome) = report.completed.pop().unwrap();
    (outcome, child.into_inner().unwrap().unwrap())
}

#[test]
fn a_current_journal_can_be_reopened_after_migration_while_a_forked_child_holds_its_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_current_journal_can_be_reopened_after_migration_while_a_forked_child_holds_its_descriptor",
    ) {
        return;
    }
    let (_dir, store, path) = setup();
    drop(store.create(&path, &meta("project")).unwrap());
    let (outcome, child) = migrate_with_a_forked_child(&path);
    assert!(
        matches!(outcome, migration::Outcome::Current),
        "{outcome:?}"
    );
    let reopened = store.open_and_load(&path);
    drop(child);
    reopened.unwrap();
}

#[test]
fn a_migrated_journal_can_be_reopened_while_a_forked_child_holds_its_descriptor() {
    if !isolated(
        "tests::inherited_leases::a_migrated_journal_can_be_reopened_while_a_forked_child_holds_its_descriptor",
    ) {
        return;
    }
    let (_dir, store, path) = setup();
    std::fs::write(
        &path,
        concat!(
            r#"{"kind":"meta","version":1,"provider":{"type":"fixture","name":"default"},"model":"model","cwd":"project"}"#,
            "\n",
            r#"{"kind":"usage","input":20,"output":5}"#,
            "\n",
        ),
    )
    .unwrap();
    let (outcome, child) = migrate_with_a_forked_child(&path);
    assert!(
        matches!(outcome, migration::Outcome::Migrated { .. }),
        "{outcome:?}"
    );
    let reopened = store.open_and_load(&path);
    drop(child);
    assert_eq!(reopened.unwrap().1.usage.len(), 1);
}
