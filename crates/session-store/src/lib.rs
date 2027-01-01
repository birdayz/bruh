//! Local storage backends sharing one journal codec and leased file writer.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use bruh_core::provider::ProviderId;
use bruh_core::session::{DurableInbox, Loaded, Meta, SessionWriter};
use bruh_core::session_store::{
    AutoNameState, SessionCursor, SessionInfo, SessionPage, SessionQuery, SessionStore,
    validate_name,
};
use rusqlite::{Connection, OptionalExtension, params};

mod calls;
mod file_writer;
mod forks;
mod inbox;
pub use forks::{
    ForkMetadata, ForkProvenance, ForkPublished, Forked, fork, fork_metadata,
    fork_with_prepublication,
};
mod journal;
mod jsonl;
mod scratchpad;
pub use calls::{copy_calls, remove_calls};
use file_writer::FileWriter;
pub use jsonl::JsonlStore;
pub use scratchpad::{with_scratchpad, with_scratchpad_in};
pub mod migration;
use journal::header;
pub use journal::load;

/// Read saved replay while excluding a concurrent writer, without opening a
/// source writer, repairing its tail, or registering it in a catalog. An active
/// writer fails as [`InUse`](bruh_core::session::InUse). This is not the accepted
/// publication snapshot of a live agent; hosts must capture that through core.
pub fn load_inactive(path: &Path) -> Result<Loaded> {
    with_inactive(path, Ok)
}

/// Inspect a saved journal and act on that snapshot before releasing the
/// shared lease that excludes its writers.
fn with_inactive<T>(path: &Path, inspect: impl FnOnce(Loaded) -> Result<T>) -> Result<T> {
    fingerprint(path)?; // Reject symlinks before following a path.
    let file = File::open(path)?;
    match file.try_lock_shared() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(bruh_core::session::InUse.into()),
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(anyhow::Error::new(error).context("read-lock the saved session journal"));
        }
    }
    let _lease = Unlock(&file);
    let before = fingerprint_metadata(file.metadata()?)?;
    ensure!(
        fingerprint(path)? == before,
        "saved session journal was replaced while opening"
    );
    let loaded = journal::load_file(&file)?;
    ensure!(
        fingerprint(path)? == before,
        "saved session journal changed during replay"
    );
    inspect(loaded)
}

/// Whether another writer holds the journal at `path` now. A probe, not a
/// lease: the answer may be stale by the time it is used, so it may decide how
/// to go about opening a journal, never whether writing it is safe.
pub fn leased(path: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    match lease(&file) {
        Ok(()) => {
            drop(Unlock(&file));
            false
        }
        Err(error) => error.downcast_ref::<bruh_core::session::InUse>().is_some(),
    }
}

/// Create a journal that no catalog lists: an agent's, which belongs to the
/// session that created it rather than to the session picker. Same codec,
/// lease and durability as any session.
pub fn create_unlisted(
    path: &Path,
    meta: &Meta,
) -> Result<Box<dyn bruh_core::session::SessionWriter>> {
    Ok(Box::new(FileWriter::create(path, meta)?))
}

/// Reopen an unlisted journal for writing, with everything it holds.
pub fn open_unlisted(path: &Path) -> Result<(Box<dyn bruh_core::session::SessionWriter>, Loaded)> {
    let (writer, loaded) = FileWriter::open_and_load(path)?;
    Ok((Box::new(writer), loaded))
}

#[derive(Clone)]
pub struct LocalStore(Arc<Inner>);

struct Inner {
    db: Mutex<Connection>,
    sessions: PathBuf,
    scratch: PathBuf,
}

#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    modified: i64,
    bytes: i64,
    identity: String,
    present: bool,
}

const COLUMNS: &str = "path,name,provider,model,project,activity,revision";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Automatic maintenance must not retain the shared connection while SQLite
/// waits for another writer. Restore ordinary admission even during unwinding.
struct AutomaticDb<'a> {
    db: MutexGuard<'a, Connection>,
    restore_timeout: bool,
}

impl Drop for AutomaticDb<'_> {
    fn drop(&mut self) {
        if self.restore_timeout {
            let _ = self.db.busy_timeout(BUSY_TIMEOUT);
        }
    }
}

