//! A journal's call log (RFC 0036 § Every call, recorded), for both local
//! backends: `<journal stem>.calls/` beside the journal, one file per
//! execution (`c-<call id>.ndjson`, or `h-<sha256>.ndjson` for an id that is
//! not a plain file name), a JSON line per call as it settled. Not a journal:
//! no catalog discovers it, nothing replays it, and it never reaches a model.
//!
//! A call is appended when its batch is flushed, in no particular order; a
//! reader orders by ordinal. An execution that begins starts its file again
//! ([`CallLog::begin`]), so a script under a call id used before leaves no
//! stale calls. Past [`CALL_LOG_BYTES`] a journal's calls are recorded bare,
//! past twice it only counted, as a `{"counted":N}` line.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use bruh_core::call_log::{
    CALL_LOG_BYTES, CALL_PAGE_LIMIT, CallFilter, CallGroup, CallLog, CallPage, LoggedCall,
};
use bruh_core::session::SessionRecord;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::private_dir;

/// The call log beside one journal.
pub(crate) struct Calls {
    dir: PathBuf,
    bound: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// What the log holds, measured on first use.
    bytes: Option<u64>,
}

/// Where the call log of the journal at `journal` lives.
pub(crate) fn dir(journal: &Path) -> PathBuf {
    journal.with_extension("calls")
}

fn file_name(execution: &str) -> String {
    let plain = !execution.is_empty()
        && execution.len() <= 128
        && execution
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if plain {
        format!("c-{execution}.ndjson")
    } else {
        format!("h-{:x}.ndjson", Sha256::digest(execution.as_bytes()))
    }
}

impl Calls {
    pub(crate) fn beside(journal: &Path) -> Self {
        Self::bounded(journal, CALL_LOG_BYTES)
    }

    pub(crate) fn bounded(journal: &Path, bound: u64) -> Self {
        Self {
            dir: dir(journal),
            bound,
            state: Mutex::default(),
        }
    }

    fn measure(&self) -> Result<u64> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = 0;
        for entry in entries {
            let metadata = entry?.metadata()?;
            if metadata.is_file() {
                bytes += metadata.len();
            }
        }
        Ok(bytes)
    }
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// A line that only counts calls.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counted {
    counted: u64,
}

/// What a scan needs of a call's line.
#[derive(Deserialize)]
struct Head {
    ordinal: u64,
    #[serde(default)]
    groups: Vec<CallGroup>,
}

impl CallLog for Calls {
    fn begin(&self, execution: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.dir.join(file_name(execution));
        let size = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        std::fs::remove_file(&path)
            .with_context(|| format!("start call log {} afresh", path.display()))?;
        if let Some(bytes) = &mut state.bytes {
            *bytes = bytes.saturating_sub(size);
        }
        Ok(())
    }

    fn append(&self, calls: &[LoggedCall]) -> Result<()> {
        if calls.is_empty() {
            return Ok(());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        private_dir(&self.dir)?;
        let mut bytes = match state.bytes {
            Some(bytes) => bytes,
            None => self.measure()?,
        };
        let mut executions: Vec<(&str, Vec<&LoggedCall>)> = Vec::new();
        for call in calls {
            match executions.iter_mut().find(|(id, _)| *id == call.execution) {
                Some((_, list)) => list.push(call),
                None => executions.push((&call.execution, vec![call])),
            }
        }
        let result = (|| -> Result<()> {
            for (execution, calls) in executions {
                let path = self.dir.join(file_name(execution));
                let mut out = Vec::new();
                let mut counted = 0u64;
                for call in calls {
                    let held = bytes + out.len() as u64;
                    if held >= self.bound.saturating_mul(2) {
                        counted += 1;
                        continue;
                    }
                    if held >= self.bound {
                        serde_json::to_writer(&mut out, &(*call).clone().bare())?;
                    } else {
                        serde_json::to_writer(&mut out, call)?;
                    }
                    out.push(b'\n');
                }
                if counted > 0 {
                    writeln!(out, "{{\"counted\":{counted}}}")?;
                }
                open(&path)
                    .and_then(|mut file| file.write_all(&out))
                    .with_context(|| format!("append to call log {}", path.display()))?;
                bytes += out.len() as u64;
            }
            Ok(())
        })();
        // A failed write may have left part of a batch: measure again.
        state.bytes = result.is_ok().then_some(bytes);
        result
    }

    fn page(
        &self,
        execution: &str,
        filter: Option<&CallFilter>,
        offset: usize,
        limit: usize,
    ) -> Result<Option<CallPage>> {
        let path = self.dir.join(file_name(execution));
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut reader = BufReader::new(file);
        // The selection's lines: ordinal, where the line starts, its length.
        let mut selected: Vec<(u64, u64, usize)> = Vec::new();
        let mut ordinals: Vec<u64> = Vec::new();
        let mut unrecorded = 0;
        let mut line = Vec::new();
        let mut at = 0u64;
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            let start = at;
            at += read as u64;
            // An unfinished last line is a write that did not complete.
            if line.last() != Some(&b'\n') {
                break;
            }
            if let Ok(counted) = serde_json::from_slice::<Counted>(&line) {
                unrecorded += counted.counted;
                continue;
            }
            let Ok(head) = serde_json::from_slice::<Head>(&line) else {
                continue;
            };
            ordinals.push(head.ordinal);
            if filter.is_none_or(|filter| filter.selects(&head.groups)) {
                selected.push((head.ordinal, start, read));
            }
        }
        // In ordinal order, the last record of an ordinal winning.
        selected.sort_by_key(|&(ordinal, _, _)| ordinal);
        let mut unique: Vec<(u64, u64, usize)> = Vec::with_capacity(selected.len());
        for entry in selected {
            match unique.last_mut() {
                Some(last) if last.0 == entry.0 => *last = entry,
                _ => unique.push(entry),
            }
        }
        let mut file = reader.into_inner();
        let mut calls = Vec::new();
        for &(_, start, length) in unique.iter().skip(offset).take(limit.min(CALL_PAGE_LIMIT)) {
            let mut bytes = vec![0; length];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut bytes)?;
            calls.push(serde_json::from_slice::<LoggedCall>(&bytes)?);
        }
        ordinals.sort_unstable();
        ordinals.dedup();
        Ok(Some(CallPage {
            calls,
            total: unique.len() as u64,
            unrecorded,
            recorded: ordinals.len() as u64,
        }))
    }
}

/// Copy the call log of `source`'s executions among `records` to
/// `destination`'s, for a fork: its prefix keeps every call it showed.
pub fn copy_calls(source: &Path, destination: &Path, records: &[SessionRecord]) -> Result<()> {
    let (from, to) = (dir(source), dir(destination));
    if !from.is_dir() {
        return Ok(());
    }
    let mut copied = HashSet::new();
    for record in records {
        let SessionRecord::Execution(trace) = record else {
            continue;
        };
        let name = file_name(&trace.call_id);
        if !copied.insert(name.clone()) || !from.join(&name).is_file() {
            continue;
        }
        private_dir(&to)?;
        std::fs::copy(from.join(&name), to.join(&name))
            .with_context(|| format!("copy the call log of {}", trace.call_id))?;
    }
    Ok(())
}

/// Remove the call log of the journal at `journal`, with the journal.
pub fn remove_calls(journal: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir(journal)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "calls/tests.rs"]
mod tests;
