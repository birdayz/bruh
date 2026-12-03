//! Linked profile regressions use synthetic files, never a personal profile.

use super::*;
use serde_json::json;
use std::path::Path;

fn source(root: &Path, name: &str, generation: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::create_dir(&path).unwrap();
    generation_files(&path, generation);
    path
}

fn generation_files(path: &Path, generation: &str) {
    std::fs::write(path.join("cookies.sqlite"), generation).unwrap();
    std::fs::write(path.join("prefs.js"), generation).unwrap();
}

fn link(home: &Path, source: &Path, base: &Path) {
    adopt_into(home, Some(source.to_str().unwrap()), base).unwrap();
}

fn read_generation(path: &Path) -> String {
    std::fs::read_to_string(path.join("cookies.sqlite")).unwrap()
}

fn session(path: &Path, value: Option<&str>) {
    let cookies: Vec<_> = value
        .into_iter()
        .map(|value| {
            json!({
                "host": "login.example.test", "name": "session", "value": value,
                "path": "/", "secure": true, "httponly": true, "sameSite": 1,
                "originAttributes": {"userContextId": 0, "privateBrowsingId": 0}
            })
        })
        .collect();
    let mut bytes = b"mozLz40\0".to_vec();
    bytes.extend(lz4_flex::compress_prepend_size(
        &serde_json::to_vec(&json!({"cookies": cookies})).unwrap(),
    ));
    std::fs::write(path.join("sessionstore.jsonlz4"), bytes).unwrap();
}

fn write_binding(base: &Path, source: &Path) {
    std::fs::write(
        base.join(SOURCE_LINK),
        serde_json::to_vec(&json!({"version": 1, "source": source})).unwrap(),
    )
    .unwrap();
}

fn assert_no_clones(root: &Path) {
    assert!(std::fs::read_dir(root).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("base-session-")
    }));
}

#[test]
fn adoption_publishes_canonical_owner_only_binding_with_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "original");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);

    assert_eq!(read_generation(&base), "original");
    assert_eq!(
        linked_source(&base).unwrap(),
        Some(from.canonicalize().unwrap())
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(base.join(SOURCE_LINK)).unwrap()).unwrap();
    assert_eq!(
        metadata,
        json!({"version": 1, "source": from.canonicalize().unwrap()})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(base.join(SOURCE_LINK))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&base).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn linked_launches_refresh_without_changing_source_base_or_open_clones() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "imported");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    let binding = std::fs::read(base.join(SOURCE_LINK)).unwrap();

    generation_files(&from, "first-launch");
    let first = crate::snapshot::clone(&base).unwrap();
    generation_files(&from, "second-launch");
    let second = crate::snapshot::clone(&base).unwrap();
    assert_ne!(first.path(), second.path());
    assert_eq!(read_generation(first.path()), "first-launch");
    assert_eq!(read_generation(second.path()), "second-launch");
    assert_eq!(read_generation(&base), "imported");
    assert_eq!(std::fs::read(base.join(SOURCE_LINK)).unwrap(), binding);
    for clone in [&first, &second] {
        assert!(!clone.path().join(SOURCE_LINK).exists());
    }
    std::fs::write(first.path().join("cookies.sqlite"), "runtime-only").unwrap();
    assert_eq!(read_generation(&from), "second-launch");
    assert_eq!(read_generation(second.path()), "second-launch");
    drop(first);
    drop(second);
    assert_no_clones(dir.path());
    assert_eq!(read_generation(&from), "second-launch");
    assert_eq!(read_generation(&base), "imported");
}

#[test]
fn linked_clone_uses_current_session_cookies_and_does_not_resurrect_old_ones() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "persistent");
    // This fixture exercises session-only state, not persistent cookie storage.
    std::fs::remove_file(from.join("cookies.sqlite")).unwrap();
    let base = dir.path().join("base");
    session(&from, Some("old-fixture"));
    link(dir.path(), &from, &base);
    let old_sidecar = std::fs::read(base.join(crate::session_cookies::SIDECAR)).unwrap();

    session(&from, Some("fresh-fixture"));
    let fresh = crate::snapshot::clone(&base).unwrap();
    let cookies = crate::session_cookies::load(fresh.path()).unwrap();
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0]["value"]["value"], "fresh-fixture");
    assert!(!fresh.path().join("sessionstore.jsonlz4").exists());
    session(&from, None);
    let empty = crate::snapshot::clone(&base).unwrap();
    assert!(
        crate::session_cookies::load(empty.path())
            .unwrap()
            .is_empty()
    );
    std::fs::remove_file(from.join("sessionstore.jsonlz4")).unwrap();
    let absent = crate::snapshot::clone(&base).unwrap();
    assert!(
        crate::session_cookies::load(absent.path())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        std::fs::read(base.join(crate::session_cookies::SIDECAR)).unwrap(),
        old_sidecar
    );
    assert_eq!(crate::session_cookies::load(fresh.path()).unwrap(), cookies);
}

