//! Turn state. The only thing allowed to mutate history.
//!
//! Two things live here and nowhere else: the conversation, and what the
//! process is currently blocked on. They are together because they constrain
//! each other — the phase is what says whether history is safe to send.
//!
//! Nothing in here does IO. It does not know about sessions, events, or
//! providers; `Agent` wires those to it. That is what keeps the rules testable
//! and keeps history from being appended to behind the machine's back.

use std::fmt;
use std::sync::Arc;

use crate::item::{Cost, Item, MessageOrigin, Synthetic, Usage};
use crate::provider::ProviderId;
use crate::tool::Done;

/// What the process is blocked on.
///
/// Named for the thing we are waiting on rather than for what the model is
/// doing, because that is what determines what is safe. A state called
/// `Thinking` would also collide with reasoning items, which are a different
/// thing entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Blocked on the user. History is complete and well-formed.
    Idle,
    /// Blocked on the network. History is well-formed: a provider's items
    /// arrive as one batch at the end, so an abandoned request appends nothing.
    AwaitingProvider,
    /// Blocked on the machine. **History is malformed** — calls are recorded
    /// and their results are not. The only state that needs repair to leave.
    RunningTools,
    /// Complete history, but a stop policy is still evaluating the candidate.
    CheckingStop,
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Phase::Idle => "idle",
            Phase::AwaitingProvider => "awaiting provider",
            Phase::RunningTools => "running tools",
            Phase::CheckingStop => "checking stop",
        })
    }
}

/// A transition that was not legal from the current phase.
///
/// Returned rather than panicked because the common cause is not a bug: it is
/// a caller bypassing the inbox while a turn is running. Normal submitted input
/// queues for the next complete-history boundary instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub wanted: &'static str,
    pub phase: Phase,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot {} while {}", self.wanted, self.phase)
    }
}

impl std::error::Error for Rejected {}

/// A tool the model asked for and that has not been answered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCall {
    pub id: String,
    pub name: String,
    pub args: String,
}

/// Everything the agent knows about the run in progress.
///
/// Four things, and they are all here rather than spread across the agent and
/// whatever is drawing it:
///
/// - `phase` — what we are blocked on
/// - `items` — the conversation
/// - `cost`  — what it has taken
/// - `model` / `effort` — who we are talking to and how hard it should reason
///
/// A frontend keeps its own state for its own widgets. It does not keep a
/// second copy of any of this.
#[derive(Clone)]
pub struct State {
    /// Fallback routing identity when no durable session writer is attached.
    conversation_id: String,
    phase: Phase,
    // A proposed transition need not copy history unless it appends to it.
    items: Arc<Vec<Item>>,
    cost: Cost,
    model: String,
    context_model: Option<String>,
    effort: Option<String>,
    /// Whether something the model was given since it last spoke asked for
    /// an answer. Only a step that owes nothing may end in silence.
    owed: bool,
}

impl State {
    pub fn new(model: impl Into<String>) -> Self {
        State {
            conversation_id: uuid::Uuid::new_v4().to_string(),
            phase: Phase::Idle,
            items: Arc::default(),
            cost: Cost::default(),
            model: model.into(),
            context_model: None,
            effort: None,
            owed: false,
        }
    }

    pub(crate) fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    pub fn cost(&self) -> Cost {
        self.cost
    }

    pub fn last_input_tokens(&self) -> Option<u64> {
        (self.context_model.as_deref() == Some(self.model.as_str())).then_some(self.cost.context)
    }

    /// Carry accounting across a machine that is being replaced wholesale.
    ///
    /// `resumed` builds a new machine, and a new machine has spent nothing.
    /// That is right about history and wrong about cost, which belongs to the
    /// session rather than to the machine reading it.
    pub fn restore_cost(&mut self, cost: Cost) {
        self.cost = cost;
        self.context_model = (cost.steps > 0).then(|| self.model.clone());
    }

    /// Counters are not part of the invariant, so this is legal in any phase.
    /// Levels versus flows is `Cost`'s problem, not the machine's.
    pub fn record_usage(&mut self, usage: Usage) {
        self.cost.record(usage);
        self.context_model = Some(self.model.clone());
    }

    /// A replacement history has not been measured yet. Keep the last measured
    /// cost level for display, but do not trigger again from the superseded prompt.
    pub(crate) fn invalidate_context_measurement(&mut self) {
        self.context_model = None;
    }

