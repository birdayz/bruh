//! What an operation writes while it runs, kept so a frontend can show it live.
//!
//! The table gives every operation an [`Output`] and runs its future with it as
//! the current one. A tool that reads a command's output as it comes (`bash`)
//! copies what it reads here through a [`Writer`]; anything else writes
//! nothing. An operation started inside another (a script's nested call) also
//! writes to its parent's, so a script shows what the commands it ran printed.
//!
//! This is display state, not the result: the model still gets the tool's own
//! result, with its own bounds. It is bounded too: the first [`HEAD`] bytes are
//! kept, then a window of the last [`TAIL`]; what falls out between them is
//! counted by offset, so a reader sees where something was left out.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

/// Bytes kept from the start of the output.
pub const HEAD: usize = 128 * 1024;
/// Bytes kept from the end of the output.
pub const TAIL: usize = 384 * 1024;
/// Consecutive writes to one stream are joined into chunks up to this size.
const JOIN: usize = 8 * 1024;

tokio::task_local! {
    static CURRENT: Arc<Output>;
    /// Set while a call runs with secrets substituted in: what it reads is
    /// checked for leaks only once it ends, so none of it may be shown live.
    static WITHHELD: ();
}

/// The current operation's output, unless it is withheld: for code that runs
/// part of an operation on another task (a script's host calls), to carry it
/// along with [`Output::scope`].
pub fn current() -> Option<Arc<Output>> {
    if withheld() {
        return None;
    }
    CURRENT.try_with(Arc::clone).ok()
}

/// The current work's place in live output, to carry onto another task: its
/// operation's output, and whether it is withheld.
#[derive(Clone)]
pub struct Carried {
    output: Option<Arc<Output>>,
    withheld: bool,
}

impl Carried {
    pub fn current() -> Self {
        Self {
            output: CURRENT.try_with(Arc::clone).ok(),
            withheld: withheld(),
        }
    }

    /// Run `fut` where this was taken, as far as live output goes.
    pub fn scope<F>(
        self,
        fut: F,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = F::Output> + Send>>
    where
        F: std::future::Future + Send + 'static,
    {
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = F::Output> + Send>> =
            if self.withheld {
                Box::pin(withhold(fut))
            } else {
                Box::pin(fut)
            };
        match self.output {
            Some(output) => Box::pin(CURRENT.scope(output, fut)),
            None => fut,
        }
    }
}

/// Whether the current work's output is withheld ([`withhold`]).
pub(crate) fn withheld() -> bool {
    WITHHELD.try_with(|_| ()).is_ok()
}

/// Run `fut` with nothing it reads written to any live output, the current
/// operation's or a parent's, including operations it admits.
pub fn withhold<F: std::future::Future>(fut: F) -> impl std::future::Future<Output = F::Output> {
    WITHHELD.scope((), fut)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// A piece of output, in the order it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub stream: Stream,
    /// Where `text` starts in everything written, in UTF-8 bytes.
    pub offset: u64,
    pub text: String,
}

impl Chunk {
    fn end(&self) -> u64 {
        self.offset + self.text.len() as u64
    }
}

/// What [`Output::read`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    /// Kept chunks from the offset asked for, oldest first. A chunk starting
    /// after the previous one ended follows output that was not kept.
    pub chunks: Vec<Chunk>,
    /// Everything written so far, in bytes: where to read from next.
    pub end: u64,
    /// The operation has ended, so `chunks` are the last.
    pub ended: bool,
}

#[derive(Default)]
struct Log {
    head: Vec<Chunk>,
    head_bytes: usize,
    tail: VecDeque<Chunk>,
    tail_bytes: usize,
    end: u64,
    ended: bool,
}

impl Log {
    fn push(&mut self, stream: Stream, text: &str) {
        let mut text = text;
        // Fill the head first, on a char boundary.
        if self.head_bytes < HEAD && self.tail.is_empty() {
            let mut take = text.len().min(HEAD - self.head_bytes);
            while !text.is_char_boundary(take) {
                take -= 1;
            }
            if take > 0 {
                let (now, rest) = text.split_at(take);
                Self::append(&mut self.head, self.end, stream, now);
                self.head_bytes += take;
                self.end += take as u64;
                text = rest;
            }
            if text.is_empty() {
                return;
            }
            // A remainder too short to be a char boundary ends the head.
            self.head_bytes = HEAD;
        }
        Self::append_tail(&mut self.tail, self.end, stream, text);
        self.tail_bytes += text.len();
        self.end += text.len() as u64;
        // Only the excess goes: whole chunks first, then the front of the
        // next, from a char boundary.
        while self.tail_bytes > TAIL {
            let excess = self.tail_bytes - TAIL;
            let front = self
                .tail
                .front_mut()
                .expect("bytes over the bound are in a chunk");
            if front.text.len() <= excess {
                self.tail_bytes -= front.text.len();
                self.tail.pop_front();
                continue;
            }
            let mut cut = excess;
            while !front.text.is_char_boundary(cut) {
                cut += 1;
            }
            front.text.drain(..cut);
            front.offset += cut as u64;
            self.tail_bytes -= cut;
        }
    }

