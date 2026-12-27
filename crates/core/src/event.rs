//! What a running turn tells the outside world.
//!
//! The agent never prints. It emits these, and whoever drives it — a stdout
//! renderer, a ratatui frontend, an RPC bridge — decides what that looks like.
//! This is the single seam between the core and every interface.

use crate::item::{Item, ResultBody, Usage};
use crate::state::Phase;
use crate::task::State as TaskState;
use crate::tool::Done;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum Event {
    /// Runtime-only delivery state. Separate from durable Items and completed
    /// operations: queued, accepted and submitted never mean read/understood.
    Delivery(crate::delivery::Snapshot),
    /// A queued local command began executing at its safe boundary.
    ActionStarted(crate::action::PendingAction),
    /// Success, failure, or cancellation; never a conversation item.
    ActionFinished {
        action: crate::action::PendingAction,
        result: Result<crate::action::Outcome, String>,
        elapsed: Duration,
    },
    SettingsChanged(crate::action::Settings),
    /// An automatic metadata update saved by the still-owning session. Views
    /// guard identity, generation, and revision before replacing a title.
    SessionNameChanged {
        path: std::path::PathBuf,
        generation: u64,
        revision: u64,
        name: Option<String>,
    },
    /// Runtime/plugin status, never assistant output or model-facing history.
    Notice {
        source: String,
        message: String,
    },
    /// A stop hook's outcome was accepted. Never inferred from assistant prose;
    /// stale results and replay do not emit this notification.
    StopEvaluated {
        source: String,
        outcome: crate::stop::StopOutcome,
        message: String,
    },
    /// A transient request failed; core will retry after this cancellable wait.
    /// `attempt` counts retries, not the original request. Never journaled.
    Retry {
        attempt: u32,
        max_retries: u32,
        delay: Duration,
        error: String,
        /// This logical request owns live output. Auxiliary retries may share
        /// the event bus but must not reset another request's streaming draft.
        reset_output: bool,
    },
    /// Auxiliary work, not model output or a durable conversation item.
    Progress {
        purpose: String,
        completed: usize,
        total: usize,
    },
    /// Session-switch preparation or teardown progress (`None` clears the indicator).
    SessionSwitch(Option<crate::switching::SwitchProgress>),
    /// Assistant prose, streamed. Purely for live display: the same text
    /// arrives again, complete, as `Item`.
    TextDelta(String),
    /// Reasoning summary, streamed. Same caveat.
    ReasoningDelta(String),

    /// An item was appended to the conversation. This, not the deltas, is the
    /// authoritative record.
    Item(Item),

    /// A committed main response ended its tool exchange. This is a candidate,
    /// not turn completion. A verified silent step emits none: it does not
    /// unsay a final already given in the turn.
    FinalResponse {
        text: Option<String>,
    },

    ToolStart {
        id: String,
        name: String,
        args: String,
        /// How many calls were dispatched together with this one.
        ///
        /// A frontend cannot work this out for itself in time: the calls are
        /// announced one event at a time, and by the time it has seen them all
        /// the first is already drawn. Append-only scrollback cannot go back
        /// and number it.
        of: usize,
    },
    /// A call made by a running coordinator (`script`), as it starts and as
    /// it settles. Live display only: the execution's presentation and audit
    /// are the record. Only itemized calls are reported (see the audit's
    /// bounds), and none for an execution running in the background.
    NestedCall {
        /// The outer call's ID.
        id: String,
        /// Its position in the execution's trace.
        index: usize,
        name: String,
        args: String,
        state: NestedState,
    },
    ToolEnd {
        id: String,
        output: ResultBody,
        output_kind: crate::tool::OutputKind,
        metadata: Box<crate::tool::ResultMetadata>,
        /// Time until this result was ready, independent of display latency.
        elapsed: Option<Duration>,
        is_error: bool,
        presentation: Option<crate::tool::ToolPresentation>,
    },

    /// The machine moved. The only way a frontend can know: during a turn the
    /// agent is borrowed by the run, so nobody can ask it.
    Phase(Phase),
    /// One provider round trip finished.
    ///
    /// `elapsed` is ours, not the provider's, which is why it rides alongside
    /// `Usage` rather than inside it — that struct is what the provider
    /// measured and nothing else.
    Usage {
        usage: Usage,
        elapsed: Duration,
        ttft: Option<Duration>,
        /// Each reasoning item's thinking time, in item order; see
        /// [`crate::session::UsageSample::thinking`]. Empty without any.
        thinking: Vec<Option<Duration>>,
    },
    /// Interceptor-owned work. Adds spend, but does not replace the conversation
    /// context measurement or finish its streamed response.
    AuxiliaryUsage {
        usage: Usage,
        elapsed: Duration,
        ttft: Option<Duration>,
    },
    /// A background task changed state.
    ///
    /// The only thing in the system that moves without a turn driving it, so
    /// it is the only thing a frontend cannot learn by watching the loop. A
    /// consumer blocked on its own input has to be woken by this or it shows a
    /// stale count for as long as nothing else happens.
    Task {
        id: u64,
        tool: String,
        state: TaskState,
        /// Present on the transition that produced one, so a consumer never has
        /// to go back and ask.
        result: Option<Box<Done>>,
    },

    /// The pre-encode transform had to change something on the way to the
    /// provider — an unanswered call closed, an orphan dropped. Not an error:
    /// the request is fine. It is how a session says it was damaged.
    Repaired(String),
    /// The run finished: no tools, queued input, or accepted continuation remain.
    TurnEnd,
    Error(String),
}

pub type EventTx = mpsc::UnboundedSender<Event>;

/// Where a nested call is: see [`Event::NestedCall`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedState {
    Started,
    Finished {
        is_error: bool,
        elapsed: Option<Duration>,
    },
}
pub type EventRx = mpsc::UnboundedReceiver<Event>;

pub fn channel() -> (EventTx, EventRx) {
    mpsc::unbounded_channel()
}
