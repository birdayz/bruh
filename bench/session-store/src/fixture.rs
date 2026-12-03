//! Deterministic, offline corpus. Both SQL layouts index the exact files the
//! production JSONL loader reads. No user session data is consulted.
use std::path::Path;
use std::time::Instant;

use anyhow::{Result, ensure};
use bruh_core::item::{Image, Item, Opaque};
use bruh_core::session::{AuxiliaryOutcome, ItemShape};
use serde::{Deserialize, Serialize};

use crate::legacy_session::AuxiliaryCall;
use crate::{Info, Jsonl, Mode, Record, Sqlite, Usage};

#[derive(Debug, Serialize, Deserialize)]
pub struct Case {
    pub id: i64,
    pub label: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub sessions: usize,
    pub turns: usize,
    pub tool_bytes: usize,
    pub cases: Vec<Case>,
    pub jsonl_seed_seconds: f64,
    pub sqlite_index_seconds: f64,
    pub offset_index_seconds: f64,
}

pub fn info(id: i64) -> Info {
    Info {
        id,
        name: (id % 3 != 0).then(|| format!("Topic {id}")),
        project: format!("/projects/project-{:02}", id % 32),
        provider: "fixture".into(),
        model: "fixture-model".into(),
        created: 1_700_000_000 + id / 4,
        activity: 1_700_000_000 + id / 4, // Deliberate ties for keyset tests.
        revision: 0,
    }
}

pub fn records(
    id: i64,
    turns: usize,
    tool_bytes: usize,
    compact: bool,
    opaque_bytes: usize,
) -> Vec<Record> {
    let payload = "abcdef 0123456789\n".repeat(tool_bytes.div_ceil(18));
    let payload = &payload[..tool_bytes.min(payload.len())];
    let mut records = Vec::new();
    for n in 0..turns {
        let rare = if id % 997 == 0 { " rareterm" } else { "" };
        records.push(Record::Item(Item::user(format!(
            "sessionword request {id} turn {n}{rare}"
        ))));
        if n == 0 {
            records.push(Record::Item(Item::Reasoning {
                text: "considering the fixture".into(),
                opaque: Some(Opaque::new(
                    "fixture",
                    "fixture-model",
                    serde_json::json!({"token": if opaque_bytes > 0 { "A".repeat(opaque_bytes) } else { "preserve-verbatim".into() }}),
                )),
            }));
        }
        records.push(Record::Item(Item::ToolCall {
            id: format!("call-{n}"),
            name: "bash".into(),
            args: "{\"command\":\"printf fixture\"}".into(),
            opaque: None,
        }));
        records.push(Record::Item(Item::ToolResult {
            id: format!("call-{n}"),
            output: payload.into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: n % 7 == 0,
            presentation: None,
            synthetic: None,
            images: if n == 0 {
                vec![Image {
                    media_type: "image/png".into(),
                    data: "dGVzdA==".into(),
                }]
            } else {
                Vec::new()
            },
        }));
        records.push(Record::Item(Item::assistant(format!(
            "Response {n} — 日本語, styles and opaque state survive."
        ))));
        let usage = Usage {
            input: 100 + n as u64,
            cached_input: 25,
            cache_write: 5,
            output: 40,
            reasoning: 10,
        };
        records.push(Record::Usage(usage));
        if n % 32 == 0 {
            records.push(Record::Auxiliary(AuxiliaryCall {
                purpose: "fixture diagnostic".into(),
                model: "fixture-model".into(),
                system_bytes: 128,
                request: ItemShape::default(),
                elapsed_ms: 12,
                outcome: AuxiliaryOutcome::Completed {
                    response: ItemShape::default(),
                    usage,
                },
            }));
        }
        if compact && (n == turns / 2 || n + 8 == turns) {
            records.push(Record::Compacted {
                items: vec![
                    Item::user(format!("Checkpoint at turn {n}")),
                    Item::assistant("Retained projection"),
                ],
            });
        }
    }
    records
}

