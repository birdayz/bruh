//! Conversations that live on the server, whoever is watching.
//!
//! A conversation owns its root agent, run by core's driver loop, and the
//! agents it creates. It folds everything they emit into a [`View`] — each
//! agent's status, settled transcript and output still streaming — and
//! publishes every change. A watcher takes a snapshot of the view and every
//! change after it, both under one lock, so it never misses or repeats one.
//! Browsers come and go; nothing here depends on one being there.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use bruh_core::driver::{self, News, Stopper};
use bruh_core::inbox::Inbox;
use bruh_core::item::{Cost, MessageOrigin, ResultBody};
use bruh_core::plugin::Commands;
use bruh_core::provider::ProviderId;
use bruh_core::session::{Meta, SessionRecord};
use bruh_core::session_store::SessionStore;
use bruh_core::state::Phase;
use bruh_core::{Event, Item, Role};
use buffa::Message as _;
use serde::{Deserialize, Serialize};
use tokio::sync::{OnceCell, broadcast};
use tokio_util::sync::CancellationToken;

use crate::Server;
use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::{agent_update::Change, entry::Kind, watch_response::Update};

/// How many changes a watcher may fall behind before it is resynchronized
/// with a snapshot.
pub(crate) const BACKLOG: usize = 2048;

/// An unwatched conversation whose agents are all idle is closed after this.
pub(crate) const IDLE: Duration = Duration::from_secs(600);

/// How long browser changes may gather before one status is published.
pub(crate) const BROWSER_SETTLE: Duration = Duration::from_millis(80);
/// How often a watched, running browser is asked what changed unannounced.
pub(crate) const BROWSER_POLL: Duration = Duration::from_secs(2);

pub(crate) struct Conversation {
    pub id: String,
    pub(crate) schedule_project: String,
    path: PathBuf,
    /// Never saved: `path` names no journal (an embedded host's
    /// `--no-session`, RFC 0037).
    ephemeral: bool,
    /// The root's store, including deferred creation before its first item.
    pub(crate) store: Arc<dyn SessionStore>,
    inbox: Inbox,
    operations: bruh_core::task::Activity,
    /// The process groups the root's operations own, for a graceful close.
    processes: bruh_core::process::Scope,
    commands: Commands,
    snapshots: bruh_core::snapshot::SnapshotHandle,
    agents: Option<bruh_agents::Agents>,
    /// Its agents' browsers, for the live browser pane.
    browsers: Option<bruh_browser::BrowserCatalog>,
    /// Per-conversation secret broker (RFC 0029).
    secrets: Option<Arc<bruh_secrets::SecretBroker>>,
    /// Its MCP servers, for attached terminals.
    mcp: Option<Arc<dyn crate::McpServers>>,
    /// Where its agents run, for each one's `AgentStatus.execution`.
    computers: Option<Arc<dyn crate::Computers>>,
    stopper: Stopper,
    /// Set by a host shutdown before the root's loop ends: the loop then
    /// suspends a running turn instead of stopping it (RFC 0035).
    suspend: Arc<std::sync::atomic::AtomicBool>,
    view: Mutex<View>,
    updates: broadcast::Sender<Arc<pb::WatchResponse>>,
    /// The last update sequence published; held while publishing, so
    /// sequence order is broadcast order.
    seq: Mutex<u64>,
    watchers: AtomicUsize,
    in_flight: AtomicUsize,
    last_watched: Mutex<Instant>,
    closing_started: CancellationToken,
    /// Ends the root's loop. A close cancels it with `closed`; a host
    /// shutdown first, before any grace starts (see [`Hub::end_all`]).
    halted: CancellationToken,
    closed: CancellationToken,
    /// The tasks that run it: the root's task first, then the watchers. A
    /// close awaits the root's task and gives the watchers `TASKS_DEADLINE`.
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    server: std::sync::Weak<Server>,
    /// How a terminal built it, to keep in its settings sidecar.
    native: Option<pb::ConversationOptions>,
    messaging: Mutex<Option<crate::session_messaging::Registration>>,
    messaging_scope: Mutex<Option<crate::session_messaging::Scope>>,
    switching: std::sync::atomic::AtomicBool,
    switch_kill: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    closing: OnceCell<Unfinished>,
}

/// Everything a watcher is shown.
struct View {
    title: String,
    title_revision: u64,
    /// The root first, then the tree.
    agents: Vec<AgentView>,
    /// The root's turn running now.
    turn: Option<u64>,
    /// Context windows by provider and model, as providers report them.
    windows: HashMap<(ProviderId, String), Option<u64>>,
    /// The agents' browsers as last published.
    browsers: Vec<pb::BrowserStatus>,
    /// Secret broker state as last published.
    secrets: pb::SecretState,
    /// MCP servers as last published; `None` without an MCP runtime.
    mcp: Option<Arc<[pb::McpServer]>>,
    /// Context files loaded for the root.
    context_files: Vec<String>,
    /// Original human inputs in the root's full transcript.
    human_turns: u64,
    /// The root's task tally as last published.
    tasks: bruh_core::task::Tally,
    /// What the root's task list last published showed of each task. Open
    /// tasks' times change constantly and are not worth a publication.
    task_list: Vec<(u64, bruh_core::task::State, bool)>,
    session_switch: Option<pb::SessionSwitch>,
}

struct AgentView {
    status: pb::AgentStatus,
    delivery: Option<pb::Delivery>,
    cost: Cost,
    /// A main request has been measured, so `cost.context` is a level and
    /// not merely zero. Auxiliary work never measures the conversation.
    measured: bool,
    /// Settled entries; only ever appended to, or a result enriched in place,
    /// so an index names the same entry for the life of the view.
    transcript: Vec<SettledEntry>,
    /// Names this transcript's indices to clients; a new view gets a new one.
    epoch: u64,
    /// Changes only when an existing settled entry is enriched in place.
    revision: u64,
    text: String,
    reasoning: String,
    calls: HashSet<String>,
    results: HashSet<String>,
    /// Transcript indices of reasoning settled since the last main usage: the
    /// step whose thinking time that usage will carry.
    unthought: Vec<usize>,
}

/// The display fields of a settled entry, with its potentially large tool
/// result held by reference to the same body as the journal. Only materialize
/// that string when publishing a change, snapshot or page.
#[derive(Clone, Debug, PartialEq)]
struct SettledEntry {
    proto: pb::Entry,
    body: Option<ResultBody>,
}

impl SettledEntry {
    fn new(proto: pb::Entry, body: Option<ResultBody>) -> Self {
        Self { proto, body }
    }

    fn to_proto(&self) -> pb::Entry {
        self.clone().into_proto()
    }

    fn into_proto(self) -> pb::Entry {
        let mut proto = self.proto;
        if let (Some(Kind::ToolResult(result)), Some(body)) = (&mut proto.kind, &self.body) {
            result.output = body.as_str().to_owned();
        }
        proto
    }

    fn encoded_len(&self) -> usize {
        use buffa::encoding::varint_len;
        let shell = self.proto.encoded_len() as usize;
        match (&self.proto.kind, &self.body) {
            (Some(Kind::ToolResult(result)), Some(body)) if !body.is_empty() => {
                // ToolResult.output has a one-byte field tag. Growing the
                // nested message can also grow Entry.tool_result's length.
                let before = result.encoded_len();
                let field = 1 + varint_len(body.len() as u64) + body.len();
                shell + field + varint_len(before as u64 + field as u64) - varint_len(before as u64)
            }
            _ => shell,
        }
    }
}

#[cfg(test)]
impl std::borrow::Borrow<pb::Entry> for SettledEntry {
    fn borrow(&self) -> &pb::Entry {
        &self.proto
    }
}

impl std::ops::Deref for SettledEntry {
    type Target = pb::Entry;

    fn deref(&self) -> &pb::Entry {
        &self.proto
    }
}

/// The host's projection of one agent's events into what `Watch` carries
/// for it: a frontend's tests script core events and see the changes the
/// host would publish, in order.
#[doc(hidden)]
pub struct Projection(AgentView);

impl Projection {
    pub fn new(name: &str) -> Self {
        Projection(AgentView::new(name))
    }

    /// The changes `event` publishes.
    pub fn fold(&mut self, event: &Event) -> Vec<Change> {
        self.0.fold(event)
    }
}

/// What a view's history is rebuilt from: items, and each step's thinking times.
enum Past {
    Item(Box<Item>),
    Thinking(Vec<Option<std::time::Duration>>),
}

impl Past {
    /// A journal record, as history: an item (as `enrich` makes it) or a main
    /// step's thinking times. Other records leave no trace in the transcript.
    fn of(record: &SessionRecord, enrich: impl Fn(&Item) -> Item) -> Option<Past> {
        match record {
            SessionRecord::Item(item) => Some(Past::Item(Box::new(enrich(item)))),
            SessionRecord::Usage(sample) => Some(Past::Thinking(sample.thinking.clone())),
            _ => None,
        }
    }
}

impl AgentView {
    fn new(name: &str) -> Self {
        AgentView {
            status: pb::AgentStatus {
                name: name.into(),
                state: pb::AgentState::AGENT_STATE_IDLE.into(),
                phase: pb::Phase::PHASE_IDLE.into(),
                ..Default::default()
            },
            delivery: None,
            cost: Cost::default(),
            measured: false,
            transcript: Vec::new(),
            epoch: uuid::Uuid::new_v4().as_u64_pair().0.max(1),
            revision: 0,
            text: String::new(),
            reasoning: String::new(),
            calls: HashSet::new(),
            results: HashSet::new(),
            unthought: Vec::new(),
        }
    }

    #[cfg(test)]
    fn with_history(name: &str, items: impl IntoIterator<Item = Item>) -> Self {
        Self::with_past(
            name,
            items.into_iter().map(|item| Past::Item(Box::new(item))),
        )
    }

    /// From a journal: each step's usage record follows its items, so its
    /// thinking time reaches the step's reasoning as it would have live. A
    /// result shows the presentation journaled for it (what it did, which its
    /// call cannot rebuild) when it has none of its own.
    fn with_records(name: &str, records: &[SessionRecord]) -> Self {
        Self::with_replayed(name, records, &[])
    }

