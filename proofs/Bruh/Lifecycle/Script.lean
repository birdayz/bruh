/-
  Bruh.Lifecycle.Script — nested admission: bounds, and why it cannot deadlock.

  Three bounded resources stand between a script and its nested calls:

  * the script's own host-call window: at most `max_pending_calls` (16) calls
    in flight, the rest queued in submission order (`Submitter`,
    crates/script/src/lib.rs:1717-1798);
  * the interpreter admissions: at most four interpreters execute at once,
    process-wide (crates/script/src/lib.rs:642-648, `Admission` lib.rs:1027-1074);
  * the execution permits of the agent's operation table
    (`Bruh.Lifecycle.Tasks.slots_bounded`).

  Proved:
  * `in_flight_bounded`, `queue_only_when_full`, `pending_accounted` — the
    host-call window never exceeds its bound and loses no call;
  * `interpreters_bounded`, `waiting_script_holds_no_admission` — at most four
    admissions are held, none by a script that only waits for host calls or
    answers;
  * `no_resource_deadlock` — the wait-for relation among holders of permits
    and admissions is ranked, so it has no cycle: whoever holds a permit or an
    admission waits only for the outside world.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Script

open Bruh.Lifecycle

/-! ## The host-call window of one script -/

namespace Submitter

/-- `Submitter` (crates/script/src/lib.rs:1717-1731). -/
structure S where
  /-- `max_pending` (`Limits::max_pending_calls`, lib.rs:47, default 16). -/
  maxPending : Nat
  /-- `max_calls` (lib.rs:46). -/
  maxCalls : Nat
  /-- `count`: calls admitted so far. -/
  count : Nat := 0
  /-- `pending`: admitted calls whose result the guest has not received. -/
  pending : Nat := 0
  /-- `in_flight`: requests the host is running. -/
  inFlight : Nat := 0
  /-- `queued.len()`: admitted, not sent yet. -/
  queued : Nat := 0
  /-- Results received from the host and not yet delivered to the guest
      (the response channel and the stash, lib.rs:541-579). -/
  stashed : Nat := 0
  deriving DecidableEq, Repr

/-- What happens to the window (`Submitter`, crates/script/src/lib.rs:1717-1798). -/
inductive Act where
  /-- `Submitter::submit` (lib.rs:1733-1780). -/
  | submit
  /-- A result arrived: `Submitter::received` (lib.rs:1784-1797). -/
  | received
  /-- The result is delivered to the guest (lib.rs:1537-1576). -/
  | delivered
  deriving DecidableEq, Repr

/-- `received`'s loop (crates/script/src/lib.rs:1784-1797): send queued
    requests while there is room. -/
def refill (maxPending : Nat) : Nat → Nat → Nat → Nat × Nat
  | 0, inFlight, queued => (inFlight, queued)
  | fuel + 1, inFlight, queued =>
    if inFlight < maxPending ∧ 0 < queued then refill maxPending fuel (inFlight + 1) (queued - 1)
    else (inFlight, queued)

/-- The window's step function: `submit` (crates/script/src/lib.rs:1733-1780),
    `received` (lib.rs:1784-1797), delivery to the guest (lib.rs:1537-1576). -/
def apply (s : S) : Act → S
  | .submit =>
    if s.count ≥ s.maxCalls then s
    else if s.inFlight < s.maxPending then
      { s with inFlight := s.inFlight + 1, count := s.count + 1, pending := s.pending + 1 }
    else { s with queued := s.queued + 1, count := s.count + 1, pending := s.pending + 1 }
  | .received =>
    if s.inFlight = 0 then s
    else
      let r := refill s.maxPending s.queued (s.inFlight - 1) s.queued
      { s with inFlight := r.1, queued := r.2, stashed := s.stashed + 1 }
  | .delivered =>
    if s.stashed = 0 then s else { s with stashed := s.stashed - 1, pending := s.pending - 1 }

theorem refill_spec (m : Nat) : ∀ (fuel i q : Nat), i ≤ m → q ≤ fuel →
    (refill m fuel i q).1 ≤ m ∧ (refill m fuel i q).1 + (refill m fuel i q).2 = i + q ∧
    ((refill m fuel i q).2 > 0 → (refill m fuel i q).1 = m) := by
  intro fuel
  induction fuel with
  | zero =>
    intro i q hi hq
    have : q = 0 := by omega
    subst this
    simp [refill, hi]
  | succ fuel ih =>
    intro i q hi hq
    unfold refill
    split
    · rename_i h
      have := ih (i + 1) (q - 1) (by omega) (by omega)
      refine ⟨this.1, ?_, this.2.2⟩
      have := this.2.1
      omega
    · rename_i h
      refine ⟨hi, rfl, ?_⟩
      intro hq0
      simp only at hq0 ⊢
      omega

