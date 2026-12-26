/-
# Durable execution: safety

The invariant of the executor state machine (`Bruh.Durable.Machine`) and its
preservation by every step. The induction over the reachable states, and what
the invariant gives, are in `Bruh.Durable.Guarantees`.
-/
import Bruh.Durable.Machine

namespace Bruh.Durable

/-- Proof-side. The inductive invariant. Each field is a statement about every call id. -/
structure Inv (T : Tools) (s : St) : Prop where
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
  sl : ∀ c, s.v.sup c = true → s.v.launched c = true
  et : ∀ c, T.loc c = .effectful → s.v.todo c = true → s.w.runs c = 0
  ef : ∀ c, T.loc c = .effectful → s.v.flying c = true → s.v.launched c = false →
    s.w.runs c = 0
  e1 : ∀ c, T.loc c = .effectful → s.w.runs c ≤ 1
  te : ∀ c, s.v.todo c = true → T.loc c = .effectful → s.d.started c = false
  gf : ∀ c, s.v.flying c = true → T.loc c = .effectful → s.v.fresh = true
  d1 : ∀ c, T.loc c = .detached → s.w.runs c ≤ 1
  dt : ∀ c, T.loc c = .detached →
    (s.v.todo c = true ∨ (s.v.flying c = true ∧ s.v.launched c = false)) →
    0 < s.w.runs c → s.w.spool c ≠ .none
  ia : ∀ c, T.routed c = true → 0 < s.w.runs c →
    (s.v.todo c = true ∨ (s.v.flying c = true ∧ s.v.launched c = false)) → s.v.att = false
  sr : ∀ c, s.w.spool c ≠ .none → 0 < s.w.runs c
  ls : ∀ c, s.v.launched c = true → s.v.sup c = true → s.v.ret c = none →
    s.w.spool c = .running ∨ s.w.spool c = .exited
  dv : s.v.alive = false → ∀ c, s.v.todo c = false ∧ s.v.flying c = false ∧
    s.v.launched c = false ∧ s.v.sup c = false ∧ s.v.ret c = none
  lr : ∀ c, s.v.launched c = true → s.v.sup c = false → s.v.ret c = none → 0 < s.w.runs c
  hm : ∀ c, s.v.ret c = some .real → 0 < s.w.runs c
  hr : ∀ c, s.d.answer c = some .real → 0 < s.w.runs c
  rk : ∀ c k, s.v.ret c = some k →
    k = .real ∨ (k = .cutOff ∧ T.loc c = .detached) ∨ (k = .refused ∧ T.routed c = true)
  lo : ∀ c, s.d.answer c = some .lost →
    s.d.ever c = true ∧ (T.loc c = .effectful ∨ T.loc c = .detached ∨ T.routed c = true)
  co : ∀ c, s.d.answer c = some .cutOff → T.loc c = .detached
  rf : ∀ c, s.d.answer c = some .refused → T.routed c = true
  nw : s.d.working = false → ∀ c, s.d.called c = true → s.d.answer c ≠ none
  ab : s.d.attempts ≤ maxAttempts
  pt : s.v.alive = true → ∀ c, s.d.called c = true → s.d.answer c = none →
    s.v.todo c = true ∨ s.v.flying c = true
  g1 : ∀ c, s.v.flying c = true → s.v.launched c = false → 0 < s.w.runs c → s.v.fresh = false
  g2 : ∀ x, s.v.launched x = true → T.attaches x = true → s.v.fresh = true
  g3 : ∀ c, s.v.todo c = true → 0 < s.w.runs c → s.v.fresh = false
  oa : s.v.alive = true → s.v.own = false → s.v.att = s.d.computer
  oc : s.v.own = false → s.v.att = true → s.v.conn = false
  m0 : ∀ c, 0 < s.w.remote c → T.routed c = true
  m1 : ∀ c, s.v.flying c = true → s.w.moved c = false → s.d.computer = s.v.att
  m2 : ∀ c, 0 < s.w.remote c → s.d.answer c = none → s.w.moved c = false →
    s.d.computer = true
  m3 : s.v.alive = true → ∀ c, 0 < s.w.remote c → s.d.answer c = none →
    s.w.moved c = false → s.v.flying c = true
  rr : ∀ c, s.w.remote c ≤ s.w.runs c
  hh : ∀ c, s.w.here c ≤ s.w.runs c
  r1 : ∀ c, s.w.remote c ≤ 1
  bh : ∀ c, 0 < s.w.remote c → 0 < s.w.here c → s.w.moved c = true
  rh : ∀ c, s.w.remote c + s.w.here c ≤ s.w.runs c
  ft : s.v.fresh = true → ∀ c, s.v.todo c = true → s.d.started c = false

theorem Inv.init (T : Tools) : Inv T St.init := by
  constructor <;> simp [St.init, D.init, Vol.restored, maxAttempts]

/-- The uniform proof step: unfold what the transition did to the folded state
and let `grind` close each field from the invariant before the step. -/
macro "inv_case" : tactic =>
  `(tactic| (constructor <;>
      simp only [St.commitT_d, St.commitT_v, St.commitT_w, St.commit, D.run, List.foldl, D.apply,
        Vol.dead, Vol.restored, rerun, lostNow, effOf, exitSpools, D.noPending, Tools.WF] at * <;>
      first | assumption | grind [upd] | (simp; grind [upd])))

set_option maxHeartbeats 8000000 in
/-- Every transition preserves the invariant. -/
theorem Step.inv {T : Tools} (hwf : T.WF) {s s' : St} (h : Inv T s)
    (st : Step T s s') : Inv T s' := by
  obtain ⟨sc, se, ac, rc, re, rs, tp, fp, tf, lf, rl, sl, et, ef, e1, te, gf, d1, dt, ia, sr, ls,
    dv, lr, hm, hr, rk, lo, co, rf, nw, ab, pt, g1, g2, g3, oa, oc, m0, m1, m2, m3, rr, hh, r1,
    bh, rh, ft⟩ := h
  cases st with
  | accept ha hp =>
    cases hw : s.d.working <;>
      simp only [Bool.false_eq_true, ↓reduceIte, List.nil_append, List.cons_append] <;> inv_case
  | step cs ha hw hp hm' hf => inv_case
  | startGroup g b ha hne hg hf hmix => inv_case
  | launch c ha hf hl hloc he => inv_case
  | launchRemote c ha hf hl hr' hat hcn => inv_case
  | refuse c ha hf hl hr' hat hcn => inv_case
  | spawn c ha hf hl hloc he hs => inv_case
  | reattach c ha hf hl hloc he hs => inv_case
  | foundCutOff c ha hf hl hloc he hs => inv_case
  | procExit c hs => inv_case
  | ret c ha hl hr' hd => inv_case
  | commitResult c k ha hf hall hr' => inv_case
  | collect c ha hr' => inv_case
  | endTurn ha hw hp hm' => inv_case
  | stop ids o ha hw hi => inv_case
  | crash handoff ha => inv_case
  | suspend handoff ha hw => inv_case
  | recoverIdle ha hw => inv_case
  | recoverFail ids ha hw hn hi => inv_case
  | recoverEnd ha hw hn hp hm' => inv_case
  | recoverContinue lost ha hw hn hc hl => inv_case
  | attach b x ha hx hax hrx => inv_case
  | attachBg b ha hfr => inv_case
  | disconnect ha => inv_case

end Bruh.Durable
