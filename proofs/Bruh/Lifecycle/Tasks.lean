/-
  Bruh.Lifecycle.Tasks — the operation table of one agent.

  Models `bruh_core::task::Tasks` (crates/core/src/task.rs) together with the
  two places that drive it: `scheduling::Batch::resolve_observed`
  (crates/core/src/scheduling.rs:43-125) and the nested host call
  (crates/core/src/execution.rs:1472-1644).

  One list element is one task id (`Inner::next`, task.rs:245, never reused).
  It carries the table entry (`Task`, task.rs:69-110) *and* the spawned worker
  future (`spawn_owned`, task.rs:1190-1323), which the code keeps apart: an
  entry can be removed while its worker is still being dropped, and a worker
  can end while its entry stays.

  Every action is one critical section of the code (one `inner.lock()`) or one
  step a worker takes by itself (it takes a permit, it gives one back), so a
  list of actions is an arbitrary interleaving of threads, tokio tasks, model
  requests and the runtime dropping aborted futures.

  Two runs of steps that the code takes one after the other, with no await
  between, are one action each here: a worker takes its permit and marks its
  entry `running` (`Task.start`), and when its tool's future completes it
  drops its permit and records its result (`Task.finish`). Within each a worker
  holds its permit while it is not yet, or no longer, running its tool's
  future. Two statements are exact only up to these merges:
  `permit_holder_is_running`, and that `Task.release` is enabled for a worker
  that holds a foreground permit after its handoff. What they say of the code
  is that such a worker needs only steps of its own.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Models `task::State` (task.rs:46-54). -/
inductive St where
  | queued | running | finished | failed | cancelled
  deriving DecidableEq, Repr

/-- Models `is_open` (task.rs:603-605): outstanding work, started or not. -/
def St.isOpen : St → Bool
  | .queued | .running => true
  | _ => false

/-- Which execution pool a worker draws its permit from (`Pool`,
    task.rs:611-619): `Tasks::slots` (foreground, task.rs:633-635,
    `spawn_foreground` task.rs:1036-1052), `Tasks::background_slots`
    (task.rs:636-638, `spawn_with` task.rs:807-823), or none for a coordinator
    (`spawn_coordinator`, task.rs:1054-1074). -/
inductive Pool where
  | fg | bg | coord
  deriving DecidableEq, Repr

/-- Where the worker future of `spawn_owned` is (task.rs:1190-1323).
    `waiting`: at its permit, `slots.acquire_owned().await`. Foreground work
    waits there for a foreground permit or for its handoff, and after the
    handoff for a background permit (task.rs:1196-1213).
    `body`: at the tool's future, which foreground work polls beside its
    handoff (task.rs:1233-1252).
    `epilogue`: recorded a visible result, about to push its completion marker
    (task.rs:1317-1322; no await point, so it cannot be cancelled there).
    `gone`: returned, or dropped by the runtime after an abort. -/
inductive Worker where
  | none | waiting | body | epilogue | gone
  deriving DecidableEq, Repr

/-- The worker's future still exists: it has not returned and the runtime has
    not dropped it (`spawn_owned`, task.rs:1190-1323). -/
def Worker.alive : Worker → Bool
  | .waiting | .body | .epilogue => true
  | _ => false

/-- One task id: its table entry (`Task`, task.rs:69-110) and its worker
    (`spawn_owned`, task.rs:1190-1323). -/
