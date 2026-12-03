//! Finding the profile someone actually browses with, and copying it.
//!
//! The point of this file is one request: the agent's browser should be signed
//! in to the same sites as the browser the user already uses.
//!
//! It cannot literally use the same profile. **A Firefox profile is
//! single-writer**, held by an advisory lock for as long as a browser has it
//! open, and a second Firefox told to use it refuses to start. So the profile is
//! selected explicitly by a command, which imports a base and remembers the
//! source. Each browser launch snapshots that source afresh: authentication can
//! rotate even when a cookie's expiry is far away. Legacy/unlinked bases remain
//! static. Neither kind of snapshot ever writes back to the real profile.
//!
//! Durable authentication can live in cookies, localStorage or IndexedDB,
//! including IndexedDB's external files. Preserve those stores and their origin
//! metadata; exclude caches, OPFS, privileged origins, extensions and history.
//! IndexedDB can be large, but dropping it silently loses some sites' sessions.
//! SQLite databases are normalized from stable private copies, never opened in
//! the source profile. Cross-store/live-blob consistency remains best-effort.

use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Reserved selection metadata, never imported from another profile or cloned.
const SOURCE_LINK: &str = ".bruh-source.json";
const MAX_SOURCE_LINK: u64 = 16 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct SourceLink {
    version: u32,
    source: PathBuf,
}

/// A profile Firefox knows about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub path: PathBuf,
    /// Whether a browser holds it *right now*. Not a reason to skip it — the
    /// profile someone is using is exactly the one they mean — but the reason
    /// this file copies rather than opens.
    pub held: bool,
    /// When it was last written, for choosing between profiles nobody is using.
    pub used: Option<SystemTime>,
}

/// Where Firefox keeps profiles, packaging by packaging.
pub fn roots(home: &Path) -> Vec<PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    roots_with_config(home, config_home.as_deref())
}

fn roots_with_config(home: &Path, config_home: Option<&Path>) -> Vec<PathBuf> {
    // XDG base directories must be absolute; empty/relative values are invalid.
    let config_home = config_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".config"));
    vec![
        home.join(".mozilla/firefox"),
        config_home.join("mozilla/firefox"),
        // Flatpak and snap each give Firefox its own home, and a user with both
        // has two sets of profiles that know nothing about each other.
        home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
        home.join("snap/firefox/common/.mozilla/firefox"),
    ]
}

/// One `[Section]` of a `profiles.ini`, as key/value pairs.
///
/// Hand-parsed because the format is two rules — a bracketed section name, then
/// `key=value` lines — and an INI crate would be a dependency for that.
fn sections(text: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut out: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name.to_string(), Vec::new()));
        } else if let Some((key, value)) = line.split_once('=')
            && let Some((_, pairs)) = out.last_mut()
        {
            pairs.push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    out
}

fn get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Every profile a `profiles.ini` declares, with the ones an installation calls
/// its default marked by returning them first.
pub fn list(root: &Path) -> Vec<Profile> {
    let Ok(text) = std::fs::read_to_string(root.join("profiles.ini")) else {
        return Vec::new();
    };
    let sections = sections(&text);

    // `[InstallXXXX] Default=<path>` is the modern per-installation default, and
    // there is one section per Firefox that has ever run from a given directory.
    // A machine with release, ESR and Nightly has three, pointing at three
    // different profiles, which is why "the default profile" is not a question
    // with one answer.
    let installed: Vec<&str> = sections
        .iter()
        .filter(|(name, _)| name.starts_with("Install"))
        .filter_map(|(_, pairs)| get(pairs, "Default"))
        .collect();

    let mut out = Vec::new();
    for (name, pairs) in &sections {
        if !name.starts_with("Profile") {
            continue;
        }
        let Some(path) = get(pairs, "Path") else {
            continue;
        };
        let relative = get(pairs, "IsRelative").is_none_or(|v| v != "0");
        let full = if relative {
            root.join(path)
        } else {
            PathBuf::from(path)
        };
        if !full.is_dir() {
            continue;
        }
        let legacy_default = get(pairs, "Default") == Some("1");
        let install_default = installed.contains(&path);
        out.push((
            install_default,
            legacy_default,
            Profile {
                name: get(pairs, "Name").unwrap_or(path).to_string(),
                held: held_by_a_live_browser(&full),
                used: last_used(&full),
                path: full,
            },
        ));
    }

    // Ordered by how strong a claim each has to being "the" profile, then by
    // recency, so `discover` is a `find` rather than a pile of conditionals.
    out.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.used.cmp(&a.2.used))
    });
    out.into_iter().map(|(_, _, p)| p).collect()
}

