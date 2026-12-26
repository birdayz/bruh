/-
  Bruh.Lifecycle.Tasks — the operation table of one agent.

  Models `bruh_core::task::Tasks` (crates/core/src/task.rs) together with the
  two places that drive it: `scheduling::Batch::resolve_observed`
  (crates/core/src/scheduling.rs:43-124) and the nested host call
  (crates/core/src/execution.rs:1464-1560).

  One list element is one task id (`Inner::next`, task.rs:236, never reused).
  It carries the table entry (`Task`, task.rs:64-101) *and* the spawned worker
  future (`spawn_owned`, task.rs:1059-1132), which the code keeps apart: an
  entry can be removed while its worker is still being dropped, and a worker
  can end while its entry stays.

  Every action is one critical section of the code (one `inner.lock()`), so a
  list of actions is an arbitrary interleaving of threads, tokio tasks, model
  requests and the runtime dropping aborted futures.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Models `task::State` (task.rs:41-49). -/
inductive St where
  | queued | running | finished | failed | cancelled
  deriving DecidableEq, Repr

/-- Models `is_open` (task.rs:552-554): outstanding work, started or not. -/
def St.isOpen : St → Bool
  | .queued | .running => true
  | _ => false

/-- Which execution pool a worker draws its permit from: `Tasks::slots`
    (foreground, task.rs:572-574, `spawn_foreground` task.rs:923-939),
    `Tasks::background_slots` (task.rs:575-577, `spawn_with` task.rs:744-760), or none
    for a coordinator (`spawn_coordinator`, task.rs:941-957). -/
inductive Pool where
  | fg | bg | coord
  deriving DecidableEq, Repr

/-- Where the worker future of `spawn_owned` is (task.rs:1059-1128).
    `waiting`: at `slots.acquire_owned().await` (task.rs:1061-1064).
    `body`: at `fut.catch_unwind().await` (task.rs:1084).
    `epilogue`: recorded a visible result, about to push its completion marker
    (task.rs:1122-1127; no await point, so it cannot be cancelled there).
    `gone`: returned, or dropped by the runtime after an abort. -/
inductive Worker where
  | none | waiting | body | epilogue | gone
  deriving DecidableEq, Repr

/-- The worker's future still exists: it has not returned and the runtime has
    not dropped it (`spawn_owned`, task.rs:1059-1128). -/
def Worker.alive : Worker → Bool
  | .waiting | .body | .epilogue => true
  | _ => false

/-- One task id: its table entry (`Task`, task.rs:64-101) and its worker
    (`spawn_owned`, task.rs:1059-1128). -/
structure Task where
  /-- The entry is in `Inner::tasks` (hidden entries are removed once consumed
      or cancelled: task.rs:1256-1260, 1510-1516). -/
  present : Bool := true
  st : St
  pool : Pool
  /-- `Task::visible` (task.rs:82): a background task the model was given a
      receipt for. Foreground work is owned here but hidden. -/
  visible : Bool
  /-- Taken back from the journal after a restart (`restore_lost`, `reattach`). -/
  restored : Bool := false
  /-- `Task::result.is_some()` (task.rs:76). -/
  result : Bool := false
  /-- `Task::collected.is_some()` (task.rs:78). -/
  collected : Bool := false
  /-- `Task::notified` (task.rs:80). -/
  notified : Bool := false
  /-- `Task::observers` (task.rs:83). -/
  observers : Nat := 0
  /-- `Task::handle.is_some()` (task.rs:84): the worker's `JoinHandle`. -/
  handle : Bool := false
  /-- `Task::lost` (task.rs:93). -/
  lost : Bool := false
  /-- `Task::open_in_journal` (task.rs:91). -/
  openJ : Bool := false
  worker : Worker := .none
  /-- `JoinHandle::abort` was called on the worker. -/
  aborted : Bool := false
  /-- Between the two critical sections of `spawn_owned` (task.rs:977-1027
      and task.rs:1134-1143): the worker is spawned, its handle not yet installed. -/
  installing : Bool := false
  /-- The worker holds a permit of `pool` (`_slot`, task.rs:1061-1064). -/
  holds : Bool := false
  /-- Ghost: how often the stored result was handed to a collector. -/
  delivered : Nat := 0
  /-- Ghost: how many completion notices the agent accepted. -/
  notices : Nat := 0
  /-- Ghost: `TaskStarted` facts produced (task.rs:1385-1398). -/
  starts : Nat := 0
  /-- Ghost: `TaskSettled` facts produced (`Inner::settle`, task.rs:266-281). -/
  settles : Nat := 0
  /-- `TaskFinished(id)` markers in the inbox (crates/core/src/inbox.rs:1652-1654). -/
  markers : Nat := 0
  /-- Ghost: one of its markers was discarded while something observed it. -/
  hazard : Bool := false
  deriving DecidableEq, Repr