structure Task where
  /-- The entry is in `Inner::tasks` (hidden entries are removed once consumed
      or cancelled: task.rs:1451-1455, 1725-1731). -/
  present : Bool := true
  st : St
  /-- The pool its worker draws on. Foreground work handed off before it
      started leaves the foreground pool for the background one
      (`Task.requeue`). -/
  pool : Pool
  /-- `Task::visible` (task.rs:87): a background task the model was given a
      receipt for. Foreground work is owned here but hidden. -/
  visible : Bool
  /-- Taken back from the journal after a restart (`restore_lost`, `reattach`). -/
  restored : Bool := false
  /-- `Task::result.is_some()` (task.rs:81). -/
  result : Bool := false
  /-- `Task::collected.is_some()` (task.rs:83). -/
  collected : Bool := false
  /-- `Task::notified` (task.rs:85). -/
  notified : Bool := false
  /-- `Task::observers` (task.rs:88). -/
  observers : Nat := 0
  /-- `Task::handle.is_some()` (task.rs:92): the worker's `JoinHandle`. -/
  handle : Bool := false
  /-- `Task::lost` (task.rs:101). -/
  lost : Bool := false
  /-- `Task::open_in_journal` (task.rs:99). -/
  openJ : Bool := false
  worker : Worker := .none
  /-- `JoinHandle::abort` was called on the worker. -/
  aborted : Bool := false
  /-- Between the two critical sections of `spawn_owned` (task.rs:1109-1157
      and task.rs:1329-1338): the worker is spawned, its handle not yet installed. -/
  installing : Bool := false
  /-- The worker holds a permit of `pool` (`slot`, task.rs:1196-1213): from
      `Task.start` until its tool's future completes (task.rs:1253), or until
      its handoff takes the permit back (task.rs:1241-1248). -/
  holds : Bool := false
  /-- Ghost: how often the stored result was handed to a collector. -/
  delivered : Nat := 0
  /-- Ghost: how many completion notices the agent accepted. -/
  notices : Nat := 0
  /-- Ghost: `TaskStarted` facts produced (task.rs:1585-1605). -/
  starts : Nat := 0
  /-- Ghost: `TaskSettled` facts produced (`Inner::settle`, task.rs:286-312). -/
  settles : Nat := 0
  /-- `TaskFinished(id)` markers in the inbox (crates/core/src/inbox.rs:1802-1804). -/
  markers : Nat := 0
  /-- `Task::marker_owed` (task.rs:91): one of its markers was drained while
      something observed it, and its notice is still owed. -/
  markerOwed : Bool := false
  /-- Ghost: observations that ended owing the marker (task.rs:562-574) and
      have not pushed it yet (task.rs:575-577). -/
  requeues : Nat := 0
  /-- A call that a script awaits (crates/core/src/execution.rs:1530-1545):
      foreground work that no invocation hands off (`Task.promote`). -/
  nested : Bool := false
  deriving DecidableEq, Repr

/-- The table (`Inner`, task.rs:244-247). -/
structure State where
  /-- `Inner::closed` (task.rs:247). -/
  closed : Bool := false
  /-- Ghost: closed by `close_inner` (task.rs:454-485), which also cancels. -/
  hard : Bool := false
  tasks : List Task := []
  deriving DecidableEq, Repr

/-- `MAX_RUNNING` (task.rs:44). -/
def maxRunning : Nat := 8

/-- The worker of `t` holds a permit of pool `p` (`slot`, task.rs:1196-1213). -/
def holdsIn (p : Pool) (t : Task) : Bool := t.holds && t.pool == p

/-- Permits of pool `p` held: what its semaphore has given out (`Tasks::slots`,
    task.rs:633-635; `Tasks::background_slots`, task.rs:636-638). -/
def used (p : Pool) (s : State) : Nat := s.tasks.countP (holdsIn p)

/-! ## The operations, one task at a time -/

/-- `Inner::settle` (task.rs:286-312): record `TaskSettled`, once. -/
def Task.settle (t : Task) : Task :=
  if t.openJ && t.visible then { t with openJ := false, settles := t.settles + 1 } else t

/-- `spawn_owned`, first critical section (task.rs:1109-1166): reserve the
    entry; a closed table cancels it at once and drops the future inline. -/
def Task.spawned (closed : Bool) (pool : Pool) (visible : Bool) : Task :=
  if closed then { st := .cancelled, pool := pool, visible := visible }
  else { st := .queued, pool := pool, visible := visible, worker := .waiting, installing := true }

