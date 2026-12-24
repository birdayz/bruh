//! What the terminal holds of the conversation it shows.
//!
//! In-process, these are core's own handles: the root's inbox, its command
//! registry, its operation table and the agents table. Attached to a daemon
//! (RFC 0028), the same traits are implemented over RPC by whoever attached,
//! keeping a copy of what the terminal reads at draw time. Nothing here knows
//! which; the terminal only ever asks.
//!
//! Every method is synchronous because the terminal calls them from its key
//! handler and its draw path. An implementation over a connection keeps the
//! state that is read here up to date from its stream, and makes the calls that
//! change something in order.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bruh_core::action::{Action, Snapshot};
use bruh_core::delivery;
use bruh_core::inbox::PendingInput;
use bruh_core::plugin::{CommandOutput, PluginControl, PluginInput, PluginStatus};
use bruh_core::provider::{EffortOptions, ProviderId};
use futures_util::future::BoxFuture;
use tokio::sync::{mpsc, watch};

/// The root's queue: where typed input and local commands go, and what is
/// waiting in it.
pub trait Queue: Send + Sync {
    fn snapshot(&self) -> Snapshot;
    fn delivery(&self) -> delivery::Snapshot;
    /// Running first, then queued, in order.
    fn pending(&self) -> Vec<PendingInput>;
    /// Refused when the message did not reach the queue (over a connection
    /// that is down, say): the caller still has the text.
    fn push_user(&self, text: String) -> Result<()>;
    /// Prepared plugin input. Only an in-process command registry prepares
    /// one; a daemon applies its commands' input itself.
    fn push_plugin(&self, input: PluginInput);
    fn push_control(&self, control: PluginControl);
    fn push_action(&self, action: Action);
    /// `None` when the session has moved on from `generation`.
    fn push_action_for(&self, generation: u64, action: Action) -> Option<u64>;
    fn observe_effort_options(&self, provider: &ProviderId, model: &str, options: EffortOptions);
    /// Nothing queued, running or waiting to settle.
    fn is_empty(&self) -> bool;
    /// The terminal drew a frame, or is about to wait on the terminal itself.
    /// In process, the agent's reaction to what was just queued races the
    /// terminal, which reaches its next frame first unless it waits on the
    /// terminal on the way. A queue kept over a connection holds later changes
    /// back until this, so what was queued is shown the same way.
    fn frame_boundary(&self) {}
    /// Request immediate SIGKILL escalation during an active session switch
    /// teardown (attached terminal delegates to the daemon).
    fn force_switch(&self) {}
    /// The core inbox itself, when it is in this process: the agents table of
    /// a resumed session is attached to it.
    fn local(&self) -> Option<bruh_core::Inbox> {
        None
    }
}

impl Queue for bruh_core::Inbox {
    fn snapshot(&self) -> Snapshot {
        bruh_core::Inbox::snapshot(self)
    }
    fn delivery(&self) -> delivery::Snapshot {
        bruh_core::Inbox::delivery(self)
    }
    fn pending(&self) -> Vec<PendingInput> {
        bruh_core::Inbox::pending(self)
    }
    fn push_user(&self, text: String) -> Result<()> {
        bruh_core::Inbox::push_user(self, text);
        Ok(())
    }
    fn push_plugin(&self, input: PluginInput) {
        bruh_core::Inbox::push_plugin(self, input);
    }
    fn push_control(&self, control: PluginControl) {
        bruh_core::Inbox::push_control(self, control);
    }
    fn push_action(&self, action: Action) {
        bruh_core::Inbox::push_action(self, action);
    }
    fn push_action_for(&self, generation: u64, action: Action) -> Option<u64> {
        bruh_core::Inbox::push_action_for(self, generation, action)
    }
    fn observe_effort_options(&self, provider: &ProviderId, model: &str, options: EffortOptions) {
        bruh_core::Inbox::observe_effort_options(self, provider, model, options);
    }
    fn is_empty(&self) -> bool {
        bruh_core::Inbox::is_empty(self)
    }
    fn local(&self) -> Option<bruh_core::Inbox> {
        Some(self.clone())
    }
}

/// The root's plugin commands: their names, what they report, and running one.
pub trait CommandSource: Send + Sync {
    fn names(&self) -> Vec<String>;
    /// Run `line` if it names a command; `None` when it is a message. Over a
    /// connection the command's input and control are applied where it ran,
    /// and only its message and table come back.
    fn prepare(&self, line: &str) -> Result<Option<CommandOutput>>;
    fn statuses(&self) -> Vec<PluginStatus>;
    /// Bumped whenever statuses or what a command would show may have changed.
    fn subscribe(&self) -> watch::Receiver<u64>;
}

impl CommandSource for bruh_core::plugin::Commands {
    fn names(&self) -> Vec<String> {
        bruh_core::plugin::Commands::names(self)
            .map(str::to_owned)
            .collect()
    }
    fn prepare(&self, line: &str) -> Result<Option<CommandOutput>> {
        bruh_core::plugin::Commands::prepare(self, line)
    }
    fn statuses(&self) -> Vec<PluginStatus> {
        bruh_core::plugin::Commands::statuses(self)
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        bruh_core::plugin::Commands::subscribe(self)
    }
}

