//! Durable execution ([RFC 0035](../../../docs/rfcs/0035-durable-execution.md)).
//!
//! An agent's execution state is a fold over its journal. The facts here are
//! written ahead of the effects they authorise, so after any exit the fold says
//! which turn was running, which calls may have run and which provably did not.
//! [`Durable::fold`] is the only interpretation of them; everything that resumes
//! work reads its answer and nothing else.
//!
//! The state machine and its properties are model checked in
//! `docs/rfcs/0035-durable-execution/DurableExecution.tla`.

use crate::session::SessionRecord;
use crate::tool::Effect;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Resumes of one turn without progress before it is failed instead.
pub const MAX_ATTEMPTS: u32 = 3;

/// How a turn ended. Every outcome is terminal: only new input starts work again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// The model answered and nothing more was queued.
    Done,
    /// A human (or the agent's owner) stopped the turn.
    Stopped,
    /// The turn failed, or kept failing to resume.
    Failed {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
    },
}

/// A durable execution fact. Never provider-facing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "fact", rename_all = "snake_case")]
pub enum Fact {
    /// Work began: committed in the same batch as the input (or control work)
    /// that starts a turn.
    TurnStarted,
    /// These calls are about to run. Written before any of them does, so a
    /// call without this fact provably never ran.
    CallsStarted { ids: Vec<String> },
    /// The turn is over. Committed in the same batch as its last records.
    TurnEnded(Outcome),
    /// From this batch on the agent's calls run on `computer` (`local` after
    /// a detach). Committed with the first batch after the agent's execution
    /// target changed, so every call the model issues afterwards is journaled
    /// after it. A call started in the same parallel group as the call that
    /// attached may precede it: the spool rule of [`Recover::of`] covers that.
    /// A replay puts the agent back there, not connected.
    Attached { computer: String },
    /// An executor took over a turn that was cut off.
    Resumed { attempt: u32 },
    /// The executor handed the running turn over in a graceful shutdown (a
    /// daemon restart, a terminal sending its work to the background): the
    /// next resume is a hand-off, not a crash attempt.
    Suspended,
    /// Durable inbox entries accepted into history, by id. Committed in the
    /// batch that accepts them, so an entry is accepted once however often it
    /// is delivered.
    InputAccepted { ids: Vec<String> },
    /// This agent accepted a request from agent `from` and owes it a reply.
    RequestAccepted { from: String, id: String },
    /// Exact terminal reply committed before it is offered to a waiter or inbox.
    ReplyPrepared(TerminalReply),
    /// A requester durably committed the result of a provisional take.
    ReplyTaken { key: String },
    /// The reply to request `id` was durably acknowledged.
    Replied { id: String },
    /// A history copy relinquishes the source's outstanding replies. It
    /// preserves their facts as history, but does not claim delivery.
    CopiedHistory,
    /// A turn that would have answered request `id` ended waiting on the
    /// background task `task` (its `future_id`): the request is answered by
    /// a later turn, once that task is no longer outstanding. Written after
    /// that turn ended; cleared by `Replied`.
    RequestHeld { id: String, task: String },
    /// A background task was handed a receipt. Committed in the same batch as
    /// the result that names it, so a journaled receipt always has its task.
    TaskStarted(StartedTask),
    /// The completion notices of these tasks were accepted into history.
    TaskNotified { ids: Vec<String> },
    /// Nothing more can be asked of these tasks: collected, cancelled, or
    /// reported lost. Their spools may go once this is journaled.
    TaskSettled { ids: Vec<String> },
}

/// The immutable reply to one request. The key identifies this delivery, not
/// the display number (which older executors could reuse).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalReply {
    pub key: String,
    pub id: String,
    pub requester: String,
    pub requester_journal: std::path::PathBuf,
    pub outcome: Result<String, String>,
}

/// A background task as its journal records it: enough for a later executor
/// of the same session to take it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedTask {
    /// Its `future_id`, as the model holds it.
    pub id: String,
    pub tool: String,
    /// What the model asked for, verbatim.
    pub args: String,
    /// The agent's tool call that started it; none for work a script started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    /// The journal that wrote this fact. A fork copies its source's history,
    /// and with it these facts: they are not the fork's tasks.
    pub journal: String,
}

/// A recorded background task that was not settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTask {
    pub task: StartedTask,
    /// Its completion notice was delivered before.
    pub notified: bool,
}

