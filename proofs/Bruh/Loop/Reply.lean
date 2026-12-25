/-
# Bruh.Loop.Reply — which text answers a request

Models how a turn's answer text is chosen for the requests it consumed:
`docs/specs/agents.md` "Requests, notes and replies" ("the final assistant message of the turn
that consumes it is the answer"), `docs/specs/session-messaging.md` "Notes and explicit
requests".

What is modelled
* In one session, the fold the turn's watcher keeps (`TurnReply`, crates/agents/src/lib.rs:2881-2943,
  fed at lib.rs:3206-3209): a consumed request or descendant reply clears the candidate
  (lib.rs:2909-2916); `Event::FinalResponse { text }` replaces it (lib.rs:3208).
* Across sessions, `messaging::Ledger::final_text` (crates/core/src/messaging.rs:172): cleared
  when a request is accepted (messaging.rs:222-226), set by a response without tool calls
  (`commit_message_response`, crates/core/src/inbox.rs:504-518; crates/core/src/agent.rs:2035-2041),
  cleared by `Ledger::silent` (messaging.rs:248-250).
* The step in which the model says nothing and nothing was owed: core emits
  `Event::FinalResponse { text: None }` and calls `silent_message_response`
  (crates/core/src/agent.rs:1935-1941).

What the model hides
* Text is a number. A blank final is `Ev.blank`. Failure and stop outcomes (which carry the last
  assistant message instead) are not modelled.
-/

namespace Bruh.Loop.Reply

/-- What happens in a turn, as far as its answer text is concerned: the items and final-response
events the watcher folds (crates/agents/src/lib.rs:2892-2927, 3206-3209) and the silent step
(crates/core/src/agent.rs:1935-1941). -/
inductive Ev where
  /-- A request is accepted into the turn. -/
  | request
  /-- A descendant's reply is accepted into the turn (in-session only). -/
  | reply
  /-- A note, or any other input that asks for no answer, is accepted. -/
  | note
  /-- A response without tool calls whose final message is this text. -/
  | final (text : Nat)
  /-- A response without tool calls whose final message is blank. -/
  | blank
  /-- A response with tool calls: commentary, no final. -/
  | tools
  /-- The model says nothing and nothing was owed (a silent step). -/
  | silent
  deriving DecidableEq, Repr

/-- The code's fold: `TurnReply::record` / the `FinalResponse` arm (crates/agents/src/lib.rs:2892-2927,
3208) and `Ledger::accept` / `response` / `silent` (crates/core/src/messaging.rs:204-250). -/
def step (final : Option Nat) : Ev → Option Nat
  | .request => none
  | .reply => none
  | .note => final
  | .final t => some t
  | .blank => none
  | .tools => final
  | .silent => none

/-- What the requester receives when the turn ends normally: `TurnReply::reply`
(crates/agents/src/lib.rs:2934-2942), `Ledger::settle` (crates/core/src/messaging.rs:293-298).
`none` is the text `(no reply)`. -/
def answer (evs : List Ev) : Option Nat := evs.foldl step none

/-- The specs' reading (docs/specs/agents.md:107, docs/specs/session-messaging.md:12): the answer
is the final assistant message of the turn that consumed the request. Reading a request starts over; a later final (blank or not) replaces an earlier one;
accepting a note or a reply, running tools, and saying nothing do not unsay what was said. -/
def intendedStep (final : Option Nat) : Ev → Option Nat
  | .request => none
  | .final t => some t
  | .blank => none
  | _ => final

/-- Proof-side: the answer under the specs' reading. -/
def intended (evs : List Ev) : Option Nat := evs.foldl intendedStep none

/-- The code and the specs' reading agree on every turn without a silent step and without a
joined descendant reply. -/
theorem answer_is_final_without_silence (evs : List Ev)
    (h : ∀ e ∈ evs, e ≠ .silent ∧ e ≠ .reply) : answer evs = intended evs := by
  unfold answer intended
  generalize (none : Option Nat) = acc
  induction evs generalizing acc with
  | nil => rfl
  | cons e rest ih =>
    have he := h e (by simp)
    have hstep : step acc e = intendedStep acc e := by
      cases e <;> simp_all [step, intendedStep]
    simp only [List.foldl_cons, hstep]
    exact ih (fun e' he' => h e' (List.mem_cons_of_mem _ he')) _

/-- **Refuted: "the final assistant message of the turn that consumes a request is its
answer".** A request is consumed and answered with a final message; a note joins the same turn;
the model says nothing to it. The requester receives `(no reply)`. Reproduced against the code
(issue #108; the tests are on branch `audit/lean-loop` under `audit/lean/repro`). -/
theorem silent_step_erases_the_answer :
    answer [.request, .final 42, .note, .silent] = none ∧
      intended [.request, .final 42, .note, .silent] = some 42 := by
  decide

/-- The same with a descendant's reply joining instead of a note: the candidate is cleared when
the reply is accepted, and silence leaves it cleared. -/
theorem joined_reply_then_silence_erases_the_answer :
    answer [.request, .final 42, .reply, .silent] = none ∧
      intended [.request, .final 42, .reply, .silent] = some 42 := by
  decide

end Bruh.Loop.Reply