    fn with_replayed(name: &str, records: &[SessionRecord], items: &[Item]) -> Self {
        // What the agent rebuilt on resume, else what was journaled for a
        // result compaction has since taken out of the agent's history.
        let rebuilt: HashMap<_, _> = items
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult {
                    id,
                    presentation: Some(p),
                    ..
                } => Some((id.as_str(), p)),
                _ => None,
            })
            .collect();
        let saved = saved_presentations(records);
        Self::with_past(
            name,
            records.iter().enumerate().filter_map(|(at, record)| {
                Past::of(record, |item| presented(item, saved.get(&at), &rebuilt))
            }),
        )
    }

    fn with_past(name: &str, past: impl IntoIterator<Item = Past>) -> Self {
        let mut view = AgentView::new(name);
        for past in past {
            match past {
                Past::Item(item) => {
                    view.settle(stored_entry(&item));
                }
                Past::Thinking(thinking) => {
                    view.thought(&thinking);
                }
            }
        }
        view
    }

    /// A main step's usage arrived with each of its reasoning items' times, in
    /// item order (`None` for one without a time of its own). Core matched
    /// items to times, so the step's reasoning entries take them one for one,
    /// stamped in place. Returns each with the entry it names, for the usage on
    /// the status (`StepUsage::reasoning_times`). Stamping enriches settled
    /// entries, so the revision moves, and that status carries it
    /// ([`Self::update`]): a client that sees it stamps its copies, cached
    /// ones too, by index; a cache that missed it no longer matches and is
    /// sent a fresh window.
    fn thought(&mut self, thinking: &[Option<std::time::Duration>]) -> Vec<pb::ReasoningTime> {
        let unthought = std::mem::take(&mut self.unthought);
        let mut times = Vec::new();
        for (index, time) in unthought.into_iter().zip(thinking) {
            let ms = time.map(|time| u64::try_from(time.as_millis()).unwrap_or(u64::MAX));
            if let Some(ms) = ms
                && let Some(Kind::Reasoning(reasoning)) = self
                    .transcript
                    .get_mut(index)
                    .and_then(|entry| entry.proto.kind.as_mut())
            {
                reasoning.thinking_ms = Some(ms);
            }
            times.push(pb::ReasoningTime {
                ms,
                entry: index as u64,
                ..Default::default()
            });
        }
        // The same rule [`stamps`] reads off the status that publishes them:
        // a time is only ever for one of the entries just stamped.
        if times.iter().any(|time| time.ms.is_some()) {
            self.revision += 1;
        }
        times
    }

    /// Its whole state, with the latest of its transcript that fits `budget`.
    fn snapshot(&self, budget: usize) -> pb::Agent {
        self.snapshot_with_cache(budget, None)
    }

    fn snapshot_with_cache(
        &self,
        budget: usize,
        cursor: Option<&pb::TranscriptCursor>,
    ) -> pb::Agent {
        let resumed = cursor.and_then(|cursor| self.resume_end(cursor, budget));
        let start = resumed.unwrap_or_else(|| self.window_start(self.transcript.len(), budget));
        pb::Agent {
            status: self.status().into(),
            transcript: self.transcript[start..]
                .iter()
                .map(SettledEntry::to_proto)
                .collect(),
            streaming_text: self.text.clone(),
            streaming_reasoning: self.reasoning.clone(),
            delivery: self.delivery.clone().into(),
            transcript_start: start as u64,
            transcript_epoch: self.epoch,
            transcript_revision: self.revision,
            transcript_resumed: resumed.is_some(),
            last_prompt: self
                .transcript
                .iter()
                .rev()
                .find_map(|entry| match &entry.kind {
                    Some(Kind::Message(message))
                        if message.role.as_known() == Some(pb::message::Role::ROLE_USER)
                            && message.origin.as_known()
                                == Some(pb::message::Origin::ORIGIN_UNSPECIFIED) =>
                    {
                        Some((**message).clone())
                    }
                    _ => None,
                })
                .into(),
            ..Default::default()
        }
    }

    /// A cached interval is usable only while its indices and contents still
    /// name this view, its missing suffix fits the normal byte budget, and
    /// every result in that suffix keeps its preceding call after the start.
    fn resume_end(&self, cursor: &pb::TranscriptCursor, budget: usize) -> Option<usize> {
        if cursor.epoch != self.epoch
            || cursor.revision != self.revision
            || cursor.start > cursor.end
        {
            return None;
        }
        let end = usize::try_from(cursor.end).ok()?;
        let suffix = self.transcript.get(end..)?;
        let mut remaining = budget as u64;
        for entry in suffix {
            remaining = remaining.checked_sub(entry.encoded_len() as u64)?;
        }
        let start = usize::try_from(cursor.start).ok()?;
        let mut calls: HashSet<&str> = self.transcript[start..end]
            .iter()
            .filter_map(|entry| match &entry.kind {
                Some(Kind::ToolCall(call)) => Some(call.id.as_str()),
                _ => None,
            })
            .collect();
        for entry in suffix {
            match &entry.kind {
                Some(Kind::ToolCall(call)) => {
                    calls.insert(call.id.as_str());
                }
                Some(Kind::ToolResult(result)) if !calls.contains(result.id.as_str()) => {
                    return None;
                }
                _ => {}
            }
        }
        Some(end)
    }

    /// Entry publications must name the revision after that particular entry
    /// settles; stamping a whole batch with its final revision could validate
    /// a cache that disconnected before the remaining enrichments arrived.
    fn update(&self, change: Change) -> pb::WatchResponse {
        pb::WatchResponse {
            update: Some(Update::Agent(Box::new(pb::AgentUpdate {
                agent: self.status.name.clone(),
                transcript_revision: (matches!(change, Change::Entry(_)) || stamps(&change))
                    .then_some(self.revision),
                change: Some(change),
                ..Default::default()
            }))),
            ..Default::default()
        }
    }

    fn window_start(&self, before: usize, budget: usize) -> usize {
        crate::window::start(
            &self.transcript,
            before,
            budget,
            |e| &e.proto,
            SettledEntry::encoded_len,
        )
    }

    /// The page of settled entries ending just before `before`, and its start.
    fn page(&self, before: usize) -> (Vec<pb::Entry>, usize) {
        let start = self.window_start(before, crate::window::PAGE_BUDGET);
        (
            self.transcript[start..before]
                .iter()
                .map(SettledEntry::to_proto)
                .collect(),
            start,
        )
    }

    fn status(&self) -> pb::AgentStatus {
        let mut status = self.status.clone();
        status.cost = cost(&self.cost).into();
        status.context_tokens = self.measured.then_some(self.cost.context);
        status
    }

    /// Append a settled entry unless it is already there; the streamed text
    /// of its kind is now part of it.
    fn settle(&mut self, mut entry: SettledEntry) -> Option<&SettledEntry> {
        match &entry.kind {
            Some(Kind::ToolCall(call)) if !self.calls.insert(call.id.clone()) => return None,
            Some(Kind::ToolResult(result)) if !self.results.insert(result.id.clone()) => {
                // A second copy of the exchange's result: ToolEnd then the
                // Item that adds transient images or, for a result that
                // proposed plugin facts, the Item then its ToolEnd. Enrich
                // that exchange, never append a copy.
                let previous = self.transcript.iter_mut().find(|entry| {
                    matches!(
                        &entry.kind, Some(Kind::ToolResult(old)) if old.id == result.id
                    )
                })?;
                let Some(Kind::ToolResult(old)) = &previous.kind else {
                    return None;
                };
                if result.images.is_empty()
                    && result.output_kind == old.output_kind
                    && result.metadata_json == old.metadata_json
                    && (result.presentation_json.is_none()
                        || (result.presentation_json == old.presentation_json
                            && result.effects == old.effects))
                {
                    return None;
                }
                if let Some(Kind::ToolResult(result)) = &mut entry.proto.kind {
                    if result.presentation_json.is_none() {
                        result.presentation_json = old.presentation_json.clone();
                        result.effects = old.effects.clone();
                    }
                    if result.images.is_empty() {
                        result.images = old.images.clone();
                    }
                }
                if *previous == entry {
                    return None;
                }
                *previous = entry;
                self.revision += 1;
                return Some(previous);
            }
            Some(Kind::Message(message))
                if message.role.as_known() == Some(pb::message::Role::ROLE_ASSISTANT) =>
            {
                self.text.clear();
            }
            Some(Kind::Reasoning(_)) => {
                self.reasoning.clear();
                if entry.failed_attempt != Some(true) {
                    self.unthought.push(self.transcript.len());
                }
                if let Some(Kind::Reasoning(reasoning)) = &mut entry.proto.kind {
                    reasoning.index = self.transcript.len() as u64;
                }
            }
            _ => {}
        }
        self.transcript.push(entry);
        self.transcript.last()
    }

    /// The call `id`, already settled when the model's response was, started
    /// at `started`: stamp its entry, so a running call counts from its start
    /// wherever it is shown. Only a call that waited behind others is worth
    /// the enrichment; one that started with its response is already right.
    fn started(&mut self, id: &str, started: u64) -> Option<&SettledEntry> {
        if self.results.contains(id) {
            return None;
        }
        let entry = self
            .transcript
            .iter_mut()
            .rev()
            .find(|entry| matches!(&entry.kind, Some(Kind::ToolCall(call)) if call.id == id))?;
        let Some(Kind::ToolCall(call)) = &mut entry.proto.kind else {
            return None;
        };
        if call
            .started_at_ms
            .is_some_and(|seen| started.saturating_sub(seen) < QUEUED_MS)
        {
            return None;
        }
        call.started_at_ms = Some(started);
        self.revision += 1;
        Some(entry)
    }

    fn delivery(&mut self, snapshot: &bruh_core::delivery::Snapshot) -> Option<Change> {
        if self
            .delivery
            .as_ref()
            .is_some_and(|old| old.owner == snapshot.owner && old.revision >= snapshot.revision)
        {
            return None;
        }
        let delivery = delivery(snapshot);
        self.delivery = Some(delivery.clone());
        Some(Change::Delivery(Box::new(delivery)))
    }

    fn has_draft(&self) -> bool {
        !self.text.is_empty() || !self.reasoning.is_empty()
    }

    /// Failed deltas stay in the display only, never in the session journal.
    /// The retry notice first discards every client draft segment, then these
    /// display entries restore the labeled partial without item reconciliation.
    fn seal_failed_attempt(&mut self) -> Vec<Change> {
        let mut changes = Vec::new();
        let reasoning = std::mem::take(&mut self.reasoning);
        let text = std::mem::take(&mut self.text);
        if reasoning.trim().is_empty() && text.trim().is_empty() {
            return changes;
        }
        let mut items = Vec::new();
        if !reasoning.trim().is_empty() {
            items.push(Item::Reasoning {
                text: reasoning,
                opaque: None,
            });
        }
        if !text.trim().is_empty() {
            items.push(Item::assistant(text));
        }
        items.push(Item::assistant(
            "*Provider attempt failed · partial output above.*",
        ));
        for item in items {
            let mut entry = entry(&item);
            entry.failed_attempt = Some(true);
            if let Some(entry) = self.settle(SettledEntry::new(entry, None)) {
                changes.push(Change::Entry(Box::new(entry.to_proto())));
            }
        }
        changes
    }

    /// Fold one event; returns the changes to publish.
    fn fold(&mut self, event: &Event) -> Vec<Change> {
        let abandoned = is_retry_boundary(event) && self.has_draft();
        let sealed = if abandoned {
            self.seal_failed_attempt()
        } else {
            Vec::new()
        };
        let mut changes = Vec::new();
        let mut status = false;
        let mut step_usage = None;
        let mut action_finished = None;
        match event {
            Event::Delivery(snapshot) => {
                if let Some(change) = self.delivery(snapshot) {
                    changes.push(change);
                }
            }
            Event::TextDelta(text) | Event::ReasoningDelta(text) if !text.is_empty() => {
                let reasoning = matches!(event, Event::ReasoningDelta(_));
                if reasoning {
                    self.reasoning.push_str(text);
                } else {
                    self.text.push_str(text);
                }
                changes.push(Change::Delta(Box::new(pb::Delta {
                    kind: if reasoning {
                        pb::delta::Kind::KIND_REASONING
                    } else {
                        pb::delta::Kind::KIND_TEXT
                    }
                    .into(),
                    text: text.clone(),
                    ..Default::default()
                })));
            }
            Event::Item(item) => {
                let mut entry = stored_entry(item);
                // Seen live: its time runs from now until it starts.
                if let Some(Kind::ToolCall(call)) = &mut entry.proto.kind {
                    call.started_at_ms = Some(unix_ms());
                }
                if let Some(entry) = self.settle(entry) {
                    changes.push(Change::Entry(Box::new(entry.to_proto())));
                }
            }
            Event::ToolStart { id, name, args, of } => {
                self.status.activity = pb::Call {
                    tool: name.clone(),
                    args: args.clone(),
                    id: Some(id.clone()),
                    of: Some(u32::try_from(*of).unwrap_or(u32::MAX)),
                    ..Default::default()
                }
                .into();
                status = true;
                let started = unix_ms();
                let call = pb::Entry {
                    kind: Some(Kind::ToolCall(Box::new(pb::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                        of: Some(u32::try_from(*of).unwrap_or(u32::MAX)),
                        started_at_ms: Some(started),
                        ..Default::default()
                    }))),
                    ..Default::default()
                };
                if let Some(entry) = self.settle(SettledEntry::new(call, None)) {
                    changes.push(Change::Entry(Box::new(entry.to_proto())));
                } else if let Some(entry) = self.started(id, started) {
                    changes.push(Change::Entry(Box::new(entry.to_proto())));
                }
            }
            Event::ToolEnd {
                id,
                output,
                elapsed,
                is_error,
                presentation,
                output_kind,
                metadata,
            } => {
                let (presentation_json, effects) =
                    crate::effects::presentation_to_proto(presentation.as_ref());
                let result = pb::Entry {
                    kind: Some(Kind::ToolResult(Box::new(pb::ToolResult {
                        id: id.clone(),
                        output_kind: output_kind_proto(*output_kind).into(),
                        metadata_json: metadata_json(metadata),
                        is_error: *is_error,
                        elapsed_ms: elapsed.map(|d| d.as_millis() as u64),
                        presentation_json,
                        effects,
                        ..Default::default()
                    }))),
                    ..Default::default()
                };
                if let Some(entry) = self.settle(SettledEntry::new(result, Some(output.clone()))) {
                    changes.push(Change::Entry(Box::new(entry.to_proto())));
                }
                self.status.activity = Default::default();
                status = true;
            }
            Event::Phase(phase) => {
                self.status.phase = self::phase(*phase).into();
                if *phase == Phase::Idle {
                    self.status.activity = Default::default();
                }
                status = true;
            }
            Event::Usage {
                usage,
                elapsed,
                ttft,
                thinking,
            } => {
                self.cost.record(*usage);
                self.measured = true;
                step_usage = Some(pb::StepUsage {
                    reasoning_times: self.thought(thinking),
                    input: usage.input,
                    cached_input: usage.cached_input,
                    cache_write: usage.cache_write,
                    output: usage.output,
                    reasoning: usage.reasoning,
                    elapsed_ms: elapsed.as_millis() as u64,
                    ttft_ms: ttft.map(|d| d.as_millis() as u64),
                    elapsed_ns: Some(elapsed.as_nanos() as u64),
                    ttft_ns: ttft.map(|d| d.as_nanos() as u64),
                    auxiliary: false,
                    ..Default::default()
                });
                status = true;
            }
            Event::AuxiliaryUsage {
                usage,
                elapsed,
                ttft,
            } => {
                self.cost.record_auxiliary(*usage);
                step_usage = Some(pb::StepUsage {
                    input: usage.input,
                    cached_input: usage.cached_input,
                    cache_write: usage.cache_write,
                    output: usage.output,
                    reasoning: usage.reasoning,
                    elapsed_ms: elapsed.as_millis() as u64,
                    ttft_ms: ttft.map(|d| d.as_millis() as u64),
                    elapsed_ns: Some(elapsed.as_nanos() as u64),
                    ttft_ns: ttft.map(|d| d.as_nanos() as u64),
                    auxiliary: true,
                    ..Default::default()
                });
                status = true;
            }
            Event::SettingsChanged(settings) => {
                self.status.provider =
                    crate::provider_identity::to_proto(&settings.provider).into();
                self.status.model = settings.model.clone();
                self.status.effort = settings.effort.clone().unwrap_or_default();
                status = true;
            }
            Event::ActionStarted(_) => status = true,
            Event::ActionFinished {
                action,
                result,
                elapsed,
            } => {
                if matches!(
                    result,
                    Ok(bruh_core::action::Outcome::Compact(
                        bruh_core::compaction::Outcome::Compacted { .. }
                    ))
                ) {
                    // Historical spend survives, but it no longer measures the
                    // active prompt after compaction replaces its history.
                    self.measured = false;
                }
                if let Err(error) = result {
                    changes.push(notice(pb::notice::Level::LEVEL_ERROR, error.clone()));
                }
                action_finished = Some(crate::proto_conv::action_finished_to_proto(
                    action, result, *elapsed,
                ));
                status = true;
            }
            Event::Retry {
                attempt,
                max_retries,
                delay,
                error,
                reset_output,
            } => {
                changes.push(Change::Notice(Box::new(pb::Notice {
                    level: if *reset_output {
                        pb::notice::Level::LEVEL_RETRY
                    } else {
                        pb::notice::Level::LEVEL_INFO
                    }
                    .into(),
                    text: format!(
                        "Retry {attempt}/{max_retries} in {}s: {error}",
                        delay.as_secs_f32()
                    ),
                    retry: pb::RetryNotice {
                        attempt: *attempt,
                        max_retries: *max_retries,
                        delay_ms: delay.as_millis() as u64,
                        error: error.clone(),
                        reset_output: *reset_output,
                        ..Default::default()
                    }
                    .into(),
                    ..Default::default()
                })));
            }
            Event::Notice { source, message } => {
                changes.push(Change::Notice(Box::new(pb::Notice {
                    level: if abandoned {
                        pb::notice::Level::LEVEL_RETRY
                    } else {
                        pb::notice::Level::LEVEL_INFO
                    }
                    .into(),
                    text: format!("{source}: {message}"),
                    source: Some(source.clone()),
                    ..Default::default()
                })));
            }
            Event::StopEvaluated {
                source,
                outcome,
                message,
            } => {
                changes.push(Change::Notice(Box::new(pb::Notice {
                    level: pb::notice::Level::LEVEL_INFO.into(),
                    text: format!("{source} check: {message}"),
                    stop_evaluated: pb::StopEvaluation {
                        source: source.clone(),
                        outcome: crate::proto_conv::stop_outcome_to_proto(*outcome).into(),
                        message: message.clone(),
                        ..Default::default()
                    }
                    .into(),
                    ..Default::default()
                })));
            }
            Event::SessionSwitch(_) => {}
            Event::Progress {
                purpose,
                completed,
                total,
            } => {
                changes.push(Change::Progress(Box::new(pb::ProgressUpdate {
                    purpose: purpose.clone(),
                    completed: *completed as u64,
                    total: *total as u64,
                    ..Default::default()
                })));
            }
            Event::NestedCall {
                id,
                index,
                name,
                args,
                state,
            } => {
                let (finished, is_error, elapsed) = match state {
                    bruh_core::event::NestedState::Started => (false, false, None),
                    bruh_core::event::NestedState::Finished { is_error, elapsed } => {
                        (true, *is_error, *elapsed)
                    }
                };
                changes.push(Change::NestedCall(Box::new(pb::NestedCall {
                    id: id.clone(),
                    index: u32::try_from(*index).unwrap_or(u32::MAX),
                    name: name.clone(),
                    args: args.clone(),
                    finished,
                    is_error,
                    elapsed_ns: elapsed.map(|d| d.as_nanos() as u64),
                    ..Default::default()
                })));
            }
            Event::Repaired(message) => {
                changes.push(Change::Notice(Box::new(pb::Notice {
                    level: pb::notice::Level::LEVEL_INFO.into(),
                    text: message.clone(),
                    repaired: Some(true),
                    ..Default::default()
                })));
            }
            Event::Task {
                id,
                result: Some(result),
                ..
            } if matches!(
                result.presentation,
                Some(bruh_core::tool::ToolPresentation::CodeExecution(_))
            ) =>
            {
                changes.push(notice(
                    if result.is_error { pb::notice::Level::LEVEL_ERROR } else { pb::notice::Level::LEVEL_INFO },
                    format!("Code execution task {id} {} · collect the task to view return, logs and activity", if result.is_error { "failed" } else { "completed" }),
                ));
            }
            Event::Error(message) => changes.push(Change::Notice(Box::new(pb::Notice {
                level: pb::notice::Level::LEVEL_ERROR.into(),
                text: message.clone(),
                core_error: true,
                ..Default::default()
            }))),
            _ => {}
        }
        changes.extend(sealed);
        if status {
            let mut s = self.status();
            s.last_step_usage = step_usage.into();
            s.action_finished = action_finished.into();
            changes.push(Change::Status(Box::new(s)));
        }
        changes
    }
}

/// A status whose step's usage stamped reasoning entries with their times.
fn stamps(change: &Change) -> bool {
    matches!(change, Change::Status(status) if status
        .last_step_usage
        .as_option()
        .is_some_and(|usage| usage.reasoning_times.iter().any(|time| time.ms.is_some())))
}

