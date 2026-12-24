//! What the terminal holds of the conversation it shows.
//!
//! The terminal is always a client of `BruhService` (RFC 0037): these traits
//! are implemented over RPC by whoever connected it, to a daemon or to the
//! host in its own process, keeping a copy of what the terminal reads at draw
//! time. The terminal only ever asks. Core's own handles implement them too,
//! for this crate's tests only.
//!
//! Every method is synchronous because the terminal calls them from its key
//! handler and its draw path. An implementation over a connection keeps the
//! state that is read here up to date from its stream, and makes the calls that
//! change something in order.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use tokio::sync::{mpsc, watch};

/// What an action asks of the root, as `RunAction` carries it.
pub use bruh_proto::pb::__buffa::oneof::action_spec::Kind as ActionKind;
/// One change to an agent, as `Watch` carries it.
pub use bruh_proto::pb::__buffa::oneof::agent_update::Change;
/// One queued input, as the root's queue lists it.
pub use bruh_proto::pb::__buffa::oneof::pending_input_item::Kind as PendingKind;

/// An action for the root's queue.
pub fn action(kind: ActionKind) -> pb::ActionSpec {
    pb::ActionSpec {
        kind: Some(kind),
        ..Default::default()
    }
}

/// A path the protocol sends as a string, empty for none.
pub fn path(text: &str) -> Option<std::path::PathBuf> {
    (!text.is_empty()).then(|| std::path::PathBuf::from(text))
}

/// The root's queue: where typed input and local commands go, and what is
/// waiting in it.
pub trait Queue: Send + Sync {
    /// The queue as the host last sent it: its generation, journal, settings,
    /// actions and pending input (running first, then queued), generations
    /// numbered by the connection.
    fn snapshot(&self) -> pb::InboxSnapshot;
    /// The root's input delivery, as its host reports it.
    fn delivery(&self) -> pb::Delivery;
    /// Refused when the message did not reach the queue (over a connection
    /// that is down, say): the caller still has the text.
    fn push_user(&self, text: String) -> Result<()>;
    fn push_action(&self, action: pb::ActionSpec);
    /// `None` when the session has moved on from `generation`.
    fn push_action_for(&self, generation: u64, action: pb::ActionSpec) -> Option<u64>;
    /// What a catalog said a model's effort levels are, for the host to
    /// validate effort selections against.
    fn observe_effort_options(&self, options: pb::ObservedEffortOptions);
    /// Nothing queued, running or waiting to settle.
    fn is_empty(&self) -> bool;
    /// The terminal drew a frame, or is about to wait on the terminal itself.
    /// In process, the agent's reaction to what was just queued races the
    /// terminal, which reaches its next frame first unless it waits on the
    /// terminal on the way. A queue kept over a connection holds later changes
    /// back until this, so what was queued is shown the same way.
    fn frame_boundary(&self) {}
    /// Request immediate SIGKILL escalation during an active session switch
    /// teardown (the host runs the switch).
    fn force_switch(&self) {}
    /// The saved session the human picked (Ctrl-S) in `generation`: the
    /// connection opens it, switches to it, or reloads the one shown.
    fn select_session(&self, generation: u64, path: std::path::PathBuf) -> Selected {
        match self.push_action_for(
            generation,
            action(ActionKind::Resume(path.display().to_string())),
        ) {
            Some(_) => Selected::Done,
            None => Selected::Changed,
        }
    }
    /// The queue's session generation.
    fn generation(&self) -> u64 {
        self.snapshot().generation
    }
    /// The journal of the session shown, when it keeps one.
    fn session_path(&self) -> Option<std::path::PathBuf> {
        path(&self.snapshot().session_path)
    }
}

/// What became of a picked saved session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selected {
    /// The session moved on while the picker was open: nothing happened.
    Changed,
    /// Handled; anything to say about it arrives as news.
    Done,
    /// What to say on the line under the status bar.
    Said(String),
}

