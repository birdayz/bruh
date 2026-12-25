/-
  Bruh.Lifecycle.Deadline — how long teardown can take.

  Every graceful stop in the code is a composition of awaits: sequences, joins,
  loops, and `tokio::time::timeout`. This file gives that composition a small
  algebra (`D`), a semantics (`Takes d t`: an execution of `d` can take `t`
  milliseconds, whatever the processes, tools, providers and MCP servers do),
  a bound calculator (`bound`) proved sound (`bound_sound`), and the terms for
  the code's teardown paths, each citing the function it transcribes.

  Results:
  * `tasks_shutdown_bound`, `retire_bound`, `agents_suspend_bound`: the
    documented "about `grace` twice over" is exact: 2·GRACE + POLL.
  * `watchdog_bounds_exit`: once `lifecycle::watchdog` is armed the process is
    gone within `EXIT_LIMIT`, whatever teardown does.
  * `end_all_is_sequential`, `sequential_close_exceeds_watchdog`: the
    divergence from lifecycle.md ("concurrently, so the bound is one grace,
    not one per session"): the daemon closes its conversations one after
    another, and eight conversations that each need their grace already exceed
    the watchdog.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Deadline

/-- Proof-side algebra: the await structure of a piece of teardown. The terms
    further down cite the functions they transcribe. Times are milliseconds. -/
inductive D where
  /-- Synchronous code: no await. -/
  | instant
  /-- Finishes within `ms` by construction: a timer decides, not its peer. -/
  | within (ms : Nat)
  /-- Awaits something with no deadline of its own. -/
  | unbounded
  /-- `a.await; b.await` -/
  | seq (a b : D)
  /-- `tokio::join!(a, b)` -/
  | par (a b : D)
  /-- `tokio::time::timeout(ms, a)` / `timeout_at`. -/
  | timeout (ms : Nat) (a : D)
  /-- `for x in xs { a.await }` over `n` items. -/
  | each (n : Nat) (a : D)
  /-- `n` copies joined (`JoinSet`, `join_all`). -/
  | all (n : Nat) (a : D)
  deriving Repr

/-- Proof-side semantics. `Takes d t`: some execution of `d` takes `t` ms.
    The adversary picks how long every unbounded await takes and how early
    every bounded one ends. -/
inductive Takes : D → Nat → Prop where
  | instant : Takes .instant 0
  | within {ms t : Nat} : t ≤ ms → Takes (.within ms) t
  | unbounded (t : Nat) : Takes .unbounded t
  | seq {a b : D} {t₁ t₂ : Nat} : Takes a t₁ → Takes b t₂ → Takes (.seq a b) (t₁ + t₂)
  | par {a b : D} {t₁ t₂ : Nat} : Takes a t₁ → Takes b t₂ → Takes (.par a b) (max t₁ t₂)
  | timeout {a : D} {ms t : Nat} : Takes a t → Takes (.timeout ms a) (min t ms)
  | each_zero {a : D} : Takes (.each 0 a) 0
  | each_succ {a : D} {n t₁ t₂ : Nat} :
      Takes a t₁ → Takes (.each n a) t₂ → Takes (.each (n + 1) a) (t₁ + t₂)
  | all_zero {a : D} : Takes (.all 0 a) 0
  | all_succ {a : D} {n t₁ t₂ : Nat} :
      Takes a t₁ → Takes (.all n a) t₂ → Takes (.all (n + 1) a) (max t₁ t₂)

/-- Proof-side: the worst case, when there is one. -/
def bound : D → Option Nat
  | .instant => some 0
  | .within ms => some ms
  | .unbounded => none
  | .seq a b =>
    match bound a, bound b with
    | some x, some y => some (x + y)
    | _, _ => none
  | .par a b =>
    match bound a, bound b with
    | some x, some y => some (max x y)
    | _, _ => none
  | .timeout ms a =>
    match bound a with
    | some x => some (min x ms)
    | none => some ms
  | .each n a =>
    match n, bound a with
    | 0, _ => some 0
    | n + 1, some x => some ((n + 1) * x)
    | _ + 1, none => none
  | .all n a =>
    match n, bound a with
    | 0, _ => some 0
    | _ + 1, some x => some x
    | _ + 1, none => none

theorem each_bound {a : D} {x : Nat} (ha : ∀ t, Takes a t → t ≤ x) :
    ∀ (n t : Nat), Takes (.each n a) t → t ≤ n * x := by
  intro n
  induction n with
  | zero => intro t h; cases h; simp
  | succ n ih =>
    intro t h
    cases h with
    | each_succ h1 h2 =>
      have := ha _ h1
      have := ih _ h2
      rw [Nat.add_mul]
      omega

theorem all_bound {a : D} {x : Nat} (ha : ∀ t, Takes a t → t ≤ x) :
    ∀ (n t : Nat), Takes (.all n a) t → t ≤ x := by
  intro n
  induction n with
  | zero => intro t h; cases h; exact Nat.zero_le _
  | succ n ih =>
    intro t h
    cases h with
    | all_succ h1 h2 =>
      have := ha _ h1
      have := ih _ h2
      omega

/-- **`bound_sound`.** No execution takes longer than the calculated bound. -/
theorem bound_sound : ∀ (d : D) (b t : Nat), bound d = some b → Takes d t → t ≤ b := by
  intro d
  induction d with
  | instant => intro b t hb h; cases h; exact Nat.zero_le _
  | within ms =>
    intro b t hb h
    cases h with
    | within hle => simp only [bound, Option.some.injEq] at hb; omega
  | unbounded => intro b t hb h; simp [bound] at hb
  | seq a c iha ihc =>
    intro b t hb h
    cases h with
    | seq h1 h2 =>
      simp only [bound] at hb
      cases hx : bound a with
      | none => simp [hx] at hb
      | some x =>
        cases hy : bound c with
        | none => simp [hx, hy] at hb
        | some y =>
          simp only [hx, hy, Option.some.injEq] at hb
          have := iha x _ hx h1
          have := ihc y _ hy h2
          omega
  | par a c iha ihc =>
    intro b t hb h
    cases h with
    | par h1 h2 =>
      simp only [bound] at hb
      cases hx : bound a with
      | none => simp [hx] at hb
      | some x =>
        cases hy : bound c with
        | none => simp [hx, hy] at hb
        | some y =>
          simp only [hx, hy, Option.some.injEq] at hb
          have := iha x _ hx h1
          have := ihc y _ hy h2
          omega
  | timeout ms a iha =>
    intro b t hb h
    cases h with
    | timeout h1 =>
      simp only [bound] at hb
      cases hx : bound a with
      | none =>
        simp only [hx, Option.some.injEq] at hb
        omega
      | some x =>
        simp only [hx, Option.some.injEq] at hb
        have := iha x _ hx h1
        omega
  | each n a iha =>
    intro b t hb h
    cases n with
    | zero =>
      cases h
      exact Nat.zero_le _
    | succ n =>
      cases hx : bound a with
      | none => simp [bound, hx] at hb
      | some x =>
        simp only [bound, hx, Option.some.injEq] at hb
        have := each_bound (fun t ht => iha x t hx ht) (n + 1) t h
        omega
  | all n a iha =>
    intro b t hb h
    cases n with
    | zero =>
      cases h
      exact Nat.zero_le _
    | succ n =>
      cases hx : bound a with
      | none => simp [bound, hx] at hb
      | some x =>
        simp only [bound, hx, Option.some.injEq] at hb
        have := all_bound (fun t ht => iha x t hx ht) (n + 1) t h
        omega

/-! ## The constants -/

/-- `process::GRACE` (crates/core/src/process.rs:48). -/
def GRACE : Nat := 2000
/-- `process::POLL` (crates/core/src/process.rs:51). -/
def POLL : Nat := 20
/-- `lifecycle::TEARDOWN` (crates/cli/src/lifecycle.rs:14). -/
def TEARDOWN : Nat := 10000
/-- `lifecycle::RUNTIME_SHUTDOWN` (crates/cli/src/lifecycle.rs:19). -/
def RUNTIME_SHUTDOWN : Nat := 2000
/-- `lifecycle::EXIT_LIMIT` (crates/cli/src/lifecycle.rs:191). -/
def EXIT_LIMIT : Nat := 15000

/-! ## The code's teardown paths -/

/-- `Scope::terminate` / `terminate_groups` (process.rs:321-328, 495-513):
    bounded by `Bruh.Lifecycle.Process.GraceLoop.grace_loop_bound`. -/
def terminate : D := .within (GRACE + POLL)

/-- `Tasks::settled` under `tokio::time::timeout(grace, …)` (task.rs:1578, 1591). -/
def settle : D := .timeout GRACE .unbounded

/-- `Tasks::shutdown` (task.rs:1588-1592): terminate the scope, `cancel_all`,
    wait for the workers. -/
def tasksShutdown : D := .seq terminate (.seq .instant settle)

/-- `Tasks::interrupt_and_shutdown` (task.rs:1597-1601). -/
def interruptAndShutdown : D := .seq .instant (.seq terminate (.seq .instant settle))

/-- `retire` (crates/agents/src/lib.rs:481-505) for `n` agents: their scopes
    terminated at once (lib.rs:485-490), then closed and aborted, then one shared
    deadline for every driver and worker (lib.rs:497-504). -/
def retire (n : Nat) : D :=
  .seq (.all n terminate) (.seq .instant (.timeout GRACE (.each n (.seq .unbounded .unbounded))))

/-- `Agents::shutdown` (crates/agents/src/lib.rs:821-823). -/
def agentsShutdown (n : Nat) : D := retire n

/-- `Agents::suspend` (crates/agents/src/lib.rs:832-854): wait for every
    driver's acknowledgement under one deadline, then retire. -/
def agentsSuspend (n : Nat) : D := .seq (.timeout GRACE (.each n .unbounded)) (retire n)

/-- `SessionAgent::close` (crates/web/src/runtime.rs:29-44): the root's
    operations, then the session's resources (`r`). -/
def sessionClose (r : D) : D := .seq tasksShutdown (.seq .instant r)

/-- `Conversation::close_as(true)` (crates/web/src/conversation.rs:3561-3601):
    suspend the agents, end the root's loop, close the session. -/
def conversationSuspend (n : Nat) (r : D) : D :=
  .seq (agentsSuspend n) (.seq .instant (sessionClose r))

/-- `Conversation::close_as(false)` (crates/web/src/conversation.rs:3561-3601):
    the root's processes and the agents at once (conversation.rs:3580-3586), then the same
    ending. -/
def conversationClose (n : Nat) (r : D) : D :=
  .seq (.par terminate (agentsShutdown n)) (.seq .instant (sessionClose r))

/-- `Hub::end_all` as written (crates/web/src/conversation.rs:4271-4289):
    `for conversation in all { conversation.suspend().await }`. -/
def endAll (k : Nat) (c : D) : D := .each k c

/-- `Hub::end_all` as docs/specs/lifecycle.md:296-298 states it ("every
    session closes gracefully (concurrently, so the bound is one grace, not
    one per session)"). -/
def endAllSpec (k : Nat) (c : D) : D := .all k c

/-- The teardown of the frontends that own their work, under its deadline
    (crates/cli/src/lib.rs:2069-2112; crates/cli/src/daemon/embedded.rs:209-224), then the
    runtime's bounded shutdown (crates/cli/src/lib.rs:1269). -/
def frontendExit (teardown : D) : D :=
  .seq (.timeout TEARDOWN teardown) (.within RUNTIME_SHUTDOWN)

/-- `lifecycle::watchdog` (crates/cli/src/lifecycle.rs:175-188): a thread
    outside the runtime that kills every owned group and exits after
    `EXIT_LIMIT`, armed as teardown begins (crates/cli/src/lib.rs:2044,
    crates/cli/src/daemon.rs:82, crates/cli/src/daemon/embedded.rs:200). -/
def watchdog (everything : D) : D := .timeout EXIT_LIMIT everything

/-! ## The bounds -/

/-- **`tasks_shutdown_bound`.** `Tasks::shutdown(GRACE)` returns within
    2·GRACE + POLL = 4.02 s, however its operations and their processes
    behave. -/
theorem tasks_shutdown_bound : bound tasksShutdown = some (2 * GRACE + POLL) := by decide

theorem interrupt_and_shutdown_bound :
    bound interruptAndShutdown = some (2 * GRACE + POLL) := by decide

/-- **`retire_bound`.** Retiring any number of agents (`agents delete`,
    `Agents::shutdown`, a session switch) takes at most 2·GRACE + POLL: their
    scopes are terminated together and their drivers share one deadline. -/
theorem retire_bound (n : Nat) : ∃ b, bound (retire n) = some b ∧ b ≤ 2 * GRACE + POLL := by
  cases n with
  | zero => exact ⟨_, rfl, by decide⟩
  | succ n => exact ⟨_, rfl, by decide⟩

/-- **`agents_suspend_bound`.** `Agents::suspend` takes at most
    3·GRACE + POLL. -/
theorem agents_suspend_bound (n : Nat) :
    ∃ b, bound (agentsSuspend n) = some b ∧ b ≤ 3 * GRACE + POLL := by
  cases n with
  | zero => exact ⟨_, rfl, by decide⟩
  | succ n => exact ⟨_, rfl, by decide⟩

/-- One conversation, suspended, whose session resources close within `R`. -/
theorem conversation_suspend_bound (n R : Nat) :
    ∃ b, bound (conversationSuspend n (.within R)) = some b ∧ b ≤ 5 * GRACE + 2 * POLL + R := by
  cases n with
  | zero => exact ⟨_, rfl, by simp [GRACE, POLL] <;> omega⟩
  | succ n => exact ⟨_, rfl, by simp [GRACE, POLL] <;> omega⟩

/-- **`watchdog_bounds_exit`.** Whatever teardown is — even one that never
    returns — the process is gone within `EXIT_LIMIT` (15 s) of the watchdog
    being armed. This is the hard bound of every frontend. -/
theorem watchdog_bounds_exit (everything : D) (t : Nat) (h : Takes (watchdog everything) t) :
    t ≤ EXIT_LIMIT := by
  cases h with
  | timeout h1 => exact Nat.min_le_right _ _

/-- **`frontend_exit_bound`.** A frontend that owns its work leaves within
    TEARDOWN + RUNTIME_SHUTDOWN = 12 s by its own deadlines, inside the
    watchdog's 15 s. -/
theorem frontend_exit_bound (teardown : D) (t : Nat) (h : Takes (frontendExit teardown) t) :
    t ≤ TEARDOWN + RUNTIME_SHUTDOWN ∧ TEARDOWN + RUNTIME_SHUTDOWN ≤ EXIT_LIMIT := by
  refine ⟨?_, by decide⟩
  cases h with
  | seq h1 h2 =>
    cases h1 with
    | timeout h3 =>
      cases h2 with
      | within h4 => omega

/-- **`end_all_is_sequential`.** As written, closing `k` conversations takes
    up to `k` times one conversation's bound; as specified it would take one. -/
theorem end_all_is_sequential (k x : Nat) (c : D) (hc : bound c = some x) :
    bound (endAll (k + 1) c) = some ((k + 1) * x) ∧ bound (endAllSpec (k + 1) c) = some x := by
  simp [endAll, endAllSpec, bound, hc]

/-- The least a conversation costs when one process of its root does not die
    on `SIGTERM`: one grace loop (`SessionAgent::close`,
    crates/web/src/runtime.rs:29-44 → `Tasks::shutdown`, task.rs:1588-1592 →
    `Scope::terminate`, process.rs:321-328). -/
def stubbornConversation : D := terminate

/-- A stubborn process really takes the whole loop: the adversary may use the
    bound. -/
theorem stubborn_takes_grace : Takes stubbornConversation (GRACE + POLL) :=
  Takes.within (Nat.le_refl _)

theorem each_takes (c : D) (x : Nat) (h : Takes c x) : ∀ k, Takes (.each k c) (k * x) := by
  intro k
  induction k with
  | zero => simpa using Takes.each_zero
  | succ k ih =>
    have e : (k + 1) * x = x + k * x := by rw [Nat.add_mul, Nat.one_mul, Nat.add_comm]
    rw [e]
    exact Takes.each_succ h ih

/-- **`sequential_close_exceeds_watchdog`.** With eight conversations that
    each hold one process ignoring `SIGTERM`, the sequential close has an
    execution of 16.16 s: longer than the 15 s watchdog, which then kills
    everything and exits instead. The specified concurrent close would take
    2.02 s. -/
theorem sequential_close_exceeds_watchdog :
    (∃ t, Takes (endAll 8 stubbornConversation) t ∧ EXIT_LIMIT < t) ∧
    bound (endAllSpec 8 stubbornConversation) = some (GRACE + POLL) := by
  refine ⟨⟨8 * (GRACE + POLL), each_takes _ _ stubborn_takes_grace 8, by decide⟩, by decide⟩

end Bruh.Lifecycle.Deadline
