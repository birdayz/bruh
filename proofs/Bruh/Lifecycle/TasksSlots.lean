/-
  Bruh.Lifecycle.TasksSlots — execution permits: the bound, and the handoff.

  * `slots_bounded`: at most `MAX_RUNNING` workers of each pool hold a permit,
    in every reachable state.
  * "Background work cannot starve foreground calls" (task.rs:28-36), for work
    that a direct call hands to the background after its foreground wait
    (crates/core/src/scheduling.rs:107-120):
    `handed_off_work_gives_its_foreground_permit_back`: the worker of such
    work gives its foreground permit back by a step of its own, whatever its
    command does; `handed_off_permits_all_come_back`: those steps alone leave
    no handed-off work with a foreground permit;
    `handed_off_work_cannot_starve_foreground_calls`: when handed-off work
    holds every foreground permit, those steps let a queued foreground call
    start, and no command has to end for it.
  * What a handoff does to the work itself:
    `foreground_call_runs_beside_handed_off_work`,
    `handed_off_work_runs_in_neither_pool` (running work that was handed off
    holds no permit at all, so the bound is on permits, not on running
    operations) and `handed_off_queued_work_waits_for_a_background_permit`.
  * The refutation that is left (#129):
    `nested_work_of_background_scripts_starves_foreground_calls`. A command
    that a script awaits is a foreground call of its own, which nothing hands
    off, whatever becomes of the script.

  Until #122 a handoff changed visibility only and the work kept its
  foreground permit: eight commands that did not end kept every later
  foreground operation queued (#101).
-/
import Bruh.Lifecycle.TasksOwn
import Bruh.Lifecycle.TasksResults

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Proof-side: both pools respect `MAX_RUNNING` (task.rs:44). -/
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

/-! ## A handoff gives the foreground permit back -/

/-- A direct foreground call that is admitted and started: hidden, in the
    foreground pool (`spawn_foreground`, task.rs:945-961). -/
def heldCall (i : Nat) : List Act := [.spawn .fg false, .install i, .start i]

/-- Such a call still running after its foreground wait: handed to the
    background (`promote`, crates/core/src/scheduling.rs:107-120). -/
def handOff (i : Nat) : List Act := heldCall i ++ [.promote i]

/-- Proof-side: one for a task that was handed off and still holds a
    foreground permit, which its worker owes back. -/
def owedT (t : Task) : Nat := if t.visible && holdsIn .fg t then 1 else 0

/-- Proof-side: the foreground permits that handed-off work still holds. -/
def owed (s : State) : Nat := sumOf owedT s.tasks

/-- Proof-side: only a worker running its tool's future holds a permit
    (`permit_holder_is_running`), as a property of one state. -/
def Holders (s : State) : Prop := ∀ u ∈ s.tasks, u.holds = true → u.worker = .body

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

theorem holders_release (s : State) (i : Nat) (h : Holders s) :
    Holders (apply s (.release i)) :=
  forall_modAt (P := fun (u : Task) => u.holds = true → u.worker = .body)
    (by intro t ht; unfold Task.release; grind) h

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

theorem releases_reach_zero (b : Nat) : ∀ (s : State), owed s ≤ b → Holders s →
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧ owed (run apply s more) = 0 := by
  induction b with
  | zero =>
    intro s hb _
    exact ⟨[], by simp, by simpa using hb⟩
  | succ b ih =>
    intro s hb hold
    by_cases hz : owed s = 0
    · exact ⟨[], by simp, by simpa using hz⟩
    · obtain ⟨i, u, hu, hpos⟩ :=
        exists_pos_of_sumOf_pos owedT s.tasks (by unfold owed at hz; omega)
      obtain ⟨huv, huf⟩ := owedT_pos hpos
      have hub := hold u (List.mem_of_getElem? hu) (holds_of_holdsIn huf).1
      obtain ⟨_, hlt⟩ := release_gives_back s i u hu huv huf hub
      obtain ⟨more, hm, h0⟩ := ih (apply s (.release i)) (by omega) (holders_release s i hold)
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
  obtain ⟨more, hm, h0⟩ := releases_reach_zero _ (run apply init acts) (Nat.le_refl _)
    (fun u hu hh => permit_holder_is_running acts u hu hh)
  refine ⟨more, hm, ?_⟩
  intro t ht hv
  have z := sumOf_eq_zero owedT _ h0 t ht
  unfold owedT at z
  cases hf : holdsIn .fg t with
  | false => rfl
  | true => simp [hv, hf] at z

theorem starts_after_releases (b : Nat) : ∀ (s : State) (j : Nat) (t : Task),
    owed s ≤ b → Holders s → s.tasks[j]? = some t → t.present = true → t.st = .queued →
    t.worker = .waiting → t.pool = .fg → s.closed = false →
    (∀ u ∈ s.tasks, holdsIn .fg u = true → u.visible = true) →
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧
      ∃ t', (apply (run apply s more) (.start j)).tasks[j]? = some t' ∧
        t'.st = .running ∧ holdsIn .fg t' = true := by
  induction b with
  | zero =>
    intro s j t hb _ hj hpres hq hw hp hopen hall
    refine ⟨[], by simp, ?_⟩
    -- no foreground permit is held at all
    have nofg : ∀ u ∈ s.tasks, holdsIn .fg u = false := by
      intro u hu
      have z := sumOf_eq_zero owedT s.tasks (by unfold owed at hb; omega) u hu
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
  | succ b ih =>
    intro s j t hb hold hj hpres hq hw hp hopen hall
    by_cases hz : owed s = 0
    · exact ih s j t (by omega) hold hj hpres hq hw hp hopen hall
    · obtain ⟨i, u, hu, hpos⟩ :=
        exists_pos_of_sumOf_pos owedT s.tasks (by unfold owed at hz; omega)
      obtain ⟨huv, huf⟩ := owedT_pos hpos
      have hub := hold u (List.mem_of_getElem? hu) (holds_of_holdsIn huf).1
      obtain ⟨_, hlt⟩ := release_gives_back s i u hu huv huf hub
      -- the queued call is not the one that gives its permit back: it waits
      have hij : i ≠ j := by
        intro e
        subst e
        rw [hj] at hu
        cases hu
        rw [hw] at hub
        cases hub
      have hj' : (apply s (.release i)).tasks[j]? = some t := by
        show (modAt s.tasks i Task.release)[j]? = _
        rw [getElem?_modAt_ne _ _ _ _ hij]
        exact hj
      have hall' : ∀ u ∈ (apply s (.release i)).tasks, holdsIn .fg u = true → u.visible = true :=
        forall_modAt (P := fun (u : Task) => holdsIn .fg u = true → u.visible = true)
          release_keeps_visible_holders hall
      obtain ⟨more, hm, t', ht', hr⟩ := ih (apply s (.release i)) j t (by omega)
        (holders_release s i hold) hj' hpres hq hw hp hopen hall'
      refine ⟨.release i :: more, ?_, t', by simpa using ht', hr⟩
      intro a ha
      rcases List.mem_cons.mp ha with rfl | ha
      · exact ⟨i, rfl⟩
      · exact hm a ha

/-- **`handed_off_work_cannot_starve_foreground_calls`.** In a reachable state
    in which every foreground permit is held by handed-off work, a foreground
    call that is queued starts after the workers' own steps: each gives its
    permit back, and the call takes one. No command has to end. Before #122
    the opposite held: the call stayed queued for as long as none of the
    commands ended (#101). -/
theorem handed_off_work_cannot_starve_foreground_calls (acts : List Act) (j : Nat) (t : Task)
    (hj : (run apply init acts).tasks[j]? = some t) (hpres : t.present = true)
    (hq : t.st = .queued) (hw : t.worker = .waiting) (hp : t.pool = .fg)
    (hopen : (run apply init acts).closed = false)
    (hall : ∀ u ∈ (run apply init acts).tasks, holdsIn .fg u = true → u.visible = true) :
    ∃ more, (∀ a ∈ more, ∃ i, a = Act.release i) ∧
      ∃ t', (apply (run apply (run apply init acts) more) (.start j)).tasks[j]? = some t' ∧
        t'.st = .running ∧ holdsIn .fg t' = true :=
  starts_after_releases _ _ j t (Nat.le_refl _)
    (fun u hu hh => permit_holder_is_running acts u hu hh) hj hpres hq hw hp hopen hall

/-! ### The same, on the executions of #101 and of the code's tests -/

/-- Proof-side trace: eight foreground commands that do not end fill the
    pool, a ninth call queues behind them, their foreground waits run out,
    their workers give the permits back, and the ninth starts
    (`handed_off_running_work_gives_back_its_foreground_permit`,
    task.rs:2327-2357). -/
def handoffTrace : List Act :=
  heldCall 0 ++ heldCall 1 ++ heldCall 2 ++ heldCall 3 ++ heldCall 4 ++ heldCall 5 ++
    heldCall 6 ++ heldCall 7 ++ heldCall 8 ++
    [.promote 0, .promote 1, .promote 2, .promote 3, .promote 4, .promote 5, .promote 6,
     .promote 7] ++
    [.release 0, .release 1, .release 2, .release 3, .release 4, .release 5, .release 6,
     .release 7] ++
    [.start 8]

/-- **`foreground_call_runs_beside_handed_off_work`.** After `handoffTrace`
    the eight handed-off commands are background tasks that still run and hold
    no permit, and the ninth call runs with a foreground permit: the one
    foreground permit in use. -/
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

/-- **`handed_off_work_runs_in_neither_pool`.** Work handed off while it runs
    keeps running and is counted by neither pool: after `uncountedTrace` nine
    commands run, one more than `MAX_RUNNING`, and both pools are empty. The
    permits bound what is queued behind them, not what runs. -/
theorem handed_off_work_runs_in_neither_pool :
    (run apply init uncountedTrace).tasks.map (fun t => (t.st, t.visible, t.holds)) =
      List.replicate 9 (St.running, true, false) ∧
    used .fg (run apply init uncountedTrace) = 0 ∧
    used .bg (run apply init uncountedTrace) = 0 := by
  decide

/-- Proof-side trace: the foreground pool is full of calls that were not
    handed off; a ninth call cannot start and its foreground wait runs out
    (`handed_off_queued_work_waits_for_a_background_permit`,
    task.rs:2359-2388). -/
def queuedHandoffTrace : List Act :=
  heldCall 0 ++ heldCall 1 ++ heldCall 2 ++ heldCall 3 ++ heldCall 4 ++ heldCall 5 ++
    heldCall 6 ++ heldCall 7 ++ handOff 8

/-- **`handed_off_queued_work_waits_for_a_background_permit`.** Handed off
    before it started, the work is still queued and holds nothing; its worker
    leaves the foreground queue (`requeue`) and starts on a background permit,
    while the eight foreground permits stay with the calls that hold them. -/
theorem handed_off_queued_work_waits_for_a_background_permit :
    ((run apply init queuedHandoffTrace).tasks[8]?).map
        (fun t => (t.st, t.visible, t.pool, t.holds)) =
      some (St.queued, true, Pool.fg, false) ∧
    ((run apply init (queuedHandoffTrace ++ [.requeue 8, .start 8])).tasks[8]?).map
        (fun t => (t.st, t.visible, t.pool, t.holds)) =
      some (St.running, true, Pool.bg, true) ∧
    used .fg (run apply init (queuedHandoffTrace ++ [.requeue 8, .start 8])) = 8 ∧
    used .bg (run apply init (queuedHandoffTrace ++ [.requeue 8, .start 8])) = 1 := by
  decide

/-! ## What is left: the commands that scripts await (#129)

  A command that a script awaits is a foreground call of its own: the nested
  host call admits it with `spawn_foreground` and waits for its result
  (crates/core/src/execution.rs:1523-1538), and never promotes it. The script
  is a coordinator and holds no permit; when it is handed off after its
  foreground wait, or was started in the background, it is a background task,
  and the command it awaits keeps a *foreground* permit for as long as it
  runs. No handoff reaches that permit. -/

/-- A script (a coordinator: no permit) that is a background task, by its
    handoff or from the start (crates/core/src/scheduling.rs:68-76, 107-120). -/
def backgroundScript (i : Nat) : List Act :=
  [.spawn .coord false, .install i, .start i, .promote i]

/-- Proof-side trace: eight background scripts (tasks 0 to 7), the command
    each awaits (tasks 8 to 15, nested foreground calls), then one more
    foreground call (task 16). -/
def nestedTrace : List Act :=
  backgroundScript 0 ++ backgroundScript 1 ++ backgroundScript 2 ++ backgroundScript 3 ++
    backgroundScript 4 ++ backgroundScript 5 ++ backgroundScript 6 ++ backgroundScript 7 ++
    heldCall 8 ++ heldCall 9 ++ heldCall 10 ++ heldCall 11 ++ heldCall 12 ++ heldCall 13 ++
    heldCall 14 ++ heldCall 15 ++ heldCall 16

/-- What the continuation is not to do. A permit of tasks 8 to 15 comes back
    when the command ends (`finish`) or its aborted worker is dropped
    (`dropWorker`). And none of the nested calls, 8 to 16, is handed off
    (`promote`): the nested host call never does that
    (crates/core/src/execution.rs:1523-1538). -/
def freesNested : Act → Bool
  | .finish i _ => decide (8 ≤ i ∧ i < 16)
  | .dropWorker i => decide (8 ≤ i ∧ i < 16)
  | .promote i => decide (8 ≤ i ∧ i ≤ 16)
  | _ => false

/-- Proof-side: tasks 8 to 15 are hidden, run and hold foreground permits;
    task 16 is foreground work that is hidden and not running. -/
structure Starved (s : State) : Prop where
  nested : ∀ i, i < 8 → ∃ t, s.tasks[8 + i]? = some t ∧ t.holds = true ∧ t.pool = .fg ∧
    t.visible = false ∧ t.worker = .body
  last : ∃ t, s.tasks[16]? = some t ∧ t.pool = .fg ∧ t.visible = false ∧ t.st ≠ .running

/-- Proof-side: `Starved`, decidable. -/
def starvedB (s : State) : Bool :=
  (List.range 8).all (fun i =>
    match s.tasks[8 + i]? with
    | some t => t.holds && t.pool == .fg && !t.visible && t.worker == .body
    | none => false) &&
  (match s.tasks[16]? with
   | some t => t.pool == .fg && !t.visible && t.st != .running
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
  obtain ⟨hs, t, h16, hp, _, _⟩ := h
  have full : 8 ≤ (s.tasks.drop 8).countP (holdsIn .fg) :=
    le_countP_of_prefix (holdsIn .fg) 8 (s.tasks.drop 8) (by
      intro i hi
      obtain ⟨u, hu, hh, hpu, _, _⟩ := hs i hi
      exact ⟨u, by simpa [List.getElem?_drop] using hu, by simp [holdsIn, hh, hpu]⟩)
  have le : (s.tasks.drop 8).countP (holdsIn .fg) ≤ s.tasks.countP (holdsIn .fg) :=
    (List.drop_sublist 8 s.tasks).countP_le
  have hpool : poolOf s 16 = .fg := by simp [poolOf, h16, hp]
  simp only [hasPermit, hpool, used, maxRunning, decide_eq_false_iff_not]
  omega

theorem starved_step (s : State) (a : Act) (ha : freesNested a = false) (h : Starved s) :
    Starved (apply s a) := by
  have noPermit := starved_no_permit s h
  obtain ⟨hs, t16, h16, hp16, hv16, hst16⟩ := h
  -- an operation `f` on index `j` that keeps a hidden foreground holder as it
  -- is when `j` is one of 8..15, and keeps task 16 hidden, foreground and not
  -- running when `j = 16`
  have via : ∀ (j : Nat) (f : Task → Task),
      (8 ≤ j ∧ j < 16 → ∀ t, t.holds = true → t.pool = .fg → t.visible = false →
        t.worker = .body →
        (f t).holds = true ∧ (f t).pool = .fg ∧ (f t).visible = false ∧ (f t).worker = .body) →
      (j = 16 → (f t16).pool = .fg ∧ (f t16).visible = false ∧ (f t16).st ≠ .running) →
      Starved { s with tasks := modAt s.tasks j f } := by
    intro j f hk hn
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp, hv, hw⟩ := hs i hi
      refine ⟨_, getElem?_modAt_some s.tasks j (8 + i) f t ht, ?_⟩
      split
      · rename_i e
        exact hk (by omega) t hh hp hv hw
      · exact ⟨hh, hp, hv, hw⟩
    · refine ⟨_, getElem?_modAt_some s.tasks j 16 f t16 h16, ?_⟩
      split
      · rename_i e
        exact hn e
      · exact ⟨hp16, hv16, hst16⟩
  have app : ∀ (x : Task), Starved { s with tasks := s.tasks ++ [x] } := by
    intro x
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp, hv, hw⟩ := hs i hi
      exact ⟨t, getElem?_append_some _ ht, hh, hp, hv, hw⟩
    · exact ⟨t16, getElem?_append_some _ h16, hp16, hv16, hst16⟩
  cases a with
  | spawn pool vis => exact app _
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
    have hi : ¬ (8 ≤ i ∧ i ≤ 16) := by simpa [freesNested] using ha
    exact via i _ (fun h => absurd ⟨h.1, by omega⟩ hi) (fun e => absurd ⟨by omega, by omega⟩ hi)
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
  | close =>
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp, hv, hw⟩ := hs i hi
      refine ⟨t.closeOne, by simp [apply, ht], ?_⟩
      unfold Task.closeOne; grind
    · refine ⟨t16.closeOne, by simp [apply, h16], ?_⟩
      unfold Task.closeOne; grind
  | interruptClose => exact ⟨hs, t16, h16, hp16, hv16, hst16⟩

/-- The state `nestedTrace` reaches: eight background scripts that hold no
    permit, the eight commands they await, hidden, running, with all eight
    foreground permits, and a ninth foreground call that is queued. -/
theorem nested_work_holds_the_foreground_pool :
    (run apply init nestedTrace).tasks.map (fun t => (t.pool, t.visible, t.st, t.holds)) =
      List.replicate 8 (Pool.coord, true, St.running, false) ++
      List.replicate 8 (Pool.fg, false, St.running, true) ++
      [(Pool.fg, false, St.queued, false)] ∧
    used .fg (run apply init nestedTrace) = maxRunning ∧
    used .bg (run apply init nestedTrace) = 0 := by
  decide

/-- **`nested_work_of_background_scripts_starves_foreground_calls`.** From the
    state `nestedTrace` reaches, whatever happens next (more calls,
    collections, cancellations, the handoff or the end of any direct call),
    the ninth foreground call never starts, as long as none of the eight
    commands the scripts await ends or has its aborted worker dropped. Their
    scripts are background tasks; the commands still hold foreground permits,
    and no handoff reaches a nested call. A call nested in a script waits for
    ever; a direct call waits its foreground wait out and then leaves for the
    background pool (`handed_off_queued_work_waits_for_a_background_permit`),
    which is why the statement is about a nested one. Issue #129. -/
theorem nested_work_of_background_scripts_starves_foreground_calls (more : List Act)
    (hm : ∀ a ∈ more, freesNested a = false) :
    ∃ t, (run apply (run apply init nestedTrace) more).tasks[16]? = some t ∧
      t.st ≠ .running := by
  have base : Starved (run apply init nestedTrace) := starved_of_check _ (by decide)
  have := invariant_run_of apply Starved (fun a => freesNested a = false) starved_step more _ hm base
  obtain ⟨t, ht, _, _, hst⟩ := this.last
  exact ⟨t, ht, hst⟩

/-! ## Explicit background work -/

/-- The control: the same eight commands started as explicit background work
    (`spawn_with`, the background pool) leave the foreground pool free, and
    the ninth call runs. This is the guarantee the code does give
    (`background_tasks_do_not_starve_foreground_calls`, task.rs:2970-2995). -/
def explicitBackground (i : Nat) : List Act := [.spawn .bg true, .install i, .start i, .promote i]

/-- Proof-side trace: eight `explicitBackground` (`spawn_with`,
    task.rs:763-779), then a foreground call. -/
def controlTrace : List Act :=
  explicitBackground 0 ++ explicitBackground 1 ++ explicitBackground 2 ++ explicitBackground 3 ++
    explicitBackground 4 ++ explicitBackground 5 ++ explicitBackground 6 ++ explicitBackground 7 ++
    [.spawn .fg false, .install 8, .start 8]

theorem explicit_background_leaves_foreground_free :
    ((run apply init controlTrace).tasks[8]?).map (fun t => (t.st, t.holds)) =
      some (St.running, true) ∧
    used .fg (run apply init controlTrace) = 1 := by
  decide

end Bruh.Lifecycle.Tasks