pub fn seed(root: &Path, sessions: usize, turns: usize, tool_bytes: usize) -> Result<Manifest> {
    ensure!(
        !root.exists(),
        "refusing to seed an existing directory: {}",
        root.display()
    );
    ensure!(
        sessions > 0 && turns > 0 && tool_bytes > 0,
        "corpus dimensions must be positive"
    );
    let files = Jsonl::new(root)?;
    let start = Instant::now();
    for id in 1..=sessions as i64 {
        files.create(&info(id), &records(id, turns, tool_bytes, false, 0))?;
    }
    let mut cases = Vec::new();
    for (n, (label, turns, bytes, compact, opaque)) in [
        ("small", 12, 1024, false, 0),
        ("large-uncompacted", 2000, 8192, false, 0),
        ("compacted", 2000, 8192, true, 0),
        ("compacted-old-opaque", 2000, 4096, true, 16 * 1024 * 1024),
    ]
    .into_iter()
    .enumerate()
    {
        let id = sessions as i64 + n as i64 + 1;
        let mut meta = info(id);
        meta.project = "/projects/replay".into();
        meta.name = Some(label.into());
        meta.activity = 1_600_000_000;
        meta.created = meta.activity;
        files.create(&meta, &records(id, turns, bytes, compact, opaque))?;
        cases.push(Case {
            id,
            label: label.into(),
        });
    }
    let jsonl_seed_seconds = start.elapsed().as_secs_f64();
    let mut sqlite = Sqlite::open(&root.join("sessions.sqlite"), files.clone(), Mode::Payloads)?;
    let mut indexed = Sqlite::open(&root.join("index.sqlite"), files.clone(), Mode::Offsets)?;
    let mut sqlite_index_seconds = 0.0;
    let mut offset_index_seconds = 0.0;
    // Offline bulk import, NOT the per-append durability benchmark. No page
    // cache, journal, synchronous, or FTS integrity shortcuts are disabled.
    sqlite.connection.execute_batch("BEGIN IMMEDIATE")?;
    indexed.connection.execute_batch("BEGIN IMMEDIATE")?;
    for (n, id) in files.ids()?.into_iter().enumerate() {
        let info = files.info(id)?;
        let bytes = std::fs::metadata(files.path(id))?.len();
        let start = Instant::now();
        let entries = files.scan(id)?;
        sqlite.import(&info, &entries, bytes)?;
        sqlite_index_seconds += start.elapsed().as_secs_f64();
        // Read/decode again so both build-time totals include scanning files.
        let start = Instant::now();
        let entries = files.scan(id)?;
        indexed.import(&info, &entries, bytes)?;
        offset_index_seconds += start.elapsed().as_secs_f64();
        if n % 500 == 499 {
            let start = Instant::now();
            sqlite.connection.execute_batch("COMMIT; BEGIN IMMEDIATE")?;
            sqlite_index_seconds += start.elapsed().as_secs_f64();
            let start = Instant::now();
            indexed
                .connection
                .execute_batch("COMMIT; BEGIN IMMEDIATE")?;
            offset_index_seconds += start.elapsed().as_secs_f64();
        }
    }
    let start = Instant::now();
    sqlite
        .connection
        .execute_batch("COMMIT; ANALYZE; PRAGMA optimize;")?;
    sqlite.checkpoint_wal()?;
    sqlite_index_seconds += start.elapsed().as_secs_f64();
    let start = Instant::now();
    indexed
        .connection
        .execute_batch("COMMIT; ANALYZE; PRAGMA optimize;")?;
    indexed.checkpoint_wal()?;
    offset_index_seconds += start.elapsed().as_secs_f64();
    let manifest = Manifest {
        version: 1,
        sessions,
        turns,
        tool_bytes,
        cases,
        jsonl_seed_seconds,
        sqlite_index_seconds,
        offset_index_seconds,
    };
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(manifest)
}
