//! Agents: several conversations in one session, talking by message.
//!
//! The agent the user talks to is the root. Every other agent is an ordinary
//! [`Agent`] kept in a table instead of dropped after one answer: idle between
//! turns, woken by a message in its inbox, with its own model, tools, working
//! directory and journal. See `docs/rfcs/0016-agents.md`.
//!
//! A **request** goes to one of the sender's descendants. Its reply arrives
//! in the requester's inbox, grouped with requests sharing the same outcome.
//! Sending never waits. A **note** goes anywhere else and is answered by nothing;
//! a **reply** likewise never creates another request.
//!
//! Native code and scripts may instead await a request's answer as an
//! [`Answer`] ([`Agents::ask`], [`Agents::create_with_task`]); see `answer`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use bruh_core::diagnostics::{diagnostic_error, model_error};
use bruh_core::event::Event;
use bruh_core::inbox::Inbox;
use bruh_core::item::{Cost, Item, MessageOrigin, Role};
use bruh_core::managed::Managed;
use bruh_core::plugin::PluginInput;
use bruh_core::provider::ProviderId;
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::tool::CatalogSnapshot;
use bruh_core::{Agent, Registry};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};

mod answer;
mod caller;
mod panel;
mod script;
mod tool;
pub use answer::{Answer, Owned, Started, Unanswered};
pub use caller::{AgentTools, Caller};
pub use panel::{Section as PanelSection, View as PanelView};
pub use tool::{AgentsTool, without_sudo};

/// The agent the session started with.
pub const ROOT: &str = "root";

/// What an agent is, as recorded in its session's manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub name: String,
    pub parent: String,
    pub provider: ProviderId,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub cwd: PathBuf,
    /// Pinned execution target; absent in legacy manifests and unpinned agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<String>,
    /// The tools it may use; `None` is everything its creator had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Original tool-name → plugin-namespace delegation. Absent in older
    /// manifests, which are always bounded by the current creator's catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_tools: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<PathBuf>,
    #[serde(default)]
    pub deleted: bool,
    /// Milliseconds since the epoch.
    pub created: u64,
}

/// Keep the manifest's existing flat agent records. A deleted record can also
/// carry replies until the recipient journal or its inbox owns their keys.
#[derive(Clone, Serialize, Deserialize)]
struct ManifestEntry {
    #[serde(flatten)]
    spec: Spec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deletion_replies: Vec<DeletionReply>,
}

impl From<Spec> for ManifestEntry {
    fn from(spec: Spec) -> Self {
        Self {
            spec,
            deletion_replies: Vec::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct DeletionReply {
    /// A grouped reply uses its lowest request number; a forward has none.
    request: Option<u64>,
    journal: PathBuf,
    body: String,
}

/// An execution location, distinct from controller-side storage and context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub computer: Option<String>,
    pub cwd: PathBuf,
}
impl Location {
    /// Resolve an unpinned/local location for hosts without computer routing.
    pub fn resolve_local(
        computer: Option<&str>,
        cwd: Option<&Path>,
        creator: &Self,
    ) -> Result<Self> {
        let computer = computer
            .map(str::to_owned)
            .or_else(|| creator.computer.clone());
        if let Some(id) = computer.as_deref()
            && id != "local"
        {
            bail!("computer `{id}` is unavailable; this host only supports local agents");
        }
        let cwd = cwd.map_or_else(
            || creator.cwd.clone(),
            |cwd| tool::resolve(&creator.cwd, cwd),
        );
        anyhow::ensure!(cwd.is_dir(), "{} is not a directory", cwd.display());
        Ok(Self { computer, cwd })
    }
}

/// Everything a host needs to build an agent the way it built the root.
pub struct Build {
    pub spec: Spec,
    /// Appended to the ordinary system prompt: who this agent is and how its
    /// messages work.
    pub preamble: String,
    /// The tools it gets, `tasks` aside, which every agent registers itself.
    pub tools: Registry,
}

/// Implemented by the frontend that built the root: providers, plugins,
/// context files and storage are its business, not this crate's.
#[async_trait]
pub trait Factory: Send + Sync {
    /// An idle agent, ready to run, with no session. Fails when the provider
    /// is not ready or does not offer the model.
    async fn build(&self, build: Build) -> Result<Agent>;
    /// Whether this host installs the named native plugin instead of copying
    /// bindings belonging to the root's installation.
    fn installs_plugin(&self, _namespace: &str) -> bool {
        false
    }
    /// Resolve a spawn location on the selected target. Hosts with a computer
    /// catalog override this; the default retains local directory validation.
    /// Resolution must never stat remote paths on the controller.
    fn resolve_location(
        &self,
        computer: Option<&str>,
        cwd: Option<&Path>,
        creator: &Location,
    ) -> Result<Location> {
        Location::resolve_local(computer, cwd, creator)
    }
    /// A journal no session picker lists.
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>>;
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)>;
    /// The providers an agent can be built on, for the `models` action. A
    /// host without a catalogue to offer leaves agents on their creator's.
    fn providers(&self) -> Option<bruh_core::provider::Providers> {
        None
    }
}

/// Models shown per provider when no provider is named; naming it shows all.
const MODELS_SHOWN: usize = 40;

/// A journal being opened, on a blocking thread.
type Opening = tokio::task::JoinHandle<Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)>>;

fn open_journal(factory: &Arc<dyn Factory>, path: &Path) -> Opening {
    let (factory, path) = (factory.clone(), path.to_path_buf());
    tokio::task::spawn_blocking(move || factory.open_journal(&path))
}

/// Journals opened a few agents ahead of a restore, which reopens agents
/// one at a time, parents first: reading and decoding the next ones overlaps
/// rebuilding this one. Each opening waits in the table under its agent's
/// name, and a reopen of that agent, restore's or a revive's, takes it when
/// it comes to open the journal. None is begun for an agent already open or
/// being reopened, so the reopen that is under way opens it itself.
///
/// [`Agents::reopen`] waits for an opening a failed reopen leaves and drops
/// it, closing the journal before it returns; one a cancelled reopen leaves
/// goes with it. Openings this restore never reached (it was cancelled)
/// leave the table with it unless a revive is about to take one. A dropped
/// opening's journal closes once its blocking open finishes.
struct Prefetch {
    shared: Arc<Shared>,
    generation: u64,
    journals: std::vec::IntoIter<(String, PathBuf)>,
    /// Names opened ahead that this restore has not reached yet.
    ahead: Vec<String>,
}

impl Prefetch {
    const AHEAD: usize = 4;

    fn new(shared: &Arc<Shared>, generation: u64, specs: &[Spec]) -> Self {
        // A deleted agent, which most of a long session's are, has none to
        // open and does not count.
        let journals: Vec<_> = specs
            .iter()
            .filter(|spec| !spec.deleted)
            .filter_map(|spec| Some((spec.name.clone(), spec.journal.clone()?)))
            .collect();
        let mut prefetch = Self {
            shared: shared.clone(),
            generation,
            journals: journals.into_iter(),
            ahead: Vec::new(),
        };
        prefetch.start();
        prefetch
    }

    fn start(&mut self) {
        while self.ahead.len() < Self::AHEAD
            && let Some((name, path)) = self.journals.next()
        {
            let mut table = self.shared.table.lock().unwrap();
            if table.generation != self.generation {
                return;
            }
            if open_or_reopening(&table, &name) {
                continue;
            }
            let opening = open_journal(&self.shared.factory, &path);
            table.prefetched.insert(name.clone(), opening);
            self.ahead.push(name);
        }
    }

    /// The restore has reached `name`: open more ahead.
    fn reached(&mut self, name: &str) {
        self.ahead.retain(|ahead| ahead != name);
        self.start();
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        let mut table = self.shared.table.lock().unwrap();
        if table.generation == self.generation {
            for name in &self.ahead {
                if !open_or_reopening(&table, name) {
                    table.prefetched.remove(name);
                }
            }
        }
    }
}

/// The journal a restore opened ahead for `name`, while a reopen of
/// `name` that has not taken it yet is under way: dropped with that reopen,
/// however it ends.
struct Unclaimed<'a> {
    shared: &'a Shared,
    generation: u64,
    name: &'a str,
}

impl Unclaimed<'_> {
    fn take(&self) -> Option<Opening> {
        let mut table = self.shared.table.lock().unwrap_or_else(|p| p.into_inner());
        (table.generation == self.generation)
            .then(|| table.prefetched.remove(self.name))
            .flatten()
    }
}

impl Drop for Unclaimed<'_> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

/// Whether `name` is open, or a reopen of it holds its name.
fn open_or_reopening(table: &Table, name: &str) -> bool {
    table.slots.iter().any(|slot| slot.spec.name == name)
        || table.building.iter().any(|(building, _)| building == name)
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Live agents besides the root.
    pub agents: usize,
    /// How deep the tree may grow: 2 lets the root's children create agents
    /// and stops their children.
    pub depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            agents: 50,
            depth: 2,
        }
    }
}

impl Limits {
    fn check_capacity(&self, live: usize) -> Result<()> {
        if live >= self.agents {
            bail!(
                "{live} agents already exist (session limit: {}); \
                 delete one you no longer need first",
                self.agents
            );
        }
        Ok(())
    }
}

/// An agent's state, as a frontend shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Running,
    /// Not running until the human speaks again, and why.
    Paused(String),
}

/// What a running agent's current step is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveStep {
    /// Waiting on the provider request before tokens arrive.
    AwaitingProvider,
    /// Retrying a transient provider failure after backoff.
    Retry {
        attempt: u32,
        max_retries: u32,
        delay: Duration,
        error: String,
    },
    /// Actively streaming reasoning tokens (bytes received in this response).
    Reasoning { bytes: usize },
    /// Actively streaming response text (bytes received in this response).
    Responding { bytes: usize },
    /// Running one or more tool calls (`total` active right now).
    RunningTools { total: usize },
    /// Auxiliary progress (e.g. context compaction).
    Progress {
        purpose: String,
        completed: usize,
        total: usize,
    },
    /// Evaluating stop policy / hooks after a candidate response.
    CheckingStop,
}

/// One row of [`Agents::entries`].
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub parent: String,
    pub depth: usize,
    pub state: State,
    pub provider: ProviderId,
    pub model: String,
    pub effort: Option<String>,
    pub cwd: PathBuf,
    pub computer: Option<String>,
    pub tools: Option<Vec<String>>,
    /// The call it is running now: tool name and arguments, for a frontend to
    /// draw with its own tool renderer.
    pub activity: Option<(String, String)>,
    /// Current live step of a running turn and when this step began.
    pub step: Option<(LiveStep, Instant)>,
    /// When the current turn started, and how many tool calls it has made.
    pub turn: Option<(Instant, usize)>,
    /// Running background tasks owned by this agent.
    pub bg_tasks: usize,
    /// Why its last turn failed, cleared once a turn succeeds.
    pub last_error: Option<String>,
    pub last_reply: Option<String>,
    pub turns: u32,
    pub cost: Cost,
    /// Distinct requesters owed a reply, not suspended tool calls.
    pub waiting: Vec<String>,
    /// Requests whose answer waits for a background task their turn waits on.
    pub held: Option<Held>,
    /// Stable for the agent's life: an index into a frontend's palette.
    pub colour: usize,
    pub journal: Option<PathBuf>,
}

/// Requests held for a background task ([`Entry::held`]): the turn that
/// would have answered them ended waiting on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The task's `future_id`.
    pub task: String,
    /// The held requests, by number.
    pub requests: Vec<u64>,
}

impl std::fmt::Display for Held {
    /// `waiting on task <id> for request #7` (`requests #7, #8`).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "waiting on task {} for {}",
            self.task,
            bruh_core::task::requests_named(&self.requests)
        )
    }
}

/// The session's agents. Cheap to clone; every clone is the same table.
///
/// The handle [`Agents::new`] returns, and its clones, *own* the table: when
/// the last of them is dropped every agent in it is stopped and dropped, and
/// with them their operations and processes. Handles made inside this crate —
/// the one each driver runs with and the one in every agent's `agents` tool,
/// the root's included — do not own it. Otherwise a driver holding the table
/// that holds its driver would keep an abandoned tree running forever.
/// [`Agents::shutdown`] is the graceful form of that drop.
#[derive(Clone)]
pub struct Agents {
    shared: Arc<Shared>,
    _owner: Option<Arc<Owner>>,
}

/// Dropped with the last owning handle: the hard teardown of every agent.
struct Owner(Arc<Shared>);

impl Drop for Owner {
    fn drop(&mut self) {
        let slots = self.0.close();
        // Each slot's driver aborts as it drops; their agents' operations,
        // and the process groups those own, go with them.
        drop(slots);
    }
}

struct Shared {
    factory: Arc<dyn Factory>,
    /// The root's tools, from which every other agent's are taken.
    base: Registry,
    /// Tool names never copied to another agent: those each agent registers
    /// for itself, and those plugins the factory installs provide.
    exclude: Vec<String>,
    limits: Managed<Limits>,
    table: Mutex<Table>,
    /// Serializes manifest writes: concurrent saves share one temporary file, and the
    /// last write must reflect the latest table.
    save: Mutex<()>,
    changed: watch::Sender<u64>,
    /// Every event of every agent's turns, by agent name.
    events: tokio::sync::broadcast::Sender<(String, Arc<Event>)>,
    /// Shut down: nothing more is installed.
    closed: std::sync::atomic::AtomicBool,
    /// Native tools each agent gets for itself ([`Agents::add_agent_tools`]).
    agent_tools: Mutex<Vec<Arc<dyn AgentTools>>>,
    /// Serializes panel writes, as `save` does the manifest's.
    panel_save: Mutex<()>,
    /// Bumped whenever the panel changes ([`Agents::panel_changes`]).
    panel_changed: watch::Sender<u64>,
    /// Where the panel was last shown, as a frontend reported it.
    panel_view: Mutex<Option<PanelView>>,
    #[cfg(test)]
    settlement_gate: Mutex<Option<SettlementGate>>,
    #[cfg(test)]
    running_gate: Mutex<Option<SettlementGate>>,
    #[cfg(test)]
    before_running_gate: Mutex<Option<SettlementGate>>,
    #[cfg(test)]
    send_order_waiting: Mutex<Option<Arc<Notify>>>,
    #[cfg(test)]
    before_message_admission: Mutex<Option<MessageAdmissionGate>>,
    #[cfg(test)]
    before_suspend_close_gate: Mutex<Option<SettlementGate>>,
}

#[cfg(test)]
struct SettlementGate {
    name: String,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[cfg(test)]
struct MessageAdmissionGate {
    name: String,
    entered: Arc<Notify>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
async fn wait_at_gate(gate: &Mutex<Option<SettlementGate>>, name: &str) {
    let waiting = {
        let mut gate = gate.lock().unwrap();
        if gate.as_ref().is_some_and(|gate| gate.name == name) {
            gate.take()
        } else {
            None
        }
    };
    if let Some(gate) = waiting {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
}

impl Shared {
    /// Admit no new agent and hand back every slot, for its owner to retire.
    fn close(&self) -> Vec<Slot> {
        let _saving = self.save.lock().unwrap();
        if self.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Vec::new();
        }
        let mut table = self.table.lock().unwrap();
        if table.suspending {
            // Mark only the slots close takes. A concurrent deletion that
            // already took its slot must retain its ordinary reply fallback.
            for slot in &table.slots {
                if slot.spec.journal.is_some() {
                    for request in &slot.pending {
                        if let Some(waiter) = &request.waiter {
                            waiter.park_for_reopen();
                        }
                    }
                }
            }
        }
        let manifest = snapshot_manifest(&table);
        let slots = std::mem::take(&mut table.slots);
        drop(table);
        save_manifest(&self.events, ROOT, manifest);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        slots
    }
}

/// A running agent's driver. Dropping it — with its slot, or with the whole
/// table — aborts it, which drops the agent and everything the agent owns.
struct Driver(tokio::task::JoinHandle<()>);

impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// End removed agents gracefully (their turns already stopped by
/// [`stop_retired`], except a suspension's parked ones): `SIGTERM` the process groups their
/// operations own while those operations still run to reap them, wait up to
/// `grace`, `SIGKILL` the rest, then close their operation tables, abort their
/// drivers, and wait — under one shared `grace` deadline — for the drivers and
/// operation futures to finish dropping.
async fn retire(mut slots: Vec<Slot>, grace: Duration) {
    if slots.is_empty() {
        return;
    }
    let mut terminating = tokio::task::JoinSet::new();
    for slot in &slots {
        let scope = slot.scope.clone();
        terminating.spawn(async move { scope.terminate(grace).await });
    }
    while terminating.join_next().await.is_some() {}
    for slot in &slots {
        slot.operations.close();
        if let Some(driver) = &slot.driver {
            driver.0.abort();
        }
    }
    // One deadline for all of them, not one each.
    let deadline = tokio::time::Instant::now() + grace;
    for slot in &mut slots {
        if let Some(driver) = &mut slot.driver {
            let _ = tokio::time::timeout_at(deadline, &mut driver.0).await;
        }
        let _ = tokio::time::timeout_at(deadline, slot.operations.settled()).await;
    }
}

/// Tell the turns of slots already out of the table to stop. Once the
/// driver observes the stop it finds its slot gone and holds the turn
/// unpolled until abort, so its calls can still reap their processes.
/// A select poll already past the stop check can still poll the turn.
fn stop_retired(slots: &[Slot]) {
    for slot in slots {
        slot.stop.notify_one();
    }
}

/// Retire `slots` in the background when a runtime is available; dropping
/// them is the immediate fallback. We send the stop before returning, but
/// `delete` does not wait for an in-progress driver select poll to finish.
fn retire_later(slots: Vec<Slot>) {
    if slots.is_empty() {
        return;
    }
    stop_retired(&slots);
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn(retire(slots, bruh_core::process::GRACE));
        }
        Err(_) => drop(slots),
    }
}