/-- A call that a script awaits: the nested host call admits it as foreground
    work, hidden (`spawn_foreground`, crates/core/src/execution.rs:1530-1545). -/
def Task.spawnedNested (closed : Bool) : Task :=
  { Task.spawned closed .fg false with nested := true }

/-- `reattach` (task.rs:851-871): `spawn_owned` under the handle the journal
    recorded; the task is open in its journal from the start. -/
def Task.reattached (closed : Bool) (notified : Bool) : Task :=
  { Task.spawned closed .bg true with restored := true, openJ := true, starts := 1, notified := notified }

/-- `restore_lost` (task.rs:877-928): failed, lost unless its notice was
    delivered before the restart; a marker is queued for an unnotified one. -/
def Task.restoredLost (notified : Bool) : Task :=
  { st := .failed, pool := .bg, visible := true, restored := true, result := true,
    notified := notified, lost := !notified, openJ := true, starts := 1,
    markers := if notified then 0 else 1 }

/-- `spawn_owned`, second critical section (task.rs:1329-1338): install the
    handle, or abort the worker if cancellation won meanwhile. -/
def Task.install (closed : Bool) (t : Task) : Task :=
  if t.installing then
    if !closed && t.present && t.st.isOpen then { t with installing := false, handle := true }
    else { t with installing := false, aborted := true }
  else t

/-- The worker takes a permit of its pool and checks its entry
    (task.rs:1196-1230). `free`: a permit of that pool is available.
    Foreground work whose handoff was already signalled still takes a
    foreground permit that is free at that moment (the choice prefers the
    permit, task.rs:1203-1210); `Task.release` then gives it back. -/
def Task.start (closed free : Bool) (t : Task) : Task :=
  if t.worker == .waiting then
    if t.pool != .coord && !free then t
    else if closed || !t.present || t.st != .queued then { t with worker := .gone }
    else { t with st := .running, worker := .body, holds := t.pool != .coord }
  else t

/-- The worker's future completed (task.rs:1249-1308): the worker drops its
    permit (task.rs:1253) and records the result, unless cancellation already
    settled the task. -/
def Task.finish (err : Bool) (t : Task) : Task :=
  if t.worker == .body then
    if !t.present || t.st != .running then { t with worker := .gone, holds := false }
    else if t.visible then
      { t with st := if err then .failed else .finished, result := true, handle := false,
               worker := .epilogue, holds := false }
    else
      { t with st := if err then .failed else .finished, result := true, handle := false,
               worker := .gone, holds := false }
  else t

/-- The worker pushes its completion marker (task.rs:1320-1322). It holds no
    permit by then: `Task.finish` dropped it. -/
def Task.push (t : Task) : Task :=
  if t.worker == .epilogue then { t with worker := .gone, markers := t.markers + 1 } else t

/-- The runtime drops an aborted worker at an await point (`spawn_owned` has
    two: its permit, task.rs:1196-1213, and the tool's future,
    task.rs:1243-1252): the tool's future and everything it owns (its process
    groups) go with it, and so does its permit. The aborts are `Tasks::cancel`
    (task.rs:1695-1720) and `close_inner` (task.rs:459-470). -/
def Task.dropWorker (t : Task) : Task :=
  if t.aborted && (t.worker == .waiting || t.worker == .body) then
    { t with worker := .gone, holds := false }
  else t

/-- `Tasks::cancel` (task.rs:1695-1720). -/
def Task.cancel (t : Task) : Task :=
  if t.present && t.st.isOpen then
    Task.settle { t with st := .cancelled, aborted := t.aborted || t.handle, handle := false }
  else t

/-- `Tasks::cancel_attached` (task.rs:1725-1731): what `Attached::drop`
    (scheduling.rs:171-177) and `NestedWork::drop` (execution.rs:1885-1891) run. -/
