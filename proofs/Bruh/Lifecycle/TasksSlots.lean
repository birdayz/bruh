/-
  Bruh.Lifecycle.TasksSlots — execution permits: the bound, and the handoff.

  * `slots_bounded`: at most `MAX_RUNNING` workers of each pool hold a permit,
    in every reachable state.
  * "Background work cannot starve foreground calls" (task.rs:28-36), for work
    that a direct call hands to the background after its foreground wait
    (crates/core/src/scheduling.rs:113-126):
    `handed_off_work_gives_its_foreground_permit_back`: the step by which the
    worker of such work gives its foreground permit back is enabled, whatever
    its command does; `handed_off_permits_all_come_back`: those steps alone
    leave no handed-off work with a foreground permit;
    `handed_off_work_cannot_starve_foreground_calls`: when handed-off work
    holds every foreground permit, those steps let a queued foreground call
    start, and no command has to end for it.
  * What a handoff does to the work itself, in three checked executions:
    `foreground_call_runs_beside_handed_off_work`,
    `handed_off_work_runs_in_neither_pool` (running work that was handed off
    holds no permit at all, so the bound is on permits, not on running
    operations) and `handed_off_queued_work_waits_for_a_background_permit`.
  * The refutation that is left (#129):
    `nested_work_of_background_scripts_starves_foreground_calls`. A command
    that a script awaits is a foreground call of its own, which nothing hands
    off, whatever becomes of the script.
-/
import Bruh.Lifecycle.TasksOwn
import Bruh.Lifecycle.TasksResults

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Proof-side: both pools respect `MAX_RUNNING` (task.rs:45). -/
def SlotsOk (s : State) : Prop := ∀ p, used p s ≤ maxRunning

/-- Starting is the only operation that takes a permit; without a free permit
    of the task's own pool it takes none. -/
theorem start_flag (c free : Bool) (p : Pool) (t : Task) (h : free = false ∨ t.pool ≠ p) :
    holdsIn p (t.start c free) = true → holdsIn p t = true := by
  unfold holdsIn Task.start
  grind

theorem slots_step (s : State) (a : Act) (own : OwnAll s) (h : SlotsOk s) :
    SlotsOk (apply s a) := by
  intro p
  have mono : ∀ (i : Nat) (f : Task → Task),
      (∀ u, s.tasks[i]? = some u → holdsIn p (f u) = true → holdsIn p u = true) →
      (modAt s.tasks i f).countP (holdsIn p) ≤ maxRunning :=
    fun i f hf => Nat.le_trans (countP_modAt_mono _ _ _ _ hf) (h p)
  have app : ∀ (x : Task), holdsIn p x = false →
      (s.tasks ++ [x]).countP (holdsIn p) ≤ maxRunning := by
    intro x hx
    have := h p
    simp only [List.countP_append, List.countP_cons, List.countP_nil, hx]
    unfold used at this
    simpa using this
  cases a with
  | spawn pool vis => exact app _ (by unfold holdsIn Task.spawned; grind)
  | spawnNested => exact app _ (by unfold holdsIn Task.spawnedNested Task.spawned; grind)
  | reattach n => exact app _ (by unfold holdsIn Task.reattached Task.spawned; grind)
  | restoreLost n => exact app _ (by unfold holdsIn Task.restoredLost; grind)
  | install i => exact mono i _ (by intro u _; unfold holdsIn Task.install; grind)
  | start i =>
    show (modAt s.tasks i (Task.start s.closed (hasPermit s i))).countP (holdsIn p) ≤ maxRunning
    by_cases hp : hasPermit s i = true ∧ poolOf s i = p
    · obtain ⟨h1, h2⟩ := hp
      have room : used p s < maxRunning := by
        subst h2
        simpa [hasPermit] using h1
      have := countP_modAt_le (holdsIn p) s.tasks i (Task.start s.closed (hasPermit s i))
      unfold used at room
      omega
    · apply mono
      intro u hu
      have hpool : poolOf s i = u.pool := by simp [poolOf, hu]
      apply start_flag
      by_cases h1 : hasPermit s i = true
      · right
        intro e
        exact hp ⟨h1, by rw [hpool, e]⟩
      · left
        simpa using h1
  | finish i err => exact mono i _ (by intro u _; unfold holdsIn Task.finish; grind)
  | push i => exact mono i _ (by intro u _; unfold holdsIn Task.push; grind)
  | dropWorker i => exact mono i _ (by intro u _; unfold holdsIn Task.dropWorker; grind)
  | cancel i => exact mono i _ (by intro u _; unfold holdsIn Task.cancel Task.settle; grind)
  | cancelAttached i =>
    exact mono i _ (by intro u _; unfold holdsIn Task.cancelAttached Task.cancel Task.settle; grind)
  | promote i => exact mono i _ (by intro u _; unfold holdsIn Task.promote; grind)
  | requeue i =>
    -- a worker that still waits holds nothing, so changing its pool moves no permit
    refine mono i _ ?_
    intro u hu
    have hw := (own.2 u (List.mem_of_getElem? hu)).holds_worker
    unfold holdsIn Task.requeue
    grind
  | release i => exact mono i _ (by intro u _; unfold holdsIn Task.release; grind)
  | collect i => exact mono i _ (by intro u _; unfold holdsIn Task.collect Task.settle; grind)
  | observe i => exact mono i _ (by intro u _; unfold holdsIn Task.observe; grind)
  | unobserve i => exact mono i _ (by intro u _; unfold holdsIn Task.unobserve; grind)
  | drain i =>
    exact mono i _ (by intro u _; unfold holdsIn Task.drain Task.eligible Task.settle; grind)
  | drainObserved i => exact mono i _ (by intro u _; unfold holdsIn Task.drainObserved; grind)
  | pushOwed i => exact mono i _ (by intro u _; unfold holdsIn Task.pushOwed; grind)
  | close =>
    show (s.tasks.map Task.closeOne).countP (holdsIn p) ≤ maxRunning
    exact Nat.le_trans
      (countP_map_mono _ _ _ (by intro t; unfold holdsIn Task.closeOne; grind)) (h p)
  | interruptClose => exact h p

/-- **`slots_bounded`.** In every reachable state at most `MAX_RUNNING` (8)
    workers hold a foreground permit and at most `MAX_RUNNING` a background
    one; a coordinator holds none (`coordinator_holds_no_permit`). The bound is
    on permits: work that was handed off while running holds none and is not
    counted (`handed_off_work_runs_in_neither_pool`). -/
theorem slots_bounded (acts : List Act) (p : Pool) : used p (run apply init acts) ≤ maxRunning :=
  (invariant_run apply (fun s => OwnAll s ∧ SlotsOk s)
    (fun s a inv => ⟨ownAll_step s a inv.1, slots_step s a inv.1 inv.2⟩) acts init
    ⟨ownAll_init, by intro p; simp [used, init]⟩).2 p

/-! ## Explicit background work -/

/-- A command started as explicit background work (`spawn_with`, the
    background pool; `background_tasks_do_not_starve_foreground_calls`,
    task.rs:3429-3454). -/
def explicitBackground (i : Nat) : List Act := [.spawn .bg true, .install i, .start i, .promote i]

/-- Proof-side trace: eight `explicitBackground` (`spawn_with`,
    task.rs:818-834), then a foreground call. -/
def controlTrace : List Act :=
  explicitBackground 0 ++ explicitBackground 1 ++ explicitBackground 2 ++ explicitBackground 3 ++
    explicitBackground 4 ++ explicitBackground 5 ++ explicitBackground 6 ++ explicitBackground 7 ++
    [.spawn .fg false, .install 8, .start 8]

/-- One checked execution: eight commands started as explicit background work
    leave the foreground pool free, and a foreground call runs. -/
theorem explicit_background_leaves_foreground_free :
    ((run apply init controlTrace).tasks[8]?).map (fun t => (t.st, t.holds)) =
      some (St.running, true) ∧
    used .fg (run apply init controlTrace) = 1 := by
  decide

/-! ## A handoff gives the foreground permit back -/

/-- A direct foreground call: admitted hidden in the foreground pool
    (`spawn_foreground`, task.rs:1088-1104). Its worker starts if a foreground
    permit is free and stays queued otherwise. -/
def directCall (i : Nat) : List Act := [.spawn .fg false, .install i, .start i]

/-- Such a call not finished after its foreground wait, running or still
    queued: handed to the background (`promote`,
    crates/core/src/scheduling.rs:113-126). -/
def handOff (i : Nat) : List Act := directCall i ++ [.promote i]

/-- Proof-side: one for a task that was handed off and still holds a
    foreground permit, which its worker owes back. -/
def owedT (t : Task) : Nat := if t.visible && holdsIn .fg t then 1 else 0

/-- Proof-side: the foreground permits that handed-off work still holds. -/
def owed (s : State) : Nat := sumOf owedT s.tasks

theorem owedT_pos {t : Task} (h : 0 < owedT t) : t.visible = true ∧ holdsIn .fg t = true := by
  unfold owedT at h
  split at h
  · rename_i c
    simpa using c
  · simp at h

theorem holds_of_holdsIn {p : Pool} {t : Task} (h : holdsIn p t = true) :
    t.holds = true ∧ t.pool = p := by
  unfold holdsIn at h
  simpa using h

/-- Giving the permit back changes nothing else about the work: it is as
    open, as running and as owned as before. -/
theorem release_keeps_running (t : Task) :
    t.release.st = t.st ∧ t.release.worker = t.worker ∧ t.release.handle = t.handle ∧
    t.release.aborted = t.aborted ∧ t.release.visible = t.visible ∧
    t.release.pool = t.pool ∧ t.release.present = t.present := by
  unfold Task.release
  split <;> simp

/-- The step itself, in any state: handed-off work whose worker runs with a
    foreground permit gives it back. -/
theorem release_gives_back (s : State) (i : Nat) (t : Task) (hi : s.tasks[i]? = some t)
    (hv : t.visible = true) (hf : holdsIn .fg t = true) (hw : t.worker = .body) :
    (apply s (.release i)).tasks[i]? = some { t with holds := false } ∧
      owed (apply s (.release i)) < owed s := by
  obtain ⟨hh, hp⟩ := holds_of_holdsIn hf
  have hr : t.release = { t with holds := false } := by
    unfold Task.release
    simp [hw, hp, hv, hh]
  refine ⟨?_, ?_⟩
  · show (modAt s.tasks i Task.release)[i]? = _
    rw [getElem?_modAt_eq, hi]
    simp [hr]
  · refine sumOf_modAt_lt owedT s.tasks i Task.release t hi ?_
    rw [hr]
    simp [owedT, holdsIn, hv, hh, hp]

/-- A release leaves every holder of a foreground permit handed off, if every
    one was before. -/
theorem release_keeps_visible_holders (x : Task)
    (hx : holdsIn .fg x = true → x.visible = true) :
    holdsIn .fg x.release = true → x.release.visible = true := by
  unfold Task.release
  split
  · simp [holdsIn]
  · exact hx

/-- **`handed_off_work_gives_its_foreground_permit_back`.** Work that a call
    handed to the background (it is visible) and whose worker still holds a
    foreground permit gives that permit back by a step of the worker's own:
    the step is enabled in every reachable state, it needs nothing from the
    command, and after it the work holds no permit and runs on
    (`release_keeps_running`). A handed-off server does not keep a foreground
    slot for as long as it lives. -/
theorem handed_off_work_gives_its_foreground_permit_back (acts : List Act) (i : Nat) (t : Task)
    (hi : (run apply init acts).tasks[i]? = some t) (hv : t.visible = true)
    (hf : holdsIn .fg t = true) :
    (apply (run apply init acts) (.release i)).tasks[i]? = some { t with holds := false } ∧
      owed (apply (run apply init acts) (.release i)) < owed (run apply init acts) :=
  release_gives_back _ i t hi hv hf
    (permit_holder_is_running acts t (List.mem_of_getElem? hi) (holds_of_holdsIn hf).1)

theorem releases_reach_zero (b : Nat) : ∀ (s : State), owed s ≤ b → OwnAll s →
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧ owed (run apply s more) = 0 := by
  induction b with
  | zero =>
    intro s hb _
    exact ⟨[], by simp, by simpa using hb⟩
  | succ b ih =>
    intro s hb own
    by_cases hz : owed s = 0
    · exact ⟨[], by simp, by simpa using hz⟩
    · obtain ⟨i, u, hu, hpos⟩ :=
        exists_pos_of_sumOf_pos owedT s.tasks (by unfold owed at hz; omega)
      obtain ⟨huv, huf⟩ := owedT_pos hpos
      have hub := (own.2 u (List.mem_of_getElem? hu)).holds_worker (holds_of_holdsIn huf).1
      obtain ⟨_, hlt⟩ := release_gives_back s i u hu huv huf hub
      obtain ⟨more, hm, h0⟩ :=
        ih (apply s (.release i)) (by omega) (ownAll_step s (.release i) own)
      refine ⟨.release i :: more, ?_, by simpa using h0⟩
      intro a ha
      rcases List.mem_cons.mp ha with rfl | ha
      · exact ⟨i, rfl⟩
      · exact hm a ha

/-- **`handed_off_permits_all_come_back`.** From every reachable state, the
    workers' own steps and nothing else lead to a state in which no handed-off
    work holds a foreground permit: no command has to end, be cancelled or be
    collected for it. -/
theorem handed_off_permits_all_come_back (acts : List Act) :
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧
      ∀ t ∈ (run apply (run apply init acts) more).tasks,
        t.visible = true → holdsIn .fg t = false := by
  obtain ⟨more, hm, h0⟩ :=
    releases_reach_zero _ (run apply init acts) (Nat.le_refl _) (tasks_owned acts)
  refine ⟨more, hm, ?_⟩
  intro t ht hv
  have z := sumOf_eq_zero owedT _ h0 t ht
  unfold owedT at z
  cases hf : holdsIn .fg t with
  | false => rfl
  | true => simp [hv, hf] at z

/-- Proof-side: what a release leaves as it is: the task at `j`, the open
    table, and that every holder of a foreground permit was handed off. -/
structure Waits (j : Nat) (t : Task) (s : State) : Prop where
  there : s.tasks[j]? = some t
  opened : s.closed = false
  handed : ∀ u ∈ s.tasks, holdsIn .fg u = true → u.visible = true

theorem waits_release (j : Nat) (t : Task) (hw : t.worker = .waiting) (s : State) (a : Act)
    (ha : ∃ i, a = Act.release i) (h : Waits j t s) : Waits j t (apply s a) := by
  obtain ⟨i, rfl⟩ := ha
  obtain ⟨h1, h2, h3⟩ := h
  -- a worker that waits holds nothing to give back
  have ht : t.release = t := by
    unfold Task.release
    simp [hw]
  refine ⟨?_, h2, forall_modAt
    (P := fun (u : Task) => holdsIn .fg u = true → u.visible = true)
    release_keeps_visible_holders h3⟩
  show (modAt s.tasks i Task.release)[j]? = some t
  rw [getElem?_modAt_some s.tasks i j Task.release t h1]
  split
  · rw [ht]
  · rfl

/-- With no foreground permit owed and every holder handed off, none is held:
    a queued foreground call starts. -/
theorem starts_when_free (s : State) (j : Nat) (t : Task) (h0 : owed s = 0) (k : Waits j t s)
    (hpres : t.present = true) (hq : t.st = .queued) (hw : t.worker = .waiting)
    (hp : t.pool = .fg) :
    ∃ t', (apply s (.start j)).tasks[j]? = some t' ∧ t'.st = .running ∧
      holdsIn .fg t' = true := by
  obtain ⟨hj, hopen, hall⟩ := k
  have nofg : ∀ u ∈ s.tasks, holdsIn .fg u = false := by
    intro u hu
    have z := sumOf_eq_zero owedT s.tasks h0 u hu
    unfold owedT at z
    cases hf : holdsIn .fg u with
    | false => rfl
    | true => simp [hall u hu hf, hf] at z
  have free : hasPermit s j = true := by
    have hu0 : used .fg s = 0 := by
      unfold used
      exact List.countP_eq_zero.mpr (by intro u hu; simp [nofg u hu])
    simp [hasPermit, poolOf, hj, hp, hu0, maxRunning]
  refine ⟨Task.start s.closed (hasPermit s j) t, ?_, ?_⟩
  · show (modAt s.tasks j (Task.start s.closed (hasPermit s j)))[j]? = _
    rw [getElem?_modAt_eq, hj]
    rfl
  · rw [free, hopen]
    unfold Task.start holdsIn
    simp [hw, hp, hpres, hq]

/-- **`handed_off_work_cannot_starve_foreground_calls`.** In a reachable state
    in which every foreground permit is held by handed-off work, a foreground
    call that is queued can start after the workers' own steps: each gives its
    permit back, and the call takes one. No command has to end. -/
theorem handed_off_work_cannot_starve_foreground_calls (acts : List Act) (j : Nat) (t : Task)
    (hj : (run apply init acts).tasks[j]? = some t) (hpres : t.present = true)
    (hq : t.st = .queued) (hw : t.worker = .waiting) (hp : t.pool = .fg)
    (hopen : (run apply init acts).closed = false)
    (hall : ∀ u ∈ (run apply init acts).tasks, holdsIn .fg u = true → u.visible = true) :
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧
      ∃ t', (apply (run apply (run apply init acts) more) (.start j)).tasks[j]? = some t' ∧
        t'.st = .running ∧ holdsIn .fg t' = true := by
  obtain ⟨more, hm, h0⟩ :=
    releases_reach_zero _ (run apply init acts) (Nat.le_refl _) (tasks_owned acts)
  have keep := invariant_run_of apply (Waits j t) (fun a => ∃ i, a = Act.release i)
    (waits_release j t hw) more _ hm ⟨hj, hopen, hall⟩
  exact ⟨more, hm, starts_when_free _ j t h0 keep hpres hq hw hp⟩

/-! ### The same, on executions of the code's tests -/

/-- Proof-side trace: eight foreground commands that do not end fill the
    pool, a ninth call queues behind them, their foreground waits run out,
    their workers give the permits back, and the ninth starts
    (`handed_off_running_work_gives_back_its_foreground_permit`,
    task.rs:2538-2568). -/
def handoffTrace : List Act :=
  directCall 0 ++ directCall 1 ++ directCall 2 ++ directCall 3 ++ directCall 4 ++
    directCall 5 ++ directCall 6 ++ directCall 7 ++ directCall 8 ++
    [.promote 0, .promote 1, .promote 2, .promote 3, .promote 4, .promote 5, .promote 6,
     .promote 7] ++
    [.release 0, .release 1, .release 2, .release 3, .release 4, .release 5, .release 6,
     .release 7] ++
    [.start 8]

/-- **`foreground_call_runs_beside_handed_off_work`.** One checked execution,
    that of #101. After `handoffTrace` the eight handed-off commands are
    background tasks that still run and hold no permit, and the ninth call
    runs with a foreground permit: the one foreground permit in use. -/
theorem foreground_call_runs_beside_handed_off_work :
    (run apply init handoffTrace).tasks.map (fun t => (t.st, t.visible, t.holds)) =
      List.replicate 8 (St.running, true, false) ++ [(St.running, false, true)] ∧
    used .fg (run apply init handoffTrace) = 1 ∧ used .bg (run apply init handoffTrace) = 0 := by
  decide

/-- Proof-side trace: a command handed off while it runs, and its worker's
    step. -/
def handedOff (i : Nat) : List Act := handOff i ++ [.release i]

/-- Proof-side trace: nine commands, one after the other, each handed off
    while it runs. -/
def uncountedTrace : List Act :=
  handedOff 0 ++ handedOff 1 ++ handedOff 2 ++ handedOff 3 ++ handedOff 4 ++ handedOff 5 ++
    handedOff 6 ++ handedOff 7 ++ handedOff 8

/-- **`handed_off_work_runs_in_neither_pool`.** One checked execution. Work
    handed off while it runs keeps running and is counted by neither pool:
    after `uncountedTrace` nine commands run, one more than `MAX_RUNNING`, and
    both pools are empty. The permits bound what is queued behind them, not
    what runs. -/
theorem handed_off_work_runs_in_neither_pool :
    (run apply init uncountedTrace).tasks.map (fun t => (t.st, t.visible, t.holds)) =
      List.replicate 9 (St.running, true, false) ∧
    used .fg (run apply init uncountedTrace) = 0 ∧
    used .bg (run apply init uncountedTrace) = 0 := by
  decide

/-- Proof-side trace: both pools are full, of background commands (tasks 0 to
    7) and of direct calls that are not handed off (8 to 15); one more direct
    call cannot start, its foreground wait runs out, and its worker leaves the
    foreground queue and tries the background pool
    (`handed_off_queued_work_waits_for_a_background_permit`,
    task.rs:2681-2710). -/
def queuedHandoffTrace : List Act :=
  explicitBackground 0 ++ explicitBackground 1 ++ explicitBackground 2 ++ explicitBackground 3 ++
    explicitBackground 4 ++ explicitBackground 5 ++ explicitBackground 6 ++ explicitBackground 7 ++
    directCall 8 ++ directCall 9 ++ directCall 10 ++ directCall 11 ++ directCall 12 ++
    directCall 13 ++ directCall 14 ++ directCall 15 ++
    handOff 16 ++ [.requeue 16, .start 16]

/-- **`handed_off_queued_work_waits_for_a_background_permit`.** One checked
    execution. Handed off before it started, the work is a background task
    that left the foreground queue and is still queued: behind a full
    background pool it does not start. When a background command ends it
    starts on a background permit, and the eight foreground permits are still
    with the calls that hold them. -/
theorem handed_off_queued_work_waits_for_a_background_permit :
    ((run apply init queuedHandoffTrace).tasks[16]?).map
        (fun t => (t.st, t.visible, t.pool, t.holds)) =
      some (St.queued, true, Pool.bg, false) ∧
    ((run apply init (queuedHandoffTrace ++ [.finish 0 false, .start 16])).tasks[16]?).map
        (fun t => (t.st, t.visible, t.pool, t.holds)) =
      some (St.running, true, Pool.bg, true) ∧
    used .fg (run apply init (queuedHandoffTrace ++ [.finish 0 false, .start 16])) =
      maxRunning ∧
    used .bg (run apply init (queuedHandoffTrace ++ [.finish 0 false, .start 16])) =
      maxRunning := by
  decide

/-! ## What is left: the commands that scripts await (#129)

  A command that a script awaits is a foreground call of its own: the nested
  host call admits it with `spawn_foreground` and waits for its result
  (crates/core/src/execution.rs:1536-1551). No invocation hands it off, which
  is what `Task.promote` says of a nested call. The script is a coordinator and
  holds no permit; handed off after its foreground wait, or started in the
  background, it is a background task, and the command it awaits keeps a
  *foreground* permit for as long as it runs.

  The model does not tie a script to the command it awaits. The scripts are in
  the trace below to show what they are while their commands run: background
  tasks that hold no permit. -/

/-- A script (a coordinator: no permit) that is a background task, by its
    handoff or from the start (crates/core/src/scheduling.rs:68-76, 113-126). -/
def backgroundScript (i : Nat) : List Act :=
  [.spawn .coord false, .install i, .start i, .promote i]

/-- A call that a script awaits (crates/core/src/execution.rs:1536-1551). Its
    worker starts if a foreground permit is free and stays queued otherwise. -/
def nestedCall (i : Nat) : List Act := [.spawnNested, .install i, .start i]

/-- Proof-side trace: eight background scripts (tasks 0 to 7), the command
    each awaits (tasks 8 to 15), then one more nested call (task 16). The
    reproduction `audit/lifecycle/repro/task_reattach_f1b.rs` runs it against
    the code. -/
def nestedTrace : List Act :=
  backgroundScript 0 ++ backgroundScript 1 ++ backgroundScript 2 ++ backgroundScript 3 ++
    backgroundScript 4 ++ backgroundScript 5 ++ backgroundScript 6 ++ backgroundScript 7 ++
    nestedCall 8 ++ nestedCall 9 ++ nestedCall 10 ++ nestedCall 11 ++ nestedCall 12 ++
    nestedCall 13 ++ nestedCall 14 ++ nestedCall 15 ++ nestedCall 16

/-- What gives a permit of tasks 8 to 15 back: the command ends (`finish`,
    task.rs:1330), or its aborted worker is dropped (`dropWorker`, after a
    cancellation, task.rs:1773-1798). -/
def freesNested : Act → Bool
  | .finish i _ => decide (8 ≤ i ∧ i < 16)
  | .dropWorker i => decide (8 ≤ i ∧ i < 16)
  | _ => false

/-- Proof-side: tasks 8 to 15 are nested calls that run and hold foreground
    permits; task 16 is a nested call that is not running. -/
structure Starved (s : State) : Prop where
  commands : ∀ i, i < 8 → ∃ t, s.tasks[8 + i]? = some t ∧ t.holds = true ∧ t.pool = .fg ∧
    t.visible = false ∧ t.worker = .body ∧ t.nested = true
  last : ∃ t, s.tasks[16]? = some t ∧ t.pool = .fg ∧ t.visible = false ∧ t.nested = true ∧
    t.st ≠ .running

/-- Proof-side: `Starved`, decidable. -/
def starvedB (s : State) : Bool :=
  (List.range 8).all (fun i =>
    match s.tasks[8 + i]? with
    | some t => t.holds && t.pool == .fg && !t.visible && t.worker == .body && t.nested
    | none => false) &&
  (match s.tasks[16]? with
   | some t => t.pool == .fg && !t.visible && t.nested && t.st != .running
   | none => false)

theorem starved_of_check (s : State) (h : starvedB s = true) : Starved s := by
  unfold starvedB at h
  simp only [Bool.and_eq_true, List.all_eq_true, List.mem_range] at h
  obtain ⟨h1, h2⟩ := h
  constructor
  · intro i hi
    have := h1 i hi
    split at this
    · rename_i t ht
      exact ⟨t, ht, by simp_all⟩
    · simp at this
  · split at h2
    · rename_i t ht
      exact ⟨t, ht, by simp_all⟩
    · simp at h2

theorem starved_no_permit (s : State) (h : Starved s) : hasPermit s 16 = false := by
  obtain ⟨hs, t, h16, hp, _, _, _⟩ := h
  have full : 8 ≤ (s.tasks.drop 8).countP (holdsIn .fg) :=
    le_countP_of_prefix (holdsIn .fg) 8 (s.tasks.drop 8) (by
      intro i hi
      obtain ⟨u, hu, hh, hpu, _, _, _⟩ := hs i hi
      exact ⟨u, by simpa [List.getElem?_drop] using hu, by simp [holdsIn, hh, hpu]⟩)
  have le : (s.tasks.drop 8).countP (holdsIn .fg) ≤ s.tasks.countP (holdsIn .fg) :=
    (List.drop_sublist 8 s.tasks).countP_le
  have hpool : poolOf s 16 = .fg := by simp [poolOf, h16, hp]
  simp only [hasPermit, hpool, used, maxRunning, decide_eq_false_iff_not]
  omega

theorem starved_step (s : State) (a : Act) (ha : freesNested a = false) (h : Starved s) :
    Starved (apply s a) := by
  have noPermit := starved_no_permit s h
  obtain ⟨hs, t16, h16, hp16, hv16, hn16, hst16⟩ := h
  -- an operation `f` on index `j` that keeps a running nested holder as it is
  -- when `j` is one of 8..15, and keeps task 16 a nested call that is not
  -- running when `j = 16`
  have via : ∀ (j : Nat) (f : Task → Task),
      (8 ≤ j ∧ j < 16 → ∀ t, t.holds = true → t.pool = .fg → t.visible = false →
        t.worker = .body → t.nested = true →
        (f t).holds = true ∧ (f t).pool = .fg ∧ (f t).visible = false ∧
          (f t).worker = .body ∧ (f t).nested = true) →
      (j = 16 → (f t16).pool = .fg ∧ (f t16).visible = false ∧ (f t16).nested = true ∧
        (f t16).st ≠ .running) →
      Starved { s with tasks := modAt s.tasks j f } := by
    intro j f hk hl
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp, hv, hw, hnest⟩ := hs i hi
      refine ⟨_, getElem?_modAt_some s.tasks j (8 + i) f t ht, ?_⟩
      split
      · rename_i e
        exact hk (by omega) t hh hp hv hw hnest
      · exact ⟨hh, hp, hv, hw, hnest⟩
    · refine ⟨_, getElem?_modAt_some s.tasks j 16 f t16 h16, ?_⟩
      split
      · rename_i e
        exact hl e
      · exact ⟨hp16, hv16, hn16, hst16⟩
  have app : ∀ (x : Task), Starved { s with tasks := s.tasks ++ [x] } := by
    intro x
    constructor
    · intro i hi
      obtain ⟨t, ht, rest⟩ := hs i hi
      exact ⟨t, getElem?_append_some _ ht, rest⟩
    · exact ⟨t16, getElem?_append_some _ h16, hp16, hv16, hn16, hst16⟩
  cases a with
  | spawn pool vis => exact app _
  | spawnNested => exact app _
  | reattach n => exact app _
  | restoreLost n => exact app _
  | install i =>
    exact via i _ (by intro _ t; unfold Task.install; grind) (by intro _; unfold Task.install; grind)
  | start i =>
    refine via i _ (by intro _ t; unfold Task.start; grind) ?_
    intro e
    subst e
    show (Task.start s.closed (hasPermit s 16) t16).pool = .fg ∧ _
    rw [noPermit]
    unfold Task.start
    grind
  | finish i err =>
    have hi : ¬ (8 ≤ i ∧ i < 16) := by simpa [freesNested] using ha
    exact via i _ (fun h => absurd h hi) (by intro _; unfold Task.finish; grind)
  | push i =>
    exact via i _ (by intro _ t; unfold Task.push; grind) (by intro _; unfold Task.push; grind)
  | dropWorker i =>
    have hi : ¬ (8 ≤ i ∧ i < 16) := by simpa [freesNested] using ha
    exact via i _ (fun h => absurd h hi) (by intro _; unfold Task.dropWorker; grind)
  | cancel i =>
    exact via i _ (by intro _ t; unfold Task.cancel Task.settle; grind)
      (by intro _; unfold Task.cancel Task.settle; grind)
  | cancelAttached i =>
    exact via i _ (by intro _ t; unfold Task.cancelAttached Task.cancel Task.settle; grind)
      (by intro _; unfold Task.cancelAttached Task.cancel Task.settle; grind)
  | promote i =>
    -- no invocation hands a nested call off: `Task.promote` leaves it as it is
    exact via i _ (by intro _ t; unfold Task.promote; grind) (by intro _; unfold Task.promote; grind)
  | requeue i =>
    exact via i _ (by intro _ t; unfold Task.requeue; grind) (by intro _; unfold Task.requeue; grind)
  | release i =>
    exact via i _ (by intro _ t; unfold Task.release; grind) (by intro _; unfold Task.release; grind)
  | collect i =>
    exact via i _ (by intro _ t; unfold Task.collect Task.settle; grind)
      (by intro _; unfold Task.collect Task.settle; grind)
  | observe i =>
    exact via i _ (by intro _ t; unfold Task.observe; grind) (by intro _; unfold Task.observe; grind)
  | unobserve i =>
    exact via i _ (by intro _ t; unfold Task.unobserve; grind)
      (by intro _; unfold Task.unobserve; grind)
  | drain i =>
    exact via i _ (by intro _ t; unfold Task.drain Task.eligible Task.settle; grind)
      (by intro _; unfold Task.drain Task.eligible Task.settle; grind)
  | drainObserved i =>
    exact via i _ (by intro _ t; unfold Task.drainObserved; grind)
      (by intro _; unfold Task.drainObserved; grind)
  | pushOwed i =>
    exact via i _ (by intro _ t; unfold Task.pushOwed; grind)
      (by intro _; unfold Task.pushOwed; grind)
  | close =>
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp, hv, hw, hnest⟩ := hs i hi
      refine ⟨t.closeOne, by simp [apply, ht], ?_⟩
      unfold Task.closeOne; grind
    · refine ⟨t16.closeOne, by simp [apply, h16], ?_⟩
      unfold Task.closeOne; grind
  | interruptClose => exact ⟨hs, t16, h16, hp16, hv16, hn16, hst16⟩

/-- The state `nestedTrace` reaches: eight background scripts that hold no
    permit, the eight commands they await, hidden, running, with all eight
    foreground permits, and a ninth nested call that is queued. -/
theorem nested_work_holds_the_foreground_pool :
    (run apply init nestedTrace).tasks.map (fun t => (t.pool, t.visible, t.st, t.holds)) =
      List.replicate 8 (Pool.coord, true, St.running, false) ++
      List.replicate 8 (Pool.fg, false, St.running, true) ++
      [(Pool.fg, false, St.queued, false)] ∧
    used .fg (run apply init nestedTrace) = maxRunning ∧
    used .bg (run apply init nestedTrace) = 0 := by
  decide

/-- **`nested_work_of_background_scripts_starves_foreground_calls`.** From the
    state `nestedTrace` reaches, whatever happens next, the ninth nested call
    never starts, as long as none of the eight commands ends or has its
    aborted worker dropped. More calls, collections, cancellations of other
    work, the handoff of any direct call or of the scripts themselves change
    nothing. Neither does an attempt to hand one of the commands off:
    `Task.promote` leaves a nested call as it is. That is the reading of
    crates/core/src/execution.rs:1536-1551 on which the statement rests, and
    the reproduction named at `nestedTrace` agrees with it; a fix of #129
    changes `Task.promote` or adds a step, and this statement with it. The
    ninth call is a nested one because a direct call would wait its foreground
    wait out and then leave for the background pool
    (`handed_off_queued_work_waits_for_a_background_permit`). -/
theorem nested_work_of_background_scripts_starves_foreground_calls (more : List Act)
    (hm : ∀ a ∈ more, freesNested a = false) :
    ∃ t, (run apply (run apply init nestedTrace) more).tasks[16]? = some t ∧
      t.st ≠ .running := by
  have base : Starved (run apply init nestedTrace) := starved_of_check _ (by decide)
  have := invariant_run_of apply Starved (fun a => freesNested a = false) starved_step more _ hm base
  obtain ⟨t, ht, _, _, _, hst⟩ := this.last
  exact ⟨t, ht, hst⟩

end Bruh.Lifecycle.Tasks