#[derive(Default)]
struct Table {
    /// Bumped whenever the root changes session; drivers of an older
    /// generation are already aborted, and their late writes are ignored.
    generation: u64,
    root: Option<Inbox>,
    root_generation: u64,
    /// Exact requester identity for this incarnation of the root inbox.
    root_journal: Option<PathBuf>,
    /// Where this session's agents keep their journals and manifest.
    dir: Option<PathBuf>,
    /// A suspension has taken its snapshot: no more agents may be installed.
    suspending: bool,
    slots: Vec<Slot>,
    /// Saved agents that could not be reopened. Keep their exact selection in
    /// the manifest rather than dropping unavailable instances during a save.
    unopened: Vec<Spec>,
    /// Why each of `unopened` failed to reopen, last attempt.
    unopened_errors: std::collections::BTreeMap<String, String>,
    /// Journals of `unopened` agents a restore has begun opening, by name.
    prefetched: std::collections::HashMap<String, Opening>,
    /// Names reserved by a creation or reopen still building its agent, with
    /// the reserving token: no other creation may take one meanwhile.
    building: Vec<(String, u64)>,
    /// Deleted this session, for the record and the panel.
    gone: Vec<ManifestEntry>,
    /// True when `read_manifest` failed on restore; later saves refuse to
    /// overwrite the unreadable manifest on disk.
    manifest_unreadable: bool,
    next_request: u64,
    next_colour: usize,
    /// Never reused, across sessions too: zero belongs to no agent.
    next_life: u64,
    /// What the agents published to the session panel, in first-published order.
    panel: Vec<panel::Section>,
}

/// One agent's incarnation within one session table. A tool outliving either
/// can no longer act, even if a new agent takes the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Life {
    generation: u64,
    serial: u64,
}

/// How an agent comes to be installed.
enum Origin<'a> {
    /// Reopened from its journal; a lower cap must not discard it. It holds
    /// the requests it still owes a reply, so a driver never starts without them.
    Restored { pending: Vec<Request> },
    /// New, through `creator`'s tool, which must still be live.
    Created {
        creator: &'a str,
        life: Option<Life>,
    },
}

/// Refuse an action by `me` unless that exact agent is still live. The root
/// (no life) always is. Called under the table lock, in the same critical
/// section as the action it guards.
fn check_life(table: &Table, me: &str, life: Option<Life>) -> Result<()> {
    let Some(life) = life else {
        return Ok(());
    };
    if life.generation != table.generation {
        bail!("refused: the sender's conversation was replaced");
    }
    if !table
        .slots
        .iter()
        .any(|slot| slot.spec.name == me && slot.life == life.serial)
    {
        bail!("refused: `{me}` was deleted");
    }
    Ok(())
}

/// Static live-agent metadata. Selection lives only in the agent's inbox;
/// a full persisted `Spec` is projected from that effective selection.
struct SlotSpec {
    name: String,
    parent: String,
    cwd: PathBuf,
    computer: Option<String>,
    tools: Option<Vec<String>>,
    plugin_tools: Option<BTreeMap<String, String>>,
    journal: Option<PathBuf>,
    created: u64,
}

impl From<Spec> for SlotSpec {
    fn from(spec: Spec) -> Self {
        Self {
            name: spec.name,
            parent: spec.parent,
            cwd: spec.cwd,
            computer: spec.computer,
            tools: spec.tools,
            plugin_tools: spec.plugin_tools,
            journal: spec.journal,
            created: spec.created,
        }
    }
}

struct ActiveTool {
    id: String,
    name: String,
    args: String,
    started: Instant,
}

/// Keeps an inherited producer's mount in an agent's registry: see
/// [`bruh_core::Inherited`].
type Mount = Box<dyn std::any::Any + Send + Sync>;

struct Slot {
    spec: SlotSpec,
    life: u64,
    depth: usize,
    inbox: Inbox,
    tools: Registry,
    operations: bruh_core::task::Activity,
    state: State,
    activity: Option<(String, String)>,
    active_tools: Vec<ActiveTool>,
    step: Option<(LiveStep, Instant)>,
    last_delta_touch: Option<Instant>,
    turn: Option<(Instant, usize)>,
    last_error: Option<String>,
    last_reply: Option<String>,
    turns: u32,
    cost: Cost,
    pending: Vec<Request>,
    /// A failed fence leaves these requests exclusively to restart recovery.
    parked_requests: Vec<Request>,
    stop: Arc<Notify>,
    /// Request watermark attached to an idle Stop permit.
    idle_stop_through: Option<u64>,
    /// Woken when a pause ends.
    resume: Arc<Notify>,
    driver: Option<Driver>,
    suspension: Arc<Suspension>,
    /// The process groups its operations own, for a graceful retirement.
    scope: bruh_core::process::Scope,
    /// Its accepted history, read without its journal.
    snapshots: bruh_core::snapshot::SnapshotHandle,
    colour: usize,
    /// A held turn's eligible final and exactly the requests it covered.
    held_said: Option<(String, Vec<u64>)>,
    /// Last committed assistant text for a stopped hold's diagnostic.
    held_last: Option<String>,
    /// This agent's mounts of inherited producers (MCP): dropped with it.
    _mounts: Vec<Mount>,
    /// A descendant's result this agent would have passed to its creator, held
    /// because its turn ended waiting on background work. On release the
    /// creator receives the new final, the saved text, or a stop/failure diagnostic.
    held_forward: Option<String>,
}

impl Slot {
    fn request_watermark(&self) -> u64 {
        self.pending.iter().map(|request| request.id).max().unwrap_or(0)
    }

    fn current_spec(&self) -> Spec {
        let settings = self
            .inbox
            .snapshot()
            .settings
            .expect("installed agents publish effective settings");
        Spec {
            name: self.spec.name.clone(),
            parent: self.spec.parent.clone(),
            provider: settings.provider,
            model: settings.model,
            effort: settings.effort,
            cwd: self.spec.cwd.clone(),
            computer: self.spec.computer.clone(),
            tools: self.spec.tools.clone(),
            plugin_tools: self.spec.plugin_tools.clone(),
            journal: self.spec.journal.clone(),
            deleted: false,
            created: self.spec.created,
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.scope.kill();
        self.operations.close();
    }
}

struct Request {
    id: u64,
    from: String,
    /// The queued envelope, withdrawn if the request is answered unread.
    input: Option<u64>,
    /// An [`Answer`] awaiting this request's answer instead of the inbox.
    waiter: Option<answer::Waiter>,
    /// Accepted into history by an earlier life of this agent (RFC 0035): the
    /// turn it cut off, continued, answers it, though this life never read it.
    carried: bool,
    /// Held for the background task with this `future_id`: a turn that would
    /// have answered it ended waiting on that task, so the next turn to end
    /// with no waited-on task outstanding answers it (`docs/specs/agents.md`,
    /// "A request waits for the task its turn waits on").
    held: Option<String>,
}

impl Request {
    fn park_for_reopen(self) -> Self {
        if let Some(waiter) = &self.waiter { waiter.park_for_reopen(); }
        self
    }
}

/// A host shutdown that leaves running turns running (RFC 0035): the driver
/// is asked to suspend, and says when it has.
struct Suspension {
    requested: watch::Sender<bool>,
    done: watch::Sender<bool>,
}

impl Suspension {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requested: watch::channel(false).0,
            done: watch::channel(false).0,
        })
    }
}

/// Resolves once `suspension` was requested.
async fn requested(requested: &mut watch::Receiver<bool>) {
    let _ = requested.wait_for(|requested| *requested).await;
}

/// Suspend the agent, tell the host, and wait to be dropped by its retirement:
/// returning would drop the agent and with it processes their grace protects.
async fn park_suspended(agent: &mut Agent, suspension: &Suspension) -> ! {
    agent.suspend();
    suspension.done.send_replace(true);
    retired().await
}

/// What a sender gets back from [`Agents::send`].
pub enum Sent {
    /// Queued, not necessarily submitted to the recipient model; no reply.
    Note,
    /// Queued; the request's eventual outcome will reach the sender's inbox.
    Request { id: u64 },
}

impl Agents {
    pub fn new(
        factory: Arc<dyn Factory>,
        base: Registry,
        exclude: Vec<String>,
        limits: Limits,
    ) -> Self {
        Self::with_managed_limits(factory, base, exclude, Managed::fixed(limits))
    }

    /// Each creation pins the current limits. Reloads affect later creations,
    /// without deleting existing agents or replacing the session's table.
    pub fn with_managed_limits(
        factory: Arc<dyn Factory>,
        base: Registry,
        exclude: Vec<String>,
        limits: Managed<Limits>,
    ) -> Self {
        let (changed, _) = watch::channel(0);
        let (events, _) = tokio::sync::broadcast::channel(4096);
        let shared = Arc::new(Shared {
            factory,
            base,
            exclude,
            limits,
            table: Mutex::new(Table::default()),
            save: Mutex::new(()),
            changed,
            events,
            closed: std::sync::atomic::AtomicBool::new(false),
            agent_tools: Mutex::new(Vec::new()),
            panel_save: Mutex::new(()),
            panel_changed: watch::channel(0).0,
            panel_view: Mutex::new(None),
            #[cfg(test)]
            settlement_gate: Mutex::new(None),
            #[cfg(test)]
            running_gate: Mutex::new(None),
            #[cfg(test)]
            before_running_gate: Mutex::new(None),
            #[cfg(test)]
            send_order_waiting: Mutex::new(None),
            #[cfg(test)]
            before_message_admission: Mutex::new(None),
            #[cfg(test)]
            before_suspend_close_gate: Mutex::new(None),
        });
        Agents {
            _owner: Some(Arc::new(Owner(shared.clone()))),
            shared,
        }
    }

    /// The same table, without owning it: for drivers and tools.
    fn handle(&self) -> Agents {
        Agents {
            shared: self.shared.clone(),
            _owner: None,
        }
    }

    /// Count of child agents currently running a turn or owning open background tasks.
    /// Idle persisted agents are excluded.
    pub fn active_count(&self) -> usize {
        let table = self.shared.table.lock().unwrap();
        table
            .slots
            .iter()
            .filter(|slot| slot.state == State::Running || slot.operations.tally().running > 0)
            .count()
    }

    /// Total owned process groups across all child agents.
    pub fn active_process_count(&self) -> usize {
        let table = self.shared.table.lock().unwrap();
        table
            .slots
            .iter()
            .map(|slot| slot.scope.group_count())
            .sum()
    }

    /// End every agent gracefully (see [`retire`]) and admit no new one. The
    /// table stays usable for reading; its owner calls this before dropping
    /// it on a normal close, quit or session end. Bounded by about `grace`
    /// twice over, however the agents behave.
    pub async fn shutdown(&self, grace: Duration) {
        // Stopped first, so no agent takes another step during the grace.
        let slots = self.shared.close();
        stop_retired(&slots);
        retire(slots, grace).await;
    }

    /// End every agent for a host shutdown whose agents another executor
    /// continues (RFC 0035), and admit no new one. Unlike
    /// [`shutdown`](Self::shutdown) nothing is stopped or answered: a running
    /// turn is dropped where it is and its journal keeps saying it is running,
    /// requests it holds stay owed, and no requester is told "was stopped".
    /// Reopening the agents (`restore`) from the same journals continues them.
    /// Their processes then end as in `shutdown`, within about `grace`.
    pub async fn suspend(&self, grace: Duration) {
        let suspensions: Vec<_> = {
            let mut table = self.shared.table.lock().unwrap();
            table.suspending = true;
            table
                .slots
                .iter()
                .map(|slot| slot.suspension.clone())
                .collect()
        };
        for suspension in &suspensions {
            suspension.requested.send_replace(true);
        }
        #[cfg(test)]
        wait_at_gate(&self.shared.before_suspend_close_gate, ROOT).await;
        let slots = self.shared.close();
        // A driver acknowledges once its agent no longer commits anything, so
        // no journal write races the processes' retirement below.
        let deadline = tokio::time::Instant::now() + grace;
        for suspension in &suspensions {
            let mut done = suspension.done.subscribe();
            let _ = tokio::time::timeout_at(deadline, done.wait_for(|done| *done)).await;
        }
        retire(slots, grace).await;
    }

    /// Gracefully shut down every child agent and all process scopes (including
    /// an optional `root_scope`) under ONE shared `timeout` deadline, reporting
    /// `(remaining_processes, active_agents, remaining_duration)` on change and
    /// escalating immediately to `SIGKILL` when `kill_now` becomes `true`.
    pub async fn shutdown_observed<F>(
        &self,
        timeout: Duration,
        kill_now: watch::Receiver<bool>,
        root_scope: Option<bruh_core::process::Scope>,
        mut on_progress: F,
    ) where
        F: FnMut(usize, usize, Duration),
    {
        let mut slots = self.shared.close();
        let active_agents = slots
            .iter()
            .filter(|slot| slot.state == State::Running || slot.operations.tally().running > 0)
            .count();
        stop_retired(&slots);
        let mut scopes: Vec<bruh_core::process::Scope> = root_scope.into_iter().collect();
        for slot in &slots {
            scopes.push(slot.scope.clone());
        }
        bruh_core::process::terminate_scopes_observed(
            &scopes,
            timeout,
            kill_now,
            |processes, remaining| {
                on_progress(
                    processes,
                    if processes > 0 { active_agents } else { 0 },
                    remaining,
                );
            },
        )
        .await;
        for slot in &slots {
            slot.operations.close();
            if let Some(driver) = &slot.driver {
                driver.0.abort();
            }
        }
        let settle = tokio::time::Instant::now() + bruh_core::process::GRACE;
        for slot in &mut slots {
            if let Some(driver) = &mut slot.driver {
                let _ = tokio::time::timeout_at(settle, &mut driver.0).await;
            }
            let _ = tokio::time::timeout_at(settle, slot.operations.settled()).await;
        }
    }

