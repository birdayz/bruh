/-
# Durable execution: safety

Invariants of the executor state machine (`Bruh.Durable.Machine`), by induction
over the reachable states.
-/
import Bruh.Durable.Machine

namespace Bruh.Durable

/-- Proof-side. The inductive invariant. Each field is a statement about every call id. -/
structure Inv (eff : Bool → Id → Effect) (s : St) : Prop where
  sc : ∀ c, s.d.started c = true → s.d.called c = true
  se : ∀ c, s.d.started c = true → s.d.ever c = true
  ac : ∀ c, s.d.answer c ≠ none → s.d.called c = true
  rc : ∀ c, 0 < s.w.runs c → s.d.called c = true
  re : ∀ c, 0 < s.w.runs c → s.d.ever c = true
  rs : ∀ c, 0 < s.w.runs c → s.d.answer c = none → s.d.started c = true
  tp : ∀ c, s.v.todo c = true → s.d.called c = true ∧ s.d.answer c = none
  fp : ∀ c, s.v.flying c = true →
    s.d.called c = true ∧ s.d.answer c = none ∧ s.d.started c = true
  tf : ∀ c, s.v.todo c = true → s.v.flying c = false
  lf : ∀ c, s.v.launched c = true → s.v.flying c = true
  rl : ∀ c, s.v.ret c ≠ none → s.v.launched c = true
  et : ∀ c, eff false c = .effectful → s.v.todo c = true → s.w.runs c = 0
  ef : ∀ c, eff false c = .effectful → s.v.flying c = true → s.v.launched c = false →
    s.w.runs c = 0
  e1 : ∀ c, eff false c = .effectful → s.w.runs c ≤ 1
  d1 : ∀ c, eff false c = .detached → s.w.runs c ≤ 1
  ds : ∀ c, eff false c = .detached → 0 < s.w.runs c → s.d.answer c = none →
    s.w.spool c ≠ .none
  sr : ∀ c, s.w.spool c ≠ .none → 0 < s.w.runs c
  dv : s.v.alive = false → ∀ c, s.v.todo c = false ∧ s.v.flying c = false ∧
    s.v.launched c = false ∧ s.v.ret c = none
  lr : ∀ c, s.v.launched c = true → eff false c ≠ .detached → 0 < s.w.runs c
  hm : ∀ c, s.v.ret c = some .real → 0 < s.w.runs c
  hr : ∀ c, s.d.answer c = some .real → 0 < s.w.runs c
  rk : ∀ c k, s.v.ret c = some k → k = .real ∨ (k = .cutOff ∧ eff false c = .detached)
  lo : ∀ c, s.d.answer c = some .lost → eff false c = .effectful ∧ s.d.ever c = true
  co : ∀ c, s.d.answer c = some .cutOff → eff false c = .detached
  nw : s.d.working = false → ∀ c, s.d.called c = true → s.d.answer c ≠ none
  ab : s.d.attempts ≤ maxAttempts
  pt : s.v.alive = true → ∀ c, s.d.called c = true → s.d.answer c = none →
    s.v.todo c = true ∨ s.v.flying c = true
  ls : ∀ c, s.v.launched c = true → eff false c = .detached → s.v.ret c = none →
    s.w.spool c = .running ∨ s.w.spool c = .exited

/-- Proof-side. The effect class of a call does not depend on what the agent is attached
to when it is asked. This is the assumption under which recovery classifies a
call the way it was run; `Bruh.Durable.Target` shows what happens without it. -/
def Stable (eff : Bool → Id → Effect) : Prop := ∀ b c, eff b c = eff false c

theorem Inv.init (eff : Bool → Id → Effect) : Inv eff St.init := by
  constructor <;> simp [St.init, D.init, Vol.fresh, maxAttempts]

/-- The uniform proof step: unfold what the transition did to the folded state
and let `grind` close each field from the invariant before the step. -/
macro "inv_case" : tactic =>
  `(tactic| (constructor <;>
      simp only [St.commit, D.run, List.foldl, D.apply, Vol.dead, Vol.fresh, rerun, exitSpools,
        Stable, D.noPending] at * <;> first | assumption | grind [upd]))

/-- As `inv_case`, normalising Boolean guards first where `grind` alone does
not see through them. -/
macro "inv_case'" : tactic =>
  `(tactic| (constructor <;>
      simp only [St.commit, D.run, List.foldl, D.apply, Vol.dead, Vol.fresh, rerun, exitSpools,
        Stable, D.noPending] at * <;>
      first | assumption | grind [upd] | (simp; grind [upd])))

