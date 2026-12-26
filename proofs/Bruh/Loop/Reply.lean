/-
# Bruh.Loop.Reply — which text answers a request

Models how a turn's answer text is chosen for the requests it consumed:
`docs/specs/agents.md` "Requests, notes and replies" ("the final assistant message of the turn
that consumes it is the answer"), `docs/specs/session-messaging.md` "Notes and explicit
requests".

What is modelled
* In one session, the fold the turn's watcher keeps (`TurnReply`, crates/agents/src/lib.rs:2939-3001,
  fed at lib.rs:3270-3273): a consumed request clears the candidate (lib.rs:2967-2970);
  `Event::FinalResponse { text }` replaces it (lib.rs:3272).
* Across sessions, `messaging::Ledger::final_text` (crates/core/src/messaging.rs:172): cleared
  when a request is accepted (messaging.rs:222-226), set by a response without tool calls
  (`commit_message_response`, crates/core/src/inbox.rs:510-524; crates/core/src/agent.rs:2158-2164).
* The step in which the model says nothing and nothing was owed (crates/core/src/agent.rs:2055-2061).

Since #108 the code is the specs' reading. Until then (at e905bffb) a joined descendant reply
cleared the in-session candidate whatever the turn had read (`TurnReply::record`), and the silent
step emitted `Event::FinalResponse { text: None }` and called `Ledger::silent`, which is gone, so
silence after a final answered `(no reply)`. The citations of this file were written against that
commit; `citations.py move` carried them to the commit in `cited-at`, which has the fix, and the
ones whose lines changed are not read again yet (proofs/README.md, "Citations not read").

What the model hides
* Passing a final uphill: a descendant's reply that joins a turn with no request and no earlier
  reply clears the candidate (a final given to a human or a note is not that reply's result).
  The model follows a request read in this turn, which such a reply never clears. It does not
  model requests carried from a prior executor or held for a task in an earlier turn.
* Text is a number. A blank final is `Ev.blank`. Failure and stop outcomes (which carry the last
  assistant message instead) are not modelled.
-/

namespace Bruh.Loop.Reply

/-- What happens in a turn, as far as its answer text is concerned: the items and final-response
events the watcher folds (crates/agents/src/lib.rs:2950-2985, 3270-3273) and the silent step
(crates/core/src/agent.rs:2055-2061). -/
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

/-- The code's fold: `TurnReply::record` / the `FinalResponse` arm (crates/agents/src/lib.rs:2950-2985,
3272) and `Ledger::accept` / `response` (crates/core/src/messaging.rs:204-246). A joined reply
and a silent step leave the candidate as it is (#108). -/
def step (final : Option Nat) : Ev → Option Nat
  | .request => none
  | .reply => final
  | .note => final
  | .final t => some t
  | .blank => none
  | .tools => final
  | .silent => final

/-- What the requester receives when the turn ends normally: `TurnReply::reply`
(crates/agents/src/lib.rs:2998-3006), `Ledger::settle` (crates/core/src/messaging.rs:289-294).
`none` is the text `(no reply)`. -/
def answer (evs : List Ev) : Option Nat := evs.foldl step none

/-- The specs' reading (docs/specs/agents.md:110, docs/specs/session-messaging.md:12): the answer
is the final assistant message of the turn that consumed the request. Reading a request starts over; a later final (blank or not) replaces an earlier one;
accepting a note or a reply, running tools, and saying nothing do not unsay what was said. -/
def intendedStep (final : Option Nat) : Ev → Option Nat
  | .request => none
  | .final t => some t
  | .blank => none
  | _ => final

/-- Proof-side: the answer under the specs' reading. -/
def intended (evs : List Ev) : Option Nat := evs.foldl intendedStep none

/-- The code and the specs' reading agree on every turn: the answer is the last final message given
after the request was read. -/
theorem answer_is_final (evs : List Ev) : answer evs = intended evs := by
  unfold answer intended
  generalize (none : Option Nat) = acc
  induction evs generalizing acc with
  | nil => rfl
  | cons e rest ih =>
    have hstep : step acc e = intendedStep acc e := by
      cases e <;> rfl
    simp only [List.foldl_cons, hstep]
    exact ih _

/-- A request is consumed and answered with a final message; a note joins the same turn; the model
says nothing to it. The requester receives the final message (issue #108). -/
theorem silent_step_keeps_the_answer :
    answer [.request, .final 42, .note, .silent] = some 42 := by
  decide

/-- The same with a descendant's reply joining instead of a note. -/
theorem joined_reply_then_silence_keeps_the_answer :
    answer [.request, .final 42, .reply, .silent] = some 42 := by
  decide

/-- A request that joins after the final starts over: the earlier final is not its answer. -/
theorem joined_request_then_silence_has_no_answer :
    answer [.request, .final 42, .request, .silent] = none := by
  decide

end Bruh.Loop.Reply
