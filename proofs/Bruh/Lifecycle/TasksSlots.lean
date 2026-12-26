/-
  Bruh.Lifecycle.TasksSlots — execution permits: the bound, and the handoff.

  * `slots_bounded`: at most `MAX_RUNNING` workers of each pool hold a permit,
    in every reachable state.
  * "Background work cannot starve foreground calls" (task.rs:28-37), for work
    handed off by a direct call, including calls a script awaits
    (crates/core/src/scheduling.rs:68-81, 113-126; task.rs:1175-1185):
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
  * `queued_handoff_skips_foreground`: the handoff has priority over the
    permit. `late_handoff_returns_foreground`: even if the worker took the
    permit, a handoff before the locked check sends it to the background
    pool (#183). `nested_work_leaves_foreground_free` and
    `nested_work_returns_foreground_permits` check both paths for #129.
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
  | spawnNested _ => exact app _ (by unfold holdsIn Task.spawnedNested Task.spawned; grind)
  | reattach n => exact app _ (by unfold holdsIn Task.reattached Task.spawned; grind)
  | restoreLost n => exact app _ (by unfold holdsIn Task.restoredLost; grind)
  | install i => exact mono i _ (by intro u _; unfold holdsIn Task.install; grind)
  | start i =>
    show (modAt s.tasks i (Task.start s.closed (hasPermit s i))).countP (holdsIn p) ≤ maxRunning
    by_cases hp : hasPermit s i = true ∧ poolOf s i = p
    · obtain ⟨h1, h2⟩ := hp
      have room : used p s < maxRunning := by
        subst h2
        simpa [hasPermit] using (Bool.and_eq_true_iff.mp h1).1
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
  | cancel i awaited => exact mono i _ (by intro u _; unfold holdsIn Task.cancel Task.settle; grind)
  | cancelAttached i awaited =>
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
    task.rs:3565-3590). -/
def explicitBackground (i : Nat) : List Act := [.spawn .bg true, .install i, .start i, .promote i]

/-- Proof-side trace: eight `explicitBackground` (`spawn_with`,
    task.rs:822-838), then a foreground call. -/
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
    (`spawn_foreground`, task.rs:1092-1108). Its worker starts if a foreground
    permit is free and stays queued otherwise. -/
def directCall (i : Nat) : List Act := [.spawn .fg false, .install i, .start i]

/-- Such a call not finished after its foreground wait, running or still
    queued: handed to the background (`promote`,
    crates/core/src/scheduling.rs:113-126). -/
def handOff (i : Nat) : List Act := directCall i ++ [.promote i]

/-- Proof-side: one for a task that was handed off and still holds a
    foreground permit, which its worker owes back. -/
def owedT (signals : Nat → Bool) (t : Task) : Nat := if t.handed signals && holdsIn .fg t then 1 else 0

/-- Proof-side: the foreground permits that handed-off work still holds. -/
def owed (s : State) : Nat := sumOf (owedT s.signals) s.tasks

theorem owedT_pos {signals : Nat → Bool} {t : Task} (h : 0 < owedT signals t) :
    t.handed signals = true ∧ holdsIn .fg t = true := by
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
theorem release_keeps_running (signals : Nat → Bool) (t : Task) :
    (t.release signals).st = t.st ∧ (t.release signals).worker = t.worker ∧ (t.release signals).handle = t.handle ∧
    (t.release signals).aborted = t.aborted ∧ (t.release signals).visible = t.visible ∧
    (t.release signals).pool = t.pool ∧ (t.release signals).present = t.present := by
  unfold Task.release
  split <;> simp

/-- No release changes the watch that a nested worker reads. -/
theorem signals_release (s : State) (i : Nat) : (apply s (.release i)).signals = s.signals := by
  funext j
  unfold State.signals
  by_cases e : i = j
  · subst j
    simp only [apply, getElem?_modAt_eq]
    cases s.tasks[i]? with
    | none => rfl
    | some t =>
      obtain ⟨_, _, _, _, hv, hp, _⟩ := release_keeps_running s.signals t
      simp [hp, hv]
  · simp only [apply, getElem?_modAt_ne _ _ _ _ e]

/-- The step itself, in any state: handed-off work whose worker runs with a
    foreground permit gives it back. -/