/// The profile to copy, across every root.
///
/// A profile a browser is holding right now wins outright: whatever the files
/// say, the one in use is the one its owner means. Otherwise the ordering from
/// `list` decides — an installation's declared default, then the legacy
/// `Default=1`, then whichever was written most recently.
pub fn discover(home: &Path) -> Option<Profile> {
    let all: Vec<Profile> = roots(home).iter().flat_map(|root| list(root)).collect();
    all.iter()
        .filter(|p| p.held)
        .max_by_key(|p| p.used)
        .cloned()
        .or_else(|| all.into_iter().next())
}

/// A profile by name, for when discovery picks the wrong one of twelve.
pub fn named(home: &Path, name: &str) -> Option<Profile> {
    let direct = PathBuf::from(name);
    if direct.is_dir() {
        return Some(Profile {
            name: name.to_string(),
            path: direct.clone(),
            held: held_by_a_live_browser(&direct),
            used: last_used(&direct),
        });
    }
    roots(home)
        .iter()
        .flat_map(|root| list(root))
        .find(|p| p.name == name)
}

/// Whether a browser holds this profile now.
///
/// Firefox symlinks `lock` to `<address>:+<pid>`, and the `+` appears only when
/// it also took the fcntl lock. A stale symlink from a browser that crashed is
/// common — this machine had eleven — so the pid is checked for life rather than
/// trusted.
fn held_by_a_live_browser(profile: &Path) -> bool {
    let Ok(target) = std::fs::read_link(profile.join("lock")) else {
        return false;
    };
    let target = target.to_string_lossy();
    let Some(tail) = target.rsplit(':').next() else {
        return false;
    };
    match tail.trim_start_matches('+').parse::<u32>() {
        Err(_) => false,
        Ok(pid) => Path::new(&format!("/proc/{pid}")).exists(),
    }
}

/// When the profile was last written, judged by the files a running browser
/// touches rather than by the directory, whose mtime barely moves.
fn last_used(profile: &Path) -> Option<SystemTime> {
    [
        "cookies.sqlite",
        "prefs.js",
        "sessionstore-backups",
        "places.sqlite",
    ]
    .iter()
    .filter_map(|name| std::fs::metadata(profile.join(name)).ok()?.modified().ok())
    .max()
}

/// The base bruh's browsers clone — the destination of an explicit import.
///
/// One definition, used both by `Browser` when it launches and by the command
/// that populates it, because a copy into a directory nothing reads is the kind
/// of bug that takes an hour to see.
pub fn agent_profile() -> PathBuf {
    if let Some(explicit) = std::env::var_os("BRUH_FIREFOX_PROFILE") {
        return PathBuf::from(explicit);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    owned_profile(&home)
}

/// Prefer the organized profile, but do not abandon a legacy shared profile
/// that could not yet be moved (for example because an older process holds it).
pub(crate) fn owned_profile(home: &Path) -> PathBuf {
    let old = home.join(".bruh/firefox");
    let new = home.join(".bruh/browser/firefox/default");
    if !new.exists() && old.is_dir() {
        old
    } else {
        new
    }
}

/// Reclaim abandoned default-base clones and old PID-only fallbacks. This does
/// not create a browser or a missing profile directory; call after migration.
/// Explicit profile overrides are swept separately when their browser launches.
pub fn gc_owned(home: &Path) -> usize {
    crate::snapshot::collect(
        &home.join(".bruh/browser/firefox/default"),
        SystemTime::now(),
    )
}

/// Move old owned profiles, without merging, deleting, or moving live profiles.
/// Callers with an explicit profile override must opt out of this migration.
/// Returned diagnostics name anything retained; no core/browser code prints.
pub fn migrate_owned(home: &Path) -> Result<Vec<String>> {
    let root = home.join(".bruh");
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut notes = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let (destination, owner) = if name == "firefox" {
            ("default".to_owned(), None)
        } else if let Some(suffix) = name.strip_prefix("firefox-") {
            if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let owner = suffix.parse::<u32>().ok();
            (format!("default-{suffix}"), owner)
        } else {
            continue;
        };
        let from = entry.path();
        if !entry.file_type()?.is_dir() {
            notes.push(format!(
                "left {} in place: not a regular profile directory",
                from.display()
            ));
            continue;
        }
        let pid = std::fs::read_to_string(from.join("bruh.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let unknown_lock = match std::fs::symlink_metadata(from.join("lock")) {
            Ok(meta) => !meta.file_type().is_symlink(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        if unknown_lock
            || crate::firefox::held_by_a_live_browser(&from)
            || owner.is_some_and(process_alive)
            || pid.is_some_and(process_alive)
        {
            notes.push(format!(
                "left {} in place: profile may be in use (lock or owning process)",
                from.display()
            ));
            continue;
        }
        let into = root.join("browser/firefox").join(destination);
        if std::fs::symlink_metadata(&into).is_ok() {
            notes.push(format!(
                "left {} in place: {} already exists",
                from.display(),
                into.display()
            ));
            continue;
        }
        bruh_core::private_dir(into.parent().expect("profile has a parent"))?;
        #[cfg(unix)]
        {
            // Persist the new container hierarchy before removing the old name.
            std::fs::File::open(root.join("browser"))?.sync_all()?;
            std::fs::File::open(&root)?.sync_all()?;
        }
        match rename_profile_no_replace(&from, &into) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    std::fs::File::open(&root)?.sync_all()?;
                    std::fs::File::open(into.parent().expect("profile has a parent"))?
                        .sync_all()?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && into.is_dir() => {}
            Err(e) => notes.push(format!(
                "could not move {} to {}: {e}",
                from.display(),
                into.display()
            )),
        }
    }
    Ok(notes)
}

/// The existence check above is only a diagnostic fast path. A concurrent
/// launcher can create even an empty destination before the rename; plain POSIX
/// rename would remove that directory. Never fall back to a replacing rename.
fn rename_profile_no_replace(from: &Path, into: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let path = |p: &Path| {
            CString::new(p.as_os_str().as_bytes())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        };
        let from = path(from)?;
        let into = path(into)?;
        // SAFETY: both paths are valid, live, NUL-terminated strings.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                into.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(from.as_ptr(), into.as_ptr(), libc::RENAME_EXCL) };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (from, into);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic no-replace profile migration is unavailable",
        ))
    }
}

