/-
  Bruh.Lifecycle.Handoffs — what a script execution owns until it ends.

  Models `execution::Handoffs` (crates/core/src/execution/handoffs.rs): the
  per-execution table of values handed over to be awaited outside the call
  that produced them (an agent's `Answer`, crates/agents/src/answer.rs) and of
  holds the execution owns until it ends (an `Owned` agent). Every action is
  one section under the table's lock (`State`, handoffs.rs:58-69).

  The terminal step closes the coordinator's table and settles its holds.
  Not modelled: provisional takes (`put_settled`) that can survive this step
  until task result admission, or fallback of those taken values.

  Proved (the claim of handoffs.rs:7-11, "never both, never neither"):
  * `value_has_one_fate` — a handed-over value is taken by the live execution,
    or dropped with the table, or given back to its producer, exactly one of
    the three once the execution has ended, and that fate never changes;
  * `nothing_taken_after_end` — once the execution finished or was cancelled,
    no value is taken;
  * `hold_released_or_dropped` — a hold is released exactly when the execution
    finished and dropped exactly when it was cancelled.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Handoffs

open Bruh.Lifecycle

/-- What became of a handed-over value (the fates of handoffs.rs:7-11). -/
inductive Fate where
  /-- In the table (`State::values`), not ready or not polled yet. -/
  | waiting
  /-- `Handoffs::poll` returned it to the execution (handoffs.rs:143-161). -/
  | taken
  /-- Dropped with the table (`finish`/`cancel`, handoffs.rs:211-222). What dropping means
      is the value's business: an `Answer` goes to its requester's inbox. -/
  | dropped
  /-- `put` refused it: the execution had ended (handoffs.rs:95-104). The producer disposes
      of it, which for an `Answer` is again its requester's inbox. -/
  | givenBack
  deriving DecidableEq, Repr

/-- One handed-over value (`State::values`,
    crates/core/src/execution/handoffs.rs:58-69). -/
structure Value where
  fate : Fate
  /-- The underlying future is ready (an answer arrived). -/
  ready : Bool := false
  /-- Ghost: transitions out of `waiting`. -/
  settled : Nat := 0
  deriving DecidableEq, Repr

/-- What became of a hold (`Release`, handoffs.rs:31-36). -/
inductive HoldFate where
  | held
  /-- `release()`: the execution finished; the agent keeps working. -/
  | released
  /-- Dropped without release: cancelled; the agent's turn is stopped. -/
  | dropped
  | givenBack
  deriving DecidableEq, Repr

/-- How the execution ended (`State::ended`, handoffs.rs:73-74): `finish`
    (handoffs.rs:211-217) or `cancel` (handoffs.rs:225-227). -/
inductive End where
  | running | finished | cancelled
  deriving DecidableEq, Repr

/-- The table (`State`, handoffs.rs:58-69). -/
structure State where
  ended : End := .running
  values : List Value := []
  holds : List HoldFate := []
  deriving DecidableEq, Repr

/-- The table's operations, each one section under the table's lock. Bare
    line ranges below are in crates/core/src/execution/handoffs.rs (`put` is
    handoffs.rs:95-104). -/
inductive Act where
  /-- `Handoffs::put` (handoffs.rs:95-104). -/
  | put
  /-- The value's future becomes ready (the environment). -/
  | arrive (i : Nat)
  /-- `Handoffs::poll` (handoffs.rs:143-161), by the interpreter. -/
  | poll (i : Nat)
  /-- `Handoffs::hold` (handoffs.rs:129-136). -/
  | hold
  /-- `Handoffs::finish` (handoffs.rs:211-217): the execution returned, failed or hit a limit. -/
  | finish
  /-- `Handoffs::cancel` (handoffs.rs:225-227): `Ending` dropped without `finish`
      (handoffs.rs:330-336). -/
  | cancel
  deriving DecidableEq, Repr

/-- `Handoffs::poll` on one value (handoffs.rs:143-161): taken if ready, and
    only by an execution that has not ended. -/
def Value.poll (ended : Bool) (v : Value) : Value :=
  if !ended && v.fate == .waiting && v.ready then { v with fate := .taken, settled := v.settled + 1 }
  else v

/-- A value still in the table when it ends is dropped (`end`,
    handoffs.rs:236-243, called by `finish` and `cancel`). -/
def Value.drop (v : Value) : Value :=
  if v.fate == .waiting then { v with fate := .dropped, settled := v.settled + 1 } else v

/-- `Handoffs::ended` (handoffs.rs:230-232). -/
def isEnded (s : State) : Bool := s.ended != .running

/-- The table's step function: one case per section under its lock
    (handoffs.rs:95-104 `put`, handoffs.rs:129-136 `hold`, handoffs.rs:143-161 `poll`, handoffs.rs:211-217 `finish`,
    handoffs.rs:225-227 `cancel`). -/
def apply (s : State) : Act → State
  | .put =>
    if isEnded s then { s with values := s.values ++ [{ fate := .givenBack, settled := 1 }] }
    else { s with values := s.values ++ [{ fate := .waiting }] }
  | .arrive i => { s with values := modAt s.values i (fun v => { v with ready := true }) }
  | .poll i => { s with values := modAt s.values i (Value.poll (isEnded s)) }
  | .hold =>
    if isEnded s then { s with holds := s.holds ++ [.givenBack] }
    else { s with holds := s.holds ++ [.held] }
  | .finish =>
    if isEnded s then s
    else { ended := .finished, values := s.values.map Value.drop,
           holds := s.holds.map (fun h => if h = .held then .released else h) }
  | .cancel =>
    if isEnded s then s
    else { ended := .cancelled, values := s.values.map Value.drop,
           holds := s.holds.map (fun h => if h = .held then .dropped else h) }

/-- Proof-side: the table's invariant. -/
structure Inv (s : State) : Prop where
  /-- A value that left `waiting` did so once. -/
  once : ∀ v ∈ s.values, (v.fate = .waiting ∧ v.settled = 0) ∨ (v.fate ≠ .waiting ∧ v.settled = 1)
  /-- An ended table holds no value. -/
  drained : isEnded s = true → ∀ v ∈ s.values, v.fate ≠ .waiting
  /-- A value is given back only by an ended table; none is dropped by a running one. -/
  running : isEnded s = false → ∀ v ∈ s.values, v.fate = .waiting ∨ v.fate = .taken
  holds_running : s.ended = .running → ∀ h ∈ s.holds, h = .held
  holds_finished : s.ended = .finished → ∀ h ∈ s.holds, h = .released ∨ h = .givenBack
  holds_cancelled : s.ended = .cancelled → ∀ h ∈ s.holds, h = .dropped ∨ h = .givenBack

theorem inv_init : Inv {} := by
  constructor <;> simp [isEnded]

theorem inv_step (s : State) (a : Act) (h : Inv s) : Inv (apply s a) := by
  obtain ⟨h1, h2, h3, h4, h5, h6⟩ := h
  cases a with
  | put =>
    simp only [apply]
    split
    · rename_i he
      refine ⟨?_, ?_, ?_, h4, h5, h6⟩
      · intro v hv
        simp only [List.mem_append, List.mem_singleton] at hv
        rcases hv with hv | hv
        · exact h1 v hv
        · subst hv; simp
      · intro _ v hv
        simp only [List.mem_append, List.mem_singleton] at hv
        rcases hv with hv | hv
        · exact h2 he v hv
        · subst hv; simp
      · intro hr
        have : isEnded s = false := hr
        rw [he] at this
        exact absurd this (by simp)
    · rename_i he
      have he' : isEnded s = false := by simpa using he
      refine ⟨?_, ?_, ?_, h4, h5, h6⟩
      · intro v hv
        simp only [List.mem_append, List.mem_singleton] at hv
        rcases hv with hv | hv
        · exact h1 v hv
        · subst hv; simp
      · intro hr
        have : isEnded s = true := hr
        rw [he'] at this
        exact absurd this (by simp)
      · intro _ v hv
        simp only [List.mem_append, List.mem_singleton] at hv
        rcases hv with hv | hv
        · exact h3 he' v hv
        · subst hv; simp
  | arrive i =>
    refine ⟨?_, ?_, ?_, h4, h5, h6⟩
    · exact forall_modAt (by intro v hv; simpa using hv) h1
    · intro he
      exact forall_modAt (by intro v hv; simpa using hv) (h2 he)
    · intro he
      exact forall_modAt (by intro v hv; simpa using hv) (h3 he)
  | poll i =>
    refine ⟨?_, ?_, ?_, h4, h5, h6⟩
    · exact forall_modAt (by intro v hv; unfold Value.poll; grind) h1
    · intro he
      exact forall_modAt (by intro v hv; unfold Value.poll; grind) (h2 he)
    · intro he
      exact forall_modAt (by intro v hv; unfold Value.poll; grind) (h3 he)
  | hold =>
    simp only [apply]
    split
    · rename_i he
      refine ⟨h1, h2, h3, ?_, ?_, ?_⟩
      · intro hr
        have hr' : s.ended = .running := hr
        simp [isEnded, hr'] at he
      · intro hf x hx
        simp only [List.mem_append, List.mem_singleton] at hx
        rcases hx with hx | hx
        · exact h5 hf x hx
        · exact Or.inr hx
      · intro hf x hx
        simp only [List.mem_append, List.mem_singleton] at hx
        rcases hx with hx | hx
        · exact h6 hf x hx
        · exact Or.inr hx
    · rename_i he
      have hr : s.ended = .running := by
        simp only [isEnded, bne_iff_ne, ne_eq, Decidable.not_not] at he
        exact he
      refine ⟨h1, h2, h3, ?_, ?_, ?_⟩
      · intro _ x hx
        simp only [List.mem_append, List.mem_singleton] at hx
        rcases hx with hx | hx
        · exact h4 hr x hx
        · exact hx
      · intro hf; rw [hr] at hf; exact absurd hf (by simp)
      · intro hf; rw [hr] at hf; exact absurd hf (by simp)
  | finish =>
    simp only [apply]
    split
    · exact ⟨h1, h2, h3, h4, h5, h6⟩
    · rename_i he
      have hr : s.ended = .running := by
        simp only [isEnded, bne_iff_ne, ne_eq, Decidable.not_not] at he
        exact he
      refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
      · intro v hv
        simp only [List.mem_map] at hv
        obtain ⟨u, hu, rfl⟩ := hv
        have := h1 u hu
        unfold Value.drop; grind
      · intro _ v hv
        simp only [List.mem_map] at hv
        obtain ⟨u, hu, rfl⟩ := hv
        unfold Value.drop; grind
      · intro hfalse; simp [isEnded] at hfalse
      · intro hfalse; simp at hfalse
      · intro _ x hx
        simp only [List.mem_map] at hx
        obtain ⟨u, hu, rfl⟩ := hx
        have := h4 hr u hu
        simp [this]
      · intro hfalse; simp at hfalse
  | cancel =>
    simp only [apply]
    split
    · exact ⟨h1, h2, h3, h4, h5, h6⟩
    · rename_i he
      have hr : s.ended = .running := by
        simp only [isEnded, bne_iff_ne, ne_eq, Decidable.not_not] at he
        exact he
      refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
      · intro v hv
        simp only [List.mem_map] at hv
        obtain ⟨u, hu, rfl⟩ := hv
        have := h1 u hu
        unfold Value.drop; grind
      · intro _ v hv
        simp only [List.mem_map] at hv
        obtain ⟨u, hu, rfl⟩ := hv
        unfold Value.drop; grind
      · intro hfalse; simp [isEnded] at hfalse
      · intro hfalse; simp at hfalse
      · intro hfalse; simp at hfalse
      · intro _ x hx
        simp only [List.mem_map] at hx
        obtain ⟨u, hu, rfl⟩ := hx
        have := h4 hr u hu
        simp [this]

theorem inv_run (acts : List Act) : Inv (run apply {} acts) :=
  invariant_run apply Inv inv_step acts {} inv_init

/-- **`value_has_one_fate`.** Once the execution has ended, every value ever
    handed to it was taken by the execution, or dropped with the table, or
    given back to its producer — one of the three — and it left the table
    exactly once: never taken *and* dropped, never left behind. -/
theorem value_has_one_fate (acts : List Act) (v : Value)
    (hv : v ∈ (run apply {} acts).values) (he : isEnded (run apply {} acts) = true) :
    (v.fate = .taken ∨ v.fate = .dropped ∨ v.fate = .givenBack) ∧ v.settled = 1 := by
  have inv := inv_run acts
  have hne := inv.drained he v hv
  rcases inv.once v hv with ⟨h, _⟩ | ⟨_, h⟩
  · exact absurd h hne
  · refine ⟨?_, h⟩
    cases hf : v.fate <;> simp_all

/-- **`nothing_taken_after_end`.** `poll` on an ended table takes nothing:
    taking a value and ending the execution are ordered by the table's lock. -/
theorem nothing_taken_after_end (s : State) (i : Nat) (he : isEnded s = true) :
    (apply s (.poll i)).values = s.values := by
  simp only [apply, he]
  have : ∀ l : List Value, modAt l i (Value.poll true) = l := by
    intro l
    induction l generalizing i with
    | nil => rfl
    | cons x xs ih =>
      cases i with
      | zero => simp [modAt, Value.poll]
      | succ n => simp [modAt, ih]
  exact this _

/-- **`hold_released_or_dropped`.** What an execution holds (the agents it
    created) is released exactly when it finished and dropped — which stops
    those agents' current turns — exactly when it was cancelled. A hold offered
    after the end is given back. -/
theorem hold_released_or_dropped (acts : List Act) (h : HoldFate)
    (hh : h ∈ (run apply {} acts).holds) :
    ((run apply {} acts).ended = .running → h = .held) ∧
    ((run apply {} acts).ended = .finished → h = .released ∨ h = .givenBack) ∧
    ((run apply {} acts).ended = .cancelled → h = .dropped ∨ h = .givenBack) := by
  have inv := inv_run acts
  exact ⟨fun e => inv.holds_running e h hh, fun e => inv.holds_finished e h hh,
    fun e => inv.holds_cancelled e h hh⟩

end Bruh.Lifecycle.Handoffs
