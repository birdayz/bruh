/-
# Background tasks across a restart: reported, never silently dropped

A background task outlives the call that started it, so the journal records it
with facts of its own: `TaskStarted`, `TaskNotified`, `TaskSettled`. Replaying
the journal takes every task it started and did not settle back into the live
table, reattached to its supervised command or as *lost*.

This module is the journal's side of that. It assumes what the specification
says about batches (`docs/specs/lifecycle.md`, "Background tasks across a
restart"):

* (H-receipt) `TaskStarted` is committed in the batch of the result that
  names the task;
* (H-report) `TaskNotified` is committed in the batch of the completion notice,
  and `TaskSettled` in the batch of what ends the task for the model: the
  notice of its loss, the result of the collect, the result of the cancel.

The transitions below commit them that way. H-receipt models a direct
background call whose result contains the receipt. A script's result need
not contain receipts for its nested calls, which are released by the owning
invocation's result gate. The queue that decides the batches is transcribed in
`Bruh.Lifecycle.TaskFacts.applyFixed`. The line citations below are at the pin
and not yet read against it (proofs/README.md, "Citations not read").

Code modelled:

* `crates/core/src/durable.rs:196-212`   the fold of the task facts
* `crates/core/src/agent.rs:898-978`     `Agent::reattach_tasks`
* `crates/core/src/task.rs:851-929`      `Tasks::reattach`, `Tasks::restore_lost`
* `crates/core/src/task.rs:1655-1682`    `Tasks::take_notification`
* `crates/core/src/task.rs:1380-1460`    collecting a result settles the task
* `crates/core/src/task.rs:282-297`      `Inner::settle`
* `crates/core/src/agent.rs:3437-3446`   spools go once `TaskSettled` is journaled
-/
import Bruh.Durable.Fold

namespace Bruh.Durable.Tasks

/-- A task in the live table (`task::State`, with `lost` of `crates/core/src/task.rs:101`). -/
inductive Live where
  | running | finished | lost
  deriving DecidableEq

/-- The tasks of one journal.

Journal (the fold of its own task facts, `crates/core/src/durable.rs:196-212`):
`started` (a `TaskStarted` names it), `opened` (it is in `Durable::tasks`),
`notified`. History: `told` (a completion notice naming it was accepted, `tells`
counting them), `collected` (the result of a collect of it is in history),
`cancelled`. World: `supervised` (it is a local supervised command), `spool`
(its spool directory exists). Memory: `alive`, `table`. -/
structure St where
  started : Id → Bool
  opened : Id → Bool
  notified : Id → Bool
  told : Id → Bool
  tells : Id → Nat
  collected : Id → Bool
  cancelled : Id → Bool
  supervised : Id → Bool
  spool : Id → Bool
  alive : Bool
  table : Id → Option Live

/-- Proof-side. No task yet, with an executor. -/
def St.init : St :=
  ⟨fun _ => false, fun _ => false, fun _ => false, fun _ => false, fun _ => 0, fun _ => false,
    fun _ => false, fun _ => false, fun _ => false, true, fun _ => none⟩

/-- The transitions of one journal's background tasks (`crates/core/src/task.rs:1562`). -/
inductive Step : St → St → Prop
  /-- A call returns a receipt: its result and `TaskStarted` in one batch
  (H-receipt; `Tasks::promote`, `crates/core/src/task.rs:1562-1609`; `take_facts`,
  `crates/core/src/task.rs:993-1004`). A supervised command has its spool before it starts
  (`crates/core/src/tools/bash.rs:476-493`). -/
  | start (s : St) (t : Id) (sup : Bool) (ha : s.alive = true) (hf : s.started t = false) :
      Step s { s with started := upd s.started t true, opened := upd s.opened t true,
                      supervised := upd s.supervised t sup, spool := upd s.spool t sup,
                      table := upd s.table t (some .running) }
  /-- The task's work ends (the operation's future completes in the table). -/
  | finish (s : St) (t : Id) (ha : s.alive = true) (hr : s.table t = some .running) :
      Step s { s with table := upd s.table t (some .finished) }
  /-- Its completion notice is accepted: the notice and `TaskNotified` in one
  batch (H-report; `take_notification`, `crates/core/src/task.rs:1655-1682`;
  `append_task_notifications`, `crates/core/src/agent.rs:3116-3163`). -/
  | notify (s : St) (t : Id) (ha : s.alive = true) (hr : s.table t = some .finished)
      (ho : s.opened t = true) (hn : s.notified t = false) :
      Step s { s with notified := upd s.notified t true, told := upd s.told t true,
                      tells := upd s.tells t (s.tells t + 1) }
  /-- The notice of a lost task is accepted: the notice and `TaskSettled` in
  one batch (`take_notification`, `crates/core/src/task.rs:1673-1675`). -/
  | notifyLost (s : St) (t : Id) (ha : s.alive = true) (hr : s.table t = some .lost)
      (ho : s.opened t = true) (hn : s.notified t = false) :
      Step s { s with opened := upd s.opened t false, told := upd s.told t true,
                      tells := upd s.tells t (s.tells t + 1) }
  /-- The model collects it: the collect's result and `TaskSettled` in one
  batch (H-report; `Tasks::take` and `result_or_state`, `crates/core/src/task.rs:1380-1460`).
  A lost task's result says it was lost (`restore_lost`, `crates/core/src/task.rs:888-892`). -/
  | collect (s : St) (t : Id) (ha : s.alive = true)
      (hr : s.table t = some .finished ∨ s.table t = some .lost) (ho : s.opened t = true) :
      Step s { s with opened := upd s.opened t false, collected := upd s.collected t true }
  /-- The model cancels it: the cancel's result and `TaskSettled` in one batch
  (`Tasks::cancel`, `crates/core/src/task.rs:1695-1715`). -/
  | cancel (s : St) (t : Id) (ha : s.alive = true) (ho : s.opened t = true) :
      Step s { s with opened := upd s.opened t false, cancelled := upd s.cancelled t true,
                      table := upd s.table t none }
  /-- A settled task's spool is removed (`collect_dirs`, after the batch:
  `crates/core/src/agent.rs:3437-3446`; or at the next replay, `crates/core/src/agent.rs:905-915`). -/
  | dropSpool (s : St) (t : Id) (ho : s.opened t = false) :
      Step s { s with spool := upd s.spool t false }
  /-- The executor exits: the table (`task::Inner::tasks`, `crates/core/src/task.rs:246`) is gone. -/
  | crash (s : St) (ha : s.alive = true) :
      Step s { s with alive := false, table := fun _ => none }
  /-- Replay (`reattach_tasks`, `crates/core/src/agent.rs:898-978`): every open task of this
  journal is registered again under its handle; one whose spool is here runs
  its call again, which reattaches (`Tasks::reattach`, `crates/core/src/task.rs:851-871`); any
  other is lost (`Tasks::restore_lost`, `crates/core/src/task.rs:877-929`). -/
  | recover (s : St) (ha : s.alive = false) :
      Step s { s with alive := true,
                      table := fun t => if s.opened t then
                        (if s.spool t then some .running else some .lost) else none }