/-- The table (`Inner`, task.rs:235-238). -/
structure State where
  /-- `Inner::closed` (task.rs:238). -/
  closed : Bool := false
  /-- Ghost: closed by `close_inner` (task.rs:412-443), which also cancels. -/
  hard : Bool := false
  tasks : List Task := []
  deriving DecidableEq, Repr

/-- `MAX_RUNNING` (task.rs:39). -/
def maxRunning : Nat := 8

/-- The worker of `t` holds a permit of pool `p` (`_slot`, task.rs:1061-1064). -/
def holdsIn (p : Pool) (t : Task) : Bool := t.holds && t.pool == p

/-- Permits of pool `p` held: what its semaphore has given out (`Tasks::slots`,
    task.rs:572-574; `Tasks::background_slots`, task.rs:575-577). -/
def used (p : Pool) (s : State) : Nat := s.tasks.countP (holdsIn p)

/-! ## The operations, one task at a time -/

/-- `Inner::settle` (task.rs:266-281): record `TaskSettled`, once. -/
def Task.settle (t : Task) : Task :=
  if t.openJ && t.visible then { t with openJ := false, settles := t.settles + 1 } else t

/-- `spawn_owned`, first critical section (task.rs:977-1036): reserve the
    entry; a closed table cancels it at once and drops the future inline. -/
def Task.spawned (closed : Bool) (pool : Pool) (visible : Bool) : Task :=
  if closed then { st := .cancelled, pool := pool, visible := visible }
  else { st := .queued, pool := pool, visible := visible, worker := .waiting, installing := true }

/-- `reattach` (task.rs:790-810): `spawn_owned` under the handle the journal
    recorded; the task is open in its journal from the start. -/
def Task.reattached (closed : Bool) (notified : Bool) : Task :=
  { Task.spawned closed .bg true with restored := true, openJ := true, starts := 1, notified := notified }

/-- `restore_lost` (task.rs:816-866): failed, lost unless its notice was
    delivered before the restart; a marker is queued for an unnotified one. -/
def Task.restoredLost (notified : Bool) : Task :=
  { st := .failed, pool := .bg, visible := true, restored := true, result := true,
    notified := notified, lost := !notified, openJ := true, starts := 1,
    markers := if notified then 0 else 1 }

/-- `spawn_owned`, second critical section (task.rs:1134-1143): install the
    handle, or abort the worker if cancellation won meanwhile. -/
def Task.install (closed : Bool) (t : Task) : Task :=
  if t.installing then
    if !closed && t.present && t.st.isOpen then { t with installing := false, handle := true }
    else { t with installing := false, aborted := true }
  else t

/-- The worker takes a permit and checks its entry (task.rs:1061-1081).
    `free`: a permit of its pool is available. -/
def Task.start (closed free : Bool) (t : Task) : Task :=
  if t.worker == .waiting then
    if t.pool != .coord && !free then t
    else if closed || !t.present || t.st != .queued then { t with worker := .gone }
    else { t with st := .running, worker := .body, holds := t.pool != .coord }
  else t

/-- The worker's future completed (task.rs:1084-1121): record the result
    unless cancellation already settled the task. -/
