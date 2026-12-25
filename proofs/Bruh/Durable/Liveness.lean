/-
# Durable execution: progress

Safety says nothing unsafe happens. This module says what does happen, under
assumptions that are spelled out:

* (F-exec) a live executor takes a step whenever one is enabled;
* (F-tool) a tool that was invoked returns (`Internal.ret`);
* (F-proc) a supervised command that runs ends and records its exit
  (`Internal.procExit`);
* (F-exit) from some point on the executor does not exit, and nobody stops the
  turn;
* (F-restart) a journal without an executor gets one (`recovery_enabled`; that
  an executor *finds* the journal is the working index's job and is not part of
  this model: see finding F3).

Under them every call that is unanswered is answered within a bounded number of
steps (`calls_answered`), after which the turn waits only for the provider or
ends (`turn_can_end`).

The proof is a measure: every step that needs neither the provider nor new
input strictly lowers `mu`, and when no such step is enabled no call is open.
-/
import Bruh.Durable.Safety

namespace Bruh.Durable

variable {eff : Bool → Id → Effect}

/-- Proof-side. The steps of `Step` that need neither the provider nor new input: starting
a group, invoking or adopting a call, a supervised command ending, a tool
returning, committing a result. Same guards and effects as in `Step`. -/
inductive Internal (eff : Bool → Id → Effect) : St → St → Prop
  | startGroup (s : St) (g : List Id) (ha : s.v.alive = true) (hne : g ≠ [])
      (hg : ∀ c, c ∈ g → s.v.todo c = true) (hf : ∀ c, s.v.flying c = false) :
      Internal eff s { s.commit [.fact (.callsStarted g)] with
        v := { s.v with todo := fun c => s.v.todo c && !g.contains c, flying := fun c => g.contains c } }
  | launch (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c ≠ .detached) :
      Internal eff s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1),
                        remote := if s.v.att then upd s.w.remote c (s.w.remote c + 1) else s.w.remote } }
  | spawn (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c = .detached)
      (hs : s.w.spool c = .none) :
      Internal eff s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1), spool := upd s.w.spool c .running } }
  | reattach (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c = .detached)
      (hs : s.w.spool c = .running ∨ s.w.spool c = .exited) :
      Internal eff s { s with v := { s.v with launched := upd s.v.launched c true } }
  | foundCutOff (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c = .detached)
      (hs : s.w.spool c = .cutOff) :
      Internal eff s { s with
        v := { s.v with launched := upd s.v.launched c true, ret := upd s.v.ret c (some .cutOff) } }
  | procExit (s : St) (c : Id) (hs : s.w.spool c = .running) :
      Internal eff s { s with w := { s.w with spool := upd s.w.spool c .exited } }
  | ret (s : St) (c : Id) (ha : s.v.alive = true) (hl : s.v.launched c = true)
      (hr : s.v.ret c = none) (hd : eff s.v.att c = .detached → s.w.spool c = .exited) :
      Internal eff s { s with v := { s.v with ret := upd s.v.ret c (some .real) } }
  | commitResult (s : St) (c : Id) (k : Res) (ha : s.v.alive = true)
      (hf : s.v.flying c = true) (hall : ∀ x, s.v.flying x = true → s.v.ret x ≠ none)
      (hr : s.v.ret c = some k) :
      Internal eff s { s.commit [.results [c] k] with
        v := { s.v with flying := upd s.v.flying c false, launched := upd s.v.launched c false,
                        ret := upd s.v.ret c none } }

/-- An internal step is a step. -/
theorem Internal.toStep {s s' : St} (h : Internal eff s s') : Step eff s s' := by
  cases h with
  | startGroup g ha hne hg hf => exact Step.startGroup _ g ha hne hg hf
  | launch c ha hf hl he => exact Step.launch _ c ha hf hl he
  | spawn c ha hf hl he hs => exact Step.spawn _ c ha hf hl he hs
  | reattach c ha hf hl he hs => exact Step.reattach _ c ha hf hl he hs
  | foundCutOff c ha hf hl he hs => exact Step.foundCutOff _ c ha hf hl he hs
  | procExit c hs => exact Step.procExit _ c hs
  | ret c ha hl hr hd => exact Step.ret _ c ha hl hr hd
  | commitResult c k ha hf hall hr => exact Step.commitResult _ c k ha hf hall hr

theorem Internal.alive {s s' : St} (h : Internal eff s s') : s'.v.alive = s.v.alive := by
  cases h <;> rfl