/// A delivery snapshot as `Watch` carries it; public for a frontend's
/// tests, which build their queue's deliveries as the host does.
#[doc(hidden)]
pub fn delivery(snapshot: &bruh_core::delivery::Snapshot) -> pb::Delivery {
    use bruh_core::delivery::{State, WaitKind};
    pb::Delivery {
        owner: snapshot.owner.clone(),
        generation: snapshot.generation,
        revision: snapshot.revision,
        inputs: snapshot
            .inputs
            .iter()
            .map(|input| pb::DeliveryInput {
                id: input.id,
                generation: input.generation,
                origin: match input.origin {
                    None => pb::message::Origin::ORIGIN_UNSPECIFIED,
                    Some(MessageOrigin::Agent) => pb::message::Origin::ORIGIN_AGENT,
                    Some(MessageOrigin::Runtime) => pb::message::Origin::ORIGIN_RUNTIME,
                    Some(MessageOrigin::Compaction) => pb::message::Origin::ORIGIN_COMPACTION,
                }
                .into(),
                preview: if input.state == State::Queued {
                    input.preview.clone()
                } else {
                    String::new()
                },
                operation_id: input.operation_id,
                state: match input.state {
                    State::Queued => pb::delivery_input::State::STATE_QUEUED,
                    State::Accepted => pb::delivery_input::State::STATE_ACCEPTED,
                    State::Submitted => pb::delivery_input::State::STATE_SUBMITTED,
                    State::Discarded => pb::delivery_input::State::STATE_DISCARDED,
                }
                .into(),
                record: input.record,
                request: input.request,
                reason: input.reason.clone(),
                blocked_by_action: input.blocked_by_action,
                status: snapshot.status(input),
                ..Default::default()
            })
            .collect(),
        waits: snapshot
            .waits
            .iter()
            .map(|wait| pb::DeliveryWait {
                id: wait.id,
                kind: match wait.kind {
                    WaitKind::Preparing => pb::delivery_wait::Kind::KIND_PREPARING,
                    WaitKind::Provider => pb::delivery_wait::Kind::KIND_PROVIDER,
                    WaitKind::Tool => pb::delivery_wait::Kind::KIND_TOOL,
                    WaitKind::Observer => pb::delivery_wait::Kind::KIND_OBSERVER,
                }
                .into(),
                name: wait.name.clone(),
                call_id: wait.call_id.clone(),
                operation_id: wait.operation_id,
                request: wait.request,
                label: wait.label(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn is_retry_boundary(event: &Event) -> bool {
    matches!(
        event,
        Event::Retry {
            reset_output: true,
            ..
        }
    ) || matches!(event, Event::Notice { source, .. } if source == "provider_retry")
}

fn notice(level: pb::notice::Level, text: String) -> Change {
    Change::Notice(Box::new(pb::Notice {
        level: level.into(),
        text,
        ..Default::default()
    }))
}

fn phase(phase: Phase) -> pb::Phase {
    match phase {
        Phase::Idle => pb::Phase::PHASE_IDLE,
        Phase::AwaitingProvider => pb::Phase::PHASE_AWAITING_PROVIDER,
        Phase::RunningTools => pb::Phase::PHASE_RUNNING_TOOLS,
        Phase::CheckingStop => pb::Phase::PHASE_CHECKING_STOP,
    }
}

fn output_kind_proto(kind: bruh_core::tool::OutputKind) -> pb::OutputKind {
    match kind {
        bruh_core::tool::OutputKind::Text => pb::OutputKind::Text,
        bruh_core::tool::OutputKind::Json => pb::OutputKind::Json,
        bruh_core::tool::OutputKind::RawText => pb::OutputKind::RawText,
    }
}

fn metadata_json(metadata: &bruh_core::tool::ResultMetadata) -> Option<String> {
    if metadata.is_empty() {
        None
    } else {
        serde_json::to_string(metadata).ok()
    }
}

/// A cost as the protocol carries it: public for frontends' tests.
#[doc(hidden)]
pub fn cost(cost: &Cost) -> pb::Cost {
    pb::Cost {
        context: cost.context,
        output: cost.output,
        steps: cost.steps,
        fresh_input: cost.fresh_input,
        cached_input: cost.cached_input,
        cache_write: cost.cache_write,
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "conversation_cache_tests.rs"]
mod cache_tests;
#[cfg(test)]
#[path = "conversation_computer_tests.rs"]
mod computer_tests;
#[cfg(test)]
#[path = "conversation_name_tests.rs"]
mod name_tests;
#[cfg(test)]
#[path = "conversation_retry_tests.rs"]
mod retry_tests;

#[cfg(test)]
mod execution_tests {
    use super::*;
    use bruh_core::tool::{CodeExecution, ToolPresentation};

    #[test]
    fn settled_result_keeps_its_shared_body_and_counts_exact_wire_bytes() {
        for len in [0, 1, 120, 127, 128, 16_380, 16_384] {
            let item = Item::ToolResult {
                id: "test".into(),
                output: "x".repeat(len).into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: Some(Duration::from_millis(10)),
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            };
            let Item::ToolResult { output, .. } = &item else {
                unreachable!()
            };
            let mut view = AgentView::with_history("root", [item.clone()]);
            let stored = &mut view.transcript[0];
            assert!(std::ptr::eq(
                output.as_str(),
                stored.body.as_ref().unwrap().as_str()
            ));
            stored.proto.failed_attempt = Some(false);
            let wire = stored.to_proto();
            assert_eq!(stored.encoded_len(), wire.encoded_len() as usize);
            let Some(Kind::ToolResult(result)) = wire.kind else {
                panic!("tool result")
            };
            assert_eq!(result.output, output.as_str());
        }
    }

    #[tokio::test]
    async fn reopened_journal_shares_one_result_body_with_state_and_transcript() {
        use bruh_core::mock::Mock;
        let dir = tempfile::tempdir().unwrap();
        let store = bruh_session_store::LocalStore::new(dir.path()).unwrap();
        let path = dir.path().join("sessions/result.jsonl");
        let mut writer = store
            .create(
                &path,
                &Meta {
                    provider: ProviderId::new("mock", "default"),
                    model: "mock".into(),
                    cwd: dir.path().display().to_string(),
                },
            )
            .unwrap();
        let body = "first line\n\"literal result\"";
        let items = [
            Item::user("start"),
            Item::ToolCall {
                id: "test".into(),
                name: "bash".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "test".into(),
                output: body.into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            },
            Item::assistant("done"),
        ];
        for item in &items {
            writer.append(item).unwrap();
        }
        drop(writer);
        let (writer, loaded) = store.open_and_load(&path).unwrap();
        let SessionRecord::Item(Item::ToolResult {
            output: decoded, ..
        }) = &loaded.records[2]
        else {
            unreachable!()
        };
        let decoded = decoded.clone();
        let mut agent = bruh_core::Agent::new(
            Arc::new(Mock::new(
                serde_json::from_value(serde_json::json!({"steps": []})).unwrap(),
            )),
            bruh_core::tool::Registry::new(),
            bruh_core::tool::ToolCtx {
                cwd: dir.path().to_path_buf(),
            },
        )
        .with_session(writer);
        agent.recover(loaded.records).unwrap();
        let Item::ToolResult {
            output: history, ..
        } = &agent.items()[2]
        else {
            unreachable!()
        };
        assert!(std::ptr::eq(decoded.as_str(), history.as_str()));
        let view = AgentView::with_replayed("root", agent.records(), agent.items());
        let result = &view.transcript[2];
        assert!(std::ptr::eq(
            decoded.as_str(),
            result.body.as_ref().unwrap().as_str()
        ));
        let Some(Kind::ToolResult(shell)) = &result.proto.kind else {
            unreachable!()
        };
        assert!(shell.output.is_empty());
        let snapshot = view.snapshot(usize::MAX);
        let Some(Kind::ToolResult(wire)) = &snapshot.transcript[2].kind else {
            unreachable!()
        };
        assert_eq!(wire.output, body);
    }

    #[test]
    fn typed_result_metadata_survives_live_and_resumed_transport() {
        use bruh_core::tool::{OutputKind, ResultMetadata};
        for output_kind in [OutputKind::RawText, OutputKind::Json, OutputKind::Text] {
            let metadata = ResultMetadata {
                computer: Some("local".into()),
                ..Default::default()
            };
            let output = "[computer:local]\n{\"literal\":true}";
            let mut live = AgentView::new("root");
            live.fold(&Event::ToolEnd {
                id: "read".into(),
                output: output.into(),
                output_kind,
                metadata: Box::new(metadata.clone()),
                is_error: false,
                elapsed: None,
                presentation: None,
            });
            let resumed = entry(&Item::ToolResult {
                id: "read".into(),
                output: output.into(),
                output_kind,
                metadata,
                is_error: false,
                elapsed: None,
                presentation: None,
                synthetic: None,
                images: vec![],
            });
            for entry in [&live.transcript[0].to_proto(), &resumed] {
                let Some(Kind::ToolResult(result)) = &entry.kind else {
                    panic!("tool result")
                };
                assert_eq!(result.output, output);
                assert_eq!(result.output_kind, output_kind_proto(output_kind));
                assert_eq!(
                    result.metadata_json.as_deref(),
                    Some("{\"computer\":\"local\"}")
                );
            }
        }
    }

    #[test]
    fn code_report_enriches_the_settled_result_with_images_exactly_once() {
        let report = ToolPresentation::CodeExecution(Box::new(CodeExecution {
            language: "typescript".into(),
            source: "export default 42;".into(),
            value: Some(serde_json::json!(42)),
            logs: vec!["hello".into()],
            error: None,
            calls: vec![],
            omitted: Default::default(),
            files: Vec::new(),
            commits: Vec::new(),
            pushes: Vec::new(),
            tests: Vec::new(),
            schedules: Vec::new(),
            schedules_omitted: 0,
            skills: Vec::new(),
            skills_omitted: 0,
            messages: Vec::new(),
            messages_omitted: 0,
            activity: None,
        }));
        let mut view = AgentView::new("root");
        view.fold(&Event::ToolEnd {
            id: "script-call".into(),
            output: "literal result".into(),
            is_error: false,
            elapsed: None,
            presentation: Some(report.clone()),
            output_kind: Default::default(),
            metadata: Default::default(),
        });
        let item = Item::ToolResult {
            id: "script-call".into(),
            output: "literal result".into(),
            is_error: false,
            elapsed: None,
            presentation: Some(report),
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            images: vec![bruh_core::item::Image {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }],
        };
        let updates = view.fold(&Event::Item(item.clone()));
        assert_eq!(updates.len(), 1);
        assert!(view.fold(&Event::Item(item)).is_empty());
        assert_eq!(view.transcript.len(), 1);
        let live = view.transcript[0].to_proto();
        let Some(Kind::ToolResult(result)) = &live.kind else {
            panic!("tool result")
        };
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].data, "aGVsbG8=");
        let presentation: serde_json::Value =
            serde_json::from_str(result.presentation_json.as_deref().unwrap()).unwrap();
        assert_eq!(presentation["kind"], "code_execution");
        assert_eq!(presentation["value"], 42);
        assert_eq!(result.output, "literal result");
    }

    /// A call seen live carries when it started by the host's clock, so a
    /// client that opens later counts from there; one that waited behind
    /// others is stamped again when it starts, one replayed is not stamped.
    #[test]
    fn a_live_call_is_stamped_with_when_it_started() {
        let call = |id: &str| Item::ToolCall {
            id: id.into(),
            name: "bash".into(),
            args: "{}".into(),
            opaque: None,
        };
        let stamp = |view: &AgentView, at: usize| match &view.transcript[at].kind {
            Some(Kind::ToolCall(call)) => call.started_at_ms,
            _ => panic!("tool call"),
        };
        let start = |id: &str| Event::ToolStart {
            id: id.into(),
            name: "bash".into(),
            args: "{}".into(),
            of: 1,
        };
        let mut view = AgentView::new("root");
        let before = unix_ms();
        view.fold(&Event::Item(call("a")));
        view.fold(&Event::Item(call("b")));
        let seen = stamp(&view, 0).expect("a live call is stamped");
        assert!(seen >= before && seen <= unix_ms());
        // Started with its response: nothing to enrich.
        let revision = view.revision;
        assert!(
            view.fold(&start("a"))
                .iter()
                .all(|c| !matches!(c, Change::Entry(_)))
        );
        assert_eq!((stamp(&view, 0), view.revision), (Some(seen), revision));
        // Started after waiting behind `a`: stamped again and published.
        if let Some(Kind::ToolCall(call)) = &mut view.transcript[1].proto.kind {
            call.started_at_ms = Some(seen - 5_000);
        }
        let changes = view.fold(&start("b"));
        let published = changes.iter().find_map(|change| match change {
            Change::Entry(entry) => match &entry.kind {
                Some(Kind::ToolCall(call)) => call.started_at_ms,
                _ => None,
            },
            _ => None,
        });
        assert!(published.is_some_and(|at| at >= seen));
        assert_eq!(stamp(&view, 1), published);
        assert_eq!(view.revision, revision + 1);
        let replayed = AgentView::with_history("root", [call("c")]);
        assert_eq!(stamp(&replayed, 0), None);
    }

    /// A result whose presentation was journaled beside it (a skill it
    /// loaded) shows it when replayed from records, as a reopened child or a
    /// root whose agent no longer holds the result after compaction.
    #[test]
    fn replay_shows_a_results_journaled_presentation() {
        let shown = ToolPresentation::Skills(bruh_core::tool::SkillsPresentation {
            loads: vec![bruh_core::tool::SkillLoad {
                id: "/s/one/SKILL.md".into(),
                name: "one".into(),
                description: String::new(),
                directory: "/s/one".into(),
                revision: "0".repeat(64),
                bytes: 3,
                instructions: "abc".into(),
            }],
        });
        let result = |id: &str| {
            SessionRecord::Item(Item::ToolResult {
                id: id.into(),
                output: "Skill one is loaded for this chat.".into(),
                is_error: false,
                elapsed: None,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                images: Vec::new(),
            })
        };
        let records = vec![
            result("load"),
            SessionRecord::Execution(bruh_core::session::ExecutionTrace {
                call_id: "load".into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(shown),
            }),
            result("plain"),
        ];
        let view = AgentView::with_records("child", &records);
        let effects: Vec<usize> = view
            .transcript
            .iter()
            .filter_map(|entry| match &entry.kind {
                Some(Kind::ToolResult(result)) => Some(result.effects.len()),
                _ => None,
            })
            .collect();
        assert_eq!(effects, [1, 0]);
        // The root's rebuilt presentation wins over the journaled one.
        let saved = saved_presentations(&records);
        let rebuilt_shown = ToolPresentation::Skills(Default::default());
        let rebuilt = HashMap::from([("load", &rebuilt_shown)]);
        let SessionRecord::Item(first) = &records[0] else {
            unreachable!()
        };
        let Item::ToolResult { presentation, .. } = presented(first, saved.get(&0), &rebuilt)
        else {
            unreachable!()
        };
        assert_eq!(presentation, Some(rebuilt_shown));
        // A reused call ID: each result shows only what was written with it.
        let reused = vec![
            result("c"),
            SessionRecord::Item(Item::user("next turn")),
            result("c"),
            SessionRecord::Execution(bruh_core::session::ExecutionTrace {
                call_id: "c".into(),
                ..match &records[1] {
                    SessionRecord::Execution(trace) => trace.clone(),
                    _ => unreachable!(),
                }
            }),
        ];
        let mut keys: Vec<_> = saved_presentations(&reused).into_keys().collect();
        keys.sort();
        assert_eq!(keys, [2]);
        // A background script's later audit is not its receipt's.
        let background = vec![
            result("bg"),
            SessionRecord::Item(Item::user("meanwhile")),
            SessionRecord::Execution(bruh_core::session::ExecutionTrace {
                call_id: "bg".into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(ToolPresentation::Skills(Default::default())),
            }),
        ];
        assert!(saved_presentations(&background).is_empty());
        // A journaled presentation is bounded as core bounds a restored one.
        let oversized = vec![
            result("big"),
            SessionRecord::Execution(bruh_core::session::ExecutionTrace {
                call_id: "big".into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(ToolPresentation::Diff(bruh_core::tool::Diff {
                    added: 1,
                    removed: 0,
                    lines: vec![bruh_core::tool::PresentationLine {
                        kind: bruh_core::tool::PresentationKind::Added,
                        text: "x".repeat(700_000),
                        line: Some(1),
                    }],
                    path: None,
                })),
            }),
        ];
        let Some(ToolPresentation::Diff(diff)) = saved_presentations(&oversized).remove(&0) else {
            panic!("no diff")
        };
        assert!(diff.lines[0].text.len() <= bruh_core::tool::PRESENTATION_LINE_BYTES);
    }

    /// Effects reach the settled entry typed; an authoritative item without a
    /// presentation keeps them, and one whose effects changed replaces them.
    #[test]
    fn a_settled_result_keeps_its_effects_until_they_change() {
        let commits: ToolPresentation = serde_json::from_str(include_str!(
            "../../core/src/fixtures/commit-presentation.json"
        ))
        .unwrap();
        let mut view = AgentView::new("root");
        view.fold(&Event::ToolEnd {
            id: "git".into(),
            output: "".into(),
            is_error: false,
            elapsed: None,
            presentation: Some(commits.clone()),
            output_kind: Default::default(),
            metadata: Default::default(),
        });
        let effects = |view: &AgentView| {
            let Some(Kind::ToolResult(result)) = &view.transcript[0].kind else {
                panic!("tool result")
            };
            (result.presentation_json.clone(), result.effects.clone())
        };
        let (json, ended) = effects(&view);
        assert_eq!(ended.len(), 3);
        let item = |presentation, images| Item::ToolResult {
            id: "git".into(),
            output: "".into(),
            is_error: false,
            elapsed: None,
            presentation,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            images,
        };
        let image = vec![bruh_core::item::Image {
            media_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        }];
        assert_eq!(view.fold(&Event::Item(item(None, image.clone()))).len(), 1);
        assert_eq!(effects(&view), (json.clone(), ended.clone()));
        // The same presentation with one commit fewer is a change, though its
        // JSON is the same and it brings no images: only the effects differ.
        let mut fewer = commits;
        let ToolPresentation::Command(command) = &mut fewer else {
            panic!("command")
        };
        command.commits.pop();
        assert_eq!(
            view.fold(&Event::Item(item(Some(fewer), Vec::new()))).len(),
            1
        );
        let (_, settled) = effects(&view);
        assert_eq!(settled.len(), 2);
        assert_eq!(
            settled[1].type_url,
            crate::proto::bruh::web::v1::Push::TYPE_URL
        );
    }
}

/// An item as the browser shows it: attachment manifests and browser activity
/// become cards and provider opaque data stays behind.
pub fn entry(item: &Item) -> pb::Entry {
    stored_entry(item).into_proto()
}

/// How long after its response a call must start before its entry is stamped
/// again with the later time ([`AgentView::started`]).
const QUEUED_MS: u64 = 1_000;

/// Now, in milliseconds since the Unix epoch: when a call started, as
/// `ToolCall.started_at_ms` says it.
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

fn stored_entry(item: &Item) -> SettledEntry {
    let mut body = None;
    let kind = match item {
        Item::Message {
            role, text, origin, ..
        } => {
            let (text, attachments) = if *role == Role::User {
                crate::uploads::display_prompt(text)
            } else {
                (text.clone(), vec![])
            };
            // Only `Send` adds a block, to the human's own message: one an
            // agent passes on is text, not something the human did.
            let (text, activity) = if *role == Role::User && origin.is_none() {
                bruh_browser::live::split_activity(&text)
            } else {
                (text, None)
            };
            // Another agent's or session's: who sent it, as what. The text
            // keeps its header for readers that do not know `sender`.
            let sender = match (role, origin) {
                (Role::User, Some(MessageOrigin::Agent)) => crate::sender::sender(&text),
                _ => None,
            };
            Kind::Message(Box::new(pb::Message {
                role: match role {
                    Role::User => pb::message::Role::ROLE_USER,
                    Role::Assistant => pb::message::Role::ROLE_ASSISTANT,
                }
                .into(),
                text,
                attachments: attachments
                    .into_iter()
                    .map(|a| pb::Attachment {
                        id: a.id,
                        name: a.name,
                        size: a.size,
                        media_type: a.media_type,
                        ..Default::default()
                    })
                    .collect(),
                origin: match origin {
                    None => pb::message::Origin::ORIGIN_UNSPECIFIED,
                    Some(MessageOrigin::Runtime) => pb::message::Origin::ORIGIN_RUNTIME,
                    Some(MessageOrigin::Compaction) => pb::message::Origin::ORIGIN_COMPACTION,
                    Some(MessageOrigin::Agent) => pb::message::Origin::ORIGIN_AGENT,
                }
                .into(),
                browser_activity: activity
                    .map(|activity| pb::BrowserActivity {
                        agent: activity.agent,
                        steps: activity.steps,
                        total: u32::try_from(activity.total).unwrap_or(u32::MAX),
                        ..Default::default()
                    })
                    .into(),
                sender: sender.into(),
                ..Default::default()
            }))
        }
        Item::Reasoning { text, .. } => Kind::Reasoning(Box::new(pb::Reasoning {
            text: text.clone(),
            ..Default::default()
        })),
        Item::ToolCall { id, name, args, .. } => Kind::ToolCall(Box::new(pb::ToolCall {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
            ..Default::default()
        })),
        Item::ToolResult {
            id,
            output,
            is_error,
            elapsed,
            presentation,
            images,
            output_kind,
            metadata,
            synthetic,
        } => {
            let (presentation_json, effects) =
                crate::effects::presentation_to_proto(presentation.as_ref());
            body = Some(output.clone());
            Kind::ToolResult(Box::new(pb::ToolResult {
                id: id.clone(),
                output_kind: output_kind_proto(*output_kind).into(),
                metadata_json: metadata_json(metadata),
                is_error: *is_error,
                elapsed_ms: elapsed.map(|d| d.as_millis() as u64),
                presentation_json,
                effects,
                synthetic: synthetic.map(|s| {
                    match s {
                        bruh_core::item::Synthetic::NeverRan => pb::SyntheticResultKind::NeverRan,
                        bruh_core::item::Synthetic::MayHaveRun => {
                            pb::SyntheticResultKind::MayHaveRun
                        }
                    }
                    .into()
                }),
                images: images
                    .iter()
                    .map(|image| pb::ToolImage {
                        media_type: image.media_type.clone(),
                        data: image.data.clone(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }))
        }
    };
    SettledEntry::new(
        pb::Entry {
            kind: Some(kind),
            ..Default::default()
        },
        body,
    )
}

/// The presentation journaled with each result, by the result's place in
/// `records`: the execution record the agent writes right after it, in the
/// same commit. A later record for the same call ID (a background script's
/// final audit, or a call ID reused in another turn) belongs to another
/// result and is not this one's. Bounded as core bounds a restored one.
fn saved_presentations(
    records: &[SessionRecord],
) -> HashMap<usize, bruh_core::tool::ToolPresentation> {
    let mut saved = HashMap::new();
    for (at, record) in records.iter().enumerate() {
        let SessionRecord::Item(Item::ToolResult { id, .. }) = record else {
            continue;
        };
        if let Some(SessionRecord::Execution(trace)) = records.get(at + 1)
            && trace.call_id == *id
            && let Some(presentation) = &trace.presentation
        {
            saved.insert(at, presentation.clone().bounded());
        }
    }
    saved
}

/// `item`, a result given the presentation `rebuilt` holds for its ID, else
/// the one `saved` with it, when it carries none of its own.
fn presented(
    item: &Item,
    saved: Option<&bruh_core::tool::ToolPresentation>,
    rebuilt: &HashMap<&str, &bruh_core::tool::ToolPresentation>,
) -> Item {
    let mut item = item.clone();
    if let Item::ToolResult {
        id, presentation, ..
    } = &mut item
        && presentation.is_none()
        && let Some(p) = rebuilt.get(id.as_str()).copied().or(saved)
    {
        *presentation = Some(p.clone());
    }
    item
}

fn update(agent: &str, change: Change) -> pb::WatchResponse {
    pb::WatchResponse {
        update: Some(Update::Agent(Box::new(pb::AgentUpdate {
            agent: agent.into(),
            change: Some(change),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

type PreparedConversation = (Arc<dyn SessionStore>, Arc<Vec<SessionRecord>>, String, u64);

/// The provider, model and effort a browser picked, kept beside the journal.
#[derive(Serialize, Deserialize)]
pub(crate) struct SavedSettings {
    #[serde(default)]
    pub provider: Option<ProviderId>,
    pub model: String,
    pub effort: Option<String>,
    /// Set when a terminal created it: how to build it again on reopen.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "saved_options"
    )]
    pub native: Option<pb::ConversationOptions>,
}

/// Read the original on-disk terminal options too. This is a journal-sidecar
/// migration, not an alternate RPC encoding; writes always use the typed options.
fn saved_options<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<pb::ConversationOptions>, D::Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Profile {
        Terminal,
        Browser,
    }
    #[derive(Deserialize)]
    struct Legacy {
        profile: Profile,
        provider: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        #[serde(default)]
        no_context_files: bool,
        #[serde(default)]
        no_skills: bool,
        #[serde(default)]
        project_skills: bool,
        #[serde(default)]
        no_browser: bool,
        browser_profile: Option<String>,
        #[serde(default)]
        no_desktop: bool,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Options {
        Current(pb::ConversationOptions),
        Legacy(Legacy),
    }
    Option::<Options>::deserialize(deserializer)?
        .map(|options| match options {
            Options::Current(options) => Ok(options),
            Options::Legacy(old) => {
                let provider = old
                    .provider
                    .as_deref()
                    .map(str::parse::<ProviderId>)
                    .transpose()
                    .map_err(serde::de::Error::custom)?;
                Ok(pb::ConversationOptions {
                    profile: match old.profile {
                        Profile::Terminal => pb::ConversationProfile::Terminal,
                        Profile::Browser => pb::ConversationProfile::Browser,
                    }
                    .into(),
                    provider: provider
                        .as_ref()
                        .map(crate::provider_identity::to_proto)
                        .into(),
                    model: old.model.unwrap_or_default(),
                    effort: old.effort.unwrap_or_default(),
                    no_context_files: old.no_context_files,
                    no_skills: old.no_skills,
                    project_skills: old.project_skills,
                    no_browser: old.no_browser,
                    browser_profile: old.browser_profile.unwrap_or_default(),
                    no_desktop: old.no_desktop,
                    ..Default::default()
                })
            }
        })
        .transpose()
}

#[cfg(test)]
mod saved_options_tests {
    use super::*;

    #[test]
    fn old_terminal_sidecars_reopen_and_write_typed_options() {
        let old = serde_json::json!({
            "provider": {"type":"mock", "name":"default"},
            "model":"model", "effort":null,
            "native": {
                "profile":"terminal", "provider":"mock/default", "model":null,
                "effort":null, "browser_profile":null, "no_skills":true,
                "no_session":false
            }
        });
        let settings: SavedSettings = serde_json::from_value(old).unwrap();
        let options = settings.native.as_ref().unwrap();
        assert_eq!(
            options.profile.as_known(),
            Some(pb::ConversationProfile::Terminal)
        );
        assert_eq!(options.provider.as_option().unwrap().r#type, "mock");
        assert!(options.no_skills);
        let encoded = serde_json::to_vec(&settings).unwrap();
        let reloaded: SavedSettings = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(reloaded.native, settings.native);
    }
}

fn save_settings(path: PathBuf, settings: SavedSettings) -> Result<()> {
    use std::io::Write;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(&settings)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

/// Where a conversation opened from `header` (a journal's, when there is one)
/// works, its schedules' project, and the selection it resumes with.
fn resumed_as(
    server: &Server,
    header: Option<&Meta>,
    create: Option<PathBuf>,
    settings: Option<&SavedSettings>,
    fork_metadata: Option<&bruh_session_store::ForkMetadata>,
) -> (PathBuf, String, Option<Meta>) {
    let cwd = match header {
        Some(header) => {
            let dir = PathBuf::from(&header.cwd);
            if dir.is_dir() {
                dir
            } else {
                server.options.cwd.clone()
            }
        }
        None => create.unwrap_or_else(|| server.options.cwd.clone()),
    };
    let schedule_project =
        header.map_or_else(|| cwd.display().to_string(), |header| header.cwd.clone());
    let resume_meta = header.map(|header| Meta {
        provider: settings
            .and_then(|s| s.provider.clone())
            .or_else(|| fork_metadata.map(|fork| fork.meta.provider.clone()))
            .unwrap_or_else(|| header.provider.clone()),
        model: settings
            .map(|s| s.model.clone())
            .or_else(|| fork_metadata.map(|fork| fork.meta.model.clone()))
            .unwrap_or_else(|| header.model.clone()),
        cwd: cwd.display().to_string(),
    });
    (cwd, schedule_project, resume_meta)
}

impl Conversation {
    /// Queue the session switch the human chose in `generation` (the
    /// conversation's own numbering; now when `None`): the same server-owned
    /// switch `sessions.switch` runs, at the next idle boundary, refused as
    /// it refuses one (docs/specs/daemon.md § Agent-initiated switching).
    /// Returns the target's label.
    pub(crate) async fn queue_human_switch(
        self: &Arc<Self>,
        server: &Arc<Server>,
        generation: Option<u64>,
        path: &std::path::Path,
    ) -> std::result::Result<String, String> {
        use bruh_core::switching::SessionSwitcher as _;
        let switcher = DaemonSwitcher {
            server: Arc::downgrade(server),
            source_id: self.id.clone(),
            root_scope: self.processes.clone(),
            agents: self.agents.clone(),
        };
        let target_id = bruh_core::switching::session_handle(path);
        let (target, stops) = switcher
            .preflight(Some(&self.path), path, &target_id, false)
            .await?;
        let generation = generation.unwrap_or_else(|| self.inbox.snapshot().generation);
        let request = self
            .inbox
            .queue_switch_for(generation, None, target, None, stops)?;
        Ok(request.target.label())
    }

    /// The directory a conversation's browser profile lives in: the one its
    /// terminal named (`--browser-profile`), or the agents' default.
    pub(crate) fn browser_profile(&self) -> PathBuf {
        self.native
            .as_ref()
            .map(|options| options.browser_profile.as_str())
            .filter(|profile| !profile.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(bruh_browser::profiles::agent_profile)
    }

    /// Open the conversation `id`: resume its journal, or, given the directory
    /// to work in, start an empty one whose journal is written with its first
    /// record.
    /// `native` builds it for an attached terminal (RFC 0028), unless its
    /// settings sidecar already records how it was built.
    pub(crate) async fn open(
        server: &Arc<Server>,
        id: String,
        create: Option<PathBuf>,
        native: Option<pb::ConversationOptions>,
    ) -> Result<Arc<Self>> {
        Self::open_prepared(server, id, create, native, None).await
    }

    /// Install a durable fork without reopening its already leased writer.
    pub(crate) async fn open_fork(
        server: &Arc<Server>,
        id: String,
        forked: bruh_session_store::Forked,
    ) -> Result<Arc<Self>> {
        Self::open_prepared(server, id, None, None, Some(forked)).await
    }

    async fn open_prepared(
        server: &Arc<Server>,
        id: String,
        create: Option<PathBuf>,
        mut native: Option<pb::ConversationOptions>,
        forked: Option<bruh_session_store::Forked>,
    ) -> Result<Arc<Self>> {
        let path = server.path(&id)?;
        // A terminal's conversation on a host that saves none (RFC 0037): a
        // new one gets no journal, and a journal it opens is read, not
        // continued, as `--no-session --resume` reads one in process.
        let ephemeral = forked.is_none() && native.is_some() && server.options.ephemeral;
        let is_new_fork = forked.is_some();
        // A copy a socket client made (a terminal's `--resume` into its
        // `--session`): history to replay, not a turn to continue.
        let copied = server.take_copy(&id);
        let fork_metadata = match &forked {
            Some(forked) => Some(forked.metadata.clone()),
            None if create.is_none() => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || bruh_session_store::fork_metadata(&path))
                    .await??
            }
            None => None,
        };
        // A journal to open (not a new conversation, not a fork in hand) is
        // loaded while its session is built: the build needs only the
        // journal's header, which the catalog knows (RFC 0037 measured the
        // two in series at a third of resuming a long conversation). Without
        // a catalog entry, or with another writer holding it, it is loaded
        // first, as before: a journal in use is refused before anything is
        // set up for it.
        let journal = create.is_none() && forked.is_none();
        let head = if journal {
            let store = server.store.clone();
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                if bruh_session_store::leased(&path) {
                    return None;
                }
                store.metadata(&path).ok().map(|info| info.meta)
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        let load = {
            let store = server.store.clone();
            let path = path.clone();
            let id = id.clone();
            async move {
                if ephemeral {
                    tokio::task::spawn_blocking(move || store.load(&path))
                        .await?
                        .map(|loaded| (None, loaded))
                        .with_context(|| format!("open conversation `{id}`"))
                } else {
                    tokio::task::spawn_blocking(move || store.open_and_load(&path))
                        .await?
                        .map(|(writer, loaded)| (Some(writer), loaded))
                        .with_context(|| format!("open conversation `{id}`"))
                }
            }
        };
        let mut pending = journal.then(|| Box::pin(load));
        let mut loaded: Option<(
            Option<Box<dyn bruh_core::session::SessionWriter>>,
            bruh_core::session::Loaded,
        )> = forked.map(|forked| (Some(forked.writer), forked.loaded));
        if head.is_none()
            && let Some(load) = pending.take()
        {
            loaded = Some(load.await?);
        }
        let header = loaded
            .as_ref()
            .map(|(_, loaded)| loaded.meta.clone())
            .or_else(|| head.clone());
        let settings = if create.is_none() {
            let path = path.with_extension("settings.json");
            tokio::task::spawn_blocking(move || -> Result<Option<SavedSettings>> {
                match std::fs::read(path) {
                    Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error.into()),
                }
            })
            .await??
            .or_else(|| {
                fork_metadata.as_ref().map(|metadata| SavedSettings {
                    provider: Some(metadata.meta.provider.clone()),
                    model: metadata.meta.model.clone(),
                    effort: metadata.provenance.effort.clone(),
                    native: None,
                })
            })
        } else {
            None
        };
        if let Some(saved) = settings.as_ref().and_then(|s| s.native.clone()) {
            native = Some(saved);
        } else if create.is_none()
            && path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("web-"))
        {
            // The browser made it, and it stays the browser's kind of
            // conversation whoever opens it.
            native = None;
        }
        let resumed = |header: Option<&Meta>| {
            resumed_as(
                server,
                header,
                create.clone(),
                settings.as_ref(),
                fork_metadata.as_ref(),
            )
        };
        let (mut cwd, mut schedule_project, mut resume_meta) = resumed(header.as_ref());
        let build = |cwd: PathBuf, resume_meta: Option<Meta>| {
            let native = native.clone();
            async move {
                match (&resume_meta, &native) {
                    (Some(meta), Some(options)) => {
                        server
                            .factory
                            .create_native_for_resume(cwd, meta, options)
                            .await
                    }
                    (Some(meta), None) => {
                        server
                            .factory
                            .create_for_resume(cwd, meta, is_new_fork)
                            .await
                    }
                    (None, Some(options)) => server.factory.create_native(cwd, options).await,
                    (None, None) => server.factory.create(cwd).await,
                }
            }
        };
        let mut session = match pending {
            None => build(cwd.clone(), resume_meta.clone()).await?,
            Some(load) => {
                let (session, journal) =
                    tokio::join!(build(cwd.clone(), resume_meta.clone()), load);
                let mut session = match (session, journal) {
                    (Ok(session), Ok(journal)) => {
                        loaded = Some(journal);
                        session
                    }
                    (Ok(session), Err(error)) => {
                        session.close().await;
                        return Err(error);
                    }
                    (Err(error), _) => return Err(error),
                };
                let journal = loaded.as_ref().expect("the journal just loaded");
                // The catalog said what the journal says, almost always; when
                // it did not, the session is built again for what it does.
                let actual = &journal.1.meta;
                if head.as_ref().is_none_or(|head| {
                    head.provider != actual.provider
                        || head.model != actual.model
                        || head.cwd != actual.cwd
                }) {
                    session.close().await;
                    (cwd, schedule_project, resume_meta) = resumed(Some(actual));
                    session = build(cwd.clone(), resume_meta.clone()).await?;
                }
                session
            }
        };
        // A terminal's conversation keeps its construction across reopen.
        if !ephemeral
            && settings.as_ref().is_none_or(|saved| saved.native.is_none())
            && let Some(options) = &native
        {
            let saved = SavedSettings {
                provider: Some(session.agent.provider_id()),
                model: session.agent.model().to_string(),
                effort: session.agent.effort().map(str::to_owned),
                native: Some(options.clone()),
            };
            let sidecar = path.with_extension("settings.json");
            tokio::task::spawn_blocking(move || save_settings(sidecar, saved)).await??;
        }
        let prepared = (|| -> Result<PreparedConversation> {
            match loaded {
                Some((writer, loaded)) => {
                    ensure!(
                        fork_metadata
                            .as_ref()
                            .is_none_or(
                                |metadata| metadata.provenance.record_count <= loaded.records.len()
                            ),
                        "Fork provenance cutoff exceeds the saved journal history"
                    );
                    let meta = resume_meta
                        .as_ref()
                        .expect("loaded session has effective metadata");
                    if session.agent.provider_id() != meta.provider {
                        session
                            .agent
                            .switch_provider(server.factory.provider(Some(&meta.provider))?)?;
                    }
                    session.agent.switch_model(meta.model.clone())?;
                    if let Some(settings) = &settings {
                        session.agent.set_effort(settings.effort.clone())?;
                    }
                    let agent = std::mem::replace(
                        &mut session.agent,
                        bruh_core::Agent::new(
                            server.factory.provider(None)?,
                            bruh_core::Registry::new(),
                            bruh_core::ToolCtx { cwd: cwd.clone() },
                        ),
                    );
                    session.agent = match writer {
                        Some(writer) => agent.with_session(writer),
                        None => agent,
                    };
                    // Asked before the history moves into the agent: none of
                    // it is copied for this.
                    let unmeasured = fork_metadata.as_ref().is_some_and(|metadata| {
                        !loaded
                            .records
                            .iter()
                            .skip(metadata.provenance.record_count)
                            .any(|record| matches!(record, SessionRecord::Usage(_)))
                    });
                    if is_new_fork || ephemeral || copied {
                        // A fork starts from a copy of history, never from
                        // someone else's running turn; so do any other copy
                        // and a journal read without being continued.
                        session.agent.resume(loaded.records)?;
                    } else {
                        // A turn the last executor was cut off in continues
                        // here (RFC 0035): recovery queued a runtime note, so
                        // the driver below runs it with no client attached.
                        let recovery = session.agent.recover(loaded.records)?;
                        if let Some(reason) = &recovery.gave_up {
                            server.diagnostic(format!("conversation {id}: {reason}"));
                        }
                    }
                    if unmeasured {
                        session.agent.invalidate_context_measurement();
                    }
                    let info = server.store.metadata(&path).ok();
                    let title_revision = info.as_ref().map_or(0, |info| info.revision);
                    let title = info.and_then(|info| info.name).unwrap_or_default();
                    // Replay may durably repair unanswered calls. The initial
                    // view must include those destination-only records too.
                    // The agent's own, shared rather than copied.
                    let records = session.agent.snapshots().capture()?.records;
                    Ok((server.store.clone(), records, title, title_revision))
                }
                None if ephemeral => Ok((server.store.clone(), Arc::default(), String::new(), 0)),
                None => {
                    let meta = Meta {
                        provider: session.agent.provider_id(),
                        model: session.agent.model().into(),
                        cwd: cwd.display().to_string(),
                    };
                    let (writer, store) = bruh_core::session_store::deferred(
                        server.store.clone(),
                        path.clone(),
                        meta,
                    );
                    let agent = std::mem::replace(
                        &mut session.agent,
                        bruh_core::Agent::new(
                            server.factory.provider(None)?,
                            bruh_core::Registry::new(),
                            bruh_core::ToolCtx { cwd: cwd.clone() },
                        ),
                    );
                    session.agent = agent.with_session(Box::new(writer));
                    Ok((store, Arc::default(), String::new(), 0))
                }
            }
        })();
        let (store, records, title, title_revision) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                session.close().await;
                return Err(error);
            }
        };

        session
            .agent
            .set_session_store((!ephemeral).then(|| store.clone()));
        let inbox = session.agent.inbox();
        let setup = async {
            let directory =
                crate::session_messaging::Directory::new(server.options.directory.clone())?;
            if !directory.supports(inbox.recipient().identity()) {
                return Ok((None, None, None));
            }
            let scope = directory.scope(inbox.clone());
            let messaging = directory.register(inbox.recipient()).await?;
            match scope.grant() {
                Ok(messenger) => Ok((
                    Some(scope),
                    Some(messaging),
                    Some(Arc::new(messenger) as Arc<dyn bruh_core::messaging::SessionMessenger>),
                )),
                Err(error) => {
                    messaging.close().await;
                    Err(error)
                }
            }
        }
        .await;
        let (messaging_scope, messaging, messenger) = match setup {
            Ok(setup) => setup,
            Err(error) => {
                server.diagnostic(format!("session messaging unavailable for {id}: {error:#}"));
                (None, None, None)
            }
        };
        let switcher: Arc<dyn bruh_core::switching::SessionSwitcher> = Arc::new(DaemonSwitcher {
            server: Arc::downgrade(server),
            source_id: id.clone(),
            root_scope: session.agent.tasks().scope().clone(),
            agents: session.agents.clone(),
        });
        if let Some(host) = server.factory.execution_host(
            session.agent.inbox(),
            store.clone(),
            messenger,
            Some(switcher),
        ) {
            session
                .agent
                .set_execution_host(crate::schedules::with_schedules(
                    server,
                    host,
                    inbox.clone(),
                    schedule_project.clone(),
                ));
        }

        let mut root = AgentView::with_replayed(bruh_agents::ROOT, &records, session.agent.items());
        root.cost = session.agent.cost();
        root.measured = session.agent.last_input_tokens().is_some();
        root.status.provider =
            crate::provider_identity::to_proto(&session.agent.provider_id()).into();
        root.status.model = session.agent.model().into();
        root.status.effort = session.agent.effort().unwrap_or_default().into();
        root.status.cwd = cwd.display().to_string();
        let context_files: Vec<String> = session
            .agent
            .context_files()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let human_turns = session.agent.human_turns() as u64;

        let inbox = session.agent.inbox();
        // Task transitions reach an attached terminal even between turns.
        let (task_tx, mut task_rx) = bruh_core::event::channel();
        session.agent.report_tasks_to(task_tx);
        let operations = session.agent.tasks().activity();
        let mut task_changes = session.agent.tasks().subscribe_changes();
        let processes = session.agent.tasks().scope().clone();
        let commands = session.agent.commands();
        let snapshots = session.agent.snapshots();
        // The tap first, so nothing an agent does after restoring is missed.
        let agents = session.agents.clone();
        let browsers = session.browsers.clone();
        let secrets = session.secrets.clone();
        let mcp = session.mcp.clone();
        let mcp_changes = mcp.as_ref().map(|mcp| mcp.subscribe());
        // Subscribed before the first look, so an attachment in between is seen.
        let computers = session.computers.clone();
        let computer_changes = computers.as_ref().map(|computers| computers.subscribe());
        root.status.execution = computers
            .as_ref()
            .and_then(|computers| computers.targets().remove(bruh_agents::ROOT))
            .into();
        let events = agents.as_ref().map(|agents| agents.events());
        let (driver, run) = driver::start_owned(std::mem::replace(
            &mut session.agent,
            bruh_core::Agent::new(
                server.factory.provider(None)?,
                bruh_core::Registry::new(),
                bruh_core::ToolCtx { cwd: cwd.clone() },
            ),
        ));
        let suspend = driver.suspender();
        let (updates, _) = broadcast::channel(BACKLOG);
        let conversation = Arc::new(Conversation {
            id,
            path: path.clone(),
            ephemeral,
            store,
            inbox: inbox.clone(),
            operations,
            processes,
            commands,
            snapshots,
            agents: agents.clone(),
            browsers: browsers.clone(),
            secrets: secrets.clone(),
            mcp,
            computers,
            stopper: driver.stopper(),
            suspend: suspend.clone(),
            view: Mutex::new(View {
                title,
                title_revision,
                agents: vec![root],
                turn: None,
                windows: HashMap::new(),
                browsers: Vec::new(),
                secrets: pb::SecretState::default(),
                mcp: mcp_changes.as_ref().map(|changes| changes.borrow().clone()),
                context_files,
                human_turns,
                tasks: bruh_core::task::Tally::default(),
                task_list: Vec::new(),
                session_switch: None,
            }),
            updates,
            seq: Mutex::new(0),
            watchers: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            last_watched: Mutex::new(Instant::now()),
            closing_started: CancellationToken::new(),
            halted: CancellationToken::new(),
            closed: CancellationToken::new(),
            tasks: Mutex::new(Vec::new()),
            server: Arc::downgrade(server),
            native,
            schedule_project,
            messaging: Mutex::new(messaging),
            messaging_scope: Mutex::new(messaging_scope),
            switching: std::sync::atomic::AtomicBool::new(false),
            switch_kill: Mutex::new(None),
            closing: OnceCell::new(),
        });

        // The root's agents live beside its journal; bring back the ones it
        // had, each with its conversation so far.
        if let Some(agents) = &agents {
            agents.attach_root(inbox, (!ephemeral).then_some(path.as_path()));
            let (_, failed) = agents.restore().await;
            for failure in failed {
                server.diagnostic(format!("agents: could not restore {failure}"));
            }
            let restored = load_agents(server, agents, agents.entries()).await;
            conversation.view.lock().unwrap().agents.extend(restored);
            conversation.refresh_agents();
        }
        // Subscribed before the first look, so a change in between is seen;
        // looked at before any task is spawned, so an open abandoned during
        // the look leaves nothing running that `close` could not reach.
        let browsers = match browsers {
            Some(browsers) => {
                let changes = browsers.changes();
                conversation.refresh_browsers(&browsers).await;
                Some((browsers, changes))
            }
            None => None,
        };
        let secrets = match secrets {
            Some(secrets) => {
                let changes = secrets.subscribe();
                conversation.refresh_secrets(&secrets).await;
                Some((secrets, changes))
            }
            None => None,
        };

        let mut messaging_changes = conversation.inbox.subscribe_changes();
        let root_task = {
            let conversation = conversation.clone();
            tokio::spawn(async move {
                let mut driver = driver;
                let closed = conversation.closed.clone();
                let halted = conversation.halted.clone();
                let fold = async {
                    loop {
                        tokio::select! {
                            news = driver.news.recv() => match news {
                                Some(news) => conversation.root_news(news).await,
                                None => break,
                            },
                            _ = halted.cancelled() => break,
                        }
                    }
                    // Dropping the handle ends the loop, stopping a turn.
                    drop(driver);
                };
                let ((), agent) = tokio::join!(fold, run);
                session.agent = agent;
                // An idle loop ends without the turn-time suspension; the
                // journal still must not be written through this agent again.
                if suspend.load(Ordering::SeqCst) && !session.agent.is_suspended() {
                    session.agent.suspend();
                }
                // Halted ahead of a host shutdown: its agents are suspended
                // first, so attaching an empty root cannot stop them.
                if halted.is_cancelled() {
                    closed.cancelled().await;
                }
                if let Some(agents) = &session.agents {
                    agents.attach_root(Inbox::new(), None);
                }
                session.close().await;
            })
        };
        let mut tasks = vec![root_task];
        if conversation.messaging.lock().unwrap().is_some() {
            let owner = Arc::downgrade(&conversation);
            let inbox = conversation.inbox.clone();
            let closed = conversation.closed.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = closed.cancelled() => return,
                        changed = messaging_changes.changed() => if changed.is_err() { return; },
                    }
                    if inbox.recipient().validate().is_err() {
                        let Some(conversation) = owner.upgrade() else {
                            return;
                        };
                        let scope = conversation.messaging_scope.lock().unwrap().take();
                        let messaging = conversation.messaging.lock().unwrap().take();
                        drop(conversation);
                        if let Some(scope) = scope {
                            scope.revoke();
                        }
                        if let Some(messaging) = messaging {
                            messaging.close().await;
                        }
                        return;
                    }
                }
            }));
        }
        {
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                loop {
                    tokio::select! {
                        event = task_rx.recv() => match event {
                            Some(event) => {
                                // Under the view lock, so its tally is never
                                // older than one published before it.
                                let mut view = conversation.view.lock().unwrap();
                                if let Some(task) = crate::proto_conv::task_update_to_proto(&event, &conversation.operations) {
                                    view.tasks = crate::proto_conv::tally_from_proto(task.tally.as_option());
                                    conversation.publish(pb::WatchResponse {
                                        update: Some(Update::Task(Box::new(task))),
                                        ..Default::default()
                                    });
                                }
                            }
                            None => return,
                        },
                        _ = closed.cancelled() => return,
                    }
                }
            }));
        }
        if let Some(mut changes) = computer_changes {
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                loop {
                    tokio::select! {
                        changed = changes.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            conversation.refresh_execution();
                        }
                        _ = closed.cancelled() => return,
                    }
                }
            }));
        }
        {
            // Collecting a result, or delivering it to the model, changes the
            // tally without a transition; a watcher is told.
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                loop {
                    tokio::select! {
                        changed = task_changes.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let mut view = conversation.view.lock().unwrap();
                            let tally = conversation.operations.tally();
                            if tally != view.tasks {
                                view.tasks = tally;
                                conversation.publish(pb::WatchResponse {
                                    update: Some(Update::TaskTally(Box::new(
                                        crate::proto_conv::tally_to_proto(tally),
                                    ))),
                                    ..Default::default()
                                });
                            }
                            let listing = conversation.operations.listing();
                            let shown: Vec<_> = listing
                                .iter()
                                .map(|task| (task.id, task.state, task.ready))
                                .collect();
                            if shown != view.task_list {
                                view.task_list = shown;
                                conversation.publish(pb::WatchResponse {
                                    update: Some(Update::TaskList(Box::new(
                                        crate::proto_conv::task_list_to_proto(&listing),
                                    ))),
                                    ..Default::default()
                                });
                            }
                        }
                        _ = closed.cancelled() => return,
                    }
                }
            }));
        }
        if let Some(agents) = conversation.agents.clone() {
            // What the agents publish to the session panel: the whole panel on
            // every change, which its limits keep small.
            let conversation = conversation.clone();
            let mut changes = agents.panel_changes();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                loop {
                    tokio::select! {
                        changed = changes.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let panel = crate::panel::to_proto(&agents);
                            let _view = conversation.view.lock().unwrap();
                            conversation.publish(pb::WatchResponse {
                                update: Some(Update::Panel(Box::new(panel))),
                                ..Default::default()
                            });
                        }
                        _ = closed.cancelled() => return,
                    }
                }
            }));
        }
        {
            let conversation = conversation.clone();
            let mut changes = conversation.commands.subscribe();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                loop {
                    tokio::select! {
                        changed = changes.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            let catalog = crate::proto_conv::commands_to_proto(&conversation.commands);
                            let _view = conversation.view.lock().unwrap();
                            conversation.publish(pb::WatchResponse {
                                update: Some(Update::Commands(Box::new(catalog))),
                                ..Default::default()
                            });
                        }
                        _ = closed.cancelled() => return,
                    }
                }
            }));
        }
        if let Some((browsers, changes)) = browsers {
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                conversation.watch_browsers(browsers, changes).await;
            }));
        }
        if let Some((secrets, changes)) = secrets {
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                conversation.watch_secrets(secrets, changes).await;
            }));
        }
        if let Some(mut changes) = mcp_changes {
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                loop {
                    tokio::select! {
                        changed = changes.changed() => if changed.is_err() { return },
                        _ = closed.cancelled() => return,
                    }
                    let servers = changes.borrow_and_update().clone();
                    let mut view = conversation.view.lock().unwrap();
                    view.mcp = Some(servers.clone());
                    conversation.publish(pb::WatchResponse {
                        update: Some(Update::Mcp(Box::new(pb::McpServerList {
                            servers: servers.to_vec(),
                            ..Default::default()
                        }))),
                        ..Default::default()
                    });
                }
            }));
        }
        if let (Some(agents), Some(events)) = (agents, events) {
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                conversation.watch_agents(agents, events).await;
            }));
        }
        {
            // A context window may take the provider's model catalog: a CLI
            // process or a network round trip. Opening, and so attaching,
            // does not wait for it; watchers get it as a status change.
            let conversation = conversation.clone();
            tasks.push(tokio::spawn(async move {
                let closed = conversation.closed.clone();
                tokio::select! {
                    () = conversation.refresh_windows() => {},
                    _ = closed.cancelled() => {},
                }
            }));
        }
        *conversation.tasks.lock().unwrap() = tasks;
        Ok(conversation)
    }

    /// A committed publication, independent of the root's current await.
    pub(crate) fn capture(&self) -> Result<bruh_core::snapshot::SessionSnapshot> {
        self.snapshots.capture()
    }

    /// Publish `change` to every watcher. Called with the view locked, so the
    /// order watchers see is the order the view changed in.
    fn publish(&self, mut response: pb::WatchResponse) {
        let mut seq = self.seq.lock().unwrap();
        *seq += 1;
        response.seq = *seq;
        let _ = self.updates.send(Arc::new(response));
    }

    /// The last update sequence published. A request returns it after its
    /// changes are published, so its caller can wait to have seen them.
    pub(crate) fn published(&self) -> u64 {
        *self.seq.lock().unwrap()
    }

    /// Fold what the root's loop says.
    async fn root_news(self: &Arc<Self>, news: News) {
        let mut settings = None;
        let mut model_changed = false;
        let mut name_changed = false;
        {
            let mut view = self.view.lock().unwrap();
            match news {
                News::Started(turn) => {
                    view.turn = Some(turn);
                    let root = &mut view.agents[0];
                    root.status.state = pb::AgentState::AGENT_STATE_RUNNING.into();
                    root.status.running_turn = Some(turn);
                    root.status.last_error.clear();
                    let mut status = root.status();
                    status.inbox = crate::proto_conv::inbox_to_proto(&self.inbox).into();
                    self.publish_inbox();
                    self.publish(update(bruh_agents::ROOT, Change::Status(Box::new(status))));
                }
                News::Event(event) => {
                    name_changed = matches!(
                        &event,
                        Event::ActionFinished {
                            result: Ok(bruh_core::action::Outcome::Name(_)),
                            ..
                        }
                    );
                    if let Event::SessionNameChanged {
                        path,
                        generation,
                        revision,
                        name,
                    } = &event
                        && self.snapshots.capture().is_ok_and(|snapshot| {
                            snapshot.session_path.as_ref() == Some(path)
                                && snapshot.generation == *generation
                        })
                    {
                        self.title_changed(&mut view, name.clone().unwrap_or_default(), *revision);
                    }
                    if let Event::SettingsChanged(s) = &event {
                        settings = Some(SavedSettings {
                            provider: Some(s.provider.clone()),
                            model: s.model.clone(),
                            effort: s.effort.clone(),
                            native: self.native.clone(),
                        });
                        model_changed = true;
                    }
                    if let Event::Item(item) = &event
                        && item.is_human_input()
                    {
                        view.human_turns += 1;
                    }
                    if let Event::ActionFinished {
                        result: Ok(bruh_core::action::Outcome::Directory(dir)),
                        ..
                    } = &event
                    {
                        view.context_files = dir
                            .context_files
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect();
                        view.agents[0].status.cwd = dir.cwd.display().to_string();
                    }
                    let root = &mut view.agents[0];
                    let event = if matches!(event, Event::Delivery(_)) {
                        Event::Delivery(self.inbox.delivery())
                    } else {
                        event
                    };
                    let mut changes = root.fold(&event);
                    if matches!(
                        event,
                        Event::Delivery(_) | Event::ActionStarted(_) | Event::ActionFinished { .. }
                    ) {
                        // Delivery also reports queue/control consumption. Keep
                        // the FIFO current independently of unrelated statuses.
                        self.publish_inbox();
                    }
                    if matches!(
                        event,
                        Event::ActionStarted(_) | Event::ActionFinished { .. }
                    ) {
                        root.status.pending_actions = self.inbox.snapshot().actions.len() as u32;
                    }
                    for change in &mut changes {
                        if let Change::Status(status) = change {
                            status.pending_actions = root.status.pending_actions;
                            status.inbox = crate::proto_conv::inbox_to_proto(&self.inbox).into();
                        }
                    }
                    for change in changes {
                        self.publish(root.update(change));
                    }
                }
                News::Ended(ended) => {
                    view.turn = None;
                    let root = &mut view.agents[0];
                    let mut changes = Vec::new();
                    let interrupted: Vec<pb::Entry> =
                        ended.interrupted.iter().flatten().map(entry).collect();
                    for item in ended.interrupted.iter().flatten() {
                        if let Some(entry) = root.settle(stored_entry(item)) {
                            let entry = entry.to_proto();
                            self.publish(root.update(Change::Entry(Box::new(entry))));
                        }
                    }
                    // Whatever streamed and never settled is not coming.
                    root.text.clear();
                    root.reasoning.clear();
                    root.cost = ended.cost;
                    root.status.state = pb::AgentState::AGENT_STATE_IDLE.into();
                    root.status.running_turn = None;
                    root.status.phase = phase(ended.phase).into();
                    root.status.activity = Default::default();
                    root.status.pending_actions = self.inbox.snapshot().actions.len() as u32;
                    root.status.last_error = ended.error.clone().unwrap_or_default();
                    let reason = match (&ended.interrupted, &ended.error) {
                        (Some(_), _) => pb::turn_ended::Reason::REASON_STOPPED,
                        (None, Some(_)) => pb::turn_ended::Reason::REASON_FAILED,
                        (None, None) => pb::turn_ended::Reason::REASON_COMPLETE,
                    };
                    let mut status = root.status();
                    status.inbox = crate::proto_conv::inbox_to_proto(&self.inbox).into();
                    changes.push(Change::Status(Box::new(status)));
                    changes.push(Change::TurnEnded(Box::new(pb::TurnEnded {
                        reason: reason.into(),
                        error: ended.error.unwrap_or_default(),
                        phase: Some(phase(ended.phase).into()),
                        cost: cost(&ended.cost).into(),
                        interrupted,
                        ..Default::default()
                    })));
                    self.publish_inbox();
                    for change in changes {
                        self.publish(root.update(change));
                    }
                }
                News::Switch(req) => {
                    if let Some(server) = self.server.upgrade() {
                        if let Some(source) = server.hub.live_any(&self.id) {
                            let job_server = server.clone();
                            server.spawn_job(Hub::run_switch(job_server, source, req));
                        } else {
                            self.inbox.unseal_switch();
                        }
                    } else {
                        self.inbox.unseal_switch();
                    }
                }
            }
        }
        if name_changed && let Some(server) = self.server.upgrade() {
            // Manual and generated action names share the browser's title.
            // Read the store's committed revision off the projection lock; a
            // newer rename still wins through title_changed's revision guard.
            let path = self.path.clone();
            let store = server.store.clone();
            if let Ok(Ok(info)) = tokio::task::spawn_blocking(move || store.metadata(&path)).await {
                self.set_title(info.name.unwrap_or_default(), info.revision);
            }
        }
        if let Some(settings) = settings.filter(|_| !self.ephemeral) {
            let path = self.path.with_extension("settings.json");
            let _ = tokio::task::spawn_blocking(move || save_settings(path, settings)).await;
        }
        if model_changed {
            self.refresh_windows().await;
        }
    }

    /// Follow the other agents: their events, and the table's changes.
    async fn watch_agents(
        self: &Arc<Self>,
        agents: bruh_agents::Agents,
        mut events: broadcast::Receiver<(String, Arc<Event>)>,
    ) {
        let mut changed = agents.subscribe();
        loop {
            tokio::select! {
                _ = self.closed.cancelled() => return,
                event = events.recv() => match event {
                    Ok((name, event)) => {
                        // Establish the agent before publishing diagnostics or
                        // entries for it; clients cannot fold unknown agents.
                        if !self.view.lock().unwrap().agents.iter().any(|agent| agent.status.name == name) {
                            self.refresh_agents();
                        }
                        let delivery;
                        let event = if matches!(event.as_ref(), Event::Delivery(_)) {
                            let Some(snapshot) = agents.delivery(&name) else { continue };
                            delivery = Event::Delivery(snapshot);
                            &delivery
                        } else { event.as_ref() };
                        let mut view = self.view.lock().unwrap();
                        let at = match view.agents.iter().position(|a| a.status.name == name) {
                            Some(at) => at,
                            None => {
                                view.agents.push(AgentView::new(&name));
                                view.agents.len() - 1
                            }
                        };
                        let agent = &mut view.agents[at];
                        // The table owns state, phase, activity, step and spend,
                        // and its next change brings them; counting usage here
                        // too would count it twice.
                        if matches!(event, Event::Usage { .. } | Event::AuxiliaryUsage { .. }) {
                            agent.measured |= matches!(event, Event::Usage { .. });
                            continue;
                        }
                        let saved_status = agent.status.clone();
                        let mut changes = agent.fold(event);
                        agent.status = saved_status;
                        changes.retain(|c| !matches!(c, Change::Status(_)));
                        for change in changes {
                            self.publish(agent.update(change));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => self.reload_agents(&agents).await,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                result = changed.changed() => {
                    if result.is_err() {
                        return;
                    }
                    self.refresh_agents();
                    self.refresh_windows().await;
                }
            }
        }
    }

    /// The agents' events outran this conversation: rebuild every agent but
    /// the root from its journal and resynchronize the watchers.
    async fn reload_agents(&self, agents: &bruh_agents::Agents) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let views = load_agents(&server, agents, agents.entries()).await;
        {
            let mut view = self.view.lock().unwrap();
            view.agents.truncate(1);
            view.agents.extend(views);
        }
        self.refresh_agents();
        let view = self.view.lock().unwrap();
        self.publish(pb::WatchResponse {
            update: Some(Update::Snapshot(Box::new(self.snapshot(&view, &[])))),
            ..Default::default()
        });
    }

    /// Bring the other agents' rows in line with the table: new ones appear,
    /// changed ones are republished, deleted ones go, all in tree order.
    fn refresh_agents(&self) {
        let Some(agents) = &self.agents else {
            return;
        };
        let entries = agents.entries();
        let mut targets = self.targets();
        let mut view = self.view.lock().unwrap();
        let View {
            agents: rows,
            windows,
            ..
        } = &mut *view;
        let names: HashSet<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        let removed: Vec<String> = rows[1..]
            .iter()
            .map(|row| row.status.name.clone())
            .filter(|name| !names.contains(name.as_str()))
            .collect();
        let mut ordered = vec![rows.remove(0)];
        let mut others: HashMap<String, AgentView> = rows
            .drain(..)
            .map(|row| (row.status.name.clone(), row))
            .collect();
        let mut changed = Vec::new();
        let mut deliveries = Vec::new();
        for entry in &entries {
            let mut row = others
                .remove(&entry.name)
                .unwrap_or_else(|| AgentView::new(&entry.name));
            let before = row.status();
            let status = &mut row.status;
            status.parent = entry.parent.clone();
            status.depth = entry.depth as u32;
            let (state, reason) = match &entry.state {
                bruh_agents::State::Idle => (pb::AgentState::AGENT_STATE_IDLE, String::new()),
                bruh_agents::State::Running => (pb::AgentState::AGENT_STATE_RUNNING, String::new()),
                bruh_agents::State::Paused(why) => {
                    (pb::AgentState::AGENT_STATE_PAUSED, why.clone())
                }
            };
            status.state = state.into();
            status.paused_reason = reason;
            status.phase = match (&entry.state, &entry.step) {
                (
                    bruh_agents::State::Running,
                    Some((bruh_agents::LiveStep::RunningTools { .. }, _)),
                ) => pb::Phase::PHASE_RUNNING_TOOLS,
                (bruh_agents::State::Running, Some((bruh_agents::LiveStep::CheckingStop, _))) => {
                    pb::Phase::PHASE_CHECKING_STOP
                }
                (bruh_agents::State::Running, _) => pb::Phase::PHASE_AWAITING_PROVIDER,
                _ => pb::Phase::PHASE_IDLE,
            }
            .into();
            status.provider = crate::provider_identity::to_proto(&entry.provider).into();
            status.model = entry.model.clone();
            status.effort = entry.effort.clone().unwrap_or_default();
            status.activity = match &entry.activity {
                Some((tool, args)) => pb::Call {
                    tool: tool.clone(),
                    args: args.clone(),
                    ..Default::default()
                }
                .into(),
                None => Default::default(),
            };
            status.step_elapsed_ms = entry
                .step
                .as_ref()
                .map(|(_, started)| started.elapsed().as_millis() as u64);
            status.live_step = entry
                .step
                .as_ref()
                .map(|(step, _)| crate::proto_conv::live_step_to_proto(step))
                .into();
            status.bg_tasks =
                (entry.bg_tasks > 0).then(|| u32::try_from(entry.bg_tasks).unwrap_or(u32::MAX));
            status.last_error = entry.last_error.clone().unwrap_or_default();
            status.answering = entry.waiting.clone();
            status.held_task = entry.held.as_ref().map(|held| held.task.clone());
            status.held_requests = entry
                .held
                .as_ref()
                .map(|held| held.requests.clone())
                .unwrap_or_default();
            status.cwd = entry.cwd.display().to_string();
            status.tools = entry.tools.clone().unwrap_or_default();
            status.context_window = windows
                .get(&(entry.provider.clone(), entry.model.clone()))
                .copied()
                .flatten();
            status.computer = entry.computer.clone();
            status.execution = targets.remove(&entry.name).into();
            status.turn_elapsed_ms = entry
                .turn
                .map(|(started, _)| started.elapsed().as_millis() as u64);
            status.turn_calls = entry.turn.map(|(_, calls)| calls as u32);
            status.last_reply = entry.last_reply.clone();
            status.turns = Some(entry.turns);
            status.colour = Some(entry.colour as u32);
            status.journal = entry.journal.as_ref().map(|p| p.display().to_string());
            row.cost = entry.cost;
            row.measured |= entry.cost.context > 0;
            if entry.state != bruh_agents::State::Running {
                row.text.clear();
                row.reasoning.clear();
            }
            let after = row.status();
            if after != before || !row_known(&before) {
                changed.push(after);
            }
            if let Some(snapshot) = agents.delivery(&entry.name)
                && let Some(change) = row.delivery(&snapshot)
            {
                deliveries.push((entry.name.clone(), change));
            }
            ordered.push(row);
        }
        *rows = ordered;
        for status in changed {
            let name = status.name.clone();
            self.publish(update(&name, Change::Status(Box::new(status))));
        }
        for (name, change) in deliveries {
            self.publish(update(&name, change));
        }
        if !removed.is_empty() {
            self.publish(pb::WatchResponse {
                update: Some(Update::Removed(Box::new(pb::AgentsRemoved {
                    names: removed,
                    ..Default::default()
                }))),
                ..Default::default()
            });
        }
        // This is an authoritative historical catalog, not just the names
        // removed from the live table. Same-name recreation retains history.
        self.publish(pb::WatchResponse {
            update: Some(Update::DeletedAgents(Box::new(pb::DeletedAgentsUpdate {
                agents: agents
                    .deleted()
                    .iter()
                    .map(crate::proto_conv::deleted_agent_to_proto)
                    .collect(),
                ..Default::default()
            }))),
            ..Default::default()
        });
    }

    /// Every agent attached to a remote computer, by name.
    fn targets(&self) -> HashMap<String, pb::ExecutionTarget> {
        self.computers
            .as_ref()
            .map(|computers| computers.targets())
            .unwrap_or_default()
    }

    /// An agent attached, detached or was pinned, or a computer's connection
    /// changed: republish every agent whose target is not as last published,
    /// the root's included.
    fn refresh_execution(&self) {
        let mut targets = self.targets();
        let mut view = self.view.lock().unwrap();
        for row in &mut view.agents {
            let execution = targets.remove(&row.status.name);
            if row.status.execution.as_option() == execution.as_ref() {
                continue;
            }
            row.status.execution = execution.into();
            let status = row.status();
            let name = status.name.clone();
            self.publish(update(&name, Change::Status(Box::new(status))));
        }
    }

    /// Publish the browsers whenever they change: a launch, a tab, a page
    /// load, control or recording. Titles change without telling anyone, so a
    /// running browser someone is watching is also asked now and then.
    async fn watch_browsers(
        &self,
        catalog: bruh_browser::BrowserCatalog,
        mut changes: tokio::sync::watch::Receiver<u64>,
    ) {
        let mut poll = tokio::time::interval(BROWSER_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // Only a running browser has titles to ask about: without one the
            // poll would wake an idle host every two seconds for nothing. A
            // launch is a change, which comes back here.
            let running = self.view.lock().unwrap().browsers.iter().any(|b| b.running);
            tokio::select! {
                changed = changes.changed() => if changed.is_err() { break },
                _ = poll.tick(), if running => {
                    let watched = self.watchers.load(Ordering::SeqCst) > 0
                        && self.view.lock().unwrap().browsers.iter().any(|b| b.running);
                    if !watched {
                        continue;
                    }
                }
                _ = self.closed.cancelled() => break,
            }
            // A page load is several events; publish once for all of them.
            tokio::select! {
                _ = tokio::time::sleep(BROWSER_SETTLE) => {}
                _ = self.closed.cancelled() => break,
            }
            changes.mark_unchanged();
            self.refresh_browsers(&catalog).await;
        }
    }

    async fn refresh_browsers(&self, catalog: &bruh_browser::BrowserCatalog) {
        let statuses: Vec<pb::BrowserStatus> = catalog
            .statuses()
            .await
            .into_iter()
            .map(crate::proto_conv::browser_status_to_proto)
            .collect();
        let mut view = self.view.lock().unwrap();
        if view.browsers == statuses {
            return;
        }
        view.browsers = statuses.clone();
        self.publish(pb::WatchResponse {
            update: Some(Update::Browsers(Box::new(pb::BrowserList {
                browsers: statuses,
                ..Default::default()
            }))),
            ..Default::default()
        });
    }

    async fn watch_secrets(
        &self,
        secrets: Arc<bruh_secrets::SecretBroker>,
        mut changes: tokio::sync::watch::Receiver<u64>,
    ) {
        loop {
            let sleep_dur = {
                let view = self.view.lock().unwrap();
                let watched = self.watchers.load(Ordering::SeqCst) > 0;
                if watched && !view.secrets.active_leases.is_empty() {
                    let min_ttl = view
                        .secrets
                        .active_leases
                        .iter()
                        .map(|l| l.expires_in_secs)
                        .min()
                        .unwrap_or(10);
                    Some(Duration::from_secs(min_ttl.clamp(1, 10)))
                } else {
                    None
                }
            };
            tokio::select! {
                changed = changes.changed() => if changed.is_err() { break },
                _ = async {
                    match sleep_dur {
                        Some(dur) => tokio::time::sleep(dur).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = self.closed.cancelled() => break,
            }
            changes.mark_unchanged();
            self.refresh_secrets(&secrets).await;
        }
    }

    async fn refresh_secrets(&self, secrets: &bruh_secrets::SecretBroker) {
        let next = crate::proto_conv::secret_state_to_proto(&secrets.state().await);
        let mut view = self.view.lock().unwrap();
        if view.secrets == next {
            return;
        }
        view.secrets = next.clone();
        self.publish(pb::WatchResponse {
            update: Some(Update::Secrets(Box::new(next))),
            ..Default::default()
        });
    }

    /// Act on one of its MCP servers.
    pub(crate) async fn mcp_action(
        &self,
        id: String,
        generation: u64,
        action: pb::McpAction,
    ) -> Result<()> {
        let mcp = self
            .mcp
            .as_ref()
            .context("this conversation has no MCP runtime")?;
        mcp.action(id, generation, action).await
    }

    /// This conversation's secret broker, if configured.
    pub(crate) fn secrets(&self) -> Option<&Arc<bruh_secrets::SecretBroker>> {
        self.secrets.as_ref()
    }

    /// `agent`'s browser (the root's when empty), for the live pane.
    pub(crate) fn browser(&self, agent: &str) -> Result<bruh_browser::LiveBrowser> {
        let agent = if agent.is_empty() {
            bruh_agents::ROOT
        } else {
            agent
        };
        self.browsers
            .as_ref()
            .context("this conversation has no browser")?
            .get(agent)
            .with_context(|| format!("agent `{agent}` has no browser"))
    }

    /// Whether `text` sent to `agent` is a command, which runs instead of
    /// reaching the model. Only the root takes commands.
    pub(crate) fn is_command(&self, agent: &str, text: &str) -> bool {
        (agent.is_empty() || agent == bruh_agents::ROOT) && self.commands.is_command(text)
    }

    /// What the human did in `agent`'s browser and has not yet told it.
    pub(crate) async fn take_browser_activity(
        &self,
        agent: &str,
    ) -> Option<bruh_browser::live::Activity> {
        let agent = if agent.is_empty() {
            bruh_agents::ROOT
        } else {
            agent
        };
        self.browsers.as_ref()?.take_activity(agent).await
    }

    /// Steps whose message was refused go back to wait for the next one.
    pub(crate) fn restore_browser_activity(&self, activity: bruh_browser::live::Activity) {
        if let Some(browsers) = &self.browsers {
            browsers.restore_activity(activity);
        }
    }

    /// Ask providers for the context window of every model in use, once per
    /// model, and republish whoever's changed.
    async fn refresh_windows(&self) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let wanted: Vec<(ProviderId, String)> = {
            let view = self.view.lock().unwrap();
            view.agents
                .iter()
                .filter_map(|a| {
                    a.status.provider.as_option().map(|id| {
                        (
                            crate::provider_identity::from_proto(id),
                            a.status.model.clone(),
                        )
                    })
                })
                .filter(|key| !key.1.is_empty() && !view.windows.contains_key(key))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        for (provider, model) in wanted {
            let window = match server.factory.provider(Some(&provider)) {
                Ok(p) => p.context_window(&model).await,
                Err(_) => None,
            };
            self.view
                .lock()
                .unwrap()
                .windows
                .insert((provider, model), window);
        }
        let mut view = self.view.lock().unwrap();
        let View {
            agents, windows, ..
        } = &mut *view;
        for agent in agents.iter_mut() {
            let window = agent
                .status
                .provider
                .as_option()
                .and_then(|id| {
                    windows.get(&(
                        crate::provider_identity::from_proto(id),
                        agent.status.model.clone(),
                    ))
                })
                .copied()
                .flatten();
            if agent.status.context_window != window {
                agent.status.context_window = window;
                let status = agent.status();
                self.publish(update(
                    &status.name.clone(),
                    Change::Status(Box::new(status)),
                ));
            }
        }
    }

    fn snapshot(&self, view: &View, transcript_cache: &[pb::TranscriptCursor]) -> pb::Snapshot {
        pb::Snapshot {
            conversation_id: self.id.clone(),
            title: view.title.clone(),
            title_revision: view.title_revision,
            agents: view
                .agents
                .iter()
                .map(|agent| {
                    let budget = if agent.status.name == bruh_agents::ROOT {
                        crate::window::ROOT_BUDGET
                    } else {
                        crate::window::AGENT_BUDGET
                    };
                    let cursor = transcript_cache
                        .iter()
                        .find(|cursor| cursor.agent == agent.status.name);
                    let mut snapshot = match cursor {
                        Some(cursor) => agent.snapshot_with_cache(budget, Some(cursor)),
                        None => agent.snapshot(budget),
                    };
                    let live = if agent.status.name == bruh_agents::ROOT {
                        Some(self.inbox.delivery())
                    } else {
                        self.agents
                            .as_ref()
                            .and_then(|agents| agents.delivery(&agent.status.name))
                    };
                    if let Some(live) = live {
                        snapshot.delivery = delivery(&live).into();
                    }
                    snapshot
                })
                .collect(),
            browsers: pb::BrowserList {
                browsers: view.browsers.clone(),
                ..Default::default()
            }
            .into(),
            context_files: view.context_files.clone(),
            human_turns: Some(view.human_turns),
            running_turn: view.turn,
            session_path: (!self.ephemeral).then(|| self.path.display().to_string()),
            inbox: crate::proto_conv::inbox_to_proto(&self.inbox).into(),
            tasks: crate::proto_conv::tally_to_proto(self.operations.tally()).into(),
            task_list: crate::proto_conv::task_list_to_proto(&self.operations.listing()).into(),
            commands: crate::proto_conv::commands_to_proto(&self.commands).into(),
            deleted_agents: self
                .agents
                .as_ref()
                .map(|a| {
                    a.deleted()
                        .iter()
                        .map(crate::proto_conv::deleted_agent_to_proto)
                        .collect()
                })
                .unwrap_or_default(),
            secrets: view.secrets.clone().into(),
            secrets_enabled: Some(self.secrets.is_some()),
            mcp: view
                .mcp
                .as_ref()
                .map(|servers| pb::McpServerList {
                    servers: servers.to_vec(),
                    ..Default::default()
                })
                .into(),
            session_switch: view.session_switch.clone().into(),
            panel: self.agents.as_ref().map(crate::panel::to_proto).into(),
            ..Default::default()
        }
    }

    /// A snapshot and every change after it, with no gap and no repeat.
    pub(crate) fn watch(
        self: &Arc<Self>,
    ) -> (pb::Snapshot, broadcast::Receiver<Arc<pb::WatchResponse>>) {
        self.watch_with_cache(&[])
    }

    /// Only the initial Watch snapshot may join a requested cached interval.
    pub(crate) fn watch_with_cache(
        self: &Arc<Self>,
        transcript_cache: &[pb::TranscriptCursor],
    ) -> (pb::Snapshot, broadcast::Receiver<Arc<pb::WatchResponse>>) {
        let view = self.view.lock().unwrap();
        // Under the publication lock: nothing is published between the
        // sequence this snapshot claims and the subscription.
        let seq = self.seq.lock().unwrap();
        let mut snapshot = self.snapshot(&view, transcript_cache);
        snapshot.seq = Some(*seq);
        (snapshot, self.updates.subscribe())
    }

    /// Settled entries of `agent` (the root when empty) from before index
    /// `before`, oldest first, and the index of the first; `None` when `epoch`
    /// is not that agent's transcript, or `before` is not in it.
    pub(crate) fn transcript(
        &self,
        agent: &str,
        before: u64,
        epoch: u64,
    ) -> Option<(Vec<pb::Entry>, u64)> {
        let agent = if agent.is_empty() {
            bruh_agents::ROOT
        } else {
            agent
        };
        let view = self.view.lock().unwrap();
        let agent = view.agents.iter().find(|a| a.status.name == agent)?;
        let before = usize::try_from(before).ok()?;
        if agent.epoch != epoch || before > agent.transcript.len() {
            return None;
        }
        let (entries, start) = agent.page(before);
        Some((entries, start as u64))
    }

    /// Counts a watcher until the guard is dropped.
    pub(crate) fn watcher(self: &Arc<Self>) -> WatcherGuard {
        self.watchers.fetch_add(1, Ordering::SeqCst);
        WatcherGuard(self.clone())
    }

    /// The root's visible task `id`'s output, while it is kept.
    pub(crate) fn task_output(&self, id: u64) -> Option<Arc<bruh_core::task::output::Output>> {
        self.operations.output(id)
    }

    pub(crate) fn is_ephemeral(&self) -> bool {
        self.ephemeral
    }

    pub(crate) fn generation(&self) -> u64 {
        self.inbox.snapshot().generation
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing_started.is_cancelled() || self.closed.is_cancelled()
    }

    pub(crate) fn is_switching(&self) -> bool {
        self.switching.load(Ordering::Acquire)
    }

    pub(crate) fn force_switch(&self) -> bool {
        if let Some(tx) = self.switch_kill.lock().unwrap().as_ref() {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    fn publish_switch(&self, state: pb::SessionSwitch) {
        let mut view = self.view.lock().unwrap();
        view.session_switch = Some(state.clone());
        self.publish(pb::WatchResponse {
            update: Some(Update::SessionSwitch(Box::new(state))),
            ..Default::default()
        });
    }

    fn clear_switch(&self) {
        self.view.lock().unwrap().session_switch = None;
    }

    fn fail_switch(&self, target_label: &str, reason: &str) {
        self.publish_switch(pb::SessionSwitch {
            state: pb::SessionSwitchState::SESSION_SWITCH_STATE_FAILED.into(),
            target_label: target_label.to_owned(),
            error: reason.to_owned(),
            ..Default::default()
        });
        self.clear_switch();
        self.publish(update(
            bruh_agents::ROOT,
            Change::Notice(Box::new(pb::Notice {
                level: pb::notice::Level::LEVEL_ERROR.into(),
                text: format!("switch to {target_label} failed: {reason}"),
                source: Some("switch".into()),
                ..Default::default()
            })),
        ));
        self.inbox.unseal_switch();
    }

    pub(crate) fn mark_closing(&self) {
        self.closing_started.cancel();
    }

    pub(crate) fn closing_cancelled(&self) -> tokio_util::sync::WaitForCancellationFuture<'_> {
        self.closing_started.cancelled()
    }

    fn request_lease(self: &Arc<Self>) -> ConversationLease {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        ConversationLease(self.clone())
    }

    /// Input from the human for `agent` (the root when empty).
    pub(crate) async fn send(
        &self,
        agent: &str,
        text: String,
        command_only: bool,
    ) -> Result<Option<(String, Option<bruh_core::plugin::CommandTable>)>> {
        ensure!(!self.is_closing(), "conversation is closed");
        ensure!(!self.is_switching(), "conversation is switching");
        if let Some(agents) = &self.agents {
            agents.human_input();
        }
        if agent.is_empty() || agent == bruh_agents::ROOT {
            let prepared = self.commands.prepare(&text)?;
            let mut view = self.view.lock().unwrap();
            ensure!(!self.is_closing(), "conversation is closed");
            ensure!(!self.is_switching(), "conversation is switching");
            let reply = match prepared {
                Some(output) => {
                    if !command_only && !output.message.is_empty() {
                        self.publish(update(
                            bruh_agents::ROOT,
                            Change::Notice(Box::new(pb::Notice {
                                level: pb::notice::Level::LEVEL_INFO.into(),
                                text: format!("command: {}", output.message),
                                source: Some("command".into()),
                                ..Default::default()
                            })),
                        ));
                    }
                    if let Some(input) = output.input {
                        self.inbox.push_plugin(input);
                    }
                    if let Some(control) = output.control {
                        self.inbox.push_control(control);
                    }
                    Some((output.message, output.table))
                }
                None if command_only => anyhow::bail!("`{text}` is not a command"),
                None => {
                    self.inbox.push_user(text);
                    None
                }
            };
            self.publish_inbox();
            if let Some(change) = view.agents[0].delivery(&self.inbox.delivery()) {
                self.publish(update(bruh_agents::ROOT, change));
            }
            Ok(reply)
        } else {
            ensure!(!command_only, "only the root runs colon commands");
            let agents = self
                .agents
                .as_ref()
                .context("this conversation has no agents")?;
            agents.from_human(agent, &text)?;
            Ok(None)
        }
    }

    fn publish_inbox(&self) {
        self.publish(pb::WatchResponse {
            update: Some(Update::Inbox(Box::new(crate::proto_conv::inbox_to_proto(
                &self.inbox,
            )))),
            ..Default::default()
        });
    }

    pub(crate) fn set_title(&self, title: String, revision: u64) {
        let mut view = self.view.lock().unwrap();
        self.title_changed(&mut view, title, revision);
    }

    fn title_changed(&self, view: &mut View, title: String, revision: u64) {
        if revision <= view.title_revision {
            return;
        }
        view.title = title.clone();
        view.title_revision = revision;
        self.publish(pb::WatchResponse {
            update: Some(Update::Title(Box::new(pb::Title {
                title,
                revision,
                ..Default::default()
            }))),
            ..Default::default()
        });
    }

    pub(crate) fn cancel_maintenance(&self) {
        self.stopper.cancel_maintenance();
    }

    pub(crate) fn stop(&self, agent: &str, turn: Option<u64>) -> Result<()> {
        if agent.is_empty() || agent == bruh_agents::ROOT {
            if let Some(turn) = turn.or_else(|| self.view.lock().unwrap().turn) {
                self.stopper.stop(turn);
            } else {
                self.stopper.cancel_maintenance();
            }
            Ok(())
        } else {
            // Agents::stop is intentionally unnumbered. Reject a guard it
            // cannot honor rather than cancelling a newer child turn.
            ensure!(
                turn.is_none(),
                "Turn-numbered stops are only supported for the root agent"
            );
            let agents = self
                .agents
                .as_ref()
                .context("this conversation has no agents")?;
            agents.stop(None, agent)
        }
    }

    pub(crate) fn configure(
        &self,
        provider: ProviderId,
        model: String,
        effort: Option<String>,
    ) -> Result<()> {
        let mut view = self.view.lock().unwrap();
        ensure!(!self.is_closing(), "conversation is closed");
        ensure!(!self.is_switching(), "conversation is switching");
        self.inbox.push_action(bruh_core::action::Action::Select {
            provider,
            model,
            effort,
        });
        self.pending_changed_locked(&mut view);
        Ok(())
    }

    pub(crate) fn compact(&self) -> Result<()> {
        let mut view = self.view.lock().unwrap();
        ensure!(!self.is_closing(), "conversation is closed");
        ensure!(!self.is_switching(), "conversation is switching");
        self.inbox.push_action(bruh_core::action::Action::Compact);
        self.pending_changed_locked(&mut view);
        Ok(())
    }

    fn pending_changed_locked(&self, view: &mut View) {
        let root = &mut view.agents[0];
        root.status.pending_actions = self.inbox.snapshot().actions.len() as u32;
        let mut status = root.status();
        status.inbox = crate::proto_conv::inbox_to_proto(&self.inbox).into();
        self.publish_inbox();
        self.publish(update(bruh_agents::ROOT, Change::Status(Box::new(status))));
    }

    pub(crate) fn delete_agent(&self, name: &str) -> Result<Vec<String>> {
        ensure!(
            !name.is_empty() && name != bruh_agents::ROOT,
            "the root cannot be deleted"
        );
        let agents = self
            .agents
            .as_ref()
            .context("this conversation has no agents")?;
        agents.delete(None, name)
    }

    pub(crate) fn queue(
        &self,
        action: bruh_core::action::Action,
        generation: Option<u64>,
    ) -> Result<Option<u64>> {
        let mut view = self.view.lock().unwrap();
        ensure!(!self.is_closing(), "conversation is closed");
        ensure!(!self.is_switching(), "conversation is switching");
        let id = match generation {
            Some(generation) => self.inbox.push_action_for(generation, action),
            None => Some(self.inbox.push_action(action)),
        };
        self.pending_changed_locked(&mut view);
        Ok(id)
    }

    pub(crate) fn observe_effort_options(
        &self,
        provider: &ProviderId,
        model: &str,
        options: bruh_core::provider::EffortOptions,
    ) {
        self.inbox.observe_effort_options(provider, model, options);
        let _view = self.view.lock().unwrap();
        self.publish_inbox();
    }

    pub(crate) fn human_input(&self) {
        if let Some(agents) = &self.agents {
            agents.human_input();
        }
    }

    /// Nobody is watching, nothing is running, and nobody has looked for a
    /// while.
    pub(crate) fn idle_for(&self, idle: Duration) -> bool {
        if self.watchers.load(Ordering::SeqCst) > 0 || self.in_flight.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let view = self.view.lock().unwrap();
        let running = view
            .agents
            .iter()
            .any(|a| a.status.state.as_known() == Some(pb::AgentState::AGENT_STATE_RUNNING));
        !running
            && !self.operations.has_work()
            && !self.agents.as_ref().is_some_and(|agents| agents.has_work())
            && self.last_watched.lock().unwrap().elapsed() >= idle
            && self.inbox.is_empty()
    }

    pub(crate) fn messaging_recipient(&self) -> bruh_core::messaging::Recipient {
        self.inbox.recipient()
    }

    pub(crate) fn agents(&self) -> Option<&bruh_agents::Agents> {
        self.agents.as_ref()
    }

    /// Stop everything it runs and release its resources.
    ///
    /// Gracefully first: every process the root and its agents own gets
    /// `SIGTERM` and a grace while the operations that started them still run
    /// to reap them, then `SIGKILL`; the agents end. Only then is the root's
    /// loop stopped, which cancels its turn and drops what is left.
    pub(crate) async fn close(&self) {
        self.close_as(false).await;
    }

    /// Request suspension of this conversation's root turn. The host does this
    /// for every root before starting the individual closes; each close handles
    /// its own child agents.
    pub(crate) fn halt_for_suspend(&self) {
        self.mark_closing();
        self.suspend.store(true, Ordering::SeqCst);
        self.halted.cancel();
    }

    /// Close, or with `suspend` close for a host shutdown (RFC 0035): the
    /// turn the root is running is suspended, not stopped. Only `Suspended` is
    /// recorded (the next resume is a hand-off, not a crash attempt), so its
    /// journal still says it is running and the next executor continues it. What the turn started still dies with the host, at the
    /// same grace; recovery answers such calls as lost or runs them again.
    async fn close_as(&self, suspend: bool) {
        self.mark_closing();
        self.closing
            .get_or_init(|| async {
                self.mark_closing();
                {
                    // Synchronize with synchronous inbox pushes under `view`.
                    let _barrier = self.view.lock().unwrap();
                }
                let grace = bruh_core::process::GRACE;
                if suspend {
                    // The root's loop ends first, so no process dying under
                    // the turn lets it record a result or move on. Its
                    // processes get their grace when the session closes.
                    self.halt_for_suspend();
                    if let Some(agents) = &self.agents {
                        suspend_agents(agents, grace).await;
                    }
                } else {
                    match &self.agents {
                        Some(agents) => {
                            tokio::join!(self.processes.terminate(grace), agents.shutdown(grace));
                        }
                        None => self.processes.terminate(grace).await,
                    }
                }
                self.halted.cancel();
                self.closed.cancel();
                // The root's task closes the session, under deadlines of its
                // own. The watchers hold nothing that needs a graceful end:
                // one still in a branch (a provider's context window, a
                // browser's status) once `TASKS_DEADLINE` has passed is
                // aborted.
                let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap()).into_iter();
                let root = tasks.next();
                let ((), watchers) = tokio::join!(
                    async {
                        if let Some(root) = root {
                            let _ = root.await;
                        }
                    },
                    join_or_abort(tasks.collect(), TASKS_DEADLINE),
                );
                if let Some(scope) = self.messaging_scope.lock().unwrap().take() {
                    scope.revoke();
                }
                let messaging = self.messaging.lock().unwrap().take();
                let messaging = match messaging {
                    Some(messaging) => !messaging.close_within(TASKS_DEADLINE).await,
                    None => false,
                };
                let unfinished = Unfinished {
                    watchers,
                    messaging,
                };
                if unfinished != Unfinished::default()
                    && let Some(server) = self.server.upgrade()
                {
                    server.diagnostic(format!(
                        "conversation {}: its close aborted {} watcher(s){} after {:?}",
                        self.id,
                        unfinished.watchers,
                        if unfinished.messaging {
                            " and its session messaging"
                        } else {
                            ""
                        },
                        TASKS_DEADLINE,
                    ));
                }
                unfinished
            })
            .await;
    }

    /// What its close had to abort, once it has closed.
    #[cfg(test)]
    pub(crate) fn unfinished(&self) -> Option<Unfinished> {
        self.closing.get().copied()
    }
}

/// How long a conversation's close waits for its watchers, and then for its
/// session messaging, before aborting what has not ended.
pub(crate) const TASKS_DEADLINE: Duration = bruh_core::process::GRACE;

/// What a conversation's close aborted because it had not ended by
/// [`TASKS_DEADLINE`]: how many watchers, and whether the messaging server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Unfinished {
    pub(crate) watchers: usize,
    pub(crate) messaging: bool,
}

/// Join every task within `deadline`; abort the ones still running then and
/// return how many there were.
async fn join_or_abort(tasks: Vec<tokio::task::JoinHandle<()>>, deadline: Duration) -> usize {
    let until = tokio::time::Instant::now() + deadline;
    let mut unfinished = 0;
    for mut task in tasks {
        if tokio::time::timeout_at(until, &mut task).await.is_err() {
            task.abort();
            unfinished += 1;
        }
    }
    unfinished
}

pub(crate) struct WatcherGuard(Arc<Conversation>);

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.0.watchers.fetch_sub(1, Ordering::SeqCst);
        *self.0.last_watched.lock().unwrap() = Instant::now();
    }
}