pub(crate) fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 1 {
            return true;
        }
        unsafe {
            libc::kill(pid, 0) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// What a copy left out, and what it brought.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Copied {
    pub files: usize,
    pub bytes: u64,
    pub session_cookies: usize,
    pub skipped_session_cookies: usize,
}

/// Whether a path inside a profile is worth copying.
///
/// Pure, and the whole policy in one place. Two kinds of thing are dropped:
/// bulk that has nothing to do with being signed in, and state that would make
/// the copy behave as though it were the original.
pub fn skip(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let Some(first) = parts.first().map(String::as_str) else {
        return false;
    };

    // A copied lock would announce a browser that is not running, and a copied
    // pidfile is ours to write.
    if matches!(
        first,
        "lock" | ".parentlock" | "parent.lock" | ".bruh-firefox.pid" | "bruh.pid"
    ) {
        return true;
    }
    // Firefox's downgrade protection. `compatibility.ini` records the version
    // that last used the profile, and a Firefox older than that refuses to open
    // it at all: "This profile was last used with a newer version of this
    // application. Please create a new profile." Measured — the profile came
    // from Nightly and the browser on PATH was the release build, and every
    // navigation failed. Leaving it out lets whichever Firefox opens the copy
    // write its own.
    if first == "compatibility.ini"
        || first == SOURCE_LINK
        || first.starts_with("sessionstore")
        || first == crate::session_cookies::SIDECAR
    {
        return true;
    }
    // Extensions can open and select tabs the model did not ask for. Their
    // executables, registration and storage all stay behind; site credentials
    // do not depend on them. Handler associations stay behind for the same
    // boundary: a browser action must not launch a desktop application.
    if first == "extensions"
        || first == "extensions.json"
        || first == "browser-extension-data"
        || first == "handlers.json"
        || first == "user.js"
        || first.starts_with("addon")
        || first.starts_with("extension-")
    {
        return true;
    }
    // Crash reports and telemetry: 41M here, and none of it is a login.
    if matches!(
        first,
        "crashes"
            | "minidumps"
            | "datareporting"
            | "saved-telemetry-pings"
            | "security_state"
            | "cache2"
            | "startupcache"
            | "shader-cache"
            | "thumbnails"
            | "sessionstore-backups"
    ) {
        return true;
    }
    // Browsing history and its indexes. Large, and the agent has no business
    // reading where its owner has been.
    if first.starts_with("places.sqlite")
        || first.starts_with("favicons.sqlite")
        || first.starts_with("domain_to_categories.sqlite")
        || first.starts_with("gmp-")
    {
        return true;
    }
    // Durable auth may use localStorage or IndexedDB. Keep the whole IDB
    // directory: structured-cloned values can reference external blob files.
    // Cache API and OPFS are not imported implicitly; unknown stores remain
    // excluded rather than importing arbitrary bulk or executable state.
    if first == "storage" {
        if parts
            .get(2)
            .is_some_and(|origin| origin.starts_with("moz-extension") || origin == "chrome")
        {
            return true;
        }
        return match parts.get(1).map(String::as_str) {
            Some("archives" | "temporary" | "to-be-removed") => true,
            // Legacy persistent web origins can live in `permanent`; never
            // import its chrome-privileged or other non-web origins.
            Some("permanent")
                if parts.get(2).is_some_and(|origin| {
                    !origin.starts_with("https+++") && !origin.starts_with("http+++")
                }) =>
            {
                true
            }
            // Origin metadata keeps storage identity/attributes intact, so
            // container and partition stores are not flattened into default.
            Some("default" | "permanent") => match parts.get(3).map(String::as_str) {
                None => false,
                Some(name) => name != "ls" && name != "idb" && !name.starts_with('.'),
            },
            None => false,
            _ => true,
        };
    }
    false
}

