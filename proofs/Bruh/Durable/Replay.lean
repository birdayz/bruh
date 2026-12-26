/-
# Replay is idempotent

Recovery writes to the journal (the attempt, the results it invents). If the
executor exits again before anything else is written, the next recovery reads
a journal that already holds those records. This module shows it then invents
nothing more: the conversation a second recovery leaves is the one the first
left, and it runs the same calls again. Only the attempt count moves.

Code modelled:

* `crates/core/src/agent.rs:1121-1172`  `Agent::replay_continuing`
* `crates/core/src/agent.rs:1073-1115`  `Agent::replay_ending`
-/
import Bruh.Durable.Machine

namespace Bruh.Durable

variable {eff : Bool → Id → Effect}

/-- The calls `replay_continuing` answers as lost in a journal folding to `d`:
open, started, effectful (`crates/core/src/agent.rs:1149-1160`). -/
def IsLost (eff : Bool → Id → Effect) (d : D) (lost : List Id) : Prop :=
  ∀ c, c ∈ lost ↔ (d.called c = true ∧ d.answer c = none ∧ d.started c = true
    ∧ eff false c = .effectful)

/-- The batch `replay_continuing` commits (`crates/core/src/agent.rs:1167-1170`). -/
def resumeBatch (d : D) (lost : List Id) : List Rec :=
  [.fact (.resumed (d.attempts + 1)), .results lost .lost]

/-- **A second recovery answers nothing more and runs the same calls again.**
Let a recovery of a journal folding to `d` answer `lost`, and let the next
recovery, of the journal with the first one's batch, answer `lost'`. Then
`lost'` is empty, its batch changes no answer, and the calls to run again are
the same as the first time. -/
theorem recover_twice (d : D) (lost lost' : List Id) (h : IsLost eff d lost)
    (h' : IsLost eff (d.run (resumeBatch d lost)) lost') :
    lost' = [] ∧
    (∀ c, ((d.run (resumeBatch d lost)).run
        (resumeBatch (d.run (resumeBatch d lost)) lost')).answer c
      = (d.run (resumeBatch d lost)).answer c) ∧
    (∀ c, rerun eff (d.run (resumeBatch d lost)) c = rerun eff d c) := by
  have hnil : lost' = [] := by
    cases lost' with
    | nil => rfl
    | cons x xs =>
      exfalso
      have hx := (h' x).mp (by simp)
      simp only [resumeBatch, D.run, List.foldl, D.apply] at hx
      have hxl := h x
      grind
  subst hnil
  refine ⟨rfl, ?_, ?_⟩
  · intro c
    simp [resumeBatch, D.run, D.apply]
  · intro c
    have hc := h c
    simp only [resumeBatch, D.run, List.foldl, D.apply, rerun]
    by_cases hm : c ∈ lost
    · have := hc.mp hm
      simp [hm, this]
    · simp [hm]

/-- **A replay that ends the turn leaves nothing for the next one.** After
`replay_ending` (a plain `resume`, or a recovery that gave up) the journal
folds to no running turn and complete history, so replaying it again repairs
nothing and writes nothing. -/
theorem replay_ending_settles (d : D) (ids : List Id) (o : Outcome)
    (h : ∀ c, c ∈ ids ↔ (d.called c = true ∧ d.answer c = none)) :
    (d.run [.results ids .interrupted, .fact (.turnEnded o)]).working = false ∧
    (d.run [.results ids .interrupted, .fact (.turnEnded o)]).noPending := by
  refine ⟨by simp [D.run, D.apply], ?_⟩
  intro c hc
  have := h c
  simp only [D.run, List.foldl, D.apply] at hc ⊢
  grind

end Bruh.Durable