/// Pins a live conversation against idle reaping while an RPC uses it.
pub(crate) struct ConversationLease(Arc<Conversation>);

impl ConversationLease {
    pub(crate) fn watcher(&self) -> WatcherGuard {
        self.0.watcher()
    }

    pub(crate) fn conversation(&self) -> Arc<Conversation> {
        self.0.clone()
    }

    pub(crate) fn into_arc(self) -> Arc<Conversation> {
        self.0.clone()
    }
}

impl std::ops::Deref for ConversationLease {
    type Target = Conversation;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ConversationLease {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
        *self.0.last_watched.lock().unwrap() = Instant::now();
    }
}

/// Suspend the conversation's agents for a host shutdown (RFC 0035): their
/// running turns and owed replies stay in their journals for the next host.
async fn suspend_agents(agents: &bruh_agents::Agents, grace: Duration) {
    agents.suspend(grace).await;
}

/// Every agent's view as its journal has it, in `entries` order. A few
/// journals are read at once: each read is parallel already, but a small one
/// cannot use every thread.
///
/// An open agent's history is the one its journal holds, already in memory:
/// that is read rather than the journal.
async fn load_agents(
    server: &Arc<Server>,
    agents: &bruh_agents::Agents,
    entries: Vec<bruh_agents::Entry>,
) -> Vec<AgentView> {
    use futures_util::StreamExt;
    futures_util::stream::iter(entries)
        .map(|entry| async move {
            let held = entry
                .journal
                .as_ref()
                .and_then(|_| agents.records(&entry.name));
            match held {
                Some(records) => agent_view(&entry.name, &records),
                None => load_agent(server, &entry).await,
            }
        })
        .buffered(4)
        .collect()
        .await
}

