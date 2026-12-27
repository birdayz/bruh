//! The sole runtime journal codec. Historical formats belong to `migration`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, ensure};
use bruh_core::plugin::PluginRecord;
use bruh_core::session::{AuxiliaryCall, ExecutionTrace, Loaded, Meta, SessionRecord, UsageSample};
use bruh_core::{Item, Usage};
use serde::{Deserialize, Serialize};

mod decode;

pub(crate) const VERSION: u32 = 3;
const HEADER_LIMIT: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    version: u32,
    meta: Meta,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum StoredItem {
    /// Boxed: an `Item` is several times the size of a plugin record.
    Conversation(Box<Item>),
    Plugin {
        #[serde(rename = "type")]
        tag: PluginTag,
        plugin: String,
        version: u32,
        payload: serde_json::Value,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) enum PluginTag {
    #[serde(rename = "plugin")]
    Plugin,
}

impl From<Item> for StoredItem {
    fn from(item: Item) -> Self {
        Self::Conversation(Box::new(item))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Record {
    Item(StoredItem),
    Batch(Vec<Record>),
    Usage(StoredUsage),
    AuxiliaryUsage(StoredUsage),
    Auxiliary(AuxiliaryCall),
    Execution(ExecutionTrace),
    Compacted(Vec<Item>),
    Durable(StoredFact),
}

/// Keep the v3 wire vocabulary readable by pre-copy readers: the boundary
/// is an empty acceptance (a no-op for them) with an optional copy scope.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum StoredFact {
    CopyBoundary(CopyBoundary),
    RequestDiscard(RequestDiscard),
    Fact(bruh_core::durable::Fact),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "fact", rename_all = "snake_case")]
pub(crate) enum CopyBoundary {
    InputAccepted {
        ids: [String; 0],
        copy_scope: CopyScope,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CopyScope {
    Replies,
}

/// Older v3 readers still suppress the exact input as accepted; newer readers
/// additionally keep the rejection obligation without pretending it ran.
#[derive(Serialize, Deserialize)]
#[serde(tag = "fact", rename_all = "snake_case")]
pub(crate) enum RequestDiscard {
    InputAccepted { ids: [String; 1], discard: DiscardedRequest },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DiscardedRequest {
    from: String,
    id: String,
    reason: String,
}

/// A usage record's `data`: the provider's counts, flattened, with the
/// request's client-observed timing beside them (token-accounting.md).
///
/// The timing fields are optional both ways: journals written before they
/// existed load with no timing, and readers that predate them ignore them,
/// because `Usage` does not deny unknown fields.
#[derive(Serialize, Deserialize)]
pub(crate) struct StoredUsage {
    #[serde(flatten)]
    usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ttft_ms: Option<u64>,
    /// One per reasoning item, `null` for one without a time of its own. A
    /// single number was written for a short while before items were timed
    /// apart; it reads as one.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    thinking_ms: Vec<Option<u64>>,
}

fn one_or_many<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Option<u64>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(u64),
        Many(Vec<Option<u64>>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(ms) => vec![Some(ms)],
        OneOrMany::Many(ms) => ms,
    })
}

impl From<UsageSample> for StoredUsage {
    fn from(sample: UsageSample) -> Self {
        let ms = |d: std::time::Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        Self {
            usage: sample.usage,
            elapsed_ms: sample.elapsed.map(ms),
            ttft_ms: sample.ttft.map(ms),
            thinking_ms: sample.thinking.iter().map(|d| d.map(ms)).collect(),
        }
    }
}

impl From<StoredUsage> for UsageSample {
    fn from(stored: StoredUsage) -> Self {
        Self {
            usage: stored.usage,
            elapsed: stored.elapsed_ms.map(std::time::Duration::from_millis),
            ttft: stored.ttft_ms.map(std::time::Duration::from_millis),
            thinking: stored
                .thinking_ms
                .into_iter()
                .map(|ms| ms.map(std::time::Duration::from_millis))
                .collect(),
        }
    }
}

impl From<SessionRecord> for Record {
    fn from(record: SessionRecord) -> Self {
        match record {
            SessionRecord::Item(item) => Self::Item(item.into()),
            SessionRecord::Plugin(p) => Self::Item(StoredItem::Plugin {
                tag: PluginTag::Plugin,
                plugin: p.plugin,
                version: p.version,
                payload: p.payload,
            }),
            SessionRecord::Usage(sample) => Self::Usage(sample.into()),
            SessionRecord::AuxiliaryUsage(sample) => Self::AuxiliaryUsage(sample.into()),
            SessionRecord::Auxiliary(call) => Self::Auxiliary(call),
            SessionRecord::Execution(trace) => Self::Execution(trace),
            SessionRecord::Compacted(items) => Self::Compacted(items),
            SessionRecord::Durable(bruh_core::durable::Fact::CopiedHistory) => {
                Self::Durable(StoredFact::CopyBoundary(CopyBoundary::InputAccepted {
                    ids: [],
                    copy_scope: CopyScope::Replies,
                }))
            }
            SessionRecord::Durable(bruh_core::durable::Fact::RequestDiscarded { input, from, id, reason }) => {
                Self::Durable(StoredFact::RequestDiscard(RequestDiscard::InputAccepted {
                    ids: [input], discard: DiscardedRequest { from, id, reason },
                }))
            }
            SessionRecord::Durable(fact) => Self::Durable(StoredFact::Fact(fact)),
        }
    }
}

impl Record {
    fn flatten(self, out: &mut Vec<SessionRecord>) -> Result<()> {
        let record = match self {
            Self::Item(StoredItem::Conversation(item)) => SessionRecord::Item(*item),
            Self::Item(StoredItem::Plugin {
                plugin,
                version,
                payload,
                ..
            }) => {
                let p = PluginRecord::new(plugin, version, payload);
                p.validate()?;
                SessionRecord::Plugin(p)
            }
            Self::Batch(records) => {
                ensure!(!records.is_empty(), "empty journal batch");
                for record in records {
                    ensure!(!matches!(record, Self::Batch(_)), "nested journal batch");
                    record.flatten(out)?;
                }
                return Ok(());
            }
            Self::Usage(stored) => SessionRecord::Usage(stored.into()),
            Self::AuxiliaryUsage(stored) => SessionRecord::AuxiliaryUsage(stored.into()),
            Self::Auxiliary(call) => SessionRecord::Auxiliary(call),
            Self::Execution(trace) => SessionRecord::Execution(trace),
            Self::Compacted(items) => SessionRecord::Compacted(items),
            Self::Durable(StoredFact::CopyBoundary(_)) => {
                SessionRecord::Durable(bruh_core::durable::Fact::CopiedHistory)
            }
            Self::Durable(StoredFact::RequestDiscard(RequestDiscard::InputAccepted { ids: [input], discard })) => {
                SessionRecord::Durable(bruh_core::durable::Fact::RequestDiscarded {
                    input, from: discard.from, id: discard.id, reason: discard.reason,
                })
            }
            Self::Durable(StoredFact::Fact(fact)) => SessionRecord::Durable(fact),
        };
        out.push(record);
        Ok(())
    }
}

impl Record {
    fn turn_boundary(&self) -> Option<bool> {
        use bruh_core::durable::Fact;
        match self {
            Self::Batch(records) => records.iter().rev().find_map(Self::turn_boundary),
            Self::Durable(StoredFact::Fact(Fact::TurnStarted)) => Some(true),
            Self::Durable(StoredFact::Fact(Fact::TurnEnded(_))) => Some(false),
            _ => None,
        }
    }
}

pub(crate) struct Journal {
    // This is also the leased descriptor: never reopen a writer by pathname.
    pub(crate) file: File,
    pub(crate) opened_during_turn: bool,
    failed: bool,
}

impl Journal {
    pub(crate) fn create(mut file: File, meta: &Meta) -> Result<Self> {
        ensure!(file.metadata()?.len() == 0, "new journal must be empty");
        let header = serde_json::to_vec(&Header {
            format: "bruh-session".into(),
            version: VERSION,
            meta: meta.clone(),
        })?;
        ensure!(
            header.len() + 1 < HEADER_LIMIT,
            "journal header exceeds 1 MiB"
        );
        file.write_all(&header)?;
        file.write_all(b"\n")?;
        Ok(Self {
            file,
            opened_during_turn: false,
            failed: false,
        })
    }

    pub(crate) fn open(file: File) -> Result<(Self, Meta)> {
        let (journal, scan) = Self::reopen(file, |_| Ok(()))?;
        Ok((journal, scan.meta))
    }

    /// [`open`](Self::open) and [`load`] in one pass over the leased file.
    pub(crate) fn open_and_load(file: File) -> Result<(Self, Loaded)> {
        let mut records = Vec::new();
        let (journal, scan) = Self::reopen(file, |record| record.flatten(&mut records))?;
        Ok((journal, loaded(scan.meta, records)))
    }

    fn reopen(mut file: File, mut visit: impl FnMut(Record) -> Result<()>) -> Result<(Self, Scan)> {
        let mut opened_during_turn = false;
        let scan = scan(&file, |record| {
            if let Some(active) = record.turn_boundary() {
                opened_during_turn = active;
            }
            visit(record)
        })?;
        // Only a syntactically incomplete, unterminated final record is torn.
        // A malformed complete record is an error before any file modification.
        if file.metadata()?.len() != scan.valid_end {
            file.set_len(scan.valid_end)?;
        }
        file.seek(SeekFrom::End(0))?;
        if !scan.terminated {
            file.write_all(b"\n")?;
        }
        Ok((
            Self {
                file,
                opened_during_turn,
                failed: false,
            },
            scan,
        ))
    }

    pub(crate) fn append(&mut self, record: &Record) -> Result<()> {
        ensure!(
            !self.failed,
            "journal write previously failed; close and reopen before appending"
        );
        // One write for the whole line, not one for every token the
        // serializer emits.
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.failed = true;
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&line)?;
        self.failed = false;
        Ok(())
    }

    /// Each record on its own line. Only for a journal nothing else reads
    /// until it is complete (a fork's staged copy): it needs no grouped
    /// commit, and separate lines keep its replay parallel where one batch
    /// line would be decoded by a single thread. Encoding is shared out
    /// between threads; the lines are written in record order.
    pub(crate) fn append_each(&mut self, records: &[SessionRecord]) -> Result<()> {
        ensure!(
            !self.failed,
            "journal write previously failed; close and reopen before appending"
        );
        let encoded = encode_lines(records, Decoding::host().threads)?;
        self.failed = true;
        self.file.seek(SeekFrom::End(0))?;
        for lines in &encoded {
            self.file.write_all(lines)?;
        }
        self.failed = false;
        Ok(())
    }

    pub(crate) fn sync(&self) -> Result<()> {
        #[cfg(test)]
        super::reach("journal sync")?;
        Ok(self.file.sync_data()?)
    }
}

fn header_line(reader: &mut impl BufRead) -> Result<(Meta, usize, bool)> {
    let mut bytes = Vec::new();
    reader
        .take(HEADER_LIMIT as u64)
        .read_until(b'\n', &mut bytes)?;
    ensure!(bytes.len() < HEADER_LIMIT, "journal header exceeds 1 MiB");
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).context("invalid journal header")?;
    let version = value.get("version").and_then(|v| v.as_u64());
    ensure!(
        version == Some(VERSION.into()),
        "unsupported journal version {version:?}; run `bruh storage migrate [path ...]` for historical sessions"
    );
    let header: Header =
        serde_json::from_value(value).context("invalid version-3 journal header")?;
    ensure!(
        header.format == "bruh-session",
        "not a bruh session journal"
    );
    Ok((header.meta, bytes.len(), bytes.ends_with(b"\n")))
}

