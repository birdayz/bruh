//! Frozen pre-catalog codec from fdcc781, for the recorded benchmark baseline.
//! Append-only JSONL session log.
//!
//! One header line, then one line per item and one per provider round trip,
//! flushed as it happens. A crashed process leaves a readable session; a
//! resumed one is just the items replayed into a fresh agent. Nothing here
//! interprets the content — usage is stored as measured, and whoever reads it
//! back decides what a total means.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use bruh_core::item::{Item, Opaque, Usage};
use bruh_core::session::{AuxiliaryOutcome, ItemShape};

/// The measured diagnostic shape predates provider-instance identities.
/// Keep it local so current core metadata cannot change the frozen codec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuxiliaryCall {
    pub purpose: String,
    pub model: String,
    pub system_bytes: usize,
    pub request: ItemShape,
    pub elapsed_ms: u64,
    pub outcome: AuxiliaryOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub version: u32,
    pub provider: String,
    pub model: String,
    pub cwd: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Line {
    Meta(Meta),
    Item(Item),
    Usage(Usage),
    Auxiliary(AuxiliaryCall),
    Compacted { items: Vec<Item> },
}

/// A session read back off disk.
///
/// A struct rather than a tuple because the answer keeps growing a field, and
/// `let (_, _, items)` at three call sites is how the wrong one gets used.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    pub meta: Option<Meta>,
    pub items: Vec<Item>,
    /// One sample per provider round trip, in the order they happened. Empty
    /// for sessions written before these lines existed — the log is append-only
    /// and old ones are not going to grow them.
    pub usage: Vec<Usage>,
    /// Interceptor-owned provider calls, retained for diagnostics but excluded
    /// from conversation projection and resumed accounting.
    pub auxiliary: Vec<AuxiliaryCall>,
}

pub struct Session {
    path: PathBuf,
    file: File,
}