/// What the journal says about execution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Durable {
    /// A turn started and has not ended: some executor must drive it.
    pub working: bool,
    /// Resumes of the running turn since its last progress.
    pub attempts: u32,
    /// Calls of the running turn that may have started.
    pub started: BTreeSet<String>,
    /// Where the agent's calls run, as last journaled; `None` when the
    /// journal records none (a new journal, or one older than `Attached`): a
    /// replay then leaves the agent where it is, except that a continued turn
    /// runs on `local`, where it was issued.
    pub computer: Option<String>,
    /// Every durable input id ever accepted.
    pub accepted: BTreeSet<String>,
    /// The outcome of the last turn that ended.
    pub last: Option<Outcome>,
    /// Requests accepted and not yet replied to: id → requesting agent.
    pub owed: std::collections::BTreeMap<String, String>,
    /// Unacknowledged terminal payloads by request number.
    pub replies: std::collections::BTreeMap<String, TerminalReply>,
    /// Terminal outcomes durably taken by this requester.
    pub taken_replies: BTreeSet<String>,
    /// Owed requests held for a background task: id → the task's `future_id`.
    pub held: std::collections::BTreeMap<String, String>,
    /// Background tasks recorded and not settled, by `future_id`, oldest first.
    pub tasks: Vec<OpenTask>,
    /// Every recorded task, settled or not, by `future_id`.
    pub issued: std::collections::BTreeMap<String, StartedTask>,
}

impl Durable {
    /// Fold a journal. A journal written before these facts existed has none,
    /// so it folds to "not working": old sessions never resume by surprise.
    pub fn fold(records: &[SessionRecord]) -> Self {
        let mut state = Self::default();
        for record in records {
            state.apply(record);
        }
        state
    }

    pub fn apply(&mut self, record: &SessionRecord) {
        match record {
            SessionRecord::Durable(fact) => match fact {
                Fact::TurnStarted => {
                    self.working = true;
                    self.attempts = 0;
                    self.started.clear();
                }
                // Starting a call is progress only the first time: recovery
                // starts a cut-off call again, and a host that dies in it
                // every time must still run out of attempts.
                Fact::CallsStarted { ids } => {
                    if ids.iter().any(|id| !self.started.contains(id)) {
                        self.attempts = 0;
                    }
                    self.started.extend(ids.iter().cloned());
                }
                Fact::Attached { computer } => self.computer = Some(computer.clone()),
                Fact::TurnEnded(outcome) => {
                    self.working = false;
                    self.attempts = 0;
                    self.started.clear();
                    self.last = Some(outcome.clone());
                }
                Fact::Resumed { attempt } => self.attempts = *attempt,
                // Only crashes count toward the bound.
                Fact::Suspended => self.attempts = 0,
                Fact::InputAccepted { ids } => {
                    self.accepted.extend(ids.iter().cloned());
                }
                Fact::RequestAccepted { from, id } => {
                    self.owed.insert(id.clone(), from.clone());
                }
                Fact::ReplyPrepared(reply) => {
                    self.owed.insert(reply.id.clone(), reply.requester.clone());
                    self.held.remove(&reply.id);
                    self.replies
                        .entry(reply.id.clone())
                        .or_insert_with(|| reply.clone());
                }
                Fact::ReplyTaken { key } => {
                    self.taken_replies.insert(key.clone());
                }
                Fact::Replied { id } => {
                    self.replies.remove(id);
                    self.owed.remove(id);
                    self.held.remove(id);
                }
                Fact::CopiedHistory => {
                    self.replies.clear();
                    self.taken_replies.clear();
                    self.owed.clear();
                    self.held.clear();
                }
                Fact::RequestHeld { id, task } => {
                    if self.owed.contains_key(id) {
                        self.held.insert(id.clone(), task.clone());
                    }
                }
                Fact::TaskStarted(task) => {
                    self.issued.insert(task.id.clone(), task.clone());
                    if !self.tasks.iter().any(|open| open.task.id == task.id) {
                        self.tasks.push(OpenTask {
                            task: task.clone(),
                            notified: false,
                        });
                    }
                }
                Fact::TaskNotified { ids } => {
                    for open in &mut self.tasks {
                        if ids.contains(&open.task.id) {
                            open.notified = true;
                        }
                    }
                }
                Fact::TaskSettled { ids } => self.tasks.retain(|open| !ids.contains(&open.task.id)),
            },
            // Progress is what the model or a tool produced. Input, including
            // the note recovery itself queues, is not: a turn that crashes the
            // host on every attempt must still run out of attempts.
            SessionRecord::Item(item) if item.is_progress() => self.attempts = 0,
            SessionRecord::Compacted(_) => self.attempts = 0,
            _ => {}
        }
    }

