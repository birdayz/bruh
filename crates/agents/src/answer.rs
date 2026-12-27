//! Awaiting an agent's answer instead of receiving it in the inbox.
//!
//! [`Agents::ask`] and [`Agents::create_with_task`] send a request exactly as
//! the `agents` tool does and hand back an [`Answer`]: a future for the same
//! outcome an inbox reply would carry. The rules, which these doc
//! comments are the contract for (`docs/specs/agents.md`, "Awaiting an
//! answer"):
//!
//! - **One final delivery.** A request resolves its held [`Answer`] or goes to
//!   the requester's inbox. A script's take is provisional until the whole
//!   execution succeeds; failure, timeout or cancellation routes the answer
//!   to the same live inbox. Retirement of a recovery-owned waiter is local
//!   only: the durable request or reply remains for reopening.
//! - **Failure rejects.** A failed turn or a Stop covering the request,
//!   a deletion, a pause or session end resolves the [`Answer`] to [`Unanswered`].
//! - **Ownership.** Dropping an armed [`Owned`] stops that agent's current
//!   turn or settles its idle held replies as stopped.
//!
//! Awaiting holds no turn: whoever awaits is a script running as background
//! tool work, or native tool code, never a model turn.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use bruh_core::plugin::PluginInput;

use crate::{Agents, Entry, Life, ROOT, check_life, deliver, inbox_of};

/// Why an awaited request has no answer: the text its inbox reply would have
/// carried — except for a local-only retirement of a recovery-owned waiter.
/// Ordinary reasons include `lead was stopped`, `lead failed: …`, `lead was deleted`, `lead
/// paused after …` — including the turn's last message, if it said anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unanswered(pub String);

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unanswered {}

/// Where one awaited request's outcome is decided: shared by the [`Answer`]
/// and the request it answers.
#[derive(Default)]
pub(crate) struct Cell(Mutex<State>, Mutex<Option<String>>, AtomicBool);

#[derive(Default)]
enum State {
    /// Nothing yet; wake this when something comes.
    #[default]
    Waiting,
    WaitingOn(Waker),
    Ready(Result<String, String>),
    /// Taken by the holder, or let go to the inbox. Nothing more comes here.
    Closed,
}

impl Cell {
    /// Resolve the answer. `false` when its holder let it go, and the outcome
    /// belongs in the requester's inbox instead.
    fn offer(&self, outcome: Result<&str, &str>) -> bool {
        let mut state = self.0.lock().unwrap();
        let waker = match std::mem::replace(&mut *state, State::Closed) {
            State::Waiting => None,
            State::WaitingOn(waker) => Some(waker),
            other => {
                *state = other;
                return false;
            }
        };
        *state = State::Ready(outcome.map(str::to_owned).map_err(str::to_owned));
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }
}

/// The request's end of an awaited answer, kept with the request. Dropped
/// without having answered — the session ended, or the table shut down — it
/// rejects the answer, so nothing awaits forever.
pub(crate) struct Waiter {
    cell: Option<Arc<Cell>>,
    agent: String,
}

impl Waiter {
    pub(crate) fn new(cell: Arc<Cell>, agent: &str) -> Self {
        Waiter {
            cell: Some(cell),
            agent: agent.to_string(),
        }
    }

    /// At retirement release a local waiter without routing a replacement
    /// outcome to the inbox: the durable input or rejection is still owed.
    pub(crate) fn park_for_reopen(&self) {
        if let Some(cell) = &self.cell { cell.2.store(true, Ordering::Release); }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.cell.as_ref().is_some_and(|cell| !matches!(*cell.0.lock().unwrap(), State::Closed))
    }

    /// Resolve the answer with this outcome. `false` when nothing holds it any
    /// more, and the outcome belongs in the requester's inbox.
    pub(crate) fn offer(&mut self, outcome: Result<&str, &str>) -> bool {
        self.offer_prepared(outcome, None)
    }

