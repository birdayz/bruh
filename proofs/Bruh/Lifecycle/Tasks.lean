/-
  Bruh.Lifecycle.Tasks — the operation table of one agent.

  Models `bruh_core::task::Tasks` (crates/core/src/task.rs) together with the
  two places that drive it: `scheduling::Batch::resolve_observed`
  (crates/core/src/scheduling.rs:43-129) and the nested host call
  (crates/core/src/execution.rs:1488-1663).

  One list element is one task id (`Inner::next`, task.rs:252, never reused).
  It carries the table entry (`Task`, task.rs:70-111) *and* the spawned worker
  future (`spawn_owned`, task.rs:1273-1447), which the code keeps apart: an
  entry can be removed while its worker is still being dropped, and a worker
  can end while its entry stays.

  Each action models one critical section of the code (one `inner.lock()`) or one
  step a worker takes by itself (it takes a permit, it gives one back), so a
  list of actions is an arbitrary interleaving of threads, tokio tasks, model
  requests and the runtime dropping aborted futures.

  The table counts permits from the locked transition to `running`
  (`Task.start`). A queued worker can briefly hold a permit, even one freed
  by a sibling responding to the handoff between select branches. The check
  under the same lock as `promote` makes that a `Task.requeue`, not a start
  (`late_handoff_returns_foreground` in TasksSlots). The table omits that
  transient hold. Likewise when the worker's tool future completes,
  dropping its permit and recording the result are one step (`Task.finish`).
  Two statements are exact only up to these merges:
  `permit_holder_is_running`, and that `Task.release` is enabled for a worker
  that holds a foreground permit after its handoff. What they say of the code
  is that such a worker needs only steps of its own.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Models `task::State` (task.rs:47-55). -/
inductive St where
  | queued | running | finished | failed | cancelled
  deriving DecidableEq, Repr

/-- Models `is_open` (task.rs:614-616): outstanding work, started or not. -/
def St.isOpen : St → Bool
  | .queued | .running => true
  | _ => false

/-- Which execution pool a worker draws its permit from (`Pool`,
    task.rs:622-634): `Tasks::slots` (foreground, task.rs:648-650,
    `spawn_foreground` task.rs:1092-1108 or
    `spawn_awaited` in the same table, task.rs:1110-1131), `Tasks::background_slots`
    (task.rs:651-653, `spawn_with` task.rs:822-838), or none for a coordinator
    (`spawn_coordinator`, task.rs:1135-1155). -/
inductive Pool where
  | fg | bg | coord
  deriving DecidableEq, Repr

/-- Where the worker future of `spawn_owned` is (task.rs:1273-1447).
    `waiting`: at its permit, `slots.acquire_owned().await`. Foreground work
    waits there for a foreground permit or for its handoff, and after the
    handoff for a background permit (task.rs:1279-1306, 1331-1354).
    `body`: at the tool's future, which foreground work polls beside its
    handoff (task.rs:1357-1376).
    `epilogue`: recorded a visible result, about to push its completion marker
    (task.rs:1441-1446; no await point, so it cannot be cancelled there).
    `gone`: returned, or dropped by the runtime after an abort. -/
inductive Worker where
  | none | waiting | body | epilogue | gone
  deriving DecidableEq, Repr

/-- The worker's future still exists: it has not returned and the runtime has
    not dropped it (`spawn_owned`, task.rs:1273-1447). -/
def Worker.alive : Worker → Bool
  | .waiting | .body | .epilogue => true
  | _ => false

/-- One task id: its table entry (`Task`, task.rs:70-111) and its worker
    (`spawn_owned`, task.rs:1273-1447). -/
