use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::legacy_session::Loaded;
use anyhow::{Result, ensure};
use bruh_core::item::Cost;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter, types::Value};

use crate::files::Positioned;
use crate::{Info, Jsonl, Query, Record, Replay, SessionStore, decode, validate_word};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Payloads,
    Offsets,
}

pub struct Sqlite {
    pub connection: Connection,
    pub path: PathBuf,
    pub files: Jsonl,
    pub mode: Mode,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sessions (
 id INTEGER PRIMARY KEY, name TEXT, project TEXT NOT NULL,
 provider TEXT NOT NULL, model TEXT NOT NULL, created INTEGER NOT NULL,
 activity INTEGER NOT NULL, revision INTEGER NOT NULL,
 head INTEGER NOT NULL DEFAULT 0, checkpoint INTEGER NOT NULL DEFAULT 0,
 cost TEXT NOT NULL, indexed_bytes INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS sessions_recent ON sessions(activity DESC, id DESC);
CREATE INDEX IF NOT EXISTS sessions_project ON sessions(project, activity DESC, id DESC);
CREATE TABLE IF NOT EXISTS records (
 session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 seq INTEGER NOT NULL, kind TEXT NOT NULL,
 payload BLOB, byte_offset INTEGER, byte_length INTEGER,
 PRIMARY KEY(session_id, seq),
 CHECK ((payload IS NOT NULL AND byte_offset IS NULL AND byte_length IS NULL)
     OR (payload IS NULL AND byte_offset IS NOT NULL AND byte_length IS NOT NULL))
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS records_kind ON records(session_id, kind, seq);
CREATE TABLE IF NOT EXISTS search_documents (
 id INTEGER PRIMARY KEY,
 session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 seq INTEGER NOT NULL, text TEXT NOT NULL,
 UNIQUE(session_id, seq)
);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(
 text, content='search_documents', content_rowid='id',
 tokenize="unicode61 remove_diacritics 0 tokenchars '_'"
);
CREATE TRIGGER IF NOT EXISTS search_insert AFTER INSERT ON search_documents BEGIN
 INSERT INTO search(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS search_delete AFTER DELETE ON search_documents BEGIN
 INSERT INTO search(search, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER IF NOT EXISTS search_update AFTER UPDATE ON search_documents BEGIN
 INSERT INTO search(search, rowid, text) VALUES ('delete', old.id, old.text);
 INSERT INTO search(rowid, text) VALUES (new.id, new.text);
END;
PRAGMA user_version=2;
"#;

const INFO_COLUMNS: &str = "id, name, project, provider, model, created, activity, revision";

fn info_row(row: &Row<'_>) -> rusqlite::Result<Info> {
    Ok(Info {
        id: row.get(0)?,
        name: row.get(1)?,
        project: row.get(2)?,
        provider: row.get(3)?,
        model: row.get(4)?,
        created: row.get(5)?,
        activity: row.get(6)?,
        revision: row.get(7)?,
    })
}

impl Sqlite {
    pub fn open(path: &Path, files: Jsonl, mode: Mode) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA cache_size=-32768;")?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version == 0 || version == 2,
            "unsupported prototype schema {version}"
        );
        connection.execute_batch(SCHEMA)?;
        let mode_name = if mode == Mode::Payloads {
            "payloads"
        } else {
            "offsets"
        };
        connection.execute(
            "INSERT OR IGNORE INTO settings(key,value) VALUES('mode',?)",
            [mode_name],
        )?;
        let stored: String =
            connection.query_row("SELECT value FROM settings WHERE key='mode'", [], |r| {
                r.get(0)
            })?;
        ensure!(stored == mode_name, "wrong backend for this database");
        Ok(Self {
            connection,
            path: path.into(),
            files,
            mode,
        })
    }

    /// Import inside an optional outer bulk transaction. A savepoint keeps this
    /// session atomic without making fixture creation one fsync per session.
    pub fn import(&mut self, info: &Info, positioned: &[Positioned], bytes: u64) -> Result<()> {
        let tx = self.connection.savepoint()?;
        tx.execute("DELETE FROM sessions WHERE id=?", [info.id])?;
        tx.execute("INSERT INTO sessions(id,name,project,provider,model,created,activity,revision,cost) VALUES(?,?,?,?,?,?,?,?,?)",
            params![info.id, info.name, info.project, info.provider, info.model, info.created, info.activity, info.revision, serde_json::to_string(&Cost::default())?])?;
        if let Some(name) = &info.name {
            tx.execute(
                "INSERT INTO search_documents(session_id,seq,text) VALUES(?,-1,?)",
                params![info.id, name],
            )?;
        }
        let mut cost = Cost::default();
        let mut checkpoint = 0;
        for entry in positioned {
            insert_record(
                &tx,
                self.mode,
                info.id,
                entry.sequence,
                &entry.record,
                Some((entry.offset, entry.length)),
            )?;
            match &entry.record {
                Record::Usage(u) => cost.record(*u),
                Record::Compacted { .. } => checkpoint = entry.sequence,
                _ => {}
            }
        }
        tx.execute(
            "UPDATE sessions SET head=?, checkpoint=?, cost=?, indexed_bytes=? WHERE id=?",
            params![
                positioned.len() as i64,
                checkpoint,
                serde_json::to_string(&cost)?,
                bytes,
                info.id
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn rebuild(&mut self) -> Result<()> {
        ensure!(
            self.mode == Mode::Offsets,
            "only the file index is rebuildable from files"
        );
        // Complete rebuild, including removal of sessions no longer on disk.
        // Seed/rebuild timing is separate from steady-state query timing.
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            self.connection.execute("DELETE FROM sessions", [])?;
            for id in self.files.ids()? {
                self.import(
                    &self.files.info(id)?,
                    &self.files.scan(id)?,
                    std::fs::metadata(self.files.path(id))?.len(),
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.connection.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(error) => {
                self.connection.execute_batch("ROLLBACK")?;
                Err(error)
            }
        }
    }

    pub fn info(&self, id: i64) -> Result<Info> {
        Ok(self.connection.query_row(
            &format!("SELECT {INFO_COLUMNS} FROM sessions WHERE id=?"),
            [id],
            info_row,
        )?)
    }

    pub fn head(&self, id: i64) -> Result<i64> {
        Ok(self
            .connection
            .query_row("SELECT head FROM sessions WHERE id=?", [id], |r| r.get(0))?)
    }

    pub fn checkpoint_wal(&self) -> Result<()> {
        let (busy, _, _): (i64, i64, i64) =
            self.connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
        ensure!(busy == 0, "checkpoint blocked by a reader");
        Ok(())
    }

    pub fn query_plan(&self, query: &Query<'_>, word: Option<&str>) -> Result<Vec<String>> {
        let (sql, args) = catalog_query(query, word)?;
        let mut statement = self
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        Ok(statement
            .query_map(params_from_iter(args.iter()), |r| r.get(3))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn query(&self, query: &Query<'_>, word: Option<&str>) -> Result<Vec<Info>> {
        let (sql, args) = catalog_query(query, word)?;
        let mut statement = self.connection.prepare_cached(&sql)?;
        Ok(statement
            .query_map(params_from_iter(args.iter()), info_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn source(&self, id: i64, expected_bytes: u64) -> Result<Option<File>> {
        if self.mode == Mode::Payloads {
            return Ok(None);
        }
        let file = File::open(self.files.path(id))?;
        ensure!(
            file.metadata()?.len() == expected_bytes,
            "stale file index: journal length changed; rebuild required"
        );
        let actual = self.files.info(id)?;
        ensure!(
            actual.revision == self.info(id)?.revision,
            "stale file index: metadata revision changed; rebuild required"
        );
        Ok(Some(file))
    }

    fn projection(
        &self,
        id: i64,
        checkpoint: i64,
        head: i64,
        file: &mut Option<File>,
        info: &Info,
    ) -> Result<Vec<bruh_core::Item>> {
        let mut items = Vec::new();
        // The primary key seeks directly to the checkpoint, not the start of
        // the session. Usage/diagnostics are not decoded on this fast path.
        for record in read_records(
            &self.connection,
            "SELECT payload,byte_offset,byte_length FROM records WHERE session_id=?1 AND seq>=?2 AND seq<=?3 AND kind IN ('item','compacted') ORDER BY seq",
            params![id, checkpoint, head],
            file,
            info,
        )? {
            match record {
                Record::Compacted { items: replacement } => items = replacement,
                Record::Item(item) => items.push(item),
                _ => anyhow::bail!("indexed record kind does not match payload"),
            }
        }
        Ok(items)
    }
}

fn catalog_query(query: &Query<'_>, word: Option<&str>) -> Result<(String, Vec<Value>)> {
    let mut sql = format!("SELECT {INFO_COLUMNS} FROM sessions WHERE 1=1");
    let mut args = Vec::new();
    if let Some(project) = query.project {
        sql.push_str(" AND project=?");
        args.push(project.to_owned().into());
    }
    if let Some(key) = query.after {
        sql.push_str(" AND (activity,id)<(?,?)");
        args.push(key.activity.into());
        args.push(key.id.into());
    }
    if let Some(word) = word {
        validate_word(word)?;
        // IN deduplicates sessions before pagination. Chronological results,
        // not bm25 ranking. Common-term sorting is deliberately benchmarked.
        sql.push_str(" AND id IN (SELECT c.session_id FROM search JOIN search_documents c ON c.id=search.rowid WHERE search MATCH ?)");
        args.push(format!("\"{word}\"").into());
    }
    sql.push_str(" ORDER BY activity DESC,id DESC LIMIT ?");
    args.push(i64::try_from(query.limit)?.into());
    Ok((sql, args))
}

fn insert_record(
    conn: &Connection,
    mode: Mode,
    id: i64,
    seq: i64,
    record: &Record,
    position: Option<(u64, u64)>,
) -> Result<()> {
    let (payload, offset, length) = match mode {
        Mode::Payloads => (Some(serde_json::to_vec(record)?), None, None),
        Mode::Offsets => {
            let (offset, length) =
                position.ok_or_else(|| anyhow::anyhow!("missing journal position"))?;
            (None, Some(offset), Some(length))
        }
    };
    conn.prepare_cached("INSERT INTO records(session_id,seq,kind,payload,byte_offset,byte_length) VALUES(?,?,?,?,?,?)")?
        .execute(params![id,seq,record.kind(),payload,offset,length])?;
    if let Some(text) = record.search_text() {
        conn.prepare_cached("INSERT INTO search_documents(session_id,seq,text) VALUES(?,?,?)")?
            .execute(params![id, seq, text])?;
    }
    Ok(())
}

fn read_records(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
    file: &mut Option<File>,
    info: &Info,
) -> Result<Vec<Record>> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(args)?;
    let mut out = Vec::new();
    let meta = info.meta();
    let mut buffer = Vec::new();
    let file_length = file
        .as_ref()
        .map(|f| f.metadata().map(|m| m.len()))
        .transpose()?;
    while let Some(row) = rows.next()? {
        if let Some(file) = file.as_mut() {
            let offset: u64 = row.get(1)?;
            let length: usize = row.get(2)?;
            ensure!(
                offset
                    .checked_add(length as u64)
                    .is_some_and(|end| Some(end) <= file_length),
                "invalid byte range in index"
            );
            buffer.resize(length, 0);
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buffer)?;
            out.push(decode(&buffer, &meta)?);
        } else {
            // Borrow SQLite's bytes: no intermediate JSON string/blob clone.
            let bytes = row.get_ref(0)?.as_blob()?;
            out.push(decode(bytes, &meta)?);
        }
    }
    Ok(out)
}

impl SessionStore for Sqlite {
    fn label(&self) -> &'static str {
        if self.mode == Mode::Payloads {
            "sqlite"
        } else {
            "indexed-jsonl"
        }
    }
    fn list(&self, query: &Query<'_>) -> Result<Vec<Info>> {
        self.query(query, None)
    }
    fn search(&self, word: &str, query: &Query<'_>) -> Result<Vec<Info>> {
        self.query(query, Some(word))
    }

    fn load(&self, id: i64) -> Result<Loaded> {
        let tx = self.connection.unchecked_transaction()?;
        let info = self.info(id)?;
        let (head, checkpoint, bytes): (i64, i64, u64) = self.connection.query_row(
            "SELECT head,checkpoint,indexed_bytes FROM sessions WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mut file = self.source(id, bytes)?;
        let items = self.projection(id, checkpoint, head, &mut file, &info)?;
        let mut loaded = Loaded {
            meta: Some(info.meta()),
            items,
            ..Default::default()
        };
        for kind in ["usage", "auxiliary"] {
            for record in read_records(
                &self.connection,
                "SELECT payload,byte_offset,byte_length FROM records WHERE session_id=?1 AND kind=?2 AND seq<=?3 ORDER BY seq",
                params![id, kind, head],
                &mut file,
                &info,
            )? {
                match record {
                    Record::Usage(u) => loaded.usage.push(u),
                    Record::Auxiliary(a) => loaded.auxiliary.push(a),
                    _ => anyhow::bail!("indexed record kind does not match payload"),
                }
            }
        }
        tx.commit()?;
        Ok(loaded)
    }

    fn replay(&self, id: i64) -> Result<Replay> {
        let tx = self.connection.unchecked_transaction()?;
        let info = self.info(id)?;
        let (head, checkpoint, bytes, cost): (i64, i64, u64, String) = self.connection.query_row(
            "SELECT head,checkpoint,indexed_bytes,cost FROM sessions WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let mut file = self.source(id, bytes)?;
        let items = self.projection(id, checkpoint, head, &mut file, &info)?;
        let out = Replay {
            meta: info.meta(),
            items,
            cost: serde_json::from_str(&cost)?,
        };
        tx.commit()?;
        Ok(out)
    }

    fn rename(&mut self, id: i64, revision: i64, name: Option<&str>) -> Result<()> {
        if self.mode == Mode::Offsets {
            ensure!(
                self.info(id)?.revision == revision,
                "metadata revision conflict"
            );
            self.files.rename(id, revision, name)?;
        }
        let tx = self.connection.transaction()?;
        let changed = tx.execute(
            "UPDATE sessions SET name=?,revision=revision+1 WHERE id=? AND revision=?",
            params![name, id, revision],
        )?;
        ensure!(
            changed == 1,
            "metadata revision conflict or missing session"
        );
        tx.execute(
            "DELETE FROM search_documents WHERE session_id=? AND seq=-1",
            [id],
        )?;
        if let Some(name) = name {
            tx.execute(
                "INSERT INTO search_documents(session_id,seq,text) VALUES(?,-1,?)",
                params![id, name],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn append(&mut self, id: i64, head: i64, records: &[Record], activity: i64) -> Result<i64> {
        if self.mode == Mode::Offsets {
            let bytes: u64 = self.connection.query_row(
                "SELECT indexed_bytes FROM sessions WHERE id=?",
                [id],
                |r| r.get(0),
            )?;
            self.source(id, bytes)?;
            ensure!(self.head(id)? == head, "journal head conflict");
            self.files.append(id, head, records, activity)?;
            // Prototype write path: rebuild this session. Reads use byte seeks;
            // incremental tail indexing and failure reconciliation are RFC work.
            self.import(
                &self.files.info(id)?,
                &self.files.scan(id)?,
                std::fs::metadata(self.files.path(id))?.len(),
            )?;
            return self.head(id);
        }
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let state: Option<(i64, i64, String)> = tx
            .query_row(
                "SELECT head,checkpoint,cost FROM sessions WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (actual, mut checkpoint, cost) =
            state.ok_or_else(|| anyhow::anyhow!("missing session"))?;
        ensure!(actual == head, "journal head conflict");
        let mut cost: Cost = serde_json::from_str(&cost)?;
        for (n, record) in records.iter().enumerate() {
            let seq = head + n as i64 + 1;
            insert_record(&tx, self.mode, id, seq, record, None)?;
            match record {
                Record::Compacted { .. } => checkpoint = seq,
                Record::Usage(u) => cost.record(*u),
                _ => {}
            }
        }
        let next = head + records.len() as i64;
        tx.execute(
            "UPDATE sessions SET head=?,checkpoint=?,cost=?,activity=max(activity,?) WHERE id=?",
            params![
                next,
                checkpoint,
                serde_json::to_string(&cost)?,
                activity,
                id
            ],
        )?;
        tx.commit()?;
        Ok(next)
    }
}
