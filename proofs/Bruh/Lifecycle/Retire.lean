/-
  Bruh.Lifecycle.Retire — what a deleted agent still does.

  `Agents::delete_as` (crates/agents/src/lib.rs:2037-2106) removes the agent
  from the table and hands its slot to `retire_later` (lib.rs:509-519). `retire`
  (lib.rs:481-505) first gives the agent's process groups their grace *while its
  driver keeps polling the turn* (lib.rs:485-490), and only then closes its
  operations and aborts the driver (lib.rs:491-496).

  * `code_deleted_agent_acts` (refuted property, reproduced): in that grace a
    call whose process was signalled returns, and the deleted agent takes
    another model step and runs another tool.
  * `fixed_deleted_agent_is_silent`: stopping the turn in the same critical
    section that removes the slot (what `Agents::shutdown_observed` already
    does with `slot.stop.notify_one()`, lib.rs:874-876) makes every later step
    impossible.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Retire

open Bruh.Lifecycle

/-- One agent being deleted (`retire`, crates/agents/src/lib.rs:481-505). -/
structure S where
  /-- The slot left the table: `delete` returned to its caller. -/
  deleted : Bool := false
  /-- The driver still polls the agent's turn (`agent.run_pending`, lib.rs:3435). -/
  polled : Bool := true
  /-- `retire` signalled the agent's process groups (lib.rs:485-490). -/
  signalled : Bool := false
  /-- Ghost: model steps and tool calls the agent made after `deleted`. -/
  lateSteps : Nat := 0
  deriving DecidableEq, Repr

/-- The steps of a deletion and of the agent's driver: `delete_as`
    (crates/agents/src/lib.rs:2037-2106), `retire` (lib.rs:481-505), the
    driver's select (lib.rs:3428-3436). -/
inductive Act where
  /-- `delete_as`: the slot is removed under the table lock. -/
  | delete
  /-- `retire`: `scope.terminate(grace)` signals the groups and waits. -/
  | signal
  /-- The turn makes progress: a tool returns, the model is asked again, a
      tool runs. -/
  | step
  /-- `retire`: `operations.close()` and `driver.abort()` after the grace. -/
  | abort
  deriving DecidableEq, Repr

/-- The code: the turn is polled until `retire` aborts the driver
    (crates/agents/src/lib.rs:485-496). -/
def applyCode (s : S) : Act → S
  | .delete => { s with deleted := true }
  | .signal => if s.deleted then { s with signalled := true } else s
  | .step => if s.polled then { s with lateSteps := s.lateSteps + (if s.deleted then 1 else 0) } else s
  | .abort => if s.signalled then { s with polled := false } else s

/-- **`code_deleted_agent_acts`.** `delete` returns; `retire` signals the
    groups; the killed call returns to the turn, which goes on. One late step
    is a provider request, a journaled result, a tool that ran. -/
theorem code_deleted_agent_acts :
    (run applyCode {} [.delete, .signal, .step]).lateSteps = 1 := by
  decide

/-- The repair: `delete` also stops the turn (the driver's biased select takes
    the stop before it polls the turn again, crates/agents/src/lib.rs:3428-3436;
    `shutdown_observed` already does this, lib.rs:874-876). -/
def applyFixed (s : S) : Act → S
  | .delete => { s with deleted := true, polled := false }
  | .signal => if s.deleted then { s with signalled := true } else s
  | .step => if s.polled then { s with lateSteps := s.lateSteps + (if s.deleted then 1 else 0) } else s
  | .abort => if s.signalled then { s with polled := false } else s

/-- **`fixed_deleted_agent_is_silent`.** With the repair a deleted agent
    takes no step, in any interleaving. -/
theorem fixed_deleted_agent_is_silent (acts : List Act) :
    (run applyFixed {} acts).lateSteps = 0 := by
  have inv := invariant_run applyFixed
    (fun s => s.lateSteps = 0 ∧ (s.deleted = true → s.polled = false))
    (by
      intro s a ⟨h1, h2⟩
      cases a with
      | delete => exact ⟨h1, fun _ => rfl⟩
      | signal => simp only [applyFixed]; split <;> exact ⟨h1, h2⟩
      | step =>
        simp only [applyFixed]
        split
        · rename_i hp
          refine ⟨?_, h2⟩
          cases hd : s.deleted with
          | false => simp [h1]
          | true => have := h2 hd; rw [this] at hp; exact absurd hp (by simp)
        · exact ⟨h1, h2⟩
      | abort => simp only [applyFixed]; split <;> simp_all)
    acts {} ⟨rfl, by simp⟩
  exact inv.1

end Bruh.Lifecycle.Retire
