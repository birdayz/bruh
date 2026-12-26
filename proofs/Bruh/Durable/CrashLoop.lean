/-
# Crash loops: the resume bound

RFC 0035, Bounds: "A turn resumed `MaxAttempts` (3) times without a progress
fact ends `Failed: kept crashing` ... With unbounded crashes this still
terminates, because progress facts are finite."

This module proves it: the attempt count is
reset only by progress that shows in the fold (a model step, a tool result, a
turn boundary, or the start of a call that had not started) and by a graceful
hand-off (`Fact::Suspended`), every recovery without either counts one, and
the count is bounded.

Code modelled: `Durable::apply` (`crates/core/src/durable.rs:155-163`, the
`CallsStarted` arm), `Durable::may_resume` (`crates/core/src/durable.rs:225-227`),
`Agent::recover` (`crates/core/src/agent.rs:760-819`), `Agent::replay_continuing`
(`crates/core/src/agent.rs:1211-1275`), `Agent::run_calls` (`crates/core/src/agent.rs:2193-2381`).
-/
import Bruh.Durable.Guarantees

namespace Bruh.Durable

variable {T : Tools}

/-- Proof-side. A step made no progress the fold can see: no new call, no new answer, no
turn boundary, an owed answer still owed (no model step), and no call newly
started; and the executor did not hand the turn over gracefully (no
`Suspended` written). A compaction also resets the count (`Compacted`, in
`Fold`), but no step of the model compacts: what follows is proved for a turn
that is not compacted between the recoveries. Accepting input is not progress (`durable.rs`: "Input,
including the note recovery itself queues, is not"). -/
def NoProgress (s s' : St) : Prop :=
  (∀ c, s'.d.called c = s.d.called c) ∧ (∀ c, s'.d.answer c = s.d.answer c) ∧
  s'.d.working = s.d.working ∧ (s.d.mustAnswer = true → s'.d.mustAnswer = true) ∧
  (∀ c, s'.d.started c = true → s.d.started c = true) ∧
  s'.d.suspends = s.d.suspends

/-- **Only progress resets the count; only a recovery raises it, by one.** A
step that makes no progress leaves the attempt count alone, unless it is an
executor taking the journal, which adds one. -/
theorem no_progress_step (hwf : T.WF) {s s' : St} (h : Reach T s) (st : Step T s s')
    (hw : s.d.working = true) (hn : NoProgress s s') :
    s'.d.attempts
      = s.d.attempts + (if s.v.alive = false ∧ s'.v.alive = true then 1 else 0) := by
  have hi := Reach.inv hwf h
  obtain ⟨hcall, hans, hwk, hmust, hstart, hsus⟩ := hn
  cases st
  case suspend handoff ha hw' =>
    exact absurd (show s.d.suspends + 1 = s.d.suspends from hsus) (by omega)
  case accept ha hp =>
    simp [St.commitT_d, hw, D.run, D.apply, ha]
  case step cs ha hw' hp hm hf =>
    exfalso
    cases cs with
    | nil =>
      have := hmust hm
      simp [St.commitT_d, D.run, D.apply] at this
    | cons c cs =>
      have h1 := hcall c
      have h2 := hf c (by simp)
      simp [St.commitT_d, D.run, D.apply, h2] at h1
  case startGroup g b ha hne hg hf hmix =>
    by_cases hall : g.all s.d.started = true
    · simp [St.commitT_d, D.run, D.apply, hall, ha]
    · exfalso
      apply hall
      rw [List.all_eq_true]
      intro x hx
      have := hstart x
      simp [St.commitT_d, D.run, D.apply, hx] at this
      exact this
  case commitResult c k ha hf hall hr =>
    exfalso
    have h1 := hans c
    have h2 := (hi.fp c hf).2.1
    simp [St.commitT_d, D.run, D.apply, h2] at h1
  case endTurn ha hw' hp hm =>
    exfalso
    simp [St.commitT_d, D.run, D.apply, hw] at hwk
  case stop ids o ha hw' hi' =>
    exfalso
    simp [St.commitT_d, D.run, D.apply, hw] at hwk
  case recoverIdle ha hw' =>
    rw [hw] at hw'
    exact absurd hw' (by simp)
  case recoverFail ids ha hw' hn' hi' =>
    exfalso
    simp [St.commit, D.run, D.apply, hw] at hwk
  case recoverEnd ha hw' hn' hp hm =>
    exfalso
    simp [St.commit, D.run, D.apply, hw] at hwk
  case recoverContinue lost ha hw' hn' hc hl =>
    have hnil : lost = [] := by
      cases lost with
      | nil => rfl
      | cons x xs =>
        exfalso
        have h1 := hans x
        have h2 := ((hl x).mp (by simp)).2.1
        simp [St.commit, D.run, D.apply, h2] at h1
    subst hnil
    simp [St.commit, D.run, D.apply, ha, Vol.restored]
  all_goals first | (simp_all; done) | (cases hal : s.v.alive <;> simp_all [Vol.dead])

/-- Proof-side. A stretch of execution without progress, with `k` recoveries in it. -/
inductive Stalled (T : Tools) : Nat → St → St → Prop
  | refl (s : St) : Stalled T 0 s s
  | quiet {k : Nat} {s s1 s2 : St} : Step T s s1 → NoProgress s s1 →
      ¬ (s.v.alive = false ∧ s1.v.alive = true) → Stalled T k s1 s2 → Stalled T k s s2
  | resume {k : Nat} {s s1 s2 : St} : Step T s s1 → NoProgress s s1 →
      s.v.alive = false → s1.v.alive = true → Stalled T k s1 s2 → Stalled T (k + 1) s s2

/-- Without progress, the attempt count is the number of recoveries. -/
theorem stalled_attempts (hwf : T.WF) {k : Nat} {s s' : St} (r : Stalled T k s s')
    (h : Reach T s) (hw : s.d.working = true) :
    s'.d.attempts = s.d.attempts + k ∧ s'.d.working = true ∧ Reach T s' := by
  induction r with
  | refl s => exact ⟨by simp, hw, h⟩
  | quiet st hn hq _ ih =>
    have hw1 := hn.2.2.1
    have key := no_progress_step hwf h st hw hn
    simp only [hq, ↓reduceIte, Nat.add_zero] at key
    have := ih (Reach.step h st) (by rw [hw1]; exact hw)
    rw [key] at this
    exact this
  | resume st hn hd ha _ ih =>
    have hw1 := hn.2.2.1
    have key := no_progress_step hwf h st hw hn
    simp only [hd, ha, and_self, ↓reduceIte] at key
    have := ih (Reach.step h st) (by rw [hw1]; exact hw)
    refine ⟨?_, this.2⟩
    have := this.1
    omega

/-- **The resume bound.** A turn is recovered at most `MAX_ATTEMPTS` times
without progress: in any stretch of execution with no model step, no tool
result, no turn boundary, no call newly started and no graceful hand-off, the
number of recoveries plus the count the stretch began with is at most
`MAX_ATTEMPTS`. Whatever the executor does in between, including running calls
again, does not matter. A graceful hand-off is not counted: a turn survives any
number of them. -/
theorem crash_loop_bounded (hwf : T.WF) {k : Nat} {s s' : St} (r : Stalled T k s s')
    (h : Reach T s) (hw : s.d.working = true) : s.d.attempts + k ≤ maxAttempts := by
  obtain ⟨he, _, hr⟩ := stalled_attempts hwf r h hw
  have := attempts_bounded hwf hr
  omega

/-- **Then it fails.** Once the count is exhausted, the executor that takes the
journal ends the turn. -/
theorem exhausted_recovery_fails {s s' : St} (st : Step T s s') (hd : s.v.alive = false)
    (ha : s'.v.alive = true) (hw : s.d.working = true) (hn : maxAttempts ≤ s.d.attempts) :
    s'.d.working = false := by
  cases st <;> simp_all [St.commit, D.run, D.apply, Vol.restored]
  all_goals omega

/-- **A graceful hand-off is not an attempt.** A step that writes `Suspended`
is the hand-off of a running turn: it leaves the turn running, the executor
gone, and the attempt count at zero, whatever it was. So the executor that
takes the journal next resumes it as attempt one, and a turn survives any
number of graceful hand-offs. -/
theorem graceful_handoff_resets_attempts {s s' : St} (st : Step T s s')
    (hs : s'.d.suspends = s.d.suspends + 1) :
    s'.d.attempts = 0 ∧ s'.d.working = true ∧ s'.v.alive = false := by
  cases st
  case suspend handoff ha hw => exact ⟨rfl, hw, rfl⟩
  case accept ha hp =>
    exfalso
    cases hw : s.d.working <;> simp [St.commitT_d, D.run, D.apply, hw] at hs
  all_goals
    exfalso
    first
      | (simp [St.commitT_d, St.commit, D.run, D.apply] at hs; done)
      | (simp [St.commitT_d, St.commit, D.run, D.apply] at hs; omega)
      | omega

end Bruh.Durable
