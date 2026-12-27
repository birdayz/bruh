/-
  Bruh.Lifecycle.TasksResults — what becomes of a task's result.

  For every interleaving of the actions of `Bruh.Lifecycle.Tasks`:

  * a terminal state is final (`terminal_is_final`);
  * a stored result is handed out at most once (`result_delivered_once`);
  * at most one completion notice is accepted per task (`one_notice`);
  * a finished background task whose result nobody collected and whose
    notice was not delivered always has its completion marker on its way,
    also when a marker is drained while the task is observed
    (`notice_is_owed`, `unobserved_notice_is_queued`,
    `observed_marker_is_queued_again`);
  * a background task is always in exactly one accounted condition: open,
    ready, collected or cancelled, and never leaves the table
    (`background_task_accounted`);
  * `TaskStarted` and `TaskSettled` are each produced at most once per task,
    the second never without the first (`journal_facts_once`).
-/
import Bruh.Lifecycle.Tasks

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Proof-side: the result invariant of one task id. -/
structure Res (t : Task) : Prop where
  open_no_result : t.st.isOpen = true → t.result = false ∧ t.delivered = 0
  delivered_le : t.delivered ≤ 1
  result_undelivered : t.result = true → t.delivered = 0
  notices_le : t.notices ≤ 1
  unnotified : t.notified = false → t.notices = 0
  /-- The completion notice of a ready, unnotified background task is on its
      way: a marker is queued, the worker or an observation that ended is
      about to push it, or its last observer will. -/
  notice_owed : t.present = true → t.visible = true → t.result = true →
    t.notified = false →
    (0 < t.markers ∨ t.worker = .epilogue ∨ 0 < t.requeues ∨
      (t.markerOwed = true ∧ 0 < t.observers))
  /-- A background task that ended, was not cancelled and holds no result was
      collected, exactly once. -/
  collected_fate : t.present = true → t.visible = true → t.st.isOpen = false →
    t.st ≠ .cancelled → t.result = false → (t.collected = true ∧ t.delivered = 1)
  journal_open : t.openJ = true → (t.starts = 1 ∧ t.settles = 0)
  journal_closed : t.openJ = false →
    ((t.starts = 0 ∧ t.settles = 0) ∨
     (t.starts = 1 ∧ t.settles = 1 ∧ t.st.isOpen = false ∧
       (t.result = false ∨ t.restored = true)))
  lost_restored : t.lost = true → t.restored = true
  /-- A background task's entry is never removed from the table. -/
  visible_present : t.visible = true → t.present = true
  /-- Only a background task is recorded in the journal. -/
  hidden_unjournaled : t.visible = false → (t.openJ = false ∧ t.starts = 0)

/-! ### Each operation preserves it -/

theorem res_spawned (c : Bool) (pool : Pool) (vis : Bool) : Res (Task.spawned c pool vis) := by
  unfold Task.spawned
  constructor <;> grind [St.isOpen]

theorem res_spawnedNested (c : Bool) (j : Nat) : Res (Task.spawnedNested c j) := by
  unfold Task.spawnedNested Task.spawned
  constructor <;> grind [St.isOpen]

theorem res_reattached (c n : Bool) : Res (Task.reattached c n) := by
  unfold Task.reattached Task.spawned
  constructor <;> grind [St.isOpen]

theorem res_restoredLost (n : Bool) : Res (Task.restoredLost n) := by
  unfold Task.restoredLost
  constructor <;> grind [St.isOpen]

theorem res_install (c : Bool) {t : Task} (r : Res t) : Res (t.install c) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.install
  constructor <;> grind [St.isOpen]

theorem res_start (c free : Bool) {t : Task} (r : Res t) : Res (t.start c free) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.start
  constructor <;> grind [St.isOpen]

theorem res_finish (err : Bool) {t : Task} (r : Res t) : Res (t.finish err) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.finish
  constructor <;> grind [St.isOpen]

theorem res_push {t : Task} (r : Res t) : Res t.push := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.push
  constructor <;> grind [St.isOpen]

theorem res_dropWorker {t : Task} (r : Res t) : Res t.dropWorker := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.dropWorker
  constructor <;> grind [St.isOpen]

theorem res_cancel (awaited : Bool) {t : Task} (r : Res t) : Res (t.cancel awaited) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.cancel Task.settle
  constructor <;> grind [St.isOpen]