#[test]
fn linked_clone_keeps_base_user_js_but_filters_source_runtime_state() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "initial");
    let base = dir.path().join("base");
    std::fs::write(from.join("user.js"), "source-customization").unwrap();
    std::fs::write(from.join("places.sqlite"), "private-history").unwrap();
    std::fs::write(from.join("bruh.pid"), "0").unwrap();
    let storage = from.join("storage/default/https+++login.example.test");
    std::fs::create_dir_all(storage.join("ls")).unwrap();
    std::fs::write(storage.join("ls/data.sqlite"), "local-storage").unwrap();
    std::fs::create_dir(storage.join("idb")).unwrap();
    std::fs::write(storage.join("idb/database.sqlite"), "offline-database").unwrap();
    link(dir.path(), &from, &base);
    assert!(!base.join("user.js").exists());
    let without_override = crate::snapshot::clone(&base).unwrap();
    assert!(!without_override.path().join("user.js").exists());
    std::fs::write(base.join("user.js"), "base-customization").unwrap();
    generation_files(&from, "current");
    let clone = crate::snapshot::clone(&base).unwrap();
    assert_eq!(read_generation(clone.path()), "current");
    assert_eq!(
        std::fs::read_to_string(clone.path().join("user.js")).unwrap(),
        "base-customization"
    );
    assert_eq!(
        std::fs::read_to_string(
            clone
                .path()
                .join("storage/default/https+++login.example.test/idb/database.sqlite")
        )
        .unwrap(),
        "offline-database"
    );
    for excluded in ["places.sqlite", "bruh.pid", SOURCE_LINK] {
        assert!(!clone.path().join(excluded).exists(), "copied {excluded}");
    }
    assert_eq!(
        std::fs::read_to_string(
            clone
                .path()
                .join("storage/default/https+++login.example.test/ls/data.sqlite")
        )
        .unwrap(),
        "local-storage"
    );
    assert_eq!(
        std::fs::read_to_string(from.join("user.js")).unwrap(),
        "source-customization"
    );
}

#[test]
fn low_level_copy_stays_static_and_never_copies_or_follows_source_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "selected");
    let other = source(dir.path(), "other", "not-selected");
    write_binding(&from, &other);
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    let linked = crate::snapshot::clone(&base).unwrap();
    assert_eq!(read_generation(linked.path()), "selected");
    assert!(!linked.path().join(SOURCE_LINK).exists());

    copy_into(&from, &base).unwrap();
    assert!(linked_source(&base).unwrap().is_none());
    assert!(!base.join(SOURCE_LINK).exists());
    generation_files(&from, "changed-after-static-copy");
    let static_clone = crate::snapshot::clone(&base).unwrap();
    assert_eq!(read_generation(static_clone.path()), "selected");
}

#[test]
fn unlink_keeps_original_static_snapshot_and_existing_clones() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "original-snapshot");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    generation_files(&from, "current-source");
    let running = crate::snapshot::clone(&base).unwrap();
    assert!(unlink(&base).unwrap());
    assert!(!unlink(&base).unwrap());
    assert!(linked_source(&base).unwrap().is_none());
    assert_eq!(read_generation(running.path()), "current-source");
    let static_clone = crate::snapshot::clone(&base).unwrap();
    assert_eq!(read_generation(static_clone.path()), "original-snapshot");
    assert_eq!(read_generation(&from), "current-source");
}

#[test]
fn failed_reselection_preserves_both_previous_binding_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let original = source(dir.path(), "original", "working");
    let broken = source(dir.path(), "broken", "incomplete");
    std::fs::write(
        broken.join("sessionstore.jsonlz4"),
        "invalid-session-fixture",
    )
    .unwrap();
    let base = dir.path().join("base");
    link(dir.path(), &original, &base);
    let binding = std::fs::read(base.join(SOURCE_LINK)).unwrap();
    assert!(adopt_into(dir.path(), Some(broken.to_str().unwrap()), &base).is_err());
    assert_eq!(read_generation(&base), "working");
    assert_eq!(std::fs::read(base.join(SOURCE_LINK)).unwrap(), binding);
    assert_eq!(
        linked_source(&base).unwrap(),
        Some(original.canonicalize().unwrap())
    );
}

#[test]
fn missing_or_invalid_linked_source_fails_instead_of_using_stale_base() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "stale-fallback-must-not-run");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    std::fs::remove_dir_all(&from).unwrap();
    assert!(linked_source(&base).is_err());
    assert!(crate::snapshot::clone(&base).is_err());
    assert_no_clones(dir.path());
    std::fs::create_dir(&from).unwrap();
    assert!(linked_source(&base).is_err());
    assert!(crate::snapshot::clone(&base).is_err());
    assert_no_clones(dir.path());
    assert_eq!(read_generation(&base), "stale-fallback-must-not-run");
}

