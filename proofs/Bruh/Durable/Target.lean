/-
# Where calls run

An agent's machine tools (`bash`, `read`, `write`, `edit`) run on the computer
it is attached to. The attachment lives in the executor's memory; the journal
records it (`Fact::Attached`), and whoever opens the journal restores it as
*attached, not connected*.

This module states what that buys: a resumed agent is where the journal says;
while it is attached to a computer it has not reconnected, nothing of its
machine tools starts anywhere; a start on a computer is always a first start;
and a call started on a computer is started on the controller only if the
agent's target was changed while that call was in flight.

Code modelled: `Routed::target` (`crates/computers/src/lib.rs:1371-1428`),
`Routed::{effect, attached_computer, restore_attachment}`
(`crates/computers/src/lib.rs:1490-1503`), `Attachment::restore`
(`crates/computers/src/lib.rs:701-732`), `Agent::restore_attachment`
(`crates/core/src/agent.rs:850-865`), `Agent::replay_continuing`
(`crates/core/src/agent.rs:1211-1275`), `Agent::commit_state` (`crates/core/src/agent.rs:3250-3320`).
-/
import Bruh.Durable.Guarantees

namespace Bruh.Durable

variable {T : Tools}

/-- **A resumed agent is where the journal says.** Until the agent attaches or
detaches by itself, its target is the one the journal last recorded; and if
that is a computer, it is not connected. -/
theorem resumed_target (hwf : T.WF) {s : St} (h : Reach T s) (ha : s.v.alive = true)
    (ho : s.v.own = false) :
    s.v.att = s.d.computer ∧ (s.v.att = true → s.v.conn = false) :=
  ⟨(Reach.inv hwf h).oa ha ho, (Reach.inv hwf h).oc ho⟩