    fn append(chunks: &mut Vec<Chunk>, offset: u64, stream: Stream, text: &str) {
        match chunks.last_mut() {
            Some(last)
                if last.stream == stream
                    && last.end() == offset
                    && last.text.len() + text.len() <= JOIN =>
            {
                last.text.push_str(text)
            }
            _ => chunks.push(Chunk {
                stream,
                offset,
                text: text.to_string(),
            }),
        }
    }

    fn append_tail(chunks: &mut VecDeque<Chunk>, offset: u64, stream: Stream, text: &str) {
        match chunks.back_mut() {
            Some(last)
                if last.stream == stream
                    && last.end() == offset
                    && last.text.len() + text.len() <= JOIN =>
            {
                last.text.push_str(text)
            }
            _ => chunks.push_back(Chunk {
                stream,
                offset,
                text: text.to_string(),
            }),
        }
    }

    fn read(&self, from: u64) -> Read {
        let chunks = self
            .head
            .iter()
            .chain(self.tail.iter())
            .filter(|chunk| chunk.end() > from)
            .map(|chunk| {
                if chunk.offset >= from {
                    return chunk.clone();
                }
                // Resuming inside a chunk: from the first char at or after it.
                let mut at = usize::try_from(from - chunk.offset).unwrap_or(chunk.text.len());
                while !chunk.text.is_char_boundary(at) {
                    at += 1;
                }
                Chunk {
                    stream: chunk.stream,
                    offset: chunk.offset + at as u64,
                    text: chunk.text[at..].to_string(),
                }
            })
            .filter(|chunk| !chunk.text.is_empty())
            .collect();
        Read {
            chunks,
            end: self.end,
            ended: self.ended,
        }
    }
}

/// One operation's output so far.
pub struct Output {
    log: Mutex<Log>,
    /// Where else this is written: the operation this one was started in.
    /// Weak: a child that outlives its parent's entry must not keep its
    /// output alive.
    parent: Option<Weak<Output>>,
    changes: tokio::sync::watch::Sender<()>,
}

impl std::fmt::Debug for Output {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let log = self.log.lock().unwrap();
        f.debug_struct("Output")
            .field("end", &log.end)
            .field("ended", &log.ended)
            .finish_non_exhaustive()
    }
}

impl Output {
    /// A new output, also written to the current operation's if there is one.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::default(),
            parent: current().map(|parent| Arc::downgrade(&parent)),
            changes: tokio::sync::watch::channel(()).0,
        })
    }

    /// What is kept from `from` on (an earlier read's `end`, or 0).
    pub fn read(&self, from: u64) -> Read {
        self.log.lock().unwrap().read(from)
    }

    /// Changes whenever something is written, and when the operation ends.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub(crate) fn push(&self, stream: Stream, text: &str) {
        if text.is_empty() {
            return;
        }
        {
            let mut log = self.log.lock().unwrap();
            if log.ended {
                return;
            }
            log.push(stream, text);
        }
        self.changes.send_replace(());
        if let Some(parent) = self.parent.as_ref().and_then(Weak::upgrade) {
            parent.push(stream, text);
        }
    }

    /// Nothing more will be written.
    pub(crate) fn end(&self) {
        let changed = {
            let mut log = self.log.lock().unwrap();
            !std::mem::replace(&mut log.ended, true)
        };
        if changed {
            self.changes.send_replace(());
        }
    }

    /// Run `fut` with this as the current operation's output.
    pub fn scope<F: std::future::Future>(
        self: &Arc<Self>,
        fut: F,
    ) -> impl std::future::Future<Output = F::Output> + use<F> {
        CURRENT.scope(self.clone(), fut)
    }
}