def Task.finish (err : Bool) (t : Task) : Task :=
  if t.worker == .body then
    if !t.present || t.st != .running then { t with worker := .gone, holds := false }
    else if t.visible then
      { t with st := if err then .failed else .finished, result := true, handle := false,
               worker := .epilogue }
    else
      { t with st := if err then .failed else .finished, result := true, handle := false,
               worker := .gone, holds := false }
  else t

/-- The worker pushes its completion marker (task.rs:1125-1127). -/
def Task.push (t : Task) : Task :=
  if t.worker == .epilogue then { t with worker := .gone, holds := false, markers := t.markers + 1 }
  else t

/-- The runtime drops an aborted worker at an await point (`spawn_owned` has
    two: task.rs:1061-1064 and task.rs:1084): the tool's future and everything it owns
    (its process groups) go with it. The aborts are `Tasks::cancel`
    (task.rs:1480-1505) and `close_inner` (task.rs:417-428). -/
def Task.dropWorker (t : Task) : Task :=
  if t.aborted && (t.worker == .waiting || t.worker == .body) then
    { t with worker := .gone, holds := false }
  else t

/-- `Tasks::cancel` (task.rs:1480-1505). -/
def Task.cancel (t : Task) : Task :=
  if t.present && t.st.isOpen then
    Task.settle { t with st := .cancelled, aborted := t.aborted || t.handle, handle := false }
  else t

/-- `Tasks::cancel_attached` (task.rs:1510-1516): what `Attached::drop`
    (scheduling.rs:165-171) and `NestedWork::drop` (execution.rs:1871-1877) run. -/
def Task.cancelAttached (t : Task) : Task :=
  let t' := t.cancel
  if t'.present && !t'.visible then { t' with present := false } else t'

/-- `Tasks::promote` (task.rs:1365-1409). Only ever called on a task the
    calling invocation just admitted (scheduling.rs:73, 82, 116;
    execution.rs:1518), never on one taken back from a journal. -/
def Task.promote (t : Task) : Task :=
  if !t.present || t.restored then t
  else if !t.st.isOpen && !t.result then t
  else
    let t1 := { t with visible := true,
                       markers := if !t.visible && t.result then t.markers + 1 else t.markers }
    if !t1.openJ then { t1 with openJ := true, starts := t1.starts + 1 } else t1

/-- `Tasks::result_or_state` (task.rs:1234-1265), the one place a result is
    consumed (`wait_result`, `collect_now`, `collect_for`). -/
def Task.collect (t : Task) : Task :=
  if !t.present then t
  else if t.st.isOpen then t
  else
    let t1 :=
      if t.result then
        let t2 := { t with result := false, delivered := t.delivered + 1 }
        if t.visible then Task.settle { t2 with collected := true } else t2
      else t
    if !t.visible then { t1 with present := false } else t1

/-- `Tasks::observe` (task.rs:1163-1172). -/
def Task.observe (t : Task) : Task :=
  if t.present then { t with observers := t.observers + 1 } else t

/-- `Observation::drop` (task.rs:518-528). -/
def Task.unobserve (t : Task) : Task :=
  if t.present && t.observers > 0 then { t with observers := t.observers - 1 } else t

/-- `Tasks::eligible` (task.rs:1431-1433), for an entry that exists. -/
def Task.eligible (t : Task) : Bool :=
  t.present && t.visible && t.result && !t.notified && t.observers == 0

/-- The agent drains a `TaskFinished` marker at a model-step boundary
    (`accept_inbox`, agent.rs:2915-2929) and claims the notification
    (`take_notification`, task.rs:1450-1472). At a boundary no direct call of
    this agent is in flight, so nothing observes a visible task. -/
def Task.drain (t : Task) : Task :=
  if t.markers > 0 && t.observers == 0 then
    let t1 := { t with markers := t.markers - 1 }
    if t1.eligible then
      let t2 := { t1 with notified := true, notices := t1.notices + 1 }
      if t2.lost then t2.settle else t2
    else t1
  else t

/-- The same drain while the task *is* observed: the marker is not eligible
    and is discarded (agent.rs:2923-2928). No code path does this today. -/
def Task.drainObserved (t : Task) : Task :=
  if t.markers > 0 && t.observers > 0 then { t with markers := t.markers - 1, hazard := true } else t

/-- `close_inner` on one entry (task.rs:417-428): abort, cancel what is open.
    It does not settle: the journal keeps the task for the next executor. -/
def Task.closeOne (t : Task) : Task :=
  if t.present then
    { t with aborted := t.aborted || t.handle, handle := false,
             st := if t.st.isOpen then .cancelled else t.st }
  else t

/-! ## The table's actions -/

/-- The table's actions, one per critical section of task.rs. Each is named
    after the operation above that cites its code; admission is
    task.rs:744-760, 923-939 and task.rs:941-957. -/
inductive Act where
  /-- Admit work (`spawn_foreground`, `spawn_with`, `spawn_coordinator`). -/
  | spawn (pool : Pool) (visible : Bool)
  | reattach (notified : Bool)
  | restoreLost (notified : Bool)
  | install (i : Nat)
  | start (i : Nat)
  | finish (i : Nat) (err : Bool)
  | push (i : Nat)
  | dropWorker (i : Nat)
  | cancel (i : Nat)
  | cancelAttached (i : Nat)
  | promote (i : Nat)
  | collect (i : Nat)
  | observe (i : Nat)
  | unobserve (i : Nat)
  | drain (i : Nat)
  | drainObserved (i : Nat)
  /-- `close_inner`: `cancel_all`, `Activity::close`, `Agent::drop`. -/
  | close
  /-- `interrupt_and_shutdown` (task.rs:1597-1601): `closed = true` alone. -/
  | interruptClose
  deriving DecidableEq, Repr

/-- The pool of task `i`, for the permit check of `start` (task.rs:1061-1064). -/
def poolOf (s : State) (i : Nat) : Pool :=
  match s.tasks[i]? with
  | some t => t.pool
  | none => .coord

/-- A permit of task `i`'s pool is free (`Semaphore::acquire_owned`, task.rs:1062). -/
def hasPermit (s : State) (i : Nat) : Bool :=
  decide (used (poolOf s i) s < maxRunning)

/-- The table's step function: one case per critical section of task.rs (one
    `inner.lock()`), each delegating to the operation above that cites its
    code. `close` is `close_inner` (task.rs:412-443); `interruptClose` is the
    first step of `interrupt_and_shutdown` (task.rs:1597-1601). -/
