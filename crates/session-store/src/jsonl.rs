//! Journal-only storage. Header scans replace the SQLite catalog; mutable names
//! are unsupported rather than hidden in an extra metadata file or a database.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use bruh_core::session::{DurableInbox, Loaded, Meta, SessionWriter};
use bruh_core::session_store::{
    SessionCursor, SessionInfo, SessionPage, SessionQuery, SessionStore,
};

use super::{
    file_writer::FileWriter, fingerprint, fork_metadata, header, load, path_text, private_dir,
    validate_query, with_scratchpad_in,
};

#[derive(Clone)]
pub struct JsonlStore(Arc<Inner>);

struct Inner {
    scratch: PathBuf,
    sessions: PathBuf,
    registered: Mutex<HashSet<PathBuf>>,
}

impl JsonlStore {
    /// `home` is the application's data directory, normally `~/.bruh`.
    /// This constructor never opens or even checks for a metadata database.
    pub fn new(home: &Path) -> Result<Self> {
        Self::with_scratch(home, None)
    }

    /// [`Self::new`], with session scratchpads below `scratch` rather than
    /// `<home>/scratch`.
    pub fn with_scratch(home: &Path, scratch: Option<&Path>) -> Result<Self> {
        private_dir(home)?;
        let home = home.canonicalize()?;
        let sessions = home.join("sessions");
        private_dir(&sessions)?;
        Ok(Self(Arc::new(Inner {
            scratch: scratch.map_or_else(|| home.join("scratch"), Path::to_path_buf),
            sessions,
            registered: Mutex::new(HashSet::new()),
        })))
    }

    fn index(&self) -> PathBuf {
        self.0.sessions.join(crate::inbox::INDEX)
    }

    pub(crate) fn remember(&self, path: &Path) -> Result<()> {
        self.0
            .registered
            .lock()
            .map_err(|_| anyhow::anyhow!("session path registry poisoned"))?
            .insert(path.to_path_buf());
        Ok(())
    }

    pub(crate) fn paths(&self) -> Result<Vec<PathBuf>> {
        let mut paths = std::fs::read_dir(&self.0.sessions)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.retain(|p| p.extension().is_some_and(|e| e == "jsonl"));
        paths.extend(
            self.0
                .registered
                .lock()
                .map_err(|_| anyhow::anyhow!("session path registry poisoned"))?
                .iter()
                .cloned(),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn scan(&self) -> Result<(Vec<SessionInfo>, Vec<String>)> {
        let mut sessions = Vec::new();
        let mut notes = Vec::new();
        for path in self.paths()? {
            match self.metadata(&path) {
                Ok(info) => sessions.push(info),
                Err(error) => {
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_none_or(|e| e.kind() != std::io::ErrorKind::NotFound)
                    {
                        notes.push(format!("{}: {error:#}", path.display()));
                    }
                }
            }
        }
        Ok((sessions, notes))
    }
}

// Match SQLite's text order, not Path's component-wise ordering.
fn key(info: &SessionInfo) -> (i64, &str) {
    (
        info.activity,
        info.path.to_str().expect("validated UTF-8 session path"),
    )
}

impl SessionStore for JsonlStore {
    fn create(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        let writer = FileWriter::create(path, meta)?.with_index(&self.index())?;
        self.remember(&writer.path)
            .context("journal created, but path registration failed")?;
        with_scratchpad_in(Box::new(writer), &self.0.scratch)
    }

    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>> {
        let writer = FileWriter::open(path)?.with_index(&self.index())?;
        self.remember(&writer.path)?;
        with_scratchpad_in(Box::new(writer), &self.0.scratch)
    }

    fn load(&self, path: &Path) -> Result<Loaded> {
        load(path)
    }

    fn open_and_load(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Loaded)> {
        let (writer, loaded) = FileWriter::open_and_load(path)?;
        let writer = writer.with_index(&self.index())?;
        self.remember(&writer.path)?;
        Ok((
            with_scratchpad_in(Box::new(writer), &self.0.scratch)?,
            loaded,
        ))
    }

    fn list(&self, query: &SessionQuery) -> Result<SessionPage> {
        validate_query(query)?;
        let (mut sessions, _) = self.scan()?;
        sessions.retain(|s| {
            query
                .project
                .as_ref()
                .is_none_or(|project| project == &s.meta.cwd)
                && query.after.as_ref().is_none_or(|after| {
                    key(s)
                        < (
                            after.activity,
                            after.path.to_str().expect("validated cursor"),
                        )
                })
        });
        sessions.sort_unstable_by(|a, b| key(b).cmp(&key(a)));
        let more = sessions.len() > query.limit;
        sessions.truncate(query.limit);
        let next = if more {
            sessions.last().map(|s| SessionCursor {
                activity: s.activity,
                path: s.path.clone(),
                project: query.project.clone(),
            })
        } else {
            None
        };
        Ok(SessionPage { sessions, next })
    }

    fn durable_inbox(&self, path: &Path) -> Option<Arc<dyn DurableInbox>> {
        super::durable_inbox(path, &self.0.sessions)
    }

    fn call_log(&self, path: &Path) -> Option<Arc<dyn bruh_core::call_log::CallLog>> {
        Some(Arc::new(crate::calls::Calls::beside(path)))
    }

    fn working(&self) -> Result<Vec<PathBuf>> {
        crate::inbox::working(&self.index())
    }

    fn forget_working(&self, path: &Path) -> Result<()> {
        crate::inbox::forget(&self.index(), path)
    }

    fn saved_effort(&self, path: &Path) -> Result<Option<String>> {
        Ok(fork_metadata(path)?.and_then(|metadata| metadata.provenance.effort))
    }

    fn context_measurement_start(&self, path: &Path) -> Result<usize> {
        Ok(fork_metadata(path)?.map_or(0, |metadata| metadata.provenance.record_count))
    }

    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        fingerprint(path)?; // Do not turn a symlink into a valid session identity.
        let path = path.canonicalize()?;
        path_text(&path)?;
        let fp = fingerprint(&path)?;
        let meta = header(&path)?;
        Ok(SessionInfo {
            path,
            name: None,
            meta,
            activity: fp.modified / 1_000_000,
            revision: 0,
        })
    }

    fn rename(&self, _path: &Path, _revision: u64, _name: Option<&str>) -> Result<SessionInfo> {
        bail!("jsonl storage does not support session naming; use --storage sqlite-jsonl")
    }

    fn reconcile(&self) -> Result<Vec<String>> {
        Ok(self.scan()?.1)
    }
}

#[cfg(test)]
mod tests;
