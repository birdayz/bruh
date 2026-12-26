//! Awaiting an agent's answer instead of receiving it in the inbox.
//!
//! [`Agents::ask`] and [`Agents::create_with_task`] send a request exactly as
//! the `agents` tool does and hand back an [`Answer`]: a future for the final
//! message of the turn that consumes the request. The rules, which these doc
//! comments are the contract for (`docs/specs/agents.md`, "Awaiting an
//! answer"):
//!
//! - **One delivery.** A request is answered once, in one place: its
//!   unresolved [`Answer`] while one is held, otherwise the requester's inbox.
//! - **Failure rejects.** A stopped or failed turn, a deletion, a pause or the
//!   end of the session resolves the [`Answer`] to [`Unanswered`].
//! - **Ownership.** An [`Owned`] agent's current turn is stopped when the
//!   [`Owned`] is dropped, unless it was released.
//!
//! Awaiting holds no turn: whoever awaits is a script running as background
//! tool work, or native tool code, never a model turn.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crate::{Acks, Agents, Entry, Life, ROOT, deliver, inbox_of};

/// Why an awaited request has no answer: the text its inbox reply would have
/// carried — `lead was stopped`, `lead failed: …`, `lead was deleted`, `lead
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
pub(crate) struct Cell(Mutex<State>);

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

    /// Resolve the answer with this outcome. `false` when nothing holds it any
    /// more, and the outcome belongs in the requester's inbox.
    pub(crate) fn offer(&mut self, outcome: Result<&str, &str>) -> bool {
        self.cell.take().is_some_and(|cell| cell.offer(outcome))
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(cell) = self.cell.take() {
            let reason = format!("{} ended with its session before answering", self.agent);
            cell.offer(Err(&reason));
        }
    }
}

/// The answer to one request, still to come.
///
/// Await it for the final message of the turn that consumes the request —
/// `(no reply)` when that message is blank — exactly the text an inbox reply
/// would carry. It resolves to [`Unanswered`] when that turn fails or is
/// stopped, the agent (or one above it) is deleted or paused, or the session
/// ends, with what the inbox reply would have said.
///
/// **One delivery.** While this is held and unresolved, the answer resolves it
/// and is not queued to the requester's inbox. Dropping it unresolved lets it
/// go: an answer that arrives afterwards, or that arrived and was never taken,
/// enters the requester's inbox as an ordinary `[reply from NAME to #N]`, once, as if
/// nothing had awaited it. Arrival and dropping are serialized, so an answer
/// never reaches both places or neither. A resolved answer has been delivered;
/// nothing goes to the inbox after that.
///
/// Holding an `Answer` keeps no turn alive and no agent running: the agent
/// works on whatever it is; this only decides where its answer goes.
///
/// **Acknowledged when durable.** The answering agent records the request
/// `Replied` only once the answer is somewhere a restart keeps it: taken by
/// native code that awaited it, or by a script that then returned, or put in
/// the requester's inbox. Until then a restart delivers it to the inbox again
/// (#110).
pub struct Answer {
    cell: Arc<Cell>,
    agents: Agents,
    generation: u64,
    agent: String,
    requester: String,
    request: u64,
    /// Where the answering agent learns that the answer is durable.
    acks: Option<Arc<Acks>>,
    /// A script's handoff acknowledges it when the script ends, not on taking.
    deferred: bool,
}

impl Answer {
    pub(crate) fn new(
        cell: Arc<Cell>,
        agents: Agents,
        generation: u64,
        agent: &str,
        requester: &str,
        request: u64,
        acks: Option<Arc<Acks>>,
    ) -> Self {
        Answer {
            cell,
            agents,
            generation,
            agent: agent.to_string(),
            requester: requester.to_string(),
            request,
            acks,
            deferred: false,
        }
    }

    /// Leave the acknowledgement to the returned settle: for a script, which
    /// holds the answer only in memory until it returns.
    pub(crate) fn settle(&mut self) -> Settle {
        self.deferred = true;
        Settle {
            agents: self.agents.clone(),
            generation: self.generation,
            agent: self.agent.clone(),
            requester: self.requester.clone(),
            request: self.request,
            acks: self.acks.clone(),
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
            State::Ready(outcome) => {
                drop(state);
                if !self.deferred
                    && let Some(acks) = &self.acks
                {
                    acks.push(self.request);
                }
                Poll::Ready(outcome.map_err(Unanswered))
            }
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
        if let State::Ready(outcome) = state {
            let text = match &outcome {
                Ok(text) | Err(text) => text,
            };
            self.agents.late_reply(
                self.generation,
                &self.requester,
                &self.agent,
                self.request,
                text,
                self.acks.as_deref(),
            );
        }
    }
}

/// What becomes of an awaited answer a script took: kept when the script
/// returns, sent to the requester's inbox when it fails, hits its wall time
/// or is cancelled, so it is never lost with the script (#112). Either way
/// the answering agent then records it `Replied`.
pub(crate) struct Settle {
    agents: Agents,
    generation: u64,
    agent: String,
    requester: String,
    request: u64,
    acks: Option<Arc<Acks>>,
}

impl bruh_core::execution::Settle for Settle {
    fn kept(self: Box<Self>) {
        if let Some(acks) = &self.acks {
            acks.push(self.request);
        }
    }

    fn lost(self: Box<Self>, value: Result<serde_json::Value, String>) {
        let text = match value {
            Ok(serde_json::Value::String(text)) | Err(text) => text,
            Ok(other) => other.to_string(),
        };
        self.agents.late_reply(
            self.generation,
            &self.requester,
            &self.agent,
            self.request,
            &text,
            self.acks.as_deref(),
        );
    }
}

/// One incarnation of an agent, held for whoever created it.
///
/// Dropping it stops that agent's current turn, as `agents stop` would; the
/// requests that turn holds are answered as stopped (an awaited one rejects,
/// the rest reach their requesters' inboxes). Input already queued for a turn
/// that has not started yet is stopped with it. An idle agent with nothing
/// queued is left alone, and a later agent that took the same name is never
/// touched. [`Owned::release`] lets the agent go instead. It is never deleted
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
    /// An answer that arrived for an [`Answer`] dropped before taking it, or
    /// that a script took and then failed with: to the requester's inbox,
    /// after which the answering agent records it `Replied`.
    fn late_reply(
        &self,
        generation: u64,
        requester: &str,
        agent: &str,
        request: u64,
        text: &str,
        acks: Option<&Acks>,
    ) {
        let table = self.shared.table.lock().unwrap();
        if table.generation != generation {
            return;
        }
        if let Some(inbox) = inbox_of(&table, requester) {
            deliver(
                &inbox,
                format!("{}\n{text}", crate::reply_header(agent, &[request])),
                (requester == ROOT).then_some(table.root_generation),
                true,
                None,
            );
            if let Some(acks) = acks {
                acks.push(request);
            }
        }
    }
}