/-- Proof-side: the window's invariant. -/
structure Inv (s : S) : Prop where
  bounded : s.inFlight ≤ s.maxPending
  full : s.queued > 0 → s.inFlight = s.maxPending
  accounted : s.pending = s.inFlight + s.queued + s.stashed
  calls : s.count ≤ s.maxCalls ∨ s.count = 0

theorem inv_step (s : S) (a : Act) (h : Inv s) : Inv (apply s a) := by
  obtain ⟨h1, h2, h3, h4⟩ := h
  cases a with
  | submit =>
    simp only [apply]
    split
    · exact ⟨h1, h2, h3, h4⟩
    · split
      · refine ⟨by simp only; omega, ?_, by simp only; omega, by simp only; omega⟩
        intro hq
        have := h2 hq
        simp only at hq ⊢
        omega
      · refine ⟨h1, ?_, by simp only; omega, by simp only; omega⟩
        intro _
        simp only
        omega
  | received =>
    simp only [apply]
    split
    · exact ⟨h1, h2, h3, h4⟩
    · have := refill_spec s.maxPending s.queued (s.inFlight - 1) s.queued (by omega)
        (Nat.le_refl _)
      refine ⟨this.1, this.2.2, ?_, h4⟩
      have := this.2.1
      simp only
      omega
  | delivered =>
    simp only [apply]
    split
    · exact ⟨h1, h2, h3, h4⟩
    · refine ⟨h1, h2, ?_, h4⟩
      simp only
      omega

theorem inv_run (m c : Nat) (acts : List Act) :
    Inv (run apply { maxPending := m, maxCalls := c } acts) :=
  invariant_run apply Inv inv_step acts _ ⟨by simp, by simp, by simp, by simp⟩

/-- **`in_flight_bounded`.** However many calls a script starts (a
    `Promise.all` over a list), the host runs at most `max_pending_calls` of
    them at once. -/
theorem in_flight_bounded (m c : Nat) (acts : List Act) :
    (run apply { maxPending := m, maxCalls := c } acts).inFlight ≤
      (run apply { maxPending := m, maxCalls := c } acts).maxPending :=
  (inv_run m c acts).bounded

/-- **`queue_only_when_full`.** A call waits in the queue only while the
    window is full: every result received sends the next queued call. -/
theorem queue_only_when_full (m c : Nat) (acts : List Act)
    (h : (run apply { maxPending := m, maxCalls := c } acts).queued > 0) :
    (run apply { maxPending := m, maxCalls := c } acts).inFlight =
      (run apply { maxPending := m, maxCalls := c } acts).maxPending :=
  (inv_run m c acts).full h

/-- **`pending_accounted`.** Every admitted call whose result the guest has
    not received is in flight, queued, or received and waiting for delivery:
    none is lost. -/
theorem pending_accounted (m c : Nat) (acts : List Act) :
    let s := run apply { maxPending := m, maxCalls := c } acts
    s.pending = s.inFlight + s.queued + s.stashed :=
  (inv_run m c acts).accounted

end Submitter

/-! ## Interpreter admissions -/

namespace Admission

/-- Where a script's interpreter is with respect to its admission
    (`Admission`, crates/script/src/lib.rs:1027-1074). -/
inductive Phase where
  /-- Waiting for its first admission (`acquire_owned().await`, lib.rs:643-648). -/
  | queued
  /-- Running guest code or delivering results: holds an admission. -/
  | running
  /-- Only waiting for host calls or answers: gave its admission up
      (`Admission::release`, lib.rs:1514). -/
  | idle
  /-- Has work again, waiting to take an admission (`reacquire`, lib.rs:1039-1073). -/
  | reacquiring
  /-- Blocked in `execSync`/`execFileSync` (`wait_sync`, lib.rs:1904-1943):
      keeps its admission, as scripting.md says. -/
  | syncWait
  | done
  deriving DecidableEq, Repr

/-- The phases in which an interpreter holds an admission (`Admission`,
    crates/script/src/lib.rs:1027-1035). -/
def Phase.holds : Phase → Bool
  | .running | .syncWait => true
  | _ => false

/-- The process-wide admissions (lib.rs:644). -/
def admissions : Nat := 4

