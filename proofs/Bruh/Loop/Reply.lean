/-
# Bruh.Loop.Reply — which text answers a request

Models how a turn's answer text is chosen for the requests it consumed:
`docs/specs/agents.md` "Requests, notes and replies" ("the final assistant message of the turn
that consumes it is the answer"), `docs/specs/session-messaging.md` "Notes and explicit
requests".

What is modelled
* In one session, the fold the turn's watcher keeps (`TurnReply`, crates/agents/src/lib.rs:2961-3029,
  fed at lib.rs:3292-3295): a consumed request clears the candidate (lib.rs:2989-2992);
  `Event::FinalResponse { text }` replaces it (lib.rs:3294).
* Across sessions, `messaging::Ledger::final_text` (crates/core/src/messaging.rs:172): cleared
  when a request is accepted (messaging.rs:222-226), set by a response without tool calls
  (`commit_message_response`, crates/core/src/inbox.rs:522-536; crates/core/src/agent.rs:2217-2223).
* The step in which the model says nothing and nothing was owed (crates/core/src/agent.rs:2114-2122):
  it emits no final-response event and leaves the ledger alone.

#108 preserved a final for requests read in the turn. #163 also preserves it for requests
already owed when the turn starts, held for a task or carried across restart. The line citations
refer to the pinned implementation, before #163.

What the model hides
* `step` is the watcher's fold once the turn has read a request (`watcher_answer_is_answer`).
  In a turn with no inherited request, read request, or earlier reply, a descendant's reply clears
  the candidate: a final given to a human or a note is not that reply's result to pass uphill
  (`watch`).
* The model takes whether a request is inherited as an initial condition, rather than modelling
  how a request is held or recovered. A serving turn that inherits a request starts with
  `forwardable` already true (`watcher_inherited_answer_is_answer`, #163).
* Text is a number. A blank final is `Ev.blank`. Failure and stop outcomes (which carry the last
  assistant message instead) are not modelled.
-/

namespace Bruh.Loop.Reply

/-- What happens in a turn, as far as its answer text is concerned: the items and final-response
events the watcher folds (crates/agents/src/lib.rs:2972-3013, 3292-3295) and the silent step
(crates/core/src/agent.rs:2114-2122). -/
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

/-- The code's fold for a turn that has read a request: `TurnReply::record` / the `FinalResponse`
arm (crates/agents/src/lib.rs:2972-3013, 3294) and `Ledger::accept` / `response`
(crates/core/src/messaging.rs:204-246). A joined reply and a silent step leave the candidate as it
is (#108). -/
def step (final : Option Nat) : Ev → Option Nat
  | .request => none
  | .reply => final
  | .note => final
  | .final t => some t
  | .blank => none
  | .tools => final
  | .silent => final

/-- What the requester of a request read in this turn receives when the turn ends normally: `TurnReply::reply`
(crates/agents/src/lib.rs:3020-3028), `Ledger::settle` (crates/core/src/messaging.rs:289-294).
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

/-- `step` is the specs' reading, on every turn: the answer is the last final message given after
the request was read. For a turn that read a request `step` is also the code's fold
(`watcher_answer_is_answer`), so there the code and the specs agree. -/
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

/-! ## The watcher's fold, from the start of a turn -/

/-- What the turn's watcher keeps (`TurnReply`, crates/agents/src/lib.rs:2961-2969): the candidate
(`final_text`), and whether the candidate can serve a request or a descendant's reply (`ids` or
`sources` is not empty at the pinned revision, or the turn inherits a request after #163). -/
structure Watch where
  final : Option Nat
  forwardable : Bool
  deriving DecidableEq, Repr

/-- One event of the watcher's fold (`TurnReply::record`, crates/agents/src/lib.rs:2982-3003, and
the `FinalResponse` arm, lib.rs:3294). A request clears the candidate (lib.rs:2989-2992). A
descendant's reply clears it only when the turn has read neither a request nor a reply yet
(lib.rs:2997-3000). -/
def watch (w : Watch) : Ev → Watch
  | .request => ⟨none, true⟩
  | .reply => ⟨if w.forwardable then w.final else none, true⟩
  | .final t => ⟨some t, w.forwardable⟩
  | .blank => ⟨none, w.forwardable⟩
  | .note => w
  | .tools => w
  | .silent => w

/-- Proof-side: once a request or a reply was read, the watcher's fold is `step`. -/
theorem watch_forwardable (evs : List Ev) (w : Watch) (h : w.forwardable = true) :
    (evs.foldl watch w).final = evs.foldl step w.final := by
  induction evs generalizing w with
  | nil => rfl
  | cons e rest ih =>
    have h' : (watch w e).forwardable = true := by cases e <;> simp [watch, h]
    have hf : (watch w e).final = step w.final e := by cases e <;> simp [watch, step, h]
    simp only [List.foldl_cons]
    rw [ih _ h', hf]

/-- Proof-side: after a request the two folds agree, whatever they held before it. -/
theorem watch_after_request (evs : List Ev) (h : Ev.request ∈ evs) (w : Watch) (x : Option Nat) :
    (evs.foldl watch w).final = evs.foldl step x := by
  induction evs generalizing w x with
  | nil => cases h
  | cons e rest ih =>
    simp only [List.foldl_cons]
    by_cases he : e = Ev.request
    · subst he
      exact watch_forwardable rest ⟨none, true⟩ rfl
    · have h' : Ev.request ∈ rest := by
        rcases List.mem_cons.mp h with h1 | h1
        · exact absurd h1.symm he
        · exact h1
      exact ih h' _ _

/-- **For a turn that read a request, `answer` is what the watcher holds.** With no inherited
request, the watcher starts with no candidate and nothing read (`TurnReply::default`,
crates/agents/src/lib.rs:3278).
Whatever came before the request, a final to a human, a note, a descendant's reply, the
candidate at the turn's end is the one `step` computes. -/
theorem watcher_answer_is_answer (evs : List Ev) (h : Ev.request ∈ evs) :
    (evs.foldl watch ⟨none, false⟩).final = answer evs :=
  watch_after_request evs h _ _

/-- **Historical counterexample (#163).** Before the fix a turn that only inherited
requests started with the same watcher state as a turn that owed none. After a final,
a joined reply cleared the watcher candidate and a silent step left it gone. This
models the candidate, not the later settlement, which can use a saved eligible final.
The Rust regression covers both held and carried requests; clearing is still correct
for turns that owe none. -/
theorem held_request_loses_its_answer_to_a_joined_reply :
    ([Ev.final 42, .reply, .silent].foldl watch ⟨none, false⟩).final = none ∧
      answer [.final 42, .reply, .silent] = some 42 := by
  decide

/-- An inherited request is owed from the start. With no candidate yet, the
watcher therefore agrees with `answer` over the entire serving turn. -/
theorem watcher_inherited_answer_is_answer (evs : List Ev) :
    (evs.foldl watch ⟨none, true⟩).final = answer evs :=
  watch_forwardable evs ⟨none, true⟩ rfl

end Bruh.Loop.Reply
