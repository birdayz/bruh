/-
  Bruh.Lifecycle.TasksSlots — execution permits: the bound, and who starves.

  * `slots_bounded`: at most `MAX_RUNNING` workers of each pool hold a permit,
    in every reachable state.
  * `handed_off_work_keeps_its_foreground_permit` and `foreground_starvation`:
    the refutation of "background work cannot starve foreground calls"
    (task.rs:28-31). Foreground work that a direct call hands to the
    background after its foreground wait (crates/core/src/scheduling.rs:107-117) keeps its
    *foreground* permit: `promote` only changes visibility (task.rs:1365-1409).
    Eight such never-ending commands exhaust the pool, and then no foreground
    operation of that agent starts again until one of them ends.
-/
import Bruh.Lifecycle.TasksOwn
import Bruh.Lifecycle.TasksResults

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Proof-side: both pools respect `MAX_RUNNING` (task.rs:39). -/
def SlotsOk (s : State) : Prop := ∀ p, used p s ≤ maxRunning

/-- Starting is the only operation that takes a permit; without a free permit
    of the task's own pool it takes none. -/
theorem start_flag (c free : Bool) (p : Pool) (t : Task) (h : free = false ∨ t.pool ≠ p) :
    holdsIn p (t.start c free) = true → holdsIn p t = true := by
  unfold holdsIn Task.start
  grind

theorem slots_step (s : State) (a : Act) (h : SlotsOk s) : SlotsOk (apply s a) := by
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
    one; a coordinator holds none (`coordinator_holds_no_permit`). -/
theorem slots_bounded (acts : List Act) (p : Pool) : used p (run apply init acts) ≤ maxRunning :=
  invariant_run apply SlotsOk slots_step acts init (by intro p; simp [used, init]) p

/-! ## Starvation of the foreground pool -/

/-- A direct foreground call that is still running after its foreground wait:
    admitted hidden in the foreground pool (`spawn_foreground`), started, then
    handed to the background (`promote`, crates/core/src/scheduling.rs:111-117). -/
def handOff (i : Nat) : List Act := [.spawn .fg false, .install i, .start i, .promote i]

/-- Eight such calls (eight servers, watchers or long builds the model
    started with a plain `bash` call), then a ninth foreground call. A trace
    of `handOff` (crates/core/src/scheduling.rs:107-117); the reproduction
    `audit/lifecycle/repro/scheduling_tests_f1.rs` runs it against the code. -/
def starvationTrace : List Act :=
  handOff 0 ++ handOff 1 ++ handOff 2 ++ handOff 3 ++ handOff 4 ++ handOff 5 ++ handOff 6 ++
    handOff 7 ++ [.spawn .fg false, .install 8, .start 8]

/-- **`handed_off_work_keeps_its_foreground_permit`.** After the trace, the
    eight commands are background tasks (visible, running) and each still
    holds a *foreground* permit; the ninth call is queued and holds nothing. -/
theorem handed_off_work_keeps_its_foreground_permit :
    (run apply init starvationTrace).tasks.map (fun t => (t.st, t.visible, t.holds, t.pool)) =
      List.replicate 8 (St.running, true, true, Pool.fg) ++ [(St.queued, false, false, Pool.fg)] ∧
    used .fg (run apply init starvationTrace) = maxRunning := by
  decide

/-- The only ways a permit comes back: the command ends (`finish`, then
    `push`), or its aborted worker is dropped (`cancel` then `dropWorker`).
    The permit lives in the worker's frame (`_slot`, task.rs:1061-1064). -/
def releasesFirst8 : Act → Bool
  | .finish i _ => decide (i < 8)
  | .dropWorker i => decide (i < 8)
  | .push i => decide (i < 8)
  | _ => false

/-- Proof-side: tasks 0..7 hold foreground permits; task 8 is a foreground
    task that is not running. -/
structure Starved (s : State) : Prop where
  services : ∀ i, i < 8 → ∃ t, s.tasks[i]? = some t ∧ t.holds = true ∧ t.pool = .fg
  ninth : ∃ t, s.tasks[8]? = some t ∧ t.pool = .fg ∧ t.st ≠ .running