def apply (s : State) : Act → State
  | .spawn pool visible => { s with tasks := s.tasks ++ [Task.spawned s.closed pool visible] }
  | .reattach n => { s with tasks := s.tasks ++ [Task.reattached s.closed n] }
  | .restoreLost n => { s with tasks := s.tasks ++ [Task.restoredLost n] }
  | .install i => { s with tasks := modAt s.tasks i (Task.install s.closed) }
  | .start i => { s with tasks := modAt s.tasks i (Task.start s.closed (hasPermit s i)) }
  | .finish i err => { s with tasks := modAt s.tasks i (Task.finish err) }
  | .push i => { s with tasks := modAt s.tasks i Task.push }
  | .dropWorker i => { s with tasks := modAt s.tasks i Task.dropWorker }
  | .cancel i => { s with tasks := modAt s.tasks i Task.cancel }
  | .cancelAttached i => { s with tasks := modAt s.tasks i Task.cancelAttached }
  | .promote i => { s with tasks := modAt s.tasks i Task.promote }
  | .collect i => { s with tasks := modAt s.tasks i Task.collect }
  | .observe i => { s with tasks := modAt s.tasks i Task.observe }
  | .unobserve i => { s with tasks := modAt s.tasks i Task.unobserve }
  | .drain i => { s with tasks := modAt s.tasks i Task.drain }
  | .drainObserved i => { s with tasks := modAt s.tasks i Task.drainObserved }
  | .close => { s with closed := true, hard := true, tasks := s.tasks.map Task.closeOne }
  | .interruptClose => { s with closed := true }

/-- A fresh table (`Tasks::with_inbox`, task.rs:639-667). -/
def init : State := {}

/-- Proof-side: the states the table can be in. -/
def Reachable (s : State) : Prop := ∃ acts, s = run apply init acts

end Bruh.Lifecycle.Tasks