    /// Account for an interceptor's provider call without presenting that
    /// separate prompt size as the conversation's current context.
    pub fn record_auxiliary_usage(&mut self, usage: Usage) {
        self.cost.record_auxiliary(usage);
    }

    /// Refuse anything that is not legal at rest.
    ///
    /// Public because switching provider is the agent's business — it holds the
    /// client — but whether it is legal right now is the machine's.
    pub fn require_idle(&self, wanted: &'static str) -> Result<(), Rejected> {
        self.require(Phase::Idle, wanted)
    }

    /// Change who we are talking to. `Idle` only.
    ///
    /// Mid-turn is not a preference: inside a tool loop, thinking blocks are
    /// required and immutable, so there is no legal way to hand the history to
    /// anyone else. A queue turns this rejection into "after this turn".
    pub fn switch_model(&mut self, model: impl Into<String>) -> Result<(), Rejected> {
        self.require(Phase::Idle, "switch model")?;
        self.model = model.into();
        // Effort support is per-model. Carrying a valid value to another model
        // is how a preference becomes a rejected request.
        self.effort = None;
        Ok(())
    }

    /// Change reasoning effort. `None` restores the model's default. Idle only:
    /// Anthropic invalidates its prompt cache when thinking configuration moves,
    /// and a tool loop is one indivisible assistant turn.
    pub fn set_effort(&mut self, effort: Option<String>) -> Result<(), Rejected> {
        self.require(Phase::Idle, "change effort")?;
        self.effort = effort;
        Ok(())
    }

    /// Rebuild from a session file, repairing whatever the last process left.
    ///
    /// A process killed during `RunningTools` leaves exactly the malformed
    /// shape this fixes, and it is on disk before anyone can ask. Resuming
    /// without this hands the provider a dangling call.
    pub fn resumed(model: impl Into<String>, items: Vec<Item>) -> (Self, Vec<Item>) {
        // The journal does not say which input asked for no answer, so only
        // a history the model had the last word in owes nothing.
        let owed = !items.is_empty()
            && !matches!(
                items.last(),
                Some(Item::Message {
                    role: crate::item::Role::Assistant,
                    ..
                })
            );
        let mut state = State {
            conversation_id: uuid::Uuid::new_v4().to_string(),
            phase: Phase::Idle,
            items: Arc::new(items),
            cost: Cost::default(),
            model: model.into(),
            context_model: None,
            effort: None,
            owed,
        };
        let repairs = state.repair();
        (state, repairs)
    }

    /// Rebuild from a journal whose turn was cut off, to continue it
    /// (RFC 0035). Nothing is repaired: unanswered calls stay open in
    /// `RunningTools` for recovery to answer or run again, and a history the
    /// model has not answered yet waits on the provider.
    pub(crate) fn recovered(model: impl Into<String>, items: Vec<Item>) -> Self {
        let (mut state, _) = Self::resumed(model, Vec::new());
        let owed = !items.is_empty()
            && !matches!(
                items.last(),
                Some(Item::Message {
                    role: crate::item::Role::Assistant,
                    ..
                })
            );
        state.items = Arc::new(items);
        state.owed = owed;
        state.phase = if !state.pending().is_empty() {
            Phase::RunningTools
        } else if owed {
            Phase::AwaitingProvider
        } else {
            Phase::Idle
        };
        state
    }

