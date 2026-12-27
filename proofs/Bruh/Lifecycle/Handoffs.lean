/-
  Bruh.Lifecycle.Handoffs — what a script execution owns until it ends.

  Models `execution::Handoffs` (crates/core/src/execution/handoffs.rs).
  A ticket leaves `State::values` once. For `put_settled` that is not yet a
  final disposition: a successful poll moves the reply into `State::taken`,
  and the worker can still return it through `Settle::lost` (#136).

  `close_for_result` ends the table and releases its holds but leaves those
  replies for the worker (`Ending`, crates/core/src/execution.rs:781-803, task.rs:1268-1273).
  Failure resolves them before result publication, success after storage;
  an early return drops the guard (task.rs:1378-1394, 1406-1440).

  Each step is a lock section, counting the cleanup it assigns, not when
  each destructor or callback runs outside the lock (handoffs.rs:279-323).
  Readiness, whether a take exceeds the budget and the worker's outcome are
  inputs. We do not model bytes, the presentation cache (`watched`), the
  effect of a callback on an inbox, or the task table's result race here.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Handoffs

open Bruh.Lifecycle

/-- How a value leaves the waiting set (`insert`, `poll`, `end`;
    handoffs.rs:116-131, 149-182, 252-266). -/
inductive Fate where
  | waiting | taken | overflow | dropped | givenBack
  deriving DecidableEq, Repr

/-- One ticket (`values`, `settles` and `taken`, handoffs.rs:64-74).
    Keep a ghost entry even after removal, including for a refused offer. -/
structure Value where
  fate : Fate := .waiting
  ready : Bool := false
  /-- Put with a `Settle` (handoffs.rs:105-114). -/
  provisional : Bool := false
  /-- Ghost: exits from the waiting set, or rejection on arrival. -/
  exits : Nat := 0
  /-- `some true`: kept; `some false`: `Settle::lost` (handoffs.rs:38-49). -/
  decision : Option Bool := none
  /-- Ghost: how often a take was kept or recovered. -/
  decisions : Nat := 0
  deriving DecidableEq, Repr

/-- What became of a hold (`Release`, handoffs.rs:31-36, 296-304). -/
inductive HoldFate where
  | held | released | dropped | givenBack
  deriving DecidableEq, Repr

/-- What closed the table *first* (`end`, handoffs.rs:218-243, 252-266).
    Failure, like a successful return, releases rather than drops holds. -/
inductive End where
  | running | finished | cancelled
  deriving DecidableEq, Repr

/-- The table (`State`, handoffs.rs:64-81). `verdict` records the first
    non-preserving `end` and whether it keeps takes (`Ending`, handoffs.rs:325-352). -/
structure State where
  ended : End := .running
  values : List Value := []
  holds : List HoldFate := []
  limitHit : Bool := false
  verdict : Option Bool := none
  deriving DecidableEq, Repr

/-- Table operations (`put`, `put_settled`, `hold`, `poll` and the four
    endings, handoffs.rs:99-142, 149-182, 218-243). -/
inductive Act where
  | put (provisional : Bool)
  | arrive (i : Nat)
  | poll (i : Nat) (overBudget : Bool)
  | hold
  | closeForResult
  | finish
  | fail
  | cancel
  deriving DecidableEq, Repr

/-- The ready reply that exceeds the budget goes straight to `lost`,
    without being observed (`poll`, handoffs.rs:157-175). -/
def Value.overflows (overBudget : Bool) (v : Value) : Bool :=
  v.fate == .waiting && v.ready && v.provisional && overBudget

/-- The live table polls one ticket (handoffs.rs:149-182). -/
def Value.poll (overBudget : Bool) (v : Value) : Value :=
  if v.overflows overBudget then
    { v with fate := .overflow, exits := v.exits + 1, decision := some false,
             decisions := v.decisions + 1 }
  else if v.fate == .waiting && v.ready then { v with fate := .taken, exits := v.exits + 1 }
  else v

/-- `end` drops waiting values and optionally drains provisional takes
    for `Ended::cleanup` (handoffs.rs:252-266, 293-316). `none` is
    `preserve_taken`: only the worker will decide them. -/
def Value.cleanup (verdict : Option Bool) (v : Value) : Value :=
  if v.fate == .waiting then { v with fate := .dropped, exits := v.exits + 1 }
  else if v.fate == .taken && v.provisional && verdict.isSome then
    { v with decision := verdict, decisions := v.decisions + 1 }
  else v

/-- `Handoffs::ended` (handoffs.rs:246-248). -/
def isEnded (s : State) : Bool := s.ended != .running

/-- `end` and the disposition its caller chooses (handoffs.rs:218-243,
    252-266, 296-313). After the first non-preserving end the lists are
    empty. A repeated cleanup then has nothing to do. -/
def close (s : State) (cancelled : Bool) (verdict : Option Bool) : State :=
  if s.verdict.isSome then s
  else { s with
    ended := if isEnded s then s.ended else if cancelled then .cancelled else .finished
    values := s.values.map (Value.cleanup verdict)
    holds := s.holds.map (fun h =>
      if h == .held then (if cancelled then .dropped else .released) else h)
    verdict := verdict }

/-- One step under the table lock (handoffs.rs:116-131, 135-142, 149-182,
    218-243). `finish` can be called without `close_for_result` by other
    users of the table. The budget forces recovery even then. -/
def apply (s : State) : Act → State
  | .put p =>
    let v : Value := if isEnded s then { fate := .givenBack, provisional := p, exits := 1 }
                     else { provisional := p }
    { s with values := s.values ++ [v] }
  | .arrive i => { s with values := modAt s.values i (fun v => { v with ready := true }) }
  | .poll i over =>
    if isEnded s || s.limitHit then s
    else { s with values := modAt s.values i (Value.poll over),
                  limitHit := s.values[i]?.any (Value.overflows over) }
  | .hold => { s with holds := s.holds ++ [if isEnded s then .givenBack else .held] }
  | .closeForResult => close s false none
  | .finish => close s false (some (!s.limitHit))
  | .fail => close s false (some false)
  | .cancel => close s true (some false)

/-- Proof-side: one ticket's two decisions. -/
structure Valid (ended : End) (verdict : Option Bool) (v : Value) : Prop where
  running : ended = .running → v.fate = .waiting ∨ v.fate = .taken ∨
    (v.fate = .overflow ∧ v.provisional = true)
  once : v.exits = if v.fate = .waiting then 0 else 1
  waiting : v.fate = .waiting → ended = .running ∧ v.decision = none ∧ v.decisions = 0
  taken : v.fate = .taken → v.provisional = true →
    v.decision = verdict ∧ v.decisions = if verdict.isSome then 1 else 0
  overflow : v.fate = .overflow → v.decision = some false ∧ v.decisions = 1

/-- Proof-side: the first close disposes of a hold. -/
def HoldOk (e : End) (h : HoldFate) : Prop :=
  (e = .running → h = .held) ∧
  (e = .finished → h = .released ∨ h = .givenBack) ∧
  (e = .cancelled → h = .dropped ∨ h = .givenBack)

/-- Proof-side: the table's invariant. -/
structure Inv (s : State) : Prop where
  live : s.ended = .running → s.verdict = none
  limit : s.limitHit = true → s.verdict ≠ some true
  values : ∀ v ∈ s.values, Valid s.ended s.verdict v
  holds : ∀ h ∈ s.holds, HoldOk s.ended h

theorem valid_poll {v : Value} (h : Valid .running none v) (over : Bool) :
    Valid .running none (v.poll over) := by
  obtain ⟨hr, ho, hw, ht, hl⟩ := h
  unfold Value.poll Value.overflows
  constructor <;> grind

theorem valid_cleanup {v : Value} {e : End} (h : Valid e none v) (d : Option Bool)
    (e' : End) (he : e' ≠ .running) :
    Valid e' d (v.cleanup d) := by
  obtain ⟨hr, ho, hw, ht, hl⟩ := h
  cases d <;> unfold Value.cleanup <;> constructor <;> grind

theorem inv_close (s : State) (h : Inv s) (cancelled : Bool) (d : Option Bool)
    (hl : s.limitHit = true → d ≠ some true) : Inv (close s cancelled d) := by
  unfold close
  split
  · exact h
  · rename_i hn
    have hd : s.verdict = none := by simpa using hn
    refine ⟨?_, hl, ?_, ?_⟩
    · simp [isEnded]; grind
    · intro v hv
      obtain ⟨w, hw, rfl⟩ := List.mem_map.mp hv
      have hw' := h.values w hw
      rw [hd] at hw'
      exact valid_cleanup hw' d _ (by simp [isEnded]; grind)
    · intro x hx
      obtain ⟨w, hw, rfl⟩ := List.mem_map.mp hx
      have := h.holds w hw
      unfold HoldOk isEnded at *
      cases he : s.ended <;> grind

theorem inv_step (s : State) (a : Act) (h : Inv s) : Inv (apply s a) := by
  cases a with
  | put p =>
    refine ⟨h.live, h.limit, ?_, h.holds⟩
    intro v hv
    simp only [apply, List.mem_append, List.mem_singleton] at hv
    rcases hv with hv | rfl
    · exact h.values v hv
    · cases he : s.ended <;> simp [apply, isEnded, he] <;> constructor <;> simp
  | arrive i =>
    refine ⟨h.live, h.limit, ?_, h.holds⟩
    exact forall_modAt (by intro v hv; obtain ⟨a,b,c,d,e⟩ := hv; exact ⟨a,b,c,d,e⟩) h.values
  | poll i over =>
    simp only [apply]
    split
    · exact h
    · rename_i he
      have hr : s.ended = .running := by simp [isEnded] at he; exact he.1
      have hd := h.live hr
      refine ⟨h.live, by simp [hd], ?_, h.holds⟩
      have hv := h.values
      simp only [hr, hd] at hv ⊢
      exact forall_modAt (fun _ hw => valid_poll hw over) hv
  | hold =>
    refine ⟨h.live, h.limit, h.values, ?_⟩
    intro x hx
    simp only [apply, List.mem_append, List.mem_singleton] at hx
    rcases hx with hx | rfl
    · exact h.holds x hx
    · cases he : s.ended <;> simp [apply, HoldOk, isEnded, he]
  | closeForResult => exact inv_close _ h _ _ (by simp)
  | finish => exact inv_close _ h _ _ (by intro he; simp [he])
  | fail => exact inv_close _ h _ _ (by simp)
  | cancel => exact inv_close _ h _ _ (by simp)

theorem inv_run (acts : List Act) : Inv (run apply {} acts) :=
  invariant_run apply Inv inv_step acts {} (by constructor <;> simp)

/-- Once the table closes, each offer has one fate as a waiting value.
    A take can still be provisional; recovery is not a second exit. -/
theorem value_has_one_fate (acts : List Act) (v : Value)
    (hv : v ∈ (run apply {} acts).values) (he : isEnded (run apply {} acts) = true) :
    (v.fate = .taken ∨ v.fate = .overflow ∨ v.fate = .dropped ∨ v.fate = .givenBack) ∧
      v.exits = 1 := by
  have h := (inv_run acts).values v hv
  have hw : v.fate ≠ .waiting := by
    intro e
    simp [isEnded, (h.waiting e).1] at he
  exact ⟨by cases hf : v.fate <;> grind, by simp [h.once, hw]⟩

/-- No poll after close can take anything, even before result admission. -/
theorem nothing_taken_after_end (s : State) (i : Nat) (over : Bool) (he : isEnded s = true) :
    apply s (.poll i over) = s := by simp [apply, he]

/-- A hold is released on return, dropped if cancellation closes the table
    first, or given back on a late offer. -/
theorem hold_released_or_dropped (acts : List Act) (h : HoldFate)
    (hh : h ∈ (run apply {} acts).holds) : HoldOk (run apply {} acts).ended h :=
  (inv_run acts).holds h hh

/-- A provisional take follows the worker's verdict once. While the worker
    owns it there is no decision yet; overflow rules out keeping it. -/
theorem provisional_take_decided_once (acts : List Act) (v : Value)
    (hv : v ∈ (run apply {} acts).values) (ht : v.fate = .taken) (hp : v.provisional = true) :
    let s := run apply {} acts
    v.decision = s.verdict ∧ v.decisions = (if s.verdict.isSome then 1 else 0) ∧
      (s.limitHit = true → v.decision ≠ some true) := by
  have h := inv_run acts
  obtain ⟨hd, hn⟩ := (h.values v hv).taken ht hp
  exact ⟨hd, hn, by rw [hd]; exact h.limit⟩

/-- The overflowing reply goes straight to fallback, not into `taken`. -/
theorem overflow_recovers_the_reply (acts : List Act) (v : Value)
    (hv : v ∈ (run apply {} acts).values) (ho : v.fate = .overflow) :
    v.decision = some false ∧ v.decisions = 1 :=
  ((inv_run acts).values v hv).overflow ho

/-- The worker's first decision: the coordinator preserves provisional
    replies, then failure or guard drop recovers them, and successful
    admission keeps them unless a poll exceeded the budget. -/
theorem worker_decides_after_close (s : State) (h : s.verdict = none) :
    let t := apply s .closeForResult
    t.verdict = none ∧ (apply t .fail).verdict = some false ∧
      (apply t .cancel).verdict = some false ∧
      (apply t .finish).verdict = some (!s.limitHit) := by
  simp [apply, close, h]

/-- One poll witnessed by the interpreter. At coordinator return its reply
    is still provisional. Error and cancellation recover it; success keeps it. -/
theorem one_provisional_take :
    let t := run apply {} [.put true, .arrive 0, .poll 0 false, .closeForResult]
    t.values.map (·.decision) = [none] ∧
      (apply t .finish).values.map (·.decision) = [some true] ∧
      (apply t .fail).values.map (·.decision) = [some false] ∧
      (apply t .cancel).values.map (·.decision) = [some false] := by
  decide

/-- A checked execution of both stages: overflow is immediate, earlier
    takes are recovered by the worker, and the holds were released at close. -/
theorem overflow_then_close :
    let t := run apply {} [.hold, .put true, .put true, .arrive 0, .arrive 1,
      .poll 0 false, .poll 1 true, .closeForResult]
    t.limitHit = true ∧ t.values.map (·.decision) = [none, some false] ∧
      (apply t .finish).values.map (·.decision) = [some false, some false] ∧
      (apply t .cancel).holds = [.released] := by
  decide

end Bruh.Lifecycle.Handoffs