impl LocalStore {
    /// `home` is the application's data directory, normally `~/.bruh`.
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
        let path = home.join("state.sqlite");
        match private_file(&path) {
            Ok(file) => {
                file.sync_all()?;
                sync_dir(&home)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(
            std::fs::symlink_metadata(&path)?.file_type().is_file(),
            "metadata database must be a regular file"
        );
        let mut db = Connection::open(&path)?;
        enable_wal(&db)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(
            version <= 4,
            "unsupported session metadata schema {version}"
        );
        if version == 0 {
            tx.execute_batch(
                "CREATE TABLE sessions (
                    path TEXT PRIMARY KEY NOT NULL,
                    name TEXT,
                    revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                    version INTEGER NOT NULL,
                    provider TEXT NOT NULL,
                    model TEXT NOT NULL,
                    project TEXT NOT NULL,
                    activity INTEGER NOT NULL,
                    modified INTEGER NOT NULL,
                    bytes INTEGER NOT NULL,
                    identity TEXT NOT NULL,
                    present INTEGER NOT NULL CHECK(present IN (0,1))
                );
                CREATE INDEX sessions_recent ON sessions(activity DESC,path DESC) WHERE present=1;
                CREATE INDEX sessions_project ON sessions(project,activity DESC,path DESC) WHERE present=1;
                PRAGMA user_version=2;",
            )?;
        }
        if version == 1 {
            tx.execute_batch(
                "UPDATE sessions SET present=0 WHERE version<>2; PRAGMA user_version=2;",
            )?;
        }
        if version <= 2 {
            tx.execute_batch(
                "ALTER TABLE sessions ADD COLUMN auto_name_enabled INTEGER NOT NULL DEFAULT 1
                    CHECK(auto_name_enabled IN (0,1));
                ALTER TABLE sessions ADD COLUMN auto_name_turn INTEGER NOT NULL DEFAULT 0
                    CHECK(typeof(auto_name_turn)='integer' AND auto_name_turn>=0);
                UPDATE sessions SET auto_name_enabled=0 WHERE name IS NOT NULL;
                PRAGMA user_version=3;",
            )?;
        }
        if version <= 3 {
            // This derived cache stores the full structured identity as JSON,
            // never a display key or an adapter-only name. Do not guess an
            // instance for historical bare strings.
            let mut statement = tx.prepare("SELECT provider FROM sessions")?;
            let providers = statement.query_map([], |row| row.get::<_, String>(0))?;
            for provider in providers {
                serde_json::from_str::<ProviderId>(&provider?).context(
                    "session catalog provider must be a structured {type,name} identity",
                )?;
            }
            tx.pragma_update(None, "user_version", 4)?;
        }
        tx.commit()?;
        Ok(Self(Arc::new(Inner {
            db: Mutex::new(db),
            sessions,
            scratch: scratch.map_or_else(|| home.join("scratch"), Path::to_path_buf),
        })))
    }

    fn db(&self) -> Result<MutexGuard<'_, Connection>> {
        self.0
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("session metadata connection poisoned"))
    }

    fn automatic_db<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let db = match self.0.db.try_lock() {
            Ok(db) => db,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                anyhow::bail!("session metadata connection poisoned");
            }
        };
        let mut scope = AutomaticDb {
            db,
            restore_timeout: true,
        };
        scope.db.busy_timeout(Duration::ZERO)?;
        let result = work(&scope.db);
        // Explicit restoration propagates errors on normal paths. The guard
        // also restores on an early error or panic while this mutex is held.
        scope.db.busy_timeout(BUSY_TIMEOUT)?;
        scope.restore_timeout = false;
        match result {
            Err(error)
                if error
                    .downcast_ref::<rusqlite::Error>()
                    .is_some_and(|error| {
                        matches!(
                            error.sqlite_error_code(),
                            Some(
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            )
                        )
                    }) =>
            {
                Ok(None)
            }
            result => result,
        }
    }

    fn observe(&self, path: &Path, meta: &Meta, fp: &Fingerprint) -> Result<()> {
        observe_db(&*self.db()?, path, meta, fp, Observation::Writer)
    }

    fn writer(&self, inner: FileWriter) -> Result<Box<dyn SessionWriter>> {
        let inner = inner.with_index(&self.0.sessions.join(inbox::INDEX))?;
        let mut writer = LocalWriter {
            store: self.clone(),
            turn_open: inner.opened_during_turn(),
            inner,
            pending_observation: false,
        };
        writer
            .committed()
            .context("journal opened, but catalog registration failed")?;
        with_scratchpad_in(Box::new(writer), &self.0.scratch)
    }
}