structure Task where
  /-- The entry is in `Inner::tasks` (hidden entries are removed once consumed
      or cancelled: task.rs:1578-1582, 1858-1864). -/
  present : Bool := true
  st : St
  /-- The pool its worker draws on. Foreground work handed off before it
      started leaves the foreground pool for the background one
      (`Task.requeue`). -/
  pool : Pool
  /-- `Task::visible` (task.rs:88): a background task the model was given a
      receipt for. Foreground work is owned here but hidden. -/
  visible : Bool
  /-- Taken back from the journal after a restart (`restore_lost`, `reattach`). -/
  restored : Bool := false
  /-- `Task::result.is_some()` (task.rs:82). -/
  result : Bool := false
  /-- `Task::collected.is_some()` (task.rs:84). -/
  collected : Bool := false
  /-- `Task::notified` (task.rs:86). -/
  notified : Bool := false
  /-- `Task::observers` (task.rs:89). -/
  observers : Nat := 0
  /-- `Task::handle.is_some()` (task.rs:93): the worker's `JoinHandle`. -/
  handle : Bool := false
  /-- `Task::lost` (task.rs:102). -/
  lost : Bool := false
  /-- `Task::open_in_journal` (task.rs:100). -/
  openJ : Bool := false
  worker : Worker := .none
  /-- `JoinHandle::abort` was called on the worker. -/
  aborted : Bool := false
  /-- Between the two critical sections of `spawn_owned` (task.rs:1188-1236
      and task.rs:1453-1462): the worker is spawned, its handle not yet installed. -/
  installing : Bool := false
  /-- The worker holds a permit of `pool` (`slot`, task.rs:1279-1306, 1331-1354): from
      `Task.start` until its tool's future completes (task.rs:1377), or until
      its handoff takes the permit back (task.rs:1365-1372). -/
  holds : Bool := false
  /-- Ghost: how often the stored result was handed to a collector. -/
  delivered : Nat := 0
  /-- Ghost: how many completion notices the agent accepted. -/
  notices : Nat := 0
  /-- Ghost: `TaskStarted` facts produced (task.rs:1713-1733). -/
  starts : Nat := 0
  /-- Ghost: `TaskSettled` facts produced (`Inner::settle`, task.rs:293-319). -/
  settles : Nat := 0
  /-- `TaskFinished(id)` markers in the inbox (crates/core/src/inbox.rs:1993-1995). -/
  markers : Nat := 0
  /-- `Task::marker_owed` (task.rs:92): one of its markers was drained while
      something observed it, and its notice is still owed. -/
  markerOwed : Bool := false
  /-- Post-lock marker pushes still due: observation drops (task.rs:569-584) or a
      successful cancellation of a waited task (task.rs:1843-1850). -/
  requeues : Nat := 0
  /-- A call that a script awaits (crates/core/src/execution.rs:1546-1561):
      the id of the coordinator whose handoff it watches (task.rs:1175-1185).
      We do not restrict admission to a live coordinator: this only adds
      executions to the model. -/
  coordinator : Option Nat := none
  deriving DecidableEq, Repr

/-- The table (`Inner`, task.rs:251-254). -/
structure State where
  /-- `Inner::closed` (task.rs:254). -/
  closed : Bool := false
  /-- Ghost: closed by `close_inner` (task.rs:461-492), which also cancels. -/
  hard : Bool := false
  tasks : List Task := []
  deriving DecidableEq, Repr

/-- The handoff watch shared by the coordinator and every call it awaits
    (execution.rs:753-760, 1551-1554; task.rs:1175-1185). `promote` sends
    true when it makes the coordinator visible (task.rs:1701-1708); that
    bit, like the signal, stays set even after collection. -/
def State.signals (s : State) (j : Nat) : Bool :=
  s.tasks[j]?.any (fun c => c.pool == .coord && c.visible)

/-- Foreground work watches either its own handoff or its coordinator's
    (task.rs:1175-1185, 1284-1306, 1320-1335, 1365-1372). -/
def Task.handed (signals : Nat → Bool) (t : Task) : Bool :=
  t.visible || t.coordinator.any signals

/-- `MAX_RUNNING` (task.rs:45). -/
def maxRunning : Nat := 8

/-- The worker of `t` holds a permit of pool `p` (`slot`, task.rs:1279-1306, 1331-1354). -/
def holdsIn (p : Pool) (t : Task) : Bool := t.holds && t.pool == p

/-- Permits of pool `p` held: what its semaphore has given out (`Tasks::slots`,
    task.rs:648-650; `Tasks::background_slots`, task.rs:651-653). -/
def used (p : Pool) (s : State) : Nat := s.tasks.countP (holdsIn p)

/-! ## The operations, one task at a time -/

