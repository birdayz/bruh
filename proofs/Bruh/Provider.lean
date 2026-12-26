/-
  RetryPolicy and Cost (crates/core/src/retry.rs and crates/core/src/item.rs).
  Count entries into a provider attempt, not network transmissions or bills.
  One admitted `stream_observed` (plus its agent resampling decision): authentication,
  concurrent requests and remote work after cancellation are outside the model.
  Backoff and server deadlines can delay the next attempt but not add one;
  dropping the future during a wait ends the trace there.
-/
namespace Bruh.Provider

/-- `ResponseFailure` absent, downcastable by anyhow (including context), or
    visible only in a standard error source (crates/core/src/retry.rs:252-257). -/
inductive Measurement where
  | absent | direct | source
  deriving DecidableEq

/-- `measured_failure` checks both ways of finding the failure (retry.rs:252-257). -/
def measured (m : Measurement) : Bool := m == .direct || m == .source

/-- Which failure routes yield usage to the agent, main and auxiliary
    (crates/core/src/agent.rs:4138-4145, 3951-3966). -/
def recorded (m : Measurement) : Bool := m == .direct

/-- #204: A failure under a source wrapper stops replay but loses its measurement. -/
theorem source_measurement_lost : measured .source = true ∧ recorded .source = false := by decide

/-- One event accepted by the attempt's private channel, whether received
    in the select or in the final drain (crates/core/src/retry.rs:293-349).
    `effect` = Item, ToolStart or ToolEnd. `delivered` = send to output succeeded.
    An already closed output at attempt entry bypasses the channel (retry.rs:285-292)
    and contributes no accepted events. -/
structure Forward where
  effect : Bool
  delivered : Bool

/-- The sticky flag in `forward` (retry.rs:321-329). -/
def forward (committed : Bool) (e : Forward) : Bool :=
  committed || (e.delivered && e.effect)

/-- All events actually forwarded in this attempt, final drain included
    (retry.rs:294, 337-349). -/
def committed (es : List Forward) : Bool := es.foldl forward false

theorem forwarded_guard (es : List Forward) (b : Bool) :
    es.foldl forward b = true ↔ b = true ∨ ∃ e ∈ es, e.delivered = true ∧ e.effect = true := by
  induction es generalizing b with
  | nil => simp
  | cons e es ih =>
    rw [List.foldl_cons, ih]
    simp [forward, or_assoc]

/-- The first attempt has started. `sent` is `attempts`, `again` is `retried`
    in the current stage (retry.rs:82-91). `done` abstracts return. -/
structure State where
  sent : Nat := 1
  again : Nat := 0
  fallback : Bool := false
  done : Bool := false
  deriving DecidableEq

/-- Result of one attempt (retry.rs:90-138). `retryable` means an Err with
    positive provider classification. `offer` is a fallback description. -/
structure Outcome where
  events : List Forward := []
  measurement : Measurement := .absent
  retryable : Bool := false
  offer : Bool := false

/-- From the result to the next dispatch or return. Count an additional
    attempt only once its wait has completed (retry.rs:87-150). -/
def advance (n : Nat) (s : State) (o : Outcome) : State :=
  if s.done then s
  else if !committed o.events && !measured o.measurement && o.retryable then
    if s.again < n then { s with sent := s.sent + 1, again := s.again + 1 }
    else if n > 0 && !s.fallback && o.offer then
      { s with sent := s.sent + 1, again := 0, fallback := true }
    else { s with done := true }
  else { s with done := true }

/-- Proof-side: returning leaves no later attempt, even on a fallback path. -/
theorem returned (n : Nat) (s : State) (os : List Outcome) (h : s.done = true) :
    os.foldl (advance n) s = s := by
  induction os with
  | nil => rfl
  | cons o os ih => simp [advance, h, ih]

/-- A delivered effect or measured failure blocks all further attempts. -/
theorem replay_barrier (n : Nat) (s : State) (o : Outcome) (rest : List Outcome)
    (h : measured o.measurement = true ∨
      ∃ e ∈ o.events, e.delivered = true ∧ e.effect = true) :
    ((o :: rest).foldl (advance n) s).sent = s.sent := by
  by_cases hd : s.done = true
  · rw [returned _ _ _ hd]
  have block : (!committed o.events && !measured o.measurement && o.retryable) = false := by
    rcases h with hm | he
    · simp [hm]
    · have hc : committed o.events = true := (forwarded_guard _ _).mpr (.inr he)
      simp [hc]
  have finish : advance n s o = { s with done := true } := by simp [advance, hd, block]
  rw [List.foldl_cons, finish, returned _ _ _ rfl]

/-- #197: a ToolStart accepted into the private channel, outer receiver
    closed before the drain. The transient failure is replayed. -/
theorem accepted_effect_replayed :
    (advance 1 {} { events := [⟨true, false⟩], retryable := true }).sent = 2 := by decide

/-- The leaf's measured failure kind (crates/core/src/provider.rs:255-325).
    For this projection the leaf error reaches the agent unchanged. -/
