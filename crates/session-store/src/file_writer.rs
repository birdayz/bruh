//! The shared leased, durable writer for both local backends. No catalog here.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use bruh_core::session::{DurableInbox, Loaded, Meta, SessionRecord, SessionWriter};
use std::sync::Arc;

use super::calls::Calls;
use super::inbox::{FileInbox, default_index};
use super::journal::{Journal, Record};
use super::{
    Fingerprint, Unlock, absolute, fingerprint, fingerprint_metadata, lease, path_text,
    private_dir, private_file, sync_dir,
};

pub(crate) struct FileWriter {
    pub(crate) path: PathBuf,
    pub(crate) meta: Meta,
    inner: Journal,
    failed: bool,
    /// Where this journal's durable inbox and working marker live.
    inbox: Arc<FileInbox>,
    /// Every nested call of its scripts, beside it.
    calls: Arc<Calls>,
    /// Ends the lease when the writer is dropped.
    _lease: Leased,
}

/// The descriptor that took a lease, which it ends when dropped, whoever else
/// still holds a copy of it ([`Unlock`]). It owns the lease from the moment it
/// is taken, so a writer that fails to build, or a fork that fails to adopt
/// what it published, lets go explicitly too.
pub(crate) struct Leased(File);
impl Leased {
    pub(crate) fn take(file: File) -> Result<Self> {
        lease(&file)?;
        Ok(Self(file))
    }
}
impl Drop for Leased {
    fn drop(&mut self) {
        drop(Unlock(&self.0));
    }
}

impl FileWriter {
    pub(crate) fn create(path: &Path, meta: &Meta) -> Result<Self> {
        let path = absolute(path)?;
        path_text(&path)?;
        private_dir(path.parent().context("journal has no parent")?)?;
        let lock = private_file(&path).with_context(|| {
            format!(
                "create new journal {} (existing files are never overwritten)",
                path.display()
            )
        })?;
        let lease = Leased::take(lock)?;
        #[cfg(test)]
        super::reach("create leased")?;
        let path = path.canonicalize()?;
        let inner = Journal::create(lease.0.try_clone()?, meta)?;
        let mut writer = Self {
            inbox: Arc::new(FileInbox::new(&path, &default_index(&path))?),
            calls: Arc::new(Calls::beside(&path)),
            path,
            meta: meta.clone(),
            inner,
            failed: false,
            _lease: lease,
        };
        writer.sync()?;
        sync_dir(writer.path.parent().context("journal has no parent")?)?;
        Ok(writer)
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        Ok(Self::lease(path, |file| {
            let (inner, meta) = Journal::open(file)?;
            Ok((inner, meta, ()))
        })?
        .0)
    }

    /// Take the lease and replay what it protects, reading the journal once.
    pub(crate) fn open_and_load(path: &Path) -> Result<(Self, Loaded)> {
        Self::lease(path, |file| {
            let (inner, loaded) = Journal::open_and_load(file)?;
            Ok((inner, loaded.meta.clone(), loaded))
        })
    }

    pub(crate) fn lease<T>(
        path: &Path,
        open: impl FnOnce(File) -> Result<(Journal, Meta, T)>,
    ) -> Result<(Self, T)> {
        fingerprint(path)?; // Reject symlinks before canonicalization.
        let path = path.canonicalize()?;
        let lock = OpenOptions::new().read(true).write(true).open(&path)?;
        let lease = Leased::take(lock)?;
        let (inner, meta, opened) = open(lease.0.try_clone()?)?;
        let mut writer = Self {
            inbox: Arc::new(FileInbox::new(&path, &default_index(&path))?),
            calls: Arc::new(Calls::beside(&path)),
            path,
            meta,
            inner,
            failed: false,
            _lease: lease,
        };
        writer.sync()?;
        Ok((writer, opened))
    }

    /// Keep the working marker in a store's index rather than the one the
    /// journal's location implies.
    pub(crate) fn with_index(mut self, index: &Path) -> Result<Self> {
        self.inbox = Arc::new(FileInbox::new(&self.path, index)?);
        Ok(self)
    }

    pub(crate) fn opened_during_turn(&self) -> bool {
        self.inner.opened_during_turn
    }

    pub(crate) fn write_failed(&self) -> bool {
        self.failed
    }

    pub(crate) fn current_fingerprint(&self) -> Result<Fingerprint> {
        let fp = fingerprint(&self.path)?;
        let leased = fingerprint_metadata(self.inner.file.metadata()?)?;
        ensure!(
            fp.identity == leased.identity,
            "session journal was replaced while open: {}",
            self.path.display()
        );
        Ok(fp)
    }

    fn record(&mut self, record: &Record) -> Result<()> {
        anyhow::ensure!(
            !self.failed,
            "session write previously failed; reopen before appending"
        );
        self.failed = true;
        self.current_fingerprint()?;
        self.inner.append(record)?;
        self.sync()?;
        self.failed = false;
        Ok(())
    }
}

impl SessionWriter for FileWriter {
    fn path(&self) -> &Path {
        &self.path
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()?;
        self.current_fingerprint()?;
        Ok(())
    }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        Some(self.inbox.clone())
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        self.inbox.set_working(working)
    }
    fn call_log(&self) -> Option<Arc<dyn bruh_core::call_log::CallLog>> {
        Some(self.calls.clone())
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        for record in records {
            if let SessionRecord::Plugin(record) = record {
                record.validate()?;
            }
        }
        let records: Vec<Record> = records.iter().cloned().map(Into::into).collect();
        if records.len() == 1 {
            self.record(&records.into_iter().next().unwrap())
        } else {
            self.record(&Record::Batch(records))
        }
    }
}