/// The host's model providers, in the protocol's terms: what Ctrl-P's picker
/// lists and loads, its quota pane, the status bar's context window and
/// default effort, and interactive sign-in (`ListProviders`, `GetModelInfo`,
/// `GetProviderQuota`, `StartProviderLogin`, `SubmitProviderLogin`).
pub trait Providers: Send + Sync {
    /// The providers as last listed, without asking: the picker opens on them
    /// at once. Their readiness is as of that listing; [`Self::refresh`]
    /// renews it.
    fn list(&self) -> pb::ListProvidersResponse;
    /// List them again, and keep that listing for [`Self::list`].
    fn refresh(&self) -> BoxFuture<'static, Result<pb::ListProvidersResponse>>;
    /// A provider's models (`model` empty), or one model's context window,
    /// effort levels and display name. A cold catalog is network work on the
    /// host: this may take a while.
    fn model_info(
        &self,
        provider: &ProviderId,
        model: &str,
    ) -> BoxFuture<'static, Result<pb::GetModelInfoResponse>>;
    /// The provider's subscription quota; `refresh` bypasses its freshness.
    fn quota(
        &self,
        provider: &ProviderId,
        refresh: bool,
    ) -> BoxFuture<'static, Result<pb::GetProviderQuotaResponse>>;
    /// Start an interactive sign-in: its updates, in order. Dropping the
    /// stream cancels the attempt.
    fn start_login(
        &self,
        provider: &ProviderId,
    ) -> BoxStream<'static, Result<pb::StartProviderLoginResponse>>;
    /// The redirect URL or authorization code pasted for the attempt
    /// `input_handle` names. An attempt that already finished (the browser's
    /// callback completed it meanwhile) is not an error.
    fn submit_login(
        &self,
        input_handle: String,
        value: String,
    ) -> BoxFuture<'static, Result<pb::SubmitProviderLoginResponse>>;
}