/// Replace `into` with a static copy of `from`, without future source access.
///
/// Wholesale, because the alternative is merging two profiles and deciding which
/// side of a conflict is newer — a problem with no good answer, when re-running
/// the command costs a minute. Stage the import before replacing the base under
/// its exclusive lock; snapshots must not see half of the old and half of the
/// new profile. A login removed in the original cannot survive in the base.
pub fn copy_into(from: &Path, into: &Path) -> Result<Copied> {
    copy_into_selected(from, into, false)
}

fn source_path(from: &Path, into: &Path) -> Result<PathBuf> {
    let regular = |name| std::fs::symlink_metadata(from.join(name)).is_ok_and(|m| m.is_file());
    if !regular("prefs.js") && !regular("cookies.sqlite") {
        bail!(
            "{} does not look like a Firefox profile — no prefs.js and no cookies.sqlite",
            from.display()
        );
    }
    let from = from.canonicalize()?;
    if from == into {
        bail!("the source and the destination are the same directory");
    }
    if into.starts_with(&from) || from.starts_with(into) {
        bail!(
            "source {} and destination {} overlap, and copying a directory into itself does not end",
            from.display(),
            into.display()
        );
    }

    Ok(from)
}

fn copy_into_selected(from: &Path, into: &Path, linked: bool) -> Result<Copied> {
    let into = crate::snapshot::base_path(into)?;
    let from = source_path(from, &into)?;
    let _lock = crate::snapshot::lock(&into, true)?;
    // Older bruh versions may still open this directory directly. Do not
    // replace a live legacy profile, even though new browsers use clones.
    if crate::firefox::held_by_a_live_browser(&into) {
        bail!(
            "{} is open in a browser — close it before replacing the base",
            into.display()
        );
    }
    let parent = into.parent().context("base profile needs a parent")?;
    let staging = crate::snapshot::temporary_dir(parent, ".bruh-profile-import-")?;
    let copied = copy_contents(&from, staging.path())?;
    if linked {
        write_source(staging.path(), &from)?;
    }
    // Keep the old base until publication succeeds, so a failed rename does
    // not destroy the only working copy of the credentials.
    let backup = crate::snapshot::temporary_dir(parent, ".bruh-profile-backup-")?;
    let previous = backup.path().join("previous");
    let had_base = into.exists();
    if had_base {
        std::fs::rename(&into, &previous)?;
    }
    if let Err(e) = std::fs::rename(staging.path(), &into) {
        if had_base && std::fs::rename(&previous, &into).is_err() {
            let saved = backup.keep();
            bail!(
                "replacing {}: {e}; previous base retained at {}",
                into.display(),
                saved.join("previous").display()
            );
        }
        return Err(e).with_context(|| format!("replacing {}", into.display()));
    }
    Ok(copied)
}

/// Fill an already-owned fresh directory, without publishing a base or taking
/// another lock. Used by explicit imports and by authorized linked launches.
pub(crate) fn copy_contents(from: &Path, into: &Path) -> Result<Copied> {
    let from = source_path(from, into)?;
    let mut copied = Copied::default();
    walk(&from, into, Path::new(""), &mut copied)?;
    crate::session_cookies::import(&from, into, &mut copied)?;
    Ok(copied)
}

