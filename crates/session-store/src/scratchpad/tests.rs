use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::Arc;

use bruh_core::Item;
use bruh_core::session::{Meta, SessionWriter};
use bruh_core::session_store::SessionStore;
use sha2::{Digest, Sha256};

use crate::{
    JsonlStore, LocalStore, create_unlisted, fork, open_unlisted, with_scratchpad,
    with_scratchpad_in,
};

fn meta() -> Meta {
    Meta {
        provider: bruh_core::provider::ProviderId::new("fixture", "default"),
        model: "fixture".into(),
        cwd: "/project".into(),
    }
}

fn each_backend(test: impl Fn(&dyn SessionStore, &Path)) {
    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("configured-home");
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::new(&home).unwrap())
        } else {
            Box::new(JsonlStore::new(&home).unwrap())
        };
        test(store.as_ref(), &home);
    }
}

fn root(home: &Path, journal: &Path) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;
    home.join("scratch").join(format!(
        "{:x}",
        Sha256::digest(journal.canonicalize().unwrap().as_os_str().as_bytes())
    ))
}

fn owner(root: &Path) -> std::path::PathBuf {
    root.with_extension("owner")
}

#[test]
fn both_backends_allocate_lazily_and_resume_custom_journals() {
    each_backend(|store, home| {
        let path = home.parent().unwrap().join("checkout/custom.jsonl");
        let mut writer = store.create(&path, &meta()).unwrap();
        assert!(!home.join("scratch").exists());
        writer.append(&Item::user("first request")).unwrap();
        assert!(!home.join("scratch").exists());
        let scratch = writer.scratchpad().unwrap().unwrap();
        assert_eq!(scratch, root(home, &path));
        assert!(scratch.is_absolute());
        assert!(!path.parent().unwrap().join("scratch").exists());
        fs::write(scratch.join("retained"), b"notes").unwrap();
        assert_eq!(writer.scratchpad().unwrap(), Some(scratch.clone()));
        drop(writer);
        assert_eq!(fs::read(scratch.join("retained")).unwrap(), b"notes");
        let mut reopened = store.open(&path).unwrap();
        reopened.append(&Item::assistant("later turn")).unwrap();
        assert_eq!(reopened.scratchpad().unwrap(), Some(scratch.clone()));
        drop(reopened);
        let (loaded, replay) = store.open_and_load(&path).unwrap();
        assert!(!replay.records.is_empty());
        assert_eq!(loaded.scratchpad().unwrap(), Some(scratch));
    });
}

#[test]
fn a_configured_root_outside_home_holds_every_scratchpad() {
    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let disk = dir.path().join("disk");
        fs::create_dir(&disk).unwrap();
        let configured = disk.join("bruh-scratch");
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::with_scratch(&home, Some(&configured)).unwrap())
        } else {
            Box::new(JsonlStore::with_scratch(&home, Some(&configured)).unwrap())
        };
        let journal = dir.path().join("session.jsonl");
        let writer = store.create(&journal, &meta()).unwrap();
        assert!(!configured.exists(), "allocation stays lazy");
        let scratch = writer.scratchpad().unwrap().unwrap();
        let key = root(Path::new("/"), &journal);
        assert_eq!(
            scratch,
            disk.canonicalize()
                .unwrap()
                .join("bruh-scratch")
                .join(key.file_name().unwrap())
        );
        assert!(owner(&scratch).is_file());
        assert_eq!(
            fs::metadata(&configured).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert!(!home.join("scratch").exists());
        drop(writer);
        assert_eq!(
            store.open(&journal).unwrap().scratchpad().unwrap(),
            Some(scratch)
        );
    }
}

#[test]
fn a_configured_root_must_not_be_a_symlink_and_needs_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().join("link");
    symlink(&target, &link).unwrap();
    let journal = dir.path().join("child.jsonl");
    let writer = with_scratchpad_in(create_unlisted(&journal, &meta()).unwrap(), &link).unwrap();
    assert!(writer.scratchpad().is_err());
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    drop(writer);

    let (writer, _) = open_unlisted(&journal).unwrap();
    assert!(with_scratchpad_in(writer, &dir.path().join("absent/scratch")).is_err());
}

