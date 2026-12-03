//! Read-only capture of a live session's last fully accepted publication.
//!
//! This handle is independent of the agent's execution borrow. It does not
//! capture queued input, streamed deltas, tasks, or any other execution owner.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Result;

use crate::action::Settings;
use crate::plugin::CommandSession;
use crate::session::SessionRecord;

/// An immutable committed logical prefix and its coherent effective metadata.
/// Records include superseded history and non-conversation journal facts.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub records: Arc<Vec<SessionRecord>>,
    pub settings: Settings,
    pub cwd: PathBuf,
    pub session_path: Option<PathBuf>,
    pub generation: u64,
    /// Globally unique identity of this runtime log, including across restarts.
    pub incarnation: String,
    /// Changes for metadata-only publications too; not a durable record offset.
    pub publication: u64,
}

impl SessionSnapshot {
    pub fn record_count(&self) -> usize {
        self.records.len()
    }
}

/// Cloneable read authority only. A capture neither waits for the current turn
/// nor retains the source agent or its execution resources.
#[derive(Clone)]
pub struct SnapshotHandle {
    session: Arc<RwLock<CommandSession>>,
}

impl SnapshotHandle {
    pub(crate) fn new(session: Arc<RwLock<CommandSession>>) -> Self {
        Self { session }
    }

    /// Linearizes at the most recent complete publication. Cloning the record
    /// Arc is constant-time; serialization and replay are the caller's work.
    pub fn capture(&self) -> Result<SessionSnapshot> {
        self.session
            .read()
            .map_err(|_| anyhow::anyhow!("session publication lock poisoned"))?
            .capture()
    }
}

#[derive(Clone)]
pub(crate) struct SnapshotMetadata {
    pub settings: Settings,
    pub cwd: PathBuf,
    pub session_path: Option<PathBuf>,
    pub generation: u64,
}