/-- Proof-side: `Starved`, decidable. -/
def starvedB (s : State) : Bool :=
  (List.range 8).all (fun i =>
    match s.tasks[i]? with
    | some t => t.holds && t.pool == .fg
    | none => false) &&
  (match s.tasks[8]? with
   | some t => t.pool == .fg && t.st != .running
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

theorem starved_no_permit (s : State) (h : Starved s) : hasPermit s 8 = false := by
  obtain ⟨hs, t8, h8, hp8, _⟩ := h
  have full : 8 ≤ s.tasks.countP (holdsIn .fg) :=
    le_countP_of_prefix (holdsIn .fg) 8 s.tasks (by
      intro i hi
      obtain ⟨t, ht, hh, hp⟩ := hs i hi
      exact ⟨t, ht, by simp [holdsIn, hh, hp]⟩)
  have hpool : poolOf s 8 = .fg := by simp [poolOf, h8, hp8]
  simp only [hasPermit, hpool, used, maxRunning, decide_eq_false_iff_not]
  omega

theorem starved_step (s : State) (a : Act) (ha : releasesFirst8 a = false) (h : Starved s) :
    Starved (apply s a) := by
  have noPermit := starved_no_permit s h
  obtain ⟨hs, t8, h8, hp8, hst8⟩ := h
  -- an operation `f` on index `j` that keeps a held foreground permit when
  -- `j < 8`, and keeps task 8 a non-running foreground task when `j = 8`
  have via : ∀ (j : Nat) (f : Task → Task),
      (j < 8 → ∀ t, t.holds = true → t.pool = .fg → (f t).holds = true ∧ (f t).pool = .fg) →
      (j = 8 → (f t8).pool = .fg ∧ (f t8).st ≠ .running) →
      Starved { s with tasks := modAt s.tasks j f } := by
    intro j f hk hn
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp⟩ := hs i hi
      refine ⟨_, getElem?_modAt_some s.tasks j i f t ht, ?_⟩
      split
      · rename_i e
        exact hk (by omega) t hh hp
      · exact ⟨hh, hp⟩
    · refine ⟨_, getElem?_modAt_some s.tasks j 8 f t8 h8, ?_⟩
      split
      · rename_i e
        exact hn e
      · exact ⟨hp8, hst8⟩
  have app : ∀ (x : Task), Starved { s with tasks := s.tasks ++ [x] } := by
    intro x
    constructor
    · intro i hi
      obtain ⟨t, ht, hh, hp⟩ := hs i hi
      exact ⟨t, getElem?_append_some _ ht, hh, hp⟩
    · exact ⟨t8, getElem?_append_some _ h8, hp8, hst8⟩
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
    show (Task.start s.closed (hasPermit s 8) t8).pool = .fg ∧ _
    rw [noPermit]
    unfold Task.start
    grind
  | finish i err =>
    have hi : ¬ i < 8 := by simpa [releasesFirst8] using ha
    exact via i _ (fun h => absurd h hi) (by intro _; unfold Task.finish; grind)
  | push i =>
    have hi : ¬ i < 8 := by simpa [releasesFirst8] using ha
    exact via i _ (fun h => absurd h hi) (by intro _; unfold Task.push; grind)
  | dropWorker i =>
    have hi : ¬ i < 8 := by simpa [releasesFirst8] using ha
    exact via i _ (fun h => absurd h hi) (by intro _; unfold Task.dropWorker; grind)
  | cancel i =>
    exact via i _ (by intro _ t; unfold Task.cancel Task.settle; grind)
      (by intro _; unfold Task.cancel Task.settle; grind)
  | cancelAttached i =>
    exact via i _ (by intro _ t; unfold Task.cancelAttached Task.cancel Task.settle; grind)
      (by intro _; unfold Task.cancelAttached Task.cancel Task.settle; grind)
  | promote i =>
    exact via i _ (by intro _ t; unfold Task.promote; grind) (by intro _; unfold Task.promote; grind)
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
      obtain ⟨t, ht, hh, hp⟩ := hs i hi
      refine ⟨t.closeOne, by simp [apply, ht], ?_⟩
      unfold Task.closeOne; grind
    · refine ⟨t8.closeOne, by simp [apply, h8], ?_⟩
      unfold Task.closeOne; grind
  | interruptClose => exact ⟨hs, t8, h8, hp8, hst8⟩

/-- **`foreground_starvation`.** From the state `starvationTrace` reaches,
    whatever happens next — more calls, collections, cancellations of other
    tasks, even cancelling one of the eight without its worker being dropped
    yet — the ninth foreground operation never starts, as long as none of the
    eight handed-off commands ends or has its aborted worker dropped. A direct
    call returns a `queued` receipt after its foreground wait; a call nested
    in a script, which never yields (crates/core/src/execution.rs:1491-1499), waits for ever. -/
theorem foreground_starvation (more : List Act) (hm : ∀ a ∈ more, releasesFirst8 a = false) :
    ∃ t, (run apply (run apply init starvationTrace) more).tasks[8]? = some t ∧
      t.st ≠ .running := by
  have base : Starved (run apply init starvationTrace) := starved_of_check _ (by decide)
  have := invariant_run_of apply Starved (fun a => releasesFirst8 a = false) starved_step more _ hm base
  obtain ⟨t, ht, _, hst⟩ := this.ninth
  exact ⟨t, ht, hst⟩

/-- The control: the same eight commands started as explicit background work
    (`spawn_with`, the background pool) leave the foreground pool free, and
    the ninth call runs. This is the guarantee the code does give
    (`background_tasks_do_not_starve_foreground_calls`, task.rs:2825-2850). -/
def explicitBackground (i : Nat) : List Act := [.spawn .bg true, .install i, .start i, .promote i]

/-- Proof-side trace: eight `explicitBackground` (`spawn_with`,
    task.rs:744-760), then a foreground call. -/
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
