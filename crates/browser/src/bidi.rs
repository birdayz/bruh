//! WebDriver BiDi: commands, their responses, and the events that arrive in
//! between.
//!
//! One actor owns the socket. Everything else asks it for things over a
//! channel, which is what makes the session outlive any single tool call:
//! `run` returning, or being dropped by Escape, does not touch the actor.
//!
//! **The host drains the socket.** The read half is pumped by its own task
//! that never stops, rather than only while a command is outstanding. The
//! browser sends console entries and navigation events whenever it likes, and
//! a peer that only reads while it is waiting for a reply eventually fills the
//! kernel buffer and blocks the browser. That asymmetry is the design, not a
//! workaround: see RFC 0003.

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Long enough for a slow page, short enough that a wedged browser does not
/// hold a turn open until the user gives up on it.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// A BiDi protocol error returned by the browser itself (the transport is
/// intact and the session remains alive).
#[derive(Debug)]
pub(crate) struct ProtocolError(pub String);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

/// What the browser is asked to tell us about, unprompted.
///
/// Each one exists because not knowing wedges or misleads the session:
/// a tab appearing that the model cannot see, and a modal dialog that blocks
/// every command until something answers it. Console output is not among them:
/// see [`CONSOLE_EVENT`].
const EVENTS: [&str; 7] = [
    "browsingContext.contextCreated",
    "browsingContext.contextDestroyed",
    "browsingContext.userPromptOpened",
    "browsingContext.navigationStarted",
    "network.beforeRequestSent",
    "network.responseCompleted",
    "network.fetchError",
];

/// A page's console output, subscribed to only once the console is first read.
///
/// While anyone subscribes, Firefox serializes every value a page logs with its
/// X-ray wrappers waived, so the page's own getters and `toString` run. That is
/// exactly what a devtools-open probe watches for: log an object whose getter
/// counts, and a nonzero count means something is reading the console.
pub(crate) const CONSOLE_EVENT: &str = "log.entryAdded";

/// How many console entries to keep. Enough to explain a failure, bounded so a
/// page in a logging loop cannot grow the process.
const CONSOLE_KEEP: usize = 200;

/// One console line, capped. A page can log a megabyte in one call.
const CONSOLE_LINE_MAX: usize = 400;

/// The write half of a full-duplex text transport.
#[async_trait::async_trait]
pub trait Sink: Send + 'static {
    async fn send(&mut self, text: String) -> Result<()>;
}

/// The read half. `None` means the peer is gone.
///
/// Pumped by a task of its own, so an implementation does not have to be
/// cancel-safe — nothing ever drops a half-finished `recv`.
#[async_trait::async_trait]
pub trait Source: Send + 'static {
    async fn recv(&mut self) -> Result<Option<Inbound>>;
}

/// One message off the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Text(String),
    /// Too large to hold, so read through and dropped. `head` is its first
    /// bytes: enough to tell a reply from an event, and which.
    Oversized {
        bytes: u64,
        head: String,
    },
}

enum Req {
    Call {
        method: String,
        params: Value,
        reply: oneshot::Sender<Result<Value>>,
    },
    /// Take this tab's buffered output, leaving other tabs' entries alone.
    Console {
        context: String,
        reply: oneshot::Sender<Vec<String>>,
    },
    /// Tabs that appeared, and tabs that went away.
    Tabs {
        reply: oneshot::Sender<Vec<TabChange>>,
    },
}

/// A tab that opened or closed while the model was not looking.
///
/// A click can open a tab — a login, a `target="_blank"`, a `window.open` — and
/// nothing about the screenshot that follows says so. The tool reports it in
/// words, because a model that does not know a tab opened will keep driving the
/// one underneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabChange {
    Opened { context: String, url: String },
    Closed { context: String },
}

/// How many tapped events an observer may fall behind before it misses some.
const TAP_BACKLOG: usize = 256;

/// Whether an event is one observers outside the actor can subscribe to: what
/// the live viewer needs to follow tabs, navigation and the page recorder.
fn tapped(method: &str) -> bool {
    method.starts_with("browsingContext.")
        || method == "script.message"
        || method == "log.entryAdded"
        || method == "network.fetchError"
}

/// A handle on the actor. Cloning it does not clone the session.
#[derive(Clone)]
pub struct Client {
    tx: mpsc::Sender<Req>,
    /// Why the actor stopped, set before it does. Whoever finds the session
    /// closed can then say why, not only that.
    ended: Arc<OnceLock<String>>,
    activity: Arc<std::sync::Mutex<crate::network::Activity>>,
    /// Weak, so the read loop holds the only sender: a subscriber's stream
    /// ends with the socket, whoever still holds a `Client`.
    tap: tokio::sync::broadcast::WeakSender<Arc<Value>>,
    /// Whether this session has subscribed to [`CONSOLE_EVENT`].
    console_on: Arc<tokio::sync::Mutex<bool>>,
}

impl Client {
    /// Start the actor over a transport. It stops when the last `Client` is
    /// dropped or the peer hangs up.
    pub fn spawn(sink: impl Sink, source: impl Source) -> Client {
        // Inbound messages get their own task so the actor selects over two
        // channels, both cancel-safe. Selecting directly on `Source::recv`
        // would drop a partially-read frame every time a command arrived first.
        let (in_tx, in_rx) = mpsc::channel::<Result<Inbound>>(64);
        let activity = Arc::new(std::sync::Mutex::new(crate::network::Activity::default()));
        let (tap, _) = tokio::sync::broadcast::channel(TAP_BACKLOG);
        let weak_tap = tap.downgrade();
        tokio::spawn(read_loop(source, in_tx, activity.clone(), tap));

        let (tx, rx) = mpsc::channel::<Req>(64);
        let ended = Arc::new(OnceLock::new());
        tokio::spawn(actor(sink, rx, in_rx, ended.clone()));
        Client {
            tx,
            ended,
            activity,
            tap: weak_tap,
            console_on: Arc::new(tokio::sync::Mutex::new(false)),
        }
    }

    /// Events as they arrive — tabs, navigation, page recorder messages,
    /// console and fetch errors — whole and in order. `None` once the
    /// connection is gone. A subscriber that falls behind misses events rather
    /// than slowing the session down.
    pub fn events(&self) -> Option<tokio::sync::broadcast::Receiver<Arc<Value>>> {
        self.tap.upgrade().map(|tap| tap.subscribe())
    }

    pub(crate) fn data_requests_busy(&self, context: &str, quiet: Duration) -> bool {
        self.activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .busy(context, quiet)
    }

    /// Why the actor stopped, once it has.
    pub fn ended(&self) -> Option<String> {
        self.ended.get().cloned()
    }