theorem release_gives_back (s : State) (i : Nat) (t : Task) (hi : s.tasks[i]? = some t)
    (hv : t.handed s.signals = true) (hf : holdsIn .fg t = true) (hw : t.worker = .body) :
    (apply s (.release i)).tasks[i]? = some { t with holds := false } ∧
      owed (apply s (.release i)) < owed s := by
  obtain ⟨hh, hp⟩ := holds_of_holdsIn hf
  have hr : t.release s.signals = { t with holds := false } := by
    unfold Task.release
    simp [hw, hp, hv, hh]
  refine ⟨?_, ?_⟩
  · show (modAt s.tasks i (Task.release s.signals))[i]? = _
    rw [getElem?_modAt_eq, hi]
    simp [hr]
  · unfold owed
    rw [signals_release]
    refine sumOf_modAt_lt (owedT s.signals) s.tasks i (Task.release s.signals) t hi ?_
    rw [hr]
    simp [owedT, holdsIn, hv, hh, hp]

/-- A release leaves every holder of a foreground permit handed off, if every
    one was before. -/
theorem release_keeps_handed_holders (signals : Nat → Bool) (x : Task)
    (hx : holdsIn .fg x = true → x.handed signals = true) :
    holdsIn .fg (x.release signals) = true → (x.release signals).handed signals = true := by
  unfold Task.release
  split
  · simp [holdsIn]
  · exact hx

/-- **`handed_off_work_gives_its_foreground_permit_back`.** Work that a call
    handed to the background (it or its coordinator is visible) and whose
    worker still holds a foreground permit gives that permit back by a step
    of the worker's own:
    the step is enabled in every reachable state, it needs nothing from the
    command, and after it the work holds no permit and runs on
    (`release_keeps_running`). A handed-off server does not keep a foreground
    slot for as long as it lives. -/
theorem handed_off_work_gives_its_foreground_permit_back (acts : List Act) (i : Nat) (t : Task)
    (hi : (run apply init acts).tasks[i]? = some t) (hv : t.handed (run apply init acts).signals = true)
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
        exists_pos_of_sumOf_pos (owedT s.signals) s.tasks (by unfold owed at hz; omega)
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
        t.handed (run apply (run apply init acts) more).signals = true → holdsIn .fg t = false := by
  obtain ⟨more, hm, h0⟩ :=
    releases_reach_zero _ (run apply init acts) (Nat.le_refl _) (tasks_owned acts)
  refine ⟨more, hm, ?_⟩
  intro t ht hv
  have z := sumOf_eq_zero (owedT _) _ h0 t ht
  unfold owedT at z
  cases hf : holdsIn .fg t with
  | false => rfl
  | true => simp [hv, hf] at z

/-- Proof-side: what a release leaves as it is: the task at `j`, the open
    table, and that every holder of a foreground permit was handed off. -/
structure Waits (j : Nat) (t : Task) (s : State) : Prop where
  there : s.tasks[j]? = some t
  opened : s.closed = false
  handed : ∀ u ∈ s.tasks, holdsIn .fg u = true → u.handed s.signals = true
  foreground : t.handed s.signals = false

