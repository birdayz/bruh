/-
  Bruh.Lifecycle.TasksTeardown — after `close_inner`, the workers go away.

  `Tasks::shutdown` (task.rs:1933-1937) ends with `cancel_all` and a bounded
  wait for `settled()`: the number of tracked workers reaching zero. This file
  proves that the wait is not in vain:

  * once the table is closed, the work left (`pending`: workers not yet
    dropped, handles not yet installed) never grows (`pending_never_grows`);
  * while any is left after `close_inner`, a step of the runtime that reduces
    it is enabled (`a_worker_can_always_go`);
  * so under fairness to those steps every worker's future is dropped
    (`workers_settle_after_close`), and with each future everything it owns:
    its process groups get `SIGKILL` (`Bruh.Lifecycle.Process`).

  The wait itself is bounded by a timer (`tokio::time::timeout(grace, …)`), so
  `shutdown` returns within its bound whether or not the runtime is fair
  (`Bruh.Lifecycle.Deadline`).
-/
import Bruh.Lifecycle.TasksOwn

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- What `Tasks::settled` (task.rs:1949-1956) still waits for, per task: a
    worker whose future is not dropped yet, and a `spawn_owned` that has not
    run its second section (task.rs:1453-1462). -/
def pendingT (t : Task) : Nat :=
  (if t.worker.alive then 1 else 0) + (if t.installing then 1 else 0)

/-- What `Tasks::settled` waits for over the whole table (task.rs:1949-1956). -/
def pending (s : State) : Nat := sumOf pendingT s.tasks

/-- **`pending_never_grows`.** In a closed table no action adds a worker:
    admission answers `Cancelled` and drops the future inline
    (task.rs:1237-1245). -/
theorem pending_never_grows (s : State) (a : Act) (hc : s.closed = true) :
    pending (apply s a) ≤ pending s := by
  have mod : ∀ (i : Nat) (f : Task → Task), (∀ u, pendingT (f u) ≤ pendingT u) →
      sumOf pendingT (modAt s.tasks i f) ≤ sumOf pendingT s.tasks :=
    fun i f hf => sumOf_modAt_le _ _ _ _ (fun u _ => hf u)
  have app : ∀ (x : Task), pendingT x = 0 →
      sumOf pendingT (s.tasks ++ [x]) ≤ sumOf pendingT s.tasks := by
    intro x hx
    simp [sumOf_append, hx]
  cases a with
  | spawn pool vis =>
    exact app _ (by simp [hc, Task.spawned, pendingT, Worker.alive])
  | spawnNested j =>
    exact app _ (by simp [hc, Task.spawnedNested, Task.spawned, pendingT, Worker.alive])
  | reattach n =>
    exact app _ (by simp [hc, Task.reattached, Task.spawned, pendingT, Worker.alive])
  | restoreLost n => exact app _ (by simp [Task.restoredLost, pendingT, Worker.alive])
  | install i => exact mod i _ (by intro u; unfold pendingT Task.install; grind [Worker.alive])
  | start i =>
    show sumOf pendingT (modAt s.tasks i (Task.start s.closed (hasPermit s i))) ≤ _
    rw [hc]
    exact mod i _ (by intro u; unfold pendingT Task.start; grind [Worker.alive])
  | finish i err => exact mod i _ (by intro u; unfold pendingT Task.finish; grind [Worker.alive])
  | push i => exact mod i _ (by intro u; unfold pendingT Task.push; grind [Worker.alive])
  | dropWorker i =>
    exact mod i _ (by intro u; unfold pendingT Task.dropWorker; grind [Worker.alive])
  | cancel i awaited =>
    exact mod i _ (by intro u; unfold pendingT Task.cancel Task.settle; grind [Worker.alive])
  | cancelAttached i awaited =>
    exact mod i _ (by
      intro u; unfold pendingT Task.cancelAttached Task.cancel Task.settle; grind [Worker.alive])
  | promote i => exact mod i _ (by intro u; unfold pendingT Task.promote; grind [Worker.alive])
  | requeue i => exact mod i _ (by intro u; unfold pendingT Task.requeue; grind [Worker.alive])
  | release i => exact mod i _ (by intro u; unfold pendingT Task.release; grind [Worker.alive])
  | collect i =>
    exact mod i _ (by intro u; unfold pendingT Task.collect Task.settle; grind [Worker.alive])
  | observe i => exact mod i _ (by intro u; unfold pendingT Task.observe; grind [Worker.alive])
  | unobserve i => exact mod i _ (by intro u; unfold pendingT Task.unobserve; grind [Worker.alive])
  | drain i =>
    exact mod i _ (by
      intro u; unfold pendingT Task.drain Task.eligible Task.settle; grind [Worker.alive])
  | drainObserved i =>
    exact mod i _ (by intro u; unfold pendingT Task.drainObserved; grind [Worker.alive])
  | pushOwed i =>
    exact mod i _ (by intro u; unfold pendingT Task.pushOwed; grind [Worker.alive])
  | close =>
    show sumOf pendingT (s.tasks.map Task.closeOne) ≤ _
    exact sumOf_map_le _ _ _ (by intro u; unfold pendingT Task.closeOne; grind [Worker.alive])
  | interruptClose => exact Nat.le_refl _

