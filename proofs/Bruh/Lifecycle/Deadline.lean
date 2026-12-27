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
  * `conversation_suspend_bound`, `conversation_close_bound`: one hosted
    conversation, with nothing assumed of its session's resources; what is
    assumed of its tasks is at `conversationEnd`.
  * `end_all_bound`, `hub_suspend_bound`, `hub_close_bound`: the host closes
    its conversations at once, so any number of them cost what the slowest
    one does.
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
/-- `RESOURCES_DEADLINE` (crates/web/src/runtime.rs:51-52): twice the grace. -/
def RESOURCES_DEADLINE : Nat := 2 * GRACE
/-- `TASKS_DEADLINE` (crates/web/src/conversation.rs:3938-3940). -/
def TASKS_DEADLINE : Nat := GRACE

/-! ## The code's teardown paths -/

/-- `Scope::terminate` / `terminate_groups` (process.rs:358-365, 532-550):
    bounded by `Bruh.Lifecycle.Process.GraceLoop.grace_loop_bound`. -/
def terminate : D := .within (GRACE + POLL)

/-- `Tasks::settled` under `tokio::time::timeout(grace, …)` (task.rs:1926, 1939). -/
def settle : D := .timeout GRACE .unbounded

/-- `Tasks::shutdown` (task.rs:1936-1940): terminate the scope, `cancel_all`,
    wait for the workers. -/
def tasksShutdown : D := .seq terminate (.seq .instant settle)

/-- `Tasks::interrupt_and_shutdown` (task.rs:1945-1949). -/
def interruptAndShutdown : D := .seq .instant (.seq terminate (.seq .instant settle))

/-- `retire` (crates/agents/src/lib.rs:535-559) for `n` agents: their scopes
    terminated at once (lib.rs:539-544), then closed and aborted, then one shared
    deadline for every driver and worker (lib.rs:551-558). -/
def retire (n : Nat) : D :=
  .seq (.all n terminate) (.seq .instant (.timeout GRACE (.each n (.seq .unbounded .unbounded))))

/-- `Agents::shutdown` (crates/agents/src/lib.rs:925-930): the slots leave the
    table and their turns are stopped, neither an await, then `retire`. -/
def agentsShutdown (n : Nat) : D := retire n

/-- `Agents::suspend` (crates/agents/src/lib.rs:939-961): wait for every
    driver's acknowledgement under one deadline, then retire. -/
def agentsSuspend (n : Nat) : D := .seq (.timeout GRACE (.each n .unbounded)) (retire n)

/-- `SessionAgent::close` (crates/web/src/runtime.rs:29-46): the root's
    operations, then the session's resources under `RESOURCES_DEADLINE`
    (runtime.rs:41-45). Nothing is assumed of the resources: what has not
    closed by then is dropped. -/
def sessionClose : D :=
  .seq tasksShutdown (.seq .instant (.timeout RESOURCES_DEADLINE .unbounded))

/-- The shared end of `Conversation::close_as` (conversation.rs:3882-3928).
    The root closes the session (conversation.rs:2498-2504) alongside the
    watchers, which share one absolute deadline (`join_or_abort`,
    conversation.rs:3950-3962). Then revoke the scope and close the messaging
    under a fresh deadline (`Registration::close_within` and `Drop`,
    crates/web/src/session_messaging.rs:1454-1468, 1499-1506). Neither abort
    waits for the task it stops. An absent watcher or messaging server costs
    nothing, which the timeouts allow.

    We still assume the root reaches `session.close()` immediately once
    told to end (conversation.rs:2476-2504). Its join has no outer timeout. -/
def conversationEnd : D :=
  .seq (.par sessionClose (.timeout TASKS_DEADLINE .unbounded))
    (.seq .instant (.timeout TASKS_DEADLINE .unbounded))

/-- `Conversation::close_as(true)` (conversation.rs:3856-3873, 4005-4009):
    suspend the agents before closing the session. -/
def conversationSuspend (n : Nat) : D :=
  .seq (agentsSuspend n) (.seq .instant conversationEnd)

/-- `Conversation::close_as(false)` (conversation.rs:3856-3866, 3874-3883):
    the root's processes and the agents at once, then the same ending. -/
def conversationClose (n : Nat) : D :=
  .seq (.par terminate (agentsShutdown n)) (.seq .instant conversationEnd)

/-- Proof-side: every term of a list joined, `futures::join_all`. -/
def joinAll : List D → D
  | [] => .instant
  | c :: cs => .par c (joinAll cs)

/-- `Hub::end_all` (crates/web/src/conversation.rs:4675-4694): every
    conversation is closed at once (conversation.rs:4689-4693). -/
def endAll (cs : List D) : D := joinAll cs

/-- The teardown of the frontends that own their work, under its deadline
    (crates/cli/src/lib.rs:2095-2145; crates/cli/src/daemon/embedded.rs:209-224), then the
    runtime's bounded shutdown (crates/cli/src/lib.rs:1269). -/
def frontendExit (teardown : D) : D :=
  .seq (.timeout TEARDOWN teardown) (.within RUNTIME_SHUTDOWN)