    /// Changes whenever anything in [`entries`](Self::entries) does.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.changed.subscribe()
    }

    /// Every event of every agent's turns, named, as its turn emits them: for
    /// a frontend that shows agents live. The root's are not here; its
    /// frontend already has them. A receiver that falls more than 4096 events
    /// behind is told it lagged, and should rebuild from the journals.
    pub fn events(&self) -> tokio::sync::broadcast::Receiver<(String, Arc<Event>)> {
        self.shared.events.subscribe()
    }

    /// The tool every agent, the root included, uses to reach the others.
    /// A child's tool acts only while that agent, as it is now, is live.
    pub fn tool(&self, me: &str) -> AgentsTool {
        let life = (me != ROOT).then(|| {
            let table = self.shared.table.lock().unwrap();
            Life {
                generation: table.generation,
                serial: table
                    .slots
                    .iter()
                    .find(|slot| slot.spec.name == me)
                    .map_or(0, |slot| slot.life),
            }
        });
        AgentsTool::new(self.handle(), me, life)
    }

    /// Register `me`'s `agents.*` nested operations in `registry` when
    /// `registry` has a coordinator to call them from. Created agents get
    /// theirs from this table; this is for the root, after its coordinator is
    /// registered.
    pub fn register_tools(
        &self,
        registry: &Registry,
        me: &str,
    ) -> std::result::Result<(), bruh_core::tool::Rejected> {
        let life = self.tool(me).life();
        script::register(registry, &self.handle(), me, life)
    }

    /// A serial for an agent about to be built, and its life in this table.
    fn new_life(&self) -> Life {
        let mut table = self.shared.table.lock().unwrap();
        table.next_life += 1;
        Life {
            generation: table.generation,
            serial: table.next_life,
        }
    }

    /// Start (or restart, after the root changed session) with an empty table
    /// for this root. Agents of the previous root are stopped; their journals
    /// stay where they are.
    pub fn attach_root(&self, inbox: Inbox, journal: Option<&Path>) {
        let saving = self.shared.save.lock().unwrap();
        let mut table = self.shared.table.lock().unwrap();
        let manifest = if self
            .shared
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            None
        } else {
            snapshot_manifest(&table)
        };
        retire_later(std::mem::take(&mut table.slots));
        table.generation += 1;
        table.manifest_unreadable = false;
        table.unopened.clear();
        table.unopened_errors.clear();
        table.prefetched.clear();
        table.building.clear();
        table.gone.clear();
        let root = inbox.snapshot();
        table.root_generation = root.generation;
        table.root_journal = root.session_path;
        table.root = Some(inbox);
        table.dir = journal.map(agents_dir);
        table.next_colour = 0;
        let (sections, unreadable) = panel::load(table.dir.as_deref());
        table.panel = sections;
        drop(table);
        save_manifest(&self.shared.events, ROOT, manifest);
        drop(saving);
        if let Some(error) = unreadable {
            let _ = self
                .shared
                .events
                .send((ROOT.to_string(), Arc::new(Event::Error(error))));
        }
        self.shared
            .panel_changed
            .send_modify(|n| *n = n.wrapping_add(1));
        self.touch();
    }

    /// The session panel's sections, every agent's, in first-published order
    /// (`docs/specs/panel.md`).
    pub fn panel(&self) -> Vec<PanelSection> {
        panel::snapshot(self)
    }

    /// Changes whenever the panel does.
    pub fn panel_changes(&self) -> watch::Receiver<u64> {
        self.shared.panel_changed.subscribe()
    }

    /// Where a frontend shows the panel now: what `panel.set` and
    /// `panel.patch` tell the agent about the room it has. The last report
    /// wins; `None` when no frontend shows it.
    pub fn set_panel_view(&self, view: Option<PanelView>) {
        *self.shared.panel_view.lock().unwrap() = view;
    }

    /// Reopen every agent the root's manifest lists, idle, from its journal.
    /// Returns the names restored and, separately, what could not be.
    pub async fn restore(&self) -> (Vec<String>, Vec<String>) {
        let (dir, generation) = {
            let table = self.shared.table.lock().unwrap();
            (table.dir.clone(), table.generation)
        };
        let Some(dir) = dir else {
            return (Vec::new(), Vec::new());
        };
        let specs = {
            // Install the manifest snapshot before a concurrent delete can
            // commit a newer one. A stale restore must not resurrect its agents.
            let _saving = self.shared.save.lock().unwrap();
            let mut table = self.shared.table.lock().unwrap();
            if table.generation != generation {
                return (
                    Vec::new(),
                    vec!["the session changed while agents were being restored".into()],
                );
            }
            let entries = match read_manifest_entries(&dir) {
                Ok(entries) => entries,
                Err(error) => {
                    table.manifest_unreadable = true;
                    return (Vec::new(), vec![diagnostic_error(&error)]);
                }
            };
            table.gone = entries.iter().filter(|entry| entry.spec.deleted).cloned().collect();
            let specs: Vec<_> = entries.into_iter().filter_map(|entry| {
                (!entry.spec.deleted).then_some(entry.spec)
            }).collect();
            table.unopened = specs.iter().filter(|spec| {
                !table.slots.iter().any(|slot| slot.spec.name == spec.name)
            }).cloned().collect();
            if let Some(inbox) = table.root.clone() {
                let root_generation = table.root_generation;
                self.replay_deleted_replies(&mut table, &inbox, root_generation);
            }
            specs
        };
        let mut restored = Vec::new();
        let mut failed = Vec::new();
        let mut journals = Prefetch::new(&self.shared, generation, &specs);
        // Parents first: the manifest is in creation order.
        for spec in specs {
            // A message may have revived it meanwhile, or be reviving it,
            // with the journal opened for it here.
            let (open, reviving) = {
                let table = self.shared.table.lock().unwrap();
                (
                    table.slots.iter().any(|slot| slot.spec.name == spec.name),
                    table.building.iter().any(|(name, _)| *name == spec.name),
                )
            };
            journals.reached(&spec.name);
            if open {
                restored.push(spec.name.clone());
            }
            if open || reviving {
                continue;
            }
            match self.reopen(&spec, generation).await {
                Ok(()) => restored.push(spec.name.clone()),
                Err(error) => {
                    let reason = diagnostic_error(&error);
                    let mut table = self.shared.table.lock().unwrap();
                    if table.generation == generation {
                        table
                            .unopened_errors
                            .insert(spec.name.clone(), reason.clone());
                    }
                    drop(table);
                    failed.push(format!("{}: {reason}", spec.name));
                }
            }
        }
        self.touch();
        (restored, failed)
    }

    /// Try again to reopen `name` when it is a saved agent that could not be
    /// reopened (its computer was unavailable, say), so a message reaches it
    /// rather than failing. Nothing for any other name; a failure keeps it
    /// saved and returns why.
    pub async fn revive(&self, name: &str) -> Result<()> {
        let (spec, generation, life) = {
            let mut table = self.shared.table.lock().unwrap();
            if table.building.iter().any(|(building, _)| building == name) {
                return Ok(());
            }
            let Some(spec) = table
                .unopened
                .iter()
                .find(|spec| spec.name == name)
                .cloned()
            else {
                return Ok(());
            };
            let life = reserve(&mut table, name);
            (spec, table.generation, life)
        };
        let _reserved = Reservation {
            agents: self.handle(),
            name: name.to_string(),
            life,
        };
        match self.reopen(&spec, generation).await {
            Ok(()) => {
                self.save();
                self.touch();
                Ok(())
            }
            Err(error) => {
                let reason = diagnostic_error(&error);
                let mut table = self.shared.table.lock().unwrap();
                if table.generation == generation
                    && table.unopened.iter().any(|spec| spec.name == name)
                {
                    table
                        .unopened_errors
                        .insert(name.to_string(), reason.clone());
                }
                drop(table);
                self.touch();
                bail!(
                    "`{name}` is a saved agent that could not be reopened: {reason}. Retry \
                     later, or delete it to reuse the name"
                )
            }
        }
    }

    /// A journal a restore opened ahead for `spec` and a failed reopen did
    /// not use is closed again before this returns, so a later attempt finds
    /// no writer left behind.
    /// One left by a reopen that is cancelled leaves the table with it, and
    /// closes once its blocking open finishes.
    async fn reopen(&self, spec: &Spec, generation: u64) -> Result<()> {
        let unclaimed = Unclaimed {
            shared: &self.shared,
            generation,
            name: &spec.name,
        };
        let reopened = self.reopen_from(spec, generation).await;
        if reopened.is_err()
            && let Some(unused) = unclaimed.take()
        {
            drop(unused.await);
        }
        reopened
    }

    async fn reopen_from(&self, spec: &Spec, generation: u64) -> Result<()> {
        let limits = self.shared.limits.pin()?;
        let (depth, creator) = {
            let table = self.shared.table.lock().unwrap();
            (
                depth_of(&table, &spec.parent).context("its parent is gone")? + 1,
                self.creator_tools(&table, &spec.parent)?,
            )
        };
        let life = self.new_life();
        if life.generation != generation {
            bail!("the session changed while the agent was being restored");
        }
        let creator = creator.snapshot();
        let (tools, mounts) = self.child_tools(spec, life, &creator)?;
        let mut build_spec = spec.clone();
        build_spec.plugin_tools = Some(Self::plugin_scope(spec, &creator));
        let mut spec = spec.clone();
        if spec.plugin_tools.is_none() {
            spec.plugin_tools.clone_from(&build_spec.plugin_tools);
        }
        let mut agent = self
            .shared
            .factory
            .build(Build {
                spec: build_spec,
                preamble: preamble(&spec.name, &spec.parent),
                tools,
            })
            .await?;
        anyhow::ensure!(
            agent.provider_id() == spec.provider,
            "saved provider `{}` is unavailable; the factory selected `{}` instead",
            spec.provider,
            agent.provider_id(),
        );
        let mut owed = Owed::default();
        if let Some(path) = &spec.journal {
            // Taken now, not earlier: a restore may have begun opening it
            // while this agent was being built.
            let prefetched = {
                let mut table = self.shared.table.lock().unwrap();
                (table.generation == generation)
                    .then(|| table.prefetched.remove(&spec.name))
                    .flatten()
            };
            let opening = prefetched.unwrap_or_else(|| open_journal(&self.shared.factory, path));
            let (writer, records) = opening.await??;
            agent = agent.with_session(writer);
            let fold = bruh_core::durable::Durable::fold(&records);
            let watermark = self.reply_inventory_watermark(&spec.name, &agent)?;
            // Not `resume`: a turn this agent was in the middle of continues
            // on its own, and what it owed its requesters is still owed.
            let recovery = agent.recover(records)?;
            owed = self.recovered_requests(&spec.name, &mut agent, &fold, &recovery)?;
            owed.highest = owed.highest.max(watermark);
        }
        // Request numbers continue from the highest this agent has seen, so
        // a new request can never be mistaken for one answered in a past life.
        // Compaction rewrites the projection, not the durable append records.
        let mut consumed = TurnReply::default();
        for record in agent.records() {
            if let SessionRecord::Item(item) = record {
                consumed.record(item);
            }
        }
        let seen = consumed.ids.last().copied().unwrap_or(0).max(owed.highest);
        let turns = history(agent.items());
        let last_reply = agent.last_final_response().map(str::to_owned);
        {
            let mut table = self.shared.table.lock().unwrap();
            table.next_request = table.next_request.max(seen);
        }
        // A lower configured cap must not discard agents from a saved session.
        let name = spec.name.clone();
        let origin = Origin::Restored {
            pending: owed.pending,
        };
        self.install(spec, life, depth, agent, mounts, &limits, origin)?;
        let mut table = self.shared.table.lock().unwrap();
        if let Some(slot) = slot_mut(&mut table, &name) {
            slot.turns = turns;
            slot.last_reply = last_reply;
        }
        Ok(())
    }

    fn reply_inventory_watermark(&self, name: &str, agent: &Agent) -> Result<u64> {
        let Some(prefix) = durable_reply_prefix(agent) else { return Ok(0); };
        let table = self.shared.table.lock().unwrap();
        let ancestors = table.slots.iter().filter(|slot| is_descendant(&table, name, &slot.spec.name));
        let mut highest = 0;
        for inbox in table.root.iter().chain(ancestors.map(|slot| &slot.inbox)) {
            anyhow::ensure!(inbox.reply_inventory_known(), "cannot restore {name}: a requester’s durable inbox could not be read");
            highest = highest.max(inbox.reply_watermark(&prefix));
        }
        Ok(highest)
    }

    /// What a reopened agent still owes its requesters (RFC 0035), after
    /// `recovery` of its journal.
    ///
    /// Recipient-owned stages are acknowledged without reconstructing the reply.
    /// An unreadable ancestor inbox defers opening the worker: neither its
    /// allocator nor a continued turn can proceed with an incomplete inventory.
    /// Otherwise a request accepted by a cut-off turn is carried into its
    /// continuation; an unfinished delivery from a finished turn falls back
    /// to that turn's recorded outcome, once per requester. An unanswered request still queued
    /// in the durable inbox runs as it would have. Nobody awaits any of them any more
    /// (an `Answer` lived in the dead process), so replies go to inboxes.
    fn recovered_requests(
        &self,
        name: &str,
        agent: &mut Agent,
        fold: &bruh_core::durable::Durable,
        recovery: &bruh_core::agent::Recovery,
    ) -> Result<Owed> {
        use bruh_core::durable::Outcome;
        let mut owed = Owed::default();
        let numeric = |id: &str| id.parse::<u64>().ok();
        let replied: BTreeSet<u64> = agent.records().iter().filter_map(|record| match record {
            SessionRecord::Durable(bruh_core::durable::Fact::Replied { id }) => numeric(id),
            _ => None,
        }).collect();
        owed.highest = replied.last().copied().unwrap_or(0);
        let inbox = agent.inbox();
        for (input, request) in inbox.stored_requests() {
            let Some(id) = numeric(&request.id) else {
                continue;
            };
            owed.highest = owed.highest.max(id);
            owed.pending.push(Request {
                id,
                from: request.from,
                input,
                waiter: None,
                carried: false,
                held: None,
            });
        }
        let mut accepted: Vec<(u64, String)> = fold
            .owed
            .iter()
            .filter_map(|(id, from)| Some((numeric(id)?, from.clone())))
            .collect();
        for (id, _) in &accepted {
            owed.highest = owed.highest.max(*id);
        }
        // If the process exited between staging and Replied, the recipient
        // already owns that exact reply; never infer another from last turn.
        let staged: Vec<u64> = {
            let table = self.shared.table.lock().unwrap();
            accepted.iter().filter_map(|(id, from)| {
                let key = durable_reply_key(agent, *id)?;
                inbox_of(&table, from)?.has_taken_reply(&key).then_some(*id)
            }).collect()
        };
        for id in &staged {
            agent.record_fact(bruh_core::durable::Fact::Replied { id: id.to_string() })?;
        }
        accepted.retain(|(id, _)| !staged.contains(id));
        let (rejected, rest): (Vec<_>, Vec<_>) = accepted.into_iter()
            .partition(|(id, _)| fold.discarded_replies.contains_key(&id.to_string()));
        for (id, from) in rejected {
            let key = id.to_string();
            let acknowledged = {
                let table = self.shared.table.lock().unwrap();
                settle_driver_requests(&table, agent, name, vec![Request {
                    id, from, input: None, waiter: None, carried: false, held: None,
                }], Err(&fold.discarded_replies[&key]), &mut Vec::new())
            };
            if !acknowledged.is_empty() { agent.record_fact(bruh_core::durable::Fact::Replied { id: key })?; }
        }
        let accepted = rest;
        // A request held for a task its journal still has open, its notice
        // not delivered, keeps waiting for it: that task, restored, still
        // ends with a notice (lost, or its reattached completion) that wakes
        // this agent to answer.
        let held_for = |id: u64| -> Option<String> {
            let task = fold.held.get(&id.to_string())?;
            fold.tasks
                .iter()
                .any(|open| open.task.id == *task && !open.notified)
                .then(|| task.clone())
        };
        for task in accepted.iter().filter_map(|(id, _)| held_for(*id)) {
            agent.tasks().mark_waited_on(&task);
        }
        if agent.is_working() {
            owed.pending
                .extend(accepted.into_iter().map(|(id, from)| Request {
                    id,
                    from,
                    input: None,
                    waiter: None,
                    carried: true,
                    held: held_for(id),
                }));
            return Ok(owed);
        }
        let (held, accepted): (Vec<_>, Vec<_>) = accepted
            .into_iter()
            .partition(|(id, _)| held_for(*id).is_some());
        owed.pending
            .extend(held.into_iter().map(|(id, from)| Request {
                id,
                from,
                input: None,
                waiter: None,
                carried: false,
                held: held_for(id),
            }));
        if accepted.is_empty() {
            return Ok(owed);
        }
        let outcome = match (&recovery.gave_up, fold.working) {
            (Some(reason), _) => Some(Outcome::Failed {
                reason: reason.clone(),
            }),
            (None, true) => Some(Outcome::Done),
            (None, false) => fold.last.clone(),
        };
        let text = match outcome {
            Some(Outcome::Stopped) => format!("{name} was stopped"),
            Some(Outcome::Failed { reason }) if reason.is_empty() => format!("{name} failed"),
            Some(Outcome::Failed { reason }) => format!("{name} failed: {reason}"),
            Some(Outcome::Done) | None => agent
                .last_final_response()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("(no reply)")
                .to_owned(),
        };
        let mut delivered = BTreeSet::new();
        {
            let table = self.shared.table.lock().unwrap();
            let mut requesters: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
            for (id, from) in &accepted {
                requesters.entry(from).or_default().push(*id);
            }
            for (from, ids) in requesters {
                if reply_to_one(&table, name, from, &ids, &text) {
                    delivered.insert(from.to_owned());
                }
            }
        }
        // A requester that is not here (it could not be reopened) keeps its
        // reply owed for the next executor.
        for (id, from) in &accepted {
            if delivered.contains(from) {
                let _ = agent.record_fact(bruh_core::durable::Fact::Replied { id: id.to_string() });
            }
        }
        Ok(owed)
    }

    /// Resolve a script/tool spawn against its creator without confusing a
    /// remote path with the controller's filesystem. Authority is checked before
    /// resolution and again when creation installs the child.
    pub(crate) fn resolve_location_as(
        &self,
        creator: &str,
        life: Option<Life>,
        computer: Option<&str>,
        cwd: Option<&Path>,
        ctx: &bruh_core::tool::ToolCtx,
    ) -> Result<Location> {
        let creator = {
            let table = self.shared.table.lock().unwrap();
            check_life(&table, creator, life)?;
            let computer = table
                .slots
                .iter()
                .find(|slot| slot.spec.name == creator)
                .and_then(|slot| slot.spec.computer.clone());
            Location {
                computer,
                cwd: ctx.cwd.clone(),
            }
        };
        self.shared
            .factory
            .resolve_location(computer, cwd, &creator)
    }

    /// Create an agent for `creator`. `cwd` is already resolved on its target.
    pub async fn create(&self, creator: &str, request: Create) -> Result<Entry> {
        self.create_as(creator, None, request).await
    }

    /// [`Self::create`] through `creator`'s own tool, which must still be live
    /// both when it asks and when the new agent is installed.
    pub(crate) async fn create_as(
        &self,
        creator: &str,
        creator_life: Option<Life>,
        request: Create,
    ) -> Result<Entry> {
        self.build_agent(creator, creator_life, request)
            .await
            .map(|(entry, _)| entry)
    }

    /// Create an agent for `creator` and ask it `task` as its first request,
    /// in one step: [`Self::create`], then [`Self::ask`]. The new agent comes
    /// back [`Owned`] by the caller, with the [`Answer`] to its task. When the
    /// agent is created but the request cannot be queued, the agent stays.
    pub async fn create_with_task(
        &self,
        creator: &str,
        request: Create,
        task: &str,
    ) -> Result<Started> {
        self.create_with_task_as(creator, None, request, task).await
    }

    pub(crate) async fn create_with_task_as(
        &self,
        creator: &str,
        creator_life: Option<Life>,
        request: Create,
        task: &str,
    ) -> Result<Started> {
        let (agent, life) = self.build_agent(creator, creator_life, request).await?;
        let owned = Owned::new(self.handle(), &agent.name, life);
        let answer = self.ask_at(creator, &agent.name, task, creator_life)?;
        Ok(Started {
            agent,
            owned,
            answer,
        })
    }

    /// Build, journal and install a new agent; its entry and incarnation.
    async fn build_agent(
        &self,
        creator: &str,
        creator_life: Option<Life>,
        request: Create,
    ) -> Result<(Entry, Life)> {
        validate_name(&request.name)?;
        let limits = self.shared.limits.pin()?;
        let (depth, settings, creator_selection, creator_computer, creator_tools, dir, life) = {
            let mut table = self.shared.table.lock().unwrap();
            check_life(&table, creator, creator_life)?;
            if let Some(taken) = name_taken(&table, &request.name) {
                return Err(taken);
            }
            limits.check_capacity(table.slots.len())?;
            let depth = depth_of(&table, creator).context("unknown creator")? + 1;
            if depth > limits.depth {
                bail!("agents this deep cannot create agents of their own");
            }
            let inbox = inbox_of(&table, creator).context("unknown creator")?;
            let settings = inbox.snapshot().settings;
            let creator_selection = table
                .slots
                .iter()
                .find(|slot| slot.spec.name == creator)
                .and_then(|slot| slot.spec.tools.clone());
            let creator_computer = table
                .slots
                .iter()
                .find(|slot| slot.spec.name == creator)
                .and_then(|slot| slot.spec.computer.clone());
            let creator_tools = self.creator_tools(&table, creator)?;
            let life = reserve(&mut table, &request.name);
            (
                depth,
                settings,
                creator_selection,
                creator_computer,
                creator_tools,
                table.dir.clone(),
                life,
            )
        };
        let _reserved = Reservation {
            agents: self.handle(),
            name: request.name.clone(),
            life,
        };
        let settings = settings.context("the creator has no model yet")?;
        let provider = request.provider.unwrap_or(settings.provider.clone());
        let same_provider = provider == settings.provider;
        let effort = match (request.effort, &request.model) {
            (Some(effort), _) => Some(effort),
            // A different model need not take the creator's effort levels.
            (None, None) if same_provider => settings.effort.clone(),
            _ => None,
        };
        let model = match request.model {
            Some(model) => model,
            None if same_provider => settings.model.clone(),
            None => String::new(),
        };
        let creator_catalog = creator_tools.snapshot();
        let tools = match (request.tools, creator_selection) {
            (Some(wanted), Some(allowed)) => {
                let missing: Vec<_> = wanted.iter().filter(|t| !allowed.contains(t)).collect();
                if !missing.is_empty() {
                    bail!(
                        "an agent cannot have tools its creator lacks: {}",
                        missing
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                self.known_tools(&wanted, &creator_catalog)?;
                Some(wanted)
            }
            (Some(wanted), None) => {
                self.known_tools(&wanted, &creator_catalog)?;
                Some(wanted)
            }
            (None, allowed) => allowed,
        };
        let created = now_ms();
        let journal = dir
            .as_ref()
            .map(|dir| dir.join(format!("{}-{created}.jsonl", request.name)));
        let mut spec = Spec {
            name: request.name.clone(),
            parent: creator.to_string(),
            provider,
            model,
            effort,
            cwd: request.cwd,
            computer: request.computer.or(creator_computer),
            tools,
            plugin_tools: None,
            journal: journal.clone(),
            deleted: false,
            created,
        };
        spec.plugin_tools = Some(Self::plugin_scope(&spec, &creator_catalog));
        let (registry, mounts) = self.child_tools(&spec, life, &creator_catalog)?;
        let mut agent = self
            .shared
            .factory
            .build(Build {
                spec: spec.clone(),
                preamble: preamble(&spec.name, &spec.parent),
                tools: registry,
            })
            .await?;
        // The factory fills in the provider's default model when none was
        // named; record what the agent actually runs.
        spec.provider = agent.provider_id();
        spec.model = agent.model().to_string();
        spec.effort = agent.effort().map(str::to_owned);
        if let Some(path) = &journal {
            let meta = Meta {
                provider: agent.provider_id(),
                model: spec.model.clone(),
                cwd: spec.cwd.display().to_string(),
            };
            let factory = self.shared.factory.clone();
            let path = path.clone();
            let writer =
                tokio::task::spawn_blocking(move || factory.create_journal(&path, &meta)).await??;
            agent = agent.with_session(writer);
        }
        let origin = Origin::Created {
            creator,
            life: creator_life,
        };
        self.install(spec.clone(), life, depth, agent, mounts, &limits, origin)?;
        self.save();
        Ok((self.entry(&spec.name).expect("just installed"), life))
    }

    /// Put a built agent in the table and start its driver.
    #[allow(clippy::too_many_arguments)]
    fn install(
        &self,
        spec: Spec,
        life: Life,
        depth: usize,
        agent: Agent,
        mounts: Vec<Mount>,
        limits: &Limits,
        origin: Origin<'_>,
    ) -> Result<()> {
        let mut table = self.shared.table.lock().unwrap();
        if table.suspending
            || self
                .shared
                .closed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            bail!("the session's agents have been shut down");
        }
        if table.generation != life.generation {
            bail!("the session changed while the agent was being built");
        }
        if let Origin::Created { creator, life } = origin {
            check_life(&table, creator, life)?;
        }
        if table.slots.iter().any(|slot| slot.spec.name == spec.name)
            || (matches!(origin, Origin::Created { .. })
                && table.unopened.iter().any(|saved| saved.name == spec.name))
        {
            bail!("an agent called `{}` already exists", spec.name);
        }
        // Builders run concurrently; admission before the await is not enough.
        match origin {
            Origin::Created { .. } => limits.check_capacity(table.slots.len())?,
            Origin::Restored { .. } => {
                anyhow::ensure!(table.unopened.iter().any(|saved| {
                    saved.name == spec.name && saved.created == spec.created && saved.journal == spec.journal
                }), "`{}` is no longer saved as a live agent", spec.name);
                let inbox = agent.inbox();
                let generation = inbox.snapshot().generation;
                self.replay_deleted_replies(&mut table, &inbox, generation);
            }
        }
        let colour = table.next_colour;
        table.next_colour += 1;
        let stop = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let inbox = agent.inbox();
        let tools = agent.tool_registry().clone();
        let operations = agent.tasks().activity();
        let scope = agent.tasks().scope().clone();
        let cost = agent.cost();
        let snapshots = agent.snapshots();
        let name = spec.name.clone();
        let suspension = Suspension::new();
        let driver = tokio::spawn(drive(
            self.handle(),
            life,
            name,
            agent,
            stop.clone(),
            resume.clone(),
            suspension.clone(),
        ));
        let pending = match origin {
            Origin::Restored { pending } => pending,
            Origin::Created { .. } => Vec::new(),
        };
        table.unopened.retain(|saved| saved.name != spec.name);
        table.unopened_errors.remove(&spec.name);
        table.building.retain(|(name, _)| *name != spec.name);
        table.slots.push(Slot {
            spec: spec.into(),
            life: life.serial,
            depth,
            inbox,
            tools,
            operations,
            state: State::Idle,
            activity: None,
            active_tools: Vec::new(),
            step: None,
            last_delta_touch: None,
            turn: None,
            last_error: None,
            last_reply: None,
            turns: 0,
            cost,
            pending,
            parked_requests: Vec::new(),
            stop,
            idle_stop_through: None,
            resume,
            driver: Some(Driver(driver)),
            suspension,
            scope,
            snapshots,
            colour,
            held_said: None,
            held_last: None,
            _mounts: mounts,
            held_forward: None,
        });
        drop(table);
        self.touch();
        Ok(())
    }

    fn creator_tools(&self, table: &Table, creator: &str) -> Result<Registry> {
        if creator == ROOT {
            return Ok(self.shared.base.clone());
        }
        table
            .slots
            .iter()
            .find(|slot| slot.spec.name == creator)
            .map(|slot| slot.tools.clone())
            .context("its parent is gone")
    }

    fn plugin_scope(spec: &Spec, creator: &CatalogSnapshot) -> BTreeMap<String, String> {
        creator
            .all_specs()
            .into_iter()
            .filter_map(|tool| {
                let binding = creator.get(&tool.name)?;
                let owner = binding.plugin_namespace()?;
                if spec
                    .tools
                    .as_ref()
                    .is_some_and(|keep| !keep.contains(&tool.name))
                    || spec.plugin_tools.as_ref().is_some_and(|saved| {
                        saved.get(&tool.name).map(String::as_str) != Some(owner)
                    })
                {
                    return None;
                }
                Some((tool.name, owner.to_owned()))
            })
            .collect()
    }

    /// Refuse tool names the creator lacks, so a typo fails instead of
    /// building an agent with less than was asked for. Names each agent gets
    /// regardless (`agents`, and those it registers itself) are accepted.
    fn known_tools(&self, wanted: &[String], creator: &CatalogSnapshot) -> Result<()> {
        let known: Vec<_> = creator
            .all_specs()
            .into_iter()
            .map(|spec| spec.name)
            .filter(|name| name != "agents" && !self.shared.exclude.contains(name))
            .collect();
        let unknown: Vec<&str> = wanted
            .iter()
            .map(String::as_str)
            .filter(|name| {
                !known.iter().any(|k| k == name)
                    && *name != "agents"
                    && !self.shared.exclude.iter().any(|e| e == name)
            })
            .collect();
        if !unknown.is_empty() {
            bail!(
                "unknown tools: {}; available: {}",
                unknown.join(", "),
                known.join(", ")
            );
        }
        Ok(())
    }

    /// The tools an agent built from `spec` gets: the root's, less those each
    /// agent registers itself, narrowed to `spec.tools`, without `sudo`, and
    /// with its own `agents`. Tools of a producer that follows its own sources
    /// (MCP) are not copied: the producer mounts itself into the registry, and
    /// the returned guards keep those mounts for as long as the agent lives.
    fn child_tools(
        &self,
        spec: &Spec,
        life: Life,
        creator: &CatalogSnapshot,
    ) -> Result<(Registry, Vec<Mount>)> {
        let root = (spec.parent != ROOT).then(|| self.shared.base.snapshot());
        let base = root.as_ref().unwrap_or(creator);
        let own = self.own_tool_names();
        let registry = Registry::new();
        registry.inherit_exposure_policy(&self.shared.base);
        let inherited = self.shared.base.inherited();
        // Own definitions and source exposure, not the advertisement or the
        // current application policy: both are recomposed for the child.
        for tool in base.all_specs() {
            if self.shared.exclude.contains(&tool.name)
                || tool.name == "agents"
                || script::NAMES.contains(&tool.name.as_str())
                || panel::NAMES.contains(&tool.name.as_str())
                || own.contains(&tool.name)
                || spec
                    .tools
                    .as_ref()
                    .is_some_and(|keep| !keep.contains(&tool.name))
            {
                continue;
            }
            let Some(implementation) = base.get(&tool.name) else {
                continue;
            };
            if inherited
                .iter()
                .any(|producer| producer.publishes(implementation.as_ref()))
            {
                continue;
            }
            let owner = implementation.plugin_namespace();
            if creator
                .get(&tool.name)
                .is_none_or(|binding| binding.plugin_namespace() != owner)
                || owner.is_some_and(|namespace| {
                    self.shared.factory.installs_plugin(namespace)
                        || spec.plugin_tools.as_ref().is_some_and(|saved| {
                            saved.get(&tool.name).map(String::as_str) != Some(namespace)
                        })
                })
            {
                continue;
            }
            let implementation = implementation
                .fork_for_agent(&spec.name)
                .unwrap_or(implementation);
            let implementation = match spec.computer.as_deref() {
                Some(computer) => match implementation.scoped_to_computer(computer, &spec.cwd) {
                    Some(scoped) => scoped,
                    None if computer != "local"
                        && (implementation.process().is_some()
                            || implementation.files().is_some()) =>
                    {
                        bail!(
                            "tool `{}` cannot be scoped to computer `{computer}`; no local fallback",
                            tool.name
                        );
                    }
                    None => implementation,
                },
                None => implementation,
            };
            let exposure = base.source_exposure(&tool.name).unwrap_or_default();
            let def = bruh_core::ToolDef {
                asyncness: base.asyncness(&tool.name).unwrap_or_default(),
                concurrency: base.concurrency(&tool.name),
                name: tool.name,
                description: tool.description,
                parameters: tool.parameters,
            };
            let (implementation, def) = without_sudo(implementation, def);
            registry
                .register(implementation, def)?
                .set_exposure(exposure)?;
        }
        let keep: Option<BTreeSet<String>> = spec
            .tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect());
        script::register(&registry, &self.handle(), &spec.name, Some(life))?;
        // After the agent's own tools: they keep their names, and an MCP
        // source colliding with one is refused for this mount only, as in
        // the root's registry.
        let mounts = inherited
            .iter()
            .map(|producer| producer.mount_for_agent(&registry, &spec.name, keep.as_ref()))
            .collect();
        Ok((registry, mounts))
    }

    /// [`Self::child_tools`] without its mounts, for tests of the copied part.
    #[cfg(test)]
    fn tools_for(&self, spec: &Spec, life: Life, creator: &CatalogSnapshot) -> Result<Registry> {
        Ok(self.child_tools(spec, life, creator)?.0)
    }

    /// Send `text` from `from` to `to`: a request when `to` is one of `from`'s
    /// descendants, a note otherwise.
    pub fn send(&self, from: &str, to: &str, text: &str) -> Result<Sent> {
        self.send_at(from, to, text, None)
    }

    pub(crate) fn send_at(
        &self,
        from: &str,
        to: &str,
        text: &str,
        life: Option<Life>,
    ) -> Result<Sent> {
        self.queue(from, to, text, life, None)
            .map(|(sent, _, _)| sent)
    }

    /// Send `message` from `from` to `to`, one of its descendants, as a
    /// request whose answer is awaited rather than queued to `from`'s inbox:
    /// see [`Answer`] for where the answer goes and when it rejects. The
    /// request is queued, exactly as [`Self::send`] queues one, before this
    /// returns successfully. A non-descendant or already-paused target is
    /// refused before preparation. A later refusal may instead report
    /// uncertainty if durable rollback cannot exclude delivery.
    pub fn ask(&self, from: &str, to: &str, message: &str) -> Result<Answer> {
        self.ask_at(from, to, message, None)
    }

    pub(crate) fn ask_at(
        &self,
        from: &str,
        to: &str,
        message: &str,
        life: Option<Life>,
    ) -> Result<Answer> {
        let cell = Arc::new(answer::Cell::default());
        let (sent, generation, requester_life) =
            self.queue(from, to, message, life, Some(cell.clone()))?;
        let Sent::Request { id } = sent else {
            unreachable!("an awaited message is always a request")
        };
        Ok(Answer::new(
            cell,
            self.handle(),
            generation,
            to,
            from,
            requester_life,
            id,
        ))
    }

    /// Queue a request or a note; with `awaited`, only a request, answered
    /// through that cell. Returns the table generation and requester life
    /// captured at admission, for awaited inbox fallback.
    fn queue(
        &self,
        from: &str,
        to: &str,
        text: &str,
        life: Option<Life>,
        awaited: Option<Arc<answer::Cell>>,
    ) -> Result<(Sent, u64, Option<Life>)> {
        if from == to {
            bail!("an agent cannot send to itself");
        }
        let reject_paused = |table: &Table| -> Result<()> {
            if let Some(slot) = table.slots.iter().find(|slot| slot.spec.name == to)
                && let State::Paused(reason) = &slot.state
            {
                bail!("request not queued: {to} paused after {reason}; it resumes when the user speaks");
            }
            Ok(())
        };
        let (inbox, generation, target_generation, target_life, requester_life, request) = {
            let table = self.shared.table.lock().unwrap();
            check_life(&table, from, life).context("message not queued")?;
            let inbox = inbox_of(&table, to).ok_or_else(|| missing(&table, to))?;
            let incarnation = |name| {
                table.slots.iter().find(|slot| slot.spec.name == name).map(|slot| Life {
                    generation: table.generation, serial: slot.life,
                })
            };
            let target_generation = if to == ROOT { table.root_generation } else { inbox.snapshot().generation };
            let request = is_descendant(&table, to, from);
            if request { reject_paused(&table)?; }
            (inbox, table.generation, target_generation, incarnation(to), incarnation(from), request)
        };
        if awaited.is_some() && !request {
            bail!(
                "only an agent below `{from}` answers; `{to}` is not, so a message to it is a \
                 note, which nothing answers"
            );
        }
        // Never wait on another send (or do storage I/O) under the table lock.
        let order = inbox.agent_message_order();
        #[cfg(not(test))]
        let _ordered = order.lock().unwrap();
        #[cfg(test)]
        let _ordered = match order.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(waiting) = self.shared.send_order_waiting.lock().unwrap().as_ref() {
                    waiting.notify_one();
                }
                order.lock().unwrap()
            }
            Err(error) => panic!("agent message order lock: {error}"),
        };
        let validate = |table: &Table| -> Result<()> {
            anyhow::ensure!(
                !self.shared.closed.load(std::sync::atomic::Ordering::Acquire) && !table.suspending,
                "message not queued: the session's agents have been shut down"
            );
            anyhow::ensure!(table.generation == generation, "message not queued: conversation changed");
            check_life(table, from, requester_life.or(life)).context("message not queued")?;
            if let Some(target_life) = target_life {
                check_life(table, to, Some(target_life)).context("message not queued: target changed")?;
            }
            if request { reject_paused(table)?; }
            Ok(())
        };
        let id = {
            let mut table = self.shared.table.lock().unwrap();
            validate(&table)?;
            request.then(|| {
                table.next_request += 1;
                table.next_request
            })
        };
        let (body, owed) = match id {
            Some(id) => (
                format!("[request #{id} from {from}]\n{text}"),
                Some(bruh_core::session::StoredRequest { from: from.to_owned(), id: id.to_string() }),
            ),
            None => (format!("[note from {from}]\n{text}"), None),
        };
        let mut prepared = inbox.prepare_agent_message(target_generation, body, owed)
            .context("message not queued: target conversation changed")?;
        #[cfg(test)]
        {
            let gate = {
                let mut gate = self.shared.before_message_admission.lock().unwrap();
                if gate.as_ref().is_some_and(|gate| gate.name == to) { gate.take() } else { None }
            };
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.recv_timeout(Duration::from_secs(15)).expect("message admission not released");
            }
        }
        let admitting = (|| -> Result<Sent> {
            let mut table = self.shared.table.lock().unwrap();
            validate(&table)?;
            let input = prepared.enqueue().context("message not queued: target conversation changed")?;
            if let Some(id) = id {
                let slot = slot_mut(&mut table, to).expect("validated request target");
                slot.pending.push(Request {
                    id,
                    from: from.to_owned(),
                    input: Some(input),
                    waiter: awaited.map(|cell| answer::Waiter::new(cell, to)),
                    carried: false,
                    held: None,
                });
                publish_requests(slot);
                Ok(Sent::Request { id })
            } else {
                Ok(Sent::Note)
            }
        })();
        let sent = match admitting {
            Ok(sent) => sent,
            Err(refusal) => {
                let durable = prepared.may_have_durable_copy();
                if let Err(cleanup) = prepared.cancel() {
                    return Err(bruh_core::diagnostics::attach(
                        cleanup,
                        "message admission is uncertain: durable cleanup failed to confirm nondelivery; the target may recover the message after reopening",
                        format!("Admission refused after prepare: {refusal:#}"),
                    ));
                }
                if durable {
                    let table = self.shared.table.lock().unwrap();
                    let retired = table.generation != generation || table.suspending
                        || self.shared.closed.load(std::sync::atomic::Ordering::Acquire)
                        || target_life.is_some_and(|life| check_life(&table, to, Some(life)).is_err());
                    if retired {
                        bail!("message admission is uncertain: the target retired during durable preparation and may already have recovered it ({refusal})");
                    }
                }
                return Err(refusal);
            }
        };
        self.touch();
        Ok((sent, generation, requester_life))
    }

    /// Hold the agent `name`, as it is now, for `owner`, one of its ancestors:
    /// see [`Owned`].
    pub fn own(&self, owner: &str, name: &str) -> Result<Owned> {
        self.own_as(owner, None, name)
    }

    pub(crate) fn own_as(&self, owner: &str, life: Option<Life>, name: &str) -> Result<Owned> {
        let table = self.shared.table.lock().unwrap();
        check_life(&table, owner, life)?;
        let Some(slot) = table.slots.iter().find(|slot| slot.spec.name == name) else {
            return Err(missing(&table, name));
        };
        if !is_descendant(&table, name, owner) {
            bail!("only `{name}`'s ancestors can own it");
        }
        let life = Life {
            generation: table.generation,
            serial: slot.life,
        };
        drop(table);
        Ok(Owned::new(self.handle(), name, life))
    }

    /// Stop one incarnation's current turn, or the turn its queued input is
    /// about to start. It also settles an idle agent's held work.
    fn stop_incarnation(&self, name: &str, life: Life) {
        let mut table = self.shared.table.lock().unwrap();
        if table.generation != life.generation {
            return;
        }
        if !table.slots.iter().any(|slot| slot.spec.name == name && slot.life == life.serial) {
            return;
        }
        if signal_stop(&mut table, name) {
            self.touch();
        }
    }

    /// Stop `name`'s current turn or settle its idle held replies as stopped.
    pub fn stop(&self, by: Option<&str>, name: &str) -> Result<()> {
        self.stop_as(by, None, name)
    }

    pub(crate) fn stop_as(&self, by: Option<&str>, life: Option<Life>, name: &str) -> Result<()> {
        let mut table = self.shared.table.lock().unwrap();
        if let Some(by) = by {
            check_life(&table, by, life)?;
        }
        if !table.slots.iter().any(|slot| slot.spec.name == name) {
            // A saved agent that could not reopen has no turn to stop.
            if table.unopened.iter().any(|spec| spec.name == name)
                && by.is_none_or(|by| is_descendant(&table, name, by))
            {
                return Ok(());
            }
            return Err(missing(&table, name));
        }
        if let Some(by) = by
            && !is_descendant(&table, name, by)
        {
            bail!("only `{name}`'s ancestors can stop it");
        }
        if signal_stop(&mut table, name) {
            self.touch();
        }
        Ok(())
    }

    /// Stop and remove `name` and everything below it. Their journals stay.
    pub fn delete(&self, by: Option<&str>, name: &str) -> Result<Vec<String>> {
        self.delete_as(by, None, name)
    }

    pub(crate) fn delete_as(
        &self,
        by: Option<&str>,
        life: Option<Life>,
        name: &str,
    ) -> Result<Vec<String>> {
        let _saving = self.shared.save.lock().unwrap();
        let mut table = self.shared.table.lock().unwrap();
        if self
            .shared
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            bail!("the session's agents have been shut down");
        }
        if let Some(by) = by {
            check_life(&table, by, life)?;
            if by != ROOT && !table.slots.iter().any(|slot| slot.spec.name == by) {
                bail!("`{by}` is not a live agent");
            }
        }
        if parent_of(&table, name).is_none() {
            return Err(missing(&table, name));
        }
        if let Some(by) = by
            && !is_descendant(&table, name, by)
        {
            bail!("only `{name}`'s ancestors can delete it");
        }
        let doomed: Vec<String> = table
            .slots
            .iter()
            .map(|slot| slot.spec.name.clone())
            .chain(table.unopened.iter().map(|spec| spec.name.clone()))
            .filter(|candidate| candidate == name || is_descendant(&table, candidate, name))
            .collect();
        let durable_dir = table.dir.as_ref().filter(|_| !table.manifest_unreadable);
        if table.manifest_unreadable && let Some(dir) = &table.dir {
            // As with creation in an unreadable attachment, retire in memory
            // without replacing the preserved manifest.
            refused_manifest_save(&self.shared.events, ROOT, dir);
        }
        let (mut removed, mut kept): (Vec<_>, Vec<_>) = manifest_entries(&table)
            .into_iter()
            .partition(|entry| !entry.spec.deleted && doomed.contains(&entry.spec.name));
        let mut transfers = BTreeMap::new();
        for entry in &mut removed {
            entry.spec.deleted = true;
            if durable_dir.is_none() || entry.spec.journal.is_none() {
                continue;
            }
            let Some(slot) = table.slots.iter().find(|slot| slot.spec.name == entry.spec.name) else {
                continue;
            };
            let plan = deletion_transfers(&table, slot, &doomed);
            entry.deletion_replies = plan.iter().map(|transfer| transfer.reply.clone()).collect();
            transfers.insert(entry.spec.name.clone(), plan);
        }
        let synced = if let Some(dir) = durable_dir {
            kept.extend(removed.iter().cloned());
            kept.sort_by_key(|entry| entry.spec.created);
            // Fail before removing any live state or publishing any outcome.
            // Rename commits retirement and its complete reply backlog together.
            let directory = replace_manifest(dir, &kept).inspect_err(|error| {
                manifest_save_error(&self.shared.events, ROOT, dir, error);
            }).context("could not commit agent deletion")?;
            directory.sync_all().inspect_err(|error| {
                manifest_save_error(&self.shared.events, ROOT, dir, error);
            })
        } else {
            Ok(())
        };
        let (mut retired, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut table.slots)
            .into_iter()
            .partition(|slot| doomed.contains(&slot.spec.name));
        table.slots = kept;
        let mut names: Vec<_> = retired.iter().map(|slot| slot.spec.name.clone()).collect();
        table.unopened.retain(|spec| {
            if doomed.contains(&spec.name) {
                names.push(spec.name.clone());
                false
            } else {
                true
            }
        });
        for name in &names {
            table.unopened_errors.remove(name);
        }
        let replies: Vec<_> = retired.iter_mut().map(|slot| (
            slot.spec.name.clone(),
            slot.spec.parent.clone(),
            std::mem::take(&mut slot.pending),
            slot.held_forward.take().is_some(),
        )).collect();
        // Gone from the table now; their processes get their grace, then
        // their drivers end. Unopened agents own no running resources.
        retire_later(retired);
        for (name, parent, pending, mut forward) in replies {
            let entry = removed.iter_mut().find(|entry| entry.spec.name == name)
                .expect("a retired slot has a tombstone");
            let text = format!("{name} was deleted");
            let parent_answered = pending.iter().any(|request| request.from == parent);
            let mut pending: Vec<_> = pending.into_iter().map(Some).collect();
            entry.deletion_replies.clear();
            for transfer in transfers.remove(&name).unwrap_or_default() {
                if transfer.positions.is_empty() {
                    forward = false;
                }
                let mut first = transfer.positions.first().and_then(|index| pending[*index].take());
                let waiter = first.as_mut().and_then(|request| request.waiter.as_mut())
                    .map(|waiter| (waiter, text.as_str()));
                let sent = synced.is_ok() && match publish_deletion_reply(
                    &entry.spec, &transfer.reply, &transfer.inbox, transfer.generation, waiter,
                ) {
                    Ok(()) => true,
                    Err(error) => {
                        self.deletion_reply_error(&name, &error);
                        false
                    }
                };
                if !sent {
                    entry.deletion_replies.push(transfer.reply);
                    // The manifest owns this reply. A local failure must not
                    // route a substitute to the requester inbox.
                    drop(first.map(Request::park_for_reopen));
                }
                // The rest of a grouped transfer have no open waiters.
                for index in transfer.positions.into_iter().skip(1) {
                    pending[index] = None;
                }
            }
            reply_to(&table, &name, pending.into_iter().flatten().collect(), Err(&text));
            if forward && !parent_answered {
                reply_to_one(&table, &name, &parent, &[], &text);
            }
        }
        table.gone.extend(removed);
        drop(table);
        self.touch();
        synced.context("agents retired, but could not sync their tombstones")?;
        Ok(names)
    }

    fn deletion_reply_error(&self, name: &str, error: &anyhow::Error) {
        let _ = self.shared.events.send((
            ROOT.to_owned(),
            Arc::new(Event::Error(format!("agents: deletion reply for {name} is still owed: {error:#}"))),
        ));
    }

    fn replay_deleted_replies(&self, table: &mut Table, inbox: &Inbox, generation: u64) {
        let Some(journal) = inbox.durable_journal_path() else { return };
        if !table.gone.iter().any(|entry| entry.deletion_replies.iter().any(|reply| reply.journal == journal)) {
            return;
        }
        let dir = table.dir.as_ref().expect("saved replies have a manifest");
        // This may be a restart after a rename whose directory sync failed.
        if let Err(error) = std::fs::File::open(dir).and_then(|dir| dir.sync_all()) {
            self.deletion_reply_error("the saved agents", &error.into());
            return;
        }
        for entry in &mut table.gone {
            entry.deletion_replies.retain(|reply| {
                if reply.journal != journal {
                    return true;
                }
                match publish_deletion_reply(&entry.spec, reply, inbox, generation, None) {
                    Ok(()) => false,
                    Err(error) => {
                        self.deletion_reply_error(&entry.spec.name, &error);
                        true
                    }
                }
            });
        }
    }

    /// The human spoke: every paused agent may run again.
    pub fn human_input(&self) {
        let mut table = self.shared.table.lock().unwrap();
        for slot in &mut table.slots {
            if matches!(slot.state, State::Paused(_)) {
                slot.state = State::Idle;
                slot.resume.notify_one();
            }
        }
        drop(table);
        self.touch();
    }

    /// The human typing to `name` directly, as to the root: plain input in
    /// its queue, no header, nobody waiting on the answer. Counts as the
    /// human speaking, so paused agents resume.
    pub fn from_human(&self, name: &str, text: &str) -> Result<()> {
        let inbox = inbox_of(&self.shared.table.lock().unwrap(), name)
            .with_context(|| format!("no agent called `{name}`"))?;
        self.human_input();
        inbox.push_user(text);
        Ok(())
    }

    /// What agents can run on: every provider, whether it is ready, and each
    /// model's context window and effort levels; `provider` narrows it to one.
    /// Marks `me`'s own selection, the default for what it creates.
    pub async fn models(&self, me: &str, provider: Option<&ProviderId>) -> Result<String> {
        let providers = self
            .shared
            .factory
            .providers()
            .context("this session cannot list models; agents use their creator's")?;
        let mine = {
            let table = self.shared.table.lock().unwrap();
            inbox_of(&table, me).and_then(|inbox| inbox.snapshot().settings)
        };
        let narrowed = provider.is_some();
        let names: Vec<ProviderId> = match provider {
            Some(name) => {
                if providers.get(name).is_none() {
                    bail!(
                        "unknown provider `{name}` (have: {})",
                        providers
                            .names()
                            .into_iter()
                            .map(|id| id.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                vec![name.clone()]
            }
            None => providers.names(),
        };
        let mut out = String::new();
        if let Some(settings) = &mine {
            out.push_str(&format!(
                "You run on {}/{}{}; agents you create default to that.\n",
                settings.provider,
                settings.model,
                settings
                    .effort
                    .as_ref()
                    .map(|e| format!(" (effort {e})"))
                    .unwrap_or_default()
            ));
        }
        out.push_str(
            "Pass `provider: {type, name}`, `model` and `effort` to create to choose otherwise.\n",
        );
        for name in names {
            let provider = providers.get(&name).expect("listed").clone();
            out.push('\n');
            if let Err(why) = provider.ready() {
                out.push_str(&format!("{name}: not available ({})\n", model_error(&why)));
                continue;
            }
            let mut models = provider.models().await;
            let mut seen = BTreeSet::new();
            models.retain(|model| seen.insert(model.clone()));
            out.push_str(&format!(
                "{name}: ready, default model {}\n",
                provider.default_model()
            ));
            let shown = if narrowed {
                models.len()
            } else {
                models.len().min(MODELS_SHOWN)
            };
            for model in models.iter().take(shown) {
                let window = provider.context_window(model).await;
                let effort = provider.effort_options(model).await;
                let mut line = format!("  {model}");
                if let Some(window) = window {
                    line.push_str(&format!(" · {} context", bruh_core::fmt::abbrev(window)));
                }
                if !effort.levels.is_empty() {
                    line.push_str(&format!(" · effort {}", effort.levels.join(", ")));
                    if let Some(default) = &effort.default {
                        line.push_str(&format!(" (default {default})"));
                    }
                }
                if mine
                    .as_ref()
                    .is_some_and(|s| s.provider == name && &s.model == model)
                {
                    line.push_str(" · yours");
                }
                out.push_str(&line);
                out.push('\n');
            }
            if shown < models.len() {
                out.push_str(&format!(
                    "  … {} more; `models` with provider {} lists them all\n",
                    models.len() - shown,
                    serde_json::to_string(&name)?
                ));
            }
            for model in provider.unavailable_models().await {
                out.push_str(&format!(
                    "  {} · unavailable, cannot be chosen: {}\n",
                    model.name, model.reason
                ));
            }
        }
        Ok(out.trim_end().to_string())
    }

    /// Accepted agent work that can still produce a turn reply. Paused inboxes
    /// and independent tool operations do not keep a one-shot frontend open.
    pub fn has_pending_turns(&self) -> bool {
        self.shared.table.lock().unwrap().slots.iter().any(|slot| {
            slot.state == State::Running
                || !slot.pending.is_empty()
                || (!matches!(slot.state, State::Paused(_))
                    && (slot.held_forward.is_some() || !slot.inbox.is_empty()))
        })
    }

    /// Authoritative descendant activity, including owned operations after a
    /// model turn ends. A frontend's last displayed state is not a lifetime gate.
    pub fn has_work(&self) -> bool {
        self.shared.table.lock().unwrap().slots.iter().any(|slot| {
            slot.state == State::Running || !slot.inbox.is_empty() || slot.operations.has_work()
        })
    }

    /// Delivery diagnostics from the owning inbox, not the last display event.
    pub fn delivery(&self, name: &str) -> Option<bruh_core::delivery::Snapshot> {
        let table = self.shared.table.lock().unwrap();
        Some(inbox_of(&table, name)?.delivery())
    }

    /// An open agent's accepted history, as its journal holds it, without
    /// reading the journal.
    pub fn records(&self, name: &str) -> Option<Arc<Vec<SessionRecord>>> {
        let snapshots = {
            let table = self.shared.table.lock().unwrap();
            table
                .slots
                .iter()
                .find(|slot| slot.spec.name == name)?
                .snapshots
                .clone()
        };
        snapshots.capture().ok().map(|snapshot| snapshot.records)
    }

    /// Live agents, in tree order: each followed by its descendants.
    pub fn entries(&self) -> Vec<Entry> {
        let table = self.shared.table.lock().unwrap();
        let mut out = Vec::new();
        fn walk(table: &Table, parent: &str, out: &mut Vec<Entry>) {
            for slot in table.slots.iter().filter(|slot| slot.spec.parent == parent) {
                out.push(entry(slot));
                walk(table, &slot.spec.name, out);
            }
        }
        walk(&table, ROOT, &mut out);
        out
    }

    /// Saved agents that could not be reopened, with why, oldest first. They
    /// keep their names until reopened or deleted.
    pub fn unopened(&self) -> Vec<(Spec, Option<String>)> {
        let table = self.shared.table.lock().unwrap();
        table
            .unopened
            .iter()
            .map(|spec| (spec.clone(), table.unopened_errors.get(&spec.name).cloned()))
            .collect()
    }

    /// Names whose creation or reopening is still building the agent.
    pub fn building(&self) -> Vec<String> {
        let table = self.shared.table.lock().unwrap();
        table
            .building
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Agents deleted this session, oldest first.
    pub fn deleted(&self) -> Vec<Spec> {
        self.shared.table.lock().unwrap().gone.iter().map(|entry| entry.spec.clone()).collect()
    }

    pub fn entry(&self, name: &str) -> Option<Entry> {
        let table = self.shared.table.lock().unwrap();
        table
            .slots
            .iter()
            .find(|slot| slot.spec.name == name)
            .map(entry)
    }

    fn touch(&self) {
        self.shared.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Write the manifest: every agent this root has had, live and deleted.
    fn save(&self) {
        self.save_current(None);
    }

    fn save_current(&self, incarnation: Option<(&str, Life)>) {
        let _saving = self.shared.save.lock().unwrap();
        let table = self.shared.table.lock().unwrap();
        if self
            .shared
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || incarnation.is_some_and(|(name, life)| check_life(&table, name, Some(life)).is_err())
        {
            return;
        }
        let unreadable = table
            .manifest_unreadable
            .then(|| table.dir.clone())
            .flatten();
        let manifest = snapshot_manifest(&table);
        drop(table);
        let who = incarnation.map_or(ROOT, |(name, _)| name);
        if let Some(dir) = unreadable {
            refused_manifest_save(&self.shared.events, who, &dir);
            return;
        }
        save_manifest(&self.shared.events, who, manifest);
    }
}

/// What `create` was asked for.
pub struct Create {
    pub name: String,
    pub provider: Option<ProviderId>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Already resolved on `computer` (or the creator's inherited target).
    pub cwd: PathBuf,
    pub computer: Option<String>,
    pub tools: Option<Vec<String>>,
}

fn manifest_entries(table: &Table) -> Vec<ManifestEntry> {
    let mut entries = table.gone.clone();
    entries.extend(table.unopened.iter().cloned().map(ManifestEntry::from));
    entries.extend(table.slots.iter().map(|slot| ManifestEntry::from(slot.current_spec())));
    entries
}

fn snapshot_manifest(table: &Table) -> Option<(PathBuf, Vec<ManifestEntry>)> {
    if table.manifest_unreadable {
        return None;
    }
    let dir = table.dir.clone()?;
    let mut entries = manifest_entries(table);
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|entry| entry.spec.created);
    Some((dir, entries))
}

fn save_manifest(
    events: &tokio::sync::broadcast::Sender<(String, Arc<Event>)>,
    who: &str,
    manifest: Option<(PathBuf, Vec<ManifestEntry>)>,
) {
    if let Some((dir, specs)) = manifest
        && let Err(error) = write_manifest(&dir, &specs)
    {
        manifest_save_error(events, who, &dir, &error);
    }
}

fn refused_manifest_save(
    events: &tokio::sync::broadcast::Sender<(String, Arc<Event>)>,
    who: &str,
    dir: &Path,
) {
    let _ = events.send((
        who.to_string(),
        Arc::new(Event::Error(format!(
            "agents: refused to overwrite unreadable manifest in {}",
            dir.display()
        ))),
    ));
}

fn manifest_save_error(
    events: &tokio::sync::broadcast::Sender<(String, Arc<Event>)>,
    who: &str,
    dir: &Path,
    error: &dyn std::fmt::Display,
) {
    let _ = events.send((
        who.to_string(),
        Arc::new(Event::Error(format!("agents: could not save {}: {error:#}", dir.display()))),
    ));
}

fn entry(slot: &Slot) -> Entry {
    let spec = slot.current_spec();
    Entry {
        name: spec.name,
        parent: spec.parent,
        depth: slot.depth,
        state: slot.state.clone(),
        provider: spec.provider,
        model: spec.model,
        effort: spec.effort,
        cwd: spec.cwd,
        computer: spec.computer,
        tools: spec.tools,
        activity: slot.activity.clone(),
        step: slot.step.clone(),
        turn: slot.turn,
        bg_tasks: slot.operations.tally().running,
        last_error: slot.last_error.clone(),
        last_reply: slot.last_reply.clone(),
        turns: slot.turns,
        cost: slot.cost,
        waiting: slot
            .pending
            .iter()
            .map(|request| request.from.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        held: slot
            .pending
            .iter()
            .find_map(|request| request.held.clone())
            .map(|task| Held {
                task,
                requests: slot
                    .pending
                    .iter()
                    .filter(|request| request.held.is_some())
                    .map(|request| request.id)
                    .collect(),
            }),
        colour: slot.colour,
        journal: spec.journal,
    }
}

/// Deliver directly, never via `send`: a reply must not become a new request.
/// Called under the table lock after checking the driver's session generation.
/// An awaited request resolves its [`Answer`] instead, unless that was let go;
/// every other requester gets one inbox reply.
fn reply_to(table: &Table, name: &str, requests: Vec<Request>, outcome: Result<&str, &str>) {
    let mut requesters: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for mut request in requests {
        if request
            .waiter
            .as_mut()
            .is_some_and(|waiter| waiter.offer(outcome))
        {
            continue;
        }
        requesters.entry(request.from).or_default().push(request.id);
    }
    let text = match outcome {
        Ok(text) | Err(text) => text,
    };
    for (requester, ids) in requesters {
        reply_to_one(table, name, &requester, &ids, text);
    }
}

/// A reply's header: `[reply from NAME to #3]`, naming the requests it
/// answers (`#3, #4` for several), or `[reply from NAME]` for one that
/// answers none (a descendant's result passed uphill).
pub fn reply_header(name: &str, ids: &[u64]) -> String {
    if ids.is_empty() {
        return format!("[reply from {name}]");
    }
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    format!("[reply from {name} to {}]", ids.join(", "))
}

/// One reply into `requester`'s inbox, answering its requests `ids`; whether
/// it has one to go to.
fn reply_to_one(table: &Table, name: &str, requester: &str, ids: &[u64], text: &str) -> bool {
    let Some(inbox) = inbox_of(table, requester) else {
        return false;
    };
    let mut input = PluginInput::new(format!("{}\n{text}", reply_header(name, ids)), Vec::new());
    input.origin = Some(MessageOrigin::Agent);
    input.answer_optional = true;
    if requester == ROOT {
        inbox.push_agent_reply_for(table.root_generation, input).is_some()
    } else {
        inbox.push_plugin(input).is_some()
    }
}

/// What a reopened agent still has to answer.
#[derive(Default)]
struct Owed {
    pending: Vec<Request>,
    /// Recovery watermark across queued, accepted, and answered requests.
    highest: u64,
}

/// The reply key uses the stable journal basename (unique within the agent
/// tree) and its request number; the recipient's journal owns the staged body.
fn durable_reply_prefix(agent: &Agent) -> Option<String> {
    reply_prefix_for(agent.session_path()?)
}

fn reply_prefix_for(journal: &Path) -> Option<String> {
    let source = journal.file_stem()?.to_str()?;
    Some(format!("agent-reply:{source}:"))
}

fn durable_reply_key(agent: &Agent, id: u64) -> Option<String> {
    Some(format!("{}{id}", durable_reply_prefix(agent)?))
}

struct DeletionTransfer {
    positions: Vec<usize>,
    inbox: Inbox,
    generation: u64,
    reply: DeletionReply,
}

/// Snapshot routing before touching live requests. Group ordinary requests
/// and those whose waiter was already released, as `reply_to` does. An open
/// waiter needs its own key even if it is dropped before we can offer to it.
fn deletion_transfers(table: &Table, slot: &Slot, doomed: &[String]) -> Vec<DeletionTransfer> {
    let mut groups = BTreeMap::<&str, Vec<usize>>::new();
    let mut routes = Vec::new();
    for (index, request) in slot.pending.iter().enumerate() {
        if request.waiter.as_ref().is_some_and(answer::Waiter::is_open) {
            routes.push((request.from.as_str(), vec![index]));
        } else {
            groups.entry(&request.from).or_default().push(index);
        }
    }
    routes.extend(groups);
    if slot.held_forward.is_some() && !slot.pending.iter().any(|request| request.from == slot.spec.parent) {
        routes.push((&slot.spec.parent, Vec::new()));
    }
    routes.into_iter().filter_map(|(requester, positions)| {
        if doomed.iter().any(|name| name == requester) {
            return None;
        }
        let inbox = inbox_of(table, requester)?;
        let journal = inbox.durable_journal_path()?;
        let generation = if requester == ROOT {
            if table.root_journal.as_ref() != Some(&journal) { return None; }
            table.root_generation
        } else {
            inbox.snapshot().generation
        };
        let name = &slot.spec.name;
        let ids: Vec<_> = positions.iter().map(|index| slot.pending[*index].id).collect();
        let header = reply_header(name, &ids);
        let reply = DeletionReply {
            request: ids.iter().copied().min(),
            journal,
            body: format!("{header}\n{name} was deleted"),
        };
        Some(DeletionTransfer { positions, inbox, generation, reply })
    }).collect()
}

/// Transfer a committed tombstone reply through the same key and take/ack
/// protocol as a driver reply. A replay has no live waiter to offer it to.
fn publish_deletion_reply(
    spec: &Spec,
    reply: &DeletionReply,
    inbox: &Inbox,
    generation: u64,
    waiter: Option<(&mut answer::Waiter, &str)>,
) -> Result<()> {
    anyhow::ensure!(
        inbox.durable_journal_path().as_ref() == Some(&reply.journal),
        "the requester no longer has the original durable inbox"
    );
    let prefix = spec.journal.as_deref().and_then(reply_prefix_for)
        .context("the deleted agent has no durable reply key")?;
    let suffix = reply.request.map_or_else(|| "forward".to_owned(), |id| id.to_string());
    let key = format!("{prefix}{suffix}");
    if waiter.is_none() && inbox.has_taken_reply(&key) {
        return Ok(());
    }
    anyhow::ensure!(inbox.reply_inventory_known(), "the requester's durable inbox could not be read");
    inbox.stage_durable_reply(generation, &key, reply.body.clone())?;
    if !waiter.is_some_and(|(waiter, text)| waiter.offer_prepared(Err(text), Some(key.clone()))) {
        let mut input = PluginInput::new(reply.body.clone(), Vec::new());
        input.origin = Some(MessageOrigin::Agent);
        input.answer_optional = true;
        inbox.push_durable_reply(generation, &key, input);
    }
    Ok(())
}

fn settle_driver_requests(
    table: &Table,
    agent: &Agent,
    name: &str,
    requests: Vec<Request>,
    result: Result<&str, &str>,
    parked: &mut Vec<Request>,
) -> Vec<u64> {
    let mut acknowledged = Vec::new();
    let mut ordinary = Vec::new();
    for mut request in requests {
        let destination = inbox_of(table, &request.from);
        let rejected = result.is_err_and(|reason| agent.records().iter().rev().any(|record| {
            matches!(record, SessionRecord::Durable(bruh_core::durable::Fact::RequestDiscarded { from, id, reason: saved, .. })
                if from == &request.from && id.parse::<u64>().ok() == Some(request.id) && saved == reason)
        }));
        if rejected && destination.is_none() {
            if request.waiter.is_some() { parked.push(request.park_for_reopen()); }
            continue;
        }
        let Some((inbox, key)) = destination
            .filter(|inbox| inbox.snapshot().session_path.is_some()
                && (rejected || request.waiter.as_ref().is_some_and(answer::Waiter::is_open)))
            .zip(durable_reply_key(agent, request.id))
        else {
            acknowledged.push(request.id);
            ordinary.push(request);
            continue;
        };
        let text = match result { Ok(text) | Err(text) => text };
        let body = format!("{}\n{text}", reply_header(name, &[request.id]));
        let generation = if request.from == ROOT { table.root_generation } else { inbox.snapshot().generation };
        if let Err(error) = inbox.stage_durable_reply(generation, &key, body.clone()) {
            if rejected {
                // The exact disposition stays owed. A failed transfer cannot
                // be acknowledged or replaced by another numbered outcome.
                if request.waiter.is_some() { parked.push(request.park_for_reopen()); }
                continue;
            }
            let reason = format!("{name} could not persist its reply: {}", model_error(&error));
            if !request.waiter.as_mut().is_some_and(|waiter| waiter.offer(Err(&reason))) {
                deliver(&inbox, format!("{}\n{reason}", reply_header(name, &[request.id])),
                    Some(generation), true, None);
            }
            continue;
        }
        acknowledged.push(request.id);
        if !request.waiter.as_mut().is_some_and(|waiter| waiter.offer_prepared(result, Some(key.clone()))) {
            let mut input = PluginInput::new(body, Vec::new());
            input.origin = Some(MessageOrigin::Agent);
            input.answer_optional = true;
            inbox.push_durable_reply(generation, &key, input);
        }
    }
    reply_to(table, name, ordinary, result);
    acknowledged
}

/// Only a request asks for an answer; replies and notes do not.
fn deliver(
    inbox: &Inbox,
    text: String,
    generation: Option<u64>,
    answer_optional: bool,
    request: Option<bruh_core::session::StoredRequest>,
) -> Option<u64> {
    let mut input = PluginInput::new(text, Vec::new());
    input.origin = Some(MessageOrigin::Agent);
    input.answer_optional = answer_optional;
    match (request, generation) {
        (Some(request), _) => inbox.push_request(input, request),
        (None, Some(generation)) => inbox.push_plugin_for(generation, input),
        (None, None) => inbox.push_plugin(input),
    }
}

/// Answer every request this agent holds without running it. Requests it has
/// not read yet leave its queue, so an answered request can never run later.
fn cancel_requests(slot: &mut Slot, agent: &mut Agent, reason: &str) -> Vec<Request> {
    cancel_matching_requests(slot, agent, reason, |_| true)
}

fn cancel_matching_requests(
    slot: &mut Slot,
    agent: &mut Agent,
    reason: &str,
    matches: impl Fn(&Request) -> bool,
) -> Vec<Request> {
    let candidates: Vec<_> = slot.pending.iter().filter(|request| matches(request))
        .filter_map(|request| request.input).collect();
    for (delivery, fact) in slot.inbox.request_discards(&candidates, reason) {
        let bruh_core::durable::Fact::RequestDiscarded { input, .. } = &fact else { unreachable!("request discard fact") };
        let input = input.clone();
        if agent.record_fact(fact).is_err() {
            slot.inbox.block_request_discard(delivery, input);
        }
    }
    let mut requests = Vec::new();
    let mut keep = Vec::new();
    for request in slot.pending.drain(..) {
        if request.input.is_some_and(|id| slot.inbox.request_discard_blocked(id)) {
            slot.parked_requests.push(request.park_for_reopen());
        } else if matches(&request) {
            requests.push(request);
        } else {
            keep.push(request);
        }
    }
    slot.pending = keep;
    publish_requests(slot);
    let queued: Vec<u64> = requests.iter().filter_map(|request| request.input).collect();
    slot.inbox.withdraw(&queued, reason);
    requests
}

// True when the stop settled idle work without involving a driver turn.
fn signal_stop(table: &mut Table, name: &str) -> bool {
    let Some(slot) = slot_mut(table, name) else {
        return false;
    };
    let through = slot.request_watermark();
    if slot.state == State::Running {
        slot.stop.notify_waiters();
    } else if !matches!(slot.state, State::Paused(_)) {
        let queued_work = !slot.pending.is_empty() || !slot.inbox.is_empty();
        if !queued_work && slot.held_forward.is_some() {
            // There is no queued turn to cancel. A permit here would belong
            // to a future request the caller has not even sent yet.
            stop_held_work(table, name, None, None);
            return true;
        }
        if queued_work {
            // Not registered yet: bind the permit to work already queued.
            slot.idle_stop_through = Some(through);
            slot.stop.notify_one();
        }
    }
    false
}

/// Settle stopped holds without stopping their independent task. A late stop
/// during settlement must leave unserved queued requests for the next turn.
fn stop_held_work(table: &mut Table, name: &str, through: Option<u64>, mut driver: Option<&mut Agent>) -> Vec<u64> {
    let Some(slot) = slot_mut(table, name) else {
        return Vec::new();
    };
    let forward = slot.held_forward.take();
    slot.held_said = None;
    let last = slot.held_last.take();
    let text = with_last(
        format!("{name} was stopped"),
        last.as_deref().or(forward.as_deref()),
    );
    let requests = if let Some(through) = through {
        cancel_matching_requests(slot, driver.as_deref_mut().expect("idle numbered Stop has a driver"), &text, |request| request.id <= through)
    } else {
        let (held, keep): (Vec<_>, Vec<_>) = slot
            .pending
            .drain(..)
            .partition(|request| request.held.is_some());
        slot.pending = keep;
        publish_requests(slot);
        held
    };
    let parent = slot.spec.parent.clone();
    let parent_answered = requests.iter().any(|request| request.from == parent);
    let answered = if let Some(agent) = driver {
        let mut parked = Vec::new();
        let answered = settle_driver_requests(table, agent, name, requests, Err(&text), &mut parked);
        if let Some(slot) = slot_mut(table, name) { slot.parked_requests.extend(parked); }
        answered
    } else {
        let answered = requests.iter().map(|request| request.id).collect();
        reply_to(table, name, requests, Err(&text));
        answered
    };
    if forward.is_some() && !parent_answered {
        reply_to_one(table, name, &parent, &[], &text);
    }
    answered
}

/// Tell the agent's task table which requests it owes, for its hints: ending
/// its turn answers them.
fn publish_requests(slot: &Slot) {
    slot.operations
        .set_requests(slot.pending.iter().map(|request| request.id).collect());
}

/// Stop running `name` until the human speaks, answering its requests and
/// telling its creator. Called under the table lock.
fn pause(table: &mut Table, name: &str, reason: String, agent: &mut Agent) -> Vec<u64> {
    let Some(slot) = slot_mut(table, name) else {
        return Vec::new();
    };
    let text = format!("{name} paused after {reason}");
    let note = format!(
        "Agent `{name}` paused after {reason}; its pending requests were cancelled. It runs \
         again when the user next speaks."
    );
    slot.state = State::Paused(reason);
    slot.idle_stop_through = None;
    let forward = slot.held_forward.take().is_some();
    slot.held_said = None;
    slot.held_last = None;
    let requests = cancel_requests(slot, agent, &text);
    let parent = slot.spec.parent.clone();
    let parent_answered = requests.iter().any(|request| request.from == parent);
    let mut parked = Vec::new();
    let answered = settle_driver_requests(table, agent, name, requests, Err(&text), &mut parked);
    if let Some(slot) = slot_mut(table, name) { slot.parked_requests.extend(parked); }
    if forward && !parent_answered {
        reply_to_one(table, name, &parent, &[], &text);
    }
    if !parent_answered && let Some(inbox) = inbox_of(table, &parent) {
        let mut note = PluginInput::runtime(note, Vec::new());
        note.origin = Some(MessageOrigin::Runtime);
        note.answer_optional = true;
        if parent == ROOT {
            inbox.push_plugin_for(table.root_generation, note);
        } else {
            inbox.push_plugin(note);
        }
    }
    answered
}

/// Record that the replies to `ids` were delivered, so no executor delivers
/// them again (RFC 0035). After the delivery, never before: a crash between
/// the two delivers twice, which is better than never.
fn record_replied(agent: &mut Agent, ids: &[u64]) {
    for id in ids {
        let _ = agent.record_fact(bruh_core::durable::Fact::Replied { id: id.to_string() });
    }
}

/// Record that the requests `ids` wait for background task `task`, so a
/// restart keeps them held instead of answering them from this turn.
fn record_held(agent: &mut Agent, ids: &[u64], task: &str) {
    for id in ids {
        let _ = agent.record_fact(bruh_core::durable::Fact::RequestHeld {
            id: id.to_string(),
            task: task.to_owned(),
        });
    }
}

fn slot_mut<'a>(table: &'a mut Table, name: &str) -> Option<&'a mut Slot> {
    table.slots.iter_mut().find(|slot| slot.spec.name == name)
}

fn inbox_of(table: &Table, name: &str) -> Option<Inbox> {
    if name == ROOT {
        return table.root.clone();
    }
    table
        .slots
        .iter()
        .find(|slot| slot.spec.name == name)
        .map(|slot| slot.inbox.clone())
}

fn depth_of(table: &Table, name: &str) -> Option<usize> {
    if name == ROOT {
        return Some(0);
    }
    table
        .slots
        .iter()
        .find(|slot| slot.spec.name == name)
        .map(|slot| slot.depth)
}

/// Reply provenance can outlive a deleted descendant. Historical relationships
/// are only for routing already-delivered replies, never send/stop permissions.
fn was_descendant(table: &Table, name: &str, ancestor: &str) -> bool {
    let mut pending = vec![name.to_string()];
    let mut seen = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        for (candidate, parent) in table
            .slots
            .iter()
            .map(|slot| (&slot.spec.name, &slot.spec.parent))
            .chain(table.gone.iter().map(|entry| (&entry.spec.name, &entry.spec.parent)))
        {
            if *candidate == name {
                if parent == ancestor {
                    return true;
                }
                pending.push(parent.clone());
            }
        }
    }
    false
}

fn parent_of<'a>(table: &'a Table, name: &str) -> Option<&'a str> {
    table
        .slots
        .iter()
        .find(|slot| slot.spec.name == name)
        .map(|slot| slot.spec.parent.as_str())
        .or_else(|| {
            table
                .unopened
                .iter()
                .find(|spec| spec.name == name)
                .map(|spec| spec.parent.as_str())
        })
}