    /// Leave whatever is in flight unrecorded, for an agent suspended by a
    /// host shutdown (RFC 0035). History in memory may stay malformed; the
    /// journal is what the next executor recovers from.
    pub(crate) fn abandon(&mut self) {
        self.phase = Phase::Idle;
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Read-only on purpose. Appending is the machine's job.
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Replace complete history at rest or immediately before a provider call.
    pub fn replace_history(&mut self, items: Vec<Item>) -> Result<(), Rejected> {
        if self.phase == Phase::RunningTools {
            return Err(Rejected {
                wanted: "replace history",
                phase: self.phase,
            });
        }
        self.items = Arc::new(items);
        self.invalidate_context_measurement();
        Ok(())
    }

    /// A committed session control requested work without adding chat input.
    pub(crate) fn begin_work(&mut self) -> Result<(), Rejected> {
        self.require(Phase::Idle, "start controlled work")?;
        self.phase = Phase::AwaitingProvider;
        // Asked to continue, with nothing new to answer to.
        self.owed = true;
        Ok(())
    }

    /// `Idle` → `AwaitingProvider`. The user said something.
    pub fn begin_turn(&mut self, text: impl Into<String>) -> Result<usize, Rejected> {
        self.require(Phase::Idle, "start a turn")?;
        let at = self.items.len();
        Arc::make_mut(&mut self.items).push(Item::user(text));
        self.phase = Phase::AwaitingProvider;
        self.owed = true;
        Ok(at)
    }

    /// Append inbox input while history has no unanswered tool calls.
    ///
    /// At rest this starts a turn. After a tool batch it joins the completed
    /// results in the provider request already due. `RunningTools` is excluded:
    /// a user item there would split a call from its result.
    pub(crate) fn accept_input(&mut self, text: impl Into<String>) -> Result<usize, Rejected> {
        self.accept_input_from(text, None)
    }

    pub(crate) fn accept_input_from(
        &mut self,
        text: impl Into<String>,
        origin: Option<MessageOrigin>,
    ) -> Result<usize, Rejected> {
        let at = self.accept_unowed_input(text, origin)?;
        self.owed = true;
        Ok(at)
    }

    /// Input that asks for no answer: another agent's reply or note. It does
    /// not make the model owe one, nor does it clear what is already owed.
    pub(crate) fn accept_unowed_input(
        &mut self,
        text: impl Into<String>,
        origin: Option<MessageOrigin>,
    ) -> Result<usize, Rejected> {
        if self.phase == Phase::RunningTools {
            return Err(Rejected {
                wanted: "accept queued input",
                phase: self.phase,
            });
        }
        let at = self.items.len();
        Arc::make_mut(&mut self.items).push(Item::user_from(text, origin));
        self.phase = Phase::AwaitingProvider;
        Ok(at)
    }

    /// `AwaitingProvider` → `RunningTools` if the model asked for tools, else
    /// back to `Idle`.
    ///
    /// Returns where the new items start and what has to be run. The caller
    /// reads the appended items back out of [`items`](Self::items) to log and
    /// display them — they are not handed over, because the machine keeps the
    /// only copy.
    pub fn provider_returned(
        &mut self,
        items: Vec<Item>,
    ) -> Result<(usize, Vec<PendingCall>), Rejected> {
        self.require(Phase::AwaitingProvider, "accept a response")?;
        let at = self.items.len();
        if !items.is_empty() {
            Arc::make_mut(&mut self.items).extend(items);
        }
        let calls = self.pending();
        self.phase = if calls.is_empty() {
            Phase::Idle
        } else {
            Phase::RunningTools
        };
        self.owed = false;
        Ok((at, calls))
    }

    /// Whether something the model was given since it last spoke asked for an
    /// answer. Only a step that owes nothing may end in silence.
    pub(crate) fn answer_owed(&self) -> bool {
        self.owed
    }

    /// Waking plugin controls ask for model work even when accompanied only by
    /// informational replies or notes.
    pub(crate) fn mark_owed(&mut self) {
        self.owed = true;
    }

    /// `AwaitingProvider` → `Idle` with nothing appended: the model said
    /// nothing, and nothing it was given asked it to say anything.
    pub(crate) fn provider_silent(&mut self) -> Result<(), Rejected> {
        self.require(Phase::AwaitingProvider, "accept a silent response")?;
        if self.owed {
            return Err(Rejected {
                wanted: "accept a silent response to input that asked for an answer",
                phase: self.phase,
            });
        }
        self.phase = Phase::Idle;
        Ok(())
    }

    pub(crate) fn begin_stop_check(&mut self) -> Result<(), Rejected> {
        self.require_idle("check stopping")?;
        self.phase = Phase::CheckingStop;
        Ok(())
    }

    pub(crate) fn finish_stop_check(&mut self) -> Result<(), Rejected> {
        self.require(Phase::CheckingStop, "finish stop check")?;
        self.phase = Phase::Idle;
        Ok(())
    }

    /// Answer one call. When the last one is answered the model gets another
    /// turn, so we go back to waiting on it rather than to `Idle`.
    pub fn tool_finished(&mut self, id: impl Into<String>, out: Done) -> Result<usize, Rejected> {
        self.require(Phase::RunningTools, "record a tool result")?;
        let at = self.items.len();
        Arc::make_mut(&mut self.items).push(Item::ToolResult {
            id: id.into(),
            output: out.text.into(),
            output_kind: out.output_kind,
            metadata: out.metadata,
            is_error: out.is_error,
            presentation: out.presentation,
            synthetic: out.synthetic,
            elapsed: out.elapsed,
            images: out.images,
        });
        self.owed = true;
        if self.pending().is_empty() {
            self.phase = Phase::AwaitingProvider;
        }
        Ok(at)
    }

    /// Abandon whatever is in flight and return to `Idle`, well-formed.
    ///
    /// Returns the results it had to invent. Killing a tool and saying so beats
    /// dropping the call on the floor: the model can work around a failure it
    /// is told about, and cannot work around history the provider rejects.
    pub fn interrupt(&mut self, why: &str) -> Vec<Item> {
        let repairs = self.repair_with(why);
        self.phase = Phase::Idle;
        // Invented results are results the model has not seen yet.
        self.owed |= !repairs.is_empty();
        repairs
    }

    /// Every call in history that never got a result, oldest first.
    ///
    /// Paired in order, not by matching ids across the whole log: a result
    /// closes the earliest still-open call with that id. Matching globally
    /// means an id reused in a later turn looks answered by the earlier turn's
    /// result, and the machine reports sendable history with an open call in
    /// it. Providers do mint unique ids, but our own id rewriting is a hash,
    /// and a hash has collisions.
    pub fn pending(&self) -> Vec<PendingCall> {
        let mut open: Vec<PendingCall> = Vec::new();
        for item in self.items.iter() {
            match item {
                Item::ToolCall { id, name, args, .. } => open.push(PendingCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                }),
                Item::ToolResult { id, .. } => {
                    if let Some(at) = open.iter().position(|c| c.id == *id) {
                        open.remove(at);
                    }
                }
                _ => {}
            }
        }
        open
    }