    /// A history-only destination keeps the full supplied prefix but must
    /// not inherit requests that only the source agent can answer.
    pub fn copy_boundary(records: &[SessionRecord]) -> Option<SessionRecord> {
        (!Self::fold(records).owed.is_empty())
            .then_some(SessionRecord::Durable(Fact::CopiedHistory))
    }

    /// Whether a turn or a reply needs an executor: a turn to drive, or a
    /// reply still owed to a requester. Not the whole answer for a journal:
    /// a background task open in it needs one too, so callers deciding
    /// whether a journal needs an executor use [`Self::needs_work_at`].
    pub fn needs_work(&self) -> bool {
        self.working || !self.owed.is_empty()
    }

    /// Whether resuming the running turn once more is still allowed.
    pub fn may_resume(&self) -> bool {
        self.working && self.attempts < MAX_ATTEMPTS
    }
}

/// What recovery does with a call that has no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recover {
    /// Run it: it never started, or running it again is safe. A detached
    /// tool reattaches to its supervised process by call id.
    Run,
    /// Answer it as lost: it may have partly run, and it is not safe to repeat.
    Lost,
}

impl Recover {
    /// `effect` is the tool's on the agent's journaled target, restored
    /// first. `spooled`: the call's spool exists in this journal's `.calls`,
    /// the only proof that a detached call ran here, under a supervisor it
    /// can reattach to. Without it a started detached call may have run
    /// anywhere (a computer the agent was attached to then) and is lost.
    pub fn of(started: bool, effect: Effect, spooled: bool) -> Self {
        match (started, effect) {
            (false, _) => Self::Run,
            (true, Effect::ReadOnly | Effect::Idempotent) => Self::Run,
            (true, Effect::Detached) if spooled => Self::Run,
            (true, Effect::Detached | Effect::Effectful) => Self::Lost,
        }
    }
}

impl Durable {
    /// The open tasks the journal at `journal` recorded itself: never those a
    /// fork copied from its source.
    pub fn tasks_of(&self, journal: &std::path::Path) -> Vec<OpenTask> {
        let journal = journal.to_string_lossy();
        self.tasks
            .iter()
            .filter(|open| open.task.journal == journal)
            .cloned()
            .collect()
    }

    /// Every task the journal at `journal` recorded itself, settled or not.
    pub fn issued_by(&self, journal: &std::path::Path) -> Vec<StartedTask> {
        let journal = journal.to_string_lossy();
        self.issued
            .values()
            .filter(|task| task.journal == journal)
            .cloned()
            .collect()
    }

    /// [`Self::needs_work`] for the journal at `journal`, counting the
    /// background tasks it recorded, did not settle and has not delivered the
    /// completion notice of: a later executor has to take them back and
    /// deliver it. A notified task only waits for the model to collect it.
    /// Tasks a fork copied from its source do not count.
    pub fn needs_work_at(&self, journal: &std::path::Path) -> bool {
        self.needs_work() || self.owed_task_notices_at(journal).next().is_some()
    }

    pub(crate) fn owed_task_notices_at<'a>(
        &'a self,
        journal: &'a std::path::Path,
    ) -> impl Iterator<Item = &'a OpenTask> {
        let canonical = journal.canonicalize().ok();
        self.tasks.iter().filter(move |open| {
            !open.notified
                && (open.task.journal == journal.to_string_lossy()
                    || canonical
                        .as_ref()
                        .is_some_and(|path| open.task.journal == path.to_string_lossy()))
        })
    }
}

/// What a background task that could not survive a restart is said to be,
/// in its completion notice and its result.
pub const TASK_LOST: &str = "was lost in a restart of bruh: it ran inside bruh, so it was stopped and its result is gone. It may have partly run: check its effects before repeating it.";

/// The result of an in-process background task whose completion was reported
/// before a restart but whose result was not collected.
pub const TASK_NOT_KEPT: &str = "(this task finished before bruh restarted, as its completion notice said, but it ran inside bruh and its result was not kept.)";

/// The result recorded for a call recovery answered as lost.
pub const LOST: &str = "(interrupted: bruh restarted while this call was running. It may have partly run: check its effects before repeating it.)";

#[cfg(test)]
mod tests;