    /// Whether the actor has stopped — a closed window, a crashed browser, a
    /// socket that failed. Exact rather than inferred from an error message:
    /// the actor holds the receiving end, so this goes true when it exits.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_within(method, params, DEFAULT_TIMEOUT).await
    }

    /// Send a command and wait for its reply.
    ///
    /// A timeout abandons the reply rather than the session: the actor drops an
    /// answer nobody is waiting for, which is recoverable, where tearing down
    /// the browser would lose the page the user was looking at.
    pub async fn call_within(
        &self,
        method: &str,
        params: Value,
        within: Duration,
    ) -> Result<Value> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Req::Call {
                method: method.to_string(),
                params,
                reply,
            })
            .await
            .map_err(|_| anyhow!("the browser session is gone"))?;

        match tokio::time::timeout(within, wait).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("the browser session ended while `{method}` was in flight"),
            Err(_) => bail!(
                "`{method}` did not answer within {}s",
                within.as_secs_f32().round()
            ),
        }
    }

    /// Start recording console output unless it already is. True when this
    /// call started it, so output from before it was never seen.
    pub async fn record_console(&self) -> Result<bool> {
        let mut on = self.console_on.lock().await;
        if *on {
            return Ok(false);
        }
        self.call("session.subscribe", json!({ "events": [CONSOLE_EVENT] }))
            .await?;
        *on = true;
        Ok(true)
    }

    /// This tab's output, including descendant frames, since its last read.
    /// Transport diagnostics are global and delivered once to the next reader.
    pub async fn console(&self, context: &str) -> Result<Vec<String>> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Req::Console {
                context: context.to_string(),
                reply,
            })
            .await
            .map_err(|_| anyhow!("the browser session is gone"))?;
        wait.await
            .map_err(|_| anyhow!("the browser session is gone"))
    }

    /// Tabs that opened or closed since the last call.
    pub async fn tabs(&self) -> Result<Vec<TabChange>> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(Req::Tabs { reply })
            .await
            .map_err(|_| anyhow!("the browser session is gone"))?;
        wait.await
            .map_err(|_| anyhow!("the browser session is gone"))
    }
}

async fn read_loop(
    mut source: impl Source,
    out: mpsc::Sender<Result<Inbound>>,
    activity: Arc<std::sync::Mutex<crate::network::Activity>>,
    tap: tokio::sync::broadcast::Sender<Arc<Value>>,
) {
    loop {
        match source.recv().await {
            Ok(Some(msg)) => {
                // Read only the event header before allocating event parameters;
                // large screenshot/script replies need no second parsed copy.
                #[derive(serde::Deserialize)]
                struct Header {
                    method: Option<String>,
                }
                if let Inbound::Text(text) = &msg
                    && let Ok(header) = serde_json::from_str::<Header>(text)
                    && let Some(method) = header.method.as_deref()
                {
                    let observe =
                        method.starts_with("network.") || method.starts_with("browsingContext.");
                    let tap_it = tapped(method) && tap.receiver_count() > 0;
                    if (observe || tap_it)
                        && let Ok(event) = serde_json::from_str::<Value>(text)
                    {
                        if observe {
                            activity
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .observe(&event);
                        }
                        if tap_it {
                            let _ = tap.send(Arc::new(event));
                        }
                    }
                }
                if out.send(Ok(msg)).await.is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                let _ = out.send(Err(e)).await;
                return;
            }
        }
    }
}

async fn actor(
    mut sink: impl Sink,
    mut rx: mpsc::Receiver<Req>,
    mut inbox: mpsc::Receiver<Result<Inbound>>,
    why: Arc<OnceLock<String>>,
) {
    let mut next_id: u64 = 1;
    let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
    let mut console = ConsoleBuffer::default();
    let mut tabs: Vec<TabChange> = Vec::new();
    // Why everyone still waiting is about to be disappointed.
    let ended: String;

    loop {
        tokio::select! {
            req = rx.recv() => match req {
                // Every handle dropped: the tool is gone, so is the reason to
                // hold the socket.
                None => { ended = "the browser session was closed".into(); break }
                Some(Req::Console { context, reply }) => {
                    let _ = reply.send(console.drain(&context));
                }
                Some(Req::Tabs { reply }) => {
                    let _ = reply.send(std::mem::take(&mut tabs));
                }
                Some(Req::Call { method, params, reply }) => {
                    // A timed-out call leaves an entry nobody will ever claim.
                    // Sweeping here rather than on a timer keeps the map the
                    // size of the work actually outstanding.
                    sweep(&mut pending);
                    let id = next_id;
                    next_id += 1;
                    let frame = json!({ "id": id, "method": method, "params": params });
                    if let Err(e) = sink.send(frame.to_string()).await {
                        let _ = reply.send(Err(e.context("sending a browser command")));
                        continue;
                    }
                    pending.insert(id, reply);
                }
            },
            msg = inbox.recv() => match msg {
                None => { ended = "the browser closed the connection".into(); break }
                Some(Err(e)) => { ended = format!("the browser connection failed: {e}"); break }
                Some(Ok(Inbound::Oversized { bytes, head })) => {
                    oversized(bytes, &head, &mut pending, &mut console);
                }
                Some(Ok(Inbound::Text(text))) => {
                    // An event can demand a command of its own — a dialog has
                    // to be answered by *someone*, and the caller is blocked
                    // behind it. The actor sends it, because the actor is what
                    // is awake when nothing else is.
                    if let Some((method, params)) =
                        dispatch(&text, &mut pending, &mut console, &mut tabs)
                    {
                        let id = next_id;
                        next_id += 1;
                        let frame = json!({ "id": id, "method": method, "params": params });
                        // Nobody waits for the answer: `dispatch` ignores a
                        // reply whose id is not in `pending`, which this is not.
                        if sink.send(frame.to_string()).await.is_err() {
                            ended = "the browser connection failed".into();
                            break;
                        }
                    }
                }
            },
        }
    }

    // Before `rx` drops: `is_closed` going true must find the reason set.
    let _ = why.set(ended.clone());

    // Never leave a caller waiting on a socket that has stopped. Failure is
    // data all the way up: the model is told the browser died and can start
    // another one.
    for (_, reply) in pending.drain() {
        let _ = reply.send(Err(anyhow!("{ended}")));
    }
}

/// Drop the callers who have stopped listening.
///
/// `call_within` abandons its reply on a timeout; the entry it registered would
/// otherwise sit in the map for the life of the session, holding a `oneshot`
/// sender and growing by one every time a command times out.
fn sweep(pending: &mut HashMap<u64, oneshot::Sender<Result<Value>>>) {
    pending.retain(|_, reply| !reply.is_closed());
}

/// Route one inbound message: an answer, an error, or something nobody asked
/// for.
/// Route one inbound message, and say whether it demands a command in reply.
fn dispatch(
    text: &str,
    pending: &mut HashMap<u64, oneshot::Sender<Result<Value>>>,
    console: &mut ConsoleBuffer,
    tabs: &mut Vec<TabChange>,
) -> Option<(&'static str, Value)> {
    let Ok(msg) = serde_json::from_str::<Value>(text) else {
        // Unparseable JSON on a socket we are not the only user of is not worth
        // ending a session over.
        return None;
    };

    match msg.get("type").and_then(Value::as_str) {
        Some("success") => {
            let id = msg.get("id").and_then(Value::as_u64)?;
            // A `None` here is a command that timed out: its caller stopped
            // waiting, and the answer is dropped rather than reported.
            if let Some(reply) = pending.remove(&id) {
                let _ = reply.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
            }
            None
        }
        Some("error") => {
            let id = msg.get("id").and_then(Value::as_u64)?;
            if let Some(reply) = pending.remove(&id) {
                let _ = reply.send(Err(anyhow::Error::new(ProtocolError(error_text(&msg)))));
            }
            None
        }
        Some("event") => note_event(&msg, console, tabs),
        _ => None,
    }
}