    /// Whether history could be sent to a provider right now.
    ///
    /// The one invariant this whole module exists to hold. Assert it at the
    /// seam rather than trusting the transitions to be bug-free.
    pub fn is_well_formed(&self) -> bool {
        self.pending().is_empty()
    }

    fn repair(&mut self) -> Vec<Item> {
        self.repair_with("interrupted")
    }

    fn repair_with(&mut self, why: &str) -> Vec<Item> {
        let repairs: Vec<Item> = self
            .pending()
            .into_iter()
            .map(|c| Item::ToolResult {
                id: c.id,
                output: format!("({why})").into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: true,
                presentation: None,
                // The machine does not track which calls were dispatched, so it
                // cannot promise any of them left the disk alone.
                synthetic: Some(Synthetic::MayHaveRun),
                elapsed: None,
                images: Vec::new(),
            })
            .collect();
        if !repairs.is_empty() {
            Arc::make_mut(&mut self.items).extend(repairs.iter().cloned());
        }
        repairs
    }

    fn require(&self, phase: Phase, wanted: &'static str) -> Result<(), Rejected> {
        if self.phase == phase {
            Ok(())
        } else {
            Err(Rejected {
                wanted,
                phase: self.phase,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = "test-model";

    #[test]
    fn auxiliary_usage_does_not_replace_the_conversation_context_level() {
        let mut state = State::new(MODEL);
        state.record_usage(Usage {
            input: 218_000,
            ..Usage::default()
        });
        state.record_auxiliary_usage(Usage {
            input: 35_000,
            ..Usage::default()
        });

        assert_eq!(state.last_input_tokens(), Some(218_000));
        assert_eq!(state.cost().steps, 2);
    }

    fn call(id: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: "bash".into(),
            args: "{}".into(),
            opaque: None,
        }
    }

    #[test]
    fn a_turn_without_tools_goes_straight_back_to_idle() {
        let mut s = State::new(MODEL);
        assert_eq!(s.phase(), Phase::Idle);

        s.begin_turn("hi").unwrap();
        assert_eq!(s.phase(), Phase::AwaitingProvider);

        let (at, calls) = s.provider_returned(vec![Item::assistant("hello")]).unwrap();
        assert_eq!(at, 1);
        assert!(calls.is_empty());
        assert_eq!(s.phase(), Phase::Idle);
        assert!(s.is_well_formed());
    }

    #[test]
    fn a_tool_call_makes_history_unsendable_until_answered() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();

        let (_, calls) = s.provider_returned(vec![call("c1")]).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(s.phase(), Phase::RunningTools);
        // The whole point: this is the one window where history would be
        // rejected by a provider.
        assert!(!s.is_well_formed());

        s.tool_finished("c1", Done::ok("done")).unwrap();
        assert!(s.is_well_formed());
        // Answered, so the model gets another turn — not back to the user.
        assert_eq!(s.phase(), Phase::AwaitingProvider);
    }

    /// A tool that draws hands the image to the item, or the provider never
    /// sees it.
    #[test]
    fn a_drawn_result_keeps_its_image_on_the_item() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        s.provider_returned(vec![call("c1")]).unwrap();

        s.tool_finished(
            "c1",
            Done::ok("clicked").with_images(vec![crate::item::Image {
                media_type: "image/png".into(),
                data: "QUJD".into(),
            }]),
        )
        .unwrap();

        match s.items().last().unwrap() {
            Item::ToolResult { images, .. } => {
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].data, "QUJD");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_batch_of_calls_stays_running_until_the_last_one() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        let (_, calls) = s.provider_returned(vec![call("a"), call("b")]).unwrap();
        assert_eq!(calls.len(), 2);

        s.tool_finished("a", Done::ok("1")).unwrap();
        assert_eq!(s.phase(), Phase::RunningTools);
        assert_eq!(s.pending().len(), 1);

        s.tool_finished("b", Done::ok("2")).unwrap();
        assert_eq!(s.phase(), Phase::AwaitingProvider);
    }

    #[test]
    fn queued_input_can_join_a_completed_tool_result_but_not_an_open_call() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        s.provider_returned(vec![call("a")]).unwrap();

        let err = s.accept_input("too soon").unwrap_err();
        assert_eq!(err.phase, Phase::RunningTools);
        assert_eq!(s.len(), 2);

        s.tool_finished("a", Done::ok("done")).unwrap();
        s.accept_input("new direction").unwrap();

        assert_eq!(s.phase(), Phase::AwaitingProvider);
        assert!(matches!(
            &s.items()[2],
            Item::ToolResult { id, output, .. } if id == "a" && output == "done"
        ));
        assert_eq!(s.items()[3], Item::user("new direction"));
        assert!(s.is_well_formed());
    }