/// An agent's view as its journal has it.
async fn load_agent(server: &Arc<Server>, entry: &bruh_agents::Entry) -> AgentView {
    let loaded = match &entry.journal {
        Some(journal) => {
            let store = server.store.clone();
            let journal = journal.clone();
            tokio::task::spawn_blocking(move || store.load(&journal))
                .await
                .ok()
                .and_then(Result::ok)
        }
        None => None,
    };
    match loaded {
        Some(loaded) => agent_view(&entry.name, &loaded.records),
        None => AgentView::new(&entry.name),
    }
}

/// An agent's view of `records`, its history: measured once any request,
/// main or auxiliary, reported usage (as `Loaded::usage` counts them).
fn agent_view(name: &str, records: &[SessionRecord]) -> AgentView {
    let mut view = AgentView::with_records(name, records);
    view.measured = records.iter().any(|record| {
        matches!(
            record,
            SessionRecord::Usage(_) | SessionRecord::AuxiliaryUsage(_)
        )
    });
    view
}

fn row_known(status: &pb::AgentStatus) -> bool {
    !status.parent.is_empty()
}

#[derive(Clone)]
struct DaemonSwitcher {
    server: std::sync::Weak<Server>,
    source_id: String,
    root_scope: bruh_core::process::Scope,
    agents: Option<bruh_agents::Agents>,
}