theorem res_cancelAttached (awaited : Bool) {t : Task} (r : Res t) : Res (t.cancelAttached awaited) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.cancelAttached Task.cancel Task.settle
  constructor <;> grind [St.isOpen]

theorem res_promote {t : Task} (r : Res t) : Res t.promote := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.promote
  constructor <;> grind [St.isOpen]

theorem res_requeue (signals : Nat → Bool) {t : Task} (r : Res t) : Res (t.requeue signals) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.requeue
  constructor <;> grind [St.isOpen]

theorem res_release (signals : Nat → Bool) {t : Task} (r : Res t) : Res (t.release signals) := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.release
  constructor <;> grind [St.isOpen]

theorem res_collect {t : Task} (r : Res t) : Res t.collect := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.collect Task.settle
  constructor <;> grind [St.isOpen]

theorem res_observe {t : Task} (r : Res t) : Res t.observe := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.observe
  constructor <;> grind [St.isOpen]

theorem res_unobserve {t : Task} (r : Res t) : Res t.unobserve := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.unobserve Task.eligible
  constructor <;> grind [St.isOpen]

theorem res_pushOwed {t : Task} (r : Res t) : Res t.pushOwed := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.pushOwed
  constructor <;> grind [St.isOpen]

theorem res_drain {t : Task} (r : Res t) : Res t.drain := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.drain Task.eligible Task.settle
  constructor <;> grind [St.isOpen]

theorem res_drainObserved {t : Task} (r : Res t) : Res t.drainObserved := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.drainObserved
  constructor <;> grind [St.isOpen]

theorem res_closeOne {t : Task} (r : Res t) : Res t.closeOne := by
  obtain ⟨r1, r2, r3, r4, r5, r6, r7, r8, r9, r10, r11, r12⟩ := r
  unfold Task.closeOne
  constructor <;> grind [St.isOpen]

/-! ### The table -/

/-- Proof-side: `Res` for every task of the table. -/
def ResAll (s : State) : Prop := ∀ t ∈ s.tasks, Res t

theorem resAll_step (s : State) (a : Act) (inv : ResAll s) : ResAll (apply s a) := by
  cases a with
  | spawn pool vis =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · exact h ▸ res_spawned _ pool vis
  | spawnNested j =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · exact h ▸ res_spawnedNested _ _
  | reattach n =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · exact h ▸ res_reattached _ n
  | restoreLost n =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · exact h ▸ res_restoredLost n
  | install i => exact forall_modAt (fun _ r => res_install _ r) inv
  | start i => exact forall_modAt (fun _ r => res_start _ _ r) inv
  | finish i err => exact forall_modAt (fun _ r => res_finish err r) inv
  | push i => exact forall_modAt (fun _ r => res_push r) inv
  | dropWorker i => exact forall_modAt (fun _ r => res_dropWorker r) inv
  | cancel i awaited => exact forall_modAt (fun _ r => res_cancel awaited r) inv
  | cancelAttached i awaited => exact forall_modAt (fun _ r => res_cancelAttached awaited r) inv
  | promote i => exact forall_modAt (fun _ r => res_promote r) inv
  | requeue i => exact forall_modAt (fun _ r => res_requeue _ r) inv
  | release i => exact forall_modAt (fun _ r => res_release _ r) inv
  | collect i => exact forall_modAt (fun _ r => res_collect r) inv
  | observe i => exact forall_modAt (fun _ r => res_observe r) inv
  | unobserve i => exact forall_modAt (fun _ r => res_unobserve r) inv
  | drain i => exact forall_modAt (fun _ r => res_drain r) inv
  | drainObserved i => exact forall_modAt (fun _ r => res_drainObserved r) inv
  | pushOwed i => exact forall_modAt (fun _ r => res_pushOwed r) inv
  | close =>
    intro t h
    simp only [apply, List.mem_map] at h
    obtain ⟨u, hu, rfl⟩ := h
    exact res_closeOne (inv u hu)
  | interruptClose => exact inv

theorem tasks_results (acts : List Act) : ResAll (run apply init acts) :=
  invariant_run apply ResAll resAll_step acts init (by intro t h; simp [init] at h)

/-! ### Named guarantees -/