    #[test]
    fn settlement_retains_typed_body_and_computer_metadata() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        s.provider_returned(vec![call("a")]).unwrap();
        let mut done = Done::json(serde_json::json!({"answer": 42}));
        done.metadata.computer = Some("devbox".into());
        let expected = done.clone();
        let at = s.tool_finished("a", done).unwrap();
        let Item::ToolResult {
            output,
            output_kind,
            metadata,
            ..
        } = &s.items()[at]
        else {
            unreachable!();
        };
        assert_eq!(output.as_str(), expected.text);
        assert_eq!(*output_kind, expected.output_kind);
        assert_eq!(metadata, &expected.metadata);
    }

    #[test]
    fn interrupting_a_tool_run_leaves_history_sendable() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        s.provider_returned(vec![call("a"), call("b")]).unwrap();
        s.tool_finished("a", Done::ok("1")).unwrap();

        let repairs = s.interrupt("interrupted");

        assert_eq!(repairs.len(), 1, "only the unanswered call needs a result");
        assert_eq!(s.phase(), Phase::Idle);
        assert!(s.is_well_formed());
        match &repairs[0] {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } => {
                assert_eq!(id, "b");
                assert!(output.contains("interrupted"), "{output}");
                // The model has to be able to tell this apart from success.
                assert!(is_error);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn only_input_that_asked_for_nothing_may_be_answered_with_silence() {
        let mut s = State::new(MODEL);
        assert!(
            s.provider_silent().is_err(),
            "a response still needs an active request"
        );
        s.begin_turn("delegate").unwrap();
        assert!(s.answer_owed());
        assert!(s.provider_silent().is_err(), "the human asked");
        s.provider_returned(vec![Item::assistant("waiting")])
            .unwrap();
        assert!(!s.answer_owed());

        s.accept_unowed_input("[reply from a]", Some(MessageOrigin::Agent))
            .unwrap();
        s.provider_silent().unwrap();
        assert_eq!(s.phase(), Phase::Idle);
        assert_eq!(s.len(), 3, "silence appends nothing");

        // A waking control alongside a reply still asks for an answer.
        s.accept_unowed_input("[reply from b]", Some(MessageOrigin::Agent))
            .unwrap();
        s.mark_owed();
        assert!(s.provider_silent().is_err());
        s.provider_returned(vec![Item::assistant("handled")])
            .unwrap();

        // A reply does not excuse a request beside it, or results after it.
        s.accept_unowed_input("[reply from c]", Some(MessageOrigin::Agent))
            .unwrap();
        s.accept_input_from("[request #1 from root]", Some(MessageOrigin::Agent))
            .unwrap();
        assert!(s.provider_silent().is_err());
        s.provider_returned(vec![call("c1")]).unwrap();
        s.tool_finished("c1", Done::ok("done")).unwrap();
        assert!(s.answer_owed());
        assert!(s.provider_silent().is_err());
    }

    #[test]
    fn a_resumed_history_owes_an_answer_unless_the_model_spoke_last() {
        let answered = vec![Item::user("hi"), Item::assistant("hello")];
        assert!(!State::resumed(MODEL, answered).0.answer_owed());
        let waiting = vec![
            Item::user("hi"),
            Item::assistant("hello"),
            Item::user_from("[reply from a]", Some(MessageOrigin::Agent)),
        ];
        assert!(State::resumed(MODEL, waiting).0.answer_owed());
        let (cut, repairs) = State::resumed(MODEL, vec![Item::user("go"), call("c1")]);
        assert!(!repairs.is_empty());
        assert!(cut.answer_owed());
    }

    #[test]
    fn interrupting_while_idle_changes_nothing() {
        let mut s = State::new(MODEL);
        s.begin_turn("hi").unwrap();
        s.provider_returned(vec![Item::assistant("hello")]).unwrap();

        let before = s.len();
        assert!(s.interrupt("interrupted").is_empty());
        assert_eq!(s.len(), before, "invented a result with nothing to answer");
    }

    #[test]
    fn interrupting_a_request_appends_nothing() {
        // A provider's items land as one batch, so an abandoned request has
        // written nothing to repair.
        let mut s = State::new(MODEL);
        s.begin_turn("hi").unwrap();
        assert_eq!(s.phase(), Phase::AwaitingProvider);

        assert!(s.interrupt("interrupted").is_empty());
        assert_eq!(s.phase(), Phase::Idle);
        assert!(s.is_well_formed());
    }

    #[test]
    fn resuming_repairs_what_a_killed_process_left() {
        // Exactly the shape a SIGKILL during a tool run leaves on disk.
        let (s, repairs) = State::resumed(MODEL, vec![Item::user("go"), call("c1")]);

        assert_eq!(repairs.len(), 1);
        assert_eq!(s.phase(), Phase::Idle);
        assert!(
            s.is_well_formed(),
            "resumed a session that no provider accepts"
        );
    }

    #[test]
    fn resuming_a_clean_session_repairs_nothing() {
        let (s, repairs) = State::resumed(MODEL, vec![Item::user("hi"), Item::assistant("hello")]);
        assert!(repairs.is_empty());
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn a_second_turn_cannot_start_while_one_is_running() {
        let mut s = State::new(MODEL);
        s.begin_turn("first").unwrap();

        // The user typing mid-turn. Not a bug — a queue, later.
        let err = s.begin_turn("second").unwrap_err();
        assert_eq!(err.phase, Phase::AwaitingProvider);
        assert!(err.to_string().contains("awaiting provider"), "{err}");
        assert_eq!(s.len(), 1, "the rejected message was appended anyway");
    }

    #[test]
    fn a_response_is_refused_unless_one_was_asked_for() {
        let mut s = State::new(MODEL);
        assert!(
            s.provider_returned(vec![Item::assistant("unprompted")])
                .is_err()
        );
        assert!(s.is_empty());
    }

    #[test]
    fn a_tool_result_is_refused_when_no_tool_is_running() {
        let mut s = State::new(MODEL);
        s.begin_turn("hi").unwrap();
        assert!(s.tool_finished("c1", Done::ok("out")).is_err());
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn an_id_reused_in_a_later_turn_is_still_an_open_call() {
        // The bug this replaced: matching ids across the whole log let the
        // first turn's result answer the second turn's call, so the machine
        // called malformed history sendable.
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        s.provider_returned(vec![call("c")]).unwrap();
        s.tool_finished("c", Done::ok("first")).unwrap();

        let (_, calls) = s.provider_returned(vec![call("c")]).unwrap();

        assert_eq!(calls.len(), 1, "the reused id was treated as answered");
        assert_eq!(s.phase(), Phase::RunningTools);
        assert!(!s.is_well_formed());
    }

    #[test]
    fn an_unmatched_result_does_not_answer_a_different_call() {
        let mut s = State::new(MODEL);
        s.begin_turn("go").unwrap();
        s.provider_returned(vec![call("a")]).unwrap();

        s.tool_finished("wrong-id", Done::ok("out")).unwrap();

        assert_eq!(
            s.pending().len(),
            1,
            "call `a` was answered by the wrong id"
        );
        assert_eq!(s.phase(), Phase::RunningTools);
    }
}

/// Everything a status bar is allowed to know.
///
/// The current levels and the session token counters requested by the frontend.
/// The counters are copied from `Cost`, which remains the one place that decides
/// how per-request measurements accumulate.
///
/// A snapshot rather than a borrow, because during a turn the agent is borrowed
/// by the run and nobody can ask it anything. A frontend keeps one of these and
/// updates it from events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub phase: Phase,
    /// Committed plugin presentation, independent of transient machine phase.
    pub plugins: Vec<crate::plugin::PluginStatus>,
    pub provider: ProviderId,
    pub model: String,
    /// Selected reasoning effort, or `default` when the provider chooses.
    pub effort: String,
    /// Size of the last prompt sent. A level: assigned, never summed.
    pub context: u64,
    /// The model's window, when we know it. `None` renders a raw count rather
    /// than a fabricated percentage.
    pub window: Option<u64>,
    /// Whole-prompt input accumulated across the session.
    pub input: u64,
    /// Output accumulated across the session.
    pub output: u64,
}

impl Status {
    pub fn new(provider: ProviderId, model: impl Into<String>) -> Self {
        Status {
            phase: Phase::Idle,
            plugins: Vec::new(),
            provider,
            model: model.into(),
            effort: "default".into(),
            context: 0,
            window: None,
            input: 0,
            output: 0,
        }
    }

    /// Seed or refresh the session counters from the canonical accumulator.
    pub fn with_cost(mut self, cost: Cost) -> Self {
        self.set_cost(cost);
        self
    }

    pub fn set_cost(&mut self, cost: Cost) {
        self.context = cost.context;
        self.input = cost.input();
        self.output = cost.output;
    }

    /// How full the window is, when there is a window to be full of.
    pub fn fill(&self) -> Option<u64> {
        match self.window {
            Some(w) if w > 0 => Some(self.context * 100 / w),
            _ => None,
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn fill_needs_a_window_to_divide_by() {
        let mut s = Status::new(ProviderId::default_instance("openai-compat"), "gpt-5.6-sol");
        s.context = 62_000;

        assert_eq!(s.fill(), None, "invented a percentage with no window");
        s.window = Some(272_000);
        assert_eq!(s.fill(), Some(22));
    }

    #[test]
    fn a_zero_window_does_not_divide_by_zero() {
        let mut s = Status::new(ProviderId::default_instance("p"), "m");
        s.window = Some(0);
        assert_eq!(s.fill(), None);
    }

    #[test]
    fn status_counters_are_seeded_from_restored_cost() {
        let mut cost = Cost::default();
        cost.record(Usage {
            input: 53_000_000,
            output: 5_000_000,
            ..Usage::default()
        });

        let status = Status::new(ProviderId::default_instance("p"), "m").with_cost(cost);
        assert_eq!(status.input, 53_000_000);
        assert_eq!(status.output, 5_000_000);
        assert_eq!(status.context, 53_000_000);
    }
}

#[cfg(test)]
mod fill_tests {
    use super::*;

    #[test]
    fn the_denominator_comes_from_the_model_not_a_guess() {
        // Anthropic reports 1M for the 5 family, an OpenAI model 272k. The percentage is
        // meaningless unless it divides by the right one.
        let mut s = Status::new(
            ProviderId::default_instance("anthropic"),
            "claude-sonnet-4-6",
        );
        s.context = 250_000;
        s.window = Some(1_000_000);
        assert_eq!(s.fill(), Some(25));

        let mut s = Status::new(ProviderId::default_instance("openai-compat"), "gpt-5.6-sol");
        s.context = 250_000;
        s.window = Some(272_000);
        assert_eq!(s.fill(), Some(91), "used the wrong model's window");
    }

    #[test]
    fn a_window_we_could_not_fetch_shows_no_percentage() {
        let mut s = Status::new(ProviderId::default_instance("local"), "whatever");
        s.context = 62_000;
        assert_eq!(s.fill(), None);
    }
}