/-- `Inner::settle` (task.rs:293-319): record `TaskSettled`, once. -/
def Task.settle (t : Task) : Task :=
  if t.openJ && t.visible then { t with openJ := false, settles := t.settles + 1 } else t

/-- `spawn_owned`, first critical section (task.rs:1188-1245): reserve the
    entry; a closed table cancels it at once and drops the future inline. -/
def Task.spawned (closed : Bool) (pool : Pool) (visible : Bool) : Task :=
  if closed then { st := .cancelled, pool := pool, visible := visible }
  else { st := .queued, pool := pool, visible := visible, worker := .waiting, installing := true }

/-- A call that a script awaits: the nested host call admits it as foreground
    work, hidden (`spawn_awaited`, crates/core/src/execution.rs:1546-1563). -/
def Task.spawnedNested (closed : Bool) (coordinator : Nat) : Task :=
  { Task.spawned closed .fg false with coordinator := some coordinator }

/-- `reattach` (task.rs:866-886): `spawn_owned` under the handle the journal
    recorded; the task is open in its journal from the start. -/
def Task.reattached (closed : Bool) (notified : Bool) : Task :=
  { Task.spawned closed .bg true with restored := true, openJ := true, starts := 1, notified := notified }

/-- `restore_lost` (task.rs:892-943): failed, lost unless its notice was
    delivered before the restart; a marker is queued for an unnotified one. -/
def Task.restoredLost (notified : Bool) : Task :=
  { st := .failed, pool := .bg, visible := true, restored := true, result := true,
    notified := notified, lost := !notified, openJ := true, starts := 1,
    markers := if notified then 0 else 1 }

/-- `spawn_owned`, second critical section (task.rs:1453-1462): install the
    handle, or abort the worker if cancellation won meanwhile. -/
def Task.install (closed : Bool) (t : Task) : Task :=
  if t.installing then
    if !closed && t.present && t.st.isOpen then { t with installing := false, handle := true }
    else { t with installing := false, aborted := true }
  else t

/-- The worker takes a permit of its pool and checks its entry
    (task.rs:1279-1354). `free`: a permit of that pool is available for
    starting work, after the handoff check under lock (`hasPermit`). -/
def Task.start (closed free : Bool) (t : Task) : Task :=
  if t.worker == .waiting then
    if t.pool != .coord && !free then t
    else if closed || !t.present || t.st != .queued then { t with worker := .gone }
    else { t with st := .running, worker := .body, holds := t.pool != .coord }
  else t

/-- The worker's future completed (task.rs:1373-1432): the worker drops its
    permit (task.rs:1377) and records the result, unless cancellation already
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

/-- The worker pushes its completion marker (task.rs:1444-1446). It holds no
    permit by then: `Task.finish` dropped it. -/
def Task.push (t : Task) : Task :=
  if t.worker == .epilogue then { t with worker := .gone, markers := t.markers + 1 } else t

/-- The runtime drops an aborted worker at an await point (`spawn_owned`
    waits for permits, task.rs:1279-1306, 1331-1354, and the tool's future,
    task.rs:1367-1376): the tool's future and everything it owns (its process
    groups) go with it, and so does its permit. The aborts are `Tasks::cancel`
    (task.rs:1823-1853) and `close_inner` (task.rs:466-477). -/
def Task.dropWorker (t : Task) : Task :=
  if t.aborted && (t.worker == .waiting || t.worker == .body) then
    { t with worker := .gone, holds := false }
  else t

/-- `Tasks::cancel` (task.rs:1823-1853). `awaited` is the bit sampled under the lock,
    an input here: the model does not track attempts to collect. A successful cancellation
    with that bit set owes a wake, not a result notice. -/
def Task.cancel (awaited : Bool) (t : Task) : Task :=
  if t.present && t.st.isOpen then
    Task.settle { t with
      st := .cancelled, aborted := t.aborted || t.handle, handle := false
      requeues := if awaited then t.requeues + 1 else t.requeues }
  else t

/-- `Tasks::cancel_attached` (task.rs:1858-1864): what `Attached::drop`
    (scheduling.rs:177-183) and `NestedWork::drop` (execution.rs:1904-1910) run. -/