/-- After `close_inner`, a worker that is still waiting or in its body, and
    whose handle installation is not pending, has been aborted. -/
theorem own_hard_alive {c : Bool} {t : Task} (o : Own c true t) (hi : t.installing = false)
    (h : t.worker = .waiting ∨ t.worker = .body) : t.aborted = true := by
  have hd := o.hard_done rfl
  rcases h with h | h
  · rcases o.waiting h with ⟨hp, hs⟩ | ha | hin
    · have := hd hp
      rw [hs] at this
      simp [St.isOpen] at this
    · exact ha
    · simp [hi] at hin
  · rcases o.body h with ⟨hp, hs⟩ | ha | hin
    · have := hd hp
      rw [hs] at this
      simp [St.isOpen] at this
    · exact ha
    · simp [hi] at hin

/-- **`a_worker_can_always_go`.** After `close_inner`, while anything is
    pending, one of three runtime steps is enabled and reduces it: the second
    section of a `spawn_owned` in progress (`install`), the synchronous
    epilogue of a worker that finished (`push`), or the runtime dropping an
    aborted worker at its await point (`dropWorker`). Every worker left *is*
    aborted: that is the ownership invariant. -/
theorem a_worker_can_always_go (s : State) (inv : OwnAll s) (hh : s.hard = true)
    (hp : 0 < pending s) : ∃ a, pending (apply s a) < pending s := by
  obtain ⟨i, u, hu, hpos⟩ := exists_pos_of_sumOf_pos pendingT s.tasks hp
  have own := inv.2 u (List.mem_of_getElem? hu)
  rw [hh] at own
  by_cases hi : u.installing = true
  · exact ⟨.install i, sumOf_modAt_lt _ _ _ _ u hu (by
      unfold pendingT Task.install; grind [Worker.alive])⟩
  · by_cases he : u.worker = .epilogue
    · exact ⟨.push i, sumOf_modAt_lt _ _ _ _ u hu (by
        unfold pendingT Task.push; grind [Worker.alive])⟩
    · have hi' : u.installing = false := by simpa using hi
      have alive : u.worker = .waiting ∨ u.worker = .body := by
        unfold pendingT at hpos
        cases hw : u.worker <;> simp_all [Worker.alive]
      have hab : u.aborted = true := own_hard_alive own hi' alive
      refine ⟨.dropWorker i, sumOf_modAt_lt _ _ _ _ u hu ?_⟩
      unfold pendingT Task.dropWorker
      rcases alive with hw | hw <;> simp [hw, hab, hi', Worker.alive]

/-- Nothing pending means no worker future exists any more. -/
theorem settled_means_no_worker (s : State) (h : pending s = 0) :
    ∀ t ∈ s.tasks, t.worker.alive = false ∧ t.installing = false := by
  intro t ht
  have := sumOf_eq_zero pendingT s.tasks h t ht
  unfold pendingT at this
  grind

/-- **`workers_settle_after_close`.** Take any execution that continues after
    `close_inner` ran (`hard`). If the runtime is fair to the three steps of
    `a_worker_can_always_go` — it eventually polls an aborted task, lets a
    synchronous section finish — then at some point no worker is left:
    `Tasks::settled()` completes, and every operation future, with every
    `process::Group` it owns, has been dropped. -/
theorem workers_settle_after_close (r : Nat → State) (hr : IsRun apply r)
    (hc : (r 0).closed = true) (fair : FairTo pending r) :
    ∃ n, pending (r n) = 0 ∧ ∀ t ∈ (r n).tasks, t.worker.alive = false ∧ t.installing = false := by
  have closed : ∀ n, (r n).closed = true := by
    intro n
    induction n with
    | zero => exact hc
    | succ n ih =>
      obtain ⟨a, ha⟩ := hr n
      rw [ha]
      exact closed_stable _ a ih
  have mono : ∀ n, pending (r (n + 1)) ≤ pending (r n) := by
    intro n
    obtain ⟨a, ha⟩ := hr n
    rw [ha]
    exact pending_never_grows _ a (closed n)
  obtain ⟨n, hn⟩ := eventually_zero pending r mono fair
  exact ⟨n, hn, settled_means_no_worker _ hn⟩

/-- The fairness assumed above can be met: from any reachable hard-closed
    state there is a finite schedule of runtime steps that empties `pending`. -/
theorem settle_schedule_exists (acts : List Act) (hh : (run apply init acts).hard = true) :
    ∃ more, pending (run apply (run apply init acts) more) = 0 := by
  have key : ∀ (b : Nat) (acts : List Act), (run apply init acts).hard = true →
      pending (run apply init acts) ≤ b →
      ∃ more, pending (run apply (run apply init acts) more) = 0 := by
    intro b
    induction b with
    | zero => intro acts _ hb; exact ⟨[], by simpa using hb⟩
    | succ b ih =>
      intro acts hh hb
      by_cases hz : pending (run apply init acts) = 0
      · exact ⟨[], by simpa using hz⟩
      · obtain ⟨a, ha⟩ := a_worker_can_always_go _ (tasks_owned acts) hh (by omega)
        have hh' : (run apply init (acts ++ [a])).hard = true := by
          rw [run_append]; exact hard_stable _ a hh
        have hb' : pending (run apply init (acts ++ [a])) ≤ b := by
          rw [run_append]; simp only [run_cons, run_nil]; omega
        obtain ⟨more, hm⟩ := ih (acts ++ [a]) hh' hb'
        refine ⟨a :: more, ?_⟩
        rw [run_append] at hm
        simpa using hm
  exact key _ acts hh (Nat.le_refl _)

/-! ### The one-shot's two-step close

  `Tasks::interrupt_and_shutdown` (task.rs:1942-1946) sets `closed` first, so
  no queued operation starts while the processes get their `SIGINT` grace, and
  only afterwards runs `close_inner`. In between an entry can say `queued`
  with no worker left to run it. -/

/-- A foreground call is queued behind a full pool; the one-shot closes
    admission (`interrupt_and_shutdown`, task.rs:1942-1946); a permit frees
    and the worker finds the table closed. -/
def interruptWindowTrace : List Act :=
  [.spawn .fg false, .install 0, .interruptClose, .start 0]

/-- **`interrupt_window`.** Between the two steps the entry is still
    `queued`, its worker has gone, and its `JoinHandle` is still held (so its
    worker guard is too: `settled()` would wait). A waiter on it is not woken
    yet. `close_inner`, the second step, resolves it: the entry is cancelled
    and the handle dropped. So the window is bounded by one grace, provided the
    future of `interrupt_and_shutdown` is not dropped half-way (its only
    caller, the one-shot's exit, does not: crates/cli/src/lib.rs:2030-2035). -/
theorem interrupt_window :
    (run apply init interruptWindowTrace).tasks.map (fun t => (t.st, t.worker, t.handle)) =
      [(St.queued, Worker.gone, true)] ∧
    (run apply init (interruptWindowTrace ++ [.close])).tasks.map
      (fun t => (t.st, t.worker, t.handle)) = [(St.cancelled, Worker.gone, false)] := by
  decide

end Bruh.Lifecycle.Tasks