#[test]
fn newly_constructed_backends_reuse_retained_roots() {
    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let journal = dir.path().join("external.jsonl");
        let construct = || -> Box<dyn SessionStore> {
            if sqlite {
                Box::new(LocalStore::new(&home).unwrap())
            } else {
                Box::new(JsonlStore::new(&home).unwrap())
            }
        };
        let store = construct();
        let writer = store.create(&journal, &meta()).unwrap();
        let scratch = writer.scratchpad().unwrap().unwrap();
        drop(writer);
        drop(store);
        assert_eq!(
            construct().open(&journal).unwrap().scratchpad().unwrap(),
            Some(scratch)
        );
    }
}

#[test]
fn unlisted_children_share_allocation_rules_not_roots() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    let first = dir.path().join("child-one.jsonl");
    let second = dir.path().join("child-two.jsonl");
    let writer = with_scratchpad(create_unlisted(&first, &meta()).unwrap(), &home).unwrap();
    assert!(!home.join("scratch").exists());
    let scratch = writer.scratchpad().unwrap().unwrap();
    let second_writer = with_scratchpad(create_unlisted(&second, &meta()).unwrap(), &home).unwrap();
    assert_ne!(second_writer.scratchpad().unwrap().unwrap(), scratch);
    drop(writer);
    let (writer, _) = open_unlisted(&first).unwrap();
    let writer = with_scratchpad(writer, &home).unwrap();
    assert_eq!(writer.scratchpad().unwrap(), Some(scratch));
}

#[test]
fn unlisted_home_alias_is_resolved_once_but_scratch_subtree_symlinks_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let real_parent = dir.path().join("real-parent");
    let real_home = real_parent.join("home");
    fs::create_dir_all(&real_home).unwrap();
    let alias = dir.path().join("configured-parent");
    symlink(&real_parent, &alias).unwrap();
    let journal = dir.path().join("child.jsonl");
    let writer = with_scratchpad(
        create_unlisted(&journal, &meta()).unwrap(),
        &alias.join("home"),
    )
    .unwrap();
    assert!(!real_home.join("scratch").exists());
    let canonical_home = real_home.canonicalize().unwrap();
    let scratch = writer.scratchpad().unwrap().unwrap();
    assert_eq!(scratch, root(&canonical_home, &journal));

    // Changing the configured alias cannot redirect an existing writer.
    let other_parent = dir.path().join("other-parent");
    fs::create_dir_all(other_parent.join("home")).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&other_parent, &alias).unwrap();
    assert_eq!(writer.scratchpad().unwrap(), Some(scratch.clone()));
    assert!(!other_parent.join("home/scratch").exists());

    let saved_content = dir.path().join("saved-content");
    fs::rename(&scratch, &saved_content).unwrap();
    symlink(&saved_content, &scratch).unwrap();
    assert!(writer.scratchpad().is_err());
    fs::remove_file(&scratch).unwrap();
    fs::rename(&saved_content, &scratch).unwrap();

    let container = canonical_home.join("scratch");
    let saved_container = dir.path().join("saved-container");
    fs::rename(&container, &saved_container).unwrap();
    symlink(&saved_container, &container).unwrap();
    assert!(writer.scratchpad().is_err());
}

#[test]
fn unchanged_scratch_reuse_skips_sync_but_a_replaced_root_retries_failed_sync() {
    use crate::HOOK;
    each_backend(|store, home| {
        let writer = store.create(&home.join("sync.jsonl"), &meta()).unwrap();
        let arm = |error: bool| {
            HOOK.set(Some((
                "scratch directory sync",
                Box::new(move || {
                    anyhow::ensure!(!error, "injected directory sync failure");
                    Ok(())
                }),
            )))
        };
        arm(false);
        let scratch = writer.scratchpad().unwrap().unwrap();
        assert!(HOOK.take().is_none(), "first allocation must sync");
        arm(true);
        assert_eq!(
            writer.scratchpad().unwrap().as_deref(),
            Some(scratch.as_path())
        );
        assert!(HOOK.take().is_some(), "unchanged reuse must not sync");

        fs::rename(&scratch, scratch.with_extension("old")).unwrap();
        arm(true);
        assert!(
            writer.scratchpad().is_err(),
            "a valid replacement must sync before publication"
        );
        assert!(HOOK.take().is_none());
        arm(false);
        assert_eq!(
            writer.scratchpad().unwrap().as_deref(),
            Some(scratch.as_path())
        );
        assert!(
            HOOK.take().is_none(),
            "a failed sync cannot populate the cache"
        );
    });
}

