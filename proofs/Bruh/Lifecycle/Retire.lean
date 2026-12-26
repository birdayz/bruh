/-
  Bruh.Lifecycle.Retire — what an agent that is being ended still does.

  An agent ends when it is deleted (`Agents::delete_as`,
  crates/agents/src/lib.rs:2091-2160), when its table is given another root
  (`attach_root`, lib.rs:985-1024), shut down (`Agents::shutdown`,
  lib.rs:840-845; `shutdown_observed`, lib.rs:882-927) or suspended for the
  next executor (`Agents::suspend`, lib.rs:854-876). Each takes the slot out
  of the table and has `retire` (lib.rs:482-506) give the agent's process
  groups their grace while its calls still run to reap them.

  The model has each ending's steps in the order of its code, each step
  guarded by the one before it, the agent's driver, and the creation of the
  agent, which can race a suspension.

  * `turn_stopped_before_signal`, `retired_agent_is_silent`: an agent ended
    by a delete, a change of root or a shutdown, or by a suspension that
    found it in the table, was told to end its turn before its processes
    were signalled and before `delete` returned, and its turn takes no step
    after either.
  * `suspend_retires_an_agent_it_did_not_ask` (refuted property, #152): a
    suspension asks the agents in the table when it starts and retires the
    ones in the table when it closes it. An agent installed in between is
    signalled with its turn still polled.

  Before the fix for #117 a delete and a shutdown told the turn nothing: it
  was polled until `retire` aborted its driver after the grace, so a call
  whose process was signalled returned to a turn that asked the model again
  and ran another tool. The code's tests for the fix are
  `a_deleted_agent_takes_no_further_step` and
  `a_shut_down_agent_takes_no_further_step`
  (crates/agents/src/tests/lifecycle.rs:564-572).

  What a step is. One poll of the turn's future by its driver, atomic here.
  A poll already running on another thread when the turn is told to end began
  before that, and is ordered before it here: it runs to its next await, and
  that can be after `delete` has returned. The agent's operations are not the
  turn: the workers of its calls keep running through the grace, which is how
  their processes are reaped, and a script among them goes on until `retire`
  closes the operation table (lib.rs:492-497).
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Retire

open Bruh.Lifecycle

/-- Which ending took the agent's slot out of the table: `delete_as` or
    `attach_root` (crates/agents/src/lib.rs:2128-2131, 997), `shutdown` or
    `shutdown_observed` (lib.rs:842, 891), `suspend` (lib.rs:867). -/
inductive Ending where
  | delete | shutdown | suspend
  deriving DecidableEq, Repr

/-- One agent and the endings of its table (`retire`,
    crates/agents/src/lib.rs:482-506; `drive`, lib.rs:3106-3672). -/
structure S where
  /-- Its slot is, or was, in the table (`install`, lib.rs:1623-1716). -/
  installed : Bool := false
  /-- `Shared::closed` (lib.rs:451-463): nothing more is installed. -/
  closed : Bool := false
  /-- The ending that took its slot out of the table, once one has. -/
  removed : Option Ending := none
  /-- A suspension read the table (lib.rs:855-863). -/
  snapshot : Bool := false
  /-- This agent's suspension was in what it read. -/
  asked : Bool := false
  /-- Its turn was told to end: the stop of `stop_retired` (lib.rs:512-516),
      or its suspension was requested (lib.rs:864-866). -/
  halted : Bool := false
  /-- Its process groups were signalled (`retire`, lib.rs:486-491;
      `shutdown_observed`, lib.rs:901-913). -/
  signalled : Bool := false
  /-- `delete_as` returned to its caller (lib.rs:2156-2159). -/
  returned : Bool := false
  /-- Ghost: steps the turn took after its processes were signalled. -/
  duringGrace : Nat := 0
  /-- Ghost: steps the turn took after `delete` returned. -/
  afterReturn : Nat := 0
  deriving DecidableEq, Repr

/-- The steps of the endings (`delete_as`, crates/agents/src/lib.rs:2091-2160;
    `shutdown`, lib.rs:840-845; `suspend`, lib.rs:854-876), of the agent's
    creation and of its driver (lib.rs:3492-3523). -/
inductive Act where
  /-- `install` puts the slot in the table, under the table's lock, unless
      the table is closed (lib.rs:1633-1640, 1685-1712). -/
  | install
  /-- `delete_as` (lib.rs:2128-2131) or `attach_root` (lib.rs:997) takes the
      slot out of the table. -/
  | deleteRemove
  /-- `retire_later` stops the turn (lib.rs:525), still under the table's
      lock of the caller that took the slot out. -/
  | deleteStop
  /-- The `retire` that `retire_later` spawned after the stop (lib.rs:528)
      signals the groups (lib.rs:486-491). -/
  | deleteSignal
  /-- `delete_as` returns, after `retire_later` (lib.rs:2150-2159). -/
  | deleteReturn
  /-- `Shared::close` for `shutdown` (lib.rs:842) or `shutdown_observed`
      (lib.rs:891): the table is closed and every slot taken. A table already
      closed hands back nothing (lib.rs:453-455). -/
  | shutdownClose
  /-- `stop_retired` on the slots taken (lib.rs:843, 896). -/
  | shutdownStop
  /-- `retire` (lib.rs:844), or `terminate_scopes_observed` (lib.rs:901-913),
      after the stop. -/
  | shutdownSignal
  /-- `suspend` reads the suspensions of the slots in the table and releases
      the table's lock (lib.rs:855-863). -/
  | suspendSnapshot
  /-- `suspend` requests the suspensions it read (lib.rs:864-866). -/
  | suspendRequest
  /-- `Shared::close` for `suspend` (lib.rs:867), after the requests: every
      slot now in the table is taken. -/
  | suspendClose
  /-- `retire` on the slots taken (lib.rs:875). -/
  | suspendSignal
  /-- The driver polls the turn: a tool's result is recorded, the model is
      asked again, a tool is started. It polls the turn only in its select,
      which is biased and takes the suspension request and the stop first
      (lib.rs:3492-3503); stopped with its slot gone, it holds the turn
      unpolled until it is aborted (lib.rs:3509-3521, `retired`,
      lib.rs:3100-3103). A stop that arrives between turns is kept as a
      permit and taken by the idle wait (lib.rs:3157-3186) or by the next
      turn's select, whose waiter is registered before the turn exists
      (lib.rs:3196-3198); a suspension requested between turns parks the
      driver (lib.rs:3121-3123). -/
  | step
  deriving DecidableEq, Repr

/-- The endings, the creation and the driver, one case per step above, each
    guarded by the step its code runs before it (`retire_later`,
    crates/agents/src/lib.rs:521-532; `shutdown`, lib.rs:840-845; `suspend`,
    lib.rs:854-876). -/
def apply (s : S) : Act → S
  | .install => if !s.closed && !s.installed then { s with installed := true } else s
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

/-- Proof-side: the agent was not installed behind a suspension's back: the
    suspension that took its slot had found it in the table. -/
def Asked (s : S) : Prop := s.removed = some .suspend → s.asked = true

/-- Proof-side: what every reachable state satisfies. -/
structure Inv (s : S) : Prop where
  signalled_removed : s.signalled = true → s.removed ≠ none
  returned_delete : s.returned = true → s.removed = some .delete ∧ s.halted = true
  delete_halted : s.removed = some .delete → s.signalled = true → s.halted = true
  shutdown_halted : s.removed = some .shutdown → s.signalled = true → s.halted = true
  suspend_halted : s.removed = some .suspend → s.asked = true → s.halted = true
  grace : 0 < s.duringGrace → s.removed = some .suspend ∧ s.asked = false
  after : s.afterReturn = 0

theorem inv_step (s : S) (a : Act) (h : Inv s) : Inv (apply s a) := by
  obtain ⟨h1, h2, h3, h4, h5, h6, h7⟩ := h
  cases hr : s.removed with
  | none => cases a <;> simp only [apply] <;> constructor <;> grind
  | some e => cases e <;> cases a <;> simp only [apply] <;> constructor <;> grind

theorem inv_run (acts : List Act) : Inv (run apply {} acts) :=
  invariant_run apply Inv inv_step acts {} (by constructor <;> simp)

/-- **`turn_stopped_before_signal`.** In every interleaving of the endings
    with the agent's creation and its driver: once the agent's processes are
    signalled, or `delete` has returned, its turn has been told to end,
    unless a suspension took an agent it had not found in the table. The
    order is not assumed: each ending's steps are the model's, in the order
    of its code. -/
theorem turn_stopped_before_signal (acts : List Act) (ha : Asked (run apply {} acts)) :
    ((run apply {} acts).signalled = true → (run apply {} acts).halted = true) ∧
    ((run apply {} acts).returned = true → (run apply {} acts).halted = true) := by
  have inv := inv_run acts
  generalize run apply {} acts = s at ha inv
  obtain ⟨h1, h2, h3, h4, h5, h6, h7⟩ := inv
  unfold Asked at ha
  refine ⟨fun hs => ?_, fun hr => (h2 hr).2⟩
  have := h1 hs
  cases hrem : s.removed with
  | none => exact absurd hrem this
  | some e =>
    cases e with
    | delete => exact h3 hrem hs
    | shutdown => exact h4 hrem hs
    | suspend => exact h5 hrem (ha hrem)

/-- **`retired_agent_is_silent`.** Under the same condition the turn takes no
    step once the agent's processes are signalled, and none once `delete` has
    returned: a call whose process was killed cannot hand its result to a
    turn that asks the model again. The second half needs no condition. -/
theorem retired_agent_is_silent (acts : List Act) :
    (Asked (run apply {} acts) → (run apply {} acts).duringGrace = 0) ∧
    (run apply {} acts).afterReturn = 0 := by
  have inv := inv_run acts
  generalize run apply {} acts = s at inv
  obtain ⟨h1, h2, h3, h4, h5, h6, h7⟩ := inv
  refine ⟨fun ha => ?_, h7⟩
  unfold Asked at ha
  cases hd : s.duringGrace with
  | zero => rfl
  | succ n =>
    have := h6 (by omega)
    have := ha this.1
    simp_all

/-- Proof-side: what the checked executions below read off the agent. -/
abbrev view (s : S) : Bool × Bool × Bool × Nat × Nat :=
  (s.halted, s.signalled, s.returned, s.duringGrace, s.afterReturn)

/-- **`endings_reach_their_signal`.** The guards can be met: a delete, a
    shutdown and a suspension each run to their signal (the delete to its
    return too) with the turn stopped and no step counted, however often the
    driver tries. -/
theorem endings_reach_their_signal :
    view (run apply {} [.install, .step, .deleteRemove, .step, .deleteStop, .step,
      .deleteSignal, .step, .deleteReturn, .step]) = (true, true, true, 0, 0) ∧
    view (run apply {} [.install, .step, .shutdownClose, .step, .shutdownStop, .step,
      .shutdownSignal, .step]) = (true, true, false, 0, 0) ∧
    view (run apply {} [.install, .step, .suspendSnapshot, .step, .suspendRequest, .step,
      .suspendClose, .step, .suspendSignal, .step]) = (true, true, false, 0, 0) :=
  ⟨by decide, by decide, by decide⟩

/-- **`suspend_retires_an_agent_it_did_not_ask`** (#152). A suspension reads
    the table; an agent is installed, which only needs the table not to be
    closed yet; the suspension closes the table and retires what is in it.
    The new agent's processes are signalled and nothing told its turn to end:
    the driver polls it, once here, until `retire` aborts it after the grace. -/
theorem suspend_retires_an_agent_it_did_not_ask :
    view (run apply {} [.suspendSnapshot, .install, .suspendRequest, .suspendClose,
      .suspendSignal, .step]) = (false, true, false, 1, 0) := by
  decide

end Bruh.Lifecycle.Retire