pub(crate) fn header(path: &Path) -> Result<Meta> {
    Ok(header_line(&mut BufReader::new(File::open(path)?))?.0)
}

struct Scan {
    meta: Meta,
    valid_end: u64,
    terminated: bool,
}

/// How a scan reads and decodes records.
struct Decoding {
    /// Bytes per read. Each thread holds this much, besides one record longer.
    block: usize,
    /// Below this many bytes for each, more threads cost more than they save.
    min_share: usize,
    threads: usize,
}

impl Decoding {
    fn host() -> Self {
        Self {
            block: 1 << 20,
            min_share: 1 << 20,
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
        }
    }
}

/// `records` as journal lines, in order, in chunks encoded by up to
/// `threads` threads.
fn encode_lines(records: &[SessionRecord], threads: usize) -> Result<Vec<Vec<u8>>> {
    let encode = |chunk: &[SessionRecord]| -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for record in chunk {
            serde_json::to_writer(&mut out, &Record::from(record.clone()))?;
            out.push(b'\n');
        }
        Ok(out)
    };
    let threads = threads.clamp(1, records.len().max(1));
    if threads < 2 {
        return Ok(vec![encode(records)?]);
    }
    // More chunks than threads, so that one chunk of large records does not
    // hold up the rest.
    let chunks: Vec<&[SessionRecord]> = records
        .chunks(records.len().div_ceil(threads * 4))
        .collect();
    let next = AtomicUsize::new(0);
    let mut encoded: Vec<(usize, Result<Vec<u8>>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some(chunk) = chunks.get(at) else {
                            return done;
                        };
                        done.push((at, encode(chunk)));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("journal encoder panicked"))
            .collect()
    });
    encoded.sort_unstable_by_key(|(at, _)| *at);
    encoded.into_iter().map(|(_, lines)| lines).collect()
}