    pub(crate) fn offer_prepared(
        &mut self,
        outcome: Result<&str, &str>,
        key: Option<String>,
    ) -> bool {
        self.cell.take().is_some_and(|cell| {
            *cell.1.lock().unwrap() = key;
            cell.offer(outcome)
        })
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(cell) = self.cell.take() {
            let reason = if cell.2.load(Ordering::Acquire) {
                format!("{} left the durable request for recovery on reopen", self.agent)
            } else {
                format!("{} ended with its session before answering", self.agent)
            };
            cell.offer(Err(&reason));
        }
    }
}

/// The answer to one request, still to come.
///
/// Await it for the text an inbox reply would carry, including any held-turn
/// fallback (see the agents spec). Failure, a Stop covering this request,
/// deletion or pause of the agent or an ancestor, or session end resolves to
/// [`Unanswered`] with the same reason an inbox reply would carry. An unread
/// request queued after the Stop cutoff stays pending for the next turn.
///
/// **One delivery.** While this is held and unresolved, the answer resolves it
/// and is not queued to the requester's inbox. Dropping it unresolved lets it
/// go: an answer that arrives afterwards, or that arrived and was never taken,
/// enters the requester's inbox as an ordinary `[reply from NAME to #N]`, once, as if
/// nothing had awaited it. Arrival and dropping are serialized, so an answer
/// goes to one destination in this process. A native take does not consume
/// a durable staged reply. Failure, timeout or cancellation before the
/// operation manager accepts a successful result routes the answer to the
/// live inbox. After manager acceptance, a missing journal commit leaves
/// the staged reply for recovery.
///
/// A waiter left for durable recovery stays pending while its executor lives.
/// On retirement it may reject locally, without any inbox fallback.
///
/// Holding an `Answer` keeps no turn alive and no agent running: the agent
/// works on whatever it is; this only decides where its answer goes.
pub struct Answer {
    cell: Arc<Cell>,
    agents: Agents,
    generation: u64,
    agent: String,
    requester: String,
    requester_life: Option<Life>,
    request: u64,
}

impl Answer {
    pub(crate) fn new(
        cell: Arc<Cell>,
        agents: Agents,
        generation: u64,
        agent: &str,
        requester: &str,
        requester_life: Option<Life>,
        request: u64,
    ) -> Self {
        Answer {
            cell,
            agents,
            generation,
            agent: agent.to_string(),
            requester: requester.to_string(),
            requester_life,
            request,
        }
    }

    /// Where an answer taken by a script goes if that script cannot return it.
    pub(crate) fn settle(&self) -> Settle {
        Settle {
            cell: self.cell.clone(),
            agents: self.agents.clone(),
            generation: self.generation,
            agent: self.agent.clone(),
            requester: self.requester.clone(),
            requester_life: self.requester_life,
            request: self.request,
        }
    }

    /// The agent that answers.
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// The request's number, as its `[request #N from …]` header shows it.
    pub fn request(&self) -> u64 {
        self.request
    }
}

impl Future for Answer {
    type Output = Result<String, Unanswered>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.cell.0.lock().unwrap();
        match std::mem::replace(&mut *state, State::Closed) {
            State::Ready(outcome) => Poll::Ready(outcome.map_err(Unanswered)),
            State::Waiting | State::WaitingOn(_) => {
                *state = State::WaitingOn(cx.waker().clone());
                Poll::Pending
            }
            State::Closed => Poll::Ready(Err(Unanswered(format!(
                "the answer of {} was already taken",
                self.agent
            )))),
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        let state = std::mem::replace(&mut *self.cell.0.lock().unwrap(), State::Closed);
        // Arrived but never taken: it goes where it would have gone anyway.
        if let State::Ready(outcome) = state
            && !self.cell.2.load(Ordering::Acquire)
        {
            let text = match &outcome {
                Ok(text) | Err(text) => text,
            };
            let key = self.cell.1.lock().unwrap().clone();
            self.agents.late_reply(
                self.generation,
                &self.requester,
                self.requester_life,
                &self.agent,
                (self.request, key.as_deref()),
                text,
            );
        }
    }
}

