use super::*;

#[test]
fn legacy_profiles_move_without_losing_contents_and_migration_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".bruh");
    for name in ["firefox", "firefox-2147483646", "firefox-not-a-pid"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("cookies.sqlite"), b"fixture cookies").unwrap();
    }
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    std::fs::write(root.join("sessions/one.jsonl"), b"keep here").unwrap();
    assert!(migrate_owned(dir.path()).unwrap().is_empty());
    for name in ["default", "default-2147483646"] {
        assert_eq!(
            std::fs::read(
                root.join("browser/firefox")
                    .join(name)
                    .join("cookies.sqlite")
            )
            .unwrap(),
            b"fixture cookies"
        );
    }
    assert!(!root.join("firefox").exists());
    assert!(!root.join("firefox-2147483646").exists());
    assert!(root.join("firefox-not-a-pid").is_dir());
    assert_eq!(
        std::fs::read(root.join("sessions/one.jsonl")).unwrap(),
        b"keep here"
    );
    assert!(migrate_owned(dir.path()).unwrap().is_empty());
    assert_eq!(
        owned_profile(dir.path()),
        root.join("browser/firefox/default")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(root.join("browser"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}

#[test]
fn destination_conflicts_do_not_merge_or_overwrite_either_profile() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join(".bruh/firefox");
    let new = dir.path().join(".bruh/browser/firefox/default");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    std::fs::write(old.join("prefs.js"), "old").unwrap();
    std::fs::write(new.join("prefs.js"), "new").unwrap();
    assert_eq!(migrate_owned(dir.path()).unwrap().len(), 1);
    assert_eq!(
        std::fs::read_to_string(old.join("prefs.js")).unwrap(),
        "old"
    );
    assert_eq!(
        std::fs::read_to_string(new.join("prefs.js")).unwrap(),
        "new"
    );
}

#[cfg(unix)]
#[test]
fn live_profiles_owners_and_unknown_locks_are_not_moved() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".bruh");
    let shared = root.join("firefox");
    let owner = root.join(format!("firefox-{}", std::process::id()));
    let unknown = root.join("firefox-2147483646");
    for p in [&shared, &owner, &unknown] {
        std::fs::create_dir_all(p).unwrap();
    }
    std::os::unix::fs::symlink(
        format!("127.0.0.1:+{}", std::process::id()),
        shared.join("lock"),
    )
    .unwrap();
    std::os::unix::fs::symlink("unknown-lock-format", unknown.join("lock")).unwrap();
    assert_eq!(migrate_owned(dir.path()).unwrap().len(), 3);
    assert!(shared.is_dir() && owner.is_dir() && unknown.is_dir());
    assert_eq!(owned_profile(dir.path()), shared);
    std::fs::remove_file(unknown.join("lock")).unwrap();
    std::fs::write(unknown.join("lock"), "not a symlink").unwrap();
    assert_eq!(migrate_owned(dir.path()).unwrap().len(), 3);
}

#[cfg(unix)]
#[test]
fn symlink_sources_and_destinations_are_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".bruh");
    let actual = dir.path().join("personal-profile");
    std::fs::create_dir_all(&actual).unwrap();
    std::fs::create_dir_all(root.join("browser/firefox")).unwrap();
    std::os::unix::fs::symlink(&actual, root.join("firefox")).unwrap();
    assert_eq!(migrate_owned(dir.path()).unwrap().len(), 1);
    assert_eq!(std::fs::read_link(root.join("firefox")).unwrap(), actual);
    std::fs::remove_file(root.join("firefox")).unwrap();
    std::fs::create_dir(root.join("firefox")).unwrap();
    std::os::unix::fs::symlink("missing-target", root.join("browser/firefox/default")).unwrap();
    assert_eq!(migrate_owned(dir.path()).unwrap().len(), 1);
    assert!(root.join("firefox").is_dir());
}

#[test]
fn a_fresh_home_needs_no_migration_and_uses_the_new_layout() {
    let dir = tempfile::tempdir().unwrap();
    assert!(migrate_owned(dir.path()).unwrap().is_empty());
    assert_eq!(
        owned_profile(dir.path()),
        dir.path().join(".bruh/browser/firefox/default")
    );
    assert!(!dir.path().join(".bruh").exists());
}

#[test]
fn migration_rename_never_replaces_even_an_empty_destination() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("legacy");
    let into = dir.path().join("new");
    std::fs::create_dir(&from).unwrap();
    std::fs::create_dir(&into).unwrap();
    std::fs::write(from.join("cookies.sqlite"), b"original").unwrap();
    assert!(rename_profile_no_replace(&from, &into).is_err());
    assert_eq!(
        std::fs::read(from.join("cookies.sqlite")).unwrap(),
        b"original"
    );
    assert_eq!(std::fs::read_dir(&into).unwrap().count(), 0);
}
