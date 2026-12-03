use std::fs::{File, FileTimes};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::legacy_session::{self as session, Loaded, Session};
use anyhow::{Context, Result, ensure};

use crate::{
    Info, Query, Record, Replay, SessionStore, contains_word, decode, page, replay_loaded,
    validate_word,
};

#[derive(Clone)]
pub struct Jsonl {
    pub root: PathBuf,
}

pub struct Positioned {
    pub sequence: i64,
    pub offset: u64,
    pub length: u64,
    pub record: Record,
}

impl Jsonl {
    pub fn new(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root.join("sessions"))?;
        std::fs::create_dir_all(root.join("metadata"))?;
        Ok(Self { root: root.into() })
    }

    pub fn path(&self, id: i64) -> PathBuf {
        self.root.join("sessions").join(format!("{id:09}.jsonl"))
    }
    pub fn metadata_path(&self, id: i64) -> PathBuf {
        self.root.join("metadata").join(format!("{id:09}.json"))
    }

    pub fn info(&self, id: i64) -> Result<Info> {
        Ok(serde_json::from_reader(BufReader::new(File::open(
            self.metadata_path(id),
        )?))?)
    }

    pub fn save_info(&self, info: &Info) -> Result<()> {
        let path = self.metadata_path(info.id);
        let temp = path.with_extension("json.tmp");
        let mut file = File::create(&temp)?;
        serde_json::to_writer(&mut file, info)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(temp, &path)?;
        #[cfg(unix)]
        File::open(path.parent().unwrap())?.sync_all()?;
        Ok(())
    }

    pub fn create(&self, info: &Info, records: &[Record]) -> Result<()> {
        ensure!(!self.path(info.id).exists(), "session already exists");
        let mut session = Session::create(self.path(info.id), &info.meta())?;
        write_records(&mut session, records)?;
        self.save_info(info)?;
        self.set_activity(info.id, info.activity)?;
        Ok(())
    }

    fn set_activity(&self, id: i64, activity: i64) -> Result<()> {
        let time = UNIX_EPOCH + Duration::from_secs(activity.try_into()?);
        File::open(self.path(id))?.set_times(FileTimes::new().set_modified(time))?;
        Ok(())
    }

    pub fn ids(&self) -> Result<Vec<i64>> {
        std::fs::read_dir(self.root.join("sessions"))?
            .filter_map(|entry| match entry {
                Ok(entry) => {
                    let p = entry.path();
                    if p.extension().is_some_and(|s| s == "jsonl") {
                        Some(
                            p.file_stem()
                                .unwrap()
                                .to_string_lossy()
                                .parse::<i64>()
                                .map_err(Into::into),
                        )
                    } else {
                        None
                    }
                }
                Err(e) => Some(Err(e.into())),
            })
            .collect()
    }

    pub fn scan(&self, id: i64) -> Result<Vec<Positioned>> {
        let meta = self.info(id)?.meta();
        let mut reader = BufReader::new(File::open(self.path(id))?);
        let mut out = Vec::new();
        let mut line = Vec::new();
        let mut offset = 0;
        loop {
            line.clear();
            let len = reader.read_until(b'\n', &mut line)?;
            if len == 0 {
                break;
            }
            if let Ok(record) = decode(&line, &meta) {
                out.push(Positioned {
                    sequence: out.len() as i64 + 1,
                    offset,
                    length: len as u64,
                    record,
                });
            }
            offset += len as u64;
        }
        Ok(out)
    }

    /// A cheap improvement to the filename-only baseline, not the shipped code:
    /// stat each path once instead of recomputing mtime in sort comparisons.
    pub fn picker_cached_stat(&self, limit: usize) -> Result<Vec<PathBuf>> {
        let mut rows = Vec::new();
        for id in self.ids()? {
            let path = self.path(id);
            let modified = std::fs::metadata(&path)?.modified()?;
            rows.push((modified, path));
        }
        rows.sort_unstable_by(|a, b| b.cmp(a));
        rows.truncate(limit);
        Ok(rows.into_iter().map(|(_, path)| path).collect())
    }

    /// Same work as the existing TUI picker: enumerate JSONL filenames, stat
    /// them, sort by mtime. It does NOT provide names, projects, or search.
    pub fn current_picker(&self, limit: usize) -> Result<Vec<PathBuf>> {
        let mut paths: Vec<_> = std::fs::read_dir(self.root.join("sessions"))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        paths.sort_by_key(|path| {
            std::cmp::Reverse(
                std::fs::metadata(path)
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH),
            )
        });
        paths.truncate(limit);
        Ok(paths)
    }
}

fn write_records(session: &mut Session, records: &[Record]) -> Result<()> {
    for record in records {
        match record {
            Record::Item(item) => session.append(item)?,
            Record::Usage(usage) => session.append_usage(usage)?,
            Record::Auxiliary(call) => session.append_auxiliary(call)?,
            Record::Compacted { items } => session.append_compaction(items)?,
        }
    }
    Ok(())
}

impl SessionStore for Jsonl {
    fn label(&self) -> &'static str {
        "jsonl"
    }

    fn list(&self, query: &Query<'_>) -> Result<Vec<Info>> {
        let rows = self
            .ids()?
            .into_iter()
            .map(|id| self.info(id))
            .collect::<Result<Vec<_>>>()?;
        Ok(page(rows, query))
    }

    fn search(&self, word: &str, query: &Query<'_>) -> Result<Vec<Info>> {
        validate_word(word)?;
        let mut hits = Vec::new();
        for id in self.ids()? {
            let info = self.info(id)?;
            if !query.accepts(&info) {
                continue;
            }
            let mut found = info
                .name
                .as_deref()
                .is_some_and(|name| contains_word(name, word));
            if !found {
                // Search the durable original messages, not load()'s compacted projection.
                let meta = info.meta();
                let mut reader = BufReader::new(File::open(self.path(id))?);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    if reader.read_until(b'\n', &mut line)? == 0 {
                        break;
                    }
                    if decode(&line, &meta)
                        .ok()
                        .and_then(|r| r.search_text().map(|s| contains_word(s, word)))
                        == Some(true)
                    {
                        found = true;
                        break;
                    }
                }
            }
            if found {
                hits.push(info);
            }
        }
        Ok(page(hits, query))
    }

    fn load(&self, id: i64) -> Result<Loaded> {
        session::load(self.path(id))
    }
    fn replay(&self, id: i64) -> Result<Replay> {
        replay_loaded(self.load(id)?)
    }

    fn rename(&mut self, id: i64, revision: i64, name: Option<&str>) -> Result<()> {
        let mut info = self.info(id)?;
        ensure!(info.revision == revision, "metadata revision conflict");
        info.name = name.map(str::to_owned);
        info.revision += 1;
        self.save_info(&info)
    }

    fn append(&mut self, id: i64, head: i64, records: &[Record], activity: i64) -> Result<i64> {
        ensure!(self.scan(id)?.len() as i64 == head, "journal head conflict");
        let mut session = Session::open(self.path(id)).context("open append-only journal")?;
        // Like production, partial writes are not an atomic multi-record batch.
        write_records(&mut session, records)?;
        let mut info = self.info(id)?;
        info.activity = info.activity.max(activity);
        self.save_info(&info)?;
        self.set_activity(id, info.activity)?;
        Ok(head + records.len() as i64)
    }
}
