/-
# Bruh.Loop.Turn — the turn machine and the safe boundary

Models `crates/core/src/state.rs` (`State`, "the only thing allowed to mutate history") and the
rule of `docs/specs/input.md` "Delivery boundary" / `docs/specs/scheduling.md` "Terms and
invariants": *no ordinary message is inserted between a tool call and its result; no provider
request contains an unanswered call*.

What is modelled
* `Phase` (state.rs:24-36) and the history as a list of items.
* `State::pending` (state.rs:456-474): the open calls, a result closing the earliest open call
  with its id.
* Every transition of `State` that changes phase or history: `accept_unowed_input`
  (state.rs:331-346, used by `accept_input`, `accept_input_from`, `begin_turn`), `begin_work`
  (state.rs:292-298), `provider_returned` (state.rs:355-372), `provider_silent`
  (state.rs:388-398), `tool_finished` (state.rs:414-433), `begin_stop_check` /
  `finish_stop_check` (state.rs:400-410), `interrupt` (state.rs:440-446, 488-510).

What the model hides
* Item payloads; `owed`; cost; model and effort.
* Compaction (`State::replace_history`, state.rs:279-289): it is refused in `RunningTools` and
  `commit_projection` (agent.rs:3753-3787) only commits a history `encode` leaves unchanged. The
  model's history is append-only.
