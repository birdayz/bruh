/-
  Bruh.Lifecycle.TaskFacts — in which batch a task's journal facts ride.

  A background task is recorded in its agent's journal by three facts
  (crates/core/src/durable.rs:73-80): `TaskStarted`, `TaskNotified`,
  `TaskSettled`. Before the fix, the operation table produced them (task.rs:1467-1482, 1549,
  275-290) and the agent commits them with its next batch
  (`Tasks::take_facts`, task.rs:928-939; `Agent::commit_state`,
  agent.rs:3250-3320). Those ranges refer to the old code. The model describes
  one task: the queue
  treats tasks independently (`take_facts` partitions `started` element by
  element and takes `facts` whole), so one task's facts are a projection.

  Refuted, each by a trace of the original queue (`applyCode`):
  * `code_settled_before_started` (G2) — `TaskSettled` is journaled before the
    task's `TaskStarted`;
  * `code_start_never_journaled` (G1) — a `TaskStarted` keyed on a call whose
    result was committed earlier is never journaled;
  * `code_spool_removed_before_result` (G3) — a settled task's spool is removed
    by a batch that does not hold the result of the call that collected it.

  Proved for the implemented queue (`applyFixed`): `fixed_started_first`,
  `fixed_start_is_released`, `fixed_spool_after_result`. In Rust,
  `Tasks::promote` queues the start, `Inner::settle` and
  `Tasks::take_notification` queue the later facts, `Tasks::take_facts`
  releases a per-task prefix using invocation result gates, and
  `Agent::commit_state` reaps the released spools after commit.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.TaskFacts

open Bruh.Lifecycle

/-- The three task facts (durable.rs:73-80). -/
inductive Kind where
  | started | notified | settled
  deriving DecidableEq, Repr

/-- Where the task's `TaskStarted` is (`Inner::started`, task.rs:254-256). -/
inductive Start where
  /-- Not promoted yet: no receipt was given. -/
  | none
  /-- In `Inner::started` (task.rs:254-256), waiting for the batch that
      commits the result of this call (`none`: any batch). -/
  | waiting (key : Option Nat)
  | journaled
  deriving DecidableEq, Repr

/-- One task's share of the fact queue (`Inner::facts` and `Inner::started`,
    task.rs:252-256) and of the journal. -/
structure Q where
  start : Start := .none
  /-- Its facts in `Inner::facts` (task.rs:252-253), oldest first, each with
      the call whose result justifies it (used by the repaired queue only). -/
  held : List (Option Nat × Kind) := []
  /-- Calls whose results have been committed. -/
  committed : List Nat := []
  /-- This task's facts in the journal, in journal order. -/
  journal : List Kind := []
  /-- Its spool was removed (`spool::collect_dirs`, agent.rs:3301-3308). -/
  spoolGone : Bool := false
  /-- `Inner::settle` ran (it runs once: task.rs:279-282). -/
  settled : Bool := false
  /-- The call that settled it by collecting its result, if a call did. -/
  gate : Option Nat := none
  deriving DecidableEq, Repr

/-- What produces a task's facts (task.rs:1467-1482, 1548-1552, 275-290) and
    what commits them (`Agent::commit_state`, agent.rs:3250-3320). -/
inductive Act where
  /-- `promote` queues `TaskStarted` for the receipt held by call `key`
      (task.rs:1481-1482). -/
  | promote (key : Option Nat)
  /-- `take_notification` queues `TaskNotified` (task.rs:1548-1552). -/
  | notify
  /-- `Inner::settle` queues `TaskSettled` (task.rs:275-290); `by_` is the
      call that collected or cancelled it, when a call did. -/
  | settle (by_ : Option Nat)
  /-- `commit_state` commits a batch holding the results of these calls. -/
  | commit (results : List Nat)
  deriving DecidableEq, Repr

/-- The call `key` is among `calls` (no call: always): the test by which
    `take_facts` releases a `TaskStarted` (task.rs:928-939). -/
def keyOk (calls : List Nat) : Option Nat → Bool
  | none => true
  | some c => calls.contains c

/-! ## The historical queue and its counterexamples -/