/// Fallback delivery for the answer a failed script already took.
pub(crate) struct Settle {
    cell: Arc<Cell>,
    agents: Agents,
    generation: u64,
    agent: String,
    requester: String,
    requester_life: Option<Life>,
    request: u64,
}

impl bruh_core::execution::Settle for Settle {
    fn durable_reply_key(&self) -> Option<String> {
        self.cell.1.lock().unwrap().clone()
    }

    fn lost(self: Box<Self>, value: Result<serde_json::Value, String>) {
        if self.cell.2.load(Ordering::Acquire) { return; }
        let text = match value {
            Ok(serde_json::Value::String(text)) | Err(text) => text,
            Ok(other) => other.to_string(),
        };
        let key = self.cell.1.lock().unwrap().clone();
        self.agents.late_reply(
            self.generation,
            &self.requester,
            self.requester_life,
            &self.agent,
            (self.request, key.as_deref()),
            &text,
        );
    }
}

/// One incarnation of an agent, held for whoever created it.
///
/// Dropping it stops that agent's current turn, as `agents stop` would; the
/// requests that turn holds are answered as stopped (an awaited one rejects,
/// the rest reach their requesters' inboxes). Input already queued for a turn
/// that has not started yet is stopped with it. Idle held replies also settle
/// as stopped, without cancelling independent tasks. An idle agent with no
/// queued or held work is left alone; a replacement incarnation is never touched. [`Owned::release`] lets the agent go instead. It is never deleted
/// either way: deleting is its creator's decision.
pub struct Owned {
    agents: Agents,
    name: String,
    life: Life,
    armed: bool,
}

impl Owned {
    pub(crate) fn new(agents: Agents, name: &str, life: Life) -> Self {
        Owned {
            agents,
            name: name.to_string(),
            life,
            armed: true,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Let the agent go: it keeps working, and dropping this no longer stops it.
    pub fn release(mut self) {
        self.armed = false;
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.armed {
            self.agents.stop_incarnation(&self.name, self.life);
        }
    }
}

/// A script execution owns the agents it creates until it ends.
impl bruh_core::execution::Release for Owned {
    fn release(self: Box<Self>) {
        Owned::release(*self);
    }
}

/// An agent created with its first request, as [`Agents::create_with_task`]
/// returns it.
pub struct Started {
    pub agent: Entry,
    pub owned: Owned,
    pub answer: Answer,
}

impl Agents {
    /// Inbox fallback for an untaken or abandoned provisional answer.
    fn late_reply(
        &self,
        generation: u64,
        requester: &str,
        requester_life: Option<Life>,
        agent: &str,
        identity: (u64, Option<&str>),
        text: &str,
    ) {
        let (request, key) = identity;
        let table = self.shared.table.lock().unwrap();
        if table.generation != generation || check_life(&table, requester, requester_life).is_err()
        {
            return;
        }
        if let Some(inbox) = inbox_of(&table, requester) {
            if let Some(key) = key {
                let mut input = PluginInput::new(
                    format!("{}\n{text}", crate::reply_header(agent, &[request])),
                    Vec::new(),
                );
                input.origin = Some(bruh_core::item::MessageOrigin::Agent);
                input.answer_optional = true;
                let target = if requester == ROOT {
                    table.root_generation
                } else {
                    inbox.snapshot().generation
                };
                inbox.push_durable_reply(target, key, input);
                return;
            }
            deliver(
                &inbox,
                format!("{}\n{text}", crate::reply_header(agent, &[request])),
                (requester == ROOT).then_some(table.root_generation),
                true,
                None,
            );
        }
    }
}
