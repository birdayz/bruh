/-
# What a resumed turn is waiting for

A live agent keeps its phase in memory (`State::phase`). A resumed one derives
it from history (`State::recovered`). This module shows the two agree after
every ordinary transition, so a turn that is continued is continued from the
phase it was cut off in, and lists the transitions where they do not.

Code modelled:

* `crates/core/src/state.rs:24-35`    `Phase`
* `crates/core/src/state.rs:230-250`  `State::recovered`
* `crates/core/src/state.rs:313-344`  `accept_input`, `accept_unowed_input`
* `crates/core/src/state.rs:353-368`  `provider_returned`
* `crates/core/src/state.rs:384-394`  `provider_silent`
* `crates/core/src/state.rs:410-429`  `tool_finished`
* `crates/core/src/state.rs:452-470`  `State::pending`
-/
import Bruh.Durable.Fold

namespace Bruh.Durable.Phase

/-- A history item, as far as the phase depends on it (`Item`,
`crates/core/src/item.rs`): a user-role message, an assistant message, a
reasoning item, a tool call, a tool result. (`crates/core/src/item.rs:273`). -/
inductive Item where
  | user | asst | reasoning
  | call (c : Id)
  | result (c : Id)
  deriving DecidableEq

/-- Models `Phase` (`crates/core/src/state.rs:24-35`) without `CheckingStop`. -/
inductive Phase where
  | idle | awaiting | running
  deriving DecidableEq

/-- Models the loop of `State::pending` (`crates/core/src/state.rs:452-470`): a call opens,
a result closes the earliest open call with its id. -/
def pendingFrom : List Id → List Item → List Id
  | op, [] => op
  | op, .call c :: is => pendingFrom (op ++ [c]) is
  | op, .result c :: is => pendingFrom (op.erase c) is
  | op, _ :: is => pendingFrom op is

/-- Models `State::pending` (`crates/core/src/state.rs:452`). -/
def pending (items : List Item) : List Id := pendingFrom [] items

/-- Whether the last item is an assistant message. (`crates/core/src/state.rs:232`). -/
def endsWithAnswer : List Item → Bool
  | [] => false
  | [x] => decide (x = .asst)
  | _ :: y :: ys => endsWithAnswer (y :: ys)

/-- Models `State::recovered` (`crates/core/src/state.rs:230-250`): open calls mean tools are
running; otherwise a non-empty history that does not end in an assistant
message waits on the provider; otherwise the agent is at rest. -/
def recovered (items : List Item) : Phase :=
  if pending items ≠ [] then .running
  else if !items.isEmpty && !endsWithAnswer items then .awaiting
  else .idle

theorem pendingFrom_append (op : List Id) (xs ys : List Item) :
    pendingFrom op (xs ++ ys) = pendingFrom (pendingFrom op xs) ys := by
  induction xs generalizing op with
  | nil => rfl
  | cons x xs ih => cases x <;> simp [pendingFrom, ih]

theorem endsWithAnswer_append (xs ys : List Item) (h : ys ≠ []) :
    endsWithAnswer (xs ++ ys) = endsWithAnswer ys := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases hxy : xs ++ ys with
    | nil => simp_all
    | cons z zs =>
      rw [List.cons_append, hxy, endsWithAnswer, ← hxy, ih]

/-- The live transitions of `State`. (`crates/core/src/state.rs:313`). -/
inductive Live : Phase × List Item → Phase × List Item → Prop
  /-- `accept_input` / `accept_unowed_input` (`crates/core/src/state.rs:313-344`): refused
  while tools run. -/
  | accept (p : Phase) (items : List Item) (h : p ≠ .running) :
      Live (p, items) (.awaiting, items ++ [.user])
  /-- `provider_returned` (`crates/core/src/state.rs:353-368`). The response is not empty, and
  one that leaves no call open ends with an assistant message. -/
  | returned (items resp : List Item) (hne : resp ≠ [])
      (hfinal : pending (items ++ resp) = [] → endsWithAnswer resp = true) :
      Live (.awaiting, items)
        (if pending (items ++ resp) = [] then .idle else .running, items ++ resp)
  /-- `tool_finished` (`crates/core/src/state.rs:410-429`). -/
  | finished (items : List Item) (c : Id) :
      Live (.running, items)
        (if pending (items ++ [.result c]) = [] then .awaiting else .running,
          items ++ [.result c])

/-- Proof-side. Reachable live states, from an empty history at rest. -/
inductive Reach : Phase × List Item → Prop
  | init : Reach (.idle, [])
  | step {a b : Phase × List Item} : Reach a → Live a b → Reach b

/-- **A resumed turn waits for what the live one waited for.** After every
accepted input, provider response and tool result, the phase `State::recovered`
derives from history is the phase the live agent is in. -/
theorem recovered_eq_live {a : Phase × List Item} (h : Reach a) : recovered a.2 = a.1 := by
  induction h with
  | init => simp [recovered, pending, pendingFrom, endsWithAnswer]
  | step _ st ih =>
    cases st with
    | accept p items hp =>
      have hpend : pending items = [] := by
        simp only [recovered] at ih
        by_cases hq : pending items = []
        · exact hq
        · simp [hq] at ih; exact absurd ih.symm hp
      simp [recovered, pending, pendingFrom_append, endsWithAnswer_append]
      simp [pending] at hpend
      simp [hpend, pendingFrom, endsWithAnswer]
    | returned items resp hne hfinal =>
      by_cases hq : pending (items ++ resp) = []
      · have := hfinal hq
        simp [recovered, hq, endsWithAnswer_append _ _ hne, this]
      · simp [recovered, hq]
    | finished items c =>
      by_cases hq : pending (items ++ [.result c]) = []
      · simp [recovered, hq, endsWithAnswer_append, endsWithAnswer]
      · simp [recovered, hq]

/-- Where they differ, 1: a response that leaves no call open and does not end
with an assistant message (only reasoning, say). Live, the agent is at rest and
the turn ends; recovered, it waits on the provider and asks again. -/
theorem reasoning_only_differs :
    recovered [.user, .reasoning] = .awaiting ∧ pending [.user, .reasoning] = [] := by
  simp [recovered, pending, pendingFrom, endsWithAnswer]

/-- Where they differ, 2: `provider_silent` (`crates/core/src/state.rs:384-394`) takes a live
agent from waiting on the provider to rest with nothing appended, when the
input asked for no answer. History still ends with that input, so a recovered
agent waits on the provider: the journal does not say which input asked for
nothing (`crates/core/src/state.rs:202-203`). -/
theorem silent_step_differs (items : List Item) (h : pending items = []) :
    recovered (items ++ [.user]) = .awaiting := by
  simp [recovered, pending, pendingFrom_append, endsWithAnswer_append]
  simp [pending] at h
  simp [h, pendingFrom, endsWithAnswer]

end Bruh.Durable.Phase