fn write_source(base: &Path, source: &Path) -> Result<()> {
    use std::io::Write;
    let bytes = serde_json::to_vec(&SourceLink {
        version: 1,
        source: source.to_path_buf(),
    })?;
    ensure!(
        bytes.len() as u64 <= MAX_SOURCE_LINK,
        "profile source path is too long"
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(base.join(SOURCE_LINK))?.write_all(&bytes)?;
    Ok(())
}

/// Called under the base lock. Never discover a source or follow binding chains.
pub(crate) fn linked_source(base: &Path) -> Result<Option<PathBuf>> {
    use std::io::Read;
    let path = base.join(SOURCE_LINK);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("reading selected Firefox profile"),
    };
    let read = || -> Result<PathBuf> {
        ensure!(
            meta.is_file(),
            "profile source metadata is not a regular file"
        );
        ensure!(
            meta.len() <= MAX_SOURCE_LINK,
            "profile source metadata is too large"
        );
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(MAX_SOURCE_LINK + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_SOURCE_LINK,
            "profile source metadata is too large"
        );
        let link: SourceLink = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid profile source metadata"))?;
        ensure!(
            link.version == 1,
            "unsupported profile source metadata version"
        );
        ensure!(link.source.is_absolute(), "profile source must be absolute");
        let source = source_path(&link.source, base)?;
        ensure!(
            source == link.source,
            "selected profile path now points somewhere else"
        );
        Ok(source)
    };
    read().map(Some).context(
        "cannot snapshot the selected Firefox profile; select it again with \
         :browser-profile <source>, or use :browser-profile --unlink for the original static import",
    )
}

/// Revoke future source access without reading the source, even if metadata is
/// malformed. The original import and already-open browsers are unchanged.
pub fn unlink(base: &Path) -> Result<bool> {
    let base = crate::snapshot::base_path(base)?;
    let _lock = crate::snapshot::lock(&base, true)?;
    match std::fs::remove_file(base.join(SOURCE_LINK)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).context("removing selected Firefox profile"),
    }
}

fn walk(from: &Path, into: &Path, relative: &Path, copied: &mut Copied) -> Result<()> {
    let source = from.join(relative);
    let entries = match std::fs::read_dir(&source) {
        Ok(entries) => entries,
        // Files in a live source can disappear; other failures must not
        // publish an incomplete base over the last working import.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !relative.as_os_str().is_empty() => {
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", source.display())),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let here = relative.join(&name);
        if skip(&here) {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", entry.path().display())),
        };
        if kind.is_dir() {
            bruh_core::private_dir(&into.join(&here))?;
            walk(from, into, &here, copied)?;
        } else if kind.is_file() {
            if crate::sqlite_snapshot::sidecar(&from.join(&here))? {
                continue;
            }
            match crate::sqlite_snapshot::copy(&from.join(&here), &into.join(&here)) {
                Ok(bytes) => {
                    copied.files += 1;
                    copied.bytes += bytes;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("copying {}", from.join(&here).display()));
                }
            }
        }
        // Symlinks are not followed. The only ones Firefox makes are locks.
    }
    Ok(())
}

/// What `adopt` did, in the words it reports.
pub struct Adopted {
    pub from: Profile,
    pub into: PathBuf,
    pub copied: Copied,
}

impl std::fmt::Display for Adopted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            // No figure for excluded bulk: counting it would walk caches and
            // other site data for a number nobody acts on.
            "copied {} ({}) into {} — {} files, {:.0} MB. History, caches, and \
             OPFS and extensions were left behind; cookies, \
             logins, localStorage and IndexedDB (including external files) were not. Selected this source for fresh copies \
             on every browser launch, including future login changes; \
             already-open browsers are unchanged. :browser-profile --unlink stops future source access. Session cookies: {} imported, {} skipped \
             (container/private/partitioned){}",
            self.from.name,
            self.from.path.display(),
            self.into.display(),
            self.copied.files,
            self.copied.bytes as f64 / 1_048_576.0,
            self.copied.session_cookies,
            self.copied.skipped_session_cookies,
            if self.from.held {
                ". It was open in a browser at the time, so anything written \
                 during the copy may be missing — close ordinary Firefox cleanly if a new login is missing"
            } else {
                ""
            }
        )
    }
}

/// Refresh the base that bruh's browsers clone from somebody's real profile.
///
/// Explicit selection authorizes future snapshots from this exact source.
/// Re-running replaces the initial import and selection together; launches
/// never discover a different source or merge changes back into this one.
pub fn adopt(home: &Path, source: Option<&str>) -> Result<Adopted> {
    adopt_into(home, source, &agent_profile())
}

/// Import into an explicit base, including a frontend's --browser-profile override.
pub fn adopt_into(home: &Path, source: Option<&str>, into: &Path) -> Result<Adopted> {
    let from = match source {
        Some(name) => named(home, name).with_context(|| {
            format!("no profile called `{name}`, and no directory at that path")
        })?,
        None => discover(home).context(
            "no Firefox profile found. Looked for profiles.ini under ~/.mozilla/firefox, \
             $XDG_CONFIG_HOME/mozilla/firefox (default ~/.config/mozilla/firefox), \
             and the flatpak and snap homes",
        )?,
    };
    let copied = copy_into_selected(&from.path, into, true)?;
    Ok(Adopted {
        from,
        into: into.to_path_buf(),
        copied,
    })
}