/// A message too large to hold, already read through and dropped.
///
/// What it was decides who hears about it. A reply fails the command that
/// asked for it, rather than leaving it to time out as if the browser had hung.
/// An event — in practice a page that logged hundreds of megabytes in one call
/// — becomes a console line, because the page did say something.
fn oversized(
    bytes: u64,
    head: &str,
    pending: &mut HashMap<u64, oneshot::Sender<Result<Value>>>,
    console: &mut ConsoleBuffer,
) {
    let size = format!("{} MB", (bytes.saturating_add(500_000) / 1_000_000).max(1));
    let kind = top_level(head, "type");
    if matches!(kind.as_deref(), Some("success" | "error")) {
        if let Some(id) = top_level(head, "id").and_then(|id| id.parse::<u64>().ok())
            && let Some(reply) = pending.remove(&id)
        {
            let _ = reply.send(Err(anyhow!(
                "the browser's answer was {size}, more than this client holds"
            )));
        }
        return;
    }
    let line = match top_level(head, "method").as_deref() {
        Some("log.entryAdded") => format!("[dropped] a {size} console entry, too large to keep"),
        Some(method) => format!("[dropped] a {size} {method} event, too large to keep"),
        None => format!("[dropped] a {size} message from the browser, too large to keep"),
    };
    // The truncated prefix may not contain a source context. This is a
    // transport diagnostic, not page output: deliver it once, globally.
    console.push(None, line);
}

/// A top-level field of a JSON object that was cut short, as its raw text —
/// unquoted if it is a string. Nested objects are stepped over, so the `id` of
/// a reply is never confused with an `id` somewhere inside its result.
fn top_level(head: &str, key: &str) -> Option<String> {
    let b = head.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let start = i + 1;
                let mut end = start;
                while end < b.len() && b[end] != b'"' {
                    end += if b[end] == b'\\' { 2 } else { 1 };
                }
                // A string the head cut off: nothing after it is readable.
                if end >= b.len() {
                    return None;
                }
                let s = head.get(start..end)?;
                i = end + 1;
                if depth == 1 && s == key && b.get(i) == Some(&b':') {
                    let value = &head[i + 1..];
                    return match value.strip_prefix('"') {
                        Some(quoted) => quoted.find('"').map(|e| quoted[..e].to_string()),
                        None => value
                            .find([',', '}'])
                            .map(|e| value[..e].trim().to_string()),
                    };
                }
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    None
}

/// A BiDi error, as one line the model can act on.
fn error_text(msg: &Value) -> String {
    let kind = msg
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    match msg.get("message").and_then(Value::as_str) {
        Some(m) if !m.is_empty() => format!("{kind}: {m}"),
        _ => kind.to_string(),
    }
}

fn note_event(
    msg: &Value,
    console: &mut ConsoleBuffer,
    tabs: &mut Vec<TabChange>,
) -> Option<(&'static str, Value)> {
    let params = &msg["params"];
    match msg.get("method").and_then(Value::as_str)? {
        "log.entryAdded" => {}
        "browsingContext.contextCreated" => {
            console.note_context(params, false);
            // Nested frames are contexts too, and are not tabs. Only a
            // top-level one is something the model could switch to.
            if params.get("parent").is_none_or(Value::is_null) {
                tabs.push(TabChange::Opened {
                    context: params["context"].as_str().unwrap_or_default().to_string(),
                    url: params["url"].as_str().unwrap_or_default().to_string(),
                });
            }
            return None;
        }
        "browsingContext.contextDestroyed" => {
            console.note_context(params, true);
            if params.get("parent").is_none_or(Value::is_null) {
                tabs.push(TabChange::Closed {
                    context: params["context"].as_str().unwrap_or_default().to_string(),
                });
            }
            return None;
        }
        // A modal dialog blocks every command in the browser until something
        // answers it, and it is browser chrome — no click can reach it. So it
        // is accepted here, immediately, and recorded as page output: the model
        // sees what it said, and the session never wedges behind it.
        "browsingContext.userPromptOpened" => {
            let kind = params["type"].as_str().unwrap_or("dialog");
            let said = params["message"].as_str().unwrap_or("");
            let context = params["context"].as_str().unwrap_or_default();
            if !context.is_empty() {
                console.push(Some(context), cap(format!("[{kind}] {said} (accepted)")));
            }
            return Some((
                "browsingContext.handleUserPrompt",
                json!({ "context": context, "accept": true }),
            ));
        }
        _ => return None,
    }
    let level = params.get("level").and_then(Value::as_str).unwrap_or("log");
    let text = match params.get("text").and_then(Value::as_str) {
        Some(text) if !text.is_empty() => text.to_string(),
        // `console.error({a: 1})` can arrive with no formatted text at all.
        // Reporting an empty line would lose the entry that was logged.
        _ => arguments(params),
    };
    // A missing source is not permission to show another tab's output.
    if let Some(context) = params["source"]["context"].as_str() {
        console.push(Some(context), cap(format!("[{level}] {text}")));
    }
    None
}

/// One line, bounded. A page can log a megabyte in one call.
fn cap(mut line: String) -> String {
    if line.len() > CONSOLE_LINE_MAX {
        // Not mid-character: the line is going in front of a model, and a
        // truncated UTF-8 sequence would not survive being serialized.
        let mut at = CONSOLE_LINE_MAX;
        while at > 0 && !line.is_char_boundary(at) {
            at -= 1;
        }
        line.truncate(at);
        line.push('…');
    }
    line
}

/// Buffered output retains its originating context until it is drained. A
/// closed frame's ancestry must survive while its output is still buffered.
#[derive(Debug, Default)]
struct ConsoleBuffer {
    entries: VecDeque<ConsoleEntry>,
    contexts: HashMap<String, ConsoleContext>,
}

#[derive(Debug)]
struct ConsoleEntry {
    /// `None` is reserved for client diagnostics, never unknown-source logs.
    context: Option<String>,
    line: String,
}

#[derive(Debug)]
struct ConsoleContext {
    parent: Option<String>,
    destroyed: bool,
}

impl ConsoleBuffer {
    fn push(&mut self, context: Option<&str>, line: String) {
        self.entries.push_back(ConsoleEntry {
            context: context.map(str::to_string),
            line,
        });
        // Keep the newest, even if another tab has not been read yet.
        while self.entries.len() > CONSOLE_KEEP {
            self.entries.pop_front();
        }
        self.prune();
    }

    fn note_context(&mut self, params: &Value, destroyed: bool) {
        self.note_context_tree(params, destroyed, None);
        if destroyed {
            if let Some(context) = params["context"].as_str() {
                // Closing a tab also closes its descendants, even if the peer
                // does not emit a separate destruction event for each frame.
                let closed: Vec<_> = self
                    .contexts
                    .keys()
                    .filter(|child| self.belongs_to(child, context))
                    .cloned()
                    .collect();
                for child in closed {
                    self.contexts.get_mut(&child).unwrap().destroyed = true;
                }
            }
            self.prune();
        }
    }