/// The provider `id` names, as the terminal passes providers around.
pub fn provider_id(id: &pb::ProviderIdentity) -> ProviderId {
    ProviderId::new(&id.r#type, &id.name)
}

/// The host's saved conversations, in the protocol's terms: what the session
/// picker (Ctrl-S, `:sessions`) lists and `:name` renames
/// (`ListConversations`, `RenameConversation`).
pub trait Sessions: Send + Sync {
    /// Every saved conversation, most recent activity first.
    fn conversations(&self) -> BoxFuture<'static, Result<pb::ListConversationsResponse>>;
    /// The conversation this connection shows, as its `Watch` reports it:
    /// a new conversation's journal is written only once there is something
    /// to save, so the catalog may not list it yet.
    fn shown(&self) -> Option<pb::ConversationSummary>;
    fn rename(
        &self,
        request: pb::RenameConversationRequest,
    ) -> BoxFuture<'static, Result<pb::RenameConversationResponse>>;
}

/// A core delivery snapshot as its host would send it: this crate's tests,
/// queueing on core's inbox.
#[cfg(test)]
pub(crate) fn delivery_fixture(snapshot: bruh_core::delivery::Snapshot) -> pb::Delivery {
    use bruh_core::delivery::{State, WaitKind};
    use pb::{delivery_input, delivery_wait};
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
                    Some(bruh_core::item::MessageOrigin::Agent) => {
                        pb::message::Origin::ORIGIN_AGENT
                    }
                    Some(bruh_core::item::MessageOrigin::Runtime) => {
                        pb::message::Origin::ORIGIN_RUNTIME
                    }
                    Some(bruh_core::item::MessageOrigin::Compaction) => {
                        pb::message::Origin::ORIGIN_COMPACTION
                    }
                }
                .into(),
                preview: input.preview.clone(),
                operation_id: input.operation_id,
                state: match input.state {
                    State::Queued => delivery_input::State::STATE_QUEUED,
                    State::Accepted => delivery_input::State::STATE_ACCEPTED,
                    State::Submitted => delivery_input::State::STATE_SUBMITTED,
                    State::Discarded => delivery_input::State::STATE_DISCARDED,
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
                    WaitKind::Preparing => delivery_wait::Kind::KIND_PREPARING,
                    WaitKind::Provider => delivery_wait::Kind::KIND_PROVIDER,
                    WaitKind::Tool => delivery_wait::Kind::KIND_TOOL,
                    WaitKind::Observer => delivery_wait::Kind::KIND_OBSERVER,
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

/// The root's plugin commands: their names, what they report, and running one.
pub trait CommandSource: Send + Sync {
    fn names(&self) -> Vec<String>;
    /// Run `line` if it names a command; `None` when it is a message. The
    /// command runs where the conversation is hosted, which applies its input
    /// and control: only its message and table come back.
    fn prepare(&self, line: &str) -> Result<Option<pb::SendResponse>>;
    fn statuses(&self) -> Vec<pb::PluginStatusInfo>;
    /// Bumped whenever statuses or what a command would show may have changed.
    fn subscribe(&self) -> watch::Receiver<u64>;
}

/// A fixed command catalog that runs nothing: this crate's tests.
#[cfg(test)]
#[derive(Default)]
pub struct FixedCommands(pub pb::CommandCatalog);

#[cfg(test)]
impl CommandSource for FixedCommands {
    fn names(&self) -> Vec<String> {
        self.0.names.clone()
    }
    fn prepare(&self, _line: &str) -> Result<Option<pb::SendResponse>> {
        Ok(None)
    }
    fn statuses(&self) -> Vec<pb::PluginStatusInfo> {
        self.0.statuses.clone()
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        watch::channel(0).1
    }
}

/// A background task's transition, as the connection reports it.
///
/// stage-3 bridge: the lead renders pb::ToolResult. Until the transcript
/// renders the protocol's tool result, a finished task's result also comes as
/// core's `Done`, converted by the adapter from the update's `result`.
pub type TaskNews = (pb::TaskUpdate, Option<bruh_core::tool::Done>);

/// The root's operation table, as far as the status bar and the tasks panel
/// read it.
pub trait TaskView: Send + Sync {
    fn tally(&self) -> pb::TaskTally;
    fn elapsed(&self, id: u64) -> Option<Duration>;
    /// Every background task, oldest first, and how many older ones a
    /// connection left out: it carries only the newest. An open task's
    /// `elapsed_ms` is as of now.
    fn list(&self) -> pb::TaskList;
    /// Signalled whenever the tally or the listing may have changed, including
    /// when no task transitioned: a result collected, or delivered to the model.
    fn subscribe_tally(&self) -> watch::Receiver<()>;
}

/// No background tasks: this crate's tests.
#[cfg(test)]
pub struct NoTasks(watch::Sender<()>);

#[cfg(test)]
impl Default for NoTasks {
    fn default() -> Self {
        Self(watch::channel(()).0)
    }
}

#[cfg(test)]
impl TaskView for NoTasks {
    fn tally(&self) -> pb::TaskTally {
        pb::TaskTally::default()
    }
    fn elapsed(&self, _id: u64) -> Option<Duration> {
        None
    }
    fn list(&self) -> pb::TaskList {
        pb::TaskList::default()
    }
    fn subscribe_tally(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

/// A connection's cached conversation, independent of a local journal path.
#[derive(Debug, Clone)]
pub struct AgentTranscript {
    /// Changes whenever the cached items change, including history replacement.
    pub revision: u64,
    pub items: Vec<pb::Entry>,
}

/// The session's other agents, each as its host reports it.
pub trait AgentTable: Send + Sync {
    /// Every agent but the root. A running agent's elapsed times are as of now.
    fn entries(&self) -> Vec<pb::AgentStatus>;
    /// `name`'s status; the root's too, where the table knows it (the
    /// computer it is attached to is its `execution`).
    fn entry(&self, name: &str) -> Option<pb::AgentStatus> {
        self.entries().into_iter().find(|entry| entry.name == name)
    }
    /// Cached remote history. `None` keeps the local journal-backed view.
    fn transcript(&self, _name: &str) -> Option<AgentTranscript> {
        None
    }
    fn deleted(&self) -> Vec<pb::DeletedAgent>;
    fn delivery(&self, name: &str) -> Option<pb::Delivery>;
    /// Bumped on every change to the table.
    fn subscribe(&self) -> watch::Receiver<u64>;
    fn stop(&self, name: &str) -> Result<()>;
    fn delete(&self, name: &str) -> Result<Vec<String>>;
    /// What the human typed to `name`, for its queue.
    fn tell(&self, name: &str, text: &str) -> Result<()>;
    /// The human spoke: agents paused for want of them may go on.
    fn human_input(&self);
    /// End every agent, gracefully within `grace`.
    fn shutdown(&self, grace: Duration) -> BoxFuture<'static, ()>;
}

/// One page of a script's calls past what its result itemized, from the call
/// log (RFC 0036 § Every call, recorded), for the script detail view.
#[derive(Debug, Clone)]
pub struct CallsRequest {
    /// The agent whose script it is; the root when `None`.
    pub agent: Option<String>,
    /// That agent's journal, where the terminal knows it.
    pub journal: Option<std::path::PathBuf>,
    /// The script's own call: the outer tool call's id.
    pub call_id: String,
    pub offset: usize,
    pub limit: usize,
    /// How many calls the script made, as its result says: a log holding a
    /// different number under this id is another script's.
    pub expected_total: usize,
}

/// Where a script's calls are paged from: `ListExecutionCalls` over the
/// terminal's connection, the response as the host sent it.
pub trait ExecutionCalls: Send + Sync {
    fn page(
        &self,
        request: CallsRequest,
    ) -> BoxFuture<'static, Result<bruh_proto::pb::ListExecutionCallsResponse>>;
}

/// An agents table handle, as `Options` carries it.
pub type Agents = Arc<dyn AgentTable>;

/// Secret manager control: vault status, pending approval/unlock prompts,
/// and active target-scoped leases.
pub trait SecretControl: Send + Sync {
    fn state(&self) -> bruh_proto::pb::SecretState;
    fn subscribe(&self) -> watch::Receiver<u64>;
    /// Answer a pending request. The connection fills in the conversation.
    fn resolve(
        &self,
        decision: bruh_proto::pb::ResolveSecretRequestRequest,
    ) -> BoxFuture<'static, Result<()>>;
    fn unlock(
        &self,
        vault: &str,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> BoxFuture<'static, Result<()>>;
    fn lock(&self, vault: &str) -> BoxFuture<'static, Result<()>>;
    fn sync(&self, vault: &str) -> BoxFuture<'static, Result<()>>;
    fn revoke(&self, lease_id: Option<&str>) -> BoxFuture<'static, Result<()>>;
}

/// A replacement remote projection after switching sessions or falling behind.
///
/// Unlike a core event, this replaces previously displayed partial output as
/// well as durable history. It belongs only to the terminal connection seam.
#[derive(Debug)]
pub struct Recovery {
    /// A client-local session switch: stash this session's editor and show the
    /// target's root. `None` resynchronizes the same session without navigation.
    pub switch_from: Option<std::path::PathBuf>,
    /// A switch the host ran (`SessionSwitch`), named as its progress named
    /// the target: the editor's draft goes along to the target, as a session
    /// switch always took it.
    pub switched_to: Option<String>,
    /// The session shown, opened again because the human picked it: said as
    /// a resumed session is.
    pub reloaded: bool,
    pub items: Vec<pb::Entry>,
    pub human_turns: usize,
    /// The root's status: its settings, directory, cost and phase.
    pub status: pb::AgentStatus,
    pub context_files: Vec<std::path::PathBuf>,
    pub context_measured: bool,
    pub running_turn: Option<u64>,
    pub streaming_text: String,
    pub streaming_reasoning: String,
    pub title: Option<String>,
    pub title_revision: u64,
    /// The adapter must await this acknowledgement before forwarding later
    /// news: recovery discards queued news already covered by this snapshot.
    pub applied: Option<tokio::sync::oneshot::Sender<()>>,
    /// This replacement restores a lost connection: what the terminal says
    /// about it once the snapshot is shown.
    pub reconnected: Option<Reconnected>,
    /// History before `items`, still being loaded.
    pub earlier: Option<Earlier>,
}

/// History before what the terminal was given, still on its way: a long
/// conversation is shown from its newest entries at once, and what came
/// before them follows. Nothing is drawn from it unless a write reaches back
/// that far.
#[derive(Debug)]
pub struct Earlier {
    /// How many transcript entries come before the ones given.
    pub count: usize,
    /// Their items, oldest first. Dropped unsent when they cannot be loaded.
    pub items: tokio::sync::oneshot::Receiver<Vec<pb::Entry>>,
}

/// The source of the notices a connection adapter emits about its own calls:
/// a request the host refused or never received. The terminal shows them
/// where the human looks, not only among diagnostics.
pub const CONNECTION: &str = "connection";

/// Where the terminal's connection to its conversation's host stands: a
/// daemon's can be lost and restored; the host in the terminal's own process
/// goes only with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Watching the conversation: what the terminal shows is current.
    Connected,
    /// Lost, and being restored without anyone asking.
    Reconnecting {
        /// Why the connection, or the latest attempt to restore it, failed.
        error: String,
        /// Attempts made since it was lost.
        attempts: u32,
        /// When it was lost.
        since: std::time::Instant,
        /// When the next attempt starts; `None` while one is under way.
        retry_at: Option<std::time::Instant>,
    },
    /// Lost, and not retried until the human asks ([`Connection::retry`]):
    /// trying again would fail the same way.
    Lost {
        error: String,
        since: std::time::Instant,
    },
}

impl ConnectionState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }
}

/// What restoring a lost connection found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconnected {
    /// Why it was lost, not why the attempts after that failed.
    pub error: String,
    /// How long the terminal was without it.
    pub after: Duration,
    /// The host no longer had the conversation open — it restarted, or
    /// reclaimed it — and opened it again from its journal.
    pub reopened: bool,
    /// The host had lost a conversation that was never saved; this is a new
    /// one in the same directory.
    pub replaced: bool,
}

/// An attached terminal's connection to the host of its conversation.
///
/// While it is down the terminal keeps everything it shows and everything
/// typed; nothing is queued to be sent later. A request made meanwhile is
/// refused, and the human decides again once it is back.
pub trait Connection: Send + Sync {
    fn state(&self) -> ConnectionState;
    /// Changes whenever the state does.
    fn subscribe(&self) -> watch::Receiver<ConnectionState>;
    /// Try to reconnect now instead of when the backoff says.
    fn retry(&self);
}

/// What the terminal needs of a conversation to start showing it: its history
/// and settings as they are now, and the handles above.
pub struct Start {
    pub items: Vec<pb::Entry>,
    /// Original human inputs in `items`, for numbering turns.
    pub human_turns: usize,
    pub provider: ProviderId,
    pub model: String,
    pub effort: Option<String>,
    pub cwd: std::path::PathBuf,
    /// The home directory paths are shown relative to: where the agent runs.
    pub home: Option<std::path::PathBuf>,
    pub session_path: Option<std::path::PathBuf>,
    pub context_files: Vec<std::path::PathBuf>,
    pub cost: pb::Cost,
    /// The root's status the terminal starts from: later statuses are told
    /// apart from it (its phase, the call it is running).
    pub status: pb::AgentStatus,
    /// The current context has a main-request measurement.
    pub context_measured: bool,
    pub inbox: Arc<dyn Queue>,
    pub commands: Arc<dyn CommandSource>,
    pub tasks: Arc<dyn TaskView>,
    /// Background task transitions, for the whole session.
    pub task_news: mpsc::UnboundedReceiver<TaskNews>,
    /// Replacement snapshots: after falling behind, reconnecting or a
    /// session switch.
    pub recoveries: Option<mpsc::UnboundedReceiver<Recovery>>,
    /// The connection to the conversation's host; `None` only in tests.
    pub connection: Option<Arc<dyn Connection>>,
    /// The daemon's socket the connection goes through; `None` for the
    /// host in this process.
    pub daemon: Option<std::path::PathBuf>,
    /// History before `items`, still being loaded.
    pub earlier: Option<Earlier>,
}

/// What the root's conversation tells the terminal, in order, as the
/// protocol carries it.
#[derive(Debug)]
pub enum News {
    /// Queued input woke the root; this is turn `n`, as the connection
    /// numbers them.
    Started(u64),
    /// One change to the root: its status, streamed output, a settled entry,
    /// a notice, progress, a running script's call, its delivery, or the end
    /// of its turn.
    Root(Change),
    /// The name of the session shown in `generation` changed.
    Title {
        path: std::path::PathBuf,
        generation: u64,
        title: pb::Title,
    },
    /// A session switch the host runs, as it goes.
    Switch(pb::SessionSwitch),
}

/// The terminal's side of the root's conversation: its news, and stopping
/// its turns.
pub struct Root {
    pub news: mpsc::UnboundedReceiver<News>,
    stop: Arc<watch::Sender<u64>>,
    maintenance: Arc<watch::Sender<u64>>,
    /// Set before the handle drops: the host suspends a running turn for the
    /// next executor instead of stopping it (RFC 0035).
    suspend: Arc<std::sync::atomic::AtomicBool>,
    /// Dropped, it tells the connection the terminal let go.
    _dropped: watch::Sender<()>,
}

impl Root {
    /// Stop turn `n` if it is still running. Naming the turn keeps a late
    /// request from stopping the next one.
    pub fn stop(&self, turn: u64) {
        self.stop.send_if_modified(|stopped| {
            let newer = turn > *stopped;
            *stopped = (*stopped).max(turn);
            newer
        });
        self.cancel_maintenance();
    }

    /// Cancel idle auxiliary work without inventing a conversational turn ID.
    pub fn cancel_maintenance(&self) {
        self.maintenance
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    /// Let go for a host shutdown (RFC 0035): a running turn is suspended
    /// for whoever continues its journal, not stopped.
    pub fn suspend(self) {
        self.suspend
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// A shared switch that suspends instead of stopping when the handle
    /// drops, for owners that drop the handle elsewhere.
    pub fn suspender(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.suspend.clone()
    }

    /// A handle whose news the caller writes, for testing the terminal.
    #[cfg(test)]
    pub fn scripted() -> (Self, mpsc::UnboundedSender<News>) {
        let (root, elsewhere) = Self::elsewhere();
        (root, elsewhere.news)
    }

    /// A handle for a conversation the caller relays: the returned
    /// [`Elsewhere`] writes its news and carries the terminal's stops.
    pub fn elsewhere() -> (Self, Elsewhere) {
        let (news_tx, news) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(0);
        let (maintenance, maintenance_rx) = watch::channel(0);
        let (dropped, dropped_rx) = watch::channel(());
        let root = Root {
            news,
            stop: Arc::new(stop),
            maintenance: Arc::new(maintenance),
            suspend: Default::default(),
            _dropped: dropped,
        };
        let elsewhere = Elsewhere {
            news: news_tx,
            stop: stop_rx,
            maintenance: maintenance_rx,
            dropped: dropped_rx,
        };
        (root, elsewhere)
    }
}

/// The connection's side of a [`Root`].
pub struct Elsewhere {
    pub news: mpsc::UnboundedSender<News>,
    /// The highest turn the terminal asked to stop.
    pub stop: watch::Receiver<u64>,
    /// Bumped each time the terminal cancels idle maintenance.
    pub maintenance: watch::Receiver<u64>,
    /// Closes when the terminal drops its handle.
    pub dropped: watch::Receiver<()>,
}