theorem Internal.called {s s' : St} (h : Internal eff s s') (c : Id) :
    s'.d.called c = s.d.called c := by
  cases h <;> simp [St.commit, D.run, D.apply]

/-- Proof-side. How far call `c` is from being answered, plus one for a supervised command
still running in its spool. -/
def weight (s : St) (c : Id) : Nat :=
  (if s.d.answer c = none then
      if s.v.todo c = true then 7
      else if s.v.flying c = true then
        if s.v.launched c = false then 6
        else if s.v.ret c = none then (if s.w.spool c = .running then 3 else 2)
        else 1
      else 0
    else 0)
  + (if s.w.spool c = .running then 1 else 0)

/-- Proof-side. The measure: the weights of the calls in `l` (a list of every call id in
history). -/
def mu (l : List Id) (s : St) : Nat := (l.map (weight s)).sum

private theorem sum_map_le {f g : Id → Nat} (l : List Id) (hle : ∀ x, g x ≤ f x) :
    (l.map g).sum ≤ (l.map f).sum := by
  induction l with
  | nil => simp
  | cons a l ih =>
    simp only [List.map_cons, List.sum_cons]
    have := hle a
    omega

private theorem sum_map_lt {f g : Id → Nat} (l : List Id) (c : Id) (hc : c ∈ l)
    (hle : ∀ x, g x ≤ f x) (hlt : g c < f c) : (l.map g).sum < (l.map f).sum := by
  induction l with
  | nil => cases hc
  | cons a l ih =>
    simp only [List.map_cons, List.sum_cons]
    have hle' := sum_map_le l hle
    cases List.mem_cons.mp hc with
    | inl h => subst h; omega
    | inr h =>
      have := ih h
      have := hle a
      omega

