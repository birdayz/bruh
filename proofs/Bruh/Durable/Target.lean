/-
# Where the call ran: at-most-once needs a stable effect class

`Step.inv` assumes `Stable eff`: the catalog reports the same effect class for
a call when it runs and when it is recovered. The code does not guarantee it.
`Routed::effect` (`crates/computers/src/lib.rs:1453-1458`) answers for the
agent's *current* attachment, an attached agent's `bash` being effectful and a
local one detached, and "Attachment lives in the session's process. Nothing
about it is persisted" (`docs/specs/computers.md`). After an exit the agent is
on `local` again, so `Agent::replay_continuing`
(`crates/core/src/agent.rs:1150`) classifies a call that ran on the attached
computer as a local supervised command: it has no spool, "no spool" is read as
"never started" (`crates/core/src/spool.rs:14-15`), and the command is started on the
controller.

This module shows the execution in the model. It is reproduced against the code
in the report (finding F1).
-/
import Bruh.Durable.Safety

namespace Bruh.Durable

variable {eff : Bool → Id → Effect}

/-- Without a stable effect class the invariant's assumption fails. -/
theorem not_stable (c : Id) (hr : eff true c = .effectful) (hl : eff false c = .detached) :
    ¬ Stable eff := by
  intro h
  have := h true c
  rw [hr, hl] at this
  exact absurd this (by decide)

/-- **At-most-once fails across an attachment.** Let `c` be a call whose tool
is effectful while the agent is attached to a computer and detached when it is
not (`bash`). There is an execution in which `c` is started on the attached
computer, the executor exits, and the next executor, attached to nothing,
starts `c` again as a supervised command on the controller: two starts, one of
them remote, and the journal names `c` in `CallsStarted` before both. -/
theorem ran_there_then_here (c : Id) (hr : eff true c = .effectful)
    (hl : eff false c = .detached) :
    ∃ s, Reach eff s ∧ s.w.runs c = 2 ∧ s.w.remote c = 1 ∧ s.v.att = false ∧
      s.w.spool c = .running ∧ s.d.answer c = none := by
  have hne : eff false c ≠ .effectful := by rw [hl]; decide
  have hnd : eff true c ≠ .detached := by rw [hr]; decide
  -- the agent attaches a computer, takes input, and the model asks for `c`
  have r0 := Reach.step (Reach.init (eff := eff))
    (Step.attach _ true rfl (by simp [St.init, Vol.fresh]))
  have r1 := Reach.step r0
    (Step.accept _ rfl (by simp [St.init, D.init, D.noPending]))
  have r2 := Reach.step r1
    (Step.step _ [c] rfl (by simp [St.init, St.commit, D.init, D.run, D.apply])
      (by simp [St.init, St.commit, D.init, D.run, D.apply, D.noPending])
      (by simp [St.init, St.commit, D.init, D.run, D.apply])
      (by simp [St.init, St.commit, D.init, D.run, D.apply]))
  -- `CallsStarted`, then the call runs on the attached computer
  have r3 := Reach.step r2
    (Step.startGroup _ [c] rfl (by simp) (by simp) (by simp [St.init, St.commit, Vol.fresh]))
  have r4 := Reach.step r3
    (Step.launch _ c rfl (by simp) (by simp [St.init, St.commit, Vol.fresh])
      (by simpa [St.init, St.commit, Vol.fresh] using hnd))
  -- the executor exits; the next one is attached to nothing
  have r5 := Reach.step r4 (Step.crash _ false rfl)
  have r6 := Reach.step r5
    (Step.recoverContinue _ [] rfl
      (by simp [St.init, St.commit, D.init, D.run, D.apply])
      (by simp [St.init, St.commit, D.init, D.run, D.apply, maxAttempts])
      (by simp [St.init, St.commit, D.init, D.run, D.apply, D.noPending])
      (by
        intro x
        constructor
        · intro h; cases h
        · intro hx
          have hx1 := hx.1
          have hx4 := hx.2.2.2
          simp [St.init, St.commit, D.init, D.run, D.apply] at hx1
          subst hx1
          exact absurd hx4 hne))
  -- recovery runs the call again: `bash` is detached now, and has no spool
  have r7 := Reach.step r6
    (Step.startGroup _ [c] rfl (by simp)
      (by simp [St.init, St.commit, D.init, D.run, D.apply, Vol.fresh, rerun, hne])
      (by simp [Vol.fresh]))
  have r8 := Reach.step r7
    (Step.spawn _ c rfl (by simp) (by simp [Vol.fresh])
      (by simpa [Vol.fresh] using hl)
      (by simp [St.init, St.commit, exitSpools]))
  refine ⟨_, r8, ?_⟩
  simp [St.init, St.commit, D.init, D.run, D.apply, Vol.fresh]

end Bruh.Durable
