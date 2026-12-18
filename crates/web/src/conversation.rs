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
use bruh_core::item::{Cost, MessageOrigin};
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
const BACKLOG: usize = 2048;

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
    closed: CancellationToken,
    /// The tasks that run it; awaited when it closes.
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    server: std::sync::Weak<Server>,
    /// How a terminal built it, to keep in its settings sidecar.
    native: Option<pb::ConversationOptions>,
    messaging: Mutex<Option<crate::session_messaging::Registration>>,
    messaging_scope: Mutex<Option<crate::session_messaging::Scope>>,
    switching: std::sync::atomic::AtomicBool,
    switch_kill: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    closing: OnceCell<()>,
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
    transcript: Vec<pb::Entry>,
    /// Names this transcript's indices to clients; a new view gets a new one.
    epoch: u64,
    /// Changes only when an existing settled entry is enriched in place.
    revision: u64,
    text: String,
    reasoning: String,
    /// Each call ID's exchanges, oldest first. A copy of one (a call's
    /// ToolStart and Item, a result's ToolEnd and Item) settles into it; a
    /// second call item with the ID is another exchange, and results pair
    /// with them in order, as core pairs them.
    exchanges: HashMap<String, Vec<Exchange>>,
    /// Every transcript ID an exchange has been given.
    shown_ids: HashSet<String>,
    /// Transcript indices of reasoning settled since the last main usage: the
    /// step whose thinking time that usage will carry.
    unthought: Vec<usize>,
}

/// One call's exchange in a transcript.
struct Exchange {
    /// The ID its entries carry: the call's own for the first exchange with
    /// it, then `<id>#<n>` for the n-th, skipping any already given (a
    /// provider's own `c#2`), so every client (the browser's cache, its
    /// windows and timers, an attached terminal) sees each exchange as its
    /// own, as they key exchanges by ID.
    shown: String,
    /// Its call seen as a durable item and as a live copy (`Source`).
    call: [bool; 2],
    /// Its result seen as a durable item and as a live copy.
    result_seen: [bool; 2],
    /// The transcript index of its result, once settled.
    result: Option<usize>,
    /// Closed without a result in this view: its turn ended (a later
    /// human input) before one came, as a stopped child's repair is not
    /// streamed. It takes no later copy or result.
    closed: bool,
    /// The transcript index of its call, or of its result for an orphan.
    at: usize,
}

impl Exchange {
    /// Waiting for its result.
    fn open(&self) -> bool {
        self.result.is_none() && !self.closed
    }
}

