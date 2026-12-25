/-!
# `Retired::drained` loses no wakeup

Model of the wait in `crates/core/src/managed.rs:56-66` against the lease drop
in `core/src/managed.rs:45-51`:

```rust
// Retired::drained                         // Drop for Lease
loop {                                      if leases.fetch_sub(1, Release) == 1 {
    let notified = drained.notified();          drained.notify_waiters();
    pin!(notified); notified.enable();      }
    if leases.load(Acquire) == 0 { return; }
    notified.await;
}
```

The generation is already retired, so its counter only decreases
(`Bruh.Config.Managed.retired_count_nonincreasing`). The decrement and the
notification of one drop are two separate steps here, which is the interleaving
that matters.

Assumption about `tokio::sync::Notify`, from its documentation: a `Notified`
future receives a `notify_waiters()` issued any time after the future was
created (and here also enabled, core/src/managed.rs:60), even if it has not been polled.
-/

namespace Bruh.Config.Drained

/-- Where the waiter is in `Retired::drained` (core/src/managed.rs:56-66). -/
inductive Pc where
  /-- At the top of the loop, before `notified()` (core/src/managed.rs:58). -/
  | top
  /-- `notified` exists and is enabled (core/src/managed.rs:58-60); the counter has not
  been loaded yet (core/src/managed.rs:61). -/
  | armed
  /-- The load saw a nonzero counter; awaiting `notified` (core/src/managed.rs:64). -/
  | parked
  /-- Returned (core/src/managed.rs:62). -/
  | done
  deriving DecidableEq, Repr

/-- Models one retired `Generation` (core/src/managed.rs:10-14) and one `drained()` call. -/
structure State where
  /-- `Generation.leases` (core/src/managed.rs:12). -/
  count : Nat
  /-- Lease drops whose `fetch_sub` returned 1 and which have not yet called
  `notify_waiters` (between core/src/managed.rs:47 and core/src/managed.rs:48). May also hold
  notifications left over from before the generation was retired. -/
  notifying : Nat
  pc : Pc
  /-- `notify_waiters` ran since the waiter's current `Notified` was created. -/
  woken : Bool

/-- One atomic step of either side: the lease drop (`core/src/managed.rs:45-51`)
or the waiter in `Retired::drained` (`core/src/managed.rs:56-66`). -/
inductive Step : State → State → Prop where
  /-- `fetch_sub(1, Release)` in a lease drop (core/src/managed.rs:47). The drop goes
  on to notify exactly when it took the counter from 1 to 0. -/
  | dec {s : State} (h : 0 < s.count) :
      Step s { s with
        count := s.count - 1
        notifying := s.notifying + (if s.count = 1 then 1 else 0) }
  /-- `notify_waiters()` (core/src/managed.rs:48): wakes a `Notified` that exists. -/
  | notify {s : State} (h : 0 < s.notifying) :
      Step s { s with
        notifying := s.notifying - 1
        woken := if s.pc = .armed ∨ s.pc = .parked then true else s.woken }
  /-- `notified()` + `enable()` (core/src/managed.rs:58-60). -/
  | arm {s : State} (h : s.pc = .top) : Step s { s with pc := .armed, woken := false }
  /-- `leases.load(Acquire) == 0`: return (core/src/managed.rs:61-62). -/
  | loadZero {s : State} (h : s.pc = .armed) (hz : s.count = 0) : Step s { s with pc := .done }
  /-- `leases.load(Acquire) != 0`: await the notification (core/src/managed.rs:61, 64). -/
  | loadPos {s : State} (h : s.pc = .armed) (hp : 0 < s.count) : Step s { s with pc := .parked }
  /-- `notified.await` completes; loop (core/src/managed.rs:64, 57). -/
  | wake {s : State} (h : s.pc = .parked) (hw : s.woken = true) : Step s { s with pc := .top }

/-- A `drained()` call starts at the top of its loop (`core/src/managed.rs:56-58`).
The counter and any notifications still in flight are arbitrary. -/
def Init (s : State) : Prop := s.pc = .top