/// The root's operation table, as far as the status bar and the tasks panel
/// read it.
pub trait TaskView: Send + Sync {
    fn tally(&self) -> bruh_core::task::Tally;
    fn elapsed(&self, id: u64) -> Option<Duration>;
    /// Every background task, oldest first.
    fn listing(&self) -> Vec<bruh_core::task::Listing>;
    /// Older tasks `listing` leaves out: a connection carries only the newest.
    fn omitted(&self) -> usize {
        0
    }
    /// Signalled whenever the tally or the listing may have changed, including
    /// when no task transitioned: a result collected, or delivered to the model.
    fn subscribe_tally(&self) -> watch::Receiver<()>;
}

impl TaskView for bruh_core::task::Tasks {
    fn tally(&self) -> bruh_core::task::Tally {
        bruh_core::task::Tasks::tally(self)
    }
    fn elapsed(&self, id: u64) -> Option<Duration> {
        bruh_core::task::Tasks::elapsed(self, id)
    }
    fn listing(&self) -> Vec<bruh_core::task::Listing> {
        bruh_core::task::Tasks::listing(self)
    }
    fn subscribe_tally(&self) -> watch::Receiver<()> {
        bruh_core::task::Tasks::subscribe_changes(self)
    }
}

/// A connection's cached conversation, independent of a local journal path.
#[derive(Debug, Clone)]
pub struct AgentTranscript {
    /// Changes whenever the cached items change, including history replacement.
    pub revision: u64,
    pub items: Vec<bruh_core::Item>,
}

/// The session's other agents.
pub trait AgentTable: Send + Sync {
    fn entries(&self) -> Vec<bruh_agents::Entry>;
    fn entry(&self, name: &str) -> Option<bruh_agents::Entry> {
        self.entries().into_iter().find(|entry| entry.name == name)
    }
    /// Cached remote history. `None` keeps the local journal-backed view.
    fn transcript(&self, _name: &str) -> Option<AgentTranscript> {
        None
    }
    /// The remote computer `name`, the root included, is attached to, as a
    /// connection reports it. In process the computer catalog says instead
    /// ([`crate::computers::Control`]).
    fn computer(&self, _name: &str) -> Option<crate::computers::Attached> {
        None
    }
    fn deleted(&self) -> Vec<bruh_agents::Spec>;
    fn delivery(&self, name: &str) -> Option<delivery::Snapshot>;
    /// Bumped on every change to the table.
    fn subscribe(&self) -> watch::Receiver<u64>;
    fn stop(&self, name: &str) -> Result<()>;
    fn delete(&self, name: &str) -> Result<Vec<String>>;
    /// What the human typed to `name`, for its queue.
    fn tell(&self, name: &str, text: &str) -> Result<()>;
    /// The human spoke: agents paused for want of them may go on.
    fn human_input(&self);
    /// The table itself, when it is in this process: a session switch hands
    /// it the new root and restores that session's agents.
    fn local(&self) -> Option<&bruh_agents::Agents> {
        None
    }
    /// End every agent, gracefully within `grace`.
    fn shutdown(&self, grace: Duration) -> BoxFuture<'static, ()>;
}

impl AgentTable for bruh_agents::Agents {
    fn entries(&self) -> Vec<bruh_agents::Entry> {
        bruh_agents::Agents::entries(self)
    }
    fn entry(&self, name: &str) -> Option<bruh_agents::Entry> {
        bruh_agents::Agents::entry(self, name)
    }
    fn deleted(&self) -> Vec<bruh_agents::Spec> {
        bruh_agents::Agents::deleted(self)
    }
    fn delivery(&self, name: &str) -> Option<delivery::Snapshot> {
        bruh_agents::Agents::delivery(self, name)
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        bruh_agents::Agents::subscribe(self)
    }
    fn stop(&self, name: &str) -> Result<()> {
        bruh_agents::Agents::stop(self, None, name)
    }
    fn delete(&self, name: &str) -> Result<Vec<String>> {
        bruh_agents::Agents::delete(self, None, name)
    }
    fn tell(&self, name: &str, text: &str) -> Result<()> {
        bruh_agents::Agents::from_human(self, name, text)
    }
    fn human_input(&self) {
        bruh_agents::Agents::human_input(self);
    }
    fn local(&self) -> Option<&bruh_agents::Agents> {
        Some(self)
    }
    fn shutdown(&self, grace: Duration) -> BoxFuture<'static, ()> {
        let agents = self.clone();
        Box::pin(async move { agents.shutdown(grace).await })
    }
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

/// Where a script's calls are paged from: the session store's call log in
/// process, `ListExecutionCalls` over a connection.
pub trait ExecutionCalls: Send + Sync {
    fn page(
        &self,
        request: CallsRequest,
    ) -> BoxFuture<'static, Result<bruh_core::call_log::CallPage>>;
}