#[test]
fn malformed_unknown_or_oversized_binding_fails_without_echoing_contents() {
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "original");
    let base = dir.path().join("base");
    copy_into(&from, &base).unwrap();
    for contents in [
        "invalid-private-fixture".to_string(),
        json!({"version": 999, "source": from}).to_string(),
        json!({"version": 1, "source": "relative-source"}).to_string(),
        json!({"version": 1}).to_string(),
        "x".repeat(1024 * 1024),
    ] {
        std::fs::write(base.join(SOURCE_LINK), contents).unwrap();
        let error = linked_source(&base).unwrap_err();
        assert!(!format!("{error:#}").contains("invalid-private-fixture"));
        assert!(crate::snapshot::clone(&base).is_err());
        assert_no_clones(dir.path());
    }
    // Removing the authorization must not require successfully parsing it.
    assert!(unlink(&base).unwrap());
    assert!(linked_source(&base).unwrap().is_none());
}

#[test]
fn binding_rejects_source_destination_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let base = source(dir.path(), "base", "static");
    let nested = source(&base, "nested", "nested");
    std::fs::write(dir.path().join("prefs.js"), "ancestor-profile").unwrap();
    for candidate in [&base, &nested, &dir.path().to_path_buf()] {
        write_binding(&base, &candidate.canonicalize().unwrap());
        assert!(
            linked_source(&base).is_err(),
            "accepted {}",
            candidate.display()
        );
        assert!(crate::snapshot::clone(&base).is_err());
        assert_no_clones(dir.path());
    }
}

#[cfg(unix)]
#[test]
fn binding_and_replaced_source_symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "authorized");
    let other = source(dir.path(), "other", "not-authorized");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    let moved = dir.path().join("binding-elsewhere");
    std::fs::rename(base.join(SOURCE_LINK), &moved).unwrap();
    symlink(&moved, base.join(SOURCE_LINK)).unwrap();
    assert!(linked_source(&base).is_err());
    assert!(crate::snapshot::clone(&base).is_err());
    std::fs::remove_file(base.join(SOURCE_LINK)).unwrap();
    std::fs::rename(&moved, base.join(SOURCE_LINK)).unwrap();

    std::fs::remove_dir_all(&from).unwrap();
    symlink(&other, &from).unwrap();
    assert!(linked_source(&base).is_err());
    assert!(crate::snapshot::clone(&base).is_err());
    assert_no_clones(dir.path());
    assert_eq!(read_generation(&other), "not-authorized");
}

#[cfg(unix)]
#[test]
fn symlinked_profile_markers_do_not_authorize_an_empty_snapshot() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "authorized");
    let other = source(dir.path(), "other", "not-authorized");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    for name in ["prefs.js", "cookies.sqlite"] {
        std::fs::remove_file(from.join(name)).unwrap();
        symlink(other.join(name), from.join(name)).unwrap();
    }
    assert!(linked_source(&base).is_err());
    assert!(crate::snapshot::clone(&base).is_err());
    assert_no_clones(dir.path());
    assert!(adopt_into(dir.path(), Some(from.to_str().unwrap()), &base).is_err());
    assert_eq!(read_generation(&base), "authorized");
    assert_eq!(read_generation(&other), "not-authorized");
}

#[cfg(unix)]
#[test]
fn unreadable_linked_credentials_fail_without_leaking_a_clone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let from = source(dir.path(), "source", "original");
    let base = dir.path().join("base");
    link(dir.path(), &from, &base);
    let credentials = from.join("cookies.sqlite");
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&credentials).is_ok() {
        // A privileged test runner can read mode-000 files.
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
        return;
    }
    let result = crate::snapshot::clone(&base);
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(result.is_err());
    assert_no_clones(dir.path());
    assert_eq!(read_generation(&base), "original");
}

#[test]
fn concurrent_reselection_and_clones_never_mix_source_generations() {
    let dir = tempfile::tempdir().unwrap();
    let sources = [
        source(dir.path(), "old", "old"),
        source(dir.path(), "new", "new"),
    ];
    let base = dir.path().join("base");
    link(dir.path(), &sources[0], &base);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for i in 0..12 {
                link(dir.path(), &sources[i % sources.len()], &base);
            }
        });
        for _ in 0..3 {
            scope.spawn(|| {
                for _ in 0..12 {
                    let clone = crate::snapshot::clone(&base).unwrap();
                    let generation = read_generation(clone.path());
                    assert!(matches!(generation.as_str(), "old" | "new"));
                    assert_eq!(
                        generation,
                        std::fs::read_to_string(clone.path().join("prefs.js")).unwrap()
                    );
                    assert!(!clone.path().join(SOURCE_LINK).exists());
                }
            });
        }
    });
    assert_no_clones(dir.path());
}