set_option maxHeartbeats 2000000 in
/-- **Every internal step lowers the measure.** -/
theorem internal_decreases {s s' : St} (hi : Inv eff s) (l : List Id)
    (hl : ∀ c, s.d.called c = true → c ∈ l) (st : Internal eff s s') : mu l s' < mu l s := by
  obtain ⟨sc, se, ac, rc, re, rs, tp, fp, tf, lf, rl, et, ef, e1, d1, ds, sr, dv, lr, hm, hr, rk,
    lo, co, nw, ab, pt, ls⟩ := hi
  cases st with
  | startGroup g ha hne hg hf =>
    obtain ⟨c, rest, rfl⟩ : ∃ c rest, g = c :: rest := by
      cases g with
      | nil => exact absurd rfl hne
      | cons c rest => exact ⟨c, rest, rfl⟩
    refine sum_map_lt l c (hl c (tp c (hg c (by simp))).1) ?_ ?_
    · intro x
      simp only [weight, St.commit, D.run, List.foldl, D.apply]
      grind
    · simp only [weight, St.commit, D.run, List.foldl, D.apply]
      grind
  | launch c ha hf hl' he =>
    refine sum_map_lt l c (hl c (fp c hf).1) ?_ ?_
    · intro x; simp only [weight]; grind [upd]
    · simp only [weight]; grind [upd]
  | spawn c ha hf hl' he hs =>
    refine sum_map_lt l c (hl c (fp c hf).1) ?_ ?_
    · intro x; simp only [weight]; grind [upd]
    · simp only [weight]; grind [upd]
  | reattach c ha hf hl' he hs =>
    refine sum_map_lt l c (hl c (fp c hf).1) ?_ ?_
    · intro x; simp only [weight]; grind [upd]
    · simp only [weight]; grind [upd]
  | foundCutOff c ha hf hl' he hs =>
    refine sum_map_lt l c (hl c (fp c hf).1) ?_ ?_
    · intro x; simp only [weight]; grind [upd]
    · simp only [weight]; grind [upd]
  | procExit c hs =>
    refine sum_map_lt l c (hl c (rc c (sr c (by simp [hs])))) ?_ ?_
    · intro x; simp only [weight]; grind [upd]
    · simp only [weight]; grind [upd]
  | ret c ha hl' hr' hd =>
    refine sum_map_lt l c (hl c (fp c (lf c hl')).1) ?_ ?_
    · intro x; simp only [weight]; grind [upd]
    · simp only [weight]; grind [upd]
  | commitResult c k ha hf hall hr' =>
    refine sum_map_lt l c (hl c (fp c hf).1) ?_ ?_
    · intro x
      simp only [weight, St.commit, D.run, List.foldl, D.apply]
      grind [upd]
    · simp only [weight, St.commit, D.run, List.foldl, D.apply]
      grind [upd]

/-- **When no internal step is enabled, no call is open.** A live executor
that is not waiting for a tool or a command has answered every call. -/
theorem quiescent_complete (hst : Stable eff) {s : St} (hi : Inv eff s) (ha : s.v.alive = true)
    (hq : ∀ s', ¬ Internal eff s s') : s.d.noPending := by
  intro c hc hans
  -- nothing is in the middle of a group
  have hnofly : ∀ x, s.v.flying x = false := by
    intro x
    cases hfx : s.v.flying x with
    | false => rfl
    | true =>
      exfalso
      have hlaunched : ∀ y, s.v.flying y = true → s.v.launched y = true := by
        intro y hy
        cases hly : s.v.launched y with
        | true => rfl
        | false =>
          exfalso
          by_cases hd : eff s.v.att y = .detached
          · cases hsp : s.w.spool y with
            | none => exact hq _ (Internal.spawn s y ha hy hly hd hsp)
            | running => exact hq _ (Internal.reattach s y ha hy hly hd (Or.inl hsp))
            | exited => exact hq _ (Internal.reattach s y ha hy hly hd (Or.inr hsp))
            | cutOff => exact hq _ (Internal.foundCutOff s y ha hy hly hd hsp)
          · exact hq _ (Internal.launch s y ha hy hly hd)
      have hret : ∀ y, s.v.flying y = true → s.v.ret y ≠ none := by
        intro y hy hr
        have hly := hlaunched y hy
        by_cases hd : eff s.v.att y = .detached
        · have hd' : eff false y = .detached := by rw [← hst s.v.att y]; exact hd
          cases hi.ls y hly hd' hr with
          | inl hrun => exact hq _ (Internal.procExit s y hrun)
          | inr hex => exact hq _ (Internal.ret s y ha hly hr (fun _ => hex))
        · exact hq _ (Internal.ret s y ha hly hr (fun h => absurd h hd))
      cases hk : s.v.ret x with
      | none => exact hret x hfx hk
      | some k => exact hq _ (Internal.commitResult s x k ha hfx hret hk)
  -- and nothing is waiting to be started
  cases hi.pt ha c hc hans with
  | inl htodo =>
    exact hq _ (Internal.startGroup s [c] ha (by simp)
      (by intro y hy; simp at hy; subst hy; exact htodo) hnofly)
  | inr hfly =>
    rw [hnofly c] at hfly
    exact absurd hfly (by simp)

/-- Proof-side. A run in which the executor never exits, nothing arrives and nothing is
stopped, and an internal step is taken whenever one is enabled: assumptions
(F-exec), (F-tool), (F-proc) and (F-exit). -/
def Progressive (eff : Bool → Id → Effect) (run : Nat → St) : Prop :=
  ∀ i, Internal eff (run i) (run (i + 1)) ∨
    ((∀ s', ¬ Internal eff (run i) s') ∧ run (i + 1) = run i)

/-- **Calls are answered.** In a progressive run from a reachable state with a
live executor, within `mu` steps no call is unanswered: every call that was
open, started or not, has its result in the journal. -/
theorem calls_answered (hst : Stable eff) (run : Nat → St) (h0 : Reach eff (run 0))
    (ha : (run 0).v.alive = true) (hp : Progressive eff run) (l : List Id)
    (hl : ∀ c, (run 0).d.called c = true → c ∈ l) :
    ∃ i, i ≤ mu l (run 0) ∧ (run i).d.noPending := by
  -- what holds all along the run
  have hall : ∀ i, Reach eff (run i) ∧ (run i).v.alive = true ∧
      (∀ c, (run i).d.called c = true → c ∈ l) := by
    intro i
    induction i with
    | zero => exact ⟨h0, ha, hl⟩
    | succ i ih =>
      obtain ⟨hr, hal, hc⟩ := ih
      cases hp i with
      | inl st =>
        refine ⟨Reach.step hr st.toStep, by rw [st.alive]; exact hal, ?_⟩
        intro c h
        rw [st.called] at h
        exact hc c h
      | inr h => rw [h.2]; exact ⟨hr, hal, hc⟩
  have key : ∀ n i, mu l (run i) ≤ n → ∃ j, j ≤ i + n ∧ (run j).d.noPending := by
    intro n
    induction n with
    | zero =>
      intro i hmu
      obtain ⟨hr, hal, hc⟩ := hall i
      cases hp i with
      | inl st =>
        have := internal_decreases (Reach.inv hst hr) l hc st
        omega
      | inr h => exact ⟨i, by omega, quiescent_complete hst (Reach.inv hst hr) hal h.1⟩
    | succ n ih =>
      intro i hmu
      obtain ⟨hr, hal, hc⟩ := hall i
      cases hp i with
      | inl st =>
        have := internal_decreases (Reach.inv hst hr) l hc st
        obtain ⟨j, hj, hdone⟩ := ih (i + 1) (by omega)
        exact ⟨j, by omega, hdone⟩
      | inr h => exact ⟨i, by omega, quiescent_complete hst (Reach.inv hst hr) hal h.1⟩
  obtain ⟨j, hj, hdone⟩ := key (mu l (run 0)) 0 (Nat.le_refl _)
  exact ⟨j, by omega, hdone⟩

/-- Every reachable history has finitely many calls. -/
theorem Reach.cover {s : St} (h : Reach eff s) :
    ∃ l : List Id, ∀ c, s.d.called c = true → c ∈ l := by
  induction h with
  | init => exact ⟨[], by simp [St.init, D.init]⟩
  | @step s s' _ st ih =>
    obtain ⟨l, hl⟩ := ih
    cases st with
    | step cs _ _ _ _ _ =>
      refine ⟨l ++ cs, ?_⟩
      intro c h
      simp [St.commit, D.run, D.apply] at h
      cases h with
      | inl h => exact List.mem_append_left _ (hl c h)
      | inr h => exact List.mem_append_right _ h
    | accept _ _ =>
      refine ⟨l, ?_⟩
      by_cases hw : s.d.working = true <;> simpa [St.commit, D.run, D.apply, hw] using hl
    | _ => exact ⟨l, by simpa [St.commit, D.run, D.apply] using hl⟩

/-- **A journal without an executor can always be taken** (F-restart, the
executor's half): whatever the fold says, one of the four recoveries applies. -/
theorem recovery_enabled {s : St} (h : Reach eff s) (hd : s.v.alive = false) :
    ∃ s', Step eff s s' ∧ s'.v.alive = true := by
  obtain ⟨l, hl⟩ := h.cover
  cases hw : s.d.working with
  | false => exact ⟨_, Step.recoverIdle s hd hw, rfl⟩
  | true =>
    by_cases hn : s.d.attempts < maxAttempts
    · by_cases hc : s.d.noPending ∧ s.d.mustAnswer = false
      · exact ⟨_, Step.recoverEnd s hd hw hn hc.1 hc.2, rfl⟩
      · refine ⟨_, Step.recoverContinue s
          (l.filter fun c => s.d.called c && (s.d.answer c).isNone && s.d.started c
            && decide (eff false c = .effectful)) hd hw hn hc ?_, rfl⟩
        intro c
        simp only [List.mem_filter, Bool.and_eq_true, Option.isNone_iff_eq_none,
          decide_eq_true_eq]
        constructor
        · intro h; exact ⟨h.2.1.1.1, h.2.1.1.2, h.2.1.2, h.2.2⟩
        · intro h; exact ⟨hl c h.1, ⟨⟨h.1, h.2.1⟩, h.2.2.1⟩, h.2.2.2⟩
    · refine ⟨_, Step.recoverFail s
        (l.filter fun c => s.d.called c && (s.d.answer c).isNone) hd hw (by omega) ?_, rfl⟩
      intro c
      simp only [List.mem_filter, Bool.and_eq_true, Option.isNone_iff_eq_none]
      constructor
      · intro h; exact h.2
      · intro h; exact ⟨hl c h.1, h⟩

/-- **A turn whose model has answered can end.** With every call answered and
no answer owed, the executor commits `TurnEnded(Done)`; with an answer owed it
waits on the provider (the `step` transition), which is outside this model. -/
theorem turn_can_end {s : St} (ha : s.v.alive = true) (hw : s.d.working = true)
    (hp : s.d.noPending) (hm : s.d.mustAnswer = false) :
    ∃ s', Step eff s s' ∧ s'.d.working = false :=
  ⟨_, Step.endTurn s ha hw hp hm, by simp [St.commit, D.run, D.apply]⟩

end Bruh.Durable
