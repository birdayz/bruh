//! A journal's durable inbox and the index of journals that may need work
//! ([RFC 0035](../../../docs/rfcs/0035-durable-execution.md)).
//!
//! Both are plain files beside the journal, outside it: the inbox is written
//! by producers that do not hold the journal's lease, so it cannot be a journal
//! record. A per-inbox lock serializes publication with marker removal; it is
//! independent of the journal lease. Every entry is created
//! whole (written to a temporary name, synced, then linked into place), so a
//! crash leaves either nothing or a complete entry, and leftover temporary
//! files are ignored.
//!
//! - `<journal>.inbox/<id>.json`: one `StoredInput` per entry.
//! - `<index>/<fnv1a64(journal path) in hex>`: a marker whose content is the
//!   journal's canonical path. The index is derived and conservative: a stale
//!   marker costs one load, a missing one loses a resume, so a marker is written
//!   *before* the thing that makes it necessary and removed only when nothing
//!   is left to do.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use bruh_core::session::{DurableInbox, StoredInput};

use super::{identity_path, path_text, private_dir, private_file, sync_dir};

/// Longest accepted entry id, in bytes.
const MAX_ID: usize = 128;
/// Directory under a sessions root holding the working index.
pub(crate) const INDEX: &str = ".working";

/// Ids become file names, so they are restricted to a charset that cannot
/// escape the inbox directory or collide with its temporary files.
fn validate_id(id: &str) -> Result<()> {
    ensure!(!id.is_empty(), "inbox id is empty");
    ensure!(id.len() <= MAX_ID, "inbox id is longer than {MAX_ID} bytes");
    ensure!(
        id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-')),
        "inbox id {id:?} has characters outside [A-Za-z0-9._:-]"
    );
    Ok(())
}

/// A name no other writer of this directory uses, for staging a file.
fn staging(stem: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{stem}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Write `bytes` as `dir/name` durably, whole or not at all. With
/// `replace` false an existing `name` is left alone and `false` returned.
fn publish(dir: &Path, name: &str, bytes: &[u8], replace: bool) -> Result<bool> {
    let tmp = dir.join(staging(name));
    let mut file = private_file(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let target = dir.join(name);
    let linked = written.map_err(anyhow::Error::from).and_then(|()| {
        if replace {
            std::fs::rename(&tmp, &target)?;
            Ok(true)
        } else {
            // A hard link fails instead of replacing, which `rename` would not.
            match std::fs::hard_link(&tmp, &target) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
    });
    if !replace || linked.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    let created = linked.with_context(|| format!("publish {}", target.display()))?;
    if created {
        sync_dir(dir)?;
    }
    Ok(created)
}

/// FNV-1a, 64 bit. Marker names must be the same in every process and release,
/// which `std::hash::DefaultHasher` does not promise.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn marker_name(journal: &Path) -> Result<String> {
    Ok(format!("{:016x}", fnv1a(path_text(journal)?.as_bytes())))
}

/// Whether `name` is a marker (and not a staging file).
fn is_marker(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Where the working index lives for a journal that no store opened: beside
/// the sessions root it belongs to (the nearest ancestor directory named
/// `sessions`, which agents' journals under `sessions/agents/…` share with
/// ordinary ones), else beside the journal. Stores pass their own root.
pub(crate) fn default_index(journal: &Path) -> PathBuf {
    let root = journal
        .ancestors()
        .skip(1)
        .find(|dir| dir.file_name().is_some_and(|name| name == "sessions"))
        .or_else(|| journal.parent())
        .unwrap_or(Path::new("."));
    root.join(INDEX)
}

/// The inbox directory of a journal.
fn inbox_dir(journal: &Path) -> PathBuf {
    let mut name = journal.as_os_str().to_os_string();
    name.push(".inbox");
    PathBuf::from(name)
}

/// One journal's durable inbox and its marker in the working index.
pub(crate) struct FileInbox {
    journal: PathBuf,
    dir: PathBuf,
    index: PathBuf,
}

impl FileInbox {
    /// `journal` is canonical (a writer's path) or will be made so.
    pub(crate) fn new(journal: &Path, index: &Path) -> Result<Self> {
        let journal = identity_path(journal)?;
        path_text(&journal)?;
        Ok(Self {
            dir: inbox_dir(&journal),
            journal,
            index: index.to_path_buf(),
        })
    }

    /// Whether any entry is queued. Names only: a malformed entry still counts.
    fn has_entries(&self) -> Result<bool> {
        Ok(!self.names()?.is_empty())
    }

    fn names(&self) -> Result<Vec<String>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.dir.display())),
        };
        let mut names = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            // Staging files end in `.tmp`; entries in `.json`.
            if let Some(name) = name.to_str().filter(|n| n.ends_with(".json")) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    /// Record that this journal may need work. Idempotent and durable.
    pub(crate) fn mark(&self) -> Result<()> {
        private_dir(&self.index)?;
        let name = marker_name(&self.journal)?;
        let content = path_text(&self.journal)?.as_bytes();
        if std::fs::read(self.index.join(&name)).is_ok_and(|have| have == content) {
            return Ok(());
        }
        publish(&self.index, &name, content, true)?;
        Ok(())
    }

    /// Lock the inbox directory itself, which persists even when empty. Put
    /// holds this from before marking through publication; unmark holds it
    /// across the empty check and marker removal. Neither can leave the
    /// other halfway through a change that would strand a queued entry.
    fn lock_dir(&self) -> Result<std::fs::File> {
        private_dir(&self.dir)?;
        let dir = std::fs::File::open(&self.dir)?;
        dir.lock()
            .with_context(|| format!("lock {}", self.dir.display()))?;
        Ok(dir)
    }

    /// Drop the marker unless something is still queued for this journal.
    pub(crate) fn unmark(&self) -> Result<()> {
        let dir = self.lock_dir()?;
        let _lock = super::Unlock(&dir);
        if self.has_entries()? {
            return Ok(());
        }
        #[cfg(test)]
        crate::reach("unmark checked")?;
        remove_marker(&self.index, &self.journal)
    }

    pub(crate) fn set_working(&self, working: bool) -> Result<()> {
        if working { self.mark() } else { self.unmark() }
    }
}