/// Where a call or result entry came from.
#[derive(Clone, Copy)]
enum Source {
    /// Its durable item, live or replayed.
    Item = 0,
    /// Its live copy: `ToolStart` or `ToolEnd`.
    Live = 1,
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
            exchanges: HashMap::new(),
            shown_ids: HashSet::new(),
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
        let saved = saved_presentations(records);
        Self::with_past(
            name,
            records.iter().enumerate().filter_map(|(at, record)| {
                Past::of(record, |item| presented(item, saved.get(&at), None))
            }),
        )
    }

    fn with_past(name: &str, past: impl IntoIterator<Item = Past>) -> Self {
        let mut view = AgentView::new(name);
        for past in past {
            match past {
                Past::Item(item) => {
                    view.settle(entry(&item));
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
                    .and_then(|entry| entry.kind.as_mut())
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
        let start = resumed.unwrap_or_else(|| {
            crate::window::start(&self.transcript, self.transcript.len(), budget)
        });
        pb::Agent {
            status: self.status().into(),
            transcript: self.transcript[start..].to_vec(),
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
            remaining = remaining.checked_sub(u64::from(entry.encoded_len()))?;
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

    /// The page of settled entries ending just before `before`, and its start.
    fn page(&self, before: usize) -> (Vec<pb::Entry>, usize) {
        let start = crate::window::start(&self.transcript, before, crate::window::PAGE_BUDGET);
        (self.transcript[start..before].to_vec(), start)
    }

    fn status(&self) -> pb::AgentStatus {
        let mut status = self.status.clone();
        status.cost = cost(&self.cost).into();
        status.context_tokens = self.measured.then_some(self.cost.context);
        status
    }

    /// The ID the exchange running call ID `id` is shown with: the earliest
    /// started live and still open, else the latest open, else the latest.
    fn shown(&self, id: &str) -> String {
        let exchanges = self
            .exchanges
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        exchanges
            .iter()
            .find(|exchange| exchange.call[Source::Live as usize] && exchange.open())
            .or_else(|| exchanges.iter().rev().find(|exchange| exchange.open()))
            .or(exchanges.last())
            .map_or_else(|| id.to_owned(), |exchange| exchange.shown.clone())
    }

    /// The transcript ID of the first call still running live, as the agents
    /// table names a child's activity by its first active tool.
    fn running(&self) -> Option<String> {
        self.exchanges
            .values()
            .flatten()
            .filter(|exchange| {
                exchange.call[Source::Live as usize]
                    && !exchange.result_seen[Source::Live as usize]
                    && exchange.open()
            })
            .min_by_key(|exchange| exchange.at)
            .map(|exchange| exchange.shown.clone())
    }

    /// A human input starts a turn: no call of an earlier one is still
    /// waiting (core repaired any that was), so none takes a later result.
    fn close_open(&mut self) {
        for exchange in self.exchanges.values_mut().flatten() {
            if exchange.open() {
                exchange.closed = true;
            }
        }
    }

    /// The turn ended: no live copy of any result is still coming, so none
    /// can pair with an exchange it ended without (one an interruption
    /// repaired), and a later call reusing the ID keeps its own.
    fn retire_live(&mut self) {
        for exchange in self.exchanges.values_mut().flatten() {
            if exchange.call[Source::Live as usize] {
                exchange.result_seen[Source::Live as usize] = true;
            }
        }
    }

    /// A new exchange for call ID `raw`, with a transcript ID no other has.
    fn exchange(&mut self, raw: &str) -> &mut Exchange {
        let at = self.transcript.len();
        let exchanges = self.exchanges.entry(raw.to_owned()).or_default();
        let mut n = exchanges.len() + 1;
        let shown = loop {
            let shown = if n == 1 {
                raw.to_owned()
            } else {
                format!("{raw}#{n}")
            };
            if self.shown_ids.insert(shown.clone()) {
                break shown;
            }
            n += 1;
        };
        exchanges.push(Exchange {
            shown,
            call: [false; 2],
            result_seen: [false; 2],
            result: None,
            closed: false,
            at,
        });
        exchanges.last_mut().expect("pushed")
    }

    /// Append a settled entry unless it is already there; the streamed text
    /// of its kind is now part of it.
    fn settle(&mut self, entry: pb::Entry) -> Option<pb::Entry> {
        self.settle_from(entry, Source::Item)
    }

    fn settle_from(&mut self, entry: pb::Entry, source: Source) -> Option<pb::Entry> {
        let (entry, changed) = self.place(entry, source);
        changed.then_some(entry)
    }

    /// [`Self::settle`], returning the entry as shown (a call or result with
    /// its exchange's transcript ID) and whether the transcript changed.
    fn place(&mut self, mut entry: pb::Entry, source: Source) -> (pb::Entry, bool) {
        let s = source as usize;
        match &mut entry.kind {
            Some(Kind::ToolCall(call)) => {
                // A copy of an open exchange's call, else a new exchange.
                let open = self.exchanges.get_mut(&call.id).and_then(|exchanges| {
                    exchanges
                        .iter_mut()
                        .find(|exchange| exchange.open() && !exchange.call[s])
                });
                if let Some(exchange) = open {
                    exchange.call[s] = true;
                    call.id = exchange.shown.clone();
                    return (entry, false);
                }
                let exchange = self.exchange(&call.id);
                exchange.call[s] = true;
                call.id = exchange.shown.clone();
            }
            Some(Kind::ToolResult(result)) => {
                let at = self.transcript.len();
                // A live copy only settles an exchange it names without
                // doubt: with two same-ID calls running, completions arrive
                // in any order, and their durable items, in call order,
                // settle them instead.
                if matches!(source, Source::Live)
                    && self.exchanges.get(&result.id).is_some_and(|exchanges| {
                        exchanges
                            .iter()
                            .filter(|exchange| {
                                exchange.call[s] && !exchange.result_seen[s] && !exchange.closed
                            })
                            .count()
                            > 1
                    })
                {
                    return (entry, false);
                }
                // The earliest exchange this source's call reached and its
                // result has not, else the earliest still open (one whose
                // call came before this view), else a repeat of the latest
                // settled one, else an orphan of its own.
                let found = self.exchanges.get(&result.id).and_then(|exchanges| {
                    exchanges
                        .iter()
                        .position(|exchange| {
                            exchange.call[s] && !exchange.result_seen[s] && !exchange.closed
                        })
                        .or_else(|| {
                            exchanges
                                .iter()
                                .position(|exchange| exchange.open() && !exchange.result_seen[s])
                        })
                        .or_else(|| {
                            exchanges
                                .iter()
                                .rposition(|exchange| exchange.result.is_some())
                        })
                });
                let exchange = match found {
                    Some(index) => &mut self.exchanges.get_mut(&result.id).expect("found")[index],
                    None => self.exchange(&result.id.clone()),
                };
                // The durable item is authoritative over a live copy that
                // reached its exchange first (same-ID calls finishing out of
                // order): it replaces what the copy showed.
                let authoritative =
                    matches!(source, Source::Item) && !exchange.result_seen[Source::Item as usize];
                exchange.result_seen[s] = true;
                result.id = exchange.shown.clone();
                let Some(index) = exchange.result else {
                    exchange.result = Some(at);
                    self.transcript.push(entry.clone());
                    return (entry, true);
                };
                // A second copy of the exchange's result: ToolEnd then the
                // Item that adds transient images or, for a result that
                // proposed plugin facts, the Item then its ToolEnd. Enrich
                // that exchange, never append a copy.
                let Some(previous) = self.transcript.get_mut(index) else {
                    return (entry, false);
                };
                let Some(Kind::ToolResult(old)) = &previous.kind else {
                    return (entry, false);
                };
                if !authoritative
                    && result.images.is_empty()
                    && result.output_kind == old.output_kind
                    && result.metadata_json == old.metadata_json
                    && (result.presentation_json.is_none()
                        || (result.presentation_json == old.presentation_json
                            && result.effects == old.effects))
                {
                    return (entry, false);
                }
                if result.presentation_json.is_none() {
                    result.presentation_json = old.presentation_json.clone();
                    result.effects = old.effects.clone();
                }
                if result.images.is_empty() {
                    result.images = old.images.clone();
                }
                if *previous == entry {
                    return (entry, false);
                }
                *previous = entry.clone();
                self.revision += 1;
                return (entry, true);
            }
            Some(Kind::Message(message))
                if message.role.as_known() == Some(pb::message::Role::ROLE_ASSISTANT) =>
            {
                self.text.clear();
            }
            Some(Kind::Message(message))
                if message.role.as_known() == Some(pb::message::Role::ROLE_USER) =>
            {
                self.close_open();
            }
            Some(Kind::Reasoning(_)) => {
                self.reasoning.clear();
                if entry.failed_attempt != Some(true) {
                    self.unthought.push(self.transcript.len());
                }
                if let Some(Kind::Reasoning(reasoning)) = &mut entry.kind {
                    reasoning.index = self.transcript.len() as u64;
                }
            }
            _ => {}
        }
        self.transcript.push(entry.clone());
        (entry, true)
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
            if let Some(entry) = self.settle(entry) {
                changes.push(Change::Entry(Box::new(entry)));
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
                if let Some(entry) = self.settle(entry(item)) {
                    changes.push(Change::Entry(Box::new(entry)));
                }
            }
            Event::ToolStart { id, name, args, of } => {
                let call = pb::Entry {
                    kind: Some(Kind::ToolCall(Box::new(pb::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                        of: Some(u32::try_from(*of).unwrap_or(u32::MAX)),
                        ..Default::default()
                    }))),
                    ..Default::default()
                };
                let (entry, changed) = self.place(call, Source::Live);
                let shown = match &entry.kind {
                    Some(Kind::ToolCall(call)) => call.id.clone(),
                    _ => id.clone(),
                };
                if changed {
                    changes.push(Change::Entry(Box::new(entry)));
                }
                self.status.activity = pb::Call {
                    tool: name.clone(),
                    args: args.clone(),
                    id: Some(shown),
                    of: Some(u32::try_from(*of).unwrap_or(u32::MAX)),
                    ..Default::default()
                }
                .into();
                status = true;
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
                        output: output.clone(),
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
                if let Some(entry) = self.settle_from(result, Source::Live) {
                    changes.push(Change::Entry(Box::new(entry)));
                }
                self.status.activity = Default::default();
                status = true;
            }
            Event::Phase(phase) => {
                self.status.phase = self::phase(*phase).into();
                if *phase == Phase::Idle {
                    self.status.activity = Default::default();
                    self.retire_live();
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
                self.status.provider = pb::ProviderIdentity::from(&settings.provider).into();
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
                    id: self.shown(id),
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

fn delivery(snapshot: &bruh_core::delivery::Snapshot) -> pb::Delivery {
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

fn cost(cost: &Cost) -> pb::Cost {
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
            for entry in [&live.transcript[0], &resumed] {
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
        let Some(Kind::ToolResult(result)) = &view.transcript[0].kind else {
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
        let audit = |id: &str, standalone: bool| {
            SessionRecord::Execution(bruh_core::session::ExecutionTrace {
                call_id: id.into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(shown.clone()),
                standalone: Some(standalone),
            })
        };
        let records = vec![result("load"), audit("load", false), result("plain")];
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
        let SessionRecord::Item(first) = &records[0] else {
            unreachable!()
        };
        let Item::ToolResult { presentation, .. } =
            presented(first, saved.get(&0), Some(&rebuilt_shown))
        else {
            unreachable!()
        };
        assert_eq!(presentation, Some(rebuilt_shown));
        // A journal from before audits were marked standalone: a background
        // script's final audit, unmarked, right after its receipt.
        let receipt = SessionRecord::Item(Item::ToolResult {
            id: "bg".into(),
            output: serde_json::json!({
                "future_id": "0b6e:1",
                "status": "running",
                "reason": "background",
                "hint": "This is not the result.",
            })
            .to_string(),
            is_error: false,
            elapsed: None,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            images: Vec::new(),
        });
        let unmarked = |record: SessionRecord| match record {
            SessionRecord::Execution(mut trace) => {
                trace.standalone = None;
                SessionRecord::Execution(trace)
            }
            other => other,
        };
        let legacy = vec![receipt.clone(), unmarked(audit("bg", false))];
        assert!(saved_presentations(&legacy).is_empty());
        // A current script that returns receipt-like JSON keeps its own audit.
        let SessionRecord::Item(Item::ToolResult { output, .. }) = &receipt else {
            unreachable!()
        };
        let returned = vec![
            SessionRecord::Item(Item::ToolResult {
                id: "s".into(),
                output: output.clone(),
                is_error: false,
                elapsed: None,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                images: Vec::new(),
            }),
            audit("s", false),
        ];
        assert_eq!(saved_presentations(&returned).len(), 1);
        // Nor does an unmarked audit after ordinary JSON with a future_id.
        let SessionRecord::Item(Item::ToolResult { output, .. }) = &returned[0] else {
            unreachable!()
        };
        let ordinary = |output: String| {
            vec![
                SessionRecord::Item(Item::ToolResult {
                    id: "s".into(),
                    output,
                    is_error: false,
                    elapsed: None,
                    presentation: None,
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    synthetic: None,
                    images: Vec::new(),
                }),
                unmarked(audit("s", false)),
            ]
        };
        let json = serde_json::json!({"future_id": "ticket", "hint": "show it"}).to_string();
        assert_eq!(saved_presentations(&ordinary(json)).len(), 1);
        // An automatic handoff's receipt, worded differently, takes none.
        let mut handoff: serde_json::Value = serde_json::from_str(output).unwrap();
        handoff["reason"] =
            "still running after 120s, so it was moved to the background rather than stopped"
                .into();
        assert!(saved_presentations(&ordinary(handoff.to_string())).is_empty());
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
                standalone: Some(false),
            }),
        ];
        let Some(ToolPresentation::Diff(diff)) = saved_presentations(&oversized).remove(&0) else {
            panic!("no diff")
        };
        assert!(diff.lines[0].text.len() <= bruh_core::tool::PRESENTATION_LINE_BYTES);
    }

    /// Each exchange replays as its own: a call ID reused in a later turn is
    /// a second exchange with only its own card, and a background script's
    /// final audit (standalone, adjacent to its receipt or not) decorates
    /// neither the receipt nor anything else. As a child replays from records,
    /// and as the root pairs what its agent rebuilt.
    #[test]
    fn replay_keeps_each_exchange_and_only_its_own_card() {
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
        let call = |id: &str, name: &str| Item::ToolCall {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            opaque: None,
        };
        let result = |id: &str, output: &str, is_error: bool| Item::ToolResult {
            id: id.into(),
            output: output.into(),
            is_error,
            elapsed: None,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            images: Vec::new(),
        };
        let audit = |id: &str, standalone: bool| {
            SessionRecord::Execution(bruh_core::session::ExecutionTrace {
                call_id: id.into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(shown.clone()),
                standalone: Some(standalone),
            })
        };
        let item = |item: Item| SessionRecord::Item(item);
        for adjacent in [true, false] {
            let mut records = vec![
                item(call("c", "skills")),
                item(result("c", "context exceeds", true)),
                item(Item::user("again")),
                item(call("c", "skills")),
                item(result("c", "Skill one is loaded", false)),
                audit("c", false),
                item(call("bg", "script")),
                item(result("bg", "receipt", false)),
            ];
            if !adjacent {
                records.push(item(Item::assistant("meanwhile")));
            }
            records.extend([
                audit("bg", true),
                item(call("collect", "tasks")),
                item(result("collect", "collected", false)),
                audit("collect", false),
            ]);
            let exchanges = |view: &AgentView| -> Vec<(String, String, usize)> {
                view.transcript
                    .iter()
                    .filter_map(|entry| match &entry.kind {
                        Some(Kind::ToolCall(call)) => Some(("call".into(), call.id.clone(), 0)),
                        Some(Kind::ToolResult(result)) => Some((
                            result.id.clone(),
                            result.output.clone(),
                            result.effects.len(),
                        )),
                        _ => None,
                    })
                    .collect()
            };
            let expected: Vec<(String, String, usize)> = [
                ("call", "c", 0),
                ("c", "context exceeds", 0),
                ("call", "c#2", 0),
                ("c#2", "Skill one is loaded", 1),
                ("call", "bg", 0),
                ("bg", "receipt", 0),
                ("call", "collect", 0),
                ("collect", "collected", 1),
            ]
            .into_iter()
            .map(|(a, b, n)| (a.into(), b.into(), n))
            .collect();
            let child = AgentView::with_records("child", &records);
            assert_eq!(exchanges(&child), expected, "adjacent: {adjacent}");
            // The root: what its agent rebuilt, paired by occurrence.
            let mut history: Vec<Item> = records
                .iter()
                .filter_map(|record| match record {
                    SessionRecord::Item(item) => Some(item.clone()),
                    _ => None,
                })
                .collect();
            for item in history.iter_mut() {
                if let Item::ToolResult {
                    presentation,
                    output,
                    ..
                } = item
                    && ["Skill one is loaded", "collected"].contains(&output.as_str())
                {
                    *presentation = Some(shown.clone());
                }
            }
            let rebuilt = rebuilt_presentations(&history, &records);
            let mut keys: Vec<_> = rebuilt.keys().copied().collect();
            keys.sort();
            let collected = records.len() - 2;
            assert_eq!(keys, [4, collected], "adjacent: {adjacent}");
            let saved = saved_presentations(&records);
            let root = AgentView::with_past(
                "root",
                records.iter().enumerate().filter_map(|(at, record)| {
                    Past::of(record, |item| {
                        presented(item, saved.get(&at), rebuilt.get(&at).copied())
                    })
                }),
            );
            assert_eq!(exchanges(&root), expected, "adjacent: {adjacent}");
        }
    }

    /// A call reusing an ID streams as a new exchange once the earlier one has
    /// its result; the copies of each exchange (ToolStart and Item, ToolEnd
    /// and Item) still settle into it.
    #[test]
    fn a_reused_call_id_streams_as_a_new_exchange() {
        let mut view = AgentView::new("root");
        let mut active = Vec::new();
        for output in ["first", "second"] {
            let call = Item::ToolCall {
                id: "c".into(),
                name: "skills".into(),
                args: "{}".into(),
                opaque: None,
            };
            view.fold(&Event::Item(call));
            view.fold(&Event::ToolStart {
                id: "c".into(),
                name: "skills".into(),
                args: "{}".into(),
                of: 1,
            });
            active.push(
                view.status
                    .activity
                    .as_option()
                    .and_then(|activity| activity.id.clone())
                    .unwrap_or_default(),
            );
            view.fold(&Event::ToolEnd {
                id: "c".into(),
                output: output.into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
            });
            view.fold(&Event::Item(Item::ToolResult {
                id: "c".into(),
                output: output.into(),
                is_error: false,
                elapsed: None,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                images: Vec::new(),
            }));
        }
        let kinds: Vec<_> = view
            .transcript
            .iter()
            .map(|entry| match &entry.kind {
                Some(Kind::ToolCall(call)) => call.id.clone(),
                Some(Kind::ToolResult(result)) => format!("{} {}", result.id, result.output),
                _ => "other".to_owned(),
            })
            .collect();
        // Each exchange has its own ID, as every client keys exchanges by it.
        assert_eq!(kinds, ["c", "c first", "c#2", "c#2 second"]);
        assert_eq!(active, ["c", "c#2"]);
    }

    /// Transcript IDs never collide, whatever IDs a provider used: a literal
    /// `c#2` before or after a second `c` keeps its own.
    #[test]
    fn transcript_ids_are_unique_whatever_the_call_ids() {
        let call = |id: &str| Item::ToolCall {
            id: id.into(),
            name: "skills".into(),
            args: "{}".into(),
            opaque: None,
        };
        let result = |id: &str, output: &str| Item::ToolResult {
            id: id.into(),
            output: output.into(),
            is_error: false,
            elapsed: None,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            images: Vec::new(),
        };
        let shown = |view: &AgentView| -> Vec<String> {
            view.transcript
                .iter()
                .filter_map(|entry| match &entry.kind {
                    Some(Kind::ToolCall(call)) => Some(call.id.clone()),
                    Some(Kind::ToolResult(result)) => {
                        Some(format!("{} {}", result.id, result.output))
                    }
                    _ => None,
                })
                .collect()
        };
        for (ids, expected) in [
            (["c", "c#2", "c"], ["c", "c#2", "c#3"]),
            (["c", "c", "c#2"], ["c", "c#2", "c#2#2"]),
        ] {
            let items = ids
                .iter()
                .enumerate()
                .flat_map(|(n, id)| [call(id), result(id, &n.to_string())]);
            let view = AgentView::with_history("root", items);
            let want: Vec<String> = expected
                .iter()
                .enumerate()
                .flat_map(|(n, id)| [id.to_string(), format!("{id} {n}")])
                .collect();
            assert_eq!(shown(&view), want, "{ids:?}");
        }
        // Two calls with one ID in one response, then their results: two
        // exchanges, paired in order, replayed or live.
        let replayed = AgentView::with_history(
            "root",
            [call("c"), call("c"), result("c", "a"), result("c", "b")],
        );
        assert_eq!(shown(&replayed), ["c", "c#2", "c a", "c#2 b"]);
        let mut live = AgentView::new("root");
        live.fold(&Event::Item(call("c")));
        live.fold(&Event::Item(call("c")));
        for _ in 0..2 {
            live.fold(&Event::ToolStart {
                id: "c".into(),
                name: "skills".into(),
                args: "{}".into(),
                of: 2,
            });
        }
        for output in ["a", "b"] {
            live.fold(&Event::ToolEnd {
                id: "c".into(),
                output: output.into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
            });
        }
        for output in ["a", "b"] {
            live.fold(&Event::Item(result("c", output)));
        }
        assert_eq!(shown(&live), ["c", "c#2", "c a", "c#2 b"]);
        // Same-ID calls finishing out of order: their durable items, in
        // order, correct what the live copies showed.
        let mut reversed = AgentView::new("root");
        reversed.fold(&Event::Item(call("c")));
        reversed.fold(&Event::Item(call("c")));
        for _ in 0..2 {
            reversed.fold(&Event::ToolStart {
                id: "c".into(),
                name: "sleep".into(),
                args: "{}".into(),
                of: 2,
            });
        }
        for output in ["b", "a"] {
            reversed.fold(&Event::ToolEnd {
                id: "c".into(),
                output: output.into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
            });
        }
        for output in ["a", "b"] {
            reversed.fold(&Event::Item(result("c", output)));
        }
        assert_eq!(shown(&reversed), shown(&replayed));
        // A call stopped without a live result, then a later call reusing its
        // ID that loads a skill: only the later one shows the load, whether
        // the stop's repair and turn end were streamed (the root) or not (a
        // stopped child, whose next turn starts with its input).
        let card = ToolPresentation::Skills(bruh_core::tool::SkillsPresentation {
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
        for streamed in [true, false] {
            let mut stopped = AgentView::new("root");
            stopped.fold(&Event::Item(call("c")));
            stopped.fold(&Event::ToolStart {
                id: "c".into(),
                name: "skills".into(),
                args: "{}".into(),
                of: 1,
            });
            if streamed {
                stopped.fold(&Event::Item(result("c", "stopped")));
                stopped.fold(&Event::Phase(Phase::Idle));
            }
            stopped.fold(&Event::Item(Item::user("next")));
            stopped.fold(&Event::Item(call("c")));
            stopped.fold(&Event::ToolStart {
                id: "c".into(),
                name: "skills".into(),
                args: "{}".into(),
                of: 1,
            });
            stopped.fold(&Event::ToolEnd {
                id: "c".into(),
                output: "loaded".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: Some(card.clone()),
            });
            stopped.fold(&Event::Item(result("c", "loaded")));
            let cards: Vec<_> = stopped
                .transcript
                .iter()
                .filter_map(|entry| match &entry.kind {
                    Some(Kind::ToolResult(result)) => Some((
                        result.id.clone(),
                        result.output.clone(),
                        result.effects.len(),
                    )),
                    _ => None,
                })
                .collect();
            let mut expected = Vec::new();
            if streamed {
                expected.push(("c".to_owned(), "stopped".to_owned(), 0));
            }
            expected.push(("c#2".to_owned(), "loaded".to_owned(), 1));
            assert_eq!(cards, expected, "streamed: {streamed}");
            assert!(stopped.running().is_none());
        }
        // Two queued scripts with one ID: the first running one's activity
        // and progress are its own, not the queued one's.
        let mut queued = AgentView::new("root");
        queued.fold(&Event::Item(call("c")));
        queued.fold(&Event::Item(call("c")));
        queued.fold(&Event::ToolStart {
            id: "c".into(),
            name: "script".into(),
            args: "{}".into(),
            of: 1,
        });
        let activity = queued
            .status
            .activity
            .as_option()
            .and_then(|activity| activity.id.clone());
        assert_eq!(activity.as_deref(), Some("c"));
        // A child's activity takes the same ID from its transcript.
        assert_eq!(queued.running().as_deref(), Some("c"));
        let progress: Vec<_> = queued
            .fold(&Event::NestedCall {
                id: "c".into(),
                index: 0,
                name: "read".into(),
                args: "{}".into(),
                state: bruh_core::event::NestedState::Started,
            })
            .into_iter()
            .filter_map(|change| match change {
                Change::NestedCall(nested) => Some(nested.id),
                _ => None,
            })
            .collect();
        assert_eq!(progress, ["c"]);
        // Nested progress and an interruption's repair name the open exchange.
        let mut view = AgentView::with_history("root", [call("c"), result("c", "done"), call("c")]);
        let changes = view.fold(&Event::NestedCall {
            id: "c".into(),
            index: 0,
            name: "read".into(),
            args: "{}".into(),
            state: bruh_core::event::NestedState::Started,
        });
        let nested: Vec<_> = changes
            .iter()
            .filter_map(|change| match change {
                Change::NestedCall(nested) => Some(nested.id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(nested, ["c#2"]);
        let (repair, changed) = view.place(entry(&result("c", "stopped")), Source::Item);
        let Some(Kind::ToolResult(repair)) = &repair.kind else {
            panic!("a result")
        };
        assert!(changed);
        assert_eq!(repair.id, "c#2");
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
pub(crate) fn entry(item: &Item) -> pb::Entry {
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
            Kind::ToolResult(Box::new(pb::ToolResult {
                id: id.clone(),
                output: output.clone(),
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
    pb::Entry {
        kind: Some(kind),
        ..Default::default()
    }
}

/// The presentation journaled with each result, by the result's place in
/// `records`: the execution record the agent writes right after it, in the
/// same commit ([`bruh_core::session::result_audit`]). A later exchange
/// reusing the call ID has its own; a standalone audit (a background
/// script's final one) belongs to no result. Bounded as core bounds a
/// restored one.
fn saved_presentations(
    records: &[SessionRecord],
) -> HashMap<usize, bruh_core::tool::ToolPresentation> {
    (0..records.len())
        .filter_map(|at| {
            let presentation = bruh_core::session::result_audit(records, at)?
                .presentation
                .clone()?;
            Some((at, presentation.bounded()))
        })
        .collect()
}

/// What the agent rebuilt on resume for each result still in its history, by
/// the index in `records` of the result it came from: paired by occurrence, so
/// an exchange reusing an earlier one's call ID keeps its own.
fn rebuilt_presentations<'a>(
    items: &'a [Item],
    records: &[SessionRecord],
) -> HashMap<usize, &'a bruh_core::tool::ToolPresentation> {
    let results = items.iter().filter_map(|item| match item {
        Item::ToolResult { presentation, .. } => Some(presentation.as_ref()),
        _ => None,
    });
    bruh_core::session::result_records(items, records)
        .into_iter()
        .zip(results)
        .filter_map(|(at, presentation)| Some((at?, presentation?)))
        .collect()
}

/// `item`, a result given the presentation the agent `rebuilt` for it, else
/// the one `saved` with it, when it carries none of its own.
fn presented(
    item: &Item,
    saved: Option<&bruh_core::tool::ToolPresentation>,
    rebuilt: Option<&bruh_core::tool::ToolPresentation>,
) -> Item {
    let mut item = item.clone();
    if let Item::ToolResult { presentation, .. } = &mut item
        && presentation.is_none()
        && let Some(p) = rebuilt.or(saved)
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
                    provider: provider.as_ref().map(pb::ProviderIdentity::from).into(),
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

impl Conversation {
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
        let is_new_fork = forked.is_some();
        let fork_metadata = match &forked {
            Some(forked) => Some(forked.metadata.clone()),
            None if create.is_none() => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || bruh_session_store::fork_metadata(&path))
                    .await??
            }
            None => None,
        };
        let loaded = if let Some(forked) = forked {
            Some((forked.writer, forked.loaded))
        } else if create.is_some() {
            None
        } else {
            let store = server.store.clone();
            let path = path.clone();
            Some(
                tokio::task::spawn_blocking(move || store.open_and_load(&path))
                    .await?
                    .with_context(|| format!("open conversation `{id}`"))?,
            )
        };
        let cwd = match &loaded {
            Some((_, loaded)) => {
                let dir = PathBuf::from(&loaded.meta.cwd);
                if dir.is_dir() {
                    dir
                } else {
                    server.options.cwd.clone()
                }
            }
            None => create.unwrap_or_else(|| server.options.cwd.clone()),
        };
        let schedule_project = loaded.as_ref().map_or_else(
            || cwd.display().to_string(),
            |(_, loaded)| loaded.meta.cwd.clone(),
        );
        let settings = if loaded.is_some() {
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
        } else if loaded.is_some()
            && path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("web-"))
        {
            // The browser made it, and it stays the browser's kind of
            // conversation whoever opens it.
            native = None;
        }
        let resume_meta = loaded.as_ref().map(|(_, loaded)| Meta {
            provider: settings
                .as_ref()
                .and_then(|s| s.provider.clone())
                .or_else(|| {
                    fork_metadata
                        .as_ref()
                        .map(|fork| fork.meta.provider.clone())
                })
                .unwrap_or_else(|| loaded.meta.provider.clone()),
            model: settings
                .as_ref()
                .map(|s| s.model.clone())
                .or_else(|| fork_metadata.as_ref().map(|fork| fork.meta.model.clone()))
                .unwrap_or_else(|| loaded.meta.model.clone()),
            cwd: cwd.display().to_string(),
        });
        let mut session = match (&resume_meta, &native) {
            (Some(meta), Some(options)) => {
                server
                    .factory
                    .create_native_for_resume(cwd.clone(), meta, options)
                    .await?
            }
            (Some(meta), None) => {
                server
                    .factory
                    .create_for_resume(cwd.clone(), meta, is_new_fork)
                    .await?
            }
            (None, Some(options)) => server.factory.create_native(cwd.clone(), options).await?,
            (None, None) => server.factory.create(cwd.clone()).await?,
        };
        // A terminal's conversation keeps its construction across reopen.
        if settings.as_ref().is_none_or(|saved| saved.native.is_none())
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
                    session.agent = agent.with_session(writer);
                    // Asked before the history moves into the agent: none of
                    // it is copied for this.
                    let unmeasured = fork_metadata.as_ref().is_some_and(|metadata| {
                        !loaded
                            .records
                            .iter()
                            .skip(metadata.provenance.record_count)
                            .any(|record| matches!(record, SessionRecord::Usage(_)))
                    });
                    if is_new_fork {
                        // A fork starts from a copy of history, never from
                        // someone else's running turn.
                        session.agent.resume(loaded.records)?;
                    } else {
                        // A turn the last executor was cut off in continues
                        // here (RFC 0035): recovery queued a runtime note, so
                        // the driver below runs it with no client attached.
                        let recovery = session.agent.recover(loaded.records)?;
                        if let Some(reason) = &recovery.gave_up {
                            eprintln!("conversation {id}: {reason}");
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

        session.agent.set_session_store(Some(store.clone()));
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
                eprintln!("session messaging unavailable for {id}: {error:#}");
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

        // What the agent rebuilt on resume, else what was journaled for a
        // result compaction has since taken out of the agent's history.
        let rebuilt = rebuilt_presentations(session.agent.items(), &records);
        let saved = saved_presentations(&records);
        let mut root = AgentView::with_past(
            bruh_agents::ROOT,
            records.iter().enumerate().filter_map(|(at, record)| {
                Past::of(record, |item| {
                    presented(item, saved.get(&at), rebuilt.get(&at).copied())
                })
            }),
        );
        root.cost = session.agent.cost();
        root.measured = session.agent.last_input_tokens().is_some();
        root.status.provider = pb::ProviderIdentity::from(&session.agent.provider_id()).into();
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
            agents.attach_root(inbox, Some(&path));
            let (_, failed) = agents.restore().await;
            for failure in failed {
                eprintln!("agents: could not restore {failure}");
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
                let fold = async {
                    loop {
                        tokio::select! {
                            news = driver.news.recv() => match news {
                                Some(news) => conversation.root_news(news).await,
                                None => break,
                            },
                            _ = closed.cancelled() => break,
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
            // tally without a transition. An in-process terminal reads the
            // table itself; a watcher is told.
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
                            let panel = panel_to_proto(&agents);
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
                    // Repairs name each exchange as the transcript does.
                    let mut interrupted = Vec::new();
                    for item in ended.interrupted.iter().flatten() {
                        let (entry, changed) = root.place(entry(item), Source::Item);
                        if changed {
                            self.publish(root.update(Change::Entry(Box::new(entry.clone()))));
                        }
                        interrupted.push(entry);
                    }
                    root.retire_live();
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
        if let Some(settings) = settings {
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
        mut events: broadcast::Receiver<(String, Event)>,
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
                        let event = if matches!(event, Event::Delivery(_)) {
                            let Some(snapshot) = agents.delivery(&name) else { continue };
                            Event::Delivery(snapshot)
                        } else { event };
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
                        let mut changes = agent.fold(&event);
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
            let running = row.running();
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
            status.provider = pb::ProviderIdentity::from(&entry.provider).into();
            status.model = entry.model.clone();
            status.effort = entry.effort.clone().unwrap_or_default();
            status.activity = match &entry.activity {
                Some((tool, args)) => pb::Call {
                    tool: tool.clone(),
                    args: args.clone(),
                    // The exchange the child's own transcript settled it in.
                    id: running,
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
            tokio::select! {
                changed = changes.changed() => if changed.is_err() { break },
                _ = poll.tick() => {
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
                    a.status
                        .provider
                        .as_option()
                        .map(|id| (ProviderId::from(id), a.status.model.clone()))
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
                .and_then(|id| windows.get(&(ProviderId::from(id), agent.status.model.clone())))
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
            session_path: Some(self.path.display().to_string()),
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
            panel: self.agents.as_ref().map(panel_to_proto).into(),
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

    /// Nothing runs, is queued or is owed anywhere in the conversation, so no
    /// journal of it needs an executor: the root's and its agents', when so.
    /// Whether a journal still says its turn is running is the caller's to
    /// fold.
    pub(crate) fn at_rest(&self) -> Option<Vec<PathBuf>> {
        if self.is_closing() || self.is_switching() || !self.inbox.is_empty() {
            return None;
        }
        let running = self
            .view
            .lock()
            .unwrap()
            .agents
            .iter()
            .any(|a| a.status.state.as_known() == Some(pb::AgentState::AGENT_STATE_RUNNING));
        if running || self.operations.has_work() {
            return None;
        }
        let mut journals = vec![self.path.clone()];
        if let Some(agents) = &self.agents {
            // A saved agent that could not be reopened is not at rest: nothing
            // here has looked at its journal.
            if agents.has_work() || !agents.unopened().is_empty() {
                return None;
            }
            journals.extend(agents.entries().into_iter().filter_map(|e| e.journal));
        }
        Some(journals)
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

    /// Close for a host shutdown (RFC 0035): the turn the root is running is
    /// suspended, not stopped. Nothing is recorded about it, so its journal
    /// still says it is running and the next executor continues it. What the
    /// turn started still dies with the host, at the same grace; recovery
    /// answers such calls as lost or runs them again.
    pub(crate) async fn suspend(&self) {
        self.close_as(true).await;
    }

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
                    self.suspend.store(true, Ordering::SeqCst);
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
                self.closed.cancel();
                let tasks: Vec<_> = self.tasks.lock().unwrap().drain(..).collect();
                for task in tasks {
                    let _ = task.await;
                }
                if let Some(scope) = self.messaging_scope.lock().unwrap().take() {
                    scope.revoke();
                }
                let messaging = self.messaging.lock().unwrap().take();
                if let Some(messaging) = messaging {
                    messaging.close().await;
                }
            })
            .await;
    }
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
    /// at once, its journal is written with its first record.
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
        self.get_or_with(
            server,
            uuid::Uuid::new_v4().to_string(),
            Some(cwd),
            Some(options),
        )
        .await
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
                        source.fail_switch(&target_label, &format!("{error:#}"));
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
        let all: Vec<_> = {
            let mut live = self.live.lock().unwrap();
            live.drain()
                .filter_map(|(_, cell)| {
                    let conversation = cell.get().cloned()?;
                    conversation.mark_closing();
                    Some(conversation)
                })
                .collect()
        };
        for conversation in all {
            conversation.suspend().await;
        }
    }
}

/// The session panel as the browser receives it: every section, as JSON.
fn panel_to_proto(agents: &bruh_agents::Agents) -> pb::Panel {
    pb::Panel {
        sections_json: serde_json::to_string(&agents.panel()).unwrap_or_else(|_| "[]".into()),
        ..Default::default()
    }
}