/-- Proof-side: states reachable from an `Init` state. -/
inductive Reachable : State → Prop where
  | init {s : State} : Init s → Reachable s
  | step {s s' : State} : Reachable s → Step s s' → Reachable s'

/-- Proof-side: the invariant. A parked, un-woken waiter with a zero counter
always has a notification on its way; and `drained` has returned only at a zero
counter. -/
structure Inv (s : State) : Prop where
  wake_pending : s.pc = .parked → s.woken = false → s.count = 0 → 0 < s.notifying
  done_zero : s.pc = .done → s.count = 0

theorem inv_of_reachable {s : State} (h : Reachable s) : Inv s := by
  induction h with
  | @init s hi =>
    have hi' : s.pc = Pc.top := hi
    refine ⟨?_, ?_⟩
    · intro hp; rw [hi'] at hp; cases hp
    · intro hp; rw [hi'] at hp; cases hp
  | @step s s' _ hs ih =>
    cases hs with
    | dec h =>
      refine ⟨?_, ?_⟩
      · intro hp hw hz
        have hz' : s.count - 1 = 0 := hz
        show 0 < s.notifying + (if s.count = 1 then 1 else 0)
        have h1 : s.count = 1 := by omega
        simp [h1]
      · intro hp
        have hp' : s.pc = Pc.done := hp
        have := ih.done_zero hp'
        omega
    | notify h =>
      refine ⟨?_, ?_⟩
      · intro hp hw hz
        have hp' : s.pc = Pc.parked := hp
        have hw' : (if s.pc = Pc.armed ∨ s.pc = Pc.parked then true else s.woken) = false := hw
        simp [hp'] at hw'
      · intro hp; exact ih.done_zero hp
    | arm h =>
      refine ⟨?_, ?_⟩
      · intro hp; cases hp
      · intro hp; cases hp
    | loadZero h hz =>
      refine ⟨?_, ?_⟩
      · intro hp; cases hp
      · intro _; exact hz
    | loadPos h hp =>
      refine ⟨?_, ?_⟩
      · intro _ _ hz
        have hz' : s.count = 0 := hz
        omega
      · intro hd; cases hd
    | wake h hw =>
      refine ⟨?_, ?_⟩
      · intro hp; cases hp
      · intro hp; cases hp

/-- **`drained()` returns only when no lease is left** (core/src/managed.rs:61-62). -/
theorem done_only_at_zero {s : State} (h : Reachable s) (hd : s.pc = .done) : s.count = 0 :=
  (inv_of_reachable h).done_zero hd

/-- **No lost wakeup.** Once the counter is zero, the waiter is never stuck:
unless it has already returned, one of its own steps or a pending
`notify_waiters` is enabled. -/
theorem no_lost_wakeup {s : State} (h : Reachable s) (hz : s.count = 0) (hnd : s.pc ≠ .done) :
    ∃ s', Step s s' := by
  have hi := inv_of_reachable h
  cases hpc : s.pc with
  | top => exact ⟨_, Step.arm hpc⟩
  | armed => exact ⟨_, Step.loadZero hpc hz⟩
  | parked =>
    cases hw : s.woken with
    | true => exact ⟨_, Step.wake hpc hw⟩
    | false => exact ⟨_, Step.notify (hi.wake_pending hpc hw hz)⟩
  | done => exact absurd hpc hnd

/-- Proof-side: waiter steps left before `drained()` returns, by program counter. -/
def pcRank : Pc → Nat
  | .parked => 3
  | .top => 2
  | .armed => 1
  | .done => 0

/-- Proof-side: steps left before `drained()` returns, once the counter is zero. -/
def rank (s : State) : Nat := s.notifying + pcRank s.pc

/-- **Bounded wait.** With a zero counter every step strictly decreases `rank`,
so `drained()` returns within `rank s` further steps of the waiter and of the
drops already under way. Together with `no_lost_wakeup` this is termination
under weak fairness of those steps. -/
theorem rank_decreases {s s' : State} (hz : s.count = 0) (hs : Step s s') :
    rank s' < rank s ∧ s'.count = 0 := by
  cases hs with
  | dec h => omega
  | notify h =>
    refine ⟨?_, hz⟩
    show s.notifying - 1 + pcRank s.pc < s.notifying + pcRank s.pc
    omega
  | arm h =>
    refine ⟨?_, hz⟩
    show s.notifying + pcRank Pc.armed < s.notifying + pcRank s.pc
    rw [h]; simp [pcRank]
  | loadZero h _ =>
    refine ⟨?_, hz⟩
    show s.notifying + pcRank Pc.done < s.notifying + pcRank s.pc
    rw [h]; simp [pcRank]
  | loadPos h hp => omega
  | wake h hw =>
    refine ⟨?_, hz⟩
    show s.notifying + pcRank Pc.top < s.notifying + pcRank s.pc
    rw [h]; simp [pcRank]

end Bruh.Config.Drained
