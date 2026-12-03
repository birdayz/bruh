//! Durable host authority for identities, reservations, references and mutations.
//!
//! Worker forks own independent connections. Callers share short synchronous
//! authority sections for multi-record decisions: reference checks and logical
//! source retirement are serialized, then slow physical work runs outside that
//! section. Each mutation uses an immediate, FULL-synchronous SQLite transaction;
//! accepted intent precedes external effects. Operation identities are never pruned.

use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::{path::Path, time::Duration};
use uuid::Uuid;

const APPLICATION_ID: i32 = 0x4252_5343; // BRSC
/// 3: records of the btrfs-snapshot-v1 storage profile (2: RFC 0026 records on
/// the former OverlayFS profile; 1: RFC 0025). Older catalogs are not migrated.
const SCHEMA_VERSION: u32 = 3;

/// The recorded disposition of one accepted mutation. `action` and `target`
/// are read from its accepted intent; `error_code` is the Connect code of a
/// failure, so a repeated request ID returns the same error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    pub action: String,
    pub target: String,
    #[serde(default)]
    pub generation: u64,
    pub state: String,
    pub result: Option<Value>,
    pub error_code: Option<String>,
    pub error: Option<String>,
}

/// Whether an intent was newly accepted or already has a durable disposition.
/// A known pending operation must be reconciled, never automatically replayed.
#[derive(Debug)]
pub enum Begin {
    New,
    Known(Box<Operation>),
}

/// Transaction boundaries exercised by catalog/host fault regressions. These
/// fail only after the named SQL writes, leaving transaction Drop to roll back.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogFault {
    PublishCheckpointAfterGeneration,
    WriterAttemptBeforeCommit,
}

/// One synchronous connection owned by one engine/worker fork. The connection
/// itself is never shared concurrently; the host's authority coordinates decisions
/// across connections. Host identity survives daemon restarts and config changes.
pub struct Catalog {
    db: Connection,
    host_id: String,
    #[cfg(test)]
    fault: Arc<Mutex<Option<CatalogFault>>>,
}

impl Catalog {
    /// Open a private host database, creating private parent directories as needed.
    /// Symlinks, foreign-owned files and unsafe writable ancestors are rejected.
    pub fn open(path: &Path) -> Result<Self> {
        let path = private::prepare(path)?;
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .with_context(|| format!("open host catalog {}", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "fullfsync", true)?;
        db.pragma_update(None, "checkpoint_fullfsync", true)?;
        db.pragma_update(None, "trusted_schema", false)?;
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "host catalog requires SQLite WAL mode"
        );

        let tx = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let application: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
        if version == 0 && application == 0 {
            let tables: i64 = tx.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )?;
            ensure!(
                tables == 0,
                "refusing to initialize a nonempty foreign host catalog"
            );
            tx.execute_batch(
                "CREATE TABLE metadata (
                    key TEXT PRIMARY KEY NOT NULL,
                    value TEXT NOT NULL
                ) WITHOUT ROWID;
                CREATE TABLE records (
                    kind TEXT NOT NULL,
                    id TEXT NOT NULL,
                    value TEXT NOT NULL,
                    PRIMARY KEY(kind,id)
                ) WITHOUT ROWID;
                CREATE TABLE pins (
                    owner TEXT NOT NULL,
                    target TEXT NOT NULL,
                    PRIMARY KEY(owner,target)
                ) WITHOUT ROWID;
                CREATE INDEX pins_target ON pins(target,owner);
                CREATE TABLE operations (
                    id TEXT PRIMARY KEY NOT NULL,
                    intent TEXT NOT NULL,
                    state TEXT NOT NULL CHECK(state IN
                        ('pending','completed','failed','recovery_required')),
                    result TEXT,
                    error_code TEXT,
                    error TEXT,
                    CHECK(
                        (state='pending' AND result IS NULL AND error IS NULL) OR
                        (state='completed' AND result IS NOT NULL AND error IS NULL) OR
                        (state IN ('failed','recovery_required') AND result IS NULL AND error IS NOT NULL)
                    )
                ) WITHOUT ROWID;
                CREATE INDEX operations_pending ON operations(state,id)
                    WHERE state IN ('pending','recovery_required');",
            )?;
            tx.execute(
                "INSERT INTO metadata(key,value) VALUES ('host_id',?1)",
                [Uuid::new_v4().to_string()],
            )?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else {
            ensure!(application == APPLICATION_ID, "not a runsc host catalog");
            ensure!(
                version == SCHEMA_VERSION,
                "unsupported host catalog schema {version}; catalogs from earlier \
                 development hosts are not migrated, use a fresh data_dir"
            );
        }
        let host_id: String = tx.query_row(
            "SELECT value FROM metadata WHERE key='host_id'",
            [],
            |row| row.get(0),
        )?;
        canonical_uuid(&host_id).context("invalid persistent host identity")?;
        tx.commit()?;
        private::check_files(&path)?;
        private::sync_parent(&path)?;
        Ok(Self {
            db,
            host_id,
            #[cfg(test)]
            fault: Arc::new(Mutex::new(None)),
        })
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    /// An independent connection for a controller worker. Connections never
    /// cross threads concurrently; the host's short authority section protects
    /// multi-record decisions shared by these connections.
    pub fn fork(&self) -> Result<Self> {
        let fork = Self::open(Path::new(
            self.db.path().context("catalog has no durable path")?,
        ))?;
        #[cfg(test)]
        let fork = Self {
            fault: self.fault.clone(),
            ..fork
        };
        Ok(fork)
    }

    /// Arm one failure shared by this catalog and its existing/future forks.
    /// Unrelated mutation paths do not consume the selected boundary.
    #[cfg(test)]
    pub(crate) fn fail_next_at(&self, point: CatalogFault) {
        *self.fault.lock().unwrap() = Some(point);
    }