/// Whether `name` is below `ancestor` in the current undeleted tree, including
/// saved agents that could not reopen. Deleted history grants no authority.
fn is_descendant(table: &Table, name: &str, ancestor: &str) -> bool {
    let mut at = name;
    // Bounded by the table size: a cycle cannot form, but never trust that.
    for _ in 0..=table.slots.len() + table.unopened.len() {
        let Some(parent) = parent_of(table, at) else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        at = parent;
    }
    false
}

/// Why `name` cannot be created now, if it cannot: the same table every
/// other operation reads, so creation never sees an agent that send, list
/// and stop do not.
fn name_taken(table: &Table, name: &str) -> Option<anyhow::Error> {
    if table.slots.iter().any(|slot| slot.spec.name == name) {
        return Some(anyhow::anyhow!("an agent called `{name}` already exists"));
    }
    if table.building.iter().any(|(building, _)| building == name) {
        return Some(anyhow::anyhow!(
            "an agent called `{name}` is still being created; message it once its spawn returns"
        ));
    }
    if table.unopened.iter().any(|spec| spec.name == name) {
        return Some(unopened_error(table, name));
    }
    None
}

fn unopened_error(table: &Table, name: &str) -> anyhow::Error {
    let reason = table
        .unopened_errors
        .get(name)
        .map_or(String::new(), |reason| format!(": {reason}"));
    anyhow::anyhow!(
        "`{name}` is a saved agent that could not be reopened{reason}. Message it to retry \
         reopening it, or delete it to reuse the name"
    )
}