def Task.cancelAttached (t : Task) : Task :=
  let t' := t.cancel
  if t'.present && !t'.visible then { t' with present := false } else t'

/-- `Tasks::promote` (task.rs:1562-1614). For foreground work it also signals
    the handoff (task.rs:1574-1576), on which the worker acts by itself:
    `Task.requeue` or `Task.release`. Only ever called on a task the calling
    invocation just admitted (scheduling.rs:73, 82, 117; execution.rs:1525):
    never on one taken back from a journal, and never on a call that a script
    awaits, for which the nested host call waits and has no handoff
    (execution.rs:1530-1545). -/
def Task.promote (t : Task) : Task :=
  if !t.present || t.restored || t.nested then t
  else if !t.st.isOpen && !t.result then t
  else
    let t1 := { t with visible := true,
                       markers := if !t.visible && t.result then t.markers + 1 else t.markers }
    if !t1.openJ then { t1 with openJ := true, starts := t1.starts + 1 } else t1

/-- The worker of foreground work, still waiting for a foreground permit,
    learns of its handoff and waits for a background permit instead
    (task.rs:1201-1210): not started, it is queued work like any background
    task. The handoff is signalled where the task becomes visible
    (task.rs:1574-1580), and foreground work becomes visible nowhere else, so
    `visible` stands for the signal. -/
def Task.requeue (t : Task) : Task :=
  if t.worker == .waiting && t.pool == .fg && t.visible then { t with pool := .bg } else t

/-- The worker of foreground work, running its tool's future with a foreground
    permit, learns of its handoff and gives the permit back
    (task.rs:1241-1248). The future keeps running, polled by the same worker,
    and counts against neither pool: already running, it does not queue for a
    background permit. -/
def Task.release (t : Task) : Task :=
  if t.worker == .body && t.pool == .fg && t.visible && t.holds then { t with holds := false }
  else t

/-- `Tasks::result_or_state` (task.rs:1429-1460), the one place a result is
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

/-- `Tasks::observe` (task.rs:1358-1367). -/
def Task.observe (t : Task) : Task :=
  if t.present then { t with observers := t.observers + 1 } else t

/-- `Tasks::eligible` (task.rs:1636-1638), for an entry that exists. -/
def Task.eligible (t : Task) : Bool :=
  t.present && t.visible && t.result && !t.notified && t.observers == 0

/-- `Observation::drop` (task.rs:560-580), its critical section
    (task.rs:562-574). The last observer to go clears `marker_owed`, and
    decides to queue the marker again when a marker was drained during the
    observation and the notice is still owed. The push itself comes after the
    lock (`Task.pushOwed`). -/
def Task.unobserve (t : Task) : Task :=
  if t.present && t.observers > 0 then
    let t1 := { t with observers := t.observers - 1 }
    if t1.observers == 0 then
      { t1 with markerOwed := false,
                requeues := if t.markerOwed && t1.eligible then t1.requeues + 1 else t1.requeues }
    else t1
  else t

/-- An observation that ended owing the marker pushes it, after its critical
    section (`push_task_finished`, task.rs:575-577). -/
def Task.pushOwed (t : Task) : Task :=
  if t.requeues > 0 then { t with requeues := t.requeues - 1, markers := t.markers + 1 } else t

/-- The agent drains a `TaskFinished` marker at a model-step boundary
    (`accept_inbox`, agent.rs:3077-3100) and claims the notification
    (`take_notification`, task.rs:1655-1687). At a boundary no direct call of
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
    and is discarded (agent.rs:3091-3099), and `take_notification` records
    that the notice is still owed (task.rs:1658-1665). No code path drains
    during an observation today; the table does not depend on that. -/
def Task.drainObserved (t : Task) : Task :=
  if t.markers > 0 && t.observers > 0 then
    { t with markers := t.markers - 1,
             markerOwed := t.markerOwed || (t.present && t.visible && t.result && !t.notified) }
  else t

/-- `close_inner` on one entry (task.rs:459-470): abort, cancel what is open.
    It does not settle: the journal keeps the task for the next executor. -/
def Task.closeOne (t : Task) : Task :=
  if t.present then
    { t with aborted := t.aborted || t.handle, handle := false,
             st := if t.st.isOpen then .cancelled else t.st }
  else t

/-! ## The table's actions -/

/-- The table's actions, one per critical section of task.rs or step of a
    worker. Each is named after the operation above that cites its code;
    admission is task.rs:807-823, 1036-1052 and task.rs:1054-1074. -/
inductive Act where
  /-- Admit work (`spawn_foreground`, `spawn_with`, `spawn_coordinator`). The
      code admits foreground work and coordinators hidden and background work
      visible; the model allows every pair, which only adds executions. -/
  | spawn (pool : Pool) (visible : Bool)
  /-- A script's nested host call admits the command it awaits
      (`Task.spawnedNested`). -/
  | spawnNested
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
  /-- The worker of handed-off work leaves the foreground queue (`Task.requeue`). -/
  | requeue (i : Nat)
  /-- The worker of handed-off work gives its foreground permit back
      (`Task.release`). -/
  | release (i : Nat)
  | collect (i : Nat)
  | observe (i : Nat)
  | unobserve (i : Nat)
  | drain (i : Nat)
  | drainObserved (i : Nat)
  /-- An observation that ended owing the marker pushes it (`Task.pushOwed`). -/
  | pushOwed (i : Nat)
  /-- `close_inner`: `cancel_all`, `Activity::close`, `Agent::drop`. -/
  | close
  /-- `interrupt_and_shutdown` (task.rs:1812-1816): `closed = true` alone. -/
  | interruptClose
  deriving DecidableEq, Repr

/-- The pool of task `i`, for the permit check of `start` (task.rs:1196-1213). -/
def poolOf (s : State) (i : Nat) : Pool :=
  match s.tasks[i]? with
  | some t => t.pool
  | none => .coord

/-- A permit of task `i`'s pool is free (`Semaphore::acquire_owned`, task.rs:1199). -/
def hasPermit (s : State) (i : Nat) : Bool :=
  decide (used (poolOf s i) s < maxRunning)

/-- The table's step function: one case per critical section of task.rs (one
    `inner.lock()`) or step of a worker, each delegating to the operation
    above that cites its code. `close` is `close_inner` (task.rs:454-485);
    `interruptClose` is the first step of `interrupt_and_shutdown`
    (task.rs:1812-1816). -/
