use super::*;
use anyhow::Context as _;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use std::{path::PathBuf, sync::Mutex, time::Duration};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Database(Arc<Inner>);
struct Inner {
    root: PathBuf,
    connection: Mutex<Option<Db>>,
}

impl Database {
    pub(crate) fn new(directory: &Path) -> Self {
        Self(Arc::new(Inner {
            root: directory.join(".schedules"),
            connection: Mutex::default(),
        }))
    }

    pub(super) fn root(&self) -> &Path {
        &self.0.root
    }

    pub(super) async fn access<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Db) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut slot = inner.connection.lock().unwrap();
            if slot.is_none() {
                *slot = Some(Db::open(&inner.root)?);
            }
            work(slot.as_mut().unwrap())
        })
        .await?
    }
}

pub(super) struct Db(Connection);

const JOB_COLUMNS: &str = "id, project, definition, state, next_at";
fn job(row: &Row<'_>) -> rusqlite::Result<Job> {
    let definition = serde_json::from_str(&row.get::<_, String>(2)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(Job {
        id: row.get(0)?,
        project: row.get(1)?,
        definition,
        state: row.get(3)?,
        next_at: row.get(4)?,
    })
}

pub(super) struct Run {
    pub id: String,
    pub job: Job,
}

#[derive(Default)]
pub(super) struct Patch {
    pub name: Option<String>,
    pub message: Option<String>,
    pub timing: Option<Timing>,
    pub journal: Option<Option<String>>,
    pub enabled: Option<bool>,
}

impl Db {
    fn open(root: &Path) -> Result<Self> {
        let path = root.join("jobs.sqlite3");
        crate::socket::prepare_socket_dir(&path)?;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(3))?;
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS jobs (
              id TEXT PRIMARY KEY NOT NULL, project TEXT NOT NULL, definition TEXT NOT NULL,
              state TEXT NOT NULL, next_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS jobs_project ON jobs(project, id);
            CREATE INDEX IF NOT EXISTS jobs_due ON jobs(next_at) WHERE state='active';
            CREATE TABLE IF NOT EXISTS runs (
              id TEXT PRIMARY KEY NOT NULL, job_id TEXT NOT NULL, project TEXT NOT NULL,
              name TEXT NOT NULL, scheduled_at INTEGER NOT NULL, started_at INTEGER NOT NULL,
              finished_at INTEGER, status TEXT NOT NULL, conversation_id TEXT, error TEXT
            );
            CREATE INDEX IF NOT EXISTS runs_project ON runs(project, started_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS runs_recent ON runs(started_at DESC, id DESC);
            CREATE UNIQUE INDEX IF NOT EXISTS runs_active ON runs(job_id) WHERE status='running';",
        )?;
        Ok(Self(db))
    }

    pub fn create(&mut self, project: String, definition: Definition, now: i64) -> Result<Job> {
        definition.validate()?;
        let next_at = definition.timing.next(now)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM jobs WHERE project=?",
            [&project],
            |row| row.get(0),
        )?;
        ensure!(
            count < MAX_SCHEDULES as i64,
            Invalid("Project schedule limit reached; delete an unused schedule")
        );
        let job = Job {
            id: Uuid::new_v4().to_string(),
            project,
            definition,
            state: "active".into(),
            next_at: Some(next_at),
        };
        tx.execute(
            "INSERT INTO jobs(id, project, definition, state, next_at) VALUES (?, ?, ?, ?, ?)",
            params![
                job.id,
                job.project,
                serde_json::to_string(&job.definition)?,
                job.state,
                job.next_at
            ],
        )?;
        tx.commit()?;
        Ok(job)
    }

    pub fn get(&self, project: &str, id: &str) -> Result<Job> {
        Self::find(&self.0, project, id)
    }

    fn find(db: &Connection, project: &str, id: &str) -> Result<Job> {
        db.query_row(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE project=? AND id=?"),
            params![project, id],
            job,
        )
        .optional()?
        .ok_or_else(|| Invalid("Schedule not found in this project").into())
    }

    /// The job as it was and as written, both in the update's own
    /// transaction: no other writer's change can fall between them.
    pub fn update(
        &mut self,
        project: &str,
        id: &str,
        patch: Patch,
        now: i64,
    ) -> Result<(Job, Job)> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = Self::find(&tx, project, id)?;
        let mut job = before.clone();
        // The same timing again is no change: the run it owes stays owed.
        let timing_changed = patch
            .timing
            .as_ref()
            .is_some_and(|timing| *timing != job.definition.timing);
        if let Some(timing) = patch.timing {
            job.definition.timing = timing;
        }
        if let Some(name) = patch.name {
            job.definition.name = name;
        }
        if let Some(message) = patch.message {
            job.definition.message = message;
        }
        if let Some(journal) = patch.journal {
            job.definition.journal = journal;
        }
        job.definition.validate()?;
        let new_time = if timing_changed {
            Some(job.definition.timing.next(now)?)
        } else {
            None
        };
        if patch.enabled == Some(false) && (job.state != "finished" || timing_changed) {
            job.state = "paused".into();
            job.next_at = None;
        } else if (job.state != "paused" && timing_changed) || patch.enabled == Some(true) {
            ensure!(
                job.state != "finished" || timing_changed,
                Invalid("Set a new time to re-arm a finished schedule")
            );
            if let Some(new_time) = new_time {
                job.next_at = Some(new_time);
            } else if job.state == "paused" {
                job.next_at = Some(job.definition.timing.next(now)?);
            }
            job.state = "active".into();
        }
        tx.execute(
            "UPDATE jobs SET definition=?, state=?, next_at=? WHERE id=?",
            params![
                serde_json::to_string(&job.definition)?,
                job.state,
                job.next_at,
                id
            ],
        )?;
        tx.commit()?;
        Ok((before, job))
    }

    /// Deletes the job and returns it as it was when deleted.
    pub fn delete(&mut self, project: &str, id: &str) -> Result<Job> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = Self::find(&tx, project, id)?;
        tx.execute(
            "DELETE FROM jobs WHERE project=? AND id=?",
            params![project, id],
        )?;
        tx.commit()?;
        Ok(job)
    }

    pub fn list(
        &self,
        project: &str,
        directory: &Path,
        page: Page,
        view: fn(&Job, &Path) -> Value,
    ) -> Result<Value> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE project=?
            ORDER BY json_extract(definition, '$.name') COLLATE NOCASE, id LIMIT ? OFFSET ?"
        ))?;
        let rows = stmt
            .query_map(
                params![project, page.limit as i64 + 1, page.offset as i64],
                job,
            )?
            .map(|job| Ok(view(&job?, directory)))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(page.result("schedules", rows))
    }

    pub fn history(
        &self,
        project: Option<&str>,
        id: Option<&str>,
        errors_only: bool,
        page: Page,
    ) -> Result<Value> {
        let scope = if project.is_some() {
            "project=?1"
        } else {
            "?1 IS NULL"
        };
        let mut stmt = self.0.prepare(&format!("SELECT id, job_id, name, scheduled_at, started_at, finished_at, status, conversation_id, error, project
            FROM runs WHERE {scope} AND (?2 IS NULL OR job_id=?2)
            AND (NOT ?3 OR error IS NOT NULL)
            ORDER BY started_at DESC, id DESC LIMIT ?4 OFFSET ?5"))?;
        let rows = stmt.query_map(params![project, id, errors_only, page.limit as i64 + 1, page.offset as i64], |row| {
            let mut value = json!({
                "id":row.get::<_,String>(0)?, "scheduleId":row.get::<_,String>(1)?, "name":row.get::<_,String>(2)?,
                "scheduledAt":row.get::<_,i64>(3)?, "startedAt":row.get::<_,i64>(4)?, "finishedAt":row.get::<_,Option<i64>>(5)?,
                "status":row.get::<_,String>(6)?, "conversationId":row.get::<_,Option<String>>(7)?, "error":row.get::<_,Option<String>>(8)?
            });
            if project.is_none() {
                value["project"] = json!(row.get::<_,String>(9)?);
            }
            Ok(value)
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(page.result("runs", rows))
    }

    pub fn claim(&mut self, now: i64, limit: usize) -> Result<Vec<Run>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let due = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {JOB_COLUMNS} FROM jobs
                WHERE state='active' AND next_at<=? AND NOT EXISTS
                (SELECT 1 FROM runs WHERE job_id=jobs.id AND status='running')
                ORDER BY next_at, id LIMIT ?"
            ))?;
            stmt.query_map(params![now, limit as i64], job)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut claimed = Vec::new();
        for job in due {
            let scheduled_at = job.next_at.context("due schedule has no time")?;
            let next_at = match job.definition.timing {
                Timing::Once { .. } => None,
                Timing::Cron { .. } => job.definition.timing.next(now).ok(),
            };
            let state = if next_at.is_some() {
                "active"
            } else {
                "finished"
            };
            tx.execute(
                "UPDATE jobs SET state=?, next_at=? WHERE id=?",
                params![state, next_at, job.id],
            )?;
            let id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO runs(id, job_id, project, name, scheduled_at, started_at, status)
                VALUES (?, ?, ?, ?, ?, ?, 'running')",
                params![
                    id,
                    job.id,
                    job.project,
                    job.definition.name,
                    scheduled_at,
                    now
                ],
            )?;
            claimed.push(Run { id, job });
        }
        tx.commit()?;
        Ok(claimed)
    }

    pub fn finish(&mut self, run: &Run, result: worker::RunResult, now: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("UPDATE runs SET status=?, conversation_id=?, error=?, finished_at=? WHERE id=? AND status='running'",
            params![result.status, result.conversation_id, result.error, now, run.id])?;
        tx.execute("DELETE FROM runs WHERE id IN (SELECT id FROM runs WHERE project=? AND finished_at IS NOT NULL
            ORDER BY started_at DESC, id DESC LIMIT -1 OFFSET ?)", params![run.job.project, RUN_RETENTION as i64])?;
        tx.commit()?;
        Ok(())
    }

    pub fn interrupt(&mut self, now: i64) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE runs SET status='interrupted', finished_at=?,
            error='Scheduler stopped before the outcome was recorded; delivery may have occurred' WHERE status='running'", [now])?;
        tx.execute(
            "DELETE FROM runs WHERE id IN (SELECT id FROM (SELECT id,
            row_number() OVER (PARTITION BY project ORDER BY started_at DESC, id DESC) AS position
            FROM runs WHERE finished_at IS NOT NULL) WHERE position>?)",
            [RUN_RETENTION as i64],
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// Tests see when a connection waits for another writer: on the one
/// connection a test chooses, a busy handler that says so, then waits as the
/// busy timeout would.
#[cfg(test)]
pub(super) mod tests_busy {
    use std::sync::atomic::{AtomicBool, Ordering};

    pub static CONTENDED: AtomicBool = AtomicBool::new(false);

    pub fn wait(attempts: i32) -> bool {
        CONTENDED.store(true, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(10));
        attempts < 300
    }

    impl super::Db {
        /// This connection says when it waits for another writer.
        pub fn signal_contention(&self) {
            self.0.busy_handler(Some(wait)).unwrap();
        }
    }
}