/// Visit every complete record in order; stop at the first failure in file order.
fn scan(file: &File, visit: impl FnMut(Record) -> Result<()>) -> Result<Scan> {
    scan_with(file, &Decoding::host(), visit)
}

/// Lines are independent: threads each read and decode a share of the file,
/// and the shares are visited here in order, exactly as a line-at-a-time
/// reader would visit them.
fn scan_with(
    file: &File,
    decoding: &Decoding,
    mut visit: impl FnMut(Record) -> Result<()>,
) -> Result<Scan> {
    let mut reader = file;
    reader.seek(SeekFrom::Start(0))?;
    let (meta, size, terminated) = header_line(&mut BufReader::new(reader))?;
    let mut scan = Scan {
        meta,
        valid_end: size as u64,
        terminated,
    };
    let body = scan.valid_end;
    let end = file.metadata()?.len().max(body);
    // More shares than threads, so that one slow share does not hold up the rest.
    let shares = ((end - body) / decoding.min_share.max(1) as u64)
        .clamp(1, decoding.threads.max(1) as u64 * 4) as usize;
    let bound = |share: usize| body + (end - body) * share as u64 / shares as u64;
    let mut visit_share = |share: Share| -> Result<bool> {
        let (start, lines) = share?;
        ensure!(start == scan.valid_end, "journal changed while it was read");
        for (size, terminated, decoded) in lines {
            match decoded {
                Ok(record) => visit(record)?,
                // Nothing follows an unterminated record, so this is the end.
                Err(e) if !terminated && e.is_eof() => return Ok(false),
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("invalid journal record at byte {}", scan.valid_end)
                    });
                }
            }
            scan.valid_end += size as u64;
            scan.terminated = terminated;
        }
        Ok(true)
    };
    let threads = decoding.threads.min(shares);
    if threads < 2 {
        for share in 0..shares {
            if !visit_share(decode_share(
                file,
                body,
                bound(share),
                bound(share + 1),
                end,
                decoding.block,
            ))? {
                break;
            }
        }
        return Ok(scan);
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (sender, decoded) = std::sync::mpsc::channel();
        for _ in 0..threads {
            let (sender, next, stop) = (sender.clone(), &next, &stop);
            scope.spawn(move || {
                loop {
                    let share = next.fetch_add(1, Ordering::Relaxed);
                    if share >= shares || stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let lines = decode_share(
                        file,
                        body,
                        bound(share),
                        bound(share + 1),
                        end,
                        decoding.block,
                    );
                    if sender.send((share, lines)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        // Shares finish in any order; visit each once those before it are done.
        let mut waiting = BTreeMap::new();
        let mut visited = 0;
        let result = (|| -> Result<()> {
            for (share, lines) in decoded {
                waiting.insert(share, lines);
                while let Some(lines) = waiting.remove(&visited) {
                    visited += 1;
                    if !visit_share(lines)? {
                        return Ok(());
                    }
                }
            }
            ensure!(visited == shares, "journal reader stopped early");
            Ok(())
        })();
        stop.store(true, Ordering::Relaxed);
        result
    })?;
    Ok(scan)
}

/// Where a share's first record starts, then its records with their lengths
/// and whether each ended in a newline. Stops after the first failure.
type Share = std::io::Result<(u64, Vec<(usize, bool, serde_json::Result<Record>)>)>;

/// The records that start in `from..to`, the last of them read to its end even
/// past `to`. The file is read only to `end`, as it was when the scan began.
fn decode_share(file: &File, body: u64, from: u64, to: u64, end: u64, block: usize) -> Share {
    let mut bytes = Bytes {
        file,
        end,
        block,
        buffer: Vec::new(),
        head: 0,
        tail: 0,
        offset: from,
    };
    // Pending bytes already known to hold no newline.
    let mut searched = 0;
    // A record that began in an earlier share belongs to that share.
    let mut previous = [0];
    if from > body && read_at(file, &mut previous, from - 1)? == 1 && previous[0] != b'\n' {
        loop {
            if let Some(at) = memchr::memchr(b'\n', &bytes.pending()[searched..]) {
                bytes.consume(searched + at + 1);
                break;
            }
            bytes.consume(bytes.pending().len());
            searched = 0;
            if !bytes.fill()? {
                break;
            }
        }
        searched = 0;
    }
    let start = bytes.offset;
    let mut lines = Vec::new();
    while bytes.offset < to {
        if let Some(at) = memchr::memchr(b'\n', &bytes.pending()[searched..]) {
            let size = searched + at + 1;
            let record = decode::record(&bytes.pending()[..size]);
            let failed = record.is_err();
            lines.push((size, true, record));
            bytes.consume(size);
            searched = 0;
            if failed {
                break;
            }
        } else {
            searched = bytes.pending().len();
            if !bytes.fill()? {
                let rest = bytes.pending();
                if !rest.is_empty() {
                    lines.push((rest.len(), false, decode::record(rest)));
                }
                break;
            }
        }
    }
    Ok((start, lines))
}

/// A file's bytes from `offset`, read `block` at a time into memory that is
/// reused rather than allocated and zeroed again for every read.
struct Bytes<'a> {
    file: &'a File,
    end: u64,
    block: usize,
    buffer: Vec<u8>,
    /// `buffer[head..tail]` is pending, and starts at `offset` in the file.
    head: usize,
    tail: usize,
    offset: u64,
}

impl Bytes<'_> {
    fn pending(&self) -> &[u8] {
        &self.buffer[self.head..self.tail]
    }

    fn consume(&mut self, bytes: usize) {
        self.head += bytes;
        self.offset += bytes as u64;
    }

    /// Read more after what is pending; false at `end` or the end of the file.
    fn fill(&mut self) -> std::io::Result<bool> {
        let at = self.offset + (self.tail - self.head) as u64;
        let wanted = self.block.min(self.end.saturating_sub(at) as usize);
        if wanted == 0 {
            return Ok(false);
        }
        if self.buffer.len() - self.tail < wanted {
            self.buffer.copy_within(self.head..self.tail, 0);
            self.tail -= self.head;
            self.head = 0;
            // Only a record longer than the space so far needs more.
            if self.buffer.len() - self.tail < wanted {
                self.buffer.resize(self.tail + wanted, 0);
            }
        }
        let mut read = 0;
        while read < wanted {
            let into = &mut self.buffer[self.tail + read..self.tail + wanted];
            match read_at(self.file, into, at + read as u64) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.tail += read;
        Ok(read > 0)
    }
}

/// A read at an offset, which leaves the file position to anyone else.
#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, offset)
}

/// Moves the file position, which every later use of a journal sets itself.
#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
}