    fn note_context_tree(&mut self, params: &Value, destroyed: bool, parent: Option<&str>) {
        if let Some(context) = params["context"].as_str() {
            // Destruction can omit the parent. Do not overwrite ancestry we
            // already learned from creation with an apparent top-level context.
            let parent = params["parent"].as_str().or(parent).map(str::to_string);
            self.contexts
                .entry(context.to_string())
                .and_modify(|info| {
                    if !destroyed || parent.is_some() {
                        info.parent = parent.clone();
                    }
                    info.destroyed = destroyed;
                })
                .or_insert(ConsoleContext { parent, destroyed });
            if let Some(children) = params["children"].as_array() {
                for child in children {
                    self.note_context_tree(child, destroyed, Some(context));
                }
            }
        }
    }

    fn belongs_to(&self, origin: &str, tab: &str) -> bool {
        let mut context = origin;
        // Protocol data should be acyclic; bound traversal even for bad data.
        for _ in 0..=self.contexts.len() {
            if context == tab {
                return true;
            }
            match self
                .contexts
                .get(context)
                .and_then(|info| info.parent.as_deref())
            {
                Some(parent) => context = parent,
                None => return false,
            }
        }
        false
    }

    fn drain(&mut self, tab: &str) -> Vec<String> {
        let mut output = Vec::new();
        let entries = std::mem::take(&mut self.entries);
        for entry in entries {
            if entry
                .context
                .as_deref()
                .is_none_or(|context| self.belongs_to(context, tab))
            {
                output.push(entry.line);
            } else {
                self.entries.push_back(entry);
            }
        }
        self.prune();
        output
    }

    fn prune(&mut self) {
        // Live contexts are bounded by the browser's live tree. Closed ones
        // are retained only while buffered output or a live descendant needs
        // their ancestry, so repeated iframe creation cannot grow tombstones.
        let mut needed = std::collections::HashSet::new();
        let roots = self
            .entries
            .iter()
            .filter_map(|entry| entry.context.as_deref())
            .chain(
                self.contexts
                    .iter()
                    .filter(|(_, info)| !info.destroyed)
                    .map(|(context, _)| context.as_str()),
            );
        for mut context in roots {
            while needed.insert(context.to_string()) {
                match self
                    .contexts
                    .get(context)
                    .and_then(|info| info.parent.as_deref())
                {
                    Some(parent) => context = parent,
                    None => break,
                }
            }
        }
        self.contexts.retain(|context, _| needed.contains(context));
    }
}

/// The logged arguments, when the browser formatted no message for them.
fn arguments(params: &Value) -> String {
    let Some(args) = params.get("args").and_then(Value::as_array) else {
        return String::new();
    };
    let rendered: Vec<String> = args
        .iter()
        .map(|a| match a.get("value") {
            Some(v) => v.to_string(),
            // A remote object has no value to send, only a type.
            None => a
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
        })
        .collect();
    rendered.join(" ")
}

/// A live BiDi session on one top-level browsing context.
pub struct Session {
    pub client: Client,
    /// The tab everything acts on.
    pub context: String,
    /// The observed content viewport dimensions after resizing / pinning.
    pub viewport: (u32, u32),
}

impl Session {
    /// Bind to a different tab on the same browser, so its viewport can be
    /// pinned the way the first one's was.
    pub fn on(client: Client, context: String) -> Session {
        Session {
            client,
            context,
            viewport: (0, 0),
        }
    }
}

impl Session {
    /// Handshake, subscribe, find the tab, and pin the viewport.
    pub async fn start(
        sink: impl Sink,
        source: impl Source,
        viewport: (u32, u32),
        accept_insecure_certs: bool,
    ) -> Result<Session> {
        let client = Client::spawn(sink, source);

        client
            .call(
                "session.new",
                json!({ "capabilities": { "acceptInsecureCerts": accept_insecure_certs } }),
            )
            .await
            .map_err(|e| anyhow!("BiDi handshake failed: {e}"))?;

        // Subscribed before anything navigates, so the first page's errors are
        // not the ones that get missed.
        client
            .call("session.subscribe", json!({ "events": EVENTS }))
            .await?;

        let tree = client.call("browsingContext.getTree", json!({})).await?;
        let first = tree["contexts"]
            .get(0)
            .ok_or_else(|| anyhow!("the browser reported no open tab"))?;
        let mut context = first["context"]
            .as_str()
            .ok_or_else(|| anyhow!("the browser reported no open tab"))?
            .to_string();

        // Firefox's initial startup `about:blank` tab leaves chrome focus in the
        // address bar (making `document.hasFocus()` false on initial and later
        // navigations) and commits `about:blank` as history entry 1. Replacing
        // a sole initial `about:blank` tab with a fresh BiDi tab focuses the
        // content browser natively and starts with `history.length === 1`.
        if tree["contexts"].as_array().is_some_and(|c| c.len() == 1)
            && first["url"].as_str() == Some("about:blank")
            && let Ok(created) = client
                .call("browsingContext.create", json!({ "type": "tab" }))
                .await
            && let Some(fresh) = created["context"].as_str()
            && !fresh.is_empty()
            && fresh != context
        {
            let _ = client
                .call("browsingContext.close", json!({ "context": context }))
                .await;
            context = fresh.to_string();
        }

        let mut session = Session {
            client,
            context,
            viewport,
        };
        session.viewport = session.set_viewport(viewport).await?;
        Ok(session)
    }

    /// Pin `devicePixelRatio` to 1 without viewport emulation for this tab.
    pub async fn pin_dpr(&self) -> Result<()> {
        self.client
            .call(
                "browsingContext.setViewport",
                json!({
                    "context": self.context,
                    "viewport": Value::Null,
                    "devicePixelRatio": 1.0,
                }),
            )
            .await
            .map(|_| ())
    }

    /// Pin `devicePixelRatio` to 1 without viewport emulation, and resize the
    /// actual client window so `outer = inner + browser chrome`.
    ///
    /// Returns the observed `(innerWidth, innerHeight)` after resizing (which
    /// may differ from the requested size if a tiling window manager or minimum
    /// window size constrains the window).
    pub async fn set_viewport(&self, (width, height): (u32, u32)) -> Result<(u32, u32)> {
        self.pin_dpr().await?;

        let Some((dw, dh, iw, ih)) = self.window_metrics().await else {
            return Ok((width, height));
        };
        if iw == width && ih == height {
            return Ok((iw, ih));
        }

        let Some(client_window) = self.client_window().await else {
            return Ok((iw, ih));
        };

        let target_w = width.saturating_add(dw);
        let target_h = height.saturating_add(dh);
        if self
            .client
            .call(
                "browser.setClientWindowState",
                json!({
                    "clientWindow": client_window,
                    "state": "normal",
                    "width": target_w,
                    "height": target_h,
                }),
            )
            .await
            .is_err()
        {
            return Ok((iw, ih));
        }

        let Some((dw2, dh2, iw2, ih2)) = self.window_metrics().await else {
            return Ok((width, height));
        };
        if (iw2 != width || ih2 != height) && (dw2 != dw || dh2 != dh) {
            // Chrome delta can shift slightly when a narrow width wraps toolbar
            // items or leaves startup layout; do one corrective resize.
            let _ = self
                .client
                .call(
                    "browser.setClientWindowState",
                    json!({
                        "clientWindow": client_window,
                        "state": "normal",
                        "width": width.saturating_add(dw2),
                        "height": height.saturating_add(dh2),
                    }),
                )
                .await;
            if let Some((_, _, iw3, ih3)) = self.window_metrics().await {
                return Ok((iw3, ih3));
            }
        }
        Ok((iw2, ih2))
    }