#[test]
fn forks_get_empty_independent_roots_and_drops_do_not_clean_up() {
    each_backend(|store, home| {
        let source = home.join("source.jsonl");
        let writer = store.create(&source, &meta()).unwrap();
        let original = writer.scratchpad().unwrap().unwrap();
        fs::write(original.join("deliverable"), b"source").unwrap();
        let forked = fork(
            store,
            &home.join("fork.jsonl"),
            &meta(),
            &[],
            &crate::ForkProvenance {
                source_id: source.to_string_lossy().into_owned(),
                source_agent: None,
                source_incarnation: "source".into(),
                source_generation: 0,
                source_publication: 0,
                record_count: 0,
                request_id: None,
                effort: None,
            },
        )
        .unwrap();
        let fork_root = forked.writer.scratchpad().unwrap().unwrap();
        assert_ne!(fork_root, original);
        assert_eq!(fs::read_dir(&fork_root).unwrap().count(), 0);
        drop(forked);
        drop(writer);
        assert!(fork_root.is_dir());
        assert_eq!(fs::read(original.join("deliverable")).unwrap(), b"source");
    });
}

#[test]
fn journal_replacement_is_refused_by_live_and_resumed_writers() {
    each_backend(|store, home| {
        let path = home.join("one.jsonl");
        let writer = store.create(&path, &meta()).unwrap();
        let scratch = writer.scratchpad().unwrap().unwrap();
        fs::rename(&path, home.join("old.jsonl")).unwrap();
        let replacement = store.create(&path, &meta()).unwrap();
        assert!(writer.scratchpad().is_err());
        assert!(replacement.scratchpad().is_err());
        drop(writer);
        drop(replacement);
        assert!(store.open(&path).unwrap().scratchpad().is_err());
        assert!(scratch.is_dir());
    });
}

#[test]
fn a_remount_that_renumbers_the_device_keeps_the_root() {
    each_backend(|store, home| {
        let path = home.join("one.jsonl");
        let writer = store.create(&path, &meta()).unwrap();
        let scratch = writer.scratchpad().unwrap().unwrap();
        drop(writer);
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(owner(&scratch)).unwrap()).unwrap();
        let rewrite = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut value = saved.clone();
            change(&mut value);
            fs::write(owner(&scratch), serde_json::to_vec(&value).unwrap()).unwrap();
            store.open(&path).unwrap().scratchpad()
        };
        // A btrfs subvolume gets a new anonymous device number at every mount.
        let renumbered = rewrite(&|v| v["device"] = (v["device"].as_u64().unwrap() + 1).into());
        if saved["created"].is_null() {
            assert!(
                renumbered.is_err(),
                "no birth time: the device must still match"
            );
        } else {
            assert_eq!(renumbered.unwrap(), Some(scratch.clone()));
            let created = saved["created"].as_u64().unwrap();
            assert!(rewrite(&|v| v["created"] = (created + 1).into()).is_err());
        }
        assert!(rewrite(&|v| v["inode"] = (v["inode"].as_u64().unwrap() + 1).into()).is_err());
        assert_eq!(rewrite(&|_| {}).unwrap(), Some(scratch.clone()));
    });
}

