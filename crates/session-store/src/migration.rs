//! One-shot historical conversion. Normal create/open/load/reconcile never call
//! this module. Stop older processes before migration: their leases are absent.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use bruh_core::session::{AuxiliaryCall, Meta};
use bruh_core::{Item, Opaque, Usage};
use serde::Deserialize;
use tempfile::NamedTempFile;

use super::{
    Fingerprint, JsonlStore, LocalStore, Unlock, fingerprint, fingerprint_metadata,
    journal::{self, Journal, Record},
    lease, path_text, sync_dir,
};

#[derive(Debug)]
pub enum Outcome {
    Migrated { backup: PathBuf, omitted_tail: bool },
    Current,
}

#[derive(Debug, Default)]
pub struct Report {
    pub completed: Vec<(PathBuf, Outcome)>,
    pub failed: Vec<(PathBuf, String)>,
}

/// Empty selection means the default directory plus registered external paths.
/// Per-file failures do not prevent other files from being converted.
pub fn migrate(store: &LocalStore, selected: &[PathBuf]) -> Result<Report> {
    let mut paths = selected.to_vec();
    if paths.is_empty() {
        for entry in std::fs::read_dir(&store.0.sessions)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                paths.push(path);
            }
        }
        let db = store.db()?;
        let mut statement = db.prepare("SELECT path FROM sessions")?;
        paths.extend(
            statement
                .query_map([], |r| Ok(PathBuf::from(r.get::<_, String>(0)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    migrate_paths(paths, &|path, meta, fp| store.observe(path, meta, fp))
}

/// Convert for the journal-only backend without opening a metadata database.
pub fn migrate_jsonl(store: &JsonlStore, selected: &[PathBuf]) -> Result<Report> {
    let paths = if selected.is_empty() {
        store.paths()?
    } else {
        selected.to_vec()
    };
    migrate_paths(paths, &|path, _, _| store.remember(path))
}

type Register<'a> = dyn Fn(&Path, &Meta, &Fingerprint) -> Result<()> + 'a;

pub(crate) fn migrate_paths(mut paths: Vec<PathBuf>, register: &Register<'_>) -> Result<Report> {
    paths.sort();
    paths.dedup();
    let mut report = Report::default();
    for path in paths {
        match migrate_one(&path, register) {
            Ok(outcome) => report.completed.push((path, outcome)),
            Err(error) => report.failed.push((path, format!("{error:#}"))),
        }
    }
    Ok(report)
}

fn migrate_one(path: &Path, register: &Register<'_>) -> Result<Outcome> {
    fingerprint(path)?; // Reject symlinks, including links to a valid journal.
    let path = path.canonicalize()?;
    path_text(&path)?;
    let source = OpenOptions::new().read(true).write(true).open(&path)?;
    lease(&source)?;
    let _source_lease = Unlock(&source);
    let before = fingerprint_metadata(source.metadata()?)?;
    ensure!(
        fingerprint(&path)? == before,
        "journal changed while acquiring its lease"
    );
    let mut reader = BufReader::new(&source);
    let mut line = Vec::new();
    (&mut reader)
        .take(1024 * 1024)
        .read_until(b'\n', &mut line)?;
    ensure!(line.len() < 1024 * 1024, "journal header exceeds 1 MiB");
    let value: serde_json::Value =
        serde_json::from_slice(&line).context("invalid historical header")?;
    let version = value.get("version").and_then(|v| v.as_u64());
    if version == Some(journal::VERSION.into()) {
        let loaded = journal::load(&path)?;
        ensure!(
            fingerprint(&path)? == before,
            "journal changed during migration"
        );
        register(&path, &loaded.meta, &before)?;
        return Ok(Outcome::Current);
    }
    ensure!(
        matches!(version, Some(1 | 2)),
        "unsupported historical journal version {version:?}"
    );
    let meta: Meta = if version == Some(1) {
        ensure!(
            value.get("kind").and_then(|v| v.as_str()) == Some("meta"),
            "missing historical meta header"
        );
        serde_json::from_value(value)?
    } else {
        ensure!(
            value.get("format").and_then(|v| v.as_str()) == Some("bruh-session"),
            "invalid version-2 header"
        );
        serde_json::from_value(
            value
                .get("meta")
                .context("missing version-2 metadata")?
                .clone(),
        )?
    };
    let parent = path.parent().context("journal has no parent")?;
    let replacement = NamedTempFile::new_in(parent)?;
    replacement.as_file().try_lock()?;
    let mut journal = Journal::create(replacement.as_file().try_clone()?, &meta)?;
    let mut offset = line.len();
    let mut omitted_tail = false;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let mut value = match serde_json::from_slice(&line) {
            Ok(value) => value,
            Err(e) if !line.ends_with(b"\n") && e.is_eof() => {
                omitted_tail = true;
                break;
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("invalid historical record at byte {offset}"));
            }
        };
        let record: Record = if version == Some(1) {
            migrate_opaque(&mut value, &meta);
            let record: LegacyRecord = serde_json::from_value(value)
                .with_context(|| format!("unsupported historical record at byte {offset}"))?;
            record.into()
        } else {
            // v2 has the same envelopes for its four record kinds. Reject new
            // kinds rather than laundering invalid historical data into v3.
            ensure!(
                matches!(
                    value.get("kind").and_then(|v| v.as_str()),
                    Some("item" | "usage" | "auxiliary" | "compacted")
                ),
                "unsupported version-2 record at byte {offset}"
            );
            if value.get("kind").and_then(|v| v.as_str()) == Some("item") {
                let item: Item = serde_json::from_value(value["data"].clone())?;
                Record::Item(item.into())
            } else {
                serde_json::from_value(value)?
            }
        };
        journal.append(&record)?;
        offset += line.len();
    }
    journal.sync()?;
    replacement
        .as_file()
        .set_modified(source.metadata()?.modified()?)?;
    replacement.as_file().sync_all()?;
    drop(reader);
    ensure!(
        fingerprint(&path)? == before,
        "journal changed during migration"
    );
    let mut backup_name = path
        .file_name()
        .context("journal has no filename")?
        .to_os_string();
    backup_name.push(format!(".v{}.bak", version.unwrap()));
    let backup = path.with_file_name(backup_name);
    backup_source(&source, &backup)?;
    sync_dir(parent)?;
    ensure!(
        fingerprint(&path)? == before,
        "journal changed before replacement"
    );
    // The converted file's lease survives rename and catalog registration.
    let installed = replacement
        .persist(&path)
        .context("install migrated journal")?;
    let _lease = Unlock(&installed);
    sync_dir(parent).context("journal migrated; directory sync failed")?;
    register(&path, &meta, &fingerprint(&path)?)
        .context("journal migrated; metadata update failed; rerun `bruh storage migrate`")?;
    Ok(Outcome::Migrated {
        backup,
        omitted_tail,
    })
}

// The flattened v1 grammar exists only here, not in the runtime codec.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyRecord {
    Item(Item),
    Usage(Usage),
    Auxiliary(AuxiliaryCall),
    Compacted { items: Vec<Item> },
}