def apply (s : State) : Act → State
  | .spawn pool visible => { s with tasks := s.tasks ++ [Task.spawned s.closed pool visible] }
  | .spawnNested => { s with tasks := s.tasks ++ [Task.spawnedNested s.closed] }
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
  | .requeue i => { s with tasks := modAt s.tasks i Task.requeue }
  | .release i => { s with tasks := modAt s.tasks i Task.release }
  | .collect i => { s with tasks := modAt s.tasks i Task.collect }
  | .observe i => { s with tasks := modAt s.tasks i Task.observe }
  | .unobserve i => { s with tasks := modAt s.tasks i Task.unobserve }
  | .drain i => { s with tasks := modAt s.tasks i Task.drain }
  | .drainObserved i => { s with tasks := modAt s.tasks i Task.drainObserved }
  | .pushOwed i => { s with tasks := modAt s.tasks i Task.pushOwed }
  | .close => { s with closed := true, hard := true, tasks := s.tasks.map Task.closeOne }
  | .interruptClose => { s with closed := true }

/-- A fresh table (`Tasks::with_inbox`, task.rs:700-730). -/
def init : State := {}

/-- Proof-side: the states the table can be in. -/
def Reachable (s : State) : Prop := ∃ acts, s = run apply init acts

end Bruh.Lifecycle.Tasks
