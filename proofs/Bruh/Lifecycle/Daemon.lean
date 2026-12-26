/-
  Bruh.Lifecycle.Daemon — what a terminal that closes leaves running.

  Models one conversation hosted by a daemon (`Conversation`,
  crates/web/src/conversation.rs): its watchers (`WatcherGuard`, conversation.rs:3214-3218,
  3605-3612), the leases RPCs hold on it (`ConversationLease`, conversation.rs:3283-3286,
  3614-3644), the hub's idle reaper (`Hub::reap`, conversation.rs:4241-4260; `idle_for`,
  conversation.rs:3488-3502), and the root loop's numbered turns with their `Stopper`
  (crates/core/src/driver.rs:50-74, 294-315).

  Proved:
  * `detach_leaves_work_running` — an attachment that ends (the terminal
    closes, loses its connection, is signalled, quits) changes nothing about
    the conversation's work;
  * `reap_only_at_rest`, `watched_is_never_reaped`, `reaped_stays_at_rest` —
    idle reclamation closes a conversation only when nobody watches it, no
    request uses it, nothing runs and nothing is queued, and a reaped
    conversation never has work again;
  * `stop_spares_later_turns`, `late_stop_is_harmless` — a stop names a turn
    and cannot stop a later one.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Daemon

open Bruh.Lifecycle

/-- One conversation hosted by a daemon (`Conversation`,
    crates/web/src/conversation.rs:47). -/
structure Conv where
  /-- In `Hub::live` (conversation.rs:3959-3967). -/
  live : Bool := true
  /-- `closing_started` (conversation.rs:3275-3277). -/
  closing : Bool := false
  /-- Ghost: closed by the idle reaper rather than by a host shutdown. -/
  reaped : Bool := false
  /-- `Conversation::watchers`: attached terminals and browser tabs. -/
  watchers : Nat := 0
  /-- `Conversation::in_flight`: RPCs holding a lease. -/
  leases : Nat := 0
  /-- Queued input, owned operations still running or holding an uncollected
      result, or agents with work (`Activity::has_work`, task.rs:408-417;
      `Agents::has_work`, crates/agents/src/lib.rs:2249-2253; the inbox). -/
  work : Bool := false
  /-- A turn is running. -/
  running : Bool := false
  /-- `last_watched.elapsed() >= IDLE` (ten minutes, conversation.rs:40). -/
  quiet : Bool := false
  /-- The root loop's turn counter (driver.rs:239, 294). -/
  turn : Nat := 0
  /-- `Stopper::turn`: the highest turn anyone asked to stop (driver.rs:53, 60-65). -/
  stopped : Nat := 0
  deriving DecidableEq, Repr

/-- What clients, the root loop and the hub do to one conversation
    (conversation.rs:3990-3999 leases, conversation.rs:4241-4260 the reaper,
    driver.rs:60-66 stops). -/
inductive Act where
  /-- An RPC takes a lease (`acquire_or_with`, conversation.rs:3990-3999). -/
  | lease
  | unlease
  /-- `Watch` under a lease (`ConversationLease::watcher`). -/
  | watch
  /-- The attachment ends: `WatcherGuard::drop`. -/
  | detach
  /-- `Send` under a lease (conversation.rs:3289-3304): refused once closing. -/
  | send
  /-- The root loop starts a turn for queued input (driver.rs:294-297). -/
  | turnStart
  | turnEnd
  /-- Owned operations finish and their results are collected. -/
  | workDone
  /-- `Stopper::stop(n)` (driver.rs:60-66): from any client, at any time. -/
  | stop (n : Nat)
  /-- Ten minutes pass with nobody watching. -/
  | tick
  /-- `Hub::reap` (conversation.rs:4241-4260). -/
  | reap
  /-- The host shuts down or the conversation is deleted or switched away
      from: it closes whatever it is doing, by design. -/
  | hostClose
  deriving DecidableEq, Repr

/-- `idle_for` (conversation.rs:3488-3502). -/
def Conv.idle (c : Conv) : Bool :=
  c.watchers == 0 && c.leases == 0 && !c.running && !c.work && c.quiet

/-- The conversation's step function. Leases and watchers:
    crates/web/src/conversation.rs:3990-3999, 3614-3644, 3605-3612; `Send`:
    conversation.rs:3289-3304; the root loop's turns and `Stopper`:
    crates/core/src/driver.rs:50-74, 294-315; `Hub::reap`:
    conversation.rs:4241-4260. -/
def apply (c : Conv) : Act → Conv
  | .lease => if c.live && !c.closing then { c with leases := c.leases + 1 } else c
  | .unlease => if c.leases > 0 then { c with leases := c.leases - 1, quiet := false } else c
  | .watch => if c.leases > 0 && !c.closing then { c with watchers := c.watchers + 1 } else c
  | .detach => if c.watchers > 0 then { c with watchers := c.watchers - 1, quiet := false } else c
  | .send => if c.leases > 0 && !c.closing then { c with work := true } else c
  | .turnStart =>
    if c.work && !c.running && !c.closing then { c with running := true, turn := c.turn + 1 }
    else c
  | .turnEnd => if c.running then { c with running := false } else c
  | .workDone => if !c.running then { c with work := false } else c
  | .stop n =>
    let stopped := max c.stopped n
    { c with stopped := stopped, running := c.running && decide (stopped < c.turn) }
  | .tick => if c.watchers == 0 && c.leases == 0 then { c with quiet := true } else c
  | .reap =>
    if c.live && !c.closing && c.idle then { c with live := false, closing := true, reaped := true }
    else c
  | .hostClose => { c with live := false, closing := true, running := false }