/-- `take_facts` + `commit_state`: the batch is the results, then the
    `TaskStarted` facts whose call is among them, then *every* other fact
    queued so far (task.rs:930-938; agent.rs:3278-3290). The spools of settled
    tasks are removed right after (agent.rs:3301-3308). -/
def applyCode (q : Q) : Act → Q
  | .promote key => if q.start = .none then { q with start := .waiting key } else q
  | .notify => { q with held := q.held ++ [(none, .notified)] }
  | .settle c =>
    if q.settled then q
    else { q with held := q.held ++ [(c, .settled)], gate := c, settled := true }
  | .commit rs =>
    let now : Bool := match q.start with
      | .waiting k => keyOk rs k
      | _ => false
    { q with
      start := if now then .journaled else q.start,
      journal := q.journal ++ (if now then [.started] else []) ++ q.held.map (·.2),
      spoolGone := q.spoolGone || q.held.any (·.2 == .settled),
      held := [],
      committed := q.committed ++ rs }

/-- **`code_settled_before_started`** (G2). One model response with calls
    `1` (anything) and `2` (a script). The script starts a background task
    (`promote (some 2)`: its receipt is in the script's result) and cancels or
    collects it before returning (`settle`). `run_calls` commits the results in
    call order (agent.rs:2276-2333): the batch of call 1 takes the
    `TaskSettled`; the batch of call 2 then carries the `TaskStarted`. -/
theorem code_settled_before_started :
    (run applyCode {} [.promote (some 2), .settle (some 2), .commit [1], .commit [2]]).journal =
      [.settled, .started] := by
  decide

/-- The fold of `Durable::apply` for one task (durable.rs:189-205): open after
    `TaskStarted`, closed by `TaskSettled`. -/
def foldOpen : Bool → List Kind → Bool
  | o, [] => o
  | _, .started :: ks => foldOpen true ks
  | o, .notified :: ks => foldOpen o ks
  | _, .settled :: ks => foldOpen false ks

/-- …so the journal's fold keeps the cancelled task open for ever: the
    journal stays in the working index and a restart announces it as lost. -/
theorem code_settled_before_started_folds_open :
    foldOpen false
      (run applyCode {} [.promote (some 2), .settle (some 2), .commit [1], .commit [2]]).journal
      = true := by
  decide

/-- Proof-side hypothesis: a call's result is committed once. After the batch
    of call `c`, no later batch holds it again. -/
def NoLaterResult (c : Nat) (acts : List Act) : Prop :=
  ∀ a ∈ acts, ∀ rs, a = .commit rs → rs.contains c = false

/-- Proof-side: only `TaskNotified` and `TaskSettled` wait in `Inner::facts`
    (task.rs:252-253). -/
def HeldOk (q : Q) : Prop := ∀ p ∈ q.held, p.2 ≠ .started

theorem heldOk_code (q : Q) (a : Act) (h : HeldOk q) : HeldOk (applyCode q a) := by
  cases a with
  | promote key => simp only [applyCode]; split <;> exact h
  | notify =>
    intro p hp
    simp only [applyCode, List.mem_append, List.mem_singleton] at hp
    rcases hp with hp | hp
    · exact h p hp
    · subst hp; simp
  | settle c =>
    simp only [applyCode]
    split
    · exact h
    · intro p hp
      simp only [List.mem_append, List.mem_singleton] at hp
      rcases hp with hp | hp
      · exact h p hp
      · subst hp; simp
  | commit rs => intro p hp; simp [applyCode] at hp

/-- **`code_start_never_journaled`** (G1). A background script (call `1`)
    gets its receipt committed at once (`commit [1]`). When it later starts a
    background task of its own, `promote` keys that task's `TaskStarted` on
    call `1` (crates/core/src/execution.rs:1510-1518). No later batch holds the result of call
    `1`, so the fact is never journaled, whatever else happens. After a restart
    the task is unknown: not reattached, not reported lost. -/
theorem code_start_never_journaled (more : List Act) (h : NoLaterResult 1 more) :
    (run applyCode (run applyCode {} [.commit [1], .promote (some 1)]) more).start
        = .waiting (some 1) ∧
    Kind.started ∉ (run applyCode (run applyCode {} [.commit [1], .promote (some 1)]) more).journal := by
  let P : Q → Prop := fun q =>
    q.start = .waiting (some 1) ∧ Kind.started ∉ q.journal ∧ HeldOk q
  have base : P (run applyCode {} [.commit [1], .promote (some 1)]) := by
    refine ⟨by decide, by decide, ?_⟩
    intro p hp
    have : (run applyCode {} [.commit [1], .promote (some 1)]).held = [] := by decide
    rw [this] at hp
    simp at hp
  have step : ∀ (q : Q) (a : Act), (∀ rs, a = .commit rs → rs.contains 1 = false) →
      P q → P (applyCode q a) := by
    intro q a ha ⟨hs, hj, hh⟩
    refine ⟨?_, ?_, heldOk_code q a hh⟩
    · cases a with
      | promote key => simp [applyCode, hs]
      | notify => simp [applyCode, hs]
      | settle c => simp only [applyCode]; split <;> simp [hs]
      | commit rs =>
        have h1 := ha rs rfl
        simp only [applyCode, hs, keyOk, h1, Bool.false_eq_true, ite_false]
    · cases a with
      | promote key => simp only [applyCode]; split <;> simpa using hj
      | notify => simpa [applyCode] using hj
      | settle c => simp only [applyCode]; split <;> simpa using hj
      | commit rs =>
        have h1 := ha rs rfl
        simp only [applyCode, hs, keyOk, h1, Bool.false_eq_true, ite_false, List.append_nil,
          List.mem_append, List.mem_map, not_or]
        refine ⟨hj, ?_⟩
        rintro ⟨p, hp, e⟩
        exact hh p hp e
  have := invariant_run_of applyCode P (fun a => ∀ rs, a = .commit rs → rs.contains 1 = false)
    step more _ (fun a ha rs e => h a ha rs e) base
  exact ⟨this.1, this.2.1⟩

/-- **`code_spool_removed_before_result`** (G3). The task's `TaskStarted` is
    journaled (`commit [0]`). Then one response with calls `4` and `5`, where
    call `5` collects the task (`settle (some 5)`). The batch of call `4`
    journals the `TaskSettled` and removes the spool, while the collected
    output exists only in the result of call `5`, not yet committed: a crash
    here loses the output of a command that had finished. -/
theorem code_spool_removed_before_result :
    let q := run applyCode {} [.promote none, .commit [0], .settle (some 5), .commit [4]]
    q.spoolGone = true ∧ q.committed.contains 5 = false := by
  decide

/-! ## The repaired queue -/

/-- Proof-side: the longest prefix of held facts whose justifying call is committed
    (`Tasks::take_facts`). -/
def releasable (calls : List Nat) : List (Option Nat × Kind) → List (Option Nat × Kind)
  | [] => []
  | p :: rest => if keyOk calls p.1 then p :: releasable calls rest else []

/-- Proof-side: what stays queued in `Tasks::take_facts`. -/
def remaining (calls : List Nat) : List (Option Nat × Kind) → List (Option Nat × Kind)
  | [] => []
  | p :: rest => if keyOk calls p.1 then remaining calls rest else p :: rest

/-- The implemented queue (`Tasks::promote` and `Tasks::take_facts`;
    their predecessors at the pinned revision are at
    `crates/core/src/task.rs:1444-1491` and `crates/core/src/task.rs:928-939`):
    1. a `TaskStarted` whose receipt's call is already committed waits for no
       call (`promote`);
    2. a task's other facts are released only once its `TaskStarted` is, in
       the same batch or an earlier one;
    3. a `TaskSettled` produced by a collecting call is released, and the
       spool removed, only with or after that call's result. -/
def applyFixed (q : Q) : Act → Q
  | .promote key =>
    if q.start = .none then
      { q with start := .waiting (if keyOk q.committed key then none else key) }
    else q
  | .notify => { q with held := q.held ++ [(none, .notified)] }
  | .settle c =>
    if q.settled then q
    else { q with held := q.held ++ [(c, .settled)], gate := c, settled := true }
  | .commit rs =>
    let calls := q.committed ++ rs
    let now : Bool := match q.start with
      | .waiting k => keyOk calls k
      | _ => false
    let start := if now then Start.journaled else q.start
    let out := if start = .journaled then releasable calls q.held else []
    { q with
      start := start,
      journal := q.journal ++ (if now then [.started] else []) ++ out.map (·.2),
      spoolGone := q.spoolGone || out.any (·.2 == .settled),
      held := if start = .journaled then remaining calls q.held else q.held,
      committed := calls }

/-- The repaired queue on the three traces. -/
theorem fixed_on_g2 :
    (run applyFixed {} [.promote (some 2), .settle (some 2), .commit [1], .commit [2]]).journal =
      [.started, .settled] := by
  decide

theorem fixed_on_g1 :
    (run applyFixed {} [.commit [1], .promote (some 1), .commit []]).journal = [.started] := by
  decide

theorem fixed_on_g3 :
    (run applyFixed {} [.promote none, .commit [0], .settle (some 5), .commit [4]]).spoolGone = false ∧
    (run applyFixed {} [.promote none, .commit [0], .settle (some 5), .commit [4],
      .commit [5]]).spoolGone = true := by
  decide

theorem keyOk_append (xs ys : List Nat) (k : Option Nat) (h : keyOk xs k = true) :
    keyOk (xs ++ ys) k = true := by
  cases k with
  | none => rfl
  | some c => simp only [keyOk, List.contains_eq_mem, List.mem_append, decide_eq_true_eq] at *
              exact Or.inl h

theorem mem_releasable (calls : List Nat) (l : List (Option Nat × Kind)) :
    ∀ p ∈ releasable calls l, p ∈ l ∧ keyOk calls p.1 = true := by
  induction l with
  | nil => intro p hp; simp [releasable] at hp
  | cons x xs ih =>
    intro p hp
    unfold releasable at hp
    split at hp
    · rename_i hx
      simp only [List.mem_cons] at hp
      rcases hp with hp | hp
      · subst hp; exact ⟨List.mem_cons_self, hx⟩
      · exact ⟨List.mem_cons_of_mem _ (ih p hp).1, (ih p hp).2⟩
    · simp at hp

theorem mem_remaining (calls : List Nat) (l : List (Option Nat × Kind)) :
    ∀ p ∈ remaining calls l, p ∈ l := by
  induction l with
  | nil => intro p hp; simp [remaining] at hp
  | cons x xs ih =>
    intro p hp
    unfold remaining at hp
    split at hp
    · exact List.mem_cons_of_mem _ (ih p hp)
    · exact hp

/-- Proof-side: the invariant of the repaired queue. -/
structure FInv (q : Q) : Prop where
  /-- The journal has nothing of the task before its `TaskStarted`, and that
      fact once. -/
  order : (q.start = .journaled ∧ ∃ rest, q.journal = .started :: rest ∧ Kind.started ∉ rest) ∨
          (q.start ≠ .journaled ∧ q.journal = [])
  held : ∀ p ∈ q.held, p.2 ≠ .started
  /-- A waiting `TaskStarted` waits for a call that is not committed yet. -/
  waits : ∀ c, q.start = .waiting (some c) → q.committed.contains c = false
  /-- Every queued `TaskSettled` names the call that settled the task. -/
  gates : ∀ p ∈ q.held, p.2 = .settled → p.1 = q.gate
  /-- The spool goes only with or after the result of that call. -/
  spool : q.spoolGone = true → keyOk q.committed q.gate = true
  /-- A settle is recorded before its fact is queued. -/
  unsettled : q.settled = false → (q.spoolGone = false ∧ ∀ p ∈ q.held, p.2 ≠ .settled)

theorem finv_init : FInv {} := by
  constructor <;> simp

theorem finv_step (q : Q) (a : Act) (h : FInv q) : FInv (applyFixed q a) := by
  obtain ⟨ho, hh, hw, hg, hs, hu⟩ := h
  cases a with
  | promote key =>
    simp only [applyFixed]
    split
    · rename_i hn
      refine ⟨?_, hh, ?_, hg, hs, hu⟩
      · rcases ho with ⟨h1, _⟩ | ⟨_, h2⟩
        · rw [hn] at h1; exact absurd h1 (by simp)
        · exact Or.inr ⟨by simp, h2⟩
      · intro c hc
        simp only [Start.waiting.injEq] at hc
        split at hc
        · simp at hc
        · rename_i hk
          subst hc
          simpa [keyOk] using hk
    · exact ⟨ho, hh, hw, hg, hs, hu⟩
  | notify =>
    refine ⟨ho, ?_, hw, ?_, hs, ?_⟩
    · intro p hp
      simp only [applyFixed, List.mem_append, List.mem_singleton] at hp
      rcases hp with hp | hp
      · exact hh p hp
      · subst hp; simp
    · intro p hp hk
      simp only [applyFixed, List.mem_append, List.mem_singleton] at hp
      rcases hp with hp | hp
      · exact hg p hp hk
      · subst hp; simp at hk
    · intro hset
      refine ⟨(hu hset).1, ?_⟩
      intro p hp
      simp only [applyFixed, List.mem_append, List.mem_singleton] at hp
      rcases hp with hp | hp
      · exact (hu hset).2 p hp
      · subst hp; simp
  | settle c =>
    simp only [applyFixed]
    split
    · exact ⟨ho, hh, hw, hg, hs, hu⟩
    · rename_i hset
      have hset' : q.settled = false := by simpa using hset
      refine ⟨ho, ?_, hw, ?_, ?_, ?_⟩
      · intro p hp
        simp only [List.mem_append, List.mem_singleton] at hp
        rcases hp with hp | hp
        · exact hh p hp
        · subst hp; simp
      · intro p hp hk
        simp only [List.mem_append, List.mem_singleton] at hp
        rcases hp with hp | hp
        · exact absurd hk ((hu hset').2 p hp)
        · subst hp; rfl
      · intro hsp
        have := (hu hset').1
        simp only [] at hsp
        rw [this] at hsp
        exact absurd hsp (by simp)
      · intro hfalse
        simp at hfalse
  | commit rs =>
    -- name the pieces of the batch
    have key : ∀ (now : Bool) (st : Start) (out keep : List (Option Nat × Kind)),
        (now = true → q.start ≠ .journaled ∧ st = .journaled) →
        (now = false → st = q.start) →
        (st ≠ .journaled → out = []) →
        (∀ p ∈ out, p ∈ q.held ∧ keyOk (q.committed ++ rs) p.1 = true) →
        (∀ p ∈ keep, p ∈ q.held) →
        (∀ c, st = .waiting (some c) → (q.committed ++ rs).contains c = false) →
        FInv { q with start := st,
                      journal := q.journal ++ (if now then [.started] else []) ++ out.map (·.2),
                      spoolGone := q.spoolGone || out.any (·.2 == .settled),
                      held := keep, committed := q.committed ++ rs } := by
      intro now st out keep hnow hnot hout hmem hkeep hwait
      have outNoStart : Kind.started ∉ out.map (·.2) := by
        simp only [List.mem_map, not_exists, not_and]
        intro p hp e
        exact hh p (hmem p hp).1 e
      constructor
      · -- order
        cases now with
        | true =>
          obtain ⟨h1, h2⟩ := hnow rfl
          rcases ho with ⟨h3, _⟩ | ⟨_, h4⟩
          · exact absurd h3 h1
          · refine Or.inl ⟨h2, out.map (·.2), ?_, outNoStart⟩
            simp [h4]
        | false =>
          have hst := hnot rfl
          rcases ho with ⟨h3, rest, h5, h6⟩ | ⟨h3, h4⟩
          · refine Or.inl ⟨by rw [hst]; exact h3, rest ++ out.map (·.2), ?_, ?_⟩
            · simp [h5]
            · simp only [List.mem_append, not_or]
              exact ⟨h6, outNoStart⟩
          · refine Or.inr ⟨by rw [hst]; exact h3, ?_⟩
            have := hout (by rw [hst]; exact h3)
            simp [h4, this]
      · intro p hp; exact hh p (hkeep p hp)
      · exact hwait
      · intro p hp hk; exact hg p (hkeep p hp) hk
      · -- spool
        intro hsp
        simp only [Bool.or_eq_true, List.any_eq_true, beq_iff_eq] at hsp
        rcases hsp with hsp | ⟨p, hp, hk⟩
        · exact keyOk_append _ _ _ (hs hsp)
        · have := (hmem p hp).2
          rw [hg p (hmem p hp).1 hk] at this
          exact this
      · intro hset
        refine ⟨?_, ?_⟩
        · have h1 := (hu hset).1
          have h2 : out.any (·.2 == .settled) = false := by
            simp only [List.any_eq_false, beq_iff_eq]
            intro p hp
            exact (hu hset).2 p (hmem p hp).1
          simp [h1, h2]
        · intro p hp; exact (hu hset).2 p (hkeep p hp)
    -- instantiate with what `applyFixed` computes
    cases hst : q.start with
    | none =>
      have := key false .none [] q.held (by simp) (by simp [hst]) (by simp) (by simp)
        (fun p hp => hp) (by simp)
      simpa [applyFixed, hst] using this
    | journaled =>
      have := key false .journaled (releasable (q.committed ++ rs) q.held)
        (remaining (q.committed ++ rs) q.held) (by simp) (by simp [hst]) (by simp)
        (mem_releasable _ _) (mem_remaining _ _) (by simp)
      simpa [applyFixed, hst] using this
    | waiting k =>
      by_cases hk : keyOk (q.committed ++ rs) k = true
      · have := key true .journaled (releasable (q.committed ++ rs) q.held)
          (remaining (q.committed ++ rs) q.held) (by simp [hst]) (by simp) (by simp)
          (mem_releasable _ _) (mem_remaining _ _) (by simp)
        simpa [applyFixed, hst, hk] using this
      · have hk' : keyOk (q.committed ++ rs) k = false := by simpa using hk
        have := key false (.waiting k) [] q.held (by simp) (by simp [hst]) (by simp) (by simp)
          (fun p hp => hp) (by
            intro c hc
            simp only [Start.waiting.injEq] at hc
            subst hc
            simpa [keyOk] using hk')
        simpa [applyFixed, hst, hk'] using this

theorem finv_run (acts : List Act) : FInv (run applyFixed {} acts) :=
  invariant_run applyFixed FInv finv_step acts {} finv_init

/-- **`fixed_started_first`.** With the repaired queue, a task's journal facts
    begin with its `TaskStarted`, which appears once: no `TaskNotified` or
    `TaskSettled` is ever journaled before it. The journal's fold therefore
    closes every task that was settled. -/
theorem fixed_started_first (acts : List Act) :
    (run applyFixed {} acts).journal = [] ∨
    ∃ rest, (run applyFixed {} acts).journal = .started :: rest ∧ Kind.started ∉ rest := by
  rcases (finv_run acts).order with ⟨_, h⟩ | ⟨_, h⟩
  · exact Or.inr h
  · exact Or.inl h

/-- **`fixed_start_is_released`.** With the repaired queue, a `TaskStarted`
    never waits for a call whose result is already committed, and a batch
    never leaves one behind that waits for no call: the first batch committed
    at or after its receipt journals it. -/
theorem fixed_start_is_released (acts : List Act) :
    (∀ c, (run applyFixed {} acts).start = .waiting (some c) →
      (run applyFixed {} acts).committed.contains c = false) ∧
    (∀ rs, (applyFixed (run applyFixed {} acts) (.commit rs)).start ≠ .waiting none) := by
  refine ⟨(finv_run acts).waits, ?_⟩
  intro rs
  generalize run applyFixed {} acts = q
  cases hst : q.start with
  | none => simp [applyFixed, hst]
  | journaled => simp [applyFixed, hst]
  | waiting k =>
    cases k with
    | none => simp [applyFixed, hst, keyOk]
    | some c =>
      by_cases hk : keyOk (q.committed ++ rs) (some c) = true
      · simp [applyFixed, hst, hk]
      · have hk' : keyOk (q.committed ++ rs) (some c) = false := by simpa using hk
        simp [applyFixed, hst, hk']

/-- **`fixed_spool_after_result`.** With the repaired queue, a task's spool is
    removed only once the result of the call that collected it is committed
    (or when no call did: a cancellation by teardown, a reported loss). -/
theorem fixed_spool_after_result (acts : List Act)
    (h : (run applyFixed {} acts).spoolGone = true) :
    keyOk (run applyFixed {} acts).committed (run applyFixed {} acts).gate = true :=
  (finv_run acts).spool h

end Bruh.Lifecycle.TaskFacts
