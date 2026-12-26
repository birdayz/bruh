//! Private per-launch profiles, and the short-lived lock protecting the base.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

/// Old PID-only fallbacks were persistent, so keep a grace period for recovery.
const LEGACY_KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Resolve aliases before choosing the lock file. It sits outside the base so
/// replacing the directory cannot replace the inode other readers locked.
pub(crate) fn base_path(base: &Path) -> Result<PathBuf> {
    match base.canonicalize() {
        Ok(path) => {
            anyhow::ensure!(path.file_name().is_some(), "base profile needs a name");
            Ok(path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = base
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            bruh_core::private_dir(parent)?;
            Ok(parent
                .canonicalize()?
                .join(base.file_name().context("base profile needs a name")?))
        }
        Err(e) => Err(e).with_context(|| format!("resolving base profile {}", base.display())),
    }
}

pub(crate) fn lock(base: &Path, exclusive: bool) -> Result<File> {
    let mut name = base
        .file_name()
        .context("base profile needs a name")?
        .to_os_string();
    name.push(".bruh-lock");
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(base.with_file_name(name))?;
    if exclusive {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    Ok(file)
}

pub(crate) fn temporary_dir(parent: &Path, prefix: &str) -> Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

#[cfg(test)]
pub(crate) fn clone(base: &Path) -> Result<TempDir> {
    clone_with_source(base).map(|(profile, _)| profile)
}

pub(crate) fn clone_with_source(base: &Path) -> Result<(TempDir, Option<PathBuf>)> {
    let base = base_path(base)?;
    let (parent, prefix) = location(&base);
    bruh_core::private_dir(&parent)?;
    let now = SystemTime::now();
    sweep(&parent, &prefix, now);
    let created = now
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();
    let profile = temporary_dir(
        &parent,
        &format!("{prefix}{created}-{}-", std::process::id()),
    )?;
    let _lock = lock(&base, false)?;
    let source = crate::profiles::linked_source(&base)?;
    if let Some(source) = &source {
        crate::profiles::copy_contents(source, profile.path()).context(
            "could not snapshot the selected Firefox profile; check the source or select it again with :browser-profile",
        )?;
        // Keep explicit automation-base customizations, never the source's
        // user.js. Selection, contents and override share one base lock.
        let prefs = base.join("user.js");
        match std::fs::symlink_metadata(&prefs) {
            Ok(meta) => {
                anyhow::ensure!(meta.is_file(), "base user.js must be a regular file");
                std::fs::copy(&prefs, profile.path().join("user.js"))
                    .context("copying customized base user.js")?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("reading customized base user.js"),
        }
    } else {
        match std::fs::metadata(&base) {
            Ok(_) => copy(&base, profile.path(), Path::new(""))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("reading the base profile"),
        }
    }
    Ok((profile, source))
}

fn location(base: &Path) -> (PathBuf, String) {
    let parent = base.parent().expect("resolved base has a parent");
    // An older bruh may still hold the legacy base and prevent its migration.
    if base.file_name().is_some_and(|n| n == "firefox")
        && parent.file_name().is_some_and(|n| n == ".bruh")
    {
        return (parent.join("browser/firefox"), "default-session-".into());
    }
    (
        parent.to_path_buf(),
        format!("{}-session-", base.file_name().unwrap().to_string_lossy()),
    )
}

fn copy(from: &Path, into: &Path, relative: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from.join(relative))? {
        let entry = entry?;
        let here = relative.join(entry.file_name());
        // Imports ignore the real browser's user.js. An explicitly customized
        // base user.js, however, belongs to the owner of this automation base.
        if crate::profiles::skip(&here)
            && here != Path::new("user.js")
            && here != Path::new(crate::session_cookies::SIDECAR)
        {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            bruh_core::private_dir(&into.join(&here))?;
            copy(from, into, &here)?;
        } else if kind.is_file() {
            if crate::sqlite_snapshot::sidecar(&entry.path())? {
                continue;
            }
            crate::sqlite_snapshot::copy(&entry.path(), &into.join(&here))
                .with_context(|| format!("cloning {}", entry.path().display()))?;
        }
        // Never follow symlinks back into the base or somebody's real profile.
    }
    Ok(())
}

/// Startup uses this without resolving/creating a missing base or container.
pub(crate) fn collect(base: &Path, now: SystemTime) -> usize {
    let (parent, prefix) = location(base);
    sweep(&parent, &prefix, now)
}

fn sweep(parent: &Path, prefix: &str, now: SystemTime) -> usize {
    // Do not follow a container symlink into a directory we do not own.
    if !std::fs::symlink_metadata(parent).is_ok_and(|m| m.is_dir()) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
        let Some(owner) = name
            .to_str()
            .and_then(|name| collectible_owner(name, prefix, now, modified))
        else {
            continue;
        };
        if crate::profiles::process_alive(owner) {
            continue;
        }
        // A former fallback/clone may have been explicitly selected as a base.
        // New browsers do not hold a Firefox lock on their base, but their
        // import/snapshot lock file persists beside it. Never collect one.
        let mut marker = name;
        marker.push(".bruh-lock");
        if !matches!(std::fs::symlink_metadata(parent.join(marker)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        if crate::firefox::reap_abandoned(&entry.path())
            && std::fs::remove_dir_all(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Recognize only owned names. Age is a grace period for old persistent
/// fallbacks, never an excuse to bypass the caller's process/lock checks.
fn collectible_owner(
    name: &str,
    prefix: &str,
    now: SystemTime,
    modified: Option<SystemTime>,
) -> Option<u32> {
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let owner = if let Some(suffix) = name.strip_prefix(prefix) {
        let parts: Vec<_> = suffix.split('-').collect();
        let (created, owner, random) = match parts.as_slice() {
            // Current names: Unix seconds, bruh pid, random allocation suffix.
            [created, owner, random] if numeric(created) => {
                (Some(created.parse::<u64>().ok()?), *owner, *random)
            }
            // Before timestamps: still disposable, and still safe to sweep.
            [owner, random] => (None, *owner, *random),
            _ => return None,
        };
        if random.is_empty() || !random.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        if let Some(created) = created
            && created > now.duration_since(UNIX_EPOCH).ok()?.as_secs()
        {
            return None;
        }
        owner
    } else {
        let owner = name.strip_prefix(prefix.strip_suffix("session-")?)?;
        if now.duration_since(modified?).ok()? < LEGACY_KEEP {
            return None;
        }
        owner
    };
    if !numeric(owner) {
        return None;
    }
    owner.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_are_independent_and_keep_credentials_but_not_runtime_state() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(base.join("storage/default/site/ls")).unwrap();
        for (name, value) in [
            ("cookies.sqlite", "cookies"),
            ("cookies.sqlite-wal", "wal"),
            ("key4.db", "keys"),
            ("logins.json", "logins"),
            ("storage/default/site/ls/data.sqlite", "token"),
            ("user.js", "// custom"),
            ("bruh.pid", "123"),
            (".parentlock", "lock"),
            ("compatibility.ini", "newer Firefox"),
        ] {
            std::fs::write(base.join(name), value).unwrap();
        }
        std::os::unix::fs::symlink("cookies.sqlite", base.join("linked")).unwrap();
        let a = clone(&base).unwrap();
        let b = clone(&base).unwrap();
        assert_ne!(a.path(), b.path());
        for name in [
            "cookies.sqlite",
            "cookies.sqlite-wal",
            "key4.db",
            "logins.json",
            "storage/default/site/ls/data.sqlite",
            "user.js",
        ] {
            assert_eq!(
                std::fs::read(a.path().join(name)).unwrap(),
                std::fs::read(base.join(name)).unwrap()
            );
        }
        for name in ["bruh.pid", ".parentlock", "compatibility.ini", "linked"] {
            assert!(!a.path().join(name).exists());
        }
        std::fs::write(a.path().join("cookies.sqlite"), "changed").unwrap();
        assert_eq!(
            std::fs::read_to_string(base.join("cookies.sqlite")).unwrap(),
            "cookies"
        );
        assert_eq!(
            std::fs::read_to_string(b.path().join("cookies.sqlite")).unwrap(),
            "cookies"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            a.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let path = a.path().to_path_buf();
        drop(a);
        assert!(!path.exists());
        assert!(b.path().exists());
    }

    #[test]
    fn cloning_a_missing_base_does_not_create_or_import_one() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let profile = clone(&base).unwrap();
        assert!(profile.path().is_dir());
        assert!(!base.exists());
    }

    #[test]
    fn an_invalid_base_fails_without_leaving_a_clone() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::write(&base, "not a directory").unwrap();
        assert!(clone(&base).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2); // base and lock
    }

    #[test]
    fn unreadable_credentials_fail_the_clone_instead_of_signing_out_silently() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        let cookies = base.join("cookies.sqlite");
        std::fs::write(&cookies, "login").unwrap();
        std::fs::set_permissions(&cookies, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = clone(&base);
        std::fs::set_permissions(&cookies, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2); // base and lock
    }

    #[tokio::test]
    async fn cancelling_while_copy_is_blocked_does_not_leak_its_eventual_result() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let exclusive = lock(&base, true).unwrap();
        let starting = tokio::spawn(async move {
            crate::firefox::launch(&crate::firefox::Config {
                binary: "must-not-be-launched".into(),
                profile: base,
                fresh_profile: false,
                persistent: false,
                headless: true,
                viewport: (1280, 800),
                watchable: false,
                system_access: false,
            })
            .await
        });
        let clones = || {
            std::fs::read_dir(dir.path()).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("base-session-")
            })
        };
        for _ in 0..100 {
            if clones() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let reserved = clones();
        starting.abort();
        let result = starting.await;
        drop(exclusive);
        assert!(
            reserved,
            "worker did not reserve a clone before taking the base lock"
        );
        assert!(matches!(result, Err(e) if e.is_cancelled()));
        for _ in 0..100 {
            if !clones() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!clones());
    }

    #[test]
    fn base_lock_allows_parallel_readers_but_excludes_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let a = lock(&base, false).unwrap();
        let b = lock(&base, false).unwrap();
        let writer = OpenOptions::new()
            .write(true)
            .open(base.with_file_name("base.bruh-lock"))
            .unwrap();
        assert!(writer.try_lock().is_err());
        drop(a);
        assert!(writer.try_lock().is_err());
        drop(b);
        // A concurrent fork can briefly inherit the readers until exec closes
        // their CLOEXEC descriptors. Test release, not that scheduling race.
        for _ in 0..100 {
            if writer.try_lock().is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("base lock was not released after the readers dropped");
    }

    #[test]
    fn sweeping_keeps_live_owners_foreign_processes_and_legacy_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let dead = dir.path().join("base-session-2147483646-old");
        let live = dir
            .path()
            .join(format!("base-session-{}-live", std::process::id()));
        let foreign = dir.path().join("base-session-2147483646-foreign");
        let legacy = dir.path().join("base-2147483646");
        for path in [&dead, &live, &foreign, &legacy] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(foreign.join("bruh.pid"), std::process::id().to_string()).unwrap();
        std::os::unix::fs::symlink(&legacy, dir.path().join("base-session-2147483646-link"))
            .unwrap();
        sweep(dir.path(), "base-session-", SystemTime::now());
        assert!(!dead.exists());
        assert!(live.exists());
        assert!(foreign.exists());
        assert!(legacy.exists());
        assert!(dir.path().join("base-session-2147483646-link").is_symlink());
    }

    #[test]
    fn names_include_creation_seconds_and_owner_but_remain_unique() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let profile = clone(&base).unwrap();
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let name = profile.path().file_name().unwrap().to_str().unwrap();
        let parts: Vec<_> = name
            .strip_prefix("base-session-")
            .unwrap()
            .split('-')
            .collect();
        assert_eq!(parts.len(), 3);
        assert!((before..=after).contains(&parts[0].parse::<u64>().unwrap()));
        assert_eq!(parts[1].parse::<u32>().unwrap(), std::process::id());
        assert!(!parts[2].is_empty());
        assert_ne!(profile.path(), clone(&base).unwrap().path());
    }

    #[test]
    fn gc_recognizes_both_clone_formats_and_ages_only_legacy_fallbacks() {
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let old = now - LEGACY_KEEP;
        let owner = |name, modified| collectible_owner(name, "base-session-", now, modified);
        assert_eq!(owner("base-session-1900000000-123-abcXYZ", None), Some(123));
        assert_eq!(owner("base-session-123-abcXYZ", None), Some(123));
        assert_eq!(owner("base-123", Some(old)), Some(123));
        assert_eq!(owner("base-123", Some(old + Duration::from_secs(1))), None);
        assert_eq!(owner("base-123", None), None);
        assert_eq!(owner("base-123", Some(now + Duration::from_secs(1))), None);
        for name in [
            "base",
            "other-123",
            "base-backup",
            "base-+123",
            "base-session-2000000001-123-abcXYZ", // future clock
            "base-session-99999999999999999999-123-abcXYZ", // overflow
            "base-session-not-a-date-123-abcXYZ",
            "base-session-1900000000-999999999999999-abcXYZ", // invalid pid
            "base-session-1900000000-123-",
            "base-session-1900000000-123-abc-extra",
            "base-session-123-",
            "base-session-123-abc_xyz",
        ] {
            assert_eq!(owner(name, Some(old)), None, "must not collect {name}");
        }
    }

    fn modified(path: &Path, when: SystemTime) {
        File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    #[test]
    fn gc_removes_orphans_and_expired_fallbacks_but_never_active_or_uncertain_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let old = now - LEGACY_KEEP;
        let live_owner = format!("base-session-1900000000-{}-abcdef", std::process::id());
        let live_fallback = format!("base-{}", std::process::id());
        let deleted = [
            "base-session-1900000000-2147483646-abcdef",
            "base-session-2147483646-abcdef",
            "base-2147483646",
        ];
        let kept = [
            "base",
            "base-2147483645",                           // recent fallback
            "base-2147483644",                           // promoted to a base
            "other-2147483646",                          // another base's fallback
            "base-session-2000000001-2147483646-abcdef", // future timestamp
            "base-session-1900000000-2147483646-locked",
            "base-session-1900000000-2147483646-unknown",
            "base-session-1900000000-2147483646-junkpid",
            "base-session-1900000000-2147483646-promoted",
            ".bruh-profile-import-abcdef",
            ".bruh-profile-backup-abcdef",
            &live_owner,
            &live_fallback,
        ];
        for name in deleted.iter().chain(kept.iter()) {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("cookies.sqlite"), "credentials").unwrap();
            modified(&path, old);
        }
        modified(&dir.path().join("base-2147483645"), now);
        std::fs::write(dir.path().join("base-2147483644.bruh-lock"), "").unwrap();
        std::fs::write(
            dir.path()
                .join("base-session-1900000000-2147483646-promoted.bruh-lock"),
            "",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            format!("127.0.0.1:+{}", std::process::id()),
            dir.path()
                .join("base-session-1900000000-2147483646-locked/lock"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "unrecognized",
            dir.path()
                .join("base-session-1900000000-2147483646-unknown/lock"),
        )
        .unwrap();
        std::fs::write(
            dir.path()
                .join("base-session-1900000000-2147483646-junkpid/bruh.pid"),
            "unrecognized",
        )
        .unwrap();
        let linked = dir
            .path()
            .join("base-session-1900000000-2147483646-symlink");
        std::os::unix::fs::symlink(dir.path().join("base"), &linked).unwrap();

        assert_eq!(sweep(dir.path(), "base-session-", now), deleted.len());
        for name in deleted {
            assert!(!dir.path().join(name).exists(), "not collected: {name}");
        }
        for name in kept {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(name).join("cookies.sqlite")).unwrap(),
                "credentials",
                "changed: {name}"
            );
        }
        assert!(linked.is_symlink());
        assert_eq!(sweep(dir.path(), "base-session-", now), 0);
    }

    #[test]
    fn launch_collects_only_its_configured_bases_old_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - LEGACY_KEEP - Duration::from_secs(1);
        let expired = dir.path().join("custom-2147483646");
        let other = dir.path().join("other-2147483646");
        for path in [&expired, &other] {
            std::fs::create_dir(path).unwrap();
            modified(path, old);
        }
        let profile = clone(&dir.path().join("custom")).unwrap();
        assert!(!expired.exists());
        assert!(other.exists());
        assert!(profile.path().exists());
    }

    #[test]
    fn startup_gc_works_without_a_browser_and_does_not_follow_container_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(crate::profiles::gc_owned(dir.path()), 0);
        assert!(!dir.path().join(".bruh").exists());
        let container = dir.path().join(".bruh/browser/firefox");
        let orphan = container.join("default-session-2147483646-abcdef");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::create_dir(container.join("default")).unwrap();
        assert_eq!(crate::profiles::gc_owned(dir.path()), 1);
        assert!(!orphan.exists());
        assert!(container.join("default").exists());
        std::fs::create_dir(&orphan).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::rename(&container, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &container).unwrap();
        assert_eq!(crate::profiles::gc_owned(dir.path()), 0);
        assert!(orphan.exists());
    }

    #[test]
    fn imports_and_concurrent_clones_never_mix_base_versions() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let sources: Vec<_> = ["old", "new"]
            .iter()
            .map(|value| {
                let source = dir.path().join(value);
                std::fs::create_dir(&source).unwrap();
                std::fs::write(source.join("cookies.sqlite"), value).unwrap();
                std::fs::write(source.join("prefs.js"), value).unwrap();
                source
            })
            .collect();
        crate::profiles::copy_into(&sources[0], &base).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..20 {
                    crate::profiles::copy_into(&sources[i % 2], &base).unwrap();
                }
            });
            for _ in 0..3 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        let profile = clone(&base).unwrap();
                        assert_eq!(
                            std::fs::read(profile.path().join("cookies.sqlite")).unwrap(),
                            std::fs::read(profile.path().join("prefs.js")).unwrap()
                        );
                    }
                });
            }
        });
    }

    // Invoked in separate test processes below: no process-global environment
    // mutation, and both clones stay alive until their parent releases them.
    #[test]
    fn clone_in_child_process() {
        let Some(base) = std::env::var_os("BRUH_TEST_CLONE_BASE") else {
            return;
        };
        let ready = PathBuf::from(std::env::var_os("BRUH_TEST_CLONE_READY").unwrap());
        let profile = clone(Path::new(&base)).unwrap();
        // Renamed into place: the parent reads it as soon as it exists.
        let partial = ready.with_extension("partial");
        std::fs::write(&partial, profile.path().to_str().unwrap()).unwrap();
        std::fs::rename(&partial, &ready).unwrap();
        for _ in 0..3000 {
            if ready.with_extension("release").exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("parent did not release the clone");
    }

    #[test]
    fn separate_processes_share_the_base_without_sharing_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("cookies.sqlite"), "login").unwrap();
        let mut children: Vec<_> = (0..2)
            .map(|i| {
                let ready = dir.path().join(format!("ready-{i}"));
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "snapshot::tests::clone_in_child_process"])
                    .env("BRUH_TEST_CLONE_BASE", &base)
                    .env("BRUH_TEST_CLONE_READY", &ready)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                (child, ready)
            })
            .collect();
        // Bounded for a hang, not for speed: a loaded machine can take many
        // seconds to start two test processes.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !children
            .iter()
            .all(|(_, ready)| std::fs::read_to_string(ready).is_ok_and(|s| !s.is_empty()))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the clones never reported their profiles"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let paths: Vec<_> = children
            .iter()
            .map(|(_, ready)| PathBuf::from(std::fs::read_to_string(ready).unwrap()))
            .collect();
        assert_ne!(paths[0], paths[1]);
        // A third process's sweep must leave both live owners alone.
        let third = clone(&base).unwrap();
        for path in &paths {
            assert_eq!(
                std::fs::read_to_string(path.join("cookies.sqlite")).unwrap(),
                "login"
            );
            assert_ne!(path, third.path());
        }
        for (child, ready) in &mut children {
            std::fs::write(ready.with_extension("release"), "").unwrap();
            assert!(child.wait().unwrap().success());
        }
        assert!(paths.iter().all(|p| !p.exists()));
        assert!(base.exists());
    }

    #[test]
    fn legacy_base_clones_use_the_browser_namespace() {
        assert_eq!(
            location(Path::new("/home/x/.bruh/firefox")),
            (
                PathBuf::from("/home/x/.bruh/browser/firefox"),
                "default-session-".into()
            )
        );
    }
}
