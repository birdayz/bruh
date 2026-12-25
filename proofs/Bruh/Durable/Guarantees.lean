/-
# Durable execution: the guarantees

What the invariant of `Bruh.Durable.Safety` gives, in the words the
specification uses.
-/
import Bruh.Durable.Safety

namespace Bruh.Durable

/-- The invariant holds in every reachable state. -/
theorem Reach.inv {T : Tools} (hwf : T.WF) {s : St} (h : Reach T s) : Inv T s := by
  induction h with
  | init => exact Inv.init T
  | step _ st ih => exact Step.inv hwf ih st

section Guarantees

variable {T : Tools} (hwf : T.WF) {s : St} (h : Reach T s)
include hwf h

/-- **Write ahead.** A call whose effect was ever started is named by a
`CallsStarted` fact in the journal. Read the other way: *a call without that
fact provably never ran*, which is what lets recovery run it. -/
theorem write_ahead (c : Id) (hr : 0 < s.w.runs c) : namedIn c s.journal = true := by
  have := (Reach.inv hwf h).re c hr
  rwa [h.refines, fold_ever] at this

/-- **At most once, effectful.** However often and wherever executors exit, and
wherever the agent is attached, the effect of a call whose tool is effectful is
started at most once: on the controller or on a computer, never both, never
twice. -/
theorem at_most_once_effectful (c : Id) (he : T.loc c = .effectful) : s.w.runs c ≤ 1 :=
  (Reach.inv hwf h).e1 c he

/-- **At most once, supervised.** A command whose tool is supervised (`bash`)
is started at most once, counting the controller and the attached computer
together: a later run of its call finds its spool and reattaches, reads the
recorded exit, or reports it cut off; and a started call with no spool is
answered lost, not started. -/
theorem at_most_once_detached (c : Id) (he : T.loc c = .detached) : s.w.runs c ≤ 1 :=
  (Reach.inv hwf h).d1 c he

/-- **Recovery's test is sound.** An unanswered call whose effect was started is
in the fold's `started` set, so `Recover::of` sees it as started. -/
theorem started_if_ran (c : Id) (hr : 0 < s.w.runs c) (ha : s.d.answer c = none) :
    s.d.started c = true :=
  (Reach.inv hwf h).rs c hr ha

/-- **A real result is never invented.** A call answered with a tool's own
result was run. -/
theorem honest_result (c : Id) (ha : s.d.answer c = some .real) : 0 < s.w.runs c :=
  (Reach.inv hwf h).hr c ha

/-- **Lost means it may have run and must not be repeated.** A call is answered
lost only if a `CallsStarted` names it and its tool is effectful, supervised,
or a machine tool; never a read-only or idempotent tool that is not a machine
tool. -/
theorem lost_only_when_unsafe (c : Id) (ha : s.d.answer c = some .lost) :
    namedIn c s.journal = true ∧
      (T.loc c = .effectful ∨ T.loc c = .detached ∨ T.routed c = true) := by
  have := (Reach.inv hwf h).lo c ha
  rw [h.refines, fold_ever] at this
  exact this

/-- **Only a supervised command is answered cut off.** -/
theorem cut_off_only_detached (c : Id) (ha : s.d.answer c = some .cutOff) :
    T.loc c = .detached :=
  (Reach.inv hwf h).co c ha

/-- **Only a machine tool is refused for want of its computer.** -/
theorem refused_only_routed (c : Id) (ha : s.d.answer c = some .refused) :
    T.routed c = true :=
  (Reach.inv hwf h).rf c ha

/-- **The resume count is bounded** by `MAX_ATTEMPTS`. -/
theorem attempts_bounded : s.d.attempts ≤ maxAttempts :=
  (Reach.inv hwf h).ab

/-- **History is complete at rest.** While no turn runs, no call is unanswered. -/
theorem complete_at_rest (hw : s.d.working = false) : s.d.noPending :=
  (Reach.inv hwf h).nw hw

/-- **A dead executor holds nothing.** Whatever was in memory is gone, so the
next executor acts on the journal alone. -/
theorem nothing_survives_exit (ha : s.v.alive = false) (c : Id) :
    s.v.todo c = false ∧ s.v.flying c = false ∧ s.v.launched c = false ∧ s.v.sup c = false ∧
      s.v.ret c = none :=
  (Reach.inv hwf h).dv ha c

end Guarantees

/-- **Terminal is terminal.** A journal with no running turn starts working
again only by accepting input: the one transition that makes it working
appends `TurnStarted` together with that input (after the `Attached` fact, if
the target changed). Recovery never does. -/
theorem terminal_stable {T : Tools} {s s' : St} (st : Step T s s')
    (hw : s.d.working = false) (hw' : s'.d.working = true) :
    s'.journal = s.journal ++ targetFact s ++ [.fact .turnStarted, .user] := by
  cases st <;> (try simp only [St.commitT_d] at hw') <;>
    simp_all [St.commit, St.commitT, D.run, D.apply]

end Bruh.Durable