/// The error for an operation on `name`, which has no live slot.
fn missing(table: &Table, name: &str) -> anyhow::Error {
    match name_taken(table, name) {
        Some(error) => error,
        None => anyhow::anyhow!("no agent called `{name}`; {}", live_names(table)),
    }
}

/// Reserve `name` for an agent about to be built, under the table lock, and
/// give it its life.
fn reserve(table: &mut Table, name: &str) -> Life {
    table.next_life += 1;
    let life = Life {
        generation: table.generation,
        serial: table.next_life,
    };
    table.building.push((name.to_string(), life.serial));
    life
}

/// Releases a name reserved by [`reserve`] when its build ends, however it
/// ends: installing the agent releases it first.
struct Reservation {
    agents: Agents,
    name: String,
    life: Life,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut table = self
            .agents
            .shared
            .table
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if table.generation == self.life.generation {
            let (name, serial) = (&self.name, self.life.serial);
            table
                .building
                .retain(|(building, token)| !(building == name && *token == serial));
        }
    }
}

fn live_names(table: &Table) -> String {
    let names: Vec<_> = std::iter::once(ROOT)
        .chain(table.slots.iter().map(|slot| slot.spec.name.as_str()))
        .collect();
    format!("agents: {}", names.join(", "))
}

fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
        && name.as_bytes()[0].is_ascii_lowercase();
    if !ok {
        bail!(
            "an agent name is 1-32 lowercase letters, digits, `-` or `_`, starting with a letter"
        );
    }
    if name == ROOT {
        bail!("`root` is the agent the user talks to");
    }
    Ok(())
}

