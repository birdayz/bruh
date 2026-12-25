/-
# Crash loops: when the resume bound holds, and when it does not

RFC 0035, Bounds: "A turn resumed `MaxAttempts` (3) times without a progress
fact ends `Failed: kept crashing` ... With unbounded crashes this still
terminates, because progress facts are finite."

* `provider_crash_loop_bounded`: true when the executor keeps dying in the
  provider request: nothing is written between two recoveries but `Resumed`.
* `rerun_crash_loop_unbounded`: false when it keeps dying in a call that
  recovery runs again. The rerun commits `CallsStarted` again
  (`Agent::run_calls`, `crates/core/src/agent.rs:2092-2095`), and
  `Durable::apply` resets the attempt count on `CallsStarted`
  (`crates/core/src/durable.rs:139-142`), so every recovery is attempt 1.
-/
import Bruh.Durable.Safety

namespace Bruh.Durable

variable {eff : Bool → Id → Effect}

/-! ## Bounded: dying in the provider request -/

/-- Proof-side. No executor, a running turn, complete history, an answer owed: the turn
was cut off while the provider request was in flight. -/
def Sampling (s : St) : Prop :=
  s.v.alive = false ∧ s.d.working = true ∧ s.d.noPending ∧ s.d.mustAnswer = true

/-- Proof-side. One restart with nothing done: an executor takes the journal (`s → s1`)
and exits before anything else happens. -/
def Restart (eff : Bool → Id → Effect) (s s2 : St) : Prop :=
  ∃ s1 b, Step eff s s1 ∧ s1.v.alive = true ∧
    s2 = { s1 with v := Vol.dead, w := { s1.w with spool := exitSpools b s1.w.spool } }

/-- Proof-side. `k` such restarts in a row. -/
inductive Restarts (eff : Bool → Id → Effect) : Nat → St → St → Prop
  | zero (s : St) : Restarts eff 0 s s
  | succ {k : Nat} {s s1 s2 : St} : Restart eff s s1 → Restarts eff k s1 s2 → Restarts eff (k + 1) s s2