impl DurableInbox for FileInbox {
    fn put(&self, input: &StoredInput) -> Result<()> {
        validate_id(&input.id)?;
        let dir = self.lock_dir()?;
        let _lock = super::Unlock(&dir);
        // Marker first: a crash between the two leaves a stale marker, not an
        // entry nobody looks for.
        self.mark()?;
        #[cfg(test)]
        crate::reach("put marked")?;
        publish(
            &self.dir,
            &format!("{}.json", input.id),
            &serde_json::to_vec(input)?,
            false,
        )?;
        Ok(())
    }

    fn remove(&self, ids: &[String]) -> Result<()> {
        for id in ids {
            validate_id(id)?;
        }
        let mut removed = false;
        for id in ids {
            match std::fs::remove_file(self.dir.join(format!("{id}.json"))) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("remove inbox entry {id}")),
            }
        }
        if removed {
            sync_dir(&self.dir)?;
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<StoredInput>> {
        let mut inputs = Vec::new();
        for name in self.names()? {
            let path = self.dir.join(&name);
            let input: StoredInput = match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .with_context(|| format!("malformed inbox entry {}", path.display()))?,
                // Accepted and removed since the listing began.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("read inbox entry {}", path.display()));
                }
            };
            if name.strip_suffix(".json") != Some(input.id.as_str()) {
                bail!(
                    "inbox entry {} holds id {:?}, which does not match its name",
                    path.display(),
                    input.id
                );
            }
            inputs.push(input);
        }
        inputs.sort_by(|a, b| (a.seq, &a.id).cmp(&(b.seq, &b.id)));
        Ok(inputs)
    }
}

fn remove_marker(index: &Path, journal: &Path) -> Result<()> {
    match std::fs::remove_file(index.join(marker_name(journal)?)) {
        Ok(()) => sync_dir(index),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("remove working marker"),
    }
}

/// Journals the index at `index` lists that still exist. Markers of journals
/// that are gone are removed on the way.
pub(crate) fn working(index: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(index) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", index.display())),
    };
    let mut journals = Vec::new();
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(is_marker) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let journal = PathBuf::from(content);
        if !journal.is_absolute() {
            continue;
        }
        if journal.exists() {
            journals.push(journal);
        } else {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("remove stale working marker"),
            }
        }
    }
    if removed {
        sync_dir(index)?;
    }
    journals.sort();
    Ok(journals)
}

/// Drop `journal`'s marker from the index at `index` if it needs no work,
/// deciding under its writer lease: a load made without it is stale as soon
/// as it is read, since a turn may start before the marker goes, and that
/// turn's marker is the one removed. A journal another writer holds is left
/// alone (its executor owns its marker); one that is gone is left to
/// [`working`], which drops its marker.
pub(crate) fn forget(index: &Path, journal: &Path) -> Result<()> {
    if !journal.exists() {
        return Ok(());
    }
    let (writer, loaded) = match crate::file_writer::FileWriter::open_and_load(journal) {
        Ok(opened) => opened,
        Err(error) if error.chain().any(|e| e.is::<bruh_core::session::InUse>()) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let path = bruh_core::session::SessionWriter::path(&writer).to_path_buf();
    if !bruh_core::durable::Durable::fold(&loaded.records).needs_work_at(&path) {
        FileInbox::new(&path, index)?.unmark()?;
    }
    drop(writer);
    Ok(())
}

#[cfg(test)]
mod tests;