#[async_trait::async_trait]
impl bruh_core::switching::SessionSwitcher for DaemonSwitcher {
    async fn preflight(
        &self,
        _source_path: Option<&std::path::Path>,
        target_path: &std::path::Path,
        target_id: &str,
        _has_handoff: bool,
    ) -> std::result::Result<
        (
            bruh_core::switching::SwitchTarget,
            bruh_core::switching::SwitchStops,
        ),
        String,
    > {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "server is shutting down".to_string())?;
        let target_conv_id = server
            .id_for(target_path)
            .map_err(|e| format!("unauthorized: {e}"))?;
        if target_conv_id == self.source_id {
            return Err("self: already in that session".into());
        }
        if let Some(existing) = server.hub.live_any(&target_conv_id)
            && (existing.is_closing() || existing.is_switching())
        {
            return Err("busy: target session is currently closing or switching".into());
        }
        let store = server.store.clone();
        let path = target_path.to_path_buf();
        let (info, saved_settings, fork_meta) = tokio::task::spawn_blocking(move || {
            let info = store.metadata(&path).map_err(|e| format!("missing: {e}"))?;
            let settings_path = path.with_extension("settings.json");
            let saved_settings = match std::fs::read(&settings_path) {
                Ok(bytes) => serde_json::from_slice::<SavedSettings>(&bytes).ok(),
                Err(_) => None,
            };
            let fork_meta = bruh_session_store::fork_metadata(&path).ok().flatten();
            Ok::<_, String>((info, saved_settings, fork_meta))
        })
        .await
        .map_err(|e| e.to_string())??;
        let cwd = PathBuf::from(&info.meta.cwd);
        if !cwd.is_dir() {
            return Err(format!(
                "invalid_cwd: target session working directory does not exist ({})",
                info.meta.cwd
            ));
        }
        let provider = saved_settings
            .as_ref()
            .and_then(|s| s.provider.clone())
            .or_else(|| fork_meta.as_ref().map(|f| f.meta.provider.clone()))
            .unwrap_or(info.meta.provider);
        let model = saved_settings
            .as_ref()
            .map(|s| s.model.clone())
            .or_else(|| fork_meta.as_ref().map(|f| f.meta.model.clone()))
            .unwrap_or(info.meta.model);
        let p = server
            .factory
            .provider(Some(&provider))
            .map_err(|e| format!("provider_unavailable: {e}"))?;
        p.ready()
            .map_err(|e| format!("provider_unavailable: {e}"))?;
        let processes = self.root_scope.group_count()
            + self.agents.as_ref().map_or(0, |a| a.active_process_count());
        let active_agents = self.agents.as_ref().map_or(0, |a| a.active_count());
        Ok((
            bruh_core::switching::SwitchTarget {
                id: target_id.to_owned(),
                path: target_path.to_path_buf(),
                name: info.name,
                provider,
                model,
                project: info.meta.cwd,
            },
            bruh_core::switching::SwitchStops {
                processes,
                active_agents,
            },
        ))
    }

    fn snapshot(&self) -> Option<Arc<dyn bruh_core::switching::SessionSwitcher>> {
        Some(Arc::new(self.clone()))
    }
}