/// Read-only replay, including for `--no-session --resume`. Never opens SQLite,
/// modifies the file, or invokes a historical decoder.
pub fn load(path: &Path) -> Result<Loaded> {
    load_file(&File::open(path)?)
}

pub(crate) fn load_file(file: &File) -> Result<Loaded> {
    let mut records = Vec::new();
    let scan = scan(file, |record| record.flatten(&mut records))?;
    Ok(loaded(scan.meta, records))
}

fn loaded(meta: Meta, records: Vec<SessionRecord>) -> Loaded {
    // Only the latest compaction and what follows it are current conversation,
    // so nothing older is copied just to be replaced.
    let latest = records
        .iter()
        .rposition(|record| matches!(record, SessionRecord::Compacted(_)));
    let mut items = match latest.map(|at| &records[at]) {
        Some(SessionRecord::Compacted(replacement)) => replacement.clone(),
        _ => Vec::new(),
    };
    let mut usage = Vec::new();
    let mut auxiliary = Vec::new();
    for (at, record) in records.iter().enumerate() {
        match record {
            SessionRecord::Item(item) if latest.is_none_or(|latest| at > latest) => {
                items.push(item.clone())
            }
            SessionRecord::Usage(sample) | SessionRecord::AuxiliaryUsage(sample) => {
                usage.push(sample.usage)
            }
            SessionRecord::Auxiliary(call) => auxiliary.push(call.clone()),
            _ => {}
        }
    }
    Loaded {
        meta,
        records,
        items,
        usage,
        auxiliary,
    }
}

#[cfg(test)]
mod tests;