enum Observation<'a> {
    Writer,
    Reconcile(Option<&'a Fingerprint>),
}

fn observe_db(
    db: &Connection,
    path: &Path,
    meta: &Meta,
    fp: &Fingerprint,
    observation: Observation<'_>,
) -> Result<()> {
    let (writer, previous) = match observation {
        Observation::Writer => (true, None),
        Observation::Reconcile(previous) => (false, previous),
    };
    let provider = serde_json::to_string(&meta.provider)?;
    db.prepare_cached(
        "INSERT INTO sessions(path,version,provider,model,project,activity,modified,bytes,identity,present)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,1)
         ON CONFLICT(path) DO UPDATE SET
           version=excluded.version,provider=excluded.provider,model=excluded.model,project=excluded.project,
           activity=MAX(sessions.activity,excluded.activity),modified=excluded.modified,
           bytes=excluded.bytes,identity=excluded.identity,present=1
         WHERE ?10 OR (sessions.modified=?11 AND sessions.bytes=?12 AND sessions.identity=?13)",
    )?.execute(
        params![path_text(path)?,journal::VERSION,provider,meta.model,meta.cwd,
            fp.modified / 1_000_000,fp.modified,fp.bytes,fp.identity,writer,
            previous.map(|p| p.modified),previous.map(|p| p.bytes),previous.map(|p| &p.identity)],
    )?;
    Ok(())
}

fn unavailable_db(db: &Connection, path: &Path, old: &Fingerprint) -> Result<()> {
    db.execute(
        "UPDATE sessions SET present=0 WHERE path=?1 AND modified=?2 AND identity=?3",
        params![path_text(path)?, old.modified, old.identity],
    )?;
    Ok(())
}

impl SessionStore for LocalStore {
    fn create(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.writer(FileWriter::create(path, meta)?)
    }

    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>> {
        self.writer(FileWriter::open(path)?)
    }

    fn durable_inbox(&self, path: &Path) -> Option<Arc<dyn DurableInbox>> {
        durable_inbox(path, &self.0.sessions)
    }

    fn call_log(&self, path: &Path) -> Option<Arc<dyn bruh_core::call_log::CallLog>> {
        Some(Arc::new(calls::Calls::beside(path)))
    }

    fn working(&self) -> Result<Vec<PathBuf>> {
        inbox::working(&self.0.sessions.join(inbox::INDEX))
    }

    fn forget_working(&self, path: &Path) -> Result<()> {
        inbox::forget(&self.0.sessions.join(inbox::INDEX), path)
    }

    fn load(&self, path: &Path) -> Result<Loaded> {
        load(path)
    }

    fn open_and_load(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Loaded)> {
        let (writer, loaded) = FileWriter::open_and_load(path)?;
        Ok((self.writer(writer)?, loaded))
    }