/-- Admissions held (the semaphore of crates/script/src/lib.rs:642-648). -/
def used (s : List Phase) : Nat := s.countP Phase.holds

/-- The steps of an interpreter: the first admission
    (crates/script/src/lib.rs:643-648), the yield (lib.rs:1514), `reacquire`
    (lib.rs:1039-1073), `wait_sync` (lib.rs:1904-1943). -/
inductive Act where
  | start
  | admit (i : Nat)
  | yield_ (i : Nat)
  | wake (i : Nat)
  | reacquire (i : Nat)
  | execSync (i : Nat)
  | syncDone (i : Nat)
  /-- The script returns, fails, hits its wall deadline or is cancelled: every
      wait above checks cancellation and the deadline (lib.rs:1063-1068,
      1368-1373, 1906-1911). -/
  | finish (i : Nat)
  deriving DecidableEq, Repr

/-- The admissions' step function: the first admission
    (crates/script/src/lib.rs:643-648), `Admission::release` once the script
    only waits (lib.rs:1033-1035, called at lib.rs:1514), `reacquire`
    (lib.rs:1039-1073), `wait_sync` (lib.rs:1904-1943). -/
def apply (s : List Phase) : Act → List Phase
  | .start => s ++ [.queued]
  | .admit i =>
    if used s < admissions then modAt s i (fun p => if p = .queued then .running else p) else s
  | .yield_ i => modAt s i (fun p => if p = .running then .idle else p)
  | .wake i => modAt s i (fun p => if p = .idle then .reacquiring else p)
  | .reacquire i =>
    if used s < admissions then modAt s i (fun p => if p = .reacquiring then .running else p)
    else s
  | .execSync i => modAt s i (fun p => if p = .running then .syncWait else p)
  | .syncDone i => modAt s i (fun p => if p = .syncWait then .running else p)
  | .finish i => modAt s i (fun _ => .done)

theorem used_step (s : List Phase) (a : Act) (h : used s ≤ admissions) :
    used (apply s a) ≤ admissions := by
  have mono : ∀ (i : Nat) (f : Phase → Phase), (∀ p, (f p).holds = true → p.holds = true) →
      used (modAt s i f) ≤ admissions :=
    fun i f hf => Nat.le_trans (countP_modAt_mono _ _ _ _ (fun u _ => hf u)) h
  cases a with
  | start =>
    simp only [apply, used, List.countP_append, List.countP_cons, List.countP_nil]
    simpa [Phase.holds, used] using h
  | admit i =>
    simp only [apply]
    split
    · rename_i hroom
      have := countP_modAt_le Phase.holds s i (fun p => if p = .queued then .running else p)
      unfold used at hroom ⊢
      omega
    · exact h
  | yield_ i => exact mono i _ (by intro p; split <;> simp_all [Phase.holds])
  | wake i => exact mono i _ (by intro p; split <;> simp_all [Phase.holds])
  | reacquire i =>
    simp only [apply]
    split
    · rename_i hroom
      have := countP_modAt_le Phase.holds s i (fun p => if p = .reacquiring then .running else p)
      unfold used at hroom ⊢
      omega
    · exact h
  | execSync i => exact mono i _ (by intro p; split <;> simp_all [Phase.holds])
  | syncDone i => exact mono i _ (by intro p; split <;> simp_all [Phase.holds])
  | finish i => exact mono i _ (by intro p; simp [Phase.holds])

/-- **`interpreters_bounded`.** At most four interpreters hold an admission,
    in every reachable state. -/
theorem interpreters_bounded (acts : List Act) : used (run apply [] acts) ≤ admissions :=
  invariant_run apply (fun s => used s ≤ admissions) used_step acts [] (by simp [used])

/-- **`waiting_script_holds_no_admission`.** A script that only waits — for
    its first admission, for host calls or agents' answers, or to take an
    admission again — holds none, so a long wait keeps no other script from
    running. Only a synchronous `execSync` waits while holding one. -/
theorem waiting_script_holds_no_admission (p : Phase)
    (h : p = .queued ∨ p = .idle ∨ p = .reacquiring ∨ p = .done) : p.holds = false := by
  rcases h with h | h | h | h <;> subst h <;> rfl

end Admission

/-! ## No deadlock among permits and admissions -/

/-- Proof-side: reachability along a relation, one step or more. -/
inductive Reach {α : Type} (r : α → α → Prop) : α → α → Prop where
  | single {a b : α} : r a b → Reach r a b
  | step {a b c : α} : r a b → Reach r b c → Reach r a c