def Task.cancelAttached (awaited : Bool) (t : Task) : Task :=
  let t' := t.cancel awaited
  if t'.present && !t'.visible then { t' with present := false } else t'

/-- `Tasks::promote` (task.rs:1690-1742). For foreground work it also signals
    the handoff (task.rs:1702-1704), on which the worker acts by itself:
    `Task.requeue` or `Task.release`. Only ever called on a task the calling
    invocation just admitted (scheduling.rs:79, 88, 123; execution.rs:1541):
    never on one taken back from a journal, and never on a call that a script
    awaits: it stays hidden and watches the script's handoff instead
    (execution.rs:1546-1563). -/
def Task.promote (t : Task) : Task :=
  if !t.present || t.restored || t.coordinator.isSome then t
  else if !t.st.isOpen && !t.result then t
  else
    let t1 := { t with visible := true,
                       markers := if !t.visible && t.result then t.markers + 1 else t.markers }
    if !t1.openJ then { t1 with openJ := true, starts := t1.starts + 1 } else t1

/-- A foreground worker learns of its handoff at the watch poll
    (task.rs:1284-1305) or gives back a permit at the locked recheck
    (task.rs:1320-1354). Not started, it waits for a background permit.
    The handoff is signalled where the task becomes visible
    (task.rs:1702-1708), and foreground work becomes visible nowhere else, so
    `visible` of the coordinator or direct call stands for the signal. -/
def Task.requeue (signals : Nat → Bool) (t : Task) : Task :=
  if t.worker == .waiting && t.pool == .fg && t.handed signals then { t with pool := .bg } else t

/-- The worker of foreground work, running its tool's future with a foreground
    permit, learns of its handoff and gives the permit back
    (task.rs:1365-1372). The future keeps running, polled by the same worker,
    and counts against neither pool: already running, it does not queue for a
    background permit. -/
def Task.release (signals : Nat → Bool) (t : Task) : Task :=
  if t.worker == .body && t.pool == .fg && t.handed signals && t.holds then { t with holds := false }
  else t

/-- `Tasks::result_or_state` (task.rs:1556-1587), the one place a result is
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

/-- `Tasks::observe` (task.rs:1482-1491). -/
def Task.observe (t : Task) : Task :=
  if t.present then { t with observers := t.observers + 1 } else t

/-- `Tasks::eligible` (task.rs:1764-1766), for an entry that exists. -/
def Task.eligible (t : Task) : Bool :=
  t.present && t.visible && t.result && !t.notified && t.observers == 0

/-- `Observation::drop` (task.rs:567-587), its critical section
    (task.rs:569-581). The last observer to go clears `marker_owed`, and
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

/-- Push outside the lock after an observation ends or a waited task is cancelled
    (`push_task_finished`, task.rs:582-584, 1846-1850). -/
def Task.pushOwed (t : Task) : Task :=
  if t.requeues > 0 then { t with requeues := t.requeues - 1, markers := t.markers + 1 } else t

/-- The agent drains a `TaskFinished` marker at a model-step boundary
    (`accept_inbox`, agent.rs:3136-3159) and claims the notification
    (`take_notification`, task.rs:1783-1815). At a boundary no direct call of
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
    and is discarded (agent.rs:3150-3158), and `take_notification` records
    that the notice is still owed (task.rs:1786-1793). No code path drains
    during an observation today; the table does not depend on that. -/
def Task.drainObserved (t : Task) : Task :=
  if t.markers > 0 && t.observers > 0 then
    { t with markers := t.markers - 1,
             markerOwed := t.markerOwed || (t.present && t.visible && t.result && !t.notified) }
  else t

/-- `close_inner` on one entry (task.rs:466-477): abort, cancel what is open.
    It does not settle: the journal keeps the task for the next executor. -/
def Task.closeOne (t : Task) : Task :=
  if t.present then
    { t with aborted := t.aborted || t.handle, handle := false,
             st := if t.st.isOpen then .cancelled else t.st }
  else t

/-! ## The table's actions -/

/-- The table's actions, one per critical section of task.rs or step of a
    worker. Each is named after the operation above that cites its code;
    admission is task.rs:822-838, 1092-1108 and task.rs:1135-1155. -/
inductive Act where
  /-- Admit work (`spawn_foreground`, `spawn_with`, `spawn_coordinator`). The
      code admits foreground work and coordinators hidden and background work
      visible; the model allows every pair, which only adds executions. -/
  | spawn (pool : Pool) (visible : Bool)
  /-- A script's nested host call admits the command it awaits
      (`Task.spawnedNested`). -/
  | spawnNested (coordinator : Nat)
  | reattach (notified : Bool)
  | restoreLost (notified : Bool)
  | install (i : Nat)
  | start (i : Nat)
  | finish (i : Nat) (err : Bool)
  | push (i : Nat)
  | dropWorker (i : Nat)
  | cancel (i : Nat) (awaited : Bool)
  | cancelAttached (i : Nat) (awaited : Bool)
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
  /-- A pending post-lock push (`Task.pushOwed`). -/
  | pushOwed (i : Nat)
  /-- `close_inner`: `cancel_all`, `Activity::close`, `Agent::drop`. -/
  | close
  /-- `interrupt_and_shutdown` (task.rs:1945-1949): `closed = true` alone. -/
  | interruptClose
  deriving DecidableEq, Repr

/-- The pool of task `i`, for the permit check of `start` (task.rs:1279-1306, 1331-1354). -/
def poolOf (s : State) (i : Nat) : Pool :=
  match s.tasks[i]? with
  | some t => t.pool
  | none => .coord

/-- A permit is available for starting work (task.rs:1279-1329). The
    foreground check is at the transition to running, under the same lock
    as the handoff (task.rs:1690-1708), not just at the earlier watch poll. -/
def hasPermit (s : State) (i : Nat) : Bool :=
  decide (used (poolOf s i) s < maxRunning) &&
    !s.tasks[i]?.any (fun t => t.pool == .fg && t.handed s.signals)

/-- The table's step function: one case per critical section of task.rs (one
    `inner.lock()`) or step of a worker, each delegating to the operation
    above that cites its code. `close` is `close_inner` (task.rs:461-492);
    `interruptClose` is the first step of `interrupt_and_shutdown`
    (task.rs:1945-1949). -/