/// Ends an output when dropped: when its operation finished, or was dropped
/// unfinished.
pub(crate) struct EndOnDrop(pub Arc<Output>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Writes raw bytes of one stream to the current operation's output, decoding
/// UTF-8 across reads. Does nothing outside an operation.
pub(crate) struct Writer {
    output: Option<Arc<Output>>,
    stream: Stream,
    utf8: crate::utf8::Utf8Stream,
    text: String,
}

impl Writer {
    pub(crate) fn current(stream: Stream) -> Self {
        Self {
            output: current(),
            stream,
            utf8: Default::default(),
            text: String::new(),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if let Some(output) = &self.output {
            self.utf8.decode_lossy(bytes, &mut self.text);
            output.push(self.stream, &self.text);
        }
    }

    /// A sequence the last read cut short.
    pub(crate) fn finish(&mut self) {
        if let Some(output) = &self.output {
            self.utf8.finish_lossy(&mut self.text);
            output.push(self.stream, &self.text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(read: &Read) -> String {
        read.chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect()
    }

    #[test]
    fn joins_writes_per_stream_and_resumes_from_an_offset() {
        let output = Output::new();
        output.push(Stream::Stdout, "one ");
        output.push(Stream::Stdout, "two\n");
        output.push(Stream::Stderr, "oops\n");
        output.push(Stream::Stdout, "three\n");
        let all = output.read(0);
        assert_eq!(
            all.chunks
                .iter()
                .map(|c| (c.stream, c.offset, c.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Stream::Stdout, 0, "one two\n"),
                (Stream::Stderr, 8, "oops\n"),
                (Stream::Stdout, 13, "three\n"),
            ]
        );
        assert_eq!(all.end, 19);
        assert!(!all.ended);
        // Inside a chunk, and past the end.
        assert_eq!(text(&output.read(4)), "two\noops\nthree\n");
        assert!(output.read(19).chunks.is_empty());
        output.end();
        assert!(output.read(19).ended);
        // Nothing is written after the end.
        output.push(Stream::Stdout, "late");
        assert_eq!(output.read(0).end, 19);
    }

    #[test]
    fn keeps_the_start_and_the_end_and_says_where_the_middle_was() {
        let output = Output::new();
        let line = "x".repeat(1023) + "\n";
        for _ in 0..1024 {
            output.push(Stream::Stdout, &line);
        }
        let read = output.read(0);
        assert_eq!(read.end, 1024 * 1024);
        let kept: usize = read.chunks.iter().map(|c| c.text.len()).sum();
        // Exactly the bounds: the tail loses only what is over it.
        assert_eq!(kept, HEAD + TAIL);
        assert_eq!(read.chunks[0].offset, 0);
        assert_eq!(read.chunks.last().unwrap().end(), read.end);
        // Exactly one gap, after the head.
        let gaps: Vec<_> = read
            .chunks
            .windows(2)
            .filter(|w| w[1].offset != w[0].end())
            .map(|w| (w[0].end(), w[1].offset))
            .collect();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].0, HEAD as u64);
        // A reader that fell behind into the gap resumes at what is kept.
        let resumed = output.read(HEAD as u64 + 10);
        assert_eq!(resumed.chunks[0].offset, gaps[0].1);
    }

    #[test]
    fn splits_on_char_boundaries() {
        let output = Output::new();
        output.push(Stream::Stdout, &"a".repeat(HEAD - 1));
        output.push(Stream::Stdout, "ééé");
        let read = output.read(0);
        assert_eq!(text(&read), "a".repeat(HEAD - 1) + "ééé");
        // Resuming inside a two-byte char starts at the next one.
        let from = HEAD as u64;
        assert_eq!(text(&output.read(from)), "éé");
    }

    #[tokio::test]
    async fn a_writer_decodes_across_reads_and_reaches_the_parent() {
        let parent = Output::new();
        let child = parent.scope(async { Output::new() }).await;
        let inner = child.clone();
        child
            .scope(async move {
                let mut out = Writer::current(Stream::Stdout);
                let bytes = "héllo".as_bytes();
                out.write(&bytes[..2]);
                out.write(&bytes[2..]);
                out.finish();
                assert_eq!(text(&inner.read(0)), "héllo");
            })
            .await;
        assert_eq!(text(&parent.read(0)), "héllo");
        // Outside an operation, writing is a no-op.
        Writer::current(Stream::Stderr).write(b"lost");
    }

    #[tokio::test]
    async fn withheld_work_writes_nowhere_and_gives_its_operations_no_parent() {
        let parent = Output::new();
        let child = parent
            .scope(withhold(async {
                Writer::current(Stream::Stdout).write(b"secret");
                Output::new()
            }))
            .await;
        child.push(Stream::Stdout, "also secret");
        assert_eq!(parent.read(0).end, 0);
        assert!(parent.scope(async { current().is_some() }).await);
        assert!(parent.scope(withhold(async { current().is_none() })).await);
    }

    #[test]
    fn a_child_does_not_keep_its_parent_alive() {
        let parent = Output::new();
        let child =
            futures_util::FutureExt::now_or_never(parent.scope(async { Output::new() })).unwrap();
        let weak = Arc::downgrade(&parent);
        drop(parent);
        assert!(weak.upgrade().is_none());
        child.push(Stream::Stdout, "after");
        assert_eq!(child.read(0).end, 5);
    }
}