set_option maxHeartbeats 4000000 in
/-- Every transition preserves the invariant. -/
theorem Step.inv {eff : Bool → Id → Effect} (hst : Stable eff) {s s' : St} (h : Inv eff s)
    (st : Step eff s s') : Inv eff s' := by
  obtain ⟨sc, se, ac, rc, re, rs, tp, fp, tf, lf, rl, et, ef, e1, d1, ds, sr, dv, lr, hm, hr, rk,
    lo, co, nw, ab, pt, ls⟩ := h
  cases st with
  | accept ha hp =>
    cases hw : s.d.working <;>
      simp only [Bool.false_eq_true, ↓reduceIte, List.nil_append, List.cons_append] <;> inv_case
  | step cs ha hw hp hm' hf => inv_case
  | startGroup g ha hne hg hf => inv_case
  | launch c ha hf hl he => inv_case
  | spawn c ha hf hl he hs => inv_case
  | reattach c ha hf hl he hs => inv_case
  | foundCutOff c ha hf hl he hs => inv_case
  | procExit c hs => inv_case
  | ret c ha hl hr' hd => inv_case
  | commitResult c k ha hf hall hr' => inv_case
  | collect c ha hr' => inv_case
  | endTurn ha hw hp hm' => inv_case
  | stop ids o ha hw hi => inv_case
  | crash handoff ha => inv_case
  | recoverIdle ha hw => inv_case
  | recoverFail ids ha hw hn hi => inv_case
  | recoverEnd ha hw hn hp hm' => inv_case
  | recoverContinue lost ha hw hn hc hl => inv_case'
  | attach b ha hf => inv_case

/-- The invariant holds in every reachable state. -/
theorem Reach.inv {eff : Bool → Id → Effect} (hst : Stable eff) {s : St} (h : Reach eff s) :
    Inv eff s := by
  induction h with
  | init => exact Inv.init eff
  | step _ st ih => exact Step.inv hst ih st

section Guarantees

variable {eff : Bool → Id → Effect} (hst : Stable eff) {s : St} (h : Reach eff s)
include hst h

/-- **Write ahead.** A call whose effect was ever started is named by a
`CallsStarted` fact in the journal. Read the other way: *a call without that
fact provably never ran*, which is what lets recovery run it. -/
theorem write_ahead (c : Id) (hr : 0 < s.w.runs c) : namedIn c s.journal = true := by
  have := (Reach.inv hst h).re c hr
  rwa [h.refines, fold_ever] at this

/-- **At most once, effectful.** However often and wherever executors exit, the
effect of an effectful call is started at most once. -/
theorem at_most_once_effectful (c : Id) (he : eff false c = .effectful) : s.w.runs c ≤ 1 :=
  (Reach.inv hst h).e1 c he

/-- **At most once, supervised.** A supervised (detached) command is started at
most once: a second run of its call finds its spool and reattaches, reads the
recorded exit, or reports it cut off. -/
theorem at_most_once_detached (c : Id) (he : eff false c = .detached) : s.w.runs c ≤ 1 :=
  (Reach.inv hst h).d1 c he

/-- **Recovery's test is sound.** An unanswered call whose effect was started is
in the fold's `started` set, so `Recover::of` sees it as started. -/
theorem started_if_ran (c : Id) (hr : 0 < s.w.runs c) (ha : s.d.answer c = none) :
    s.d.started c = true :=
  (Reach.inv hst h).rs c hr ha

/-- **A real result is never invented.** A call answered with a tool's own
result was run. -/
theorem honest_result (c : Id) (ha : s.d.answer c = some .real) : 0 < s.w.runs c :=
  (Reach.inv hst h).hr c ha

/-- **Only a started effectful call is answered lost.** -/
theorem lost_only_started_effectful (c : Id) (ha : s.d.answer c = some .lost) :
    eff false c = .effectful ∧ namedIn c s.journal = true := by
  have := (Reach.inv hst h).lo c ha
  rw [h.refines, fold_ever] at this
  exact this

/-- **Only a supervised command is answered cut off.** -/
theorem cut_off_only_detached (c : Id) (ha : s.d.answer c = some .cutOff) :
    eff false c = .detached :=
  (Reach.inv hst h).co c ha

/-- **The resume count is bounded** by `MAX_ATTEMPTS`. (This bounds the
counter, not the number of restarts: see `Bruh.Durable.CrashLoop`.) -/
theorem attempts_bounded : s.d.attempts ≤ maxAttempts :=
  (Reach.inv hst h).ab

/-- **History is complete at rest.** While no turn runs, no call is unanswered. -/
theorem complete_at_rest (hw : s.d.working = false) : s.d.noPending :=
  (Reach.inv hst h).nw hw

/-- **A dead executor holds nothing.** Whatever was in memory is gone, so the
next executor acts on the journal alone. -/
theorem nothing_survives_exit (ha : s.v.alive = false) (c : Id) :
    s.v.todo c = false ∧ s.v.flying c = false ∧ s.v.launched c = false ∧ s.v.ret c = none :=
  (Reach.inv hst h).dv ha c

end Guarantees

/-- **Terminal is terminal.** A journal with no running turn starts working
again only by accepting input: the one transition that makes it working
appends `TurnStarted` together with that input. Recovery never does. -/
theorem terminal_stable {eff : Bool → Id → Effect} {s s' : St} (st : Step eff s s')
    (hw : s.d.working = false) (hw' : s'.d.working = true) :
    s'.journal = s.journal ++ [.fact .turnStarted, .user] := by
  cases st <;> simp_all [St.commit, D.run, D.apply]

end Bruh.Durable