/// Short-lived redirect tombstone TTL so lagged/reconnecting watchers follow
/// a completed switch instead of resurrecting the outgoing session from disk.
const REDIRECT_TTL: Duration = Duration::from_secs(5);

/// The live conversations, by id. Opening one twice at once opens it once.
#[derive(Default)]
pub(crate) struct Hub {
    live: Mutex<HashMap<String, Arc<OnceCell<Arc<Conversation>>>>>,
    switch_lock: tokio::sync::Mutex<()>,
    redirects: Mutex<HashMap<String, (String, String, Instant)>>,
}

impl Hub {
    /// The live conversation `id`, opening it if need be, pinned against idle
    /// reaping until the returned lease is dropped.
    pub(crate) async fn acquire(
        &self,
        server: &Arc<Server>,
        id: &str,
    ) -> Result<ConversationLease> {
        crate::valid_id(id)?;
        self.acquire_or_with(server, id.to_string(), None, None)
            .await
    }

    /// The live conversation `id`, opening it if need be.
    pub(crate) async fn get(&self, server: &Arc<Server>, id: &str) -> Result<Arc<Conversation>> {
        self.acquire(server, id)
            .await
            .map(ConversationLease::into_arc)
    }

    /// A new conversation working in `cwd`, the server's when `None`; live
    /// at once, its journal is materialized when preparing its first turn
    /// or when explicitly asked to keep it (for instance by naming it).
    pub(crate) async fn create(
        &self,
        server: &Arc<Server>,
        cwd: Option<PathBuf>,
    ) -> Result<Arc<Conversation>> {
        let cwd = cwd.unwrap_or_else(|| server.options.cwd.clone());
        self.get_or(server, uuid::Uuid::new_v4().to_string(), Some(cwd))
            .await
    }