#[test]
fn symlink_entries_and_orphan_roots_are_never_adopted() {
    each_backend(|store, home| {
        for kind in ["parent", "lock", "root", "owner", "orphan"] {
            let path = home.join(format!("{kind}.jsonl"));
            let writer = store.create(&path, &meta()).unwrap();
            let scratch = root(home, &path);
            let outside = home.join(format!("outside-{kind}"));
            fs::create_dir(&outside).unwrap();
            if kind == "parent" {
                symlink(&outside, home.join("scratch")).unwrap();
            } else {
                fs::create_dir(home.join("scratch")).unwrap();
                fs::set_permissions(home.join("scratch"), fs::Permissions::from_mode(0o700))
                    .unwrap();
                match kind {
                    "lock" => {
                        let target = outside.join("target");
                        fs::write(&target, b"do not touch").unwrap();
                        symlink(target, home.join("scratch/.lock")).unwrap();
                    }
                    "root" => symlink(&outside, &scratch).unwrap(),
                    "owner" => {
                        let target = outside.join("target");
                        fs::write(&target, b"do not touch").unwrap();
                        symlink(target, owner(&scratch)).unwrap();
                    }
                    "orphan" => fs::create_dir(&scratch).unwrap(),
                    _ => unreachable!(),
                }
            }
            assert!(writer.scratchpad().is_err(), "accepted {kind}");
            assert_eq!(
                fs::read_dir(&outside).unwrap().count(),
                usize::from(matches!(kind, "lock" | "owner"))
            );
            if kind == "parent" {
                fs::remove_file(home.join("scratch")).unwrap();
            } else {
                fs::remove_dir_all(home.join("scratch")).unwrap();
            }
        }
    });
}

#[test]
fn symlinks_after_allocation_and_journal_symlinks_are_refused() {
    each_backend(|store, home| {
        let path = home.join("one.jsonl");
        let writer = store.create(&path, &meta()).unwrap();
        let scratch = writer.scratchpad().unwrap().unwrap();
        let moved = home.join("saved-content");
        fs::rename(&scratch, &moved).unwrap();
        symlink(&moved, &scratch).unwrap();
        assert!(writer.scratchpad().is_err());
        fs::remove_file(&scratch).unwrap();
        fs::rename(&moved, &scratch).unwrap();
        let owner_path = owner(&scratch);
        let moved_owner = home.join("saved-owner");
        fs::rename(&owner_path, &moved_owner).unwrap();
        symlink(&moved_owner, &owner_path).unwrap();
        assert!(writer.scratchpad().is_err());
        drop(writer);
        let alias = home.join("alias.jsonl");
        symlink(&path, &alias).unwrap();
        assert!(store.open(&alias).is_err());
    });
}

#[test]
fn creation_failures_and_invalid_metadata_are_visible() {
    each_backend(|store, home| {
        let path = home.join("one.jsonl");
        let writer = store.create(&path, &meta()).unwrap();
        fs::write(home.join("scratch"), b"not a directory").unwrap();
        assert!(
            writer
                .scratchpad()
                .unwrap_err()
                .to_string()
                .contains("allocate session scratchpad")
        );
        fs::remove_file(home.join("scratch")).unwrap();
        let scratch = writer.scratchpad().unwrap().unwrap();
        fs::write(owner(&scratch), b"{}").unwrap();
        assert!(writer.scratchpad().is_err());
    });
}

#[test]
fn managed_permissions_are_private_and_unsafe_permissions_are_rejected() {
    each_backend(|store, home| {
        let writer = store.create(&home.join("one.jsonl"), &meta()).unwrap();
        let scratch = writer.scratchpad().unwrap().unwrap();
        for path in [home.join("scratch"), scratch.clone()] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o700);
        }
        for path in [owner(&scratch), home.join("scratch/.lock")] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o600);
        }
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(writer.scratchpad().is_err());
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(owner(&scratch), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(writer.scratchpad().is_err());
    });
}

#[test]
fn simultaneous_allocations_are_idempotent() {
    each_backend(|store, home| {
        let writer: Arc<dyn SessionWriter> =
            Arc::from(store.create(&home.join("one.jsonl"), &meta()).unwrap());
        let paths = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..12)
                .map(|_| {
                    let writer = writer.clone();
                    scope.spawn(move || writer.scratchpad().unwrap().unwrap())
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(paths.iter().all(|path| path == &paths[0]));
        assert_eq!(fs::read_dir(&paths[0]).unwrap().count(), 0);
    });
}
