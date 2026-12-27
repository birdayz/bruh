/-
  Bruh.Lifecycle.Retire — what an agent that is being ended still does.

  An agent ends when it is deleted (`Agents::delete_as`,
  crates/agents/src/lib.rs:2342-2483), when its table is given another root
  (`attach_root`, lib.rs:1105-1146), shut down (`Agents::shutdown`,
  lib.rs:958-963; `shutdown_observed`, lib.rs:1002-1047) or suspended for the
  next executor (`Agents::suspend`, lib.rs:972-996). Each takes the slot out
  of the table and has `retire` (lib.rs:564-588) give the agent's process
  groups their grace while its calls still run to reap them.

  A delete here reaches slot removal (lib.rs:2414-2417). Pre-rename errors
  do not retire a slot; a directory sync error still retires it. Reply ownership
  is modelled separately in `Bruh.Durable.Deletion`.

  The model has each ending's steps in the order of its code, each step
  guarded by the one before it, the agent's driver, and the creation of the
  agent, which can race a suspension. It does not model how suspension marks
  pending waiters for local-only retirement when closing the table (lib.rs:525-541).

  * `turn_stopped_before_signal`, `retired_agent_is_silent`: an agent ended
    by a delete, a change of root, a shutdown or a suspension was told to end
    its turn before its processes were signalled and before `delete`
    returned, and its turn takes no step after either.
  * `late_install_is_refused`: a suspension reads the table and fences it in
    one critical section, so no agent is installed between that and the
    close of the table. Before #155 one could be, and was signalled with its
    turn still polled (#152).

  Before the fix for #117 a delete and a shutdown told the turn nothing: it
  was polled until `retire` aborted its driver after the grace, so a call
  whose process was signalled returned to a turn that asked the model again
  and ran another tool. The code's tests for the fix are
  `a_deleted_agent_takes_no_further_step` and
  `a_shut_down_agent_takes_no_further_step`
  (crates/agents/src/tests/lifecycle.rs:564-572).

  A step is one poll of the driver's biased `select!` that reaches the turn
  branch. We order it at the start of that poll, before the suspension and
  stop checks. A stop sent after its check can therefore precede the inner
  turn poll, even if `delete` has already returned when that inner poll
  begins (#189). A poll that observes the stop takes no turn step.
  The agent's operations are not the turn: the workers of its calls keep
  running through the grace to reap their processes. A script among them
  goes on until `retire` closes the operation table (lib.rs:574-579).
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Retire

open Bruh.Lifecycle

/-- Which ending took the agent's slot out of the table: `delete_as` or
    `attach_root` (crates/agents/src/lib.rs:2414-2417, 1117), `shutdown` or
    `shutdown_observed` (lib.rs:960, 1011), `suspend` (lib.rs:987). -/
inductive Ending where
  | delete | shutdown | suspend
  deriving DecidableEq, Repr

/-- One agent and the endings of its table (`retire`,
    crates/agents/src/lib.rs:564-588; `drive`, lib.rs:3748-4462). -/
structure S where
  /-- Its slot is, or was, in the table (`install`, lib.rs:1794-1900). -/
  installed : Bool := false
  /-- `Shared::closed` (lib.rs:520-545): nothing more is installed. -/
  closed : Bool := false
  /-- The ending that took its slot out of the table, once one has. -/
  removed : Option Ending := none
  /-- A suspension read the table and, in the same critical section, fenced
      it: `Table::suspending` (lib.rs:973-981). -/
  snapshot : Bool := false
  /-- This agent's suspension was in what it read. -/
  asked : Bool := false
  /-- Its turn was told to end: the stop of `stop_retired` (lib.rs:594-598),
      or its suspension was requested (lib.rs:982-984). -/
  halted : Bool := false
  /-- Its process groups were signalled (`retire`, lib.rs:568-573;
      `shutdown_observed`, lib.rs:1021-1033). -/
  signalled : Bool := false
  /-- `delete_as` returned to its caller (lib.rs:2479-2482). -/
  returned : Bool := false
  /-- Ghost: steps the turn took after its processes were signalled. -/
  duringGrace : Nat := 0
  /-- Ghost: steps the turn took after `delete` returned. -/
  afterReturn : Nat := 0
  deriving DecidableEq, Repr

/-- The steps of the endings (`delete_as`, crates/agents/src/lib.rs:2342-2483;
    `shutdown`, lib.rs:958-963; `suspend`, lib.rs:972-996), of the agent's
    creation and of its driver (lib.rs:4149-4180). -/
inductive Act where
  /-- `install` puts the slot in the table, under the table's lock, unless
      the table is closed or a suspension has read it (lib.rs:1804-1812, 1865-1896). -/
  | install
  /-- `delete_as` (lib.rs:2414-2417) or `attach_root` (lib.rs:1117) takes the
      slot out of the table. -/
  | deleteRemove
  /-- `retire_later` stops the turn (lib.rs:607), still under the table's
      lock of the caller that took the slot out. -/
  | deleteStop
  /-- The `retire` that `retire_later` spawned after the stop (lib.rs:610)
      signals the groups (lib.rs:568-573). -/
  | deleteSignal
  /-- `delete_as` returns, after `retire_later` (lib.rs:2438-2483). -/
  | deleteReturn
  /-- `Shared::close` for `shutdown` (lib.rs:960) or `shutdown_observed`
      (lib.rs:1011): the table is closed and every slot taken. A table already
      closed hands back nothing (lib.rs:522-524). -/
  | shutdownClose
  /-- `stop_retired` on the slots taken (lib.rs:961, 1016). -/
  | shutdownStop
  /-- `retire` (lib.rs:962), or `terminate_scopes_observed` (lib.rs:1021-1033),
      after the stop. -/
  | shutdownSignal
  /-- `suspend` reads the suspensions of the slots in the table and sets
      `Table::suspending` under one lock, which it then releases
      (lib.rs:973-981). -/
  | suspendSnapshot
  /-- `suspend` requests the suspensions it read (lib.rs:982-984). -/
  | suspendRequest
  /-- `Shared::close` for `suspend` (lib.rs:987), after the requests: every
      slot now in the table is taken. -/
  | suspendClose
  /-- `retire` on the slots taken (lib.rs:995). -/
  | suspendSignal
  /-- One driver poll that reaches the turn branch. The biased select
      checks suspension and stop before polling the turn
      (lib.rs:4149-4160); stopped with its slot gone, it holds the turn
      unpolled until it is aborted (lib.rs:4166-4178, `retired`,
      lib.rs:3742-3745). A retirement stop between turns leaves a permit
      for the idle wait (lib.rs:3793-3834) or the next turn's select,
      whose waiter is registered before the turn exists
      (lib.rs:3840-3842); a suspension requested between turns parks the
      driver (lib.rs:3763-3765). -/
  | step
  deriving DecidableEq, Repr

/-- The endings, the creation and the driver, one case per step above, each
    guarded by the step its code runs before it (`retire_later`,
    crates/agents/src/lib.rs:603-614; `shutdown`, lib.rs:958-963; `suspend`,
    lib.rs:972-996). -/
def apply (s : S) : Act → S
  | .install =>
    if !s.closed && !s.snapshot && !s.installed then { s with installed := true } else s
  | .deleteRemove =>
    if s.installed = true ∧ s.removed = none then { s with removed := some .delete } else s
  | .deleteStop => if s.removed = some .delete then { s with halted := true } else s
  | .deleteSignal =>
    if s.removed = some .delete && s.halted then { s with signalled := true } else s
  | .deleteReturn =>
    if s.removed = some .delete && s.halted then { s with returned := true } else s
  | .shutdownClose =>
    if s.closed then s
    else if s.installed = true ∧ s.removed = none then
      { s with closed := true, removed := some .shutdown }
    else { s with closed := true }
  | .shutdownStop => if s.removed = some .shutdown then { s with halted := true } else s
  | .shutdownSignal =>
    if s.removed = some .shutdown && s.halted then { s with signalled := true } else s
  | .suspendSnapshot =>
    if s.snapshot || s.closed then s
    else { s with snapshot := true, asked := s.installed && decide (s.removed = none) }
  | .suspendRequest => if s.asked then { s with halted := true } else s
  | .suspendClose =>
    if !s.snapshot || s.closed || (s.asked && !s.halted) then s
    else if s.installed = true ∧ s.removed = none then
      { s with closed := true, removed := some .suspend }
    else { s with closed := true }
  | .suspendSignal => if s.removed = some .suspend then { s with signalled := true } else s
  | .step =>
    if !s.installed || s.halted then s
    else { s with duringGrace := s.duringGrace + (if s.signalled then 1 else 0),
                  afterReturn := s.afterReturn + (if s.returned then 1 else 0) }

/-- Proof-side: what every reachable state satisfies. -/
structure Inv (s : S) : Prop where
  signalled_removed : s.signalled = true → s.removed ≠ none
  returned_delete : s.returned = true → s.removed = some .delete ∧ s.halted = true
  delete_halted : s.removed = some .delete → s.signalled = true → s.halted = true
  shutdown_halted : s.removed = some .shutdown → s.signalled = true → s.halted = true
  /-- The fence: what is in the table once a suspension has read it was there
      when it did, and was asked. -/
  fenced : s.snapshot = true → s.installed = true → s.removed = none → s.asked = true
  suspend_snapshot : s.removed = some .suspend → s.snapshot = true
  suspend_asked : s.removed = some .suspend → s.asked = true
  suspend_halted : s.removed = some .suspend → s.halted = true
  grace : s.duringGrace = 0
  after : s.afterReturn = 0

theorem inv_step (s : S) (a : Act) (h : Inv s) : Inv (apply s a) := by
  obtain ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9, h10⟩ := h
  cases hr : s.removed with
  | none => cases a <;> simp only [apply] <;> constructor <;> grind
  | some e => cases e <;> cases a <;> simp only [apply] <;> constructor <;> grind

theorem inv_run (acts : List Act) : Inv (run apply {} acts) :=
  invariant_run apply Inv inv_step acts {} (by constructor <;> simp)

/-- **`turn_stopped_before_signal`.** In every interleaving of the endings
    with the agent's creation and its driver: once the agent's processes are
    signalled, or `delete` has returned, its turn has been told to end. The
    order is not assumed: each ending's steps are the model's, in the order
    of its code. -/
theorem turn_stopped_before_signal (acts : List Act) :
    ((run apply {} acts).signalled = true → (run apply {} acts).halted = true) ∧
    ((run apply {} acts).returned = true → (run apply {} acts).halted = true) := by
  have inv := inv_run acts
  generalize run apply {} acts = s at inv
  obtain ⟨h1, h2, h3, h4, _, _, _, h8, _, _⟩ := inv
  refine ⟨fun hs => ?_, fun hr => (h2 hr).2⟩
  have := h1 hs
  cases hrem : s.removed with
  | none => exact absurd hrem this
  | some e =>
    cases e with
    | delete => exact h3 hrem hs
    | shutdown => exact h4 hrem hs
    | suspend => exact h8 hrem

/-- **`retired_agent_is_silent`.** Once the agent's processes are signalled
    or `delete` returns, no new poll of its driver's select reaches the turn
    branch. A poll already in progress can still have effects. -/
theorem retired_agent_is_silent (acts : List Act) :
    (run apply {} acts).duringGrace = 0 ∧ (run apply {} acts).afterReturn = 0 :=
  ⟨(inv_run acts).grace, (inv_run acts).after⟩

/-- Proof-side: what the checked executions below read off the agent. -/
abbrev view (s : S) : Bool × Bool × Bool × Bool × Nat × Nat :=
  (s.installed, s.halted, s.signalled, s.returned, s.duringGrace, s.afterReturn)

/-- **`endings_reach_their_signal`.** The guards can be met: a delete, a
    shutdown and a suspension each run to their signal (the delete to its
    return too) with the turn stopped and no step counted, however often the
    driver tries. -/
theorem endings_reach_their_signal :
    view (run apply {} [.install, .step, .deleteRemove, .step, .deleteStop, .step,
      .deleteSignal, .step, .deleteReturn, .step]) = (true, true, true, true, 0, 0) ∧
    view (run apply {} [.install, .step, .shutdownClose, .step, .shutdownStop, .step,
      .shutdownSignal, .step]) = (true, true, true, false, 0, 0) ∧
    view (run apply {} [.install, .step, .suspendSnapshot, .step, .suspendRequest, .step,
      .suspendClose, .step, .suspendSignal, .step]) = (true, true, true, false, 0, 0) :=
  ⟨by decide, by decide, by decide⟩

/-- **`late_install_is_refused`.** The execution that was #152: a suspension
    reads the table, an agent's creation completes, the suspension closes the
    table and retires what is in it. The install is refused, so there is no
    agent to signal and none whose turn is polled. Before #155 this execution
    ended with the agent signalled, not told to end, and a step counted. -/
theorem late_install_is_refused :
    view (run apply {} [.suspendSnapshot, .install, .suspendRequest, .suspendClose,
      .suspendSignal, .step]) = (false, false, false, false, 0, 0) := by
  decide

end Bruh.Lifecycle.Retire