inductive Kind where
  | ordinary | silent | resample | truncated
  deriving DecidableEq

/-- The outer step decision after a failed leaf with no middleware replacement
    (crates/core/src/agent.rs:4129-4130, 2113-2145). `n` is the configured
    budget, `prior` the number of step retries used already. -/
def retryStep (n prior : Nat) (owed : Bool) (k : Kind) : Bool :=
  decide (prior < min n 2) && match k with
    | .ordinary => false
    | .silent => owed
    | .resample | .truncated => true

/-- #197: even an effect received by the outer consumer blocks only the
    inner retry. `stream_observed` returns the failure, not `committed`
    (crates/core/src/retry.rs:90-95, 137); a new step can still run. -/
theorem effect_before_resample :
    let o : Outcome := { events := [⟨true, true⟩], measurement := .direct }
    committed o.events = true ∧ (advance 1 {} o).done = true ∧
    retryStep 1 0 true .silent = true ∧ retryStep 1 0 true .resample = true ∧
    retryStep 1 0 true .truncated = true := by decide

/-- Proof-side: the primary budget is exhausted exactly at the stage switch. -/
def Valid (n : Nat) (s : State) : Prop :=
  s.again ≤ n ∧ (s.fallback = true → 0 < n) ∧
  s.sent = (if s.fallback then n + 1 else 0) + s.again + 1

theorem valid_step (n : Nat) (s : State) (o : Outcome) (h : Valid n s) :
    Valid n (advance n s o) := by
  unfold advance Valid at *
  grind

theorem valid_trace (n : Nat) (s : State) (os : List Outcome) (h : Valid n s) :
    Valid n (os.foldl (advance n) s) := by
  induction os generalizing s with
  | nil => exact h
  | cons o os ih => exact ih _ (valid_step n s o h)

/-- At most two budgets including their initial attempts. With no retries,
    not even the fallback is possible. Validation caps `n` at 100 (retry.rs:34-47). -/
theorem attempts_bounded (n : Nat) (os : List Outcome) :
    let t := os.foldl (advance n) ({} : State)
    t.sent ≤ 2 * (n + 1) ∧ (n = 0 → t.sent = 1) := by
  have h := valid_trace n {} os (by simp [Valid])
  unfold Valid at h
  grind

/-- Proof-side: an unmeasured retryable failure offering fallback. -/
def transient : Outcome := { retryable := true, offer := true }

theorem bound_attained :
    ((List.replicate 12 transient).foldl (advance 5) ({} : State)).sent = 12 := by decide

/-! ## Spend versus context. Only records passed to Cost, not failed attempts
    missing from that input. Token counters saturate at u64::MAX. `steps`
    is modelled before u32 overflow, i.e. for fewer than 2^32 records. -/

/-- Usage and which record operation receives it (crates/core/src/item.rs:367-391, 430-445).
    Reasoning is a subset of output and not added again. -/
structure Sample where
  input : Nat
  cached : Nat
  write : Nat
  output : Nat
  auxiliary : Bool

/-- The u64 limit of each spend field (item.rs:409-419). -/
def cap : Nat := 2^64 - 1

/-- `Usage::fresh_input` (item.rs:393-400). -/
def Sample.fresh (s : Sample) : Nat := s.input - min cap (s.cached + s.write)

/-- `Cost` (item.rs:408-419). -/
structure Cost where
  steps : Nat := 0
  fresh : Nat := 0
  cached : Nat := 0
  write : Nat := 0
  output : Nat := 0
  context : Nat := 0

/-- `Cost::record` and `record_auxiliary` (item.rs:430-445). -/
def record (c : Cost) (s : Sample) : Cost :=
  ⟨c.steps + 1, min cap (c.fresh + s.fresh), min cap (c.cached + s.cached),
   min cap (c.write + s.write), min cap (c.output + s.output),
   if s.auxiliary then c.context else s.input⟩

/-- Proof-side: the result of recording samples, newest first in the list. -/
def cost (xs : List Sample) : Cost := xs.foldr (fun s c => record c s) {}

/-- Proof-side: saturation can be delayed to the end of the sum. -/
theorem sat_add (a b : Nat) : min cap (min cap a + b) = min cap (b + a) := by omega

theorem spend_and_context (xs : List Sample) :
    (cost xs).steps = xs.length ∧
    (cost xs).fresh = min cap (xs.map Sample.fresh).sum ∧
    (cost xs).cached = min cap (xs.map Sample.cached).sum ∧
    (cost xs).write = min cap (xs.map Sample.write).sum ∧
    (cost xs).output = min cap (xs.map Sample.output).sum ∧
    (cost xs).context = ((xs.find? (fun s => !s.auxiliary)).map Sample.input).getD 0 := by
  induction xs with
  | nil => simp [cost]
  | cons x xs ih =>
    obtain ⟨hs, hf, hc, hw, ho, hx⟩ := ih
    have step : cost (x :: xs) = record (cost xs) x := rfl
    cases ha : x.auxiliary <;> simp [step, record, hs, hf, hc, hw, ho, hx, sat_add, ha]

end Bruh.Provider