def apply (s : State) : Act → State
  | .spawn pool visible => { s with tasks := s.tasks ++ [Task.spawned s.closed pool visible] }
  | .spawnNested j => { s with tasks := s.tasks ++ [Task.spawnedNested s.closed j] }
  | .reattach n => { s with tasks := s.tasks ++ [Task.reattached s.closed n] }
  | .restoreLost n => { s with tasks := s.tasks ++ [Task.restoredLost n] }
  | .install i => { s with tasks := modAt s.tasks i (Task.install s.closed) }
  | .start i => { s with tasks := modAt s.tasks i (Task.start s.closed (hasPermit s i)) }
  | .finish i err => { s with tasks := modAt s.tasks i (Task.finish err) }
  | .push i => { s with tasks := modAt s.tasks i Task.push }
  | .dropWorker i => { s with tasks := modAt s.tasks i Task.dropWorker }
  | .cancel i awaited => { s with tasks := modAt s.tasks i (Task.cancel awaited) }
  | .cancelAttached i awaited => { s with tasks := modAt s.tasks i (Task.cancelAttached awaited) }
  | .promote i => { s with tasks := modAt s.tasks i Task.promote }
  | .requeue i => { s with tasks := modAt s.tasks i (Task.requeue s.signals) }
  | .release i => { s with tasks := modAt s.tasks i (Task.release s.signals) }
  | .collect i => { s with tasks := modAt s.tasks i Task.collect }
  | .observe i => { s with tasks := modAt s.tasks i Task.observe }
  | .unobserve i => { s with tasks := modAt s.tasks i Task.unobserve }
  | .drain i => { s with tasks := modAt s.tasks i Task.drain }
  | .drainObserved i => { s with tasks := modAt s.tasks i Task.drainObserved }
  | .pushOwed i => { s with tasks := modAt s.tasks i Task.pushOwed }
  | .close => { s with closed := true, hard := true, tasks := s.tasks.map Task.closeOne }
  | .interruptClose => { s with closed := true }

/-- A fresh table (`Tasks::with_inbox`, task.rs:715-745). -/
def init : State := {}

/-- Proof-side: the states the table can be in. -/
def Reachable (s : State) : Prop := ∃ acts, s = run apply init acts

end Bruh.Lifecycle.Tasks