fn preamble(name: &str, parent: &str) -> String {
    format!(
        "You are the agent `{name}`, created by `{parent}`. Messages to you are headed with \
         their sender. `[request #N from X]` expects an answer: normally the final message of your turn \
         is delivered to X as that answer, so end with what X needs, complete and \
         self-contained; X has not seen your tool calls. Replies to X with the same outcome \
         are grouped by request numbers. `[note from X]` needs no answer. \
         `[reply from X to #N]` (or `[reply from X]`) is a result, not a request to answer X. \
         You may end your turn after \
         delegating; a descendant's reply wakes you to continue. Synthesize its result: if \
         that turn has no requesters, your final message goes to your creator, not back to \
         the replying descendant. Ending while waiting on a task can hold owed answers \
         and uphill results until the wait ends. A message without a header is the user \
         typing to you directly; answer them. \
         Message other agents with the `agents` tool or, inside script, \
         `agents.send({{to, message}})`. You share the machine and its files \
         with them and with the user."
    )
}

/// The journal of the agent named `name` in the session whose root journal
/// is `root`, from the agents manifest: the live one, else the last one by
/// that name that was deleted (its journal stays). `None` when the session
/// never had one.
pub fn journal_of(root: &Path, name: &str) -> Result<Option<PathBuf>> {
    let specs = read_manifest(&agents_dir(root))?;
    let named = || specs.iter().filter(|spec| spec.name == name);
    Ok(named()
        .find(|spec| !spec.deleted)
        .or_else(|| named().max_by_key(|spec| spec.created))
        .and_then(|spec| spec.journal.clone()))
}