/-- `lifecycle::watchdog` (crates/cli/src/lifecycle.rs:175-188): a thread
    outside the runtime that kills every owned group and exits after
    `EXIT_LIMIT`, armed as teardown begins (crates/cli/src/lib.rs:2070,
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

/-- **`conversation_suspend_bound`.** Suspending one hosted conversation with
    any number of agents takes at most 6·GRACE + 2·POLL + RESOURCES_DEADLINE =
    16.04 s, whatever its session's resources do. -/
theorem conversation_suspend_bound (n : Nat) :
    ∃ b, bound (conversationSuspend n) = some b ∧
      b ≤ 6 * GRACE + 2 * POLL + RESOURCES_DEADLINE := by
  cases n with
  | zero => exact ⟨_, rfl, by decide⟩
  | succ n => exact ⟨_, rfl, by decide⟩

/-- **`conversation_close_bound`.** Closing one hosted conversation takes at
    most 5·GRACE + 2·POLL + RESOURCES_DEADLINE = 14.04 s. -/
theorem conversation_close_bound (n : Nat) :
    ∃ b, bound (conversationClose n) = some b ∧
      b ≤ 5 * GRACE + 2 * POLL + RESOURCES_DEADLINE := by
  cases n with
  | zero => exact ⟨_, rfl, by decide⟩
  | succ n => exact ⟨_, rfl, by decide⟩

/-- **`conversation_bounds_ms`.** The figures the specs quote: 16.04 s to
    suspend a conversation, 14.04 s to close one, 4 s for a session's
    resources. The suspension bound exceeds the watchdog's `EXIT_LIMIT`;
    the embedded host's `TEARDOWN` is less than either bound. -/
theorem conversation_bounds_ms :
    6 * GRACE + 2 * POLL + RESOURCES_DEADLINE = 16040 ∧
    5 * GRACE + 2 * POLL + RESOURCES_DEADLINE = 14040 ∧
    bound (conversationSuspend 1) = some 16040 ∧
    bound (conversationClose 1) = some 14040 ∧
    RESOURCES_DEADLINE = 4000 ∧
    EXIT_LIMIT < 6 * GRACE + 2 * POLL + RESOURCES_DEADLINE ∧
    TEARDOWN < 5 * GRACE + 2 * POLL + RESOURCES_DEADLINE := by
  decide

/-- **`end_all_bound`.** Conversations closed at once cost what the slowest
    of them does: if each is bounded by `x`, so are all of them together,
    however many there are. -/
theorem end_all_bound (x : Nat) (cs : List D)
    (h : ∀ c ∈ cs, ∃ b, bound c = some b ∧ b ≤ x) :
    ∃ b, bound (endAll cs) = some b ∧ b ≤ x := by
  induction cs with
  | nil => exact ⟨0, rfl, Nat.zero_le _⟩
  | cons c cs ih =>
    obtain ⟨b1, hb1, hle1⟩ := h c (by simp)
    obtain ⟨b2, hb2, hle2⟩ := ih (fun d hd => h d (by simp [hd]))
    refine ⟨max b1 b2, ?_, by omega⟩
    simp only [endAll, joinAll, bound] at hb2 ⊢
    simp [hb1, hb2]

/-- **`hub_suspend_bound`.** A host that suspends its conversations, one
    entry of `agents` per conversation naming how many agents it has, is done
    with all of them within one conversation's 16.04 s.

    This bound alone exceeds the watchdog's `EXIT_LIMIT` (15 s), which
    also covers what the daemon awaits before and after this join
    (`Server::close_as`,
    crates/web/src/lib.rs:584-611; crates/cli/src/daemon.rs:188-191), and the
    terminal's embedded host gives its whole teardown `TEARDOWN`, which is
    less than this bound (crates/cli/src/daemon/embedded.rs:209-224). -/
theorem hub_suspend_bound (agents : List Nat) :
    ∃ b, bound (endAll (agents.map conversationSuspend)) = some b ∧
      b ≤ 6 * GRACE + 2 * POLL + RESOURCES_DEADLINE :=
  end_all_bound (6 * GRACE + 2 * POLL + RESOURCES_DEADLINE)
    (agents.map conversationSuspend) (by
      intro c hc
      obtain ⟨n, _, rfl⟩ := List.mem_map.mp hc
      exact conversation_suspend_bound n)

/-- **`hub_close_bound`.** The same for a host that closes its
    conversations: 14.04 s for any number of them. As with suspension,
    this does not bound the rest of the daemon’s stop. -/
theorem hub_close_bound (agents : List Nat) :
    ∃ b, bound (endAll (agents.map conversationClose)) = some b ∧
      b ≤ 5 * GRACE + 2 * POLL + RESOURCES_DEADLINE :=
  end_all_bound (5 * GRACE + 2 * POLL + RESOURCES_DEADLINE)
    (agents.map conversationClose) (by
      intro c hc
      obtain ⟨n, _, rfl⟩ := List.mem_map.mp hc
      exact conversation_close_bound n)

end Bruh.Lifecycle.Deadline
