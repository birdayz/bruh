/-
  Bruh.Lifecycle.TasksOwn — who owns a running operation.

  The ownership invariant of the operation table (`Tasks`), proved for every
  interleaving of every action of `Bruh.Lifecycle.Tasks`:

  * every open task of a table that is not closed has a live worker that
    nobody aborted and a cancellation handle (installed, or about to be);
  * every worker that is running a tool's future belongs to an entry that
    says `running`, or has already been aborted (or will be, at the handle's
    installation): there is no orphan future;
  * once `close_inner` ran, nothing is open and nothing can become open.
-/
import Bruh.Lifecycle.Tasks

namespace Bruh.Lifecycle.Tasks

open Bruh.Lifecycle

/-- Proof-side: the ownership invariant of one task id. `closed`/`hard` are
    the table's flags. -/
structure Own (closed hard : Bool) (t : Task) : Prop where
  /-- An open task of an open table is supervised: live worker, not aborted,
      and a handle that can cancel it. -/
  open_owned : t.present = true → t.st.isOpen = true → closed = false →
    (t.worker = .waiting ∨ t.worker = .body) ∧ t.aborted = false ∧
      (t.handle = true ∨ t.installing = true)
  /-- Whatever the table's state, a live worker of an open task can be
      reached: by its handle, by the pending installation, or it is aborted. -/
  open_handle : t.present = true → t.st.isOpen = true →
    (t.worker = .waiting ∨ t.worker = .body) →
    (t.handle = true ∨ t.installing = true ∨ t.aborted = true)
  /-- No orphan future: a worker in its tool's body is `running` in the table,
      or cancellation has reached it. -/
  body : t.worker = .body →
    (t.present = true ∧ t.st = .running) ∨ t.aborted = true ∨ t.installing = true
  /-- A worker waiting for a permit is `queued` in the table, or cancellation
      has reached it. -/
  waiting : t.worker = .waiting →
    (t.present = true ∧ t.st = .queued) ∨ t.aborted = true ∨ t.installing = true
  waiting_st : t.worker = .waiting → t.st ≠ .running
  body_st : t.worker = .body → t.st ≠ .queued
  /-- After `close_inner` nothing is open. -/
  hard_done : hard = true → t.present = true → t.st.isOpen = false
  /-- After `close_inner` no handle is left: every worker was aborted. -/
  hard_handle : hard = true → t.handle = false
  /-- Only a worker that is running its tool's future holds a permit. -/
  holds_worker : t.holds = true → t.worker = .body
  /-- A coordinator never holds an execution permit (task.rs:1135-1155). -/
  coord_free : t.pool = .coord → t.holds = false
  /-- A handle is only kept for an open entry. -/
  handle_open : t.handle = true → t.present = true ∧ t.st.isOpen = true

/-! ### Each operation preserves it -/

theorem own_spawned {c h : Bool} (hc : h = true → c = true) (pool : Pool) (vis : Bool) :
    Own c h (Task.spawned c pool vis) := by
  unfold Task.spawned
  constructor <;> grind [St.isOpen]

theorem own_spawnedNested (j : Nat) {c h : Bool} (hc : h = true → c = true) :
    Own c h (Task.spawnedNested c j) := by
  unfold Task.spawnedNested Task.spawned
  constructor <;> grind [St.isOpen]

theorem own_reattached {c h : Bool} (hc : h = true → c = true) (n : Bool) :
    Own c h (Task.reattached c n) := by
  unfold Task.reattached Task.spawned
  constructor <;> grind [St.isOpen]

theorem own_restoredLost {c h : Bool} (n : Bool) : Own c h (Task.restoredLost n) := by
  unfold Task.restoredLost
  constructor <;> grind [St.isOpen]

theorem own_install {c h : Bool} {t : Task} (o : Own c h t) : Own c h (t.install c) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.install
  constructor <;> grind [St.isOpen]

theorem own_start {c h : Bool} (hc : h = true → c = true) (free : Bool) {t : Task}
    (o : Own c h t) : Own c h (t.start c free) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.start
  constructor <;> grind [St.isOpen]

theorem own_finish {c h : Bool} (err : Bool) {t : Task} (o : Own c h t) :
    Own c h (t.finish err) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.finish
  constructor <;> grind [St.isOpen]

