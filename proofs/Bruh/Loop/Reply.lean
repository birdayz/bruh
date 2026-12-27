/-
# Bruh.Loop.Reply — which text answers a request

Models how a turn's answer text is chosen for the requests it consumed:
`docs/specs/agents.md` "Requests, notes and replies" ("the final assistant message of the turn
that consumes it is the answer"), `docs/specs/session-messaging.md` "Notes and explicit
requests".

What is modelled
* In one session, the fold the turn's watcher keeps (`TurnReply`, crates/agents/src/lib.rs:3244-3312,
  fed at lib.rs:3590-3593): a consumed request clears the candidate (lib.rs:3274-3277);
  `Event::FinalResponse { text }` replaces it (lib.rs:3592).
* Across sessions, `messaging::Ledger::final_text` (crates/core/src/messaging.rs:172): cleared
  when a request is accepted (messaging.rs:222-226), set by a response without tool calls
  (`commit_message_response`, crates/core/src/inbox.rs:529-543; crates/core/src/agent.rs:2230-2236).
* The step in which the model says nothing and nothing was owed (crates/core/src/agent.rs:2127-2135):
  it emits no final-response event and leaves the ledger alone.

#108 preserves the final for a request read in the turn. #163 also preserves it when a held or
carried request was already owed at turn start (`TurnReply::record`, lib.rs:3282-3285).

What the model hides
* Without an inherited request, a descendant's reply joining before the turn reads a request or
  earlier reply clears the candidate: a final given to a human or a note is not a result to pass uphill.
* `watch_start` takes inheritance as an initial condition, rather than modelling how a request is
  held or recovered. `Bruh.Loop.Settlement` initializes it from pending requests and routes the candidate.
* Text is a number. A blank final is `Ev.blank`. Failure and stop outcomes (which carry the last
  assistant message instead) are not modelled.
-/

namespace Bruh.Loop.Reply

/-- What happens in a turn, as far as its answer text is concerned: the items and final-response
events the watcher folds (crates/agents/src/lib.rs:3257-3298, 3590-3593) and the silent step
(crates/core/src/agent.rs:2127-2135). -/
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
arm (crates/agents/src/lib.rs:3257-3298, 3592) and `Ledger::accept` / `response`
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

/-- Candidate for a request read in this turn, before holding a result for a task: `TurnReply::reply`
(crates/agents/src/lib.rs:3305-3313), `Ledger::settle` (crates/core/src/messaging.rs:289-294).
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

/-- What the turn's watcher keeps (`TurnReply`, crates/agents/src/lib.rs:3244-3254): the candidate
(`final_text`), and whether it is protected by `inherited_request`, a read request (`ids`),
or a previously read reply (`sources`). -/
structure Watch where
  final : Option Nat
  forwardable : Bool
  deriving DecidableEq, Repr

/-- One event of the watcher's fold (`TurnReply::record`, crates/agents/src/lib.rs:3267-3288, and
the `FinalResponse` arm, lib.rs:3592). A request clears the candidate (lib.rs:3274-3277). A
descendant's reply clears it only when the turn inherits no request and has read neither
a request nor a reply yet (lib.rs:3282-3285). -/
def watch (w : Watch) : Ev → Watch
  | .request => ⟨none, true⟩
  | .reply => ⟨if w.forwardable then w.final else none, true⟩
  | .final t => ⟨some t, w.forwardable⟩
  | .blank => ⟨none, w.forwardable⟩
  | .note => w
  | .tools => w
  | .silent => w

/-- The initially empty candidate is already protected if the turn inherits a held or carried
request (crates/agents/src/lib.rs:3547-3552, 3573-3576). -/
def watch_start (inherited : Bool) : Watch := ⟨none, inherited⟩

/-- Proof-side: while the watcher is forwardable, its fold is `step`. -/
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

/-- For a turn that reads a request without inheriting one, the watcher's candidate agrees
with `answer`. -/
theorem watcher_answer_is_answer (evs : List Ev) (h : Ev.request ∈ evs) :
    (evs.foldl watch (watch_start false)).final = answer evs :=
  watch_after_request evs h _ _

/-- An inherited request is owed from the start. The watcher therefore agrees
with `answer` over the entire serving turn, even if it reads no new request. -/
theorem watcher_inherited_answer_is_answer (evs : List Ev) :
    (evs.foldl watch (watch_start true)).final = answer evs :=
  watch_forwardable evs (watch_start true) rfl

end Bruh.Loop.Reply