theorem waits_release (j : Nat) (t : Task) (hw : t.worker = .waiting) (s : State) (a : Act)
    (ha : ∃ i, a = Act.release i) (h : Waits j t s) : Waits j t (apply s a) := by
  obtain ⟨i, rfl⟩ := ha
  obtain ⟨h1, h2, h3, h4⟩ := h
  -- a worker that waits holds nothing to give back
  have ht : t.release s.signals = t := by
    unfold Task.release
    simp [hw]
  refine ⟨?_, h2, ?handed, ?foreground⟩
  case handed =>
    rw [signals_release]
    exact forall_modAt (P := fun (u : Task) => holdsIn .fg u = true → u.handed s.signals = true)
      (release_keeps_handed_holders s.signals) h3
  case foreground => rw [signals_release]; exact h4
  show (modAt s.tasks i (Task.release s.signals))[j]? = some t
  rw [getElem?_modAt_some s.tasks i j (Task.release s.signals) t h1]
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
  obtain ⟨hj, hopen, hall, hfg⟩ := k
  have nofg : ∀ u ∈ s.tasks, holdsIn .fg u = false := by
    intro u hu
    have z := sumOf_eq_zero (owedT s.signals) s.tasks h0 u hu
    unfold owedT at z
    cases hf : holdsIn .fg u with
    | false => rfl
    | true => simp [hall u hu hf, hf] at z
  have free : hasPermit s j = true := by
    have hu0 : used .fg s = 0 := by
      unfold used
      exact List.countP_eq_zero.mpr (by intro u hu; simp [nofg u hu])
    simp [hasPermit, poolOf, hj, hp, hu0, maxRunning, hfg]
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
    (hfg : t.handed (run apply init acts).signals = false)
    (hall : ∀ u ∈ (run apply init acts).tasks,
      holdsIn .fg u = true → u.handed (run apply init acts).signals = true) :
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧
      ∃ t', (apply (run apply (run apply init acts) more) (.start j)).tasks[j]? = some t' ∧
        t'.st = .running ∧ holdsIn .fg t' = true := by
  obtain ⟨more, hm, h0⟩ :=
    releases_reach_zero _ (run apply init acts) (Nat.le_refl _) (tasks_owned acts)
  have keep := invariant_run_of apply (Waits j t) (fun a => ∃ i, a = Act.release i)
    (waits_release j t hw) more _ hm ⟨hj, hopen, hall, hfg⟩
  exact ⟨more, hm, starts_when_free _ j t h0 keep hpres hq hw hp⟩

/-! ### The same, on executions of the code's tests -/

/-- Proof-side trace: eight foreground commands that do not end fill the
    pool, a ninth call queues behind them, their foreground waits run out,
    their workers give the permits back, and the ninth starts
    (`handed_off_running_work_gives_back_its_foreground_permit`,
    task.rs:2590-2620). -/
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
    task.rs:2817-2846). -/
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

/-! ## A script's handoff is its awaited calls' handoff (#129) -/

/-- The awaited call never has a handoff of its own. -/
theorem awaited_call_is_not_promoted (t : Task) (j : Nat) (ht : t.coordinator = some j) :
    t.promote = t := by
  simp [Task.promote, ht]

/-- The handoff includes every call the script awaits, whether or not its
    worker has started. The call needs no receipt of its own. -/
theorem background_script_signals_nested (s : State) (j : Nat) (c t : Task)
    (hc : s.tasks[j]? = some c) (hp : c.pool = .coord) (hv : c.visible = true)
    (ht : t.coordinator = some j) : t.handed s.signals = true := by
  simp [Task.handed, ht, State.signals, hc, hp, hv]

/-- One poll of a queued foreground worker's biased select (task.rs:1284-1306).
    `watch` is the signal at the first poll, `free` the permit at the second.
    Only here, off the table, a waiting worker can hold a permit. -/
def Task.pollForeground (watch free : Bool) (t : Task) : Task :=
  if watch then { t with pool := .bg }
  else if free then { t with holds := true }
  else t

/-- After taking a foreground permit, read the entry and the signal under
    the lock shared with `promote` (task.rs:1307-1335, 1687-1705). Include
    the permit's drop on either return or requeue, before any further await. -/
def Task.recheck (closed : Bool) (signals : Nat → Bool) (t : Task) : Task :=
  if closed || !t.present || t.st != .queued then { t with holds := false, worker := .gone }
  else if t.handed signals then { t with holds := false, pool := .bg }
  else { t with st := .running, worker := .body }

/-- Even with a free permit, a queued worker that sees the signal when
    polling the watch skips foreground acquisition and requeues. -/
theorem queued_handoff_skips_foreground (s : State) (i : Nat) (t : Task)
    (hi : s.tasks[i]? = some t) (hw : t.worker = .waiting) (hp : t.pool = .fg)
    (hv : t.handed s.signals = true) :
    t.pollForeground true true = { t with pool := .bg } ∧
    (apply s (.start i)).tasks[i]? = some t ∧
    (apply s (.requeue i)).tasks[i]? = some { t with pool := .bg } := by
  simp [Task.pollForeground, apply, getElem?_modAt_eq, hi, Task.start, Task.requeue,
    hasPermit, hw, hp, hv]

/-- #183 (task.rs:2699-2781). The watch missed the handoff. A permit was
    free by the second poll, possibly from a sibling reacting to that same
    handoff. If the entry is still queued and the signal has arrived by the
    locked check, the worker returns the permit and the table sees exactly
    a requeue, not a start. `s` supplies the entry and signal at the lock. -/