    fn list(&self, query: &SessionQuery) -> Result<SessionPage> {
        validate_query(query)?;
        let (sql, values) = list_sql(query)?;
        let db = self.db()?;
        let mut stmt = db.prepare_cached(&sql)?;
        let mut sessions = stmt
            .query_map(rusqlite::params_from_iter(values), info_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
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

    fn automatic_name_state(&self, path: &Path) -> Result<Option<AutoNameState>> {
        let path = identity_path(path)?;
        self.automatic_db(|db| {
            Ok(db
                .query_row(
                    "SELECT name,revision,auto_name_turn FROM sessions
             WHERE path=?1 AND present=1 AND auto_name_enabled=1",
                    [path_text(&path)?],
                    automatic_name_row,
                )
                .optional()?)
        })
    }

    fn claim_automatic_name(
        &self,
        path: &Path,
        expected_revision: u64,
        through_human_turn: u64,
    ) -> Result<Option<AutoNameState>> {
        let path = identity_path(path)?;
        self.automatic_db(|db| {
            Ok(db.query_row(
                "UPDATE sessions SET auto_name_turn=?3
             WHERE path=?1 AND revision=?2 AND present=1 AND auto_name_enabled=1 AND auto_name_turn<?3
             RETURNING name,revision,auto_name_turn",
                params![path_text(&path)?, i64::try_from(expected_revision)?, i64::try_from(through_human_turn)?],
                automatic_name_row,
            ).optional()?)
        })
    }

    fn save_automatic_name(
        &self,
        path: &Path,
        expected_revision: u64,
        through_human_turn: u64,
        name: &str,
    ) -> Result<Option<SessionInfo>> {
        let name = validate_name(name)?;
        // Cursor zero is the initial state, not evidence that an attempt was claimed.
        if through_human_turn == 0 {
            return Ok(None);
        }
        let path = identity_path(path)?;
        self.automatic_db(|db| {
            Ok(db.query_row(
                &format!("UPDATE sessions SET name=?4,
                revision=revision+CASE WHEN name IS ?4 THEN 0 ELSE 1 END
             WHERE path=?1 AND revision=?2 AND present=1 AND auto_name_enabled=1 AND auto_name_turn=?3
             RETURNING {COLUMNS}"),
                params![path_text(&path)?, i64::try_from(expected_revision)?, i64::try_from(through_human_turn)?, name],
                info_row,
            ).optional()?)
        })
    }

    fn saved_effort(&self, path: &Path) -> Result<Option<String>> {
        Ok(fork_metadata(path)?.and_then(|metadata| metadata.provenance.effort))
    }

    fn context_measurement_start(&self, path: &Path) -> Result<usize> {
        Ok(fork_metadata(path)?.map_or(0, |metadata| metadata.provenance.record_count))
    }

    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        let path = identity_path(path)?;
        self.db()?
            .query_row(
                &format!("SELECT {COLUMNS} FROM sessions WHERE path=?"),
                [path_text(&path)?],
                info_row,
            )
            .optional()?
            .with_context(|| format!("session is not in the catalog: {}", path.display()))
    }

    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        let name = name.map(validate_name).transpose()?;
        let path = identity_path(path)?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE sessions SET name=?1,revision=revision+1,auto_name_enabled=0 WHERE path=?2 AND revision=?3",
            params![name, path_text(&path)?, i64::try_from(revision)?],
        )?;
        ensure!(
            changed == 1,
            "session metadata changed or is missing; refresh before renaming"
        );
        let info = tx.query_row(
            &format!("SELECT {COLUMNS} FROM sessions WHERE path=?"),
            [path_text(&path)?],
            info_row,
        )?;
        tx.commit()?;
        Ok(info)
    }

