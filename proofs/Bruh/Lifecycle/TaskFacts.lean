/-
  Bruh.Lifecycle.TaskFacts — in which batch a task's journal facts ride.

  A background task is recorded in its agent's journal by three facts
  (crates/core/src/durable.rs:78-83): `TaskStarted`, `TaskNotified`,
  `TaskSettled`. The operation table queues them (`promote`, task.rs:1640-1692;
  `take_notification`, task.rs:1733-1765; `Inner::settle`, task.rs:293-319)
  and the agent takes them for its next batch (`Tasks::take_facts`,
  task.rs:1004-1041; `Agent::commit_state`, agent.rs:3401-3485). The model
  describes one task: `take_facts` decides fact by fact and blocks a task's
  later facts behind its earlier ones, so one task's facts are a projection.

  A fact waits for a *result gate* (`ResultGate`,
  crates/core/src/process.rs:68-78): the gate of one invocation of the agent,
  released by the batch that commits that invocation's result. A gate is one
  invocation's, not a call id's: a provider may use an id again. Here a gate
  is a number.

  Proved of the queue as it is (`applyFixed`), for executions in which no
  commit fails:
  * `fixed_started_first` — a task's facts in the journal begin with its
    `TaskStarted`, once (#103);
  * `fixed_start_is_released` — a `TaskStarted` never waits for a result
    that is already committed, and the first batch at or after its receipt
    journals it (#102);
  * `fixed_spool_after_result` — a task's spool goes only with or after the
    result of the call that collected or cancelled it (#114).

  Refuted (`failed_commit_drops_task_facts`): `commit_state` takes the facts
  and releases the gates before it writes the batch (agent.rs:3432, 3463).
  When the write fails the facts are gone: a `TaskStarted` is never
  journaled, a `TaskSettled` neither. #171 fixed it (#167) after the commit
  these citations are of; the model follows with the next move of the pin.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.TaskFacts

open Bruh.Lifecycle

/-- The three task facts (durable.rs:78-83). -/
inductive Kind where
  | started | notified | settled
  deriving DecidableEq, Repr

/-- Where the task's `TaskStarted` is (`Inner::started`, task.rs:265-267). -/
inductive Start where
  /-- Not promoted yet: no receipt was given. -/
  | none
  /-- In `Inner::started` (task.rs:265-267), waiting for the batch that
      releases this gate (`none`: any batch). -/
  | waiting (key : Option Nat)
  | journaled
  /-- Taken by a batch that was not written (agent.rs:3432, 3463). -/
  | dropped
  deriving DecidableEq, Repr

/-- One task's share of the fact queue (`Inner::held` and `Inner::started`,
    task.rs:259-267) and of the journal. -/
structure Q where
  start : Start := .none
  /-- `Task::open_in_journal` (task.rs:100): it has, or its next batch
      carries, a `TaskStarted`, and no `TaskSettled` yet. -/
  openJ : Bool := false
  /-- Its facts in `Inner::held` (task.rs:259-261), oldest first, each with
      the gate it waits for (`Held::gate`, task.rs:323-331). -/
  held : List (Option Nat × Kind) := []
  /-- Gates that are released (`ResultGate::release`, process.rs:71-73):
      `take_facts` releases those of the results its batch holds
      (task.rs:1006-1010). -/
  released : List Nat := []
  /-- Ghost: invocations whose results are in the journal. -/
  results : List Nat := []
  /-- This task's facts in the journal, in journal order. -/
  journal : List Kind := []
  /-- Its spool was removed (`spool::collect_dirs`, agent.rs:3488-3495). -/
  spoolGone : Bool := false
  /-- Ghost: `Inner::settle` queued its `TaskSettled` (it does so once:
      task.rs:297-300). -/
  settled : Bool := false
  /-- Ghost: the gate of the work that settled it, if a call did. -/
  gate : Option Nat := none
  deriving DecidableEq, Repr

/-- What produces a task's facts (task.rs:1640-1692, 1733-1765, 293-319) and
    what commits them (`Agent::commit_state`, agent.rs:3401-3485). -/
inductive Act where
  /-- `promote` queues `TaskStarted` behind the gate of the invocation that
      holds the receipt (task.rs:1662-1683). -/
  | promote (key : Option Nat)
  /-- A task taken back from the journal after a restart is open in it from
      the start (`Tasks::reattach`, task.rs:862-882): its `TaskStarted` is
      there already. -/
  | reattach
  /-- `take_notification` queues `TaskNotified` (task.rs:1754-1762). -/
  | notify
  /-- `Inner::settle` queues `TaskSettled` (task.rs:293-319); `by_` is the
      gate of the invocation that collected or cancelled it, when one did
      and it writes to the task's journal (task.rs:304-307). -/
  | settle (by_ : Option Nat)
  /-- `commit_state` commits a batch holding the results of these
      invocations (agent.rs:3425-3459). A group's results are committed one
      by one as its calls return (agent.rs:2336-2338), so `results` is one
      result or none. The model allows any list. -/
  | commit (results : List Nat)
  /-- The same, and the write fails (`commit_records`, agent.rs:3647-3674):
      `take_facts` has already run. -/
  | commitFail (results : List Nat)
  deriving DecidableEq, Repr

/-- The gate `key` is released (no gate: always): `ready` in `take_facts`
    (task.rs:1015-1017). -/
def keyOk (calls : List Nat) : Option Nat → Bool
  | none => true
  | some c => calls.contains c

/-- The fold of `Durable::apply` for one task (durable.rs:196-212): open after
    `TaskStarted`, closed by `TaskSettled`. -/
def foldOpen : Bool → List Kind → Bool
  | o, [] => o
  | _, .started :: ks => foldOpen true ks
  | o, .notified :: ks => foldOpen o ks
  | _, .settled :: ks => foldOpen false ks

/-! ## The queue -/

/-- The facts `take_facts` releases (task.rs:1034-1042): the longest prefix
    of a task's held facts whose gates are released. -/
def releasable (calls : List Nat) : List (Option Nat × Kind) → List (Option Nat × Kind)
  | [] => []
  | p :: rest => if keyOk calls p.1 then p :: releasable calls rest else []

/-- The facts `take_facts` pushes back (task.rs:1034-1042): from the first
    one whose gate is not released. -/
def remaining (calls : List Nat) : List (Option Nat × Kind) → List (Option Nat × Kind)
  | [] => []
  | p :: rest => if keyOk calls p.1 then remaining calls rest else p :: rest

/-- What `take_facts` does to one task's share for a batch that releases
    `rs` (task.rs:1004-1041): the released gates, where its `TaskStarted` is
    now, whether it goes with this batch, the facts that go and the ones that
    stay. A task whose `TaskStarted` still waits releases nothing
    (task.rs:1020-1025), and a fact that waits holds back the task's later
    ones (task.rs:1034-1042). -/
def take (q : Q) (rs : List Nat) :
    List Nat × Bool × List (Option Nat × Kind) × List (Option Nat × Kind) :=
  let calls := q.released ++ rs
  let now : Bool := match q.start with
    | .waiting k => keyOk calls k
    | _ => false
  let blocked : Bool := match q.start with
    | .waiting _ => !now
    | _ => false
  (calls, now, if blocked then [] else releasable calls q.held,
    if blocked then q.held else remaining calls q.held)

/-- The queue and the agent's commits, one case per step of `Act`:
    `promote` (task.rs:1640-1692), `take_notification` (task.rs:1733-1765),
    `Inner::settle` (task.rs:293-319), `take_facts` (task.rs:1004-1041) inside
    `commit_state` (agent.rs:3401-3485). The batch is the results, then the
    `TaskStarted` facts, then the others in queue order (agent.rs:3442-3458);
    the spools of the settled tasks it journals are removed right after
    (agent.rs:3488-3495). -/
def applyFixed (q : Q) : Act → Q
  | .promote key =>
    if q.start = .none then
      { q with start := .waiting (if keyOk q.released key then none else key), openJ := true }
    else q
  | .reattach =>
    if q.start = .none ∧ q.journal = [] then
      { q with start := .journaled, openJ := true, journal := [.started] }
    else q
  | .notify => if q.openJ then { q with held := q.held ++ [(none, .notified)] } else q
  | .settle c =>
    if !q.openJ then q
    else { q with held := q.held ++ [(c, .settled)], gate := c, settled := true, openJ := false }
  | .commit rs =>
    let (calls, now, out, keep) := take q rs
    { q with
      start := if now then .journaled else q.start,
      journal := q.journal ++ (if now then [.started] else []) ++ out.map (·.2),
      spoolGone := q.spoolGone || out.any (·.2 == .settled),
      held := keep,
      released := calls,
      results := q.results ++ rs }
  | .commitFail rs =>
    let (calls, now, _, keep) := take q rs
    { q with start := if now then .dropped else q.start, held := keep, released := calls }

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

/-- Proof-side: no commit of the execution fails. -/
def NoFailedCommit (acts : List Act) : Prop := ∀ a ∈ acts, ∀ rs, a ≠ .commitFail rs

/-- Proof-side: what `open_in_journal` implies. -/
structure Open (q : Q) : Prop where
  fresh : q.start = .none → q.settled = false ∧ q.openJ = false ∧ q.held = []
  unsettled : q.openJ = true → q.settled = false

theorem open_step (q : Q) (a : Act) (h : Open q) : Open (applyFixed q a) := by
  obtain ⟨h1, h2⟩ := h
  cases a with
  | promote key => simp only [applyFixed]; split <;> constructor <;> grind
  | reattach => simp only [applyFixed]; split <;> constructor <;> grind
  | notify => simp only [applyFixed]; split <;> constructor <;> grind
  | settle c => simp only [applyFixed]; split <;> constructor <;> grind
  | commit rs =>
    cases hst : q.start <;> constructor <;>
      simp_all [applyFixed, take, remaining, releasable] <;> grind
  | commitFail rs =>
    cases hst : q.start <;> constructor <;>
      simp_all [applyFixed, take, remaining, releasable] <;> grind

/-- Proof-side: the invariant of the queue while no commit fails. -/
structure FInv (q : Q) : Prop where
  /-- The journal has nothing of the task before its `TaskStarted`, and that
      fact once. -/
  order : (q.start = .journaled ∧ ∃ rest, q.journal = .started :: rest ∧ Kind.started ∉ rest) ∨
          (q.start ≠ .journaled ∧ q.journal = [])
  held : ∀ p ∈ q.held, p.2 ≠ .started
  /-- A waiting `TaskStarted` waits for a gate that is not released yet. -/
  waits : ∀ c, q.start = .waiting (some c) → q.released.contains c = false
  /-- Every queued `TaskSettled` names the gate of what settled the task. -/
  gates : ∀ p ∈ q.held, p.2 = .settled → p.1 = q.gate
  /-- The spool goes only with or after the release of that gate. -/
  spool : q.spoolGone = true → keyOk q.released q.gate = true
  /-- A settle is recorded before its fact is queued. -/
  unsettled : q.settled = false → (q.spoolGone = false ∧ ∀ p ∈ q.held, p.2 ≠ .settled)

theorem finv_init : FInv {} := by
  constructor <;> simp

theorem finv_step (q : Q) (a : Act) (hne : ∀ rs, a ≠ .commitFail rs) (hop : Open q)
    (hnd : q.start ≠ .dropped) (h : FInv q) : FInv (applyFixed q a) := by
  obtain ⟨ho, hh, hw, hg, hs, hu⟩ := h
  cases a with
  | commitFail rs => exact absurd rfl (hne rs)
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
  | reattach =>
    simp only [applyFixed]
    split
    · exact ⟨Or.inl ⟨rfl, [], rfl, by simp⟩, hh, by simp, hg, hs, hu⟩
    · exact ⟨ho, hh, hw, hg, hs, hu⟩
  | notify =>
    simp only [applyFixed]
    split
    · refine ⟨ho, ?_, hw, ?_, hs, ?_⟩
      · intro p hp
        simp only [List.mem_append, List.mem_singleton] at hp
        rcases hp with hp | hp
        · exact hh p hp
        · subst hp; simp
      · intro p hp hk
        simp only [List.mem_append, List.mem_singleton] at hp
        rcases hp with hp | hp
        · exact hg p hp hk
        · subst hp; simp at hk
      · intro hset
        refine ⟨(hu hset).1, ?_⟩
        intro p hp
        simp only [List.mem_append, List.mem_singleton] at hp
        rcases hp with hp | hp
        · exact (hu hset).2 p hp
        · subst hp; simp
    · exact ⟨ho, hh, hw, hg, hs, hu⟩
  | settle c =>
    simp only [applyFixed]
    split
    · exact ⟨ho, hh, hw, hg, hs, hu⟩
    · rename_i hopen
      have hset' : q.settled = false := hop.unsettled (by simpa using hopen)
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
        (∀ p ∈ out, p ∈ q.held ∧ keyOk (q.released ++ rs) p.1 = true) →
        (∀ p ∈ keep, p ∈ q.held) →
        (∀ c, st = .waiting (some c) → (q.released ++ rs).contains c = false) →
        FInv { q with start := st,
                      journal := q.journal ++ (if now then [.started] else []) ++ out.map (·.2),
                      spoolGone := q.spoolGone || out.any (·.2 == .settled),
                      held := keep, released := q.released ++ rs, results := q.results ++ rs } := by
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
    -- instantiate with what `take` computes
    cases hst : q.start with
    | none =>
      have hheld := (hop.fresh hst).2.2
      have := key false .none [] [] (by simp) (by simp [hst]) (by simp) (by simp)
        (by simp) (by simp)
      simpa [applyFixed, take, hst, hheld, remaining, releasable] using this
    | dropped => exact absurd hst hnd
    | journaled =>
      have := key false .journaled (releasable (q.released ++ rs) q.held)
        (remaining (q.released ++ rs) q.held) (by simp) (by simp [hst]) (by simp)
        (mem_releasable _ _) (mem_remaining _ _) (by simp)
      simpa [applyFixed, take, hst] using this
    | waiting k =>
      by_cases hk : keyOk (q.released ++ rs) k = true
      · have := key true .journaled (releasable (q.released ++ rs) q.held)
          (remaining (q.released ++ rs) q.held) (by simp [hst]) (by simp) (by simp)
          (mem_releasable _ _) (mem_remaining _ _) (by simp)
        simpa [applyFixed, take, hst, hk] using this
      · have hk' : keyOk (q.released ++ rs) k = false := by simpa using hk
        have := key false (.waiting k) [] q.held (by simp) (by simp [hst]) (by simp) (by simp)
          (fun p hp => hp) (by
            intro c hc
            simp only [Start.waiting.injEq] at hc
            subst hc
            simpa [keyOk] using hk')
        simpa [applyFixed, take, hst, hk'] using this

/-- Proof-side: what holds of every execution without a failed commit. -/
def Good (q : Q) : Prop := FInv q ∧ Open q ∧ q.released = q.results ∧ q.start ≠ .dropped

theorem good_run (acts : List Act) (h : NoFailedCommit acts) : Good (run applyFixed {} acts) :=
  invariant_run_of applyFixed Good (fun a => ∀ rs, a ≠ .commitFail rs)
    (by
      intro q a hne ⟨hf, hop, hr, hd⟩
      refine ⟨finv_step q a hne hop hd hf, open_step q a hop, ?_, ?_⟩
      · cases a with
        | commitFail rs => exact absurd rfl (hne rs)
        | promote key => simp only [applyFixed]; split <;> exact hr
        | reattach => simp only [applyFixed]; split <;> exact hr
        | notify => simp only [applyFixed]; split <;> exact hr
        | settle c => simp only [applyFixed]; split <;> exact hr
        | commit rs => simp [applyFixed, take, hr]
      · cases a with
        | commitFail rs => exact absurd rfl (hne rs)
        | promote key => simp only [applyFixed]; split <;> simp_all
        | reattach => simp only [applyFixed]; split <;> simp_all
        | notify => simp only [applyFixed]; split <;> exact hd
        | settle c => simp only [applyFixed]; split <;> exact hd
        | commit rs => cases hst : q.start <;> simp_all [applyFixed, take] <;> grind)
    acts {} h ⟨finv_init, ⟨by simp, by simp⟩, rfl, by simp⟩

/-- The queue on the three executions that the queue before #145 got wrong
    (#103, #102, #114). -/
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

/-- **`fixed_started_first`.** While no commit fails, a task's journal facts
    begin with its `TaskStarted`, which appears once: no `TaskNotified` or
    `TaskSettled` is ever journaled before it. The journal's fold therefore
    closes every task that was settled. -/
theorem fixed_started_first (acts : List Act) (h : NoFailedCommit acts) :
    (run applyFixed {} acts).journal = [] ∨
    ∃ rest, (run applyFixed {} acts).journal = .started :: rest ∧ Kind.started ∉ rest := by
  rcases (good_run acts h).1.order with ⟨_, h⟩ | ⟨_, h⟩
  · exact Or.inr h
  · exact Or.inl h

/-- **`fixed_start_is_released`.** While no commit fails, a `TaskStarted`
    never waits for a gate that is already released, and a batch never leaves
    one behind that waits for no gate: the first batch committed at or after
    its receipt journals it. -/
theorem fixed_start_is_released (acts : List Act) (h : NoFailedCommit acts) :
    (∀ c, (run applyFixed {} acts).start = .waiting (some c) →
      (run applyFixed {} acts).released.contains c = false) ∧
    (∀ rs, (applyFixed (run applyFixed {} acts) (.commit rs)).start ≠ .waiting none) := by
  refine ⟨(good_run acts h).1.waits, ?_⟩
  intro rs
  generalize run applyFixed {} acts = q
  cases hst : q.start with
  | none => simp [applyFixed, take, hst]
  | journaled => simp [applyFixed, take, hst]
  | dropped => simp [applyFixed, take, hst]
  | waiting k =>
    cases k with
    | none => simp [applyFixed, take, hst, keyOk]
    | some c =>
      by_cases hk : keyOk (q.released ++ rs) (some c) = true
      · simp [applyFixed, take, hst, hk]
      · have hk' : keyOk (q.released ++ rs) (some c) = false := by simpa using hk
        simp [applyFixed, take, hst, hk']

/-- **`fixed_spool_after_result`.** While no commit fails, a task's spool is
    removed only once the result of the invocation that collected or
    cancelled it is in the journal (or when none did: a cancellation by
    teardown, a reported loss). -/
theorem fixed_spool_after_result (acts : List Act) (h : NoFailedCommit acts)
    (hs : (run applyFixed {} acts).spoolGone = true) :
    keyOk (run applyFixed {} acts).results (run applyFixed {} acts).gate = true := by
  have g := good_run acts h
  rw [← g.2.2.1]
  exact g.1.spool hs

/-- **`failed_commit_drops_task_facts`.** `commit_state` takes the facts out
    of the queue, and releases the gates of the batch's results, before it
    writes the batch (agent.rs:3432, 3463). When the write fails nothing puts
    them back.

    First execution: a task is promoted and the batch that takes its
    `TaskStarted` fails. Later the task is cancelled; its `TaskSettled` is
    journaled with no `TaskStarted` before it, and had the host exited
    before that, the journal would not know the task at all.

    Second: the batch that should journal a collected task's `TaskSettled`
    fails, and the retry of the same result finds nothing queued. The
    journal's fold keeps the task open: a restart reports a task as lost
    whose result the model already has. -/
theorem failed_commit_drops_task_facts :
    (run applyFixed {} [.promote none, .commitFail [], .commit [], .settle none,
      .commit []]).journal = [.settled] ∧
    (run applyFixed {} [.promote none, .commit [], .settle (some 5), .commitFail [5],
      .commit [5]]).journal = [.started] ∧
    foldOpen false (run applyFixed {} [.promote none, .commit [], .settle (some 5),
      .commitFail [5], .commit [5]]).journal = true := by
  decide

end Bruh.Lifecycle.TaskFacts