/-- **`result_delivered_once`.** However many collectors race
    (`wait_result`, `tasks collect`, a script's `tasks.collect`), the stored
    result of a task is handed out at most once. -/
theorem result_delivered_once (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) : t.delivered ≤ 1 :=
  (tasks_results acts t ht).delivered_le

/-- **`one_notice`.** The agent accepts at most one completion notice per
    task. -/
theorem one_notice (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) : t.notices ≤ 1 :=
  (tasks_results acts t ht).notices_le

/-- **`journal_facts_once`.** A task produces at most one `TaskStarted` and at
    most one `TaskSettled`, and never the second without the first. (In which
    *batch* each is journaled is `Bruh.Lifecycle.TaskFacts`.) -/
theorem journal_facts_once (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) :
    t.starts ≤ 1 ∧ t.settles ≤ t.starts := by
  have r := tasks_results acts t ht
  have a := r.journal_open
  have b := r.journal_closed
  cases h : t.openJ <;> simp_all <;> omega

/-- The four conditions a background task can be in, read off `task::State`
    (task.rs:47-55) and `Task::result`/`Task::collected` (task.rs:82-84). -/
inductive Fate where
  /-- Queued or running: owned, cancellable. -/
  | running
  /-- Ended with a result nobody collected yet. -/
  | ready
  /-- Its result was collected (it stays, for a repeated collect). -/
  | collected
  | cancelled
  deriving DecidableEq, Repr

/-- The condition of `t` (task.rs:47-55, 82-84). -/
def Task.fate (t : Task) : Fate :=
  if t.st.isOpen then .running
  else if t.st = .cancelled then .cancelled
  else if t.result then .ready
  else .collected

/-- **`background_task_accounted`.** A background task (one the model holds a
    receipt for) stays in the table, and is running, cancelled, ready with its
    result kept, or collected with its result handed out exactly once. There
    is no fifth condition: no entry that ended without a result that anyone
    received. -/
theorem background_task_accounted (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hv : t.visible = true) :
    t.present = true ∧
    (t.fate = .collected → t.collected = true ∧ t.delivered = 1) ∧
    (t.fate = .ready → t.result = true ∧ t.delivered = 0) ∧
    (t.fate = .running → t.result = false ∧ t.delivered = 0) := by
  have r := tasks_results acts t ht
  have hp := r.visible_present hv
  refine ⟨hp, ?_, ?_, ?_⟩
  · intro hf
    unfold Task.fate at hf
    have := r.collected_fate hp hv
    grind
  · intro hf
    unfold Task.fate at hf
    have := r.result_undelivered
    grind
  · intro hf
    unfold Task.fate at hf
    have := r.open_no_result
    grind

/-! ### The completion notice -/

/-- **`notice_is_owed`.** In every execution, a background task that ended
    with a result nobody collected, and whose completion notice the agent has
    not accepted, has that notice on its way: a `TaskFinished` marker is in
    the inbox, or its worker is about to push one, or an observation that
    ended is about to push one, or a marker was drained while something
    observed the task and something still does. The model is never left
    waiting for a notice that cannot come.

    No scheduling discipline is assumed: a marker may be drained while its
    task is observed (`Act.drainObserved`). `accept_inbox` runs only between
    model steps (agent.rs:1967), after every call of the previous response has
    settled (`run_calls`, agent.rs:2284-2355), and an `Observation` lives only
    inside such a call (crates/core/src/scheduling.rs:101;
    crates/core/src/execution.rs:1560, on a hidden task), so the code does not
    do that today, and the table no longer relies on it. -/
theorem notice_is_owed (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hv : t.visible = true) (hr : t.result = true)
    (hn : t.notified = false) :
    0 < t.markers ∨ t.worker = .epilogue ∨ 0 < t.requeues ∨
      (t.markerOwed = true ∧ 0 < t.observers) :=
  let r := tasks_results acts t ht
  r.notice_owed (r.visible_present hv) hv hr hn

/-- **`unobserved_notice_is_queued`.** Once nothing observes such a task and
    nobody is in the middle of pushing, its marker is in the inbox. -/
theorem unobserved_notice_is_queued (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hv : t.visible = true) (hr : t.result = true)
    (hn : t.notified = false) (ho : t.observers = 0) (hw : t.worker ≠ .epilogue)
    (hq : t.requeues = 0) : 0 < t.markers := by
  have := notice_is_owed acts t ht hv hr hn
  grind

/-- **`last_observer_queues_the_owed_marker`.** The step the guarantee rests
    on (`Observation::drop`, task.rs:567-587): when the last observer of a
    ready, unnotified background task goes and a marker was drained meanwhile,
    it decides to push the marker again, and the debt is cleared. -/
theorem last_observer_queues_the_owed_marker (t : Task) (hp : t.present = true)
    (hv : t.visible = true) (hr : t.result = true) (hn : t.notified = false)
    (ho : t.observers = 1) (hm : t.markerOwed = true) :
    t.unobserve.requeues = t.requeues + 1 ∧ t.unobserve.markerOwed = false ∧
      t.unobserve.pushOwed.markers = t.markers + 1 := by
  unfold Task.pushOwed Task.unobserve Task.eligible
  grind

/-- **`settled_debt_is_not_queued_again`.** An observation that ends when
    the notice is no longer owed (the result was collected, or the notice
    accepted) pushes nothing. -/
theorem settled_debt_is_not_queued_again (t : Task)
    (h : t.result = false ∨ t.notified = true) : t.unobserve.requeues = t.requeues := by
  unfold Task.unobserve Task.eligible
  grind

/-- Proof-side: `owed_only_while_observed` is inductive. -/
theorem owed_observed_step (s : State) (a : Act)
    (inv : ∀ t ∈ s.tasks, t.markerOwed = true → 0 < t.observers) :
    ∀ t ∈ (apply s a).tasks, t.markerOwed = true → 0 < t.observers := by
  have keep : ∀ (f : Task → Task),
      (∀ t, (t.markerOwed = true → 0 < t.observers) →
        ((f t).markerOwed = true → 0 < (f t).observers)) →
      ∀ i, ∀ t ∈ modAt s.tasks i f, t.markerOwed = true → 0 < t.observers :=
    fun f hf i =>
      forall_modAt (P := fun (t : Task) => t.markerOwed = true → 0 < t.observers) hf inv
  cases a with
  | spawn pool vis =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · subst h; unfold Task.spawned; grind
  | spawnNested j =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · subst h; unfold Task.spawnedNested Task.spawned; grind
  | reattach n =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · subst h; unfold Task.reattached Task.spawned; grind
  | restoreLost n =>
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact inv t h
    · subst h; unfold Task.restoredLost; grind
  | install i => exact keep _ (by intro t h; unfold Task.install; grind) i
  | start i => exact keep _ (by intro t h; unfold Task.start; grind) i
  | finish i err => exact keep _ (by intro t h; unfold Task.finish; grind) i
  | push i => exact keep _ (by intro t h; unfold Task.push; grind) i
  | dropWorker i => exact keep _ (by intro t h; unfold Task.dropWorker; grind) i
  | cancel i awaited => exact keep _ (by intro t h; unfold Task.cancel Task.settle; grind) i
  | cancelAttached i awaited =>
    exact keep _ (by intro t h; unfold Task.cancelAttached Task.cancel Task.settle; grind) i
  | promote i => exact keep _ (by intro t h; unfold Task.promote; grind) i
  | requeue i => exact keep _ (by intro t h; unfold Task.requeue; grind) i
  | release i => exact keep _ (by intro t h; unfold Task.release; grind) i
  | collect i => exact keep _ (by intro t h; unfold Task.collect Task.settle; grind) i
  | observe i => exact keep _ (by intro t h; unfold Task.observe; grind) i
  | unobserve i => exact keep _ (by intro t h; unfold Task.unobserve; grind) i
  | drain i => exact keep _ (by intro t h; unfold Task.drain Task.eligible Task.settle; grind) i
  | drainObserved i => exact keep _ (by intro t h; unfold Task.drainObserved; grind) i
  | pushOwed i => exact keep _ (by intro t h; unfold Task.pushOwed; grind) i
  | close =>
    intro t h
    simp only [apply, List.mem_map] at h
    obtain ⟨u, hu, rfl⟩ := h
    have := inv u hu
    unfold Task.closeOne; grind
  | interruptClose => exact inv

/-- **`owed_only_while_observed`.** `marker_owed` is set only while something
    observes the task: the last observer clears it, so a later observation
    never queues a marker for a drain it did not see. -/
theorem owed_only_while_observed (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hm : t.markerOwed = true) : 0 < t.observers :=
  invariant_run apply (fun s => ∀ t ∈ s.tasks, t.markerOwed = true → 0 < t.observers)
    owed_observed_step acts init (by intro t h; simp [init] at h) t ht hm

/-- `a_marker_drained_while_observed_is_queued_again` (task.rs:2935-2948): two
    observers, the marker drained while both observe, the first goes, then the
    second, which pushes the marker again. -/
def owedMarkerTrace : List Act :=
  [.spawn .bg true, .install 0, .start 0, .observe 0, .observe 0, .finish 0 false, .push 0,
   .drainObserved 0, .unobserve 0]

/-- Proof-side: what the checked executions below read off the one task. -/
abbrev noticeView (s : State) : List (Nat × Nat × Bool × Nat × Bool × Nat) :=
  s.tasks.map (fun t => (t.markers, t.requeues, t.markerOwed, t.observers, t.notified, t.notices))

/-- **`observed_marker_is_queued_again`.** The execution of the code's test:
    after the drain and the first observer's drop no marker is queued and
    the debt is recorded; the last observer's drop queues the marker again;
    the agent then accepts the notice, once. Before the fix for #117 this
    execution ended with nothing that would ever tell the model. -/
theorem observed_marker_is_queued_again :
    noticeView (run apply init owedMarkerTrace) = [(0, 0, true, 1, false, 0)] ∧
    noticeView (run apply init (owedMarkerTrace ++ [.unobserve 0])) =
      [(0, 1, false, 0, false, 0)] ∧
    noticeView (run apply init (owedMarkerTrace ++ [.unobserve 0, .pushOwed 0])) =
      [(1, 0, false, 0, false, 0)] ∧
    noticeView (run apply init (owedMarkerTrace ++ [.unobserve 0, .pushOwed 0, .drain 0])) =
      [(0, 0, false, 0, true, 1)] :=
  ⟨by decide, by decide, by decide, by decide⟩

/-- **`collected_owed_marker_is_not_queued_again`.**
    `an_owed_marker_collected_while_observed_is_not_queued_again`
    (task.rs:2953-2963): the result is collected before the observer goes, so
    its drop queues nothing. -/
theorem collected_owed_marker_is_not_queued_again :
    noticeView (run apply init
      [.spawn .bg true, .install 0, .start 0, .observe 0, .finish 0 false, .push 0,
       .drainObserved 0, .collect 0, .unobserve 0]) = [(0, 0, false, 0, false, 0)] := by
  decide

/-! ### Observing is not owning -/

/-- **`dropping_an_observer_cancels_nothing`.** An observation that ends —
    a blocking collect interrupted, a foreground wait whose turn was stopped
    after its work was handed off — leaves the task exactly as it was: same
    state, same worker, same handle, not aborted. "Cancelling an observer of an
    existing task does not cancel that task" (scheduling.md § Terms). -/
theorem dropping_an_observer_cancels_nothing (t : Task) :
    t.unobserve.st = t.st ∧ t.unobserve.worker = t.worker ∧ t.unobserve.handle = t.handle ∧
    t.unobserve.aborted = t.aborted ∧ t.unobserve.result = t.result ∧
    t.unobserve.present = t.present := by
  unfold Task.unobserve
  grind

/-- **`collecting_open_work_changes_nothing`.** A collect that finds the
    task still queued or running (`tasks collect` with `now` or `wait_ms`, a
    bounded wait that ran out) reports its state and changes nothing: it does
    not consume, restart or stop the work. -/
theorem collecting_open_work_changes_nothing (t : Task) (h : t.st.isOpen = true) :
    t.collect = t := by
  unfold Task.collect
  split
  · rfl
  · rfl

/-! ### Terminal states are final -/

theorem getElem?_append_some {α : Type} {l : List α} {j : Nat} {t : α} (x : List α)
    (h : l[j]? = some t) : (l ++ x)[j]? = some t := by
  induction l generalizing j with
  | nil => simp at h
  | cons y ys ih =>
    cases j with
    | zero => simpa using h
    | succ n =>
      simp only [List.cons_append, List.getElem?_cons_succ] at h ⊢
      exact ih h

theorem getElem?_modAt_some {α : Type} (l : List α) (i j : Nat) (f : α → α) (t : α)
    (h : l[j]? = some t) : (modAt l i f)[j]? = some (if i = j then f t else t) := by
  by_cases e : i = j
  · subst e
    simp [getElem?_modAt_eq, h]
  · simp [getElem?_modAt_ne l i j f e, h, e]

/-- **`terminal_is_final`.** Once a task is finished, failed or cancelled, no
    action changes its state: a cancellation that lost to completion, a
    completion that lost to cancellation, a second `cancel`, `close_inner`,
    a late worker. Exactly one outcome per operation. -/
theorem terminal_is_final (s : State) (a : Act) (j : Nat) (t : Task)
    (hj : s.tasks[j]? = some t) (ht : t.st.isOpen = false) :
    ∃ t', (apply s a).tasks[j]? = some t' ∧ t'.st = t.st := by
  have via : ∀ (i : Nat) (f : Task → Task), (f t).st = t.st →
      ∃ t', (modAt s.tasks i f)[j]? = some t' ∧ t'.st = t.st := by
    intro i f hf
    refine ⟨_, getElem?_modAt_some s.tasks i j f t hj, ?_⟩
    split
    · exact hf
    · rfl
  cases a with
  | spawn pool vis => exact ⟨t, getElem?_append_some _ hj, rfl⟩
  | spawnNested j => exact ⟨t, getElem?_append_some _ hj, rfl⟩
  | reattach n => exact ⟨t, getElem?_append_some _ hj, rfl⟩
  | restoreLost n => exact ⟨t, getElem?_append_some _ hj, rfl⟩
  | install i => exact via i _ (by unfold Task.install; grind)
  | start i => exact via i _ (by unfold Task.start; grind [St.isOpen])
  | finish i err => exact via i _ (by unfold Task.finish; grind [St.isOpen])
  | push i => exact via i _ (by unfold Task.push; grind)
  | dropWorker i => exact via i _ (by unfold Task.dropWorker; grind)
  | cancel i awaited => exact via i _ (by unfold Task.cancel Task.settle; grind)
  | cancelAttached i awaited =>
    exact via i _ (by unfold Task.cancelAttached Task.cancel Task.settle; grind)
  | promote i => exact via i _ (by unfold Task.promote; grind)
  | requeue i => exact via i _ (by unfold Task.requeue; grind)
  | release i => exact via i _ (by unfold Task.release; grind)
  | collect i => exact via i _ (by unfold Task.collect Task.settle; grind)
  | observe i => exact via i _ (by unfold Task.observe; grind)
  | unobserve i => exact via i _ (by unfold Task.unobserve; grind)
  | drain i => exact via i _ (by unfold Task.drain Task.eligible Task.settle; grind)
  | drainObserved i => exact via i _ (by unfold Task.drainObserved; grind)
  | pushOwed i => exact via i _ (by unfold Task.pushOwed; grind)
  | close =>
    refine ⟨t.closeOne, by simp [apply, hj], ?_⟩
    unfold Task.closeOne; grind
  | interruptClose => exact ⟨t, hj, rfl⟩

/-- Cancelling an open task adds a post-lock wake exactly when it was awaited.
    The cancellation itself does not enqueue a marker under the table lock. -/
theorem cancellation_wake (t : Task) (awaited : Bool) (hp : t.present = true)
    (ho : t.st.isOpen = true) :
    (t.cancel awaited).markers = t.markers ∧
      (t.cancel awaited).requeues = if awaited then t.requeues + 1 else t.requeues := by
  unfold Task.cancel Task.settle
  grind

/-- The wake for a cancelled wait is stale by design: the marker is pushed, but draining
    it creates no result notice. This is the unobserved, immediate drain. -/
theorem cancellation_marker_is_stale (t : Task) (hp : t.present = true)
    (ho : t.st.isOpen = true) (hr : t.result = false) (hu : t.observers = 0) :
    let pushed := (t.cancel true).pushOwed
    pushed.markers = t.markers + 1 ∧ pushed.drain.markers = t.markers ∧
      pushed.drain.notices = t.notices := by
  simp [Task.cancel, hp, ho, Task.pushOwed, Task.drain, Task.eligible, hu, hr, Task.settle]
  split <;> simp

end Bruh.Lifecycle.Tasks