/-- **`detach_leaves_work_running`.** An attachment that ends takes nothing
    with it: the conversation's turn, its queued input and owned operations,
    its turn number and its place in the daemon are exactly as before. Only
    the watcher count and the idle clock change. -/
theorem detach_leaves_work_running (c : Conv) :
    (apply c .detach).running = c.running ∧ (apply c .detach).work = c.work ∧
    (apply c .detach).turn = c.turn ∧ (apply c .detach).stopped = c.stopped ∧
    (apply c .detach).live = c.live ∧ (apply c .detach).closing = c.closing := by
  simp only [apply]
  split <;> simp

/-- **`reap_only_at_rest`.** The idle reaper closes a conversation only in a
    state where nobody watches it, no request holds it, no turn runs, and
    nothing is queued or owned. -/
theorem reap_only_at_rest (c : Conv) (h : (apply c .reap).closing ≠ c.closing) :
    c.watchers = 0 ∧ c.leases = 0 ∧ c.running = false ∧ c.work = false := by
  simp only [apply] at h
  split at h
  · rename_i hg
    simp only [Conv.idle, Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true'] at hg
    exact ⟨hg.2.1.1.1.1, hg.2.1.1.1.2, hg.2.1.1.2, hg.2.1.2⟩
  · exact absurd rfl h

/-- **`watched_is_never_reaped`.** While an attachment or a request holds it,
    the reaper leaves the conversation alone. -/
theorem watched_is_never_reaped (c : Conv) (h : c.watchers > 0 ∨ c.leases > 0) :
    apply c .reap = c := by
  simp only [apply]
  split
  · rename_i hg
    simp only [Conv.idle, Bool.and_eq_true, beq_iff_eq] at hg
    omega
  · rfl

/-- Proof-side: a reaped conversation is at rest. -/
def AtRest (c : Conv) : Prop := c.reaped = true → (c.running = false ∧ c.work = false ∧ c.closing = true)

theorem atRest_step (c : Conv) (a : Act) (h : AtRest c) : AtRest (apply c a) := by
  unfold AtRest at *
  cases a with
  | lease => simp only [apply]; split <;> simpa using h
  | unlease => simp only [apply]; split <;> simpa using h
  | watch => simp only [apply]; split <;> simpa using h
  | detach => simp only [apply]; split <;> simpa using h
  | send =>
    simp only [apply]
    split
    · rename_i hg
      intro hr
      have := h hr
      simp_all
    · exact h
  | turnStart =>
    simp only [apply]
    split
    · rename_i hg
      intro hr
      have := h hr
      simp_all
    · exact h
  | turnEnd => simp only [apply]; split <;> simp_all
  | workDone => simp only [apply]; split <;> simp_all
  | stop n =>
    intro hr
    have := h hr
    simp_all [apply]
  | tick => simp only [apply]; split <;> simpa using h
  | reap =>
    simp only [apply]
    split
    · rename_i hg
      intro _
      simp only [Conv.idle, Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true'] at hg
      exact ⟨hg.2.1.1.2, hg.2.1.2, rfl⟩
    · exact h
  | hostClose =>
    intro hr
    have := h hr
    simp_all [apply]

/-- **`reaped_stays_at_rest`.** Idle reclamation never ends work: a reaped
    conversation had none, and none can start in it afterwards (a `Send` is
    refused once it is closing). -/
theorem reaped_stays_at_rest (acts : List Act) (h : (run apply {} acts).reaped = true) :
    (run apply {} acts).running = false ∧ (run apply {} acts).work = false :=
  let inv := invariant_run apply AtRest atRest_step acts {} (by intro h; simp at h)
  ⟨(inv h).1, (inv h).2.1⟩

/-- **`stop_spares_later_turns`.** A stop that names turn `n` leaves a later
    running turn alone, provided no stop naming it or a later one was asked
    before. -/
theorem stop_spares_later_turns (c : Conv) (n : Nat) (hn : n < c.turn)
    (hs : c.stopped < c.turn) :
    (apply c (.stop n)).running = c.running ∧ (apply c (.stop n)).stopped < c.turn := by
  have hmax : max c.stopped n < c.turn := by omega
  simp [apply, hmax]

/-- **`late_stop_is_harmless`.** A terminal that asks to stop the turn it last
    saw (`n`), after that turn ended and a newer one started, stops nothing:
    quitting a terminal stops "a running turn by number" and never the one
    another client started meanwhile. -/
theorem late_stop_is_harmless (c : Conv) (n : Nat) (hrun : c.running = true)
    (hold : n < c.turn) (hs : c.stopped < c.turn) :
    (apply c (.stop n)).running = true := by
  have := (stop_spares_later_turns c n hold hs).1
  rw [this, hrun]

end Bruh.Lifecycle.Daemon