    async fn window_metrics(&self) -> Option<(u32, u32, u32, u32)> {
        let Ok(res) = self
            .client
            .call(
                "script.evaluate",
                json!({
                    "expression": "[Math.max(0, outerWidth - innerWidth), Math.max(0, outerHeight - innerHeight), innerWidth, innerHeight]",
                    "target": { "context": self.context, "sandbox": crate::TOOL_SANDBOX },
                    "awaitPromise": false,
                    "serializationOptions": { "maxDomDepth": 0, "maxObjectDepth": 2 },
                }),
            )
            .await
        else {
            return None;
        };
        let items = res["result"]["value"].as_array()?;
        let n = |idx: usize| {
            items
                .get(idx)?
                .get("value")?
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
        };
        Some((n(0)?, n(1)?, n(2)?, n(3)?))
    }

    async fn client_window(&self) -> Option<String> {
        if let Ok(tree) = self
            .client
            .call(
                "browsingContext.getTree",
                json!({ "root": self.context, "maxDepth": 0 }),
            )
            .await
            && let Some(cw) = tree["contexts"]
                .get(0)
                .and_then(|c| c["clientWindow"].as_str())
                .filter(|s| !s.is_empty())
        {
            return Some(cw.to_string());
        }
        let res = self
            .client
            .call("browser.getClientWindows", json!({}))
            .await
            .ok()?;
        let windows = res["clientWindows"].as_array()?;
        windows
            .iter()
            .find(|w| w["active"].as_bool() == Some(true))
            .or_else(|| windows.first())
            .and_then(|w| w["clientWindow"].as_str())
            .map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A transport backed by channels: what the fake browser said, and what it
    /// heard. No socket, no browser, no network.
    struct Chan(mpsc::Sender<String>);
    struct Feed(mpsc::Receiver<String>);

    #[async_trait::async_trait]
    impl Sink for Chan {
        async fn send(&mut self, text: String) -> Result<()> {
            self.0
                .send(text)
                .await
                .map_err(|_| anyhow!("fake peer is gone"))
        }
    }

    #[async_trait::async_trait]
    impl Source for Feed {
        async fn recv(&mut self) -> Result<Option<Inbound>> {
            Ok(self.0.recv().await.map(Inbound::Text))
        }
    }

    /// A scripted BiDi peer. Answers every command by method name, records what
    /// it was asked, and can push an event nobody requested.
    struct Peer {
        to_client: mpsc::Sender<String>,
        seen: Arc<Mutex<Vec<Value>>>,
        serving: tokio::task::JoinHandle<()>,
    }

    impl Peer {
        /// Returns the halves a `Client` needs, plus the peer.
        fn new() -> (Chan, Feed, Peer) {
            let (from_client_tx, mut from_client_rx) = mpsc::channel::<String>(64);
            let (to_client_tx, to_client_rx) = mpsc::channel::<String>(64);
            let seen = Arc::new(Mutex::new(Vec::new()));

            let answers = to_client_tx.clone();
            let recorded = seen.clone();
            let serving = tokio::spawn(async move {
                while let Some(text) = from_client_rx.recv().await {
                    let cmd: Value = serde_json::from_str(&text).expect("client sent valid JSON");
                    recorded.lock().unwrap().push(cmd.clone());
                    let id = cmd["id"].as_u64().unwrap();
                    let result = match cmd["method"].as_str().unwrap() {
                        "session.new" => json!({ "sessionId": "s1" }),
                        "browsingContext.getTree" => {
                            json!({ "contexts": [{ "context": "tab-1", "url": "about:blank" }] })
                        }
                        "script.evaluate" => json!({
                            "type": "success",
                            "result": { "type": "string", "value": "hello" }
                        }),
                        // Answers, but not soon enough for its caller.
                        "slow" => {
                            let answers = answers.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                let late = json!({
                                    "type": "success", "id": id,
                                    "result": { "from": "slow" },
                                });
                                let _ = answers.send(late.to_string()).await;
                            });
                            continue;
                        }
                        "boom" => {
                            let err = json!({
                                "type": "error", "id": id,
                                "error": "no such element", "message": "nothing there",
                            });
                            let _ = answers.send(err.to_string()).await;
                            continue;
                        }
                        _ => json!({}),
                    };
                    let ok = json!({ "type": "success", "id": id, "result": result });
                    let _ = answers.send(ok.to_string()).await;
                }
            });

            (
                Chan(from_client_tx),
                Feed(to_client_rx),
                Peer {
                    to_client: to_client_tx,
                    seen,
                    serving,
                },
            )
        }

        /// Go away, the way a closed window does: stop answering and drop
        /// every sender, so the client's read side sees end-of-stream.
        fn hang_up(self) {
            self.serving.abort();
            drop(self.to_client);
        }

        /// Something the client never asked for.
        async fn push_console(&self, level: &str, text: &str) {
            let event = json!({
                "type": "event",
                "method": "log.entryAdded",
                "params": { "level": level, "text": text, "source": { "context": "tab-1" } },
            });
            self.to_client.send(event.to_string()).await.unwrap();
        }