/// `<journal's directory>/agents/<journal stem>/` (for a session in the default
/// directory, `~/.bruh/sessions/agents/<stem>/`): where a root journal's agents
/// keep their journals and the manifest.
pub fn agents_dir(journal: &Path) -> PathBuf {
    let stem = journal
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session".into());
    journal
        .parent()
        .unwrap_or(Path::new("."))
        .join("agents")
        .join(stem)
}

const MANIFEST: &str = "agents.json";

/// The agents a root journal has had, from `agents.json` in its
/// [`agents_dir`]; none when there is no manifest.
pub fn read_manifest(dir: &Path) -> Result<Vec<Spec>> {
    Ok(read_manifest_entries(dir)?.into_iter().map(|entry| entry.spec).collect())
}

fn read_manifest_entries(dir: &Path) -> Result<Vec<ManifestEntry>> {
    let path = dir.join(MANIFEST);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn write_manifest(dir: &Path, entries: &[ManifestEntry]) -> Result<()> {
    replace_manifest(dir, entries)?
        .sync_all()
        .context("sync agents manifest directory")
}

/// Returning the open directory distinguishes a failed replacement from a
/// failed sync after rename, when this process must treat the tombstones as live.
fn replace_manifest(dir: &Path, entries: &[ManifestEntry]) -> Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let directory = std::fs::File::open(dir)?;
    let tmp = dir.join(format!(".{MANIFEST}.tmp"));
    let data = serde_json::to_vec_pretty(entries)?;
    let mut file = std::fs::File::create(&tmp)?;
    use std::io::Write as _;
    file.write_all(&data)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, dir.join(MANIFEST))?;
    Ok(directory)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Appended items determine consumed requests and failure diagnostics; committed
/// final-response events determine successful reply text. Compaction's rewritten
/// history and summaries never contribute.
#[derive(Default)]
struct TurnReply {
    /// A request read by an earlier turn or executor is already owed.
    inherited_request: bool,
    ids: BTreeSet<u64>,
    sources: BTreeSet<String>,
    /// The latest committed assistant message, retained for failure diagnostics.
    text: Option<String>,
    final_text: Option<String>,
    /// Whether the turn committed any input at all.
    consumed: bool,
}

impl TurnReply {
    fn record(&mut self, item: &Item) {
        if matches!(
            item,
            Item::Message {
                role: Role::User,
                ..
            }
        ) {
            self.consumed = true;
        }
        match item {
            Item::Message {
                role: Role::User,
                origin: Some(MessageOrigin::Agent),
                text,
                ..
            } => {
                if let Some(id) = request_id(text) {
                    self.ids.insert(id);
                    self.final_text = None;
                }
                // A joined reply asks for no answer: the final already given
                // to a request (including an inherited one) or after an earlier
                // reply stays the answer. A final written before anything
                // forwardable (to a human or a note) is not the result to pass uphill.
                if let Some(source) = reply_source(text) {
                    if !self.inherited_request && self.ids.is_empty() && self.sources.is_empty() {
                        self.final_text = None;
                    }
                    self.sources.insert(source.to_string());
                }
            }
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => {
                self.text = Some(text.clone());
            }
            _ => {}
        }
    }

    /// The latest assistant message, if it said anything.
    fn last(&self) -> Option<&str> {
        self.text.as_deref().filter(|text| !text.trim().is_empty())
    }

    fn final_reply(&self) -> Option<&str> {
        self.final_text
            .as_deref()
            .filter(|text| !text.trim().is_empty())
    }

    fn reply(&self) -> String {
        self.final_reply().unwrap_or("(no reply)").to_owned()
    }
}

fn history(items: &[Item]) -> u32 {
    items
        .iter()
        .filter(|item| {
            matches!(
                item,
                Item::Message {
                    role: Role::User,
                    origin: Some(MessageOrigin::Agent),
                    ..
                }
            )
        })
        .count() as u32
}

/// `X` from a `[reply from X to #N]` or `[reply from X]` header.
fn reply_source(text: &str) -> Option<&str> {
    let (header, _) = text.split_once('\n')?;
    parse_reply_header(header).map(|reply| reply.from)
}

/// A reply's header line, as [`reply_header`] writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyHeader<'a> {
    /// The agent that replied.
    pub from: &'a str,
    /// The receiver's requests it answers, in order; none for a result passed
    /// uphill.
    pub requests: Vec<u64>,
}

/// `[reply from NAME to #3, #4]` or `[reply from NAME]`, the whole first line,
/// NAME an agent's name; anything else is not a reply's header. The runtime and
/// the Rust frontends read the format with this (the browser, reading a host
/// that does not type its senders, has its own).
pub fn parse_reply_header(line: &str) -> Option<ReplyHeader<'_>> {
    let rest = line
        .strip_prefix('[')?
        .strip_suffix(']')?
        .strip_prefix("reply from ")?;
    // Agent names have no spaces: what follows ` to #` is the request list.
    let (requests, from) = match rest.split_once(" to #") {
        None => (Vec::new(), rest),
        Some((from, ids)) => {
            let ids = ids
                .split(", #")
                .map(|id| {
                    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                        .then(|| id.parse().ok())
                        .flatten()
                })
                .collect::<Option<Vec<u64>>>()?;
            (ids, from)
        }
    };
    let agent = from == ROOT || validate_name(from).is_ok();
    agent.then_some(ReplyHeader { from, requests })
}

/// `N` from a `[request #N from X]` header.
fn request_id(text: &str) -> Option<u64> {
    let rest = text.strip_prefix("[request #")?;
    let end = rest.find(' ')?;
    rest[..end].parse().ok()
}

/// An outcome answering requests, with the last thing the agent said before
/// it, so partial work still reaches the requester.
fn with_last(outcome: String, last: Option<&str>) -> String {
    match last {
        Some(last) => format!("{outcome}\n\nIts last message before that:\n{last}"),
        None => outcome,
    }
}

/// A turn's event watcher must not outlive an aborted driver.
struct Watcher(tokio::task::JoinHandle<TurnReply>);

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Where a driver whose slot was retired waits to be aborted.
///
/// Returning would drop the agent, and with it its tasks, whose process groups
/// get `SIGKILL` on drop — cutting short the `SIGTERM` grace `retire` is
/// running for them. Every retired slot's [`Driver`] is aborted by `retire` or
/// on drop, so this never outlives the slot.
async fn retired() -> ! {
    std::future::pending::<()>().await;
    unreachable!("a pending future never completes")
}