impl Session {
    /// Create or truncate a session file and write its header.
    pub fn create(path: impl Into<PathBuf>, meta: &Meta) -> Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        let mut s = Session { path, file };
        s.write_line(&Line::Meta(meta.clone()))?;
        Ok(s)
    }

    /// Continue an existing session without rewriting its header or history.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut file = OpenOptions::new().read(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        if len > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                // A killed write commonly leaves half a JSON object. Keep it
                // for forensics, but terminate it so the first resumed record
                // does not become part of the same invalid line.
                file.write_all(b"\n")?;
                file.flush()?;
            }
        }
        Ok(Session { path, file })
    }

    pub fn append(&mut self, item: &Item) -> Result<()> {
        // Clone is the price of one enum over every line kind; a session line
        // is small and this happens once per item.
        self.write_line(&Line::Item(item.clone()))
    }

    /// Record what one provider round trip measured. Kept per step rather than
    /// as a running total so the log can still answer questions the renderer
    /// was not asked at the time.
    pub fn append_usage(&mut self, usage: &Usage) -> Result<()> {
        self.write_line(&Line::Usage(*usage))
    }

    pub fn append_auxiliary(&mut self, call: &AuxiliaryCall) -> Result<()> {
        self.write_line(&Line::Auxiliary(call.clone()))
    }

    /// Record a replacement projection while retaining the old item lines.
    pub fn append_compaction(&mut self, items: &[Item]) -> Result<()> {
        self.write_line(&Line::Compacted {
            items: items.to_vec(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write_line(&mut self, line: &Line) -> Result<()> {
        serde_json::to_writer(&mut self.file, line)?;
        self.file.write_all(b"\n")?;
        self.file.flush()?;
        Ok(())
    }
}

const ITEM_PREFIX: &[u8] = br#"{"kind":"item","#;
const COMPACTED_PREFIX: &[u8] = br#"{"kind":"compacted","#;

/// Find the last compaction written by [`Session`]. Everything projected before
/// it is dead history, though usage and auxiliary diagnostics before it remain
/// live and still have to be loaded.
fn last_compaction(reader: &mut BufReader<File>) -> Result<Option<u64>> {
    let mut line = Vec::new();
    let mut offset = 0;
    let mut last = None;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if line.starts_with(COMPACTED_PREFIX)
            && matches!(
                serde_json::from_slice::<Line>(&line),
                Ok(Line::Compacted { .. })
            )
        {
            last = Some(offset);
        }
        offset += read as u64;
    }
    reader.seek(SeekFrom::Start(0))?;
    Ok(last)
}

fn legacy_raw(line: &[u8]) -> Option<serde_json::Value> {
    #[derive(Deserialize)]
    struct LegacyLine {
        raw: Option<serde_json::Value>,
    }

    serde_json::from_slice::<LegacyLine>(line).ok()?.raw
}

/// Read a session back. Unparseable lines are skipped rather than fatal: a
/// truncated last line is the normal shape of a killed process.
pub fn load(path: impl AsRef<Path>) -> Result<Loaded> {
    let file = File::open(path.as_ref())?;
    let mut reader = BufReader::new(file);
    let compacted_at = last_compaction(&mut reader)?;
    let mut out = Loaded::default();
    let mut line = Vec::new();
    let mut offset = 0;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let before_projection = compacted_at.is_some_and(|at| offset < at);
        offset += read as u64;
        // A compaction replaces every item projection before it. Native lines
        // put the enum tag first, so stale (and often large) items can be passed
        // over without building their JSON trees. Non-native formatting still
        // takes the ordinary compatibility path below.
        if before_projection
            && (line.starts_with(ITEM_PREFIX) || line.starts_with(COMPACTED_PREFIX))
        {
            continue;
        }
        match serde_json::from_slice::<Line>(&line) {
            Ok(Line::Meta(m)) => out.meta = Some(m),
            Ok(Line::Item(mut i)) => {
                // Before opaque blobs carried provenance, reasoning stored its
                // provider wire value directly in `raw`. The header tells us
                // who minted it, so migrate rather than silently discarding the
                // model state when an old session is resumed.
                if let Item::Reasoning { opaque, .. } = &mut i
                    && opaque.is_none()
                    && let Some(raw) = legacy_raw(&line).filter(|v| !v.is_null())
                    && let Some(meta) = &out.meta
                {
                    *opaque = Some(Opaque::new(&meta.provider, &meta.model, raw));
                }
                out.items.push(i);
            }
            Ok(Line::Usage(u)) => out.usage.push(u),
            Ok(Line::Auxiliary(call)) => out.auxiliary.push(call),
            Ok(Line::Compacted { items }) => out.items = items,
            Err(_) => continue,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auxiliary_diagnostics_keep_the_historical_shape_without_a_provider_field() {
        let call = AuxiliaryCall {
            purpose: "fixture diagnostic".into(),
            model: "fixture-model".into(),
            system_bytes: 128,
            request: ItemShape::default(),
            elapsed_ms: 12,
            outcome: AuxiliaryOutcome::Failed {
                error: "cancelled".into(),
            },
        };
        let expected = concat!(
            r#"{"kind":"auxiliary","purpose":"fixture diagnostic","model":"fixture-model","#,
            r#""system_bytes":128,"request":{"items":0,"messages":0,"reasoning":0,"tool_calls":0,"#,
            r#""tool_results":0,"serialized_bytes":0},"elapsed_ms":12,"#,
            r#""outcome":{"status":"failed","error":"cancelled"}}"#,
        );
        assert_eq!(
            serde_json::to_string(&Line::Auxiliary(call.clone())).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_string(&crate::Record::Auxiliary(call.clone())).unwrap(),
            expected
        );
        let Line::Auxiliary(decoded) = serde_json::from_str(expected).unwrap() else {
            panic!("not an auxiliary diagnostic")
        };
        assert_eq!(decoded, call);
    }
}