/-- A relation that strictly lowers a rank has no cycle. -/
theorem ranked_acyclic {α : Type} (r : α → α → Prop) (rank : α → Nat)
    (h : ∀ a b, r a b → rank b < rank a) : ∀ a b, Reach r a b → rank b < rank a := by
  intro a b hr
  induction hr with
  | single hab => exact h _ _ hab
  | step hab _ ih => exact Nat.lt_trans ih (h _ _ hab)

/-- The parties that hold, or wait for, an execution permit or an interpreter
    admission. A coordinator awaiting its nested calls and a turn awaiting its
    batch hold neither (`Tasks.coordinator_holds_no_permit`,
    `Admission.waiting_script_holds_no_admission`), and neither does work that
    was handed off while it runs, once its worker has given its permit back
    (`Tasks.handed_off_work_gives_its_foreground_permit_back`), so nothing can
    wait for them through a resource. The permits are task.rs:1279-1306, 1331-1354, the
    admissions crates/script/src/lib.rs:642-648. -/
inductive Party where
  /-- The outside world: a process exits, a provider, an MCP server or a
      computer answers, the kernel, a timer. Waits for nothing in bruh. -/
  | external
  /-- A leaf operation running with a permit (task.rs:1357-1376). -/
  | permitHolder
  /-- A leaf operation waiting for a permit of its pool (task.rs:1279-1306, 1331-1354). -/
  | queuedLeaf
  /-- A nested call's admission step, or a script's process or filesystem
      runner: tracked, but without a permit (crates/core/src/execution.rs:929-1024,
      1056-1071, 1264-1278). -/
  | trackedCall
  /-- An interpreter running guest code (holds an admission). -/
  | interpreterRunning
  /-- An interpreter blocked in `execSync` (holds an admission). -/
  | interpreterSync
  /-- An interpreter waiting to take an admission. -/
  | interpreterWaiting
  deriving DecidableEq, Repr

/-- Who may wait for whom, and where the code says so (each edge cites its
    lines; the first is the tool's future, task.rs:1357-1376). -/
inductive WaitsFor : Party → Party → Prop where
  /-- A running tool waits for its own work: `bash` for its process, an MCP
      tool for its server (the tool's future, task.rs:1357-1376). -/
  | leaf_external : WaitsFor .permitHolder .external
  /-- A queued operation waits for a permit a running one holds
      (`acquire_owned`, task.rs:1279-1306, 1331-1354). -/
  | queued_holder : WaitsFor .queuedLeaf .permitHolder
  /-- Gates and the tool's own I/O (crates/core/src/execution.rs:714-726, 933, 1265-1268). -/
  | tracked_external : WaitsFor .trackedCall .external
  /-- Guest code runs until it yields, is interrupted, or meets its wall
      deadline (interrupt handler, crates/script/src/lib.rs:1135-1137). -/
  | running_external : WaitsFor .interpreterRunning .external
  /-- `wait_sync` waits for the answer to its `Process`/`Fs` request
      (crates/script/src/lib.rs:1904-1943 →
      crates/core/src/execution.rs:1663-1682, 1035-1072). -/
  | sync_tracked : WaitsFor .interpreterSync .trackedCall
  /-- `reacquire` and the first `acquire_owned` wait for an admission held by
      an interpreter that runs or is in `execSync` (lib.rs:643-648, 1055-1069). -/
  | waiting_running : WaitsFor .interpreterWaiting .interpreterRunning
  | waiting_sync : WaitsFor .interpreterWaiting .interpreterSync

/-- Proof-side: the rank that every wait strictly lowers. -/
def rank : Party → Nat
  | .external => 0
  | .permitHolder => 1
  | .trackedCall => 1
  | .interpreterRunning => 1
  | .queuedLeaf => 2
  | .interpreterSync => 2
  | .interpreterWaiting => 3

/-- **`no_resource_deadlock`.** No chain of waits for execution permits and
    interpreter admissions leads back to where it started: every wait goes to
    a party of strictly lower rank, and the lowest is the outside world. So
    nested admission cannot deadlock on its own resources; it can only wait
    for outside work to end, which may be for ever when that work is a server
    in the same pool (`Tasks.nested_work_leaves_foreground_free`). -/
theorem no_resource_deadlock (p : Party) : ¬ Reach WaitsFor p p := by
  intro h
  have := ranked_acyclic WaitsFor rank (by
    intro a b hab
    cases hab <;> decide) p p h
  exact Nat.lt_irrefl _ this

end Bruh.Lifecycle.Script