    fn reconcile(&self) -> Result<Vec<String>> {
        let mut known: HashMap<PathBuf, Fingerprint> = {
            let db = self.db()?;
            let mut stmt =
                db.prepare("SELECT path,modified,bytes,identity,present FROM sessions")?;
            stmt.query_map([], |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    Fingerprint {
                        modified: r.get(1)?,
                        bytes: r.get(2)?,
                        identity: r.get(3)?,
                        present: r.get(4)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&self.0.sessions)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?;
        paths.retain(|p| p.extension().is_some_and(|e| e == "jsonl"));
        paths.extend(known.keys().cloned());
        paths.sort();
        paths.dedup();
        enum Update {
            Present(PathBuf, Meta, Fingerprint, Option<Fingerprint>),
            Missing(PathBuf, Fingerprint),
        }
        let mut updates = Vec::new();
        let mut diagnostics = Vec::new();
        for path in paths {
            if let Err(error) = path_text(&path) {
                diagnostics.push(format!("{}: {error}", path.display()));
                continue;
            }
            let old = known.remove(&path);
            let fp = match fingerprint(&path) {
                Ok(fp) => fp,
                Err(error) => {
                    if let Some(old) = old {
                        updates.push(Update::Missing(path.clone(), old));
                    }
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_none_or(|e| e.kind() != std::io::ErrorKind::NotFound)
                    {
                        diagnostics.push(format!("{}: {error:#}", path.display()));
                    }
                    continue;
                }
            };
            if old.as_ref() == Some(&fp) {
                continue;
            }
            match header(&path) {
                Ok(meta) => updates.push(Update::Present(path.clone(), meta, fp, old)),
                Err(error) => {
                    if let Some(old) = old {
                        updates.push(Update::Missing(path.clone(), old));
                    }
                    diagnostics.push(format!("{}: {error:#}", path.display()));
                }
            }
        }
        // File discovery is outside the write transaction. Batch initial imports
        // instead of fsyncing once for every old session; names/revisions are not
        // part of these patches, and stale observations cannot regress activity.
        for batch in updates.chunks(500) {
            let mut db = self.db()?;
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for update in batch {
                match update {
                    Update::Present(path, meta, fp, previous) => observe_db(
                        &tx,
                        path,
                        meta,
                        fp,
                        Observation::Reconcile(previous.as_ref()),
                    )?,
                    Update::Missing(path, fp) => unavailable_db(&tx, path, fp)?,
                }
            }
            tx.commit()?;
        }
        Ok(diagnostics)
    }
}

struct LocalWriter {
    store: LocalStore,
    inner: FileWriter,
    turn_open: bool,
    pending_observation: bool,
}

impl LocalWriter {
    fn committed(&mut self) -> Result<()> {
        let update = (|| {
            self.store.observe(
                &self.inner.path,
                &self.inner.meta,
                &self.inner.current_fingerprint()?,
            )
        })();
        if update.is_ok() {
            self.pending_observation = false;
        }
        update.map_err(|error| bruh_core::session::PostCommitError(format!("{error:#}")).into())
    }

    fn try_observe_pending(&self) {
        if !self.pending_observation {
            return;
        }
        // Only while the lease is ours. Teardown does not wait for a busy
        // catalog; reconciliation can retry.
        let _ = self.store.automatic_db(|db| {
            let fp = self.inner.current_fingerprint()?;
            observe_db(
                db,
                &self.inner.path,
                &self.inner.meta,
                &fp,
                Observation::Writer,
            )?;
            Ok(Some(()))
        });
    }
}

impl Drop for LocalWriter {
    fn drop(&mut self) {
        self.try_observe_pending();
    }
}

impl SessionWriter for LocalWriter {
    fn path(&self) -> &Path {
        self.inner.path()
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()?;
        if self.pending_observation {
            self.committed()?;
        }
        Ok(())
    }
    fn append_records(&mut self, records: &[bruh_core::session::SessionRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        // The journal still commits every group individually; only the
        // rebuildable catalog observations share a turn boundary.
        if let Err(error) = self.inner.append_records(records) {
            // An uncertain tail must never be observed by this writer. A
            // pre-write validation error leaves prior committed progress intact.
            if self.inner.write_failed() {
                self.pending_observation = false;
            }
            return Err(error);
        }
        use bruh_core::durable::Fact;
        use bruh_core::session::SessionRecord;
        self.pending_observation = true;
        let mut settled = false;
        for record in records {
            match record {
                SessionRecord::Durable(Fact::TurnStarted) => self.turn_open = true,
                SessionRecord::Durable(Fact::TurnEnded(_)) => {
                    self.turn_open = false;
                    settled = true;
                }
                _ => {}
            }
        }
        if settled || !self.turn_open {
            self.committed()?;
        }
        Ok(())
    }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        self.inner.durable_inbox()
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        self.inner.set_working(working)
    }
    fn call_log(&self) -> Option<Arc<dyn bruh_core::call_log::CallLog>> {
        self.inner.call_log()
    }
}

/// The durable inbox of the journal at `path`, whose working marker lives in
/// the index under `sessions`. `None` when the path cannot name a journal.
fn durable_inbox(path: &Path, sessions: &Path) -> Option<Arc<dyn DurableInbox>> {
    let inbox = inbox::FileInbox::new(path, &sessions.join(inbox::INDEX)).ok()?;
    Some(Arc::new(inbox))
}

fn validate_query(query: &SessionQuery) -> Result<()> {
    ensure!(
        (1..=200).contains(&query.limit),
        "session page limit must be 1..=200"
    );
    if let Some(after) = &query.after {
        ensure!(
            after.project == query.project,
            "session cursor belongs to different filters"
        );
    }
    if let Some(after) = &query.after {
        path_text(&after.path)?;
    }
    Ok(())
}

fn list_sql(q: &SessionQuery) -> Result<(String, Vec<rusqlite::types::Value>)> {
    use rusqlite::types::Value;
    let mut sql = format!("SELECT {COLUMNS} FROM sessions WHERE present=1");
    let mut values = Vec::new();
    if let Some(project) = &q.project {
        sql.push_str(" AND project=?");
        values.push(Value::Text(project.clone()));
    }
    if let Some(after) = &q.after {
        sql.push_str(" AND (activity,path)<(?,?)");
        values.push(Value::Integer(after.activity));
        values.push(Value::Text(path_text(&after.path)?.into()));
    }
    sql.push_str(" ORDER BY activity DESC,path DESC LIMIT ?");
    values.push(Value::Integer(q.limit as i64 + 1));
    Ok((sql, values))
}

fn automatic_name_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutoNameState> {
    let unsigned = |column| {
        u64::try_from(row.get::<_, i64>(column)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })
    };
    Ok(AutoNameState {
        name: row.get(0)?,
        revision: unsigned(1)?,
        attempted_through_human_turn: unsigned(2)?,
    })
}

fn info_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionInfo> {
    Ok(SessionInfo {
        path: PathBuf::from(row.get::<_, String>(0)?),
        name: row.get(1)?,
        meta: Meta {
            provider: serde_json::from_str(&row.get::<_, String>(2)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            model: row.get(3)?,
            cwd: row.get(4)?,
        },
        activity: row.get(5)?,
        revision: u64::try_from(row.get::<_, i64>(6)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Integer,
                Box::new(e),
            )
        })?,
    })
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}
fn identity_path(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Ok(p) => Ok(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => absolute(path),
        Err(e) => Err(e.into()),
    }
}
fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .context("session catalog requires UTF-8 paths")
}
fn fingerprint(path: &Path) -> Result<Fingerprint> {
    fingerprint_metadata(std::fs::symlink_metadata(path)?)
}
fn fingerprint_metadata(meta: std::fs::Metadata) -> Result<Fingerprint> {
    ensure!(
        meta.is_file(),
        "journal must be a regular file, not a symlink or directory"
    );
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = format!("{:?}", meta.created().ok());
    Ok(Fingerprint {
        modified,
        bytes: i64::try_from(meta.len())?,
        identity,
        present: true,
    })
}
fn private_dir(path: &Path) -> Result<()> {
    let missing: Vec<_> = path
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .collect();
    let mut options = std::fs::DirBuilder::new();
    options.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        options.mode(0o700);
    }
    options.create(path)?;
    for created in missing.into_iter().rev() {
        if let Some(parent) = created.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
    }
    Ok(())
}
/// SQLite can bypass its busy handler when concurrent first opens both try to
/// change journal mode. Retry the whole pragma, releasing its read lock between
/// attempts, rather than failing one of two agents starting on a fresh home.
fn enable_wal(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::ZERO)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            Ok(mode) => {
                ensure!(
                    mode.eq_ignore_ascii_case("wal"),
                    "metadata database does not support WAL mode"
                );
                return Ok(());
            }
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error).context("enable metadata WAL mode"),
        }
    }
}