    #[cfg(test)]
    fn fail_at(&self, point: CatalogFault) -> Result<()> {
        let mut fault = self.fault.lock().unwrap();
        if *fault == Some(point) {
            *fault = None;
            anyhow::bail!("injected catalog fault at {point:?}");
        }
        Ok(())
    }

    /// Commit latest desired intent, its operation, and explicit supersession in
    /// one FULL-synchronous transaction. The caller holds catalog authority.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_desired<T: Serialize + ?Sized>(
        &self,
        id: &str,
        intent: &Value,
        record: &str,
        value: &T,
        owner: &str,
        targets: &[String],
        superseded: Option<&str>,
    ) -> Result<Begin> {
        let tx = self.transaction()?;
        let begin = begin_in(&tx, id, intent)?;
        if matches!(begin, Begin::New) {
            if let Some(previous) = superseded.filter(|previous| *previous != id)
                && let Some(operation) = read_operation(&tx, previous)?
                && matches!(operation.state.as_str(), "pending" | "recovery_required")
            {
                disposition_in(
                    &tx,
                    previous,
                    "failed",
                    None,
                    Some((
                        "aborted".into(),
                        format!(
                            "superseded by operation {id} at generation {}",
                            intent["generation"]
                        ),
                    )),
                )?;
            }
            put_record_pins(
                &tx,
                "sandboxes",
                record,
                &serde_json::to_string(value)?,
                owner,
                targets,
            )?;
        }
        tx.commit()?;
        Ok(begin)
    }

    pub fn record<T: DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>> {
        let value: Option<String> = self
            .db
            .query_row(
                "SELECT value FROM records WHERE kind=?1 AND id=?2",
                params![kind, id],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(|value| {
                serde_json::from_str(&value)
                    .with_context(|| format!("decode host catalog {kind} record {id}"))
            })
            .transpose()
    }

    /// Deterministic ID order within this record kind.
    pub fn records<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>> {
        let mut statement = self
            .db
            .prepare("SELECT value FROM records WHERE kind=?1 ORDER BY id")?;
        let rows = statement.query_map([kind], |row| row.get::<_, String>(0))?;
        rows.map(|row| {
            serde_json::from_str(&row?)
                .with_context(|| format!("decode host catalog {kind} record"))
        })
        .collect()
    }

    /// IDs within a record kind, in order.
    pub fn record_ids(&self, kind: &str) -> Result<Vec<String>> {
        let mut statement = self
            .db
            .prepare("SELECT id FROM records WHERE kind=?1 ORDER BY id")?;
        let rows = statement.query_map([kind], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn put_record<T: Serialize + ?Sized>(&self, kind: &str, id: &str, value: &T) -> Result<()> {
        let value = serde_json::to_string(value)?;
        let tx = self.transaction()?;
        put_value(&tx, kind, id, &value)?;
        tx.commit()?;
        Ok(())
    }

    /// Removes only payload storage. Logical deletion must be represented by a
    /// retained tombstone in the caller's record, not by forgetting its identity.
    /// Pins are deliberately independent and are never implicitly released here.
    pub fn remove_record(&self, kind: &str, id: &str) -> Result<()> {
        let tx = self.transaction()?;
        tx.execute(
            "DELETE FROM records WHERE kind=?1 AND id=?2",
            params![kind, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn pin(&self, owner: &str, target: &str) -> Result<()> {
        let tx = self.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO pins(owner,target) VALUES (?1,?2)",
            params![owner, target],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn unpin_owner(&self, owner: &str) -> Result<()> {
        let tx = self.transaction()?;
        tx.execute("DELETE FROM pins WHERE owner=?1", [owner])?;
        tx.commit()?;
        Ok(())
    }

    pub fn references(&self, target: &str) -> Result<Vec<String>> {
        let mut statement = self
            .db
            .prepare("SELECT owner FROM pins WHERE target=?1 ORDER BY owner")?;
        Ok(statement
            .query_map([target], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Atomically persist a reservation and replace this owner's complete pin set.
    /// Validate source existence under the host authority lock before calling;
    /// only after success may a controller save the resolved origin in config.
    pub fn put_record_and_pins<T: Serialize + ?Sized>(
        &self,
        kind: &str,
        id: &str,
        value: &T,
        owner: &str,
        targets: &[String],
    ) -> Result<()> {
        let value = serde_json::to_string(value)?;
        let tx = self.transaction()?;
        put_value(&tx, kind, id, &value)?;
        tx.execute("DELETE FROM pins WHERE owner=?1", [owner])?;
        for target in targets {
            tx.execute(
                "INSERT OR IGNORE INTO pins(owner,target) VALUES (?1,?2)",
                params![owner, target],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Commit the record and complete pin set at the lifecycle writer-attempt
    /// boundary in one FULL-synchronous transaction. Diagnostic publications
    /// use `put_record_and_pins` instead and do not cross this boundary.
    pub fn commit_writer_attempt<T: Serialize + ?Sized>(
        &self,
        kind: &str,
        id: &str,
        value: &T,
        owner: &str,
        targets: &[String],
    ) -> Result<()> {
        let value = serde_json::to_string(value)?;
        let tx = self.transaction()?;
        put_record_pins(&tx, kind, id, &value, owner, targets)?;
        #[cfg(test)]
        self.fail_at(CatalogFault::WriterAttemptBeforeCommit)?;
        tx.commit()?;
        Ok(())
    }

    /// Publish a sealed generation and its sandbox selection/source/pins in
    /// one FULL commit. No crash may expose saved-memory metadata without its
    /// selected owner, or selection without the immutable generation record.
    pub fn publish_checkpoint<G: Serialize + ?Sized, S: Serialize + ?Sized>(
        &self,
        generation_id: &str,
        generation: &G,
        sandbox_id: &str,
        sandbox: &S,
        owner: &str,
        targets: &[String],
    ) -> Result<()> {
        let tx = self.transaction()?;
        put_value(
            &tx,
            "generations",
            generation_id,
            &serde_json::to_string(generation)?,
        )?;
        #[cfg(test)]
        self.fail_at(CatalogFault::PublishCheckpointAfterGeneration)?;
        put_record_pins(
            &tx,
            "sandboxes",
            sandbox_id,
            &serde_json::to_string(sandbox)?,
            owner,
            targets,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Durably accept the frozen intent before performing any external work.
    /// Same-ID retries compare parsed JSON values, not serialized object order.
    pub fn begin_operation(&self, id: &str, intent: &Value) -> Result<Begin> {
        let tx = self.transaction()?;
        let begin = begin_in(&tx, id, intent)?;
        tx.commit()?;
        Ok(begin)
    }

    /// Accept an operation and persist the record naming its planned resources in
    /// one transaction, so the intent costs a single fsync. A known ID writes
    /// nothing: its record already reflects that operation.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_operation_with_record<T: Serialize + ?Sized>(
        &self,
        id: &str,
        intent: &Value,
        kind: &str,
        record: &str,
        value: &T,
        owner: &str,
        targets: &[String],
    ) -> Result<Begin> {
        let value = serde_json::to_string(value)?;
        let tx = self.transaction()?;
        let begin = begin_in(&tx, id, intent)?;
        if matches!(begin, Begin::New) {
            put_record_pins(&tx, kind, record, &value, owner, targets)?;
        }
        tx.commit()?;
        Ok(begin)
    }

    /// Settle an operation together with its resulting record in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_operation_with_record<T: Serialize + ?Sized>(
        &self,
        id: &str,
        result: Value,
        kind: &str,
        record: &str,
        value: &T,
        owner: &str,
        targets: &[String],
    ) -> Result<Operation> {
        let value = serde_json::to_string(value)?;
        let tx = self.transaction()?;
        let operation = disposition_in(&tx, id, "completed", Some(result), None)?;
        put_record_pins(&tx, kind, record, &value, owner, targets)?;
        tx.commit()?;
        Ok(operation)
    }

    /// Run catalog mutations whose commits skip the WAL fsync. They survive a
    /// process crash (the WAL is in the page cache) and become durable with the
    /// next FULL commit; only power loss or a kernel crash can lose them, and
    /// WAL order means a lost commit also loses every later deferred one. Use it
    /// only for state that cannot outlive such a crash anyway, such as a resident
    /// runtime's completion, never for an intent that precedes durable work.
    pub fn deferred<R>(&self, work: impl FnOnce(&Self) -> Result<R>) -> Result<R> {
        self.db.pragma_update(None, "synchronous", "NORMAL")?;
        let result = work(self);
        let restore = self.db.pragma_update(None, "synchronous", "FULL");
        let result = result?;
        restore?;
        Ok(result)
    }

    /// Frozen accepted intent, including legacy shapes. Replays must not add
    /// fields to an already accepted request after a software upgrade.
    pub fn operation_intent(&self, id: &str) -> Result<Option<Value>> {
        canonical_uuid(id)?;
        let value: Option<String> = self
            .db
            .query_row("SELECT intent FROM operations WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        value
            .map(|value| serde_json::from_str(&value).context("decode operation intent"))
            .transpose()
    }

    pub fn operation(&self, id: &str) -> Result<Option<Operation>> {
        canonical_uuid(id)?;
        read_operation(&self.db, id)
    }

    /// Complete an accepted operation. Terminal history cannot be overwritten;
    /// retrying the exact same completion is idempotent.
    pub fn finish_operation(&self, id: &str, result: Value) -> Result<Operation> {
        self.set_disposition(id, "completed", Some(result), None)
    }

    /// Recovery-required outcomes retain closed admission and remain discoverable
    /// by recovery. A recovery worker may settle them explicitly; begin never
    /// converts them back into a new operation.
    pub fn fail_operation(
        &self,
        id: &str,
        code: &str,
        message: &str,
        recovery_required: bool,
    ) -> Result<Operation> {
        let state = if recovery_required {
            "recovery_required"
        } else {
            "failed"
        };
        self.set_disposition(id, state, None, Some((code.to_owned(), message.to_owned())))
    }

    /// Record an operation that failed preconditions before acceptance in one
    /// atomic transaction, so a crash never leaves a refused request pending.
    pub fn record_failed_operation(
        &self,
        id: &str,
        intent: &Value,
        code: &str,
        message: &str,
    ) -> Result<Operation> {
        let tx = self.transaction()?;
        match begin_in(&tx, id, intent)? {
            Begin::Known(old) => {
                tx.commit()?;
                Ok(*old)
            }
            Begin::New => {
                let operation = disposition_in(
                    &tx,
                    id,
                    "failed",
                    None,
                    Some((code.to_owned(), message.to_owned())),
                )?;
                tx.commit()?;
                Ok(operation)
            }
        }
    }

    pub fn pending_operations(&self) -> Result<Vec<Operation>> {
        let mut statement = self.db.prepare(
            "SELECT id,intent,state,result,error_code,error FROM operations
             WHERE state IN ('pending','recovery_required') ORDER BY id",
        )?;
        statement
            .query_map([], operation_row)?
            .map(|row| decode_operation(row?))
            .collect()
    }

    fn transaction(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            &self.db,
            TransactionBehavior::Immediate,
        )?)
    }

    fn set_disposition(
        &self,
        id: &str,
        state: &str,
        result: Option<Value>,
        error: Option<(String, String)>,
    ) -> Result<Operation> {
        let tx = self.transaction()?;
        let operation = disposition_in(&tx, id, state, result, error)?;
        tx.commit()?;
        Ok(operation)
    }
}

fn disposition_in(
    tx: &Transaction<'_>,
    id: &str,
    state: &str,
    result: Option<Value>,
    error: Option<(String, String)>,
) -> Result<Operation> {
    canonical_uuid(id)?;
    let previous =
        read_operation(tx, id)?.with_context(|| format!("operation {id} has not been accepted"))?;
    let (error_code, error) = error.unzip();
    let operation = Operation {
        id: id.to_owned(),
        action: previous.action.clone(),
        target: previous.target.clone(),
        generation: previous.generation,
        state: state.to_owned(),
        result,
        error_code,
        error,
    };
    if previous.state == "completed" || previous.state == "failed" {
        ensure!(
            previous == operation,
            "operation {id} already has an immutable terminal disposition"
        );
    } else {
        tx.execute(
            "UPDATE operations SET state=?2,result=?3,error_code=?4,error=?5 WHERE id=?1",
            params![
                id,
                operation.state,
                operation
                    .result
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                operation.error_code,
                operation.error
            ],
        )?;
    }
    Ok(operation)
}

fn begin_in(tx: &Transaction<'_>, id: &str, intent: &Value) -> Result<Begin> {
    canonical_uuid(id)?;
    let recorded: Option<String> = tx
        .query_row("SELECT intent FROM operations WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(if let Some(recorded) = recorded {
        let recorded: Value =
            serde_json::from_str(&recorded).context("decode accepted operation intent")?;
        crate::error::require!(
            recorded == *intent,
            Aborted,
            "operation {id} was already accepted with a different intent"
        );
        Begin::Known(Box::new(
            read_operation(tx, id)?.context("accepted operation disappeared")?,
        ))
    } else {
        tx.execute(
            "INSERT INTO operations(id,intent,state) VALUES (?1,?2,'pending')",
            params![id, serde_json::to_string(intent)?],
        )?;
        Begin::New
    })
}

fn put_record_pins(
    tx: &Transaction<'_>,
    kind: &str,
    id: &str,
    value: &str,
    owner: &str,
    targets: &[String],
) -> Result<()> {
    put_value(tx, kind, id, value)?;
    tx.execute("DELETE FROM pins WHERE owner=?1", [owner])?;
    for target in targets {
        tx.execute(
            "INSERT OR IGNORE INTO pins(owner,target) VALUES (?1,?2)",
            params![owner, target],
        )?;
    }
    Ok(())
}

fn put_value(tx: &Transaction<'_>, kind: &str, id: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO records(kind,id,value) VALUES (?1,?2,?3)
         ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value",
        params![kind, id, value],
    )?;
    Ok(())
}

fn canonical_uuid(id: &str) -> Result<()> {
    let parsed =
        Uuid::parse_str(id).with_context(|| format!("invalid operation/host UUID {id:?}"))?;
    ensure!(
        parsed.hyphenated().to_string() == id,
        "UUID must use canonical lowercase hyphenated form: {id:?}"
    );
    Ok(())
}

struct OperationRow {
    id: String,
    intent: String,
    state: String,
    result: Option<String>,
    error_code: Option<String>,
    error: Option<String>,
}

fn operation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OperationRow> {
    Ok(OperationRow {
        id: row.get(0)?,
        intent: row.get(1)?,
        state: row.get(2)?,
        result: row.get(3)?,
        error_code: row.get(4)?,
        error: row.get(5)?,
    })
}

fn decode_operation(row: OperationRow) -> Result<Operation> {
    let result = row
        .result
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .context("decode operation result")?;
    let intent: Value = serde_json::from_str(&row.intent).context("decode operation intent")?;
    let field = |name: &str| intent[name].as_str().unwrap_or_default().to_owned();
    Ok(Operation {
        action: field("action"),
        target: field("target"),
        generation: intent["generation"].as_u64().unwrap_or_default(),
        id: row.id,
        state: row.state,
        result,
        error_code: row.error_code,
        error: row.error,
    })
}

fn read_operation(db: &Connection, id: &str) -> Result<Option<Operation>> {
    db.query_row(
        "SELECT id,intent,state,result,error_code,error FROM operations WHERE id=?1",
        [id],
        operation_row,
    )
    .optional()?
    .map(decode_operation)
    .transpose()
}

#[cfg(unix)]
mod private {
    use super::*;
    use std::{
        fs::{self, DirBuilder, File, Metadata, OpenOptions},
        io::ErrorKind,
        os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        path::{Component, PathBuf},
    };

    pub(super) fn prepare(path: &Path) -> Result<PathBuf> {
        ensure!(!path.as_os_str().is_empty(), "host catalog path is empty");
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir()?.join(path)
        };
        ensure!(
            !path
                .components()
                .any(|part| matches!(part, Component::ParentDir)),
            "host catalog path cannot contain '..'"
        );
        ensure!(
            path.file_name().is_some(),
            "host catalog needs a database filename"
        );
        let parent = path
            .parent()
            .context("host catalog needs a parent directory")?;
        // SAFETY: geteuid has no preconditions and does not mutate process state.
        let uid = unsafe { libc::geteuid() };
        let mut directory = PathBuf::new();
        for part in parent.components() {
            directory.push(part);
            let metadata = match fs::symlink_metadata(&directory) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    match DirBuilder::new().mode(0o700).create(&directory) {
                        Ok(()) => {
                            File::open(&directory)?.sync_all()?;
                            sync_parent(&directory)?;
                        }
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error.into()),
                    }
                    fs::symlink_metadata(&directory)?
                }
                Err(error) => return Err(error.into()),
            };
            ensure!(
                metadata.is_dir(),
                "catalog ancestor is not a real directory: {}",
                directory.display()
            );
            ensure!(
                metadata.uid() == uid || metadata.uid() == 0,
                "catalog ancestor has an untrusted owner: {}",
                directory.display()
            );
            // Root-owned sticky ancestors such as /tmp are safe only above the
            // private parent: another user cannot rename our private directory.
            let sticky_root = metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
            ensure!(
                metadata.mode() & 0o022 == 0 || sticky_root,
                "catalog ancestor is group/world writable: {}",
                directory.display()
            );
        }
        let metadata = fs::symlink_metadata(parent)?;
        ensure!(
            metadata.uid() == uid && metadata.mode() & 0o022 == 0,
            "catalog parent must be owned by the service user and not group/world writable"
        );
        check_files(&path)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match options.open(&path) {
            Ok(file) => {
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
                file.sync_all()?;
                sync_parent(&path)?;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        check_files(&path)?;
        Ok(path)
    }

    pub(super) fn check_files(path: &Path) -> Result<()> {
        check_file_if_present(path)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            check_file_if_present(Path::new(&name))?;
        }
        Ok(())
    }

    fn check_file_if_present(path: &Path) -> Result<()> {
        let metadata: Metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        // SAFETY: geteuid has no preconditions and does not mutate process state.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_file(),
            "catalog path must be a regular file, not a symlink: {}",
            path.display()
        );
        ensure!(
            metadata.uid() == uid,
            "catalog file must be owned by the service user: {}",
            path.display()
        );
        ensure!(
            metadata.nlink() == 1,
            "catalog file must not have hard links: {}",
            path.display()
        );
        ensure!(
            metadata.mode() & 0o7777 == 0o600,
            "catalog file must have mode 0600: {}",
            path.display()
        );
        Ok(())
    }

    pub(super) fn sync_parent(path: &Path) -> Result<()> {
        File::open(path.parent().context("missing catalog parent directory")?)?.sync_all()?;
        Ok(())
    }
}

#[cfg(not(unix))]
mod private {
    use super::*;
    use std::path::PathBuf;

    pub(super) fn prepare(_path: &Path) -> Result<PathBuf> {
        anyhow::bail!("the runsc host catalog requires Unix file ownership and permissions")
    }
    pub(super) fn check_files(_path: &Path) -> Result<()> {
        Ok(())
    }
    pub(super) fn sync_parent(_path: &Path) -> Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::{
        fs::{self, DirBuilder},
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
        process::Command,
        sync::{Arc, Barrier},
        thread,
    };

    const FIRST: &str = "30ce14a8-1ed2-4937-9b8c-b31cc6c9142a";
    const SECOND: &str = "702a0f9b-2b17-4fe7-a24c-960667d80385";
    const THIRD: &str = "d4256bdd-a10e-4aa2-bc31-dbd0b2933d79";

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("bruh-sandbox-catalog-{}", Uuid::new_v4()));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn database(&self) -> PathBuf {
            self.0.join("catalog.sqlite")
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn host_identity_private_files_and_durability_settings_survive_reopen() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.0.join("nested/private/catalog.sqlite");
        let catalog = Catalog::open(&path)?;
        let host_id = catalog.host_id().to_owned();
        assert_eq!(Uuid::parse_str(&host_id)?.get_version_num(), 4);
        assert_eq!(
            catalog
                .db
                .pragma_query_value(None, "synchronous", |row| row.get::<_, u32>(0))?,
            2
        );
        assert_eq!(
            catalog
                .db
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?,
            "wal"
        );
        assert_eq!(fs::metadata(path.parent().unwrap())?.mode() & 0o777, 0o700);
        for suffix in ["", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            assert_eq!(fs::metadata(name)?.mode() & 0o777, 0o600);
        }
        drop(catalog);
        assert_eq!(Catalog::open(&path)?.host_id(), host_id);
        assert_ne!(
            Catalog::open(&directory.0.join("other.sqlite"))?.host_id(),
            host_id
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record {
        revision: u64,
        deleted: bool,
    }

    #[test]
    fn generic_records_preserve_tombstones_and_do_not_release_pins() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        assert!(catalog.record::<Record>("sandbox", "a")?.is_none());
        catalog.put_record(
            "sandbox",
            "b",
            &Record {
                revision: 2,
                deleted: false,
            },
        )?;
        catalog.put_record(
            "sandbox",
            "a",
            &Record {
                revision: 1,
                deleted: false,
            },
        )?;
        catalog.put_record("checkpoint", "a", &json!({"different": true}))?;
        catalog.put_record(
            "sandbox",
            "a",
            &Record {
                revision: 3,
                deleted: true,
            },
        )?;
        catalog.pin("reservation", "a")?;
        assert_eq!(
            catalog.records::<Record>("sandbox")?,
            vec![
                Record {
                    revision: 3,
                    deleted: true
                },
                Record {
                    revision: 2,
                    deleted: false
                }
            ]
        );
        assert!(catalog.record::<Record>("checkpoint", "a").is_err());
        catalog.remove_record("checkpoint", "a")?;
        catalog.remove_record("checkpoint", "a")?;
        drop(catalog);
        let catalog = Catalog::open(&path)?;
        assert_eq!(
            catalog.record::<Record>("sandbox", "a")?,
            Some(Record {
                revision: 3,
                deleted: true
            })
        );
        assert_eq!(catalog.references("a")?, vec!["reservation"]);
        Ok(())
    }

    #[test]
    fn reservations_and_replacement_pin_sets_commit_together() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        catalog.pin("other", "source")?;
        catalog.pin("other", "source")?;
        catalog.put_record_and_pins(
            "reservation",
            "clone",
            &json!({"revision":1}),
            "clone",
            &["source".into(), "base".into(), "source".into()],
        )?;
        assert_eq!(catalog.references("source")?, vec!["clone", "other"]);
        catalog.db.execute_batch("CREATE TRIGGER fail_bad_pin BEFORE INSERT ON pins WHEN NEW.target='bad' BEGIN SELECT RAISE(ABORT,'injected pin failure'); END;")?;
        assert!(
            catalog
                .put_record_and_pins(
                    "reservation",
                    "clone",
                    &json!({"revision":2}),
                    "clone",
                    &["new".into(), "bad".into()]
                )
                .is_err()
        );
        assert_eq!(
            catalog.record::<Value>("reservation", "clone")?,
            Some(json!({"revision":1}))
        );
        assert_eq!(catalog.references("source")?, vec!["clone", "other"]);
        assert!(catalog.references("new")?.is_empty());
        drop(catalog);
        let catalog = Catalog::open(&path)?;
        assert_eq!(catalog.references("base")?, vec!["clone"]);
        catalog.put_record_and_pins(
            "reservation",
            "clone",
            &json!({"revision":3}),
            "clone",
            &["replacement".into()],
        )?;
        assert_eq!(catalog.references("source")?, vec!["other"]);
        assert!(catalog.references("base")?.is_empty());
        catalog.unpin_owner("clone")?;
        catalog.unpin_owner("clone")?;
        assert!(catalog.references("replacement")?.is_empty());
        assert!(catalog.record::<Value>("reservation", "clone")?.is_some());
        Ok(())
    }

    #[test]
    fn checkpoint_publication_rolls_back_generation_selection_and_pins_together() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        let old_generation = json!({"id":"old", "memory":null});
        let old_sandbox = json!({"id":"a", "checkpoint":"old", "write_epoch":4});
        let new_generation = json!({"id":"new", "memory":{"hold_token":"held"}});
        let new_sandbox = json!({"id":"a", "checkpoint":"new", "write_epoch":4});
        let old_pins = ["generation:old".into(), "image:base".into()];
        let new_pins = ["generation:new".into(), "image:base".into()];
        catalog.put_record("generations", "old", &old_generation)?;
        catalog.put_record_and_pins("sandboxes", "a", &old_sandbox, "sandbox:a", &old_pins)?;
        catalog.pin("snapshot:keep", "generation:old")?;

        // Arm through one connection and fail an existing fork after the real
        // generation INSERT, before sandbox/pin writes in that transaction.
        let worker = catalog.fork()?;
        catalog.fail_next_at(CatalogFault::PublishCheckpointAfterGeneration);
        let error = worker
            .publish_checkpoint(
                "new",
                &new_generation,
                "a",
                &new_sandbox,
                "sandbox:a",
                &new_pins,
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("PublishCheckpointAfterGeneration")
        );
        drop(worker);
        let reopened = Catalog::open(&path)?;
        // A mutant that commits generation separately before this fault leaves
        // `new` here even though its selection and pins were never committed.
        assert!(reopened.record::<Value>("generations", "new")?.is_none());
        assert_eq!(
            reopened.records::<Value>("generations")?,
            vec![old_generation.clone()]
        );
        assert_eq!(
            reopened.record::<Value>("sandboxes", "a")?,
            Some(old_sandbox)
        );
        assert_eq!(
            reopened.references("generation:old")?,
            vec!["sandbox:a", "snapshot:keep"]
        );
        assert!(reopened.references("generation:new")?.is_empty());
        assert_eq!(reopened.references("image:base")?, vec!["sandbox:a"]);
        drop(reopened);

        // The shared fault was consumed by the fork. Retry the actual original
        // connection without rearming, then inspect a freshly opened database.
        catalog.publish_checkpoint(
            "new",
            &new_generation,
            "a",
            &new_sandbox,
            "sandbox:a",
            &new_pins,
        )?;
        drop(catalog);
        let reopened = Catalog::open(&path)?;
        assert_eq!(
            reopened.record::<Value>("generations", "new")?,
            Some(new_generation)
        );
        assert_eq!(
            reopened.record::<Value>("generations", "old")?,
            Some(old_generation)
        );
        assert_eq!(
            reopened.record::<Value>("sandboxes", "a")?,
            Some(new_sandbox)
        );
        assert_eq!(reopened.references("generation:new")?, vec!["sandbox:a"]);
        assert_eq!(
            reopened.references("generation:old")?,
            vec!["snapshot:keep"]
        );
        assert_eq!(reopened.references("image:base")?, vec!["sandbox:a"]);
        Ok(())
    }

    #[test]
    fn writer_attempt_rolls_back_record_and_pins_before_commit_and_allows_diagnostics() -> Result<()>
    {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        let generation = json!({"id":"sealed", "memory":{"hold_token":"held"}});
        let prepared = json!({
            "id":"a", "execution_started":false, "write_epoch":7,
            "launch_source":{"checkpoint":"sealed"}, "prepared_generation":"sealed",
        });
        let attempted = json!({
            "id":"a", "execution_started":true, "write_epoch":8,
            "launch_source":"current", "prepared_generation":null,
        });
        let prepared_pins = ["generation:sealed".into(), "image:base".into()];
        let attempted_pins = ["working:live".into(), "image:base".into()];
        catalog.put_record("generations", "sealed", &generation)?;
        catalog.put_record_and_pins("sandboxes", "a", &prepared, "sandbox:a", &prepared_pins)?;
        catalog.pin("other-owner", "working:live")?;
        let worker = catalog.fork()?;
        catalog.fail_next_at(CatalogFault::WriterAttemptBeforeCommit);
        // A future descendant shares the same one-shot boundary as an existing
        // fork. Generic diagnostic writes must not consume this writer fault.
        let descendant = worker.fork()?;
        catalog.put_record_and_pins("diagnostics", "probe", &json!({"ok":true}), "probe", &[])?;
        let error = descendant
            .commit_writer_attempt("sandboxes", "a", &attempted, "sandbox:a", &attempted_pins)
            .unwrap_err();
        assert!(error.to_string().contains("WriterAttemptBeforeCommit"));
        drop(descendant);
        drop(worker);
        let reopened = Catalog::open(&path)?;
        // Both the sandbox replacement and the complete owner pin replacement
        // have already run in SQL when the injected error rolls back their TX.
        assert_eq!(
            reopened.record::<Value>("sandboxes", "a")?,
            Some(prepared.clone())
        );
        assert_eq!(reopened.references("generation:sealed")?, vec!["sandbox:a"]);
        assert_eq!(reopened.references("working:live")?, vec!["other-owner"]);
        assert_eq!(reopened.references("image:base")?, vec!["sandbox:a"]);
        assert_eq!(
            reopened.records::<Value>("generations")?,
            vec![generation.clone()]
        );

        let mut diagnostic = prepared;
        diagnostic["error"] = json!("writer attempt commit failed");
        catalog.put_record_and_pins("sandboxes", "a", &diagnostic, "sandbox:a", &prepared_pins)?;
        assert_eq!(
            reopened.record::<Value>("sandboxes", "a")?,
            Some(diagnostic)
        );
        assert_eq!(reopened.references("generation:sealed")?, vec!["sandbox:a"]);
        // The one-shot fault is now gone across the fork family, not just on
        // the connection that returned the error. A new attempt can commit.
        catalog.commit_writer_attempt(
            "sandboxes",
            "a",
            &attempted,
            "sandbox:a",
            &attempted_pins,
        )?;
        drop(reopened);
        drop(catalog);
        let reopened = Catalog::open(&path)?;
        assert_eq!(reopened.record::<Value>("sandboxes", "a")?, Some(attempted));
        assert!(reopened.references("generation:sealed")?.is_empty());
        assert_eq!(
            reopened.references("working:live")?,
            vec!["other-owner", "sandbox:a"]
        );
        assert_eq!(reopened.references("image:base")?, vec!["sandbox:a"]);
        assert_eq!(reopened.records::<Value>("generations")?, vec![generation]);
        Ok(())
    }

    #[test]
    fn operations_recover_pending_intents_and_retain_terminal_history() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        let intent = json!({"action":"create", "expected_revision":2, "target":"sandbox"});
        assert!(matches!(
            catalog.begin_operation(FIRST, &intent)?,
            Begin::New
        ));
        let pending = catalog.operation(FIRST)?.unwrap();
        assert_eq!(pending.state, "pending");
        assert_eq!(
            (pending.action.as_str(), pending.target.as_str()),
            ("create", "sandbox")
        );
        assert!(pending.result.is_none() && pending.error.is_none());
        drop(catalog);
        let catalog = Catalog::open(&path)?;
        assert_eq!(catalog.pending_operations()?, vec![pending.clone()]);
        assert!(
            matches!(catalog.begin_operation(FIRST, &intent)?, Begin::Known(operation) if *operation == pending)
        );
        assert!(
            catalog
                .begin_operation(FIRST, &json!({"action":"delete"}))
                .is_err()
        );
        let completed = catalog.finish_operation(FIRST, json!({"id":"sandbox", "revision":3}))?;
        assert_eq!(completed.state, "completed");
        assert_eq!(
            catalog.finish_operation(FIRST, completed.result.clone().unwrap())?,
            completed
        );
        assert!(
            catalog
                .finish_operation(FIRST, json!({"revision":4}))
                .is_err()
        );
        assert!(
            catalog
                .fail_operation(FIRST, "internal", "late failure", false)
                .is_err()
        );
        assert!(matches!(
            catalog.begin_operation(SECOND, &json!({"action":"delete"}))?,
            Begin::New
        ));
        let failed = catalog.fail_operation(SECOND, "unavailable", "busy", false)?;
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.error.as_deref(), Some("busy"));
        assert_eq!(failed.error_code.as_deref(), Some("unavailable"));
        assert_eq!(failed.action, "delete");
        assert_eq!(
            catalog.fail_operation(SECOND, "unavailable", "busy", false)?,
            failed
        );
        assert!(
            catalog
                .fail_operation(SECOND, "unavailable", "different", false)
                .is_err()
        );
        assert!(
            catalog
                .fail_operation(SECOND, "aborted", "busy", false)
                .is_err()
        );
        assert!(catalog.finish_operation(SECOND, Value::Null).is_err());
        catalog.put_record("sandbox", "sandbox", &json!({"revision":9,"deleted":true}))?;
        catalog.remove_record("sandbox", "sandbox")?;
        assert!(catalog.pending_operations()?.is_empty());
        drop(catalog);
        let catalog = Catalog::open(&path)?;
        assert_eq!(catalog.operation(FIRST)?, Some(completed.clone()));
        assert!(
            matches!(catalog.begin_operation(FIRST, &intent)?, Begin::Known(operation) if *operation == completed)
        );
        assert_eq!(catalog.operation(SECOND)?, Some(failed));
        assert!(catalog.operation(THIRD)?.is_none());
        assert!(catalog.finish_operation(THIRD, Value::Null).is_err());
        assert!(
            catalog
                .fail_operation(THIRD, "internal", "unknown", true)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn recovery_required_is_not_replayed_and_can_be_explicitly_settled() -> Result<()> {
        let directory = TestDir::new();
        let catalog = Catalog::open(&directory.database())?;
        catalog.begin_operation(FIRST, &Value::Null)?;
        let failed =
            catalog.fail_operation(FIRST, "internal", "uncertain external result", true)?;
        assert_eq!(failed.state, "recovery_required");
        assert_eq!(catalog.pending_operations()?, vec![failed.clone()]);
        assert!(
            matches!(catalog.begin_operation(FIRST, &Value::Null)?, Begin::Known(operation) if *operation == failed)
        );
        let completed = catalog.finish_operation(FIRST, Value::Null)?;
        assert_eq!(completed.result, Some(Value::Null));
        assert!(catalog.pending_operations()?.is_empty());
        Ok(())
    }

    #[test]
    fn intents_compare_semantic_json_and_operation_ids_are_canonical() -> Result<()> {
        let directory = TestDir::new();
        let catalog = Catalog::open(&directory.database())?;
        let intent = json!({"a":1, "z":{"first":true,"second":[1,2]}});
        catalog.begin_operation(FIRST, &intent)?;
        catalog.db.execute(
            "UPDATE operations SET intent=?2 WHERE id=?1",
            params![FIRST, r#"{ "z": {"second":[1,2], "first":true}, "a":1 }"#],
        )?;
        assert!(matches!(
            catalog.begin_operation(FIRST, &intent)?,
            Begin::Known(_)
        ));
        assert!(
            catalog
                .begin_operation(FIRST, &json!({"a":1,"z":{"first":true,"second":[2,1]}}))
                .is_err()
        );
        for id in [
            "invalid".to_owned(),
            FIRST.to_uppercase(),
            FIRST.replace('-', ""),
            format!("{{{FIRST}}}"),
        ] {
            assert!(catalog.begin_operation(&id, &intent).is_err());
            assert!(catalog.operation(&id).is_err());
            assert!(catalog.finish_operation(&id, Value::Null).is_err());
            assert!(
                catalog
                    .fail_operation(&id, "internal", "invalid", false)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn simultaneous_acceptance_has_one_new_operation() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let first = Catalog::open(&path)?;
        let second = Catalog::open(&path)?;
        let barrier = Arc::new(Barrier::new(2));
        let results = thread::scope(|scope| {
            let barrier_a = barrier.clone();
            let a = scope.spawn(move || {
                barrier_a.wait();
                first.begin_operation(FIRST, &json!({"target":"one"}))
            });
            let b = scope.spawn(move || {
                barrier.wait();
                second.begin_operation(FIRST, &json!({"target":"one"}))
            });
            [a.join().unwrap(), b.join().unwrap()]
        });
        let results = results.into_iter().collect::<Result<Vec<_>>>()?;
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Begin::New))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Begin::Known(_)))
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn accepted_intent_and_reservation_survive_process_exit_without_drop() -> Result<()> {
        const CHILD: &str = "BRUH_SANDBOX_CATALOG_EXIT_TEST";
        if let Some(path) = std::env::var_os(CHILD) {
            let catalog = Catalog::open(Path::new(&path))?;
            catalog.begin_operation(FIRST, &json!({"action":"prepare"}))?;
            catalog.put_record_and_pins(
                "reservation",
                "clone",
                &json!({"source":"source"}),
                "clone",
                &["source".into()],
            )?;
            // Skip Connection::drop and its WAL checkpoint, as a daemon crash would.
            std::process::exit(0);
        }
        let directory = TestDir::new();
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "catalog::tests::accepted_intent_and_reservation_survive_process_exit_without_drop",
                "--nocapture",
            ])
            .env(CHILD, directory.database())
            .output()?;
        ensure!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let catalog = Catalog::open(&directory.database())?;
        assert_eq!(catalog.operation(FIRST)?.unwrap().state, "pending");
        assert_eq!(catalog.references("source")?, vec!["clone"]);
        assert_eq!(
            catalog.record::<Value>("reservation", "clone")?,
            Some(json!({"source":"source"}))
        );
        Ok(())
    }

    #[test]
    fn reject_symlinks_hardlinks_insecure_files_and_writable_parents() -> Result<()> {
        let directory = TestDir::new();
        let real = directory.0.join("real.sqlite");
        drop(Catalog::open(&real)?);
        let linked = directory.database();
        symlink(&real, &linked)?;
        assert!(Catalog::open(&linked).is_err());
        fs::remove_file(&linked)?;
        fs::hard_link(&real, &linked)?;
        assert!(Catalog::open(&linked).is_err());
        assert!(Catalog::open(&real).is_err());
        fs::remove_file(&linked)?;
        fs::set_permissions(&real, fs::Permissions::from_mode(0o644))?;
        assert!(Catalog::open(&real).is_err());
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600))?;
        let wal = directory.0.join("real.sqlite-wal");
        symlink(&real, &wal)?;
        assert!(Catalog::open(&real).is_err());
        fs::remove_file(wal)?;
        let parent_link = directory.0.join("link");
        symlink(&directory.0, &parent_link)?;
        assert!(Catalog::open(&parent_link.join("nested.sqlite")).is_err());
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o770))?;
        assert!(Catalog::open(&real).is_err());
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o700))?;
        assert!(Catalog::open(&directory.0.join("../escape.sqlite")).is_err());
        assert!(Catalog::open(Path::new("")).is_err());
        assert!(Catalog::open(&directory.0).is_err());
        Ok(())
    }

    #[test]
    fn reject_unknown_schema_and_corrupt_host_identity() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        catalog.db.pragma_update(None, "user_version", 99)?;
        drop(catalog);
        assert!(Catalog::open(&path).is_err());
        let db = Connection::open(&path)?;
        db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        db.execute(
            "UPDATE metadata SET value='not-a-uuid' WHERE key='host_id'",
            [],
        )?;
        drop(db);
        assert!(Catalog::open(&path).is_err());
        let foreign = directory.0.join("foreign.sqlite");
        fs::File::create(&foreign)?.set_permissions(fs::Permissions::from_mode(0o600))?;
        let db = Connection::open(&foreign)?;
        db.execute_batch("CREATE TABLE unrelated (value TEXT);")?;
        drop(db);
        assert!(Catalog::open(&foreign).is_err());
        Ok(())
    }

    #[test]
    fn refused_operation_commits_failed_disposition_atomically() -> Result<()> {
        let directory = TestDir::new();
        let path = directory.database();
        let catalog = Catalog::open(&path)?;
        let intent = json!({"action":"start", "expected_revision":1, "target":"sandbox"});
        let failed = catalog.record_failed_operation(
            FIRST,
            &intent,
            "failed_precondition",
            "start needs a previously created sandbox",
        )?;
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.error_code.as_deref(), Some("failed_precondition"));
        assert!(catalog.pending_operations()?.is_empty());
        assert_eq!(catalog.operation(FIRST)?, Some(failed.clone()));
        assert!(
            matches!(catalog.begin_operation(FIRST, &intent)?, Begin::Known(op) if *op == failed)
        );
        Ok(())
    }
}