* Recovery (`State::recovered`, state.rs:232-252) starts mid-turn from a journal; the model
  starts from the empty history. (Durable execution is `Bruh.Durable`'s subject.)
* A provider response is assumed to contain assistant items and tool calls only.
-/

namespace Bruh.Loop.Turn

/-- Models `Phase` (crates/core/src/state.rs:24-36). -/
inductive Phase where
  | idle
  | awaitingProvider
  | runningTools
  | checkingStop
  deriving DecidableEq, Repr

/-- Models `Item` (crates/core/src/item.rs:245) up to what the turn machine distinguishes. -/
inductive Item where
  /-- A user-role message: accepted inbox input of any origin. -/
  | user (id : Nat)
  /-- Assistant text or reasoning. -/
  | assistant
  /-- `Item::ToolCall`. -/
  | call (id : Nat)
  /-- `Item::ToolResult`. -/
  | result (id : Nat)
  deriving DecidableEq, Repr

/-- One step of the scan in `State::pending` (state.rs:458-471). -/
def scan (open_ : List Nat) : Item → List Nat
  | .call id => open_ ++ [id]
  | .result id => open_.erase id
  | _ => open_

/-- Models `State::pending` (crates/core/src/state.rs:456-474): every call that never got a
result, oldest first. -/
def pending (items : List Item) : List Nat := items.foldl scan []

theorem pending_append (xs ys : List Item) : pending (xs ++ ys) = ys.foldl scan (pending xs) := by
  simp [pending, List.foldl_append]

/-- Models `State` (crates/core/src/state.rs:88-102): the phase and the conversation. -/
structure St where
  phase : Phase
  items : List Item

/-- Proof-side: a provider response holds assistant items and tool calls only. -/
def IsResponse (resp : List Item) : Prop := ∀ i ∈ resp, i = .assistant ∨ ∃ id, i = .call id

/-- The transitions of `State` (crates/core/src/state.rs:88-102, 279-446). -/
inductive Step : St → St → Prop
  /-- `State::accept_unowed_input` (state.rs:331-346): refused in `RunningTools`. -/
  | acceptInput (s : St) (u : Nat) : s.phase ≠ .runningTools →
      Step s ⟨.awaitingProvider, s.items ++ [.user u]⟩
  /-- `State::begin_work` (state.rs:292-298). -/
  | beginWork (s : St) : s.phase = .idle → Step s ⟨.awaitingProvider, s.items⟩
  /-- `State::provider_returned` (state.rs:355-372). -/
  | providerReturned (s : St) (resp : List Item) : s.phase = .awaitingProvider → IsResponse resp →
      Step s ⟨if pending (s.items ++ resp) = [] then .idle else .runningTools, s.items ++ resp⟩
  /-- `State::provider_silent` (state.rs:388-398). -/
  | providerSilent (s : St) : s.phase = .awaitingProvider → Step s ⟨.idle, s.items⟩
  /-- `State::tool_finished` (state.rs:414-433). -/
  | toolFinished (s : St) (id : Nat) : s.phase = .runningTools →
      Step s ⟨if pending (s.items ++ [.result id]) = [] then .awaitingProvider else .runningTools,
        s.items ++ [.result id]⟩
  /-- `State::begin_stop_check` (state.rs:400-404). -/
  | beginStopCheck (s : St) : s.phase = .idle → Step s ⟨.checkingStop, s.items⟩
  /-- `State::finish_stop_check` (state.rs:406-410). -/
  | finishStopCheck (s : St) : s.phase = .checkingStop → Step s ⟨.idle, s.items⟩
  /-- `State::interrupt` (state.rs:440-446) with `repair_with` (state.rs:488-510): every open
  call gets a synthetic result. Legal in any phase. -/
  | interrupt (s : St) : Step s ⟨.idle, s.items ++ (pending s.items).map .result⟩

/-- Proof-side: reachable from the empty history at rest. -/
inductive Reach : St → Prop
  | init : Reach ⟨.idle, []⟩
  | step {s t : St} : Reach s → Step s t → Reach t

/-- Proof-side: no user item sits between a call and its result. Wherever a user item is in the
history, every call before it had been answered. -/
def NoSplit (items : List Item) : Prop :=
  ∀ pre u post, items = pre ++ .user u :: post → pending pre = []

/-- Answering every open call, oldest first, closes them all (the repair of `interrupt`). -/
theorem repair_closes (open_ : List Nat) : (open_.map Item.result).foldl scan open_ = [] := by
  induction open_ with
  | nil => rfl
  | cons a rest ih => simpa [scan] using ih

theorem noSplit_append_user {items : List Item} (h : NoSplit items) (hp : pending items = []) (u : Nat) :
    NoSplit (items ++ [.user u]) := by
  intro pre v post heq
  rcases List.append_eq_append_iff.mp heq with ⟨a', h1, h2⟩ | ⟨c', h1, h2⟩
  · -- pre = items ++ a'
    cases a' with
    | nil =>
      simp at h1
      rw [h1]
      exact hp
    | cons x xs =>
      simp at h2
  · -- items = pre ++ c'
    cases c' with
    | nil =>
      simp at h1
      rw [← h1]
      exact hp
    | cons x xs =>
      simp at h2
      exact h pre v xs (by rw [h1, h2.1])

theorem noSplit_append_nonuser {items ys : List Item} (h : NoSplit items)
    (hy : ∀ i ∈ ys, ∀ u, i ≠ .user u) : NoSplit (items ++ ys) := by
  intro pre v post heq
  rcases List.append_eq_append_iff.mp heq with ⟨a', h1, h2⟩ | ⟨c', h1, h2⟩
  · -- pre = items ++ a', ys = a' ++ user v :: post
    exact absurd rfl (hy (.user v) (by rw [h2]; simp) v)
  · -- items = pre ++ c', user v :: post = c' ++ ys
    cases c' with
    | nil =>
      simp at h2
      exact absurd rfl (hy (.user v) (by rw [← h2]; simp) v)
    | cons x xs =>
      simp at h2
      exact h pre v xs (by rw [h1, h2.1])

/-- Proof-side: the invariant of the turn machine. -/
structure Inv (s : St) : Prop where
  /-- `State::is_well_formed` (state.rs:480-482) holds in every phase but `RunningTools`. -/
  wellFormed : s.phase ≠ .runningTools → pending s.items = []
  noSplit : NoSplit s.items

theorem step_inv {s t : St} (h : Step s t) (inv : Inv s) : Inv t := by
  cases h with
  | acceptInput u hph =>
    have hp := inv.wellFormed hph
    refine ⟨fun _ => ?_, noSplit_append_user inv.noSplit hp u⟩
    simp [pending_append, hp, scan]
  | beginWork hph => exact ⟨fun _ => inv.wellFormed (by simp [hph]), inv.noSplit⟩
  | providerReturned resp hph hresp =>
    refine ⟨fun hne => ?_, noSplit_append_nonuser inv.noSplit ?_⟩
    · by_cases hpd : pending (s.items ++ resp) = []
      · exact hpd
      · simp [hpd] at hne
    · intro i hi u hu
      rcases hresp i hi with h | ⟨id, h⟩ <;> simp [h] at hu
  | providerSilent hph => exact ⟨fun _ => inv.wellFormed (by simp [hph]), inv.noSplit⟩
  | toolFinished id hph =>
    refine ⟨fun hne => ?_, noSplit_append_nonuser inv.noSplit ?_⟩
    · by_cases hpd : pending (s.items ++ [.result id]) = []
      · exact hpd
      · simp [hpd] at hne
    · intro i hi u hu
      simp at hi
      simp [hi] at hu
  | beginStopCheck hph => exact ⟨fun _ => inv.wellFormed (by simp [hph]), inv.noSplit⟩
  | finishStopCheck hph => exact ⟨fun _ => inv.wellFormed (by simp [hph]), inv.noSplit⟩
  | interrupt =>
    refine ⟨fun _ => ?_, noSplit_append_nonuser inv.noSplit ?_⟩
    · rw [pending_append]
      exact repair_closes _
    · intro i hi u hu
      simp at hi
      rcases hi with ⟨a, _, h⟩
      simp [← h] at hu

/-- The invariant holds in every reachable state. -/
theorem reach_inv {s : St} (h : Reach s) : Inv s := by
  induction h with
  | init => exact ⟨fun _ => rfl, fun pre u post heq => by simp at heq⟩
  | step _ hs ih => exact step_inv hs ih

/-- **Safe boundary.** A provider request is only ever built from a history in which every tool
call has its result. -/
theorem request_history_complete {s : St} (h : Reach s) (hp : s.phase = .awaitingProvider) :
    pending s.items = [] :=
  (reach_inv h).wellFormed (by simp [hp])

/-- **Input only at a boundary.** No accepted input ever splits a tool call from its result:
at the position of every user item in the history all earlier calls were answered. -/
theorem no_input_between_call_and_result {s : St} (h : Reach s) : NoSplit s.items :=
  (reach_inv h).noSplit

/-- Accepting input is only possible when every returned call has been answered. -/
theorem accept_requires_boundary {s t : St} (h : Reach s) {u : Nat}
    (hs : Step s t) (ht : t.items = s.items ++ [.user u]) : pending s.items = [] := by
  cases hs with
  | acceptInput v hph => exact (reach_inv h).wellFormed hph
  | beginWork hph => simp at ht
  | providerReturned resp hph hresp =>
    simp at ht
    have := hresp (.user u) (by rw [ht]; simp)
    rcases this with h | ⟨id, h⟩ <;> simp at h
  | providerSilent hph => simp at ht
  | toolFinished id hph => simp at ht
  | beginStopCheck hph => simp at ht
  | finishStopCheck hph => simp at ht
  | interrupt =>
    have hm : Item.user u ∈ (pending s.items).map Item.result := by
      have := List.append_cancel_left ht
      rw [this]; simp
    simp at hm

end Bruh.Loop.Turn