theorem late_handoff_returns_foreground (s : State) (i : Nat) (t : Task)
    (hi : s.tasks[i]? = some t) (hw : t.worker = .waiting) (hp : t.pool = .fg)
    (hh : t.holds = false) (hc : s.closed = false) (ht : t.present = true)
    (hq : t.st = .queued) (hv : t.handed s.signals = true) :
    let held := t.pollForeground false true
    let checked := held.recheck s.closed s.signals
    held.holds = true ∧ checked.holds = false ∧ checked.st = .queued ∧
    checked.pool = .bg ∧ (apply s (.requeue i)).tasks[i]? = some checked := by
  have signal : ({ t with holds := true } : Task).handed s.signals = true := hv
  simp only [Task.pollForeground, Bool.false_eq_true, ↓reduceIte, Task.recheck, signal]
  simp [hc, ht, hq, apply, getElem?_modAt_eq,
    hi, Task.requeue, hw, hp, hv, hh]

/-- Without a handoff the same locked check is the table's foreground start. -/
theorem foreground_recheck_starts (s : State) (i : Nat) (t : Task)
    (hi : s.tasks[i]? = some t) (hw : t.worker = .waiting) (hp : t.pool = .fg)
    (hc : s.closed = false) (ht : t.present = true) (hq : t.st = .queued)
    (hv : t.handed s.signals = false) (room : used .fg s < maxRunning) :
    let held := t.pollForeground false true
    (apply s (.start i)).tasks[i]? = some (held.recheck s.closed s.signals) := by
  have signal : ({ t with holds := true } : Task).handed s.signals = false := hv
  simp only [Task.pollForeground, Bool.false_eq_true, ↓reduceIte, Task.recheck, signal]
  simp [hc, ht, hq, apply, getElem?_modAt_eq,
    hi, Task.start, hw, hp, hv, hasPermit, poolOf, room, show (Pool.fg != Pool.coord) = true by decide]

/-- A script awaits one more call (crates/core/src/execution.rs:1536-1553). Try the
    foreground permit, then the background one if the handoff won. -/
def nestedCall (j i : Nat) : List Act :=
  [.spawnNested j, .install i, .start i, .requeue i, .start i]

/-- Proof-side trace: a script, handed off or not, awaits eight calls. -/
def scriptCalls (background : Bool) : List Act :=
  [.spawn .coord false, .install 0, .start 0] ++ (if background then [.promote 0] else []) ++
    nestedCall 0 1 ++ nestedCall 0 2 ++ nestedCall 0 3 ++ nestedCall 0 4 ++
    nestedCall 0 5 ++ nestedCall 0 6 ++ nestedCall 0 7 ++ nestedCall 0 8

/-- One checked execution: eight background commands can fill the background
    pool and keep a ninth one queued, but not a foreground call. The calls
    awaiting a background permit are hidden, not new receipts (task.rs:2661-2697, 2783-2815). -/
theorem nested_work_leaves_foreground_free :
    let s := run apply init (scriptCalls true ++ nestedCall 0 9 ++ directCall 10)
    s.tasks.map (fun t => (t.pool, t.visible, t.st, t.holds)) =
      [(Pool.coord, true, St.running, false)] ++
      List.replicate 8 (Pool.bg, false, St.running, true) ++
      [(Pool.bg, false, St.queued, false), (Pool.fg, false, St.running, true)] ∧
    used .fg s = 1 ∧ used .bg s = maxRunning := by
  decide

/-- One checked execution: a coordinator's handoff frees the eight permits
    of the calls it awaits, without finishing any of them (task.rs:2622-2659). -/
theorem nested_work_returns_foreground_permits :
    let s := run apply init (scriptCalls false ++ [.promote 0])
    let s' := run apply s [.release 1, .release 2, .release 3, .release 4,
      .release 5, .release 6, .release 7, .release 8]
    used .fg s = maxRunning ∧ used .fg s' = 0 ∧ used .bg s' = 0 ∧
    s'.tasks.map (fun t => (t.visible, t.st, t.holds)) =
      [(true, St.running, false)] ++ List.replicate 8 (false, St.running, false) := by
  decide

end Bruh.Lifecycle.Tasks