/// One agent's life: wait for input, run a turn, answer what it consumed.
async fn drive(
    agents: Agents,
    life: Life,
    name: String,
    mut agent: Agent,
    stop: Arc<Notify>,
    resume: Arc<Notify>,
    suspension: Arc<Suspension>,
) {
    let shared = agents.shared.clone();
    let generation = life.generation;
    let inbox = agent.inbox();
    let owner = inbox.delivery().owner;
    let mut suspended = suspension.requested.subscribe();
    loop {
        if *suspended.borrow() {
            park_suspended(&mut agent, &suspension).await;
        }
        // Arm the wake before looking, so a push between the look and the
        // wait is not missed.
        let notified = inbox.notified();
        let paused = 'look: {
            let table = shared.table.lock().unwrap();
            if table.generation != generation {
                break 'look None;
            }
            Some(matches!(
                table
                    .slots
                    .iter()
                    .find(|s| s.spec.name == name)
                    .map(|s| &s.state),
                Some(State::Paused(_))
            ))
        };
        let Some(paused) = paused else {
            retired().await
        };
        if paused {
            tokio::select! {
                _ = resume.notified() => {}
                _ = requested(&mut suspended) => {}
            }
            continue;
        }
        if inbox.is_empty() {
            tokio::select! {
                _ = notified => {}
                _ = requested(&mut suspended) => {}
                // Stopped while idle holding replies for a task: settle them
                // now, not when the task's notice next starts a turn.
                _ = stop.notified() => {
                    let answered = 'stop: {
                        let mut table = shared.table.lock().unwrap();
                        if table.generation != generation {
                            break 'stop None;
                        }
                        let Some(slot) = slot_mut(&mut table, &name) else {
                            break 'stop None;
                        };
                        if slot.life != life.serial || slot.inbox.delivery().owner != owner {
                            break 'stop None;
                        }
                        // A permit stored for input that just arrived belongs
                        // to the turn that input starts: hand it back.
                        if slot.held_forward.is_none()
                            && !slot.pending.iter().any(|request| request.held.is_some())
                        {
                            if !slot.inbox.is_empty() {
                                slot.stop.notify_one();
                            } else {
                                slot.idle_stop_through = None;
                            }
                            break 'stop Some(Vec::new());
                        }
                        let through = slot.idle_stop_through.take();
                        Some(stop_held_work(&mut table, &name, through, Some(&mut agent)))
                    };
                    let Some(answered) = answered else {
                        retired().await
                    };
                    record_replied(&mut agent, &answered);
                    agents.touch();
                }
            }
            continue;
        }
        #[cfg(test)]
        wait_at_gate(&shared.before_running_gate, &name).await;
        // Register before publishing Running: stop uses notify_waiters, which
        // must not lose a cancellation between that publication and select.
        // Dropping this waiter on idle/paused paths cannot stop a future turn.
        let stopped = stop.notified();
        tokio::pin!(stopped);
        stopped.as_mut().enable();
        // A repair that failed or a poisoned journal cannot be fixed by more
        // input: pause until the human speaks, answering what it holds.
        let ready = agent.ensure_ready_for_input();
        let mut answered = Vec::new();
        let start = 'start: {
            let mut table = shared.table.lock().unwrap();
            if table.generation != generation {
                break 'start None;
            }
            let Some(slot) = slot_mut(&mut table, &name) else {
                break 'start None;
            };
            if slot.life != life.serial || slot.inbox.delivery().owner != owner {
                break 'start None;
            }
            if let Err(error) = ready {
                answered = pause(
                    &mut table,
                    &name,
                    format!("a failure: {}", model_error(&error)),
                    &mut agent,
                );
                Some((true, false, 0))
            } else {
                // Only a held request or forward inherits earlier waits.
                if !slot.pending.iter().any(|request| request.held.is_some())
                    && slot.held_forward.is_none()
                {
                    slot.operations.forget_waits();
                }
                publish_requests(slot);
                let now = Instant::now();
                slot.state = State::Running;
                slot.turn = Some((now, 0));
                slot.step = Some((LiveStep::AwaitingProvider, now));
                slot.active_tools.clear();
                slot.activity = None;
                slot.last_delta_touch = None;
                let inherited_request = slot
                    .pending
                    .iter()
                    .any(|request| request.carried || request.held.is_some());
                let stop_through = slot.idle_stop_through.take().unwrap_or_else(|| slot.request_watermark());
                Some((false, inherited_request, stop_through))
            }
        };
        let Some((paused, inherited_request, stop_through)) = start else {
            retired().await
        };
        agents.touch();
        if paused {
            record_replied(&mut agent, &answered);
            continue;
        }

        let (tx, mut rx) = bruh_core::event::channel();
        let (end_turn, mut turn_ended) = tokio::sync::oneshot::channel();
        let mut watcher = {
            let agents = agents.clone();
            let name = name.clone();
            let owner = owner.clone();
            Watcher(tokio::spawn(async move {
                // Compaction can rewrite or remove request headers from history.
                // Appended-item events preserve exactly what this turn consumed.
                let mut answer = TurnReply {
                    inherited_request,
                    ..TurnReply::default()
                };
                loop {
                    let event = tokio::select! {
                        biased;
                        _ = &mut turn_ended, if !rx.is_closed() => {
                            // Detached work can retain a sender. Finish this
                            // turn's stream without waiting for that work;
                            // recv still drains every event already buffered.
                            rx.close();
                            continue;
                        }
                        event = rx.recv() => event,
                    };
                    let Some(event) = event else { break };
                    match &event {
                        Event::Item(item) => answer.record(item),
                        Event::FinalResponse { text } => answer.final_text = text.clone(),
                        _ => {}
                    }
                    let mut table = agents.shared.table.lock().unwrap();
                    if table.generation != generation {
                        break;
                    }
                    let Some(slot) = slot_mut(&mut table, &name) else {
                        break;
                    };
                    if slot.life != life.serial || slot.inbox.delivery().owner != owner {
                        break;
                    }
                    let settings_changed = matches!(&event, Event::SettingsChanged(_));
                    let _ = agents.shared.events.send((name.clone(), Arc::new(event.clone())));
                    match event {
                        Event::ToolStart { id, name, args, .. } => {
                            let now = Instant::now();
                            slot.active_tools.push(ActiveTool {
                                id,
                                name,
                                args,
                                started: now,
                            });
                            if let Some(first) = slot.active_tools.first() {
                                slot.activity = Some((first.name.clone(), first.args.clone()));
                                slot.step = Some((
                                    LiveStep::RunningTools {
                                        total: slot.active_tools.len(),
                                    },
                                    first.started,
                                ));
                            }
                            if let Some((_, calls)) = &mut slot.turn {
                                *calls += 1;
                            }
                            slot.last_delta_touch = None;
                        }
                        Event::ToolEnd { id, .. } => {
                            slot.active_tools.retain(|tool| tool.id != id);
                            if let Some(first) = slot.active_tools.first() {
                                slot.activity = Some((first.name.clone(), first.args.clone()));
                                slot.step = Some((
                                    LiveStep::RunningTools {
                                        total: slot.active_tools.len(),
                                    },
                                    first.started,
                                ));
                            } else {
                                slot.activity = None;
                                slot.step = Some((LiveStep::AwaitingProvider, Instant::now()));
                            }
                            slot.last_delta_touch = None;
                        }
                        Event::Phase(phase) => {
                            use bruh_core::state::Phase;
                            let changed = match phase {
                                Phase::AwaitingProvider => {
                                    if slot.active_tools.is_empty()
                                        && !matches!(
                                            slot.step,
                                            Some((
                                                LiveStep::AwaitingProvider
                                                    | LiveStep::Retry { .. }
                                                    | LiveStep::Progress { .. }
                                                    | LiveStep::Reasoning { .. }
                                                    | LiveStep::Responding { .. },
                                                _
                                            ))
                                        )
                                    {
                                        slot.step =
                                            Some((LiveStep::AwaitingProvider, Instant::now()));
                                        true
                                    } else {
                                        false
                                    }
                                }
                                Phase::RunningTools => {
                                    if slot.active_tools.is_empty()
                                        && !matches!(
                                            slot.step,
                                            Some((LiveStep::RunningTools { .. }, _))
                                        )
                                    {
                                        slot.step = Some((
                                            LiveStep::RunningTools { total: 0 },
                                            Instant::now(),
                                        ));
                                        true
                                    } else {
                                        false
                                    }
                                }
                                Phase::CheckingStop => {
                                    if !matches!(slot.step, Some((LiveStep::CheckingStop, _))) {
                                        slot.step = Some((LiveStep::CheckingStop, Instant::now()));
                                        true
                                    } else {
                                        false
                                    }
                                }
                                Phase::Idle => false,
                            };
                            if !changed {
                                continue;
                            }
                        }
                        Event::Retry {
                            attempt,
                            max_retries,
                            delay,
                            error,
                            ..
                        } => {
                            slot.step = Some((
                                LiveStep::Retry {
                                    attempt,
                                    max_retries,
                                    delay,
                                    error,
                                },
                                Instant::now(),
                            ));
                            slot.last_delta_touch = None;
                        }
                        Event::SessionSwitch(_) => {}
                        Event::Progress {
                            purpose,
                            completed,
                            total,
                        } => {
                            if completed < total {
                                let since = match &slot.step {
                                    Some((LiveStep::Progress { purpose: p, .. }, s))
                                        if p == &purpose =>
                                    {
                                        *s
                                    }
                                    _ => Instant::now(),
                                };
                                slot.step = Some((
                                    LiveStep::Progress {
                                        purpose,
                                        completed,
                                        total,
                                    },
                                    since,
                                ));
                            } else {
                                slot.step = Some((LiveStep::AwaitingProvider, Instant::now()));
                            }
                        }
                        Event::ReasoningDelta(delta) => {
                            let now = Instant::now();
                            let touch = match &mut slot.step {
                                Some((LiveStep::Reasoning { bytes }, _)) => {
                                    *bytes += delta.len();
                                    slot.last_delta_touch.is_none_or(|t| {
                                        now.duration_since(t) >= Duration::from_secs(2)
                                    })
                                }
                                _ => {
                                    slot.step =
                                        Some((LiveStep::Reasoning { bytes: delta.len() }, now));
                                    true
                                }
                            };
                            if !touch {
                                continue;
                            }
                            slot.last_delta_touch = Some(now);
                        }
                        Event::TextDelta(delta) => {
                            let now = Instant::now();
                            let touch = match &mut slot.step {
                                Some((LiveStep::Responding { bytes }, _)) => {
                                    *bytes += delta.len();
                                    slot.last_delta_touch.is_none_or(|t| {
                                        now.duration_since(t) >= Duration::from_secs(2)
                                    })
                                }
                                _ => {
                                    slot.step =
                                        Some((LiveStep::Responding { bytes: delta.len() }, now));
                                    true
                                }
                            };
                            if !touch {
                                continue;
                            }
                            slot.last_delta_touch = Some(now);
                        }
                        Event::Usage { usage, .. } => {
                            slot.cost.record(usage);
                            slot.last_error = None;
                            slot.last_delta_touch = None;
                        }
                        Event::Error(err) => {
                            slot.last_error =
                                Some(err.lines().next().unwrap_or_default().to_string());
                        }
                        // Wake views which read the authoritative inbox ledger or tasks.
                        Event::Delivery(_) | Event::SettingsChanged(_) | Event::Task { .. } => {}
                        _ => continue,
                    }
                    drop(table);
                    if settings_changed {
                        // Read the latest effective inbox settings, never this
                        // event's possibly superseded selection payload.
                        agents.save_current(Some((&name, life)));
                    }
                    agents.touch();
                }
                answer
            }))
        };
        #[cfg(test)]
        wait_at_gate(&shared.running_gate, &name).await;
        // A host shutdown is not a stop: the turn is dropped where it is and
        // the journal keeps saying it is running (RFC 0035).
        let mut suspending = false;
        let disposition_start = agent.records().len();
        let outcome = {
            let turn = agent.run_pending(&tx);
            tokio::pin!(turn);
            let outcome = tokio::select! {
                biased;
                _ = requested(&mut suspended) => {
                    suspending = true;
                    None
                }
                _ = &mut stopped => None,
                result = &mut turn => Some(result),
            };
            // Stopped because the agent was retired (deleted, or its table
            // shut down): the turn is held, never polled again, so it takes
            // no further step, yet its calls keep running to reap their
            // processes through the grace `retire` gives them. Dropping it
            // would `SIGKILL` them at once. The driver is aborted after it.
            if outcome.is_none() && !suspending {
                let gone = {
                    let table = shared.table.lock().unwrap();
                    table.generation != generation
                        || !table
                            .slots
                            .iter()
                            .any(|slot| slot.spec.name == name && slot.life == life.serial)
                };
                if gone {
                    retired().await
                }
            }
            outcome
        };
        if let Some(Err(error)) = &outcome {
            let _ = tx.send(Event::Error(diagnostic_error(error)));
        }
        let _ = end_turn.send(());
        drop(tx);
        #[cfg(test)]
        {
            let gate = {
                let mut gate = shared.settlement_gate.lock().unwrap();
                if gate.as_ref().is_some_and(|gate| gate.name == name) {
                    gate.take()
                } else {
                    None
                }
            };
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        let mut turn_reply = (&mut watcher.0)
            .await
            .expect("agent event watcher panicked");
        if suspending {
            park_suspended(&mut agent, &suspension).await;
        }
        let discarded: BTreeMap<_, _> = agent.records().get(disposition_start..).unwrap_or_default().iter().filter_map(|record| {
            match record {
                SessionRecord::Durable(bruh_core::durable::Fact::RequestDiscarded { from, id, reason, .. }) =>
                    Some(((from.clone(), id.parse::<u64>().ok()?), reason.clone())),
                _ => None,
            }
        }).collect();
        let consumed = turn_reply.consumed;
        let ids = std::mem::take(&mut turn_reply.ids);
        let sources = std::mem::take(&mut turn_reply.sources);
        // Work done before a stop or failure still reaches the requester.
        let partial = |outcome: String| with_last(outcome, turn_reply.last());
        // A failed repair is caught by the readiness check before the next turn.
        let (reply, failure) = match outcome {
            Some(Ok(_)) => (Ok(turn_reply.reply()), None),
            Some(Err(error)) => {
                let _ = agent.interrupt("the turn failed");
                let error = model_error(&error);
                (Err(partial(format!("{name} failed: {error}"))), Some(error))
            }
            None => {
                let _ = agent.interrupt("stopped");
                (Err(partial(format!("{name} was stopped"))), None)
            }
        };
        let current = 'answer: {
            let mut table = shared.table.lock().unwrap();
            if table.generation != generation {
                break 'answer None;
            }
            let Some(slot) = slot_mut(&mut table, &name) else {
                break 'answer None;
            };
            if slot.life != life.serial || slot.inbox.delivery().owner != owner {
                break 'answer None;
            }
            // A stop could notify this turn's waiter after core finished.
            // Apply it to this settlement, not to the next turn's input.
            let late_stop = reply.is_ok()
                && std::future::Future::poll(
                    stopped.as_mut(),
                    &mut std::task::Context::from_waker(std::task::Waker::noop()),
                )
                .is_ready();
            // A releasing hold has not yet been delivered. Stop it before
            // routing this turn's success, leaving fresh requests untouched.
            // Tasks settle independently of the agents table. Use one
            // observation to decide both late Stop and hold/release routing.
            let waited_on = reply.is_ok().then(|| slot.operations.waited_on()).flatten();
            let stop_release = late_stop && waited_on.is_none();
            let stopped_forward = stop_release && slot.held_forward.is_some();
            let stopped_release = if stop_release {
                stop_held_work(&mut table, &name, None, Some(&mut agent))
            } else {
                Vec::new()
            };
            let slot = slot_mut(&mut table, &name).expect("validated under the same lock");
            // A finished turn answers what it consumed; anything that arrived
            // after its last step waits for the next turn. Failure answers all
            // pending work; Stop answers the cutoff plus accepted inputs. In
            // both cases only answered unread entries leave the queue.
            //
            // A normal end waiting on a background task holds served requests.
            let mut held: Option<(String, Vec<u64>)> = None;
            let held_before = slot.held_said.take();
            let held_last = slot.held_last.take();
            let quiet_stop = reply.is_err() && failure.is_none() && turn_reply.last().is_none();
            let stopped_hold = if quiet_stop {
                held_last
                    .as_deref()
                    .map(|last| with_last(format!("{name} was stopped"), Some(last)))
            } else {
                None
            };
            let (rejected, rest): (Vec<_>, Vec<_>) = slot.pending.drain(..)
                .partition(|request| discarded.contains_key(&(request.from.clone(), request.id)));
            slot.pending = rest;
            let answer = match &reply {
                Ok(_) => {
                    let (answer, keep): (Vec<_>, Vec<_>) = slot.pending.drain(..).partition(|request| {
                        request.carried || request.held.is_some() || ids.contains(&request.id)
                    });
                    match waited_on.as_ref().filter(|_| !answer.is_empty()) {
                        Some(task) => {
                            let ids = answer.iter().map(|request| request.id).collect();
                            slot.pending = answer
                                .into_iter()
                                .map(|mut request| {
                                    request.held = Some(task.clone());
                                    request
                                })
                                .chain(keep)
                                .collect();
                            held = Some((task.clone(), ids));
                            Vec::new()
                        }
                        None => {
                            slot.pending = keep;
                            answer
                        }
                    }
                }
                Err(text) if failure.is_none() => cancel_matching_requests(slot, &mut agent, text, |request| {
                    request.id <= stop_through || ids.contains(&request.id)
                }),
                Err(text) => cancel_requests(slot, &mut agent, text),
            };
            publish_requests(slot);
            slot.held_said = held.as_ref().and_then(|(_, ids)| {
                turn_reply
                    .final_reply()
                    .map(|text| (text.to_owned(), ids.clone()))
                    .or_else(|| held_before.clone())
            });
            slot.held_last = held.as_ref().and_then(|_| {
                turn_reply.last().map(str::to_owned).or_else(|| held_last.clone())
            });
            // A successful turn can have no new final to display or forward.
            let said_nothing = reply.is_ok() && turn_reply.final_reply().is_none();
            if let Ok(text) = &reply
                && !said_nothing
                && held.is_none()
            {
                slot.last_reply = Some(text.clone());
            }
            slot.cost = agent.cost();
            slot.turns += 1;
            slot.activity = None;
            slot.active_tools.clear();
            slot.step = None;
            slot.last_delta_touch = None;
            slot.turn = None;
            if reply.is_ok() {
                slot.last_error = None;
            } else if let Some(err) = &failure {
                slot.last_error = Some(err.clone());
            }
            if slot.state == State::Running {
                slot.state = State::Idle;
            }
            let text = match &reply {
                Ok(text) | Err(text) => text,
            };
            // A hold that ended without a turn that spoke (its task was
            // cancelled, or collected by the agent's own background script)
            // uses the eligible final saved for the affected requests.
            let outcome = reply.as_deref().map_err(String::as_str);
            let held_text = held_before
                .as_ref()
                .filter(|(said, _)| said_nothing && outcome != Ok(said.as_str()));
            let parent = slot.spec.parent.clone();
            let retry = !slot.inbox.is_empty();
            // A result passed uphill waits for the task its turn waits on, as
            // a request does: the forward is held, with what the turn said,
            // and the first turn that ends without such a wait sends it.
            let still_waiting = waited_on.is_some();
            let prior = slot.held_forward.take();
            let new_forward = !stopped_forward
                && stopped_release.is_empty()
                && !said_nothing
                && answer.is_empty()
                && held.is_none()
                && sources
                    .iter()
                    .any(|source| was_descendant(&table, source, &name));
            let forwards = prior.is_some() || new_forward;
            // An unrelated wake while still waiting cannot replace the
            // descendant result we are holding. A new descendant result,
            // or a new final when the hold releases, can replace it.
            let forward_text = if quiet_stop && let Some(said) = prior.as_deref() {
                Some(with_last(
                    format!("{name} was stopped"),
                    held_last.as_deref().or(Some(said)),
                ))
            } else if new_forward || (!still_waiting && !said_nothing) {
                Some(text.clone())
            } else {
                prior
            };
            let parent_received_forward = answer.iter().any(|request| {
                let request_text = if let Some(reason) = stopped_hold.as_deref()
                    && request.held.is_some()
                {
                    reason
                } else if let Some((said, ids)) = held_text
                    && ids.contains(&request.id)
                {
                    said
                } else {
                    text
                };
                request.from == parent && Some(request_text) == forward_text.as_deref()
            });
            let mut answered = stopped_release;
            let mut parked = Vec::new();
            for request in rejected {
                let reason = &discarded[&(request.from.clone(), request.id)];
                answered.extend(settle_driver_requests(&table, &agent, &name, vec![request], Err(reason), &mut parked));
            }
            let mut deliver_group = |group, result| {
                answered.extend(settle_driver_requests(&table, &agent, &name, group, result, &mut parked));
            };
            let answer = if let Some((said, ids)) = held_text {
                let (prior, fresh) = answer.into_iter().partition(|request| ids.contains(&request.id));
                deliver_group(prior, Ok(said));
                fresh
            } else {
                answer
            };
            let answer = if let Some(reason) = stopped_hold.as_deref() {
                let (held, fresh): (Vec<_>, Vec<_>) = answer.into_iter().partition(|request| request.held.is_some());
                deliver_group(held, Err(reason));
                fresh
            } else {
                answer
            };
            deliver_group(answer, outcome);
            if let Some(slot) = slot_mut(&mut table, &name) { slot.parked_requests.extend(parked); }
            if forwards && let Some(said) = forward_text {
                if still_waiting {
                    // Waiting on its own work: the real result comes later.
                    if let Some(slot) = slot_mut(&mut table, &name) {
                        slot.held_forward = Some(said);
                    }
                } else if !parent_received_forward {
                    // Resume the delegation chain unless the creator already
                    // gets this same text as a request answer.
                    reply_to_one(&table, &name, &parent, &[], &said);
                }
            }
            // A turn that failed before reading anything would fail the same
            // way on the input still queued: wait for the human instead.
            if let Some(error) = failure
                && !consumed
                && retry
            {
                answered.extend(pause(&mut table, &name, format!("a failure: {error}"), &mut agent));
            }
            if late_stop && (held.is_some() || still_waiting && forwards) {
                answered.extend(stop_held_work(&mut table, &name, None, Some(&mut agent)));
                held = None;
            }
            Some((answered, held))
        };
        let Some((answered, held)) = current else {
            retired().await
        };
        record_replied(&mut agent, &answered);
        if let Some((task, ids)) = held {
            record_held(&mut agent, &ids, &task);
        }
        agents.touch();
        // Let the frontend and other agents breathe between turns.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[cfg(test)]
mod tests;