    pub(crate) async fn create_scheduled(
        &self,
        server: &Arc<Server>,
        id: String,
        cwd: PathBuf,
    ) -> Result<ConversationLease> {
        self.acquire_or_with(server, id, Some(cwd), None).await
    }

    /// A new conversation for an attached terminal, built as `options` say.
    pub(crate) async fn create_native(
        &self,
        server: &Arc<Server>,
        cwd: PathBuf,
        options: pb::ConversationOptions,
    ) -> Result<Arc<Conversation>> {
        let id = if server.options.terminal_journals {
            self.terminal_id(server)
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        self.get_or_with(server, id, Some(cwd), Some(options)).await
    }

    /// A new conversation for an attached terminal, live as `id`: its
    /// journal is where a socket client asked (`CreateConversation.journal`).
    pub(crate) async fn create_native_at(
        &self,
        server: &Arc<Server>,
        id: String,
        cwd: PathBuf,
        options: pb::ConversationOptions,
    ) -> Result<Arc<Conversation>> {
        self.get_or_with(server, id, Some(cwd), Some(options)).await
    }

    /// A new journal's id as the terminal has always named it,
    /// `<seconds>-<pid>`, with a counter when that is taken.
    fn terminal_id(&self, server: &Server) -> String {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let base = format!("{seconds}-{}", std::process::id());
        (0..)
            .map(|n| match n {
                0 => base.clone(),
                n => format!("{base}-{n}"),
            })
            .find(|id| {
                !self.live.lock().unwrap().contains_key(id)
                    && !server
                        .options
                        .directory
                        .join(format!("{id}.jsonl"))
                        .exists()
            })
            .expect("an unused journal name")
    }

    /// The live conversation `id`, opening it for an attached terminal built
    /// as `options` say if it is not open yet.
    pub(crate) async fn get_native(
        &self,
        server: &Arc<Server>,
        id: &str,
        options: pb::ConversationOptions,
    ) -> Result<Arc<Conversation>> {
        crate::valid_id(id)?;
        self.get_or_with(server, id.to_string(), None, Some(options))
            .await
    }

    async fn get_or(
        &self,
        server: &Arc<Server>,
        id: String,
        create: Option<PathBuf>,
    ) -> Result<Arc<Conversation>> {
        self.get_or_with(server, id, create, None).await
    }

    async fn get_or_with(
        &self,
        server: &Arc<Server>,
        id: String,
        create: Option<PathBuf>,
        native: Option<pb::ConversationOptions>,
    ) -> Result<Arc<Conversation>> {
        self.acquire_or_with(server, id, create, native)
            .await
            .map(ConversationLease::into_arc)
    }

    async fn acquire_or_with(
        &self,
        server: &Arc<Server>,
        id: String,
        create: Option<PathBuf>,
        native: Option<pb::ConversationOptions>,
    ) -> Result<ConversationLease> {
        let mut attempts = 0usize;
        loop {
            let cell = self
                .live
                .lock()
                .unwrap()
                .entry(id.clone())
                .or_default()
                .clone();
            let opened = cell
                .get_or_try_init(|| {
                    Conversation::open(server, id.clone(), create.clone(), native.clone())
                })
                .await
                .cloned();
            let conversation = match opened {
                Ok(conversation) => conversation,
                Err(error) => {
                    let mut live = self.live.lock().unwrap();
                    // A concurrent fork installer (or another opener) may already be
                    // initializing this same cell after our failed lease attempt. Do
                    // not detach its eventual owner from the hub during error cleanup.
                    if cell.get().is_none()
                        && Arc::strong_count(&cell) == 2
                        && live.get(&id).is_some_and(|c| Arc::ptr_eq(c, &cell))
                    {
                        live.remove(&id);
                    }
                    return Err(error);
                }
            };
            let lease = {
                let mut live = self.live.lock().unwrap();
                let current_cell = live
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &cell));
                if current_cell && conversation.is_closing() {
                    live.remove(&id);
                }
                (current_cell && !conversation.is_closing()).then(|| conversation.request_lease())
            };
            if let Some(lease) = lease {
                return Ok(lease);
            }
            conversation.close().await;
            attempts += 1;
            if attempts >= 8 || server.shutdown.is_cancelled() {
                anyhow::bail!("conversation `{id}` closed while opening");
            }
        }
    }

    pub(crate) async fn install_fork(
        &self,
        server: &Arc<Server>,
        id: String,
        forked: bruh_session_store::Forked,
    ) -> Result<Arc<Conversation>> {
        let cell = self
            .live
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_default()
            .clone();
        cell.get_or_try_init(|| Conversation::open_fork(server, id, forked))
            .await
            .cloned()
    }

    /// Live and open already, without opening it.
    pub(crate) fn live(&self, id: &str) -> Option<Arc<Conversation>> {
        self.live
            .lock()
            .unwrap()
            .get(id)?
            .get()
            .filter(|c| !c.is_closing())
            .cloned()
    }

    /// Extra entries for socket clients: hosted journals not necessarily
    /// discoverable in the store yet, or outside its catalog directory.
    pub(crate) fn catalog_entries(&self) -> Vec<pb::ConversationSummary> {
        let open: Vec<_> = self
            .live
            .lock()
            .unwrap()
            .values()
            .filter_map(|cell| cell.get().cloned())
            .collect();
        open.into_iter()
            .filter_map(|c| {
                if c.ephemeral || c.is_closing() || c.is_switching() {
                    return None;
                }
                let activity = c
                    .path
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|date| date.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |elapsed| elapsed.as_millis() as i64);
                let view = c.view.lock().unwrap();
                let root = &view.agents.first()?.status;
                Some(pb::ConversationSummary {
                    id: c.id.clone(),
                    path: Some(c.path.display().to_string()),
                    title: view.title.clone(),
                    name: (!view.title.is_empty()).then(|| view.title.clone()),
                    revision: view.title_revision,
                    activity,
                    provider: root.provider.clone(),
                    model: root.model.clone(),
                    cwd: root.cwd.clone(),
                    ..Default::default()
                })
            })
            .collect()
    }

    /// Live conversation including one currently in its `Switching` phase.
    pub(crate) fn live_any(&self, id: &str) -> Option<Arc<Conversation>> {
        self.live.lock().unwrap().get(id)?.get().cloned()
    }

    /// Recent redirect target for a conversation that just completed `sessions.switch`.
    pub(crate) fn redirect(&self, id: &str) -> Option<(String, String)> {
        let mut redirects = self.redirects.lock().unwrap();
        let now = Instant::now();
        redirects.retain(|_, (_, _, at)| now.saturating_duration_since(*at) < REDIRECT_TTL);
        redirects
            .get(id)
            .map(|(target_id, label, _)| (target_id.clone(), label.clone()))
    }

    /// Server-owned three-phase session switch (`Open -> Switching -> Closed`).
    /// Never called inside `source`'s own driver task.
    pub(crate) fn run_switch(
        server: Arc<Server>,
        source: Arc<Conversation>,
        req: bruh_core::switching::SwitchRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        Box::pin(async move {
            let target_label = req.target.label();
            let total_ms = u64::try_from(bruh_core::switching::TEARDOWN_TIMEOUT.as_millis())
                .unwrap_or(u64::MAX);
            let target_lease = {
                let _admission = server.hub.switch_lock.lock().await;
                if source.is_closing() || source.is_switching() {
                    source.inbox.unseal_switch();
                    return;
                }
                let target_id = match server.id_for(&req.target.path) {
                    Ok(id) => id,
                    Err(error) => {
                        source.fail_switch(&target_label, &error.to_string());
                        return;
                    }
                };
                if target_id == source.id {
                    source.fail_switch(&target_label, "self: already in that session");
                    return;
                }
                if server
                    .hub
                    .live_any(&target_id)
                    .is_some_and(|c| c.is_closing() || c.is_switching())
                {
                    source.fail_switch(
                        &target_label,
                        "busy: target session is closing or switching",
                    );
                    return;
                }
                source.switching.store(true, Ordering::Release);
                source.publish_switch(pb::SessionSwitch {
                    state: pb::SessionSwitchState::SESSION_SWITCH_STATE_PREPARING.into(),
                    target_conversation_id: target_id.clone(),
                    target_label: target_label.clone(),
                    remaining_ms: total_ms,
                    total_ms,
                    processes: req.stops.processes as u32,
                    active_agents: req.stops.active_agents as u32,
                    error: String::new(),
                    ..Default::default()
                });
                match server
                    .hub
                    .acquire_or_with(&server, target_id, None, source.native.clone())
                    .await
                {
                    Ok(lease) => lease,
                    Err(error) => {
                        source.switching.store(false, Ordering::Release);
                        // Worded as the terminal words a journal another
                        // process holds.
                        let reason = if error
                            .chain()
                            .any(|cause| cause.is::<bruh_core::session::InUse>())
                        {
                            "it is open in another bruh process".to_string()
                        } else {
                            format!("{error:#}")
                        };
                        source.fail_switch(&target_label, &reason);
                        return;
                    }
                }
            };
            let target = target_lease.conversation();
            let target_conv_id = target.id.clone();
            let source_title = {
                let view = source.view.lock().unwrap();
                if !view.title.trim().is_empty() {
                    view.title.clone()
                } else {
                    source.id.clone()
                }
            };
            let source_handle = bruh_core::switching::session_handle(&source.path);

            // Phase 2: point of no return — bounded 10 s observed graceful teardown of A.
            let (kill_tx, kill_rx) = tokio::sync::watch::channel(false);
            *source.switch_kill.lock().unwrap() = Some(kill_tx);
            let initial_processes = source.processes.group_count()
                + source
                    .agents
                    .as_ref()
                    .map_or(0, |a| a.active_process_count());
            let initial_agents = source.agents.as_ref().map_or(0, |a| a.active_count());
            source.publish_switch(pb::SessionSwitch {
                state: pb::SessionSwitchState::SESSION_SWITCH_STATE_CLOSING.into(),
                target_conversation_id: target_conv_id.clone(),
                target_label: target_label.clone(),
                remaining_ms: total_ms,
                total_ms,
                processes: initial_processes as u32,
                active_agents: initial_agents as u32,
                error: String::new(),
                ..Default::default()
            });
            let publish_progress = |processes: usize, active_agents: usize, remaining: Duration| {
                source.publish_switch(pb::SessionSwitch {
                    state: pb::SessionSwitchState::SESSION_SWITCH_STATE_CLOSING.into(),
                    target_conversation_id: target_conv_id.clone(),
                    target_label: target_label.clone(),
                    remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
                    total_ms,
                    processes: processes as u32,
                    active_agents: active_agents as u32,
                    error: String::new(),
                    ..Default::default()
                });
            };
            if let Some(agents) = &source.agents {
                agents
                    .shutdown_observed(
                        bruh_core::switching::TEARDOWN_TIMEOUT,
                        kill_rx,
                        Some(source.processes.clone()),
                        publish_progress,
                    )
                    .await;
            } else {
                bruh_core::process::terminate_scopes_observed(
                    std::slice::from_ref(&source.processes),
                    bruh_core::switching::TEARDOWN_TIMEOUT,
                    kill_rx,
                    |processes, remaining| publish_progress(processes, 0, remaining),
                )
                .await;
            }
            source.switch_kill.lock().unwrap().take();

            // Phase 3: activate B (deliver handoff), publish redirect on A, then close A.
            if let Some(handoff) = req.handoff.as_deref() {
                let wrapped = bruh_core::switching::format_handoff(
                    &source_title,
                    Some(&source_handle),
                    handoff,
                );
                target
                    .inbox
                    .push_plugin(bruh_core::plugin::PluginInput::handoff(wrapped));
            }
            {
                let mut redirects = server.hub.redirects.lock().unwrap();
                redirects.insert(
                    source.id.clone(),
                    (target_conv_id.clone(), target_label.clone(), Instant::now()),
                );
            }
            source.publish_switch(pb::SessionSwitch {
                state: pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED.into(),
                target_conversation_id: target_conv_id,
                target_label,
                remaining_ms: 0,
                total_ms,
                processes: 0,
                active_agents: 0,
                error: String::new(),
                ..Default::default()
            });
            drop(target_lease);
            {
                let mut live = server.hub.live.lock().unwrap();
                if live
                    .get(&source.id)
                    .and_then(|cell| cell.get())
                    .is_some_and(|c| Arc::ptr_eq(c, &source))
                {
                    live.remove(&source.id);
                }
            }
            tokio::task::yield_now().await;
            source.close().await;
            server.catalog.nudge();
        })
    }

    /// Close conversations idle for `idle`.
    pub(crate) async fn reap(&self, idle: Duration) {
        let idle: Vec<_> = {
            let mut live = self.live.lock().unwrap();
            let ids: Vec<String> = live
                .iter()
                .filter(|(_, cell)| cell.get().is_some_and(|c| c.idle_for(idle)))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| {
                    let conversation = live.remove(&id)?.get().cloned()?;
                    conversation.mark_closing();
                    Some(conversation)
                })
                .collect()
        };
        for conversation in idle {
            conversation.close().await;
        }
    }

    /// Suspend every live conversation for a host shutdown (RFC 0035).
    pub(crate) async fn suspend_all(&self) {
        self.end_all(true).await;
    }

    /// Close every conversation, stopping running turns.
    pub(crate) async fn close_all(&self) {
        self.end_all(false).await;
    }

    /// Every conversation closes at once, so the bound is one grace, not
    /// one per conversation (lifecycle.md). A suspension requests every root
    /// to suspend before starting the individual closes.
    async fn end_all(&self, suspend: bool) {
        let all: Vec<_> = {
            let mut live = self.live.lock().unwrap();
            live.drain()
                .filter_map(|(_, cell)| {
                    let conversation = cell.get().cloned()?;
                    conversation.mark_closing();
                    if suspend {
                        conversation.halt_for_suspend();
                    }
                    Some(conversation)
                })
                .collect()
        };
        futures_util::future::join_all(
            all.iter()
                .map(|conversation| conversation.close_as(suspend)),
        )
        .await;
    }
}