/-- **A machine tool starts on the controller only when the agent's target is
`local`**, and if the agent has not chosen its target itself since the journal
was opened, only when the journal records `local`. -/
theorem controller_start_is_local (hwf : T.WF) {s s' : St} (h : Reach T s) (st : Step T s s')
    (c : Id) (hlt : s.w.here c < s'.w.here c) :
    s.v.att = false ∧ (s.v.own = false → s.d.computer = false) := by
  have oa := (Reach.inv hwf h).oa
  have key : ∀ c', s.v.alive = true → T.routed c' = true →
      ¬ (T.routed c' = true ∧ s.v.att = true) →
      s.v.att = false ∧ (s.v.own = false → s.d.computer = false) := by
    intro c' ha hr hloc
    have hat : s.v.att = false := by
      cases hatt : s.v.att with
      | false => rfl
      | true => exact absurd ⟨hr, hatt⟩ hloc
    exact ⟨hat, fun ho => by rw [← oa ha ho]; exact hat⟩
  cases st
  case launch c' ha hf hl hloc he =>
    by_cases hr : T.routed c' = true
    · exact key c' ha hr hloc
    · simp [hr] at hlt
  case spawn c' ha hf hl hloc he hs =>
    by_cases hr : T.routed c' = true
    · exact key c' ha hr hloc
    · simp [hr] at hlt
  all_goals simp [St.commit] at hlt

/-- **A resumed attached agent starts nothing on the controller.** If the
journal records an attached computer and the agent has not attached or
detached by itself since it was opened, no step starts a machine tool here. -/
theorem resumed_attached_starts_nothing_here (hwf : T.WF) {s s' : St} (h : Reach T s)
    (st : Step T s s') (ho : s.v.own = false) (hc : s.d.computer = true) (c : Id) :
    s'.w.here c = s.w.here c := by
  have oa := (Reach.inv hwf h).oa
  have key : ∀ c', s.v.alive = true → ¬ (T.routed c' = true ∧ s.v.att = true) →
      T.routed c' = false := by
    intro c' ha hloc
    cases hr : T.routed c' with
    | false => rfl
    | true =>
      have hat : s.v.att = true := by rw [oa ha ho]; exact hc
      exact absurd ⟨hr, hat⟩ hloc
  cases st
  case launch c' ha hf hl hloc he => simp [key c' ha hloc]
  case spawn c' ha hf hl hloc he hs => simp [key c' ha hloc]
  all_goals rfl

/-- **A start on a computer is a first start, by an agent that attached it.**
A machine tool is started on the attached computer only if the call was never
started before, and only after the agent attached (or reattached) the computer
itself: a restored attachment starts nothing there either. -/
theorem remote_start_is_first (hwf : T.WF) {s s' : St} (h : Reach T s) (st : Step T s s')
    (c : Id) (hlt : s.w.remote c < s'.w.remote c) :
    s.w.runs c = 0 ∧ s.v.own = true ∧ s.v.conn = true := by
  have hi := Reach.inv hwf h
  cases st
  case launchRemote c' ha hf hl hr hat hcn =>
    have hcc : c = c' := by
      by_cases hcc : c = c'
      · exact hcc
      · simp [upd, hcc] at hlt
    subst hcc
    refine ⟨?_, ?_, hcn⟩
    · cases hrun : s.w.runs c with
      | zero => rfl
      | succ n =>
        have := hi.ia c hr (by omega) (Or.inr ⟨hf, hl⟩)
        rw [this] at hat
        exact absurd hat (by simp)
    · cases ho : s.v.own with
      | true => rfl
      | false =>
        have := hi.oc ho hat
        rw [this] at hcn
        exact absurd hcn (by simp)
  all_goals simp [St.commit] at hlt

/-- **At most once on a computer.** -/
theorem remote_at_most_once (hwf : T.WF) {s : St} (h : Reach T s) (c : Id) :
    s.w.remote c ≤ 1 :=
  (Reach.inv hwf h).r1 c

/-- **Never both, unless the target moved under the call.** A call that was
started on the attached computer and also on the controller had the agent's
target changed while it was in flight. (For effectful and supervised tools not
even then: `never_both_when_unsafe`.) -/
theorem never_both_unless_moved (hwf : T.WF) {s : St} (h : Reach T s) (c : Id)
    (hr : 0 < s.w.remote c) (hh : 0 < s.w.here c) : s.w.moved c = true :=
  (Reach.inv hwf h).bh c hr hh

/-- **Once a fresh group, always.** After an executor has started a group of
calls that had not started before, every group it starts later is of that
kind: no step between two live states of one executor makes `fresh` false.
This is why a script running in the background, which such a group started,
may change the target at any later time (`Step.attachBg`). -/
theorem fresh_stays (hwf : T.WF) {s s' : St} (h : Reach T s) (st : Step T s s')
    (ha : s.v.alive = true) (ha' : s'.v.alive = true) (hf : s.v.fresh = true) :
    s'.v.fresh = true := by
  have hi := Reach.inv hwf h
  cases st
  case startGroup g b ha0 hne hg hf0 hmix =>
    cases hmix with
    | inl hm =>
      exfalso
      cases g with
      | nil => exact hne rfl
      | cons c cs =>
        have h1 := hm.2 c (by simp)
        have h2 := hi.ft hf c (hg c (by simp))
        rw [h1] at h2
        exact absurd h2 (by simp)
    | inr hm => exact hm.1
  all_goals first | exact hf | (simp_all [Vol.dead]; done)

/-- **A start is in one place.** A start on a computer and a start on the
controller are two starts: together they are no more than the starts counted. -/
theorem starts_are_distinct (hwf : T.WF) {s : St} (h : Reach T s) (c : Id) :
    s.w.remote c + s.w.here c ≤ s.w.runs c :=
  (Reach.inv hwf h).rh c

/-- **Never both, for a call that must not be repeated.** A call whose tool is
effectful or supervised is not started both on a computer and on the
controller, whatever happens to the agent's target. -/
theorem never_both_when_unsafe (hwf : T.WF) {s : St} (h : Reach T s) (c : Id)
    (he : T.loc c = .effectful ∨ T.loc c = .detached) :
    ¬ (0 < s.w.remote c ∧ 0 < s.w.here c) := by
  intro ⟨hr, hh⟩
  have h1 : s.w.runs c ≤ 1 := by
    cases he with
    | inl he => exact at_most_once_effectful hwf h c he
    | inr he => exact at_most_once_detached hwf h c he
  have h2 := (Reach.inv hwf h).rh c
  omega

end Bruh.Durable
