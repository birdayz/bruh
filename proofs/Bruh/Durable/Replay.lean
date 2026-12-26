/-
# Replay is idempotent

Recovery writes to the journal (the attempt, the results it invents). If the
executor exits again before anything else is written, the next recovery reads
a journal that already holds those records. This module shows it then invents
nothing more: the conversation a second recovery leaves is the one the first
left, and it runs the same calls again. Only the attempt count moves.

Code modelled: `Agent::replay_continuing` (`crates/core/src/agent.rs:1211-1275`),
`Agent::replay_ending` (`crates/core/src/agent.rs:1163-1205`), `Recover::of`
(`crates/core/src/durable.rs:246-253`).
-/
import Bruh.Durable.Machine

namespace Bruh.Durable

variable {T : Tools}

/-- The calls `replay_continuing` answers as lost in a journal folding to `d`,
with the spools `sp` beside it: open, and lost by `Recover::of`
(`crates/core/src/agent.rs:1251-1263`). -/
def IsLost (T : Tools) (d : D) (sp : Id → Spool) (lost : List Id) : Prop :=
  ∀ c, c ∈ lost ↔ (d.called c = true ∧ d.answer c = none ∧ lostNow T d sp c = true)

/-- The batch `replay_continuing` commits (`crates/core/src/agent.rs:1271-1273`). -/
def resumeBatch (d : D) (lost : List Id) : List Rec :=
  [.fact (.resumed (d.attempts + 1)), .results lost .lost]

/-- **A second recovery answers nothing more and runs the same calls again.**
Let a recovery of a journal folding to `d` answer `lost`, and let the next
recovery, of the journal with the first one's batch, answer `lost'`; in
between no spool appeared or went (nothing was started, nothing collected).
Then `lost'` is empty, its batch changes no answer, and the calls to run again
are the same as the first time. -/
theorem recover_twice (d : D) (sp sp' : Id → Spool) (lost lost' : List Id)
    (h : IsLost T d sp lost) (hsp : ∀ c, sp' c = .none ↔ sp c = .none)
    (h' : IsLost T (d.run (resumeBatch d lost)) sp' lost') :
    lost' = [] ∧
    (∀ c, ((d.run (resumeBatch d lost)).run
        (resumeBatch (d.run (resumeBatch d lost)) lost')).answer c
      = (d.run (resumeBatch d lost)).answer c) ∧
    (∀ c, rerun T (d.run (resumeBatch d lost)) sp' c = rerun T d sp c) := by
  have hsame : ∀ c, lostNow T (d.run (resumeBatch d lost)) sp' c = lostNow T d sp c := by
    intro c
    have hd : decide (sp' c = Spool.none) = decide (sp c = Spool.none) :=
      decide_eq_decide.mpr (hsp c)
    show lostNow T (d.run (resumeBatch d lost)) sp' c = lostNow T d sp c
    unfold lostNow
    rw [hd]
    rfl
  have hnil : lost' = [] := by
    cases lost' with
    | nil => rfl
    | cons x xs =>
      exfalso
      have hx := (h' x).mp (by simp)
      rw [hsame] at hx
      have hxl := h x
      simp only [resumeBatch, D.run, List.foldl, D.apply] at hx
      grind
  subst hnil
  refine ⟨rfl, ?_, ?_⟩
  · intro c
    simp [resumeBatch, D.run, D.apply]
  · intro c
    have hc := h c
    simp only [rerun, hsame]
    simp only [resumeBatch, D.run, List.foldl, D.apply]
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