        fn methods(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|c| c["method"].as_str().unwrap_or_default().to_string())
                .collect()
        }
    }

    #[tokio::test]
    async fn start_handshakes_subscribes_finds_the_tab_and_pins_the_viewport() {
        let (sink, source, peer) = Peer::new();
        let s = Session::start(sink, source, (1280, 800), false)
            .await
            .unwrap();

        assert_eq!(s.context, "tab-1");
        assert_eq!(
            peer.methods(),
            [
                "session.new",
                "session.subscribe",
                "browsingContext.getTree",
                "browsingContext.create",
                "browsingContext.setViewport",
                "script.evaluate",
            ]
        );
        let viewport = &peer.seen.lock().unwrap()[4]["params"];
        assert_eq!(viewport["viewport"], Value::Null);
        // The load-bearing one: screenshot pixels and click coordinates are the
        // same space only at a ratio of 1.
        assert_eq!(viewport["devicePixelRatio"], 1.0);
    }

    /// The point of the actor. Two calls, an unsolicited event in between, and
    /// the session is the same session throughout — this is RFC 0003's proof of
    /// concept, without a browser.
    #[tokio::test]
    async fn a_session_survives_across_calls_with_an_event_in_between() {
        let (sink, source, peer) = Peer::new();
        let s = Session::start(sink, source, (800, 600), false)
            .await
            .unwrap();

        let first = s.client.call("script.evaluate", json!({})).await.unwrap();
        assert_eq!(first["result"]["value"], "hello");

        // Arrives while nothing is executing, which is exactly when a client
        // that only reads during a command would miss it.
        peer.push_console("error", "kaboom").await;
        // Let the actor take it off the socket before anyone asks.
        tokio::task::yield_now().await;

        let second = s.client.call("script.evaluate", json!({})).await.unwrap();
        assert_eq!(second["result"]["value"], "hello");

        assert_eq!(s.client.console("tab-1").await.unwrap(), ["[error] kaboom"]);
        // Read once, then gone.
        assert!(s.client.console("tab-1").await.unwrap().is_empty());
    }

    /// A browser with no tab is not a browser this tool can drive, and finding
    /// that out at startup beats finding it out per command.
    #[tokio::test]
    async fn a_browser_with_no_tab_refuses_to_start_a_session() {
        let (from_client_tx, mut from_client_rx) = mpsc::channel::<String>(8);
        let (to_client_tx, to_client_rx) = mpsc::channel::<String>(8);
        tokio::spawn(async move {
            while let Some(text) = from_client_rx.recv().await {
                let cmd: Value = serde_json::from_str(&text).unwrap();
                let result = if cmd["method"] == "browsingContext.getTree" {
                    json!({ "contexts": [] })
                } else {
                    json!({})
                };
                let ok = json!({ "type": "success", "id": cmd["id"], "result": result });
                let _ = to_client_tx.send(ok.to_string()).await;
            }
        });

        let started =
            Session::start(Chan(from_client_tx), Feed(to_client_rx), (800, 600), false).await;

        let err = match started {
            Err(e) => e,
            Ok(_) => panic!("started a session on a browser with no tab"),
        };
        assert!(err.to_string().contains("no open tab"), "{err}");
    }

    #[tokio::test]
    async fn a_command_error_is_reported_with_the_browsers_own_words() {
        let (sink, source, _peer) = Peer::new();
        let s = Session::start(sink, source, (800, 600), false)
            .await
            .unwrap();

        let err = s.client.call("boom", json!({})).await.unwrap_err();

        assert_eq!(err.to_string(), "no such element: nothing there");
        // And the session is still usable: one failed command is not a dead
        // browser.
        assert!(s.client.call("script.evaluate", json!({})).await.is_ok());
    }

    #[tokio::test]
    async fn when_the_peer_hangs_up_callers_are_told_rather_than_left_waiting() {
        let (sink, source, peer) = Peer::new();
        let s = Session::start(sink, source, (800, 600), false)
            .await
            .unwrap();
        peer.hang_up();

        // The actor notices the closed inbox and fails everything, including
        // calls made after it noticed.
        let err = loop {
            match s.client.call("script.evaluate", json!({})).await {
                Ok(_) => tokio::task::yield_now().await,
                Err(e) => break e,
            }
        };
        assert!(
            err.to_string().contains("browser"),
            "unhelpful message: {err}"
        );
        // Whoever finds the session closed later can still say why.
        assert!(s.client.is_closed());
        assert_eq!(
            s.client.ended().as_deref(),
            Some("the browser closed the connection")
        );
    }

    /// The live viewer's only view of the browser: tapped events, whole and in
    /// order, and an end the moment the connection goes — whoever still holds
    /// a `Client`.
    #[tokio::test]
    async fn the_tap_carries_viewer_events_in_order_and_ends_with_the_connection() {
        let (sink, source, peer) = Peer::new();
        let s = Session::start(sink, source, (800, 600), false)
            .await
            .unwrap();
        let mut events = s.client.events().expect("a live session has a tap");

        peer.push_console("error", "kaboom").await;
        // The actor's business, not a viewer's: never tapped.
        let untapped = json!({
            "type": "event", "method": "network.beforeRequestSent",
            "params": { "context": "tab-1", "request": { "request": "r1", "url": "https://a.test/x" } },
        });
        peer.to_client.send(untapped.to_string()).await.unwrap();
        let load = json!({
            "type": "event", "method": "browsingContext.load",
            "params": { "context": "tab-1", "url": "https://a.test/" },
        });
        peer.to_client.send(load.to_string()).await.unwrap();

        let within = async |events: &mut tokio::sync::broadcast::Receiver<Arc<Value>>| {
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("the tap went quiet")
        };
        let first = within(&mut events).await.unwrap();
        assert_eq!(first["method"], "log.entryAdded");
        assert_eq!(first["params"]["text"], "kaboom");
        let second = within(&mut events).await.unwrap();
        assert_eq!(*second, load);

        // Closed straight after the load: the request in between never came.
        peer.hang_up();
        assert!(matches!(
            within(&mut events).await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ));
        assert!(
            s.client.events().is_none(),
            "a dead connection offered a tap"
        );
    }

    /// A live session has not ended, and has no reason to give.
    #[tokio::test]
    async fn a_live_session_has_no_end_reason() {
        let (sink, source, _peer) = Peer::new();
        let s = Session::start(sink, source, (800, 600), false)
            .await
            .unwrap();
        assert!(!s.client.is_closed());
        assert_eq!(s.client.ended(), None);
    }

    /// A reply too large to hold fails the command that asked for it, at once
    /// and with its size, instead of leaving it to time out like a hang.
    #[test]
    fn an_oversized_reply_fails_its_own_command() {
        let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
        let (mine, mut answer) = oneshot::channel();
        let (other, mut untouched) = oneshot::channel();
        pending.insert(7, mine);
        pending.insert(9, other);
        let mut console = ConsoleBuffer::default();

        // A nested `id` inside the result must not be taken for the reply's.
        let head = r#"{"type":"success","id":7,"result":{"id":9,"data":"QUJDRE"#;
        oversized(70_000_001, head, &mut pending, &mut console);

        let err = answer.try_recv().unwrap().unwrap_err();
        assert!(err.to_string().contains("70 MB"), "{err}");
        assert!(untouched.try_recv().is_err(), "another caller was answered");
        assert!(pending.contains_key(&9));
        assert!(console.entries.is_empty(), "a reply is not page output");
    }

    /// What killed the seat map: a page logging hundreds of megabytes in one
    /// call. It is page output, so it is said there.
    #[test]
    fn an_oversized_event_becomes_a_console_line() {
        let mut console = ConsoleBuffer::default();
        let head = r#"{"type":"event","method":"log.entryAdded","params":{"level":"log","te"#;
        oversized(360_000_502, head, &mut HashMap::new(), &mut console);
        assert_eq!(
            console.entries.back().map(|entry| entry.line.as_str()),
            Some("[dropped] a 360 MB console entry, too large to keep")
        );

        oversized(1, "garbage", &mut HashMap::new(), &mut console);
        assert!(
            console
                .entries
                .back()
                .unwrap()
                .line
                .contains("message from the browser")
        );
    }

    #[test]
    fn a_cut_short_object_still_gives_up_its_top_level_fields() {
        let head = r#"{"type":"event","params":{"method":"inner","x":[{"id":1}]},"method":"log.entryAdded","id":"#;
        assert_eq!(top_level(head, "type").as_deref(), Some("event"));
        assert_eq!(top_level(head, "method").as_deref(), Some("log.entryAdded"));
        // Cut off before its value ends: unknown, not a guess.
        assert_eq!(top_level(head, "id"), None);
        assert_eq!(
            top_level(r#"{"a":"x\"y","id":42}"#, "id").as_deref(),
            Some("42")
        );
        assert_eq!(top_level(r#"{"type":"succ"#, "type"), None);
        assert_eq!(top_level("", "id"), None);
    }

    /// A timed-out command must not poison the ones after it: the actor drops
    /// the late answer instead of handing it to the next caller.
    #[tokio::test]
    async fn a_late_answer_is_dropped_not_misdelivered() {
        let (sink, source, _peer) = Peer::new();
        let s = Session::start(sink, source, (800, 600), false)
            .await
            .unwrap();

        // The peer answers this one 50ms late, so the timeout is certain
        // rather than a race with the scheduler.
        let err = s
            .client
            .call_within("slow", json!({}), Duration::from_millis(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");

        // The abandoned reply lands while nothing is waiting for it. The next
        // call must get its own answer, not the stale one.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let next = s.client.call("script.evaluate", json!({})).await.unwrap();
        assert_eq!(next["result"]["value"], "hello");
    }

    #[tokio::test]
    async fn console_reads_are_scoped_to_the_requested_tab() {
        let (sink, source, peer) = Peer::new();
        let client = Client::spawn(sink, source);
        for context in ["tab-a", "tab-b", "tab-a"] {
            peer.to_client
                .send(
                    json!({
                        "type": "event", "method": "log.entryAdded",
                        "params": { "text": context, "source": { "context": context } },
                    })
                    .to_string(),
                )
                .await
                .unwrap();
        }
        // The response follows all queued events on the same fake transport.
        client.call("barrier", json!({})).await.unwrap();
        assert_eq!(
            client.console("tab-a").await.unwrap(),
            ["[log] tab-a", "[log] tab-a"]
        );
        assert!(client.console("tab-a").await.unwrap().is_empty());
        assert_eq!(client.console("tab-b").await.unwrap(), ["[log] tab-b"]);
    }

    fn dispatch_console_event(console: &mut ConsoleBuffer, method: &str, params: Value) {
        let event = json!({ "type": "event", "method": method, "params": params });
        assert_eq!(
            dispatch(
                &event.to_string(),
                &mut HashMap::new(),
                console,
                &mut Vec::new(),
            ),
            None,
        );
    }

    #[test]
    fn dispatched_destruction_retains_frame_output_then_prunes_its_ancestry() {
        let mut console = ConsoleBuffer::default();
        for params in [
            json!({ "context": "tab-a", "parent": null }),
            json!({ "context": "tab-b", "parent": null }),
            json!({ "context": "frame", "parent": "tab-a" }),
            json!({ "context": "nested", "parent": "frame" }),
        ] {
            dispatch_console_event(&mut console, "browsingContext.contextCreated", params);
        }
        for (context, text) in [("nested", "nested output"), ("tab-b", "other tab")] {
            dispatch_console_event(
                &mut console,
                "log.entryAdded",
                json!({ "text": text, "source": { "context": context } }),
            );
        }
        dispatch_console_event(
            &mut console,
            "browsingContext.contextDestroyed",
            json!({ "context": "frame", "parent": "tab-a" }),
        );
        assert!(console.contexts["frame"].destroyed);
        assert!(console.contexts["nested"].destroyed);
        assert_eq!(
            console.contexts.len(),
            4,
            "buffered output lost its ancestry"
        );
        assert_eq!(console.drain("tab-b"), ["[log] other tab"]);
        assert_eq!(console.drain("tab-a"), ["[log] nested output"]);
        assert!(console.entries.is_empty());
        assert_eq!(console.contexts.len(), 2);
        assert!(!console.contexts.contains_key("frame"));
        assert!(!console.contexts.contains_key("nested"));
        for context in ["tab-a", "tab-b"] {
            dispatch_console_event(
                &mut console,
                "browsingContext.contextDestroyed",
                json!({ "context": context, "parent": null }),
            );
        }
        assert!(console.contexts.is_empty(), "closed tabs left tombstones");
    }

    #[test]
    fn closed_frame_output_keeps_its_tab_ancestry_until_read() {
        let mut console = ConsoleBuffer::default();
        console.note_context(&json!({ "context": "tab-a", "parent": null }), false);
        console.note_context(&json!({ "context": "frame", "parent": "tab-a" }), false);
        console.note_context(&json!({ "context": "nested", "parent": "frame" }), false);
        console.push(Some("nested"), "nested output".into());
        console.push(Some("tab-b"), "other tab".into());
        // Missing or null parent on destruction must not erase known ancestry.
        console.note_context(&json!({ "context": "frame", "parent": null }), true);
        console.note_context(&json!({ "context": "tab-a" }), true);
        assert_eq!(console.drain("tab-b"), ["other tab"]);
        assert_eq!(console.drain("tab-a"), ["nested output"]);
        assert!(
            console.contexts.is_empty(),
            "closed ancestry outlived its output"
        );
    }

    #[test]
    fn dispatched_context_destruction_bounds_tombstones_under_churn_and_eviction() {
        let mut console = ConsoleBuffer::default();
        for i in 0..CONSOLE_KEEP * 2 {
            let tab = format!("tab-{i}");
            let frame = format!("frame-{i}");
            dispatch_console_event(
                &mut console,
                "browsingContext.contextCreated",
                json!({ "context": tab, "children": [{ "context": frame }] }),
            );
            dispatch_console_event(
                &mut console,
                "log.entryAdded",
                json!({ "text": format!("line {i}"), "source": { "context": frame } }),
            );
            dispatch_console_event(
                &mut console,
                "browsingContext.contextDestroyed",
                json!({ "context": tab, "parent": null }),
            );
            assert!(console.entries.len() <= CONSOLE_KEEP);
            assert!(console.contexts.len() <= CONSOLE_KEEP * 2);
        }
        assert_eq!(console.entries.len(), CONSOLE_KEEP);
        assert_eq!(console.contexts.len(), CONSOLE_KEEP * 2);
        assert!(!console.contexts.contains_key("tab-0"));
        assert!(!console.contexts.contains_key("frame-0"));
        assert!(console.drain("tab-0").is_empty());
        for i in CONSOLE_KEEP..CONSOLE_KEEP * 2 {
            assert_eq!(
                console.drain(&format!("tab-{i}")),
                [format!("[log] line {i}")]
            );
        }
        assert!(console.entries.is_empty());
        assert!(
            console.contexts.is_empty(),
            "drained output left tombstones"
        );
    }

    #[test]
    fn unknown_source_logs_do_not_leak_but_global_diagnostics_are_delivered_once() {
        let mut console = ConsoleBuffer::default();
        note_event(
            &json!({
                "type": "event", "method": "log.entryAdded",
                "params": { "text": "unknown tab's private output" },
            }),
            &mut console,
            &mut Vec::new(),
        );
        assert!(console.drain("tab-a").is_empty());
        assert!(console.drain("tab-b").is_empty());
        oversized(1, "garbage", &mut HashMap::new(), &mut console);
        assert_eq!(console.drain("tab-a").len(), 1);
        assert!(console.drain("tab-b").is_empty());
    }

    #[test]
    fn unknown_ancestry_is_not_assumed_to_belong_to_the_requested_tab() {
        let mut console = ConsoleBuffer::default();
        console.push(Some("orphan"), "orphan output".into());
        assert!(console.drain("tab-a").is_empty());
        console.note_context(&json!({ "context": "orphan", "parent": "tab-b" }), false);
        assert!(console.drain("tab-a").is_empty());
        assert_eq!(console.drain("tab-b"), ["orphan output"]);
    }

    #[test]
    fn cyclic_context_ancestry_does_not_loop_or_leak() {
        let mut console = ConsoleBuffer::default();
        console.note_context(&json!({ "context": "frame-a", "parent": "frame-b" }), false);
        console.note_context(&json!({ "context": "frame-b", "parent": "frame-a" }), false);
        console.push(Some("frame-a"), "cyclic output".into());
        assert!(console.drain("tab-a").is_empty());
    }

    #[test]
    fn the_console_buffer_keeps_the_newest_and_is_bounded() {
        let mut console = ConsoleBuffer::default();
        for i in 0..CONSOLE_KEEP + 10 {
            note_event(
                &json!({
                    "type": "event", "method": "log.entryAdded",
                    "params": { "level": "log", "text": format!("line {i}"), "source": { "context": "tab-1" } },
                }),
                &mut console,
                &mut Vec::new(),
            );
        }
        assert_eq!(console.entries.len(), CONSOLE_KEEP);
        assert_eq!(
            &console.entries.back().unwrap().line,
            &format!("[log] line {}", CONSOLE_KEEP + 9)
        );
    }

    /// A caller that gave up must not be remembered forever: that map grew by
    /// one entry per timed-out command, for the life of the session.
    #[test]
    fn abandoned_callers_are_swept_from_the_pending_map() {
        let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
        let (live_tx, _live_rx) = oneshot::channel();
        let (dead_tx, dead_rx) = oneshot::channel();
        pending.insert(1, dead_tx);
        pending.insert(2, live_tx);
        drop(dead_rx);

        sweep(&mut pending);

        assert!(!pending.contains_key(&1), "a dead caller was kept");
        assert!(pending.contains_key(&2), "a live caller was dropped");
    }

    /// `console.error({a: 1})` can arrive with no formatted text. The entry is
    /// still the interesting thing on the page.
    #[test]
    fn a_console_entry_with_no_text_falls_back_to_its_arguments() {
        let mut console = ConsoleBuffer::default();
        note_event(
            &json!({
                "type": "event", "method": "log.entryAdded",
                "params": {
                    "level": "error",
                    "source": { "context": "tab-1" },
                    "args": [
                        { "type": "string", "value": "boom" },
                        { "type": "number", "value": 7 },
                        { "type": "object" },
                    ],
                },
            }),
            &mut console,
            &mut Vec::new(),
        );
        assert_eq!(console.entries[0].line, r#"[error] "boom" 7 object"#);
    }

    /// Events that are not log entries are not console lines.
    #[test]
    fn other_events_do_not_reach_the_console_buffer() {
        let mut console = ConsoleBuffer::default();
        for method in [
            "browsingContext.load",
            "script.message",
            "network.beforeRequestSent",
        ] {
            note_event(
                &json!({ "type": "event", "method": method, "params": { "text": "x" } }),
                &mut console,
                &mut Vec::new(),
            );
        }
        assert!(console.entries.is_empty(), "{console:?}");
    }

    /// Junk on the socket is not worth ending a session over, and must not be
    /// mistaken for an answer.
    #[test]
    fn unparseable_and_unknown_messages_are_ignored() {
        let mut pending: HashMap<u64, oneshot::Sender<Result<Value>>> = HashMap::new();
        let (tx, mut rx) = oneshot::channel();
        pending.insert(1, tx);
        let mut console = ConsoleBuffer::default();

        for text in [
            "not json at all",
            r#"{"type":"success"}"#,                     // no id
            r#"{"type":"success","id":99,"result":{}}"#, // nobody asked
            r#"{"type":"error","id":99,"error":"x"}"#,
            r#"{"whatever":true}"#,
        ] {
            dispatch(text, &mut pending, &mut console, &mut Vec::new());
        }

        assert_eq!(pending.len(), 1, "a waiting caller was disturbed");
        assert!(rx.try_recv().is_err(), "the caller was answered by junk");
    }

    /// A tab opening is not visible in a screenshot, so it has to be reported.
    /// A nested frame is a context too, and is not a tab.
    #[test]
    fn a_new_top_level_context_is_a_tab_and_a_frame_is_not() {
        let mut tabs = Vec::new();
        let mut console = ConsoleBuffer::default();

        let opened = json!({
            "type": "event", "method": "browsingContext.contextCreated",
            "params": { "context": "tab-2", "url": "https://example.com/", "parent": null },
        });
        assert_eq!(note_event(&opened, &mut console, &mut tabs), None);

        let iframe = json!({
            "type": "event", "method": "browsingContext.contextCreated",
            "params": { "context": "frame-9", "url": "https://ads.example/", "parent": "tab-2" },
        });
        note_event(&iframe, &mut console, &mut tabs);

        assert_eq!(
            tabs,
            [TabChange::Opened {
                context: "tab-2".into(),
                url: "https://example.com/".into(),
            }]
        );
        assert!(console.entries.is_empty(), "a tab is not console output");
    }

    #[test]
    fn a_destroyed_top_level_context_is_reported() {
        let mut tabs = Vec::new();
        note_event(
            &json!({
                "type": "event", "method": "browsingContext.contextDestroyed",
                "params": { "context": "tab-2", "parent": null },
            }),
            &mut ConsoleBuffer::default(),
            &mut tabs,
        );
        assert_eq!(
            tabs,
            [TabChange::Closed {
                context: "tab-2".into()
            }]
        );
    }

    /// A modal dialog blocks every command in the browser and no click can
    /// reach it — it is chrome, not page content. So it is answered here, and
    /// what it said is kept.
    #[test]
    fn a_dialog_is_answered_immediately_and_recorded() {
        let mut console = ConsoleBuffer::default();
        let reply = note_event(
            &json!({
                "type": "event", "method": "browsingContext.userPromptOpened",
                "params": { "context": "tab-1", "type": "alert", "message": "are you sure" },
            }),
            &mut console,
            &mut Vec::new(),
        );

        let (method, params) = reply.expect("the dialog was left blocking the session");
        assert_eq!(method, "browsingContext.handleUserPrompt");
        assert_eq!(params["context"], "tab-1");
        assert_eq!(params["accept"], true);
        assert_eq!(console.entries[0].line, "[alert] are you sure (accepted)");
    }

    #[test]
    fn a_screaming_console_line_is_capped() {
        let mut console = ConsoleBuffer::default();
        note_event(
            &json!({
                "type": "event", "method": "log.entryAdded",
                "params": { "level": "warn", "text": "x".repeat(10_000), "source": { "context": "tab-1" } },
            }),
            &mut console,
            &mut Vec::new(),
        );
        assert!(
            console.entries[0].line.len() < CONSOLE_LINE_MAX + 20,
            "{}",
            console.entries[0].line.len()
        );
    }
}