theorem own_push {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.push := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.push
  constructor <;> grind [St.isOpen]

theorem own_dropWorker {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.dropWorker := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.dropWorker
  constructor <;> grind [St.isOpen]

theorem own_cancel (awaited : Bool) {c h : Bool} {t : Task} (o : Own c h t) : Own c h (t.cancel awaited) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.cancel Task.settle
  constructor <;> grind [St.isOpen]

theorem own_cancelAttached (awaited : Bool) {c h : Bool} {t : Task} (o : Own c h t) :
    Own c h (t.cancelAttached awaited) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.cancelAttached Task.cancel Task.settle
  constructor <;> grind [St.isOpen]

theorem own_promote {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.promote := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.promote
  constructor <;> grind [St.isOpen]

theorem own_requeue (signals : Nat → Bool) {c h : Bool} {t : Task} (o : Own c h t) : Own c h (t.requeue signals) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.requeue
  constructor <;> grind [St.isOpen]

theorem own_release (signals : Nat → Bool) {c h : Bool} {t : Task} (o : Own c h t) : Own c h (t.release signals) := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.release
  constructor <;> grind [St.isOpen]

theorem own_collect {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.collect := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.collect Task.settle
  constructor <;> grind [St.isOpen]

theorem own_observe {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.observe := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.observe
  constructor <;> grind [St.isOpen]

theorem own_unobserve {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.unobserve := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.unobserve
  constructor <;> grind [St.isOpen]

theorem own_drain {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.drain := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.drain Task.eligible Task.settle
  constructor <;> grind [St.isOpen]

theorem own_drainObserved {c h : Bool} {t : Task} (o : Own c h t) :
    Own c h t.drainObserved := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.drainObserved
  constructor <;> grind [St.isOpen]

theorem own_pushOwed {c h : Bool} {t : Task} (o : Own c h t) : Own c h t.pushOwed := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.pushOwed
  constructor <;> grind [St.isOpen]

/-- `close_inner`: the table becomes closed and hard-closed. -/
theorem own_closeOne {c h : Bool} {t : Task} (o : Own c h t) : Own true true t.closeOne := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  unfold Task.closeOne
  constructor <;> grind [St.isOpen]

/-- `interrupt_and_shutdown`'s first step: `closed = true`, nothing cancelled. -/
theorem own_interruptClose {c h : Bool} {t : Task} (o : Own c h t) : Own true h t := by
  obtain ⟨o1, o2, o3, o4, o5, o6, o7, o8, o9, o10, o11⟩ := o
  constructor <;> grind [St.isOpen]

/-! ### The table -/

/-- Proof-side: the ownership invariant of the whole table. -/
def OwnAll (s : State) : Prop :=
  (s.hard = true → s.closed = true) ∧ ∀ t ∈ s.tasks, Own s.closed s.hard t

theorem ownAll_init : OwnAll init := by
  refine ⟨by simp [init], ?_⟩
  intro t ht
  simp [init] at ht

theorem ownAll_step (s : State) (a : Act) (inv : OwnAll s) : OwnAll (apply s a) := by
  obtain ⟨hc, ht⟩ := inv
  cases a with
  | spawn pool vis =>
    refine ⟨hc, ?_⟩
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact ht t h
    · exact h ▸ own_spawned hc pool vis
  | spawnNested j =>
    refine ⟨hc, ?_⟩
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact ht t h
    · exact h ▸ own_spawnedNested _ hc
  | reattach n =>
    refine ⟨hc, ?_⟩
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact ht t h
    · exact h ▸ own_reattached hc n
  | restoreLost n =>
    refine ⟨hc, ?_⟩
    intro t h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact ht t h
    · exact h ▸ own_restoredLost n
  | install i => exact ⟨hc, forall_modAt (fun _ o => own_install o) ht⟩
  | start i => exact ⟨hc, forall_modAt (fun _ o => own_start hc _ o) ht⟩
  | finish i err => exact ⟨hc, forall_modAt (fun _ o => own_finish err o) ht⟩
  | push i => exact ⟨hc, forall_modAt (fun _ o => own_push o) ht⟩
  | dropWorker i => exact ⟨hc, forall_modAt (fun _ o => own_dropWorker o) ht⟩
  | cancel i awaited => exact ⟨hc, forall_modAt (fun _ o => own_cancel awaited o) ht⟩
  | cancelAttached i awaited => exact ⟨hc, forall_modAt (fun _ o => own_cancelAttached awaited o) ht⟩
  | promote i => exact ⟨hc, forall_modAt (fun _ o => own_promote o) ht⟩
  | requeue i => exact ⟨hc, forall_modAt (fun _ o => own_requeue _ o) ht⟩
  | release i => exact ⟨hc, forall_modAt (fun _ o => own_release _ o) ht⟩
  | collect i => exact ⟨hc, forall_modAt (fun _ o => own_collect o) ht⟩
  | observe i => exact ⟨hc, forall_modAt (fun _ o => own_observe o) ht⟩
  | unobserve i => exact ⟨hc, forall_modAt (fun _ o => own_unobserve o) ht⟩
  | drain i => exact ⟨hc, forall_modAt (fun _ o => own_drain o) ht⟩
  | drainObserved i => exact ⟨hc, forall_modAt (fun _ o => own_drainObserved o) ht⟩
  | pushOwed i => exact ⟨hc, forall_modAt (fun _ o => own_pushOwed o) ht⟩
  | close =>
    refine ⟨fun _ => rfl, ?_⟩
    intro t h
    simp only [apply, List.mem_map] at h
    obtain ⟨u, hu, rfl⟩ := h
    exact own_closeOne (ht u hu)
  | interruptClose =>
    refine ⟨fun _ => rfl, ?_⟩
    intro t h
    exact own_interruptClose (ht t h)

/-- **`tasks_owned`.** The ownership invariant holds in every reachable state
    of the operation table. -/
theorem tasks_owned (acts : List Act) : OwnAll (run apply init acts) :=
  invariant_run apply OwnAll ownAll_step acts init ownAll_init

/-! ### What it says, in the terms of the specification -/

/-- **`open_task_is_supervised`.** While the table is open, an open task has a
    live worker that was not aborted and a handle that cancels it (installed,
    or about to be by the `spawn_owned` call still in progress). -/
theorem open_task_is_supervised (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hp : t.present = true)
    (ho : t.st.isOpen = true) (hc : (run apply init acts).closed = false) :
    (t.worker = .waiting ∨ t.worker = .body) ∧ t.aborted = false ∧
      (t.handle = true ∨ t.installing = true) :=
  ((tasks_owned acts).2 t ht).open_owned hp ho hc

/-- **`no_orphan_future`.** A worker running a tool's future either has an
    entry in state `running`, or `JoinHandle::abort` was called on it, or the
    `spawn_owned` that started it has yet to run its second critical section,
    which aborts it unless the entry is still open. -/
theorem no_orphan_future (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hb : t.worker = .body) :
    (t.present = true ∧ t.st = .running) ∨ t.aborted = true ∨ t.installing = true :=
  ((tasks_owned acts).2 t ht).body hb

/-- **`close_cancels_everything`.** After `close_inner` (`cancel_all`,
    `Activity::close`, `Agent::drop`, `Tasks::shutdown`) no entry is open, in
    this state and in every later one. -/
theorem close_cancels_everything (acts : List Act) (t : Task)
    (hh : (run apply init acts).hard = true)
    (ht : t ∈ (run apply init acts).tasks) (hp : t.present = true) :
    t.st.isOpen = false :=
  ((tasks_owned acts).2 t ht).hard_done hh hp

/-- **`coordinator_holds_no_permit`.** A coordinator (a `script` execution)
    never holds an execution permit, so its nested calls cannot wait for a
    permit their own coordinator holds. -/
theorem coordinator_holds_no_permit (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hp : t.pool = .coord) : t.holds = false :=
  ((tasks_owned acts).2 t ht).coord_free hp

/-- **`permit_holder_is_running`.** A permit is held only by a worker that is
    running its tool's future: none is held while the work waits to start, and
    none after its future completed. -/
theorem permit_holder_is_running (acts : List Act) (t : Task)
    (ht : t ∈ (run apply init acts).tasks) (hh : t.holds = true) : t.worker = .body :=
  ((tasks_owned acts).2 t ht).holds_worker hh

/-- `hard` and `closed` are never reset. -/
theorem closed_stable (s : State) (a : Act) (h : s.closed = true) : (apply s a).closed = true := by
  cases a <;> simp [apply, h]

theorem hard_stable (s : State) (a : Act) (h : s.hard = true) : (apply s a).hard = true := by
  cases a <;> simp [apply, h]

/-- **`wait_resolves_after_close`.** After `close_inner`, `result_or_state`
    (task.rs:1553-1584) no longer answers "pending" for any id: every
    `wait_result` (a foreground call's wait, a blocking `tasks collect`) is
    enabled to return, now and after any further actions. -/
theorem wait_resolves_after_close (acts more : List Act)
    (hh : (run apply init acts).hard = true) (t : Task)
    (ht : t ∈ (run apply (run apply init acts) more).tasks) :
    t.present = false ∨ t.st.isOpen = false := by
  have hard' : (run apply (run apply init acts) more).hard = true := by
    have := invariant_run apply (fun s => s.hard = true) hard_stable more _ hh
    exact this
  rw [← run_append] at ht hard'
  by_cases hp : t.present = true
  · exact Or.inr (close_cancels_everything (acts ++ more) t hard' ht hp)
  · exact Or.inl (by simpa using hp)

end Bruh.Lifecycle.Tasks