#[cfg(test)]
#[path = "profile_link_tests.rs"]
mod link_tests;

#[cfg(test)]
#[path = "profile_migration_tests.rs"]
mod migration_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A `profiles.ini` with the shape a real one has, from the machine that
    /// prompted this file: three installations declaring three different
    /// defaults, a legacy `Default=1` pointing at a fourth, and profiles listed
    /// out of order with the `[General]` section last.
    const INI: &str = "\
[Profile7]
Name=default-release-2
IsRelative=1
Path=ahviybze.default-release-2

[Install4F96D1932A9F858E]
Default=uewq25f4.default-release-6
Locked=1

[Profile1]
Name=default
IsRelative=1
Path=2dit3dtg.default
Default=1

[InstallCF146F38BCAB2D21]
Default=nq5natd1.default-esr
Locked=1

[Profile0]
Name=default-esr
IsRelative=1
Path=nq5natd1.default-esr

[Profile6]
Name=default-release-6
IsRelative=1
Path=uewq25f4.default-release-6

[Profile9]
Name=elsewhere
IsRelative=0
Path=/somewhere/else

[General]
StartWithLastProfile=1
";

    /// Every profile the ini mentions, as directories, so `list` can see them.
    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = dir.path().join(".mozilla/firefox");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("profiles.ini"), INI).unwrap();
        for name in [
            "ahviybze.default-release-2",
            "uewq25f4.default-release-6",
            "2dit3dtg.default",
            "nq5natd1.default-esr",
        ] {
            let p = root.join(name);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("prefs.js"), "// prefs").unwrap();
        }
        (dir, root)
    }

    #[test]
    fn sections_are_parsed_in_order_with_their_pairs() {
        let parsed = sections("[A]\nx=1\n\n; comment\n[B]\ny = 2\nz=3\n");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "A");
        assert_eq!(get(&parsed[0].1, "x"), Some("1"));
        assert_eq!(get(&parsed[1].1, "y"), Some("2"), "values are trimmed");
        assert_eq!(get(&parsed[1].1, "Z"), Some("3"), "keys are case-blind");
    }

    #[test]
    fn a_value_containing_an_equals_sign_keeps_it() {
        let parsed = sections("[A]\nPath=a=b\n");
        assert_eq!(get(&parsed[0].1, "Path"), Some("a=b"));
    }

    #[test]
    fn an_installations_default_outranks_the_legacy_one() {
        let (_dir, root) = root();
        let found = list(&root);
        let names: Vec<&str> = found.iter().map(|p| p.name.as_str()).collect();
        // The three install defaults come first — only two of them exist as
        // directories here — and `Default=1` ranks below them.
        assert!(
            names[0] == "default-esr" || names[0] == "default-release-6",
            "an install default should lead, got {names:?}"
        );
        let legacy = names.iter().position(|n| *n == "default").unwrap();
        let installs = names
            .iter()
            .filter(|n| matches!(**n, "default-esr" | "default-release-6"))
            .count();
        assert_eq!(installs, 2);
        assert!(
            legacy > 1,
            "the legacy default should rank below both install defaults, got {names:?}"
        );
    }

    #[test]
    fn a_profile_the_ini_mentions_but_disk_does_not_is_not_listed() {
        let (_dir, root) = root();
        let names: Vec<String> = list(&root).into_iter().map(|p| p.name).collect();
        assert!(
            !names.iter().any(|n| n == "elsewhere"),
            "an absolute path that does not exist is not a profile: {names:?}"
        );
    }

    #[test]
    fn a_relative_path_hangs_off_the_root_and_an_absolute_one_does_not() {
        let (_dir, root) = root();
        let esr = list(&root)
            .into_iter()
            .find(|p| p.name == "default-esr")
            .expect("the esr profile");
        assert_eq!(esr.path, root.join("nq5natd1.default-esr"));
    }

    #[test]
    fn no_ini_means_no_profiles_rather_than_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(list(dir.path()).is_empty());
    }

    #[test]
    fn every_packaging_root_is_looked_at() {
        let roots = roots_with_config(Path::new("/home/x"), None);
        assert!(roots.contains(&PathBuf::from("/home/x/.config/mozilla/firefox")));
        assert!(roots.iter().any(|r| r.ends_with(".mozilla/firefox")));
        assert!(
            roots.iter().any(|r| r.to_string_lossy().contains("flatpak")
                || r.to_string_lossy().contains(".var/app"))
        );
        assert!(roots.iter().any(|r| r.to_string_lossy().contains("snap")));
    }

    #[test]
    fn xdg_config_home_overrides_the_default_config_root() {
        let roots = roots_with_config(Path::new("/home/x"), Some(Path::new("/custom/config")));
        assert!(roots.contains(&PathBuf::from("/custom/config/mozilla/firefox")));
        assert!(!roots.contains(&PathBuf::from("/home/x/.config/mozilla/firefox")));
        assert!(roots.contains(&PathBuf::from("/home/x/.mozilla/firefox")));
    }

    #[test]
    fn invalid_xdg_config_home_falls_back_to_dot_config() {
        for value in ["", "relative/config"] {
            assert_eq!(
                roots_with_config(Path::new("/home/x"), Some(Path::new(value))),
                roots_with_config(Path::new("/home/x"), None),
            );
        }
    }

    #[test]
    fn profiles_in_xdg_roots_are_found_with_relative_paths_resolved() {
        let home = tempfile::tempdir().unwrap();
        let custom = tempfile::tempdir().unwrap();
        for config_home in [None, Some(custom.path())] {
            let roots = roots_with_config(home.path(), config_home);
            let root = &roots[1];
            let profile = root.join("test.default-release");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                root.join("profiles.ini"),
                "[Profile0]\nName=default-release\nIsRelative=1\nPath=test.default-release\n",
            )
            .unwrap();
            let found: Vec<_> = roots.iter().flat_map(|root| list(root)).collect();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].name, "default-release");
            assert_eq!(found[0].path, profile);
        }
    }

    /// The auth-storage allowlist preserves supported durable stores without
    /// importing cache/OPFS bulk, privileged data or browsing history.
    #[test]
    fn the_bulk_is_skipped_and_the_credentials_are_not() {
        for keep in [
            "cookies.sqlite",
            "cookies.sqlite-wal",
            "key4.db",
            "logins.json",
            "cert9.db",
            "permissions.sqlite",
            "prefs.js",
            "storage.sqlite",
            // localStorage: where a signed-in single-page application keeps its
            // token, and small enough to bring.
            "storage/default/https+++mail.example.com/ls/data.sqlite",
            "storage/default/https+++mail.example.com/.metadata-v2",
            "storage/default/https+++mail.example.com/idb/1234.sqlite",
            "storage/default/https+++mail.example.com/idb/1234.files/1",
            "storage/default/https+++mail.example.com^userContextId=2/idb/1234.sqlite",
            "storage/permanent/https+++mail.example.com/idb/1234.sqlite",
            "webappsstore.sqlite",
        ] {
            assert!(!skip(Path::new(keep)), "should be copied: {keep}");
        }
        for drop in [
            "storage/default/https+++mail.example.com/cache/foo",
            // OPFS may be large; it is not part of the supported auth stores.
            "storage/default/https+++mail.example.com/fs/data.sqlite",
            // Whatever Firefox adds next is skipped by default, because this is
            // an allowlist.
            "storage/default/https+++mail.example.com/somethingnew/x",
            "storage/permanent/chrome/idb/x.sqlite",
            "storage/default/chrome/idb/x.sqlite",
            "storage/permanent/moz-extension+++uuid/idb/x.sqlite",
            "storage/future-root/https+++mail.example.com/idb/x.sqlite",
            "storage/archives/anything",
            "storage/temporary/anything",
            // Extension code, registration and data can all act independently
            // of the page the model is driving.
            "addons.json",
            "addonStartup.json.lz4",
            "browser-extension-data/uBlock0@raymondhill.net/storage.js",
            "extension-dnr/uBlock0@raymondhill.net",
            "extension-preferences.json",
            "extension-settings.json",
            "extension-store/menus.json",
            "extensions.json",
            "extensions/uBlock0@raymondhill.net.xpi",
            "storage/default/moz-extension+++uuid/ls/data.sqlite",
            // Do not preserve a route from a URL to a desktop application, or
            // a source user.js that can undo the agent browser's guardrails.
            "handlers.json",
            "user.js",
            "places.sqlite",
            "places.sqlite-wal",
            "favicons.sqlite",
            "datareporting/session-state.json",
            "crashes/events/x",
            "minidumps/x.dmp",
            "saved-telemetry-pings/x",
            "security_state/data.safe.bin",
            "cache2/entries/x",
            "gmp-widevinecdm/manifest.json",
            "sessionstore-backups/recovery.jsonlz4",
            // A copied lock claims a browser that is not running.
            "lock",
            ".parentlock",
            "parent.lock",
            "bruh.pid",
            ".bruh-firefox.pid",
            // Firefox refuses to open a profile a newer Firefox wrote.
            "compatibility.ini",
        ] {
            assert!(skip(Path::new(drop)), "should be skipped: {drop}");
        }
    }

    #[test]
    fn a_copy_replaces_the_destination_wholesale() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("real");
        let into = dir.path().join("agent");
        std::fs::create_dir_all(from.join("storage/default/site/ls")).unwrap();
        std::fs::create_dir_all(from.join("storage/default/site/idb")).unwrap();
        std::fs::write(from.join("prefs.js"), "// prefs").unwrap();
        std::fs::write(from.join("cookies.sqlite"), "cookies").unwrap();
        std::fs::write(from.join("storage/default/site/ls/data.sqlite"), "token").unwrap();
        std::fs::write(from.join("storage/default/site/idb/big"), "x".repeat(4096)).unwrap();
        std::fs::write(from.join("places.sqlite"), "history").unwrap();
        std::fs::create_dir_all(from.join("extensions")).unwrap();
        std::fs::write(from.join("extensions/surprise.xpi"), "extension").unwrap();

        // Something stale in the destination, which must not survive.
        std::fs::create_dir_all(&into).unwrap();
        std::fs::write(into.join("stale-login"), "old").unwrap();

        let copied = copy_into(&from, &into).expect("the copy");

        assert!(into.join("cookies.sqlite").exists());
        assert!(into.join("storage/default/site/ls/data.sqlite").exists());
        assert!(
            into.join("storage/default/site/idb/big").exists(),
            "IndexedDB external files must survive"
        );
        assert!(!into.join("places.sqlite").exists(), "history");
        assert!(!into.join("extensions").exists(), "extensions");
        assert!(
            !into.join("stale-login").exists(),
            "the destination is replaced, not merged — a login removed in the \
             original must not survive in the copy"
        );
        assert_eq!(
            copied.files, 4,
            "prefs, cookies, localStorage and IndexedDB"
        );
    }

    #[test]
    fn a_directory_that_is_not_a_profile_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("not-a-profile");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("README"), "hello").unwrap();
        let err = copy_into(&from, &dir.path().join("agent")).unwrap_err();
        assert!(err.to_string().contains("does not look like"), "{err}");
    }

    #[test]
    fn copying_a_profile_into_itself_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("real");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("prefs.js"), "// prefs").unwrap();
        assert!(copy_into(&from, &from).is_err());
        let inside = from.join("nested/agent");
        let err = copy_into(&from, &inside).unwrap_err();
        assert!(err.to_string().contains("does not end"), "{err}");
    }

    #[test]
    fn importing_into_an_alias_or_ancestor_of_the_source_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("real");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("cookies.sqlite"), "login").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&from, &alias).unwrap();
        assert!(copy_into(&from, &alias).is_err());
        assert!(copy_into(&from, dir.path()).is_err());
        assert_eq!(
            std::fs::read_to_string(from.join("cookies.sqlite")).unwrap(),
            "login"
        );
    }

    #[test]
    fn failed_import_keeps_the_previous_base() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("real");
        let base = dir.path().join("base");
        std::fs::create_dir(&from).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(from.join("cookies.sqlite"), "new").unwrap();
        std::fs::write(base.join("cookies.sqlite"), "old").unwrap();
        let unreadable = from.join("cookies.sqlite");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = copy_into(&from, &base);
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(base.join("cookies.sqlite")).unwrap(),
            "old"
        );
    }

    #[test]
    fn adoption_uses_the_explicit_base_and_explains_snapshot_lifetime() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("real");
        let base = dir.path().join("custom-base");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("cookies.sqlite"), "login").unwrap();
        let adopted = adopt_into(dir.path(), Some(from.to_str().unwrap()), &base).unwrap();
        assert_eq!(adopted.into, base);
        assert!(
            adopted
                .to_string()
                .contains("already-open browsers are unchanged")
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(base.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            std::fs::read_to_string(base.join("cookies.sqlite")).unwrap(),
            "login"
        );
    }

    #[test]
    fn a_stale_lock_does_not_make_a_profile_look_held() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().to_path_buf();
        // A pid that cannot be running: the kernel's maximum is far below this.
        std::os::unix::fs::symlink("127.0.1.1:+4294967000", profile.join("lock")).unwrap();
        assert!(
            !held_by_a_live_browser(&profile),
            "eleven of twelve locks on the machine that prompted this were stale"
        );
    }

    #[test]
    fn our_own_process_looks_like_a_live_holder() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().to_path_buf();
        let me = std::process::id();
        std::os::unix::fs::symlink(format!("127.0.1.1:+{me}"), profile.join("lock")).unwrap();
        assert!(held_by_a_live_browser(&profile));
    }
}