/-- Proof-side. The states the tasks of a journal can reach. -/
inductive Reach : St → Prop
  | init : Reach St.init
  | step {s s' : St} : Reach s → Step s s' → Reach s'

/-- Proof-side. The inductive invariant of the task model. -/
structure Inv (s : St) : Prop where
  os : ∀ t, s.opened t = true → s.started t = true
  ot : s.alive = true → ∀ t, s.opened t = true → s.table t ≠ none
  keep : ∀ t, s.started t = true →
    s.opened t = true ∨ s.told t = true ∨ s.collected t = true ∨ s.cancelled t = true
  sp : ∀ t, s.supervised t = true → s.opened t = true → s.spool t = true
  cnt : ∀ t, s.tells t = if s.told t then 1 else 0
  tn : ∀ t, s.told t = true → s.notified t = true ∨ s.opened t = false
  ns : ∀ t, s.notified t = true → s.started t = true
  ts : ∀ t, s.told t = true → s.started t = true
  dead : s.alive = false → ∀ t, s.table t = none

theorem Reach.inv {s : St} (h : Reach s) : Inv s := by
  induction h with
  | init => constructor <;> simp [St.init]
  | step _ st ih =>
    obtain ⟨os, ot, keep, sp, cnt, tn, ns, ts, dead⟩ := ih
    cases st <;> (constructor <;> grind [upd])

/-- **Taken back.** Whoever has the journal open holds every task it has open:
after a restart each is registered again, reattached or lost. -/
theorem open_task_is_held {s : St} (h : Reach s) (ha : s.alive = true) (t : Id)
    (ho : s.opened t = true) : s.table t ≠ none :=
  (Reach.inv h).ot ha t ho

/-- **Never silently dropped.** A task the journal started is still open in
it (so the next executor takes it back), or its end is in history: a
completion notice naming it, the result of collecting it, or the model's own
cancel. -/
theorem task_never_dropped {s : St} (h : Reach s) (t : Id) (hs : s.started t = true) :
    s.opened t = true ∨ s.told t = true ∨ s.collected t = true ∨ s.cancelled t = true :=
  (Reach.inv h).keep t hs

/-- **Told once.** A task's completion (or loss) is announced at most once,
across any number of restarts. -/
theorem told_once {s : St} (h : Reach s) (t : Id) : s.tells t ≤ 1 := by
  have := (Reach.inv h).cnt t
  split at this <;> omega

/-- **A missing spool means settled or never supervised.** The spool of an
open supervised task is there for a later executor to reattach. -/
theorem spool_kept_while_open {s : St} (h : Reach s) (t : Id) (hsup : s.supervised t = true)
    (ho : s.opened t = true) : s.spool t = true :=
  (Reach.inv h).sp t hsup ho

/-- **An open task whose notice is owed keeps the journal in need of an
executor** (`Durable::needs_work_at`, `crates/core/src/durable.rs:297-306`), so a daemon
restart adopts it like a running turn. -/
theorem owed_notice_needs_work (d : D) (t : Id) (h : d.tasks t = some ⟨true, false⟩) :
    d.needsWorkAt :=
  Or.inr ⟨t, _, h, rfl, rfl⟩

end Bruh.Durable.Tasks