/-- Taking a turn cut off in the provider request counts one attempt and
changes nothing else. -/
theorem sampling_resume {s s' : St} (st : Step eff s s') (hs : Sampling s)
    (ha : s'.v.alive = true) (hn : s.d.attempts < maxAttempts) :
    s'.d.attempts = s.d.attempts + 1 ∧ s'.d.working = true ∧ s'.d.noPending ∧
      s'.d.mustAnswer = true := by
  obtain ⟨hd, hw, hp, hm⟩ := hs
  cases st
  case recoverContinue lost _ _ _ _ hl =>
    have hnil : lost = [] := by
      cases lost with
      | nil => rfl
      | cons x xs =>
        have := (hl x).mp (by simp)
        exact absurd this.2.1 (hp x this.1)
    subst hnil
    simp_all [St.commit, D.run, D.apply, D.noPending]
  all_goals simp_all [St.commit, D.run, D.apply, Vol.fresh, D.noPending]
  all_goals omega

/-- Once the count is exhausted, taking the turn fails it. -/
theorem sampling_give_up {s s' : St} (st : Step eff s s') (hs : Sampling s)
    (ha : s'.v.alive = true) (hn : maxAttempts ≤ s.d.attempts) : s'.d.working = false := by
  obtain ⟨hd, hw, hp, hm⟩ := hs
  cases st
  all_goals simp_all [St.commit, D.run, D.apply, Vol.fresh, D.noPending]
  all_goals omega

/-- A journal with no running turn is not made working by a restart. -/
theorem idle_restart {s s2 : St} (r : Restart eff s s2) (hd : s.v.alive = false)
    (hw : s.d.working = false) : s2.v.alive = false ∧ s2.d.working = false := by
  obtain ⟨s1, b, st, ha, rfl⟩ := r
  refine ⟨rfl, ?_⟩
  cases st
  all_goals simp_all [Vol.fresh]

theorem idle_restarts {k : Nat} {s s' : St} (r : Restarts eff k s s') (hd : s.v.alive = false)
    (hw : s.d.working = false) : s'.d.working = false := by
  induction r with
  | zero s => exact hw
  | succ r _ ih =>
    obtain ⟨hd1, hw1⟩ := idle_restart r hd hw
    exact ih hd1 hw1

/-- **The resume bound, where it holds.** If the executor dies in the provider
request every time, the turn is still running after `k` restarts only if `k`
fits in what is left of `MAX_ATTEMPTS`, and each restart counted one attempt.
So after `MAX_ATTEMPTS` such restarts the next one fails the turn. -/
theorem provider_crash_loop_bounded {k : Nat} {s s' : St} (r : Restarts eff k s s')
    (hs : Sampling s) (hb : s.d.attempts ≤ maxAttempts) (hw' : s'.d.working = true) :
    s.d.attempts + k ≤ maxAttempts ∧ s'.d.attempts = s.d.attempts + k := by
  induction r with
  | zero s => exact ⟨by simpa using hb, by simp⟩
  | succ r rest ih =>
    rename_i k s s1 s2
    obtain ⟨sm, b, st, ha, rfl⟩ := r
    by_cases hn : s.d.attempts < maxAttempts
    · obtain ⟨h1, h2, h3, h4⟩ := sampling_resume st hs ha hn
      have key : sm.d.attempts + k ≤ maxAttempts ∧ s2.d.attempts = sm.d.attempts + k :=
        ih ⟨rfl, h2, h3, h4⟩ (show sm.d.attempts ≤ maxAttempts by omega) hw'
      omega
    · have hf := sampling_give_up st hs ha (by omega)
      have := idle_restarts rest rfl hf
      rw [this] at hw'
      exact absurd hw' (by simp)

/-- After `MAX_ATTEMPTS + 1` restarts in the provider request the turn has
ended (as `Failed`). -/
theorem provider_crash_loop_ends {s s' : St} (r : Restarts eff (maxAttempts + 1) s s')
    (hs : Sampling s) (hb : s.d.attempts ≤ maxAttempts) : s'.d.working = false := by
  cases hw : s'.d.working with
  | false => rfl
  | true =>
    have := (provider_crash_loop_bounded r hs hb hw).1
    omega

/-! ## Unbounded: dying in a call that recovery runs again -/

/-- Proof-side. The executor is in the middle of running call `c`, the only call there is,
with the attempt count at zero. -/
def Looping (c : Id) (s : St) : Prop :=
  s.v.alive = true ∧ s.v.att = false ∧ s.d.working = true ∧ s.d.attempts = 0 ∧
  s.d.called c = true ∧ s.d.answer c = none ∧ s.d.started c = true ∧
  (∀ x, s.d.called x = true → x = c) ∧ s.v.flying c = true ∧ s.v.launched c = true

/-- A turn reaches the middle of its one call. -/
theorem loop_base (c : Id) (hc : eff false c ≠ .detached) :
    ∃ s, Reach eff s ∧ Looping c s ∧ s.w.runs c = 1 := by
  have r1 := Reach.step (Reach.init (eff := eff))
    (Step.accept _ rfl (by simp [St.init, D.init, D.noPending]))
  have r2 := Reach.step r1
    (Step.step _ [c] rfl (by simp [St.init, St.commit, D.init, D.run, D.apply])
      (by simp [St.init, St.commit, D.init, D.run, D.apply, D.noPending])
      (by simp [St.init, St.commit, D.init, D.run, D.apply])
      (by simp [St.init, St.commit, D.init, D.run, D.apply]))
  have r3 := Reach.step r2
    (Step.startGroup _ [c] rfl (by simp) (by simp) (by simp [St.init, St.commit, Vol.fresh]))
  have r4 := Reach.step r3
    (Step.launch _ c rfl (by simp) (by simp [St.init, St.commit, Vol.fresh])
      (by simpa [St.init, St.commit, Vol.fresh] using hc))
  refine ⟨_, r4, ?_, ?_⟩
  · simp [Looping, St.init, St.commit, D.init, D.run, D.apply, Vol.fresh]
  · simp [St.init, St.commit]

/-- **One more round**: the executor dies in the call, the next one recovers,
writes `Resumed {attempt: 1}`, commits `CallsStarted` again and runs the call
again; the attempt count is back at zero. -/
theorem loop_step (c : Id) (hc : eff false c = .readOnly ∨ eff false c = .idempotent)
    {s : St} (h : Reach eff s) (hl : Looping c s) :
    ∃ s', Reach eff s' ∧ Looping c s' ∧ s'.w.runs c = s.w.runs c + 1 := by
  obtain ⟨ha, hatt, hw, hat, hcal, hans, hsta, honly, hfly, hlau⟩ := hl
  have hne : eff false c ≠ .effectful := by cases hc <;> simp_all
  have hnd : eff false c ≠ .detached := by cases hc <;> simp_all
  have r1 := Reach.step h (Step.crash s false ha)
  have r2 := Reach.step r1
    (Step.recoverContinue _ [] rfl (by simpa using hw) (by simp [hat, maxAttempts])
      (by
        simp only [D.noPending]
        intro hx
        exact hx.1 c hcal hans)
      (by
        intro x
        simp only [List.not_mem_nil, false_iff]
        intro hx
        have := honly x hx.1
        subst this
        exact hne hx.2.2.2))
  have r3 := Reach.step r2
    (Step.startGroup _ [c] rfl (by simp)
      (by simp [rerun, hcal, hans, hne])
      (by simp [Vol.fresh]))
  have r4 := Reach.step r3
    (Step.launch _ c rfl (by simp) (by simp [Vol.fresh])
      (by simpa [Vol.fresh] using hnd))
  refine ⟨_, r4, ?_, ?_⟩
  · simp [Looping, St.commit, D.run, D.apply, Vol.fresh, hw, hcal, hans]
    exact honly
  · simp [St.commit]

/-- **The resume bound, where it fails.** Let `c` be a call recovery runs
again (read-only or idempotent). For every `n` there is an execution in which
the executor has died `n` times while running `c`, the call has been started
`n + 1` times, and the turn is still running with its attempt count at zero:
it never ends as `Failed`. -/
theorem rerun_crash_loop_unbounded (c : Id)
    (hc : eff false c = .readOnly ∨ eff false c = .idempotent) (n : Nat) :
    ∃ s, Reach eff s ∧ s.d.working = true ∧ s.d.attempts = 0 ∧ s.w.runs c = n + 1 := by
  have hnd : eff false c ≠ .detached := by cases hc <;> simp_all
  suffices ∃ s, Reach eff s ∧ Looping c s ∧ s.w.runs c = n + 1 by
    obtain ⟨s, r, l, hr⟩ := this
    exact ⟨s, r, l.2.2.1, l.2.2.2.1, hr⟩
  induction n with
  | zero => exact loop_base c hnd
  | succ n ih =>
    obtain ⟨s, r, l, hr⟩ := ih
    obtain ⟨s', r', l', hr'⟩ := loop_step c hc r l
    exact ⟨s', r', l', by omega⟩

end Bruh.Durable