/// The call log of a session store this process reads itself.
pub struct StoreCalls(pub Arc<dyn bruh_core::session_store::SessionStore>);

impl ExecutionCalls for StoreCalls {
    fn page(
        &self,
        request: CallsRequest,
    ) -> BoxFuture<'static, Result<bruh_core::call_log::CallPage>> {
        let store = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let journal = request
                    .journal
                    .ok_or_else(|| anyhow::anyhow!("this conversation keeps no journal"))?;
                let log = store
                    .call_log(&journal)
                    .ok_or_else(|| anyhow::anyhow!("this session's store keeps no call log"))?;
                let page = log
                    .page(&request.call_id, None, request.offset, request.limit)?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "the call log has no calls of this script: it ran before calls were logged, or its log is gone"
                        )
                    })?;
                anyhow::ensure!(
                    page.recorded + page.unrecorded == request.expected_total as u64,
                    "the call log holds another execution with this call id, or not all of this script's calls"
                );
                Ok(page)
            })
            .await?
        })
    }
}

/// An agents table handle, as `Options` carries it.
pub type Agents = Arc<dyn AgentTable>;

/// Secret manager control: vault status, pending approval/unlock prompts,
/// and active target-scoped leases.
pub trait SecretControl: Send + Sync {
    fn state(&self) -> bruh_secrets::SecretState;
    fn subscribe(&self) -> watch::Receiver<u64>;
    fn resolve(
        &self,
        request_id: &str,
        decision: bruh_secrets::ApprovalDecision,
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
    pub items: Vec<bruh_core::Item>,
    pub human_turns: usize,
    pub settings: bruh_core::action::Settings,
    pub cwd: std::path::PathBuf,
    pub context_files: Vec<std::path::PathBuf>,
    pub cost: bruh_core::item::Cost,
    pub context_measured: bool,
    pub running_turn: Option<u64>,
    pub phase: bruh_core::state::Phase,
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
    pub items: tokio::sync::oneshot::Receiver<Vec<bruh_core::Item>>,
}

/// The source of the notices a connection adapter emits about its own calls:
/// a request the host refused or never received. The terminal shows them
/// where the human looks, not only among diagnostics.
pub const CONNECTION: &str = "connection";

/// Where an attached terminal's connection to its conversation's host stands.
/// In process there is no connection and nothing to show.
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

/// Where a live fork's source snapshot comes from, asked when the human forks.
pub type Snapshots = Arc<dyn Fn() -> Option<bruh_core::snapshot::SnapshotHandle> + Send + Sync>;

/// What the terminal needs of a conversation to start showing it: its history
/// and settings as they are now, and the handles above.
pub struct Start {
    pub items: Vec<bruh_core::Item>,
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
    pub cost: bruh_core::item::Cost,
    /// The current context has a main-request measurement.
    pub context_measured: bool,
    pub inbox: Arc<dyn Queue>,
    pub commands: Arc<dyn CommandSource>,
    pub tasks: Arc<dyn TaskView>,
    /// Background task transitions, for the whole session.
    pub task_news: bruh_core::event::EventRx,
    /// Committed snapshots of the selected session's root, for live forks:
    /// an in-process agent's, or (RFC 0037) an embedded host's for the
    /// conversation the terminal shows now.
    pub snapshots: Option<Snapshots>,
    /// Replacement remote snapshots; local roots keep their event-only path.
    pub recoveries: Option<mpsc::UnboundedReceiver<Recovery>>,
    /// The connection to the conversation's host; `None` in process.
    pub connection: Option<Arc<dyn Connection>>,
    /// The daemon's socket the connection goes through; `None` in process.
    pub daemon: Option<std::path::PathBuf>,
    /// History before `items`, still being loaded.
    pub earlier: Option<Earlier>,
}

impl Start {
    /// An in-process agent, wired to report to the terminal.
    pub fn local(
        agent: &mut bruh_core::Agent,
        sessions: Option<Arc<dyn bruh_core::session_store::SessionStore>>,
        providers: bruh_core::provider::Providers,
    ) -> Self {
        agent.set_session_store(sessions);
        agent.set_providers(providers);
        let (task_tx, task_news) = bruh_core::event::channel();
        agent.report_tasks_to(task_tx);
        Start {
            items: agent.items().to_vec(),
            human_turns: agent.human_turns(),
            provider: agent.provider_id(),
            model: agent.model().to_string(),
            effort: agent.effort().map(str::to_owned),
            cwd: agent.cwd().to_path_buf(),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(std::path::PathBuf::from),
            session_path: agent.session_path().map(Path::to_path_buf),
            context_files: agent.context_files().to_vec(),
            cost: agent.cost(),
            context_measured: agent.last_input_tokens().is_some(),
            inbox: Arc::new(agent.inbox()),
            commands: Arc::new(agent.commands()),
            tasks: Arc::new(agent.tasks().clone()),
            task_news,
            snapshots: Some({
                let snapshots = agent.snapshots();
                Arc::new(move || Some(snapshots.clone())) as Snapshots
            }),
            recoveries: None,
            connection: None,
            daemon: None,
            earlier: None,
        }
    }
}