fn private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
/// Take a journal's exclusive writer lease, or report that another writer
/// holds it as [`InUse`](bruh_core::session::InUse), which frontends recognise.
///
/// Whoever takes a lease ends it explicitly ([`Unlock`]); closing the
/// descriptor is not enough.
fn lease(file: &File) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => Err(bruh_core::session::InUse.into()),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(anyhow::Error::new(error).context("lock the session journal"))
        }
    }
}
/// Ends a lease on `file` when dropped. A lock belongs to the open file
/// description, not the descriptor, and a child that any thread forks holds a
/// copy of every descriptor, close-on-exec ones included, until it execs. Had
/// the owner only closed its descriptor, the lease would outlive it for that
/// window, and the next writer would be refused as [`InUse`](bruh_core::session::InUse):
/// a conversation reopened or a fork adopted while a tool starts a command.
struct Unlock<'a>(&'a File);
impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
type Hook = (&'static str, Box<dyn FnOnce() -> Result<()>>);
#[cfg(test)]
thread_local! {
    /// What [`reach`] runs next on this thread, and where.
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}
/// Test-only: run, once, what a test set for this `point` on this thread: a
/// fork, say, at a moment no public call stops at, or a failure.
#[cfg(test)]
fn reach(point: &'static str) -> Result<()> {
    match HOOK.take() {
        Some((at, run)) if at == point => run(),
        other => {
            HOOK.set(other);
            Ok(())
        }
    }
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests;