impl From<LegacyRecord> for Record {
    fn from(record: LegacyRecord) -> Self {
        match record {
            LegacyRecord::Item(item) => Self::Item(item.into()),
            LegacyRecord::Usage(usage) => {
                Self::Usage(bruh_core::session::UsageSample::from(usage).into())
            }
            LegacyRecord::Auxiliary(call) => Self::Auxiliary(call),
            LegacyRecord::Compacted { items } => Self::Compacted(items),
        }
    }
}

fn migrate_opaque(value: &mut serde_json::Value, meta: &Meta) {
    fn item(value: &mut serde_json::Value, meta: &Meta) {
        if value.get("type").and_then(|v| v.as_str()) == Some("reasoning")
            && value.get("opaque").is_none_or(|v| v.is_null())
            && let Some(raw) = value.get("raw").filter(|v| !v.is_null()).cloned()
        {
            value["opaque"] =
                serde_json::to_value(Opaque::new(&meta.provider.kind, &meta.model, raw))
                    .expect("opaque JSON value is serializable");
        }
    }
    match value.get("kind").and_then(|v| v.as_str()) {
        Some("item") => item(value, meta),
        Some("compacted") => {
            if let Some(items) = value.get_mut("items").and_then(|v| v.as_array_mut()) {
                for value in items {
                    item(value, meta);
                }
            }
        }
        _ => {}
    }
}

fn backup_source(mut source: &File, backup: &Path) -> Result<()> {
    let parent = backup.parent().context("backup has no parent")?;
    match std::fs::symlink_metadata(backup) {
        Ok(_) => return verify_backup(source, backup),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut temp = NamedTempFile::new_in(parent)?;
    source.seek(SeekFrom::Start(0))?;
    std::io::copy(&mut source, &mut temp)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(backup) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            verify_backup(source, backup)
        }
        Err(e) => Err(e).context("save historical journal backup"),
    }
}

fn verify_backup(mut source: &File, backup: &Path) -> Result<()> {
    fingerprint(backup)?;
    let mut saved = File::open(backup)?;
    let size = source.metadata()?.len();
    ensure!(
        saved.metadata()?.len() == size,
        "backup conflict: {}",
        backup.display()
    );
    source.seek(SeekFrom::Start(0))?;
    let mut left = size;
    let mut a = [0; 64 * 1024];
    let mut b = [0; 64 * 1024];
    while left > 0 {
        let n = left.min(a.len() as u64) as usize;
        source.read_exact(&mut a[..n])?;
        saved.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            bail!("backup conflict: {}", backup.display());
        }
        left -= n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
