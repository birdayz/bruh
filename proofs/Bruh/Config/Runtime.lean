import Bruh.Config.Basic

/-!
# A managed configuration section: acceptance, construction, publication

Model of one managed section's task (`crates/config/src/runtime.rs:153-252`,
`Runtime::register`) running against the configuration hub
(`crates/config/src/hub.rs:387-417`, `apply`) and the runtime's `desired` watch
(`config/src/runtime.rs:96`, forwarded by `attach` at `config/src/runtime.rs:395-440`).

Abstraction:

* `S` is the section's typed settings, i.e. the result of the registered
  selector (`select`, config/src/runtime.rs:156). The hub is seen only through that
  selector: `hub` is `select(current.value)`. Two accepted snapshots may have
  the same section value (an unrelated edit).
* A build (`prepare`, config/src/runtime.rs:472-482) is one opaque step that ends in
  success or failure; the 30 s deadline (config/src/runtime.rs:16) and a factory panic are
  both "failure".
* The final check and the swap happen under the hub's acceptance lock
  (config/src/runtime.rs:213-218 calls `ConfigHandle::with_current`, config/src/hub.rs:167-169; the hub
  replaces `current` under the same mutex, config/src/hub.rs:405-416), so `built*` is one
  atomic step that reads `hub`.
* The generations a publication retires are the subject of
  `Bruh.Config.Managed`; here a publication is just "the slot now holds a
  generation built from these settings".
-/

namespace Bruh.Config.Runtime

open Bruh.Config (upd upd_same upd_other)

/-- The hub (`config/src/hub.rs:124-130`), the `desired` watch
(`config/src/runtime.rs:96`), one section task (`config/src/runtime.rs:175-249`)
and its `Managed` slot. -/
structure State (S : Type) where
  /-- `select(current.value)`: this section in the latest accepted snapshot
  (config/src/hub.rs:155, 405-416). -/
  hub : S
  /-- `current.revision` (config/src/hub.rs:126, 410). -/
  hubRev : Nat
  /-- Ghost: this section's value in every accepted revision. -/
  hist : Nat → S
  /-- The section of the value last sent on the `desired` watch (config/src/runtime.rs:96,
  409-412, 421-423). -/
  seen : S
  /-- Its revision (`Desired.revision`, config/src/runtime.rs:64). -/
  seenRev : Nat
  /-- The section task's receiver has a value it has not observed yet
  (`updates.changed()` is ready, config/src/runtime.rs:186-188). -/
  unseen : Bool
  /-- Task local `active`: the settings it believes are published (config/src/runtime.rs:176). -/
  active : S
  /-- Task local `selected`: the settings it last decided on (config/src/runtime.rs:177). -/
  selected : S
  /-- Task local `failure.is_some()` (config/src/runtime.rs:178). -/
  failure : Bool
  /-- A construction in flight: the settings it is for and the revision the
  task observed (config/src/runtime.rs:188-205). -/
  building : Option (S × Nat)
  /-- The settings the generation in the `Managed` slot was built from. -/
  published : S
  /-- Number of `publisher.replace` calls (config/src/runtime.rs:211). -/
  gens : Nat
  /-- Built candidates retired without ever being published (config/src/runtime.rs:219-225). -/
  discarded : Nat
  /-- `Applied.revision` (config/src/runtime.rs:68-71), what `Runtime::settle` waits on
  (config/src/runtime.rs:444-461). -/
  ackRev : Nat
  /-- `Applied.error.is_some()`. -/
  ackErr : Bool

variable {S : Type}

/-- The hub accepts a snapshot whose section is `v` (config/src/hub.rs:405-416). `v` may
equal the current section: the hub compares whole configurations, the task
compares sections. -/
def accept (s : State S) (v : S) : State S :=
  { s with hub := v, hubRev := s.hubRev + 1, hist := upd s.hist (s.hubRev + 1) v }

/-- Steps of the runtime itself: the forwarder (`config/src/runtime.rs:415-438`)
and the section task (`config/src/runtime.rs:180-244`). -/
inductive Task : State S → State S → Prop where
  /-- The forwarder copies the hub's current snapshot into the `desired` watch
  (config/src/runtime.rs:409-412 at attach, config/src/runtime.rs:419-423 afterwards). A watch keeps
  only the latest value, so revisions may be skipped. -/
  | forward {s : State S} (h : s.seenRev ≠ s.hubRev) :
      Task s { s with seen := s.hub, seenRev := s.hubRev, unseen := true }
  /-- `next == selected` (config/src/runtime.rs:190-193): nothing to do, also when
  `selected` is the settings that failed. -/
  | observeSame {s : State S} (hu : s.unseen = true) (hb : s.building = none)
      (h : s.seen = s.selected) :
      Task s { s with unseen := false, ackRev := s.seenRev, ackErr := s.failure }
  /-- `next == active` (config/src/runtime.rs:194-199): back to the published settings. -/
  | observeRevert {s : State S} (hu : s.unseen = true) (hb : s.building = none)
      (h1 : s.seen ≠ s.selected) (h2 : s.seen = s.active) :
      Task s { s with
        unseen := false, selected := s.seen, failure := false
        ackRev := s.seenRev, ackErr := false }
  /-- Otherwise start constructing a replacement (config/src/runtime.rs:200-205). -/
  | observeBuild {s : State S} (hu : s.unseen = true) (hb : s.building = none)
      (h1 : s.seen ≠ s.selected) (h2 : s.seen ≠ s.active) :
      Task s { s with unseen := false, building := some (s.seen, s.seenRev) }
  /-- The construction ended (`ok` or not) but the hub has moved on:
  `select(latest) != next` (config/src/runtime.rs:210). Nothing is published, nothing is
  acknowledged, a built candidate is retired (config/src/runtime.rs:219-225). -/
  | builtStale {s : State S} {next : S} {rev : Nat} (ok : Bool)
      (hb : s.building = some (next, rev)) (h : s.hub ≠ next) :
      Task s { s with building := none, discarded := s.discarded + (if ok then 1 else 0) }
  /-- The construction succeeded and its settings are still the hub's:
  `publisher.replace` (config/src/runtime.rs:211, 226-234, 241). -/
  | builtPublish {s : State S} {next : S} {rev : Nat}
      (hb : s.building = some (next, rev)) (h : s.hub = next) :
      Task s { s with
        building := none, published := next, active := next, selected := next
        failure := false, gens := s.gens + 1, ackRev := rev, ackErr := false }
  /-- The construction failed for settings that are still the hub's
  (config/src/runtime.rs:235-241): remember them, keep the active generation. -/
  | builtFail {s : State S} {next : S} {rev : Nat}
      (hb : s.building = some (next, rev)) (h : s.hub = next) :
      Task s { s with
        building := none, selected := next, failure := true
        ackRev := rev, ackErr := true }

/-- One step of the whole system: the hub accepts a snapshot
(`config/src/hub.rs:405-416`) or the runtime moves. -/
inductive Step : State S → State S → Prop where
  | env {s : State S} (v : S) : Step s (accept s v)
  | task {s s' : State S} : Task s s' → Step s s'

/-- After `Runtime::register` (config/src/runtime.rs:163-178) and before `attach`: the slot
holds the generation built from the startup settings, the task has seen nothing,
and the hub is at some revision `≥ 1` (config/src/hub.rs:217) with any value. -/
structure Init (s : State S) : Prop where
  hub_pos : 1 ≤ s.hubRev
  hist_hub : s.hist s.hubRev = s.hub
  seen0 : s.seenRev = 0
  unseen0 : s.unseen = false
  active0 : s.active = s.published
  selected0 : s.selected = s.published
  failure0 : s.failure = false
  building0 : s.building = none
  ack0 : s.ackRev = 0
  ackErr0 : s.ackErr = false

/-- Proof-side: states reachable from an `Init` state. -/
inductive Reachable : State S → Prop where
  | init {s : State S} : Init s → Reachable s
  | step {s s' : State S} : Reachable s → Step s s' → Reachable s'

/-- Nothing is pending anywhere: the watch carries the hub's revision, the task
has observed it, and no construction is in flight. This is the state
`Runtime::settle` waits for (config/src/runtime.rs:444-461). -/
def Quiescent (s : State S) : Prop :=
  s.seenRev = s.hubRev ∧ s.unseen = false ∧ s.building = none

/-- Proof-side: the inductive invariant. -/
structure Inv (s : State S) : Prop where
  hub_pos : 1 ≤ s.hubRev
  seen_le : s.seenRev ≤ s.hubRev
  hist_hub : s.hist s.hubRev = s.hub
  seen_hist : 0 < s.seenRev → s.seen = s.hist s.seenRev
  unseen_pos : s.unseen = true → 0 < s.seenRev
  /-- The task's `active` is what is actually in the slot. -/
  active_pub : s.active = s.published
  fail_sel : s.failure = false → s.selected = s.active
  ack_fail : s.ackErr = s.failure
  build_inv : ∀ next rev, s.building = some (next, rev) →
    0 < rev ∧ rev ≤ s.seenRev ∧ (s.unseen = true ∨ (rev = s.seenRev ∧ next = s.seen))
  quiet : Quiescent s → s.selected = s.hub ∧ s.ackRev = s.hubRev
  ack_le : s.ackRev ≤ s.seenRev
  ack_sound : s.ackErr = false → 0 < s.ackRev →
    ∃ q, s.ackRev ≤ q ∧ q ≤ s.hubRev ∧ s.published = s.hist q

theorem inv_init {s : State S} (h : Init s) : Inv s := by
  refine ⟨h.hub_pos, ?_, h.hist_hub, ?_, ?_, h.active0, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [h.seen0]; exact Nat.zero_le _
  · intro hp; rw [h.seen0] at hp; exact absurd hp (Nat.lt_irrefl 0)
  · intro hu; rw [h.unseen0] at hu; cases hu
  · intro _; rw [h.selected0, h.active0]
  · rw [h.ackErr0, h.failure0]
  · intro next rev hb; rw [h.building0] at hb; cases hb
  · intro hq
    have h1 := hq.1
    have h2 := h.hub_pos
    rw [h.seen0] at h1
    omega
  · rw [h.ack0]; exact Nat.zero_le _
  · intro _ hp; rw [h.ack0] at hp; exact absurd hp (Nat.lt_irrefl 0)

theorem inv_accept {s : State S} (hi : Inv s) (v : S) : Inv (accept s v) := by
  have hpos := hi.hub_pos
  have hle := hi.seen_le
  refine ⟨?_, ?_, ?_, ?_, hi.unseen_pos, hi.active_pub, hi.fail_sel, hi.ack_fail, hi.build_inv,
    ?_, hi.ack_le, ?_⟩
  · show 1 ≤ s.hubRev + 1
    omega
  · show s.seenRev ≤ s.hubRev + 1
    omega
  · show upd s.hist (s.hubRev + 1) v (s.hubRev + 1) = v
    exact upd_same _ _ _
  · intro hp
    show s.seen = upd s.hist (s.hubRev + 1) v s.seenRev
    rw [upd_other _ _ _ _ (by omega)]
    exact hi.seen_hist hp
  · intro hq
    have h1 : s.seenRev = s.hubRev + 1 := hq.1
    omega
  · intro he hp
    obtain ⟨q, hq1, hq2, hq3⟩ := hi.ack_sound he hp
    refine ⟨q, hq1, ?_, ?_⟩
    · show q ≤ s.hubRev + 1
      omega
    · show s.published = upd s.hist (s.hubRev + 1) v q
      rw [upd_other _ _ _ _ (by omega)]
      exact hq3

theorem inv_task {s s' : State S} (hi : Inv s) (hs : Task s s') : Inv s' := by
  have hpos := hi.hub_pos
  have hle := hi.seen_le
  cases hs with
  | forward h =>
    refine ⟨hi.hub_pos, ?_, hi.hist_hub, ?_, ?_, hi.active_pub, hi.fail_sel, hi.ack_fail, ?_, ?_,
      ?_, hi.ack_sound⟩
    · exact Nat.le_refl _
    · intro _; exact hi.hist_hub.symm
    · intro _; exact hpos
    · intro next rev hb
      have := hi.build_inv next rev hb
      exact ⟨this.1, Nat.le_trans this.2.1 hle, Or.inl rfl⟩
    · intro hq
      have : true = false := hq.2.1
      cases this
    · exact Nat.le_trans hi.ack_le hle
  | observeSame hu hb h =>
    have hsp := hi.unseen_pos hu
    refine ⟨hi.hub_pos, hi.seen_le, hi.hist_hub, hi.seen_hist, ?_, hi.active_pub, hi.fail_sel, rfl,
      ?_, ?_, ?_, ?_⟩
    · intro hc; cases hc
    · intro next rev hb'
      have hb'' : s.building = some (next, rev) := hb'
      rw [hb] at hb''; cases hb''
    · intro hq
      have h1 : s.seenRev = s.hubRev := hq.1
      refine ⟨?_, h1⟩
      show s.selected = s.hub
      rw [← h, hi.seen_hist hsp, h1, hi.hist_hub]
    · exact Nat.le_refl _
    · intro he _
      have he' : s.failure = false := he
      refine ⟨s.seenRev, Nat.le_refl _, hle, ?_⟩
      show s.published = s.hist s.seenRev
      rw [← hi.active_pub, ← hi.fail_sel he', ← h, hi.seen_hist hsp]
  | observeRevert hu hb h1 h2 =>
    have hsp := hi.unseen_pos hu
    refine ⟨hi.hub_pos, hi.seen_le, hi.hist_hub, hi.seen_hist, ?_, hi.active_pub, ?_, rfl,
      ?_, ?_, ?_, ?_⟩
    · intro hc; cases hc
    · intro _; exact h2
    · intro next rev hb'
      have hb'' : s.building = some (next, rev) := hb'
      rw [hb] at hb''; cases hb''
    · intro hq
      have h1' : s.seenRev = s.hubRev := hq.1
      refine ⟨?_, h1'⟩
      show s.seen = s.hub
      rw [hi.seen_hist hsp, h1', hi.hist_hub]
    · exact Nat.le_refl _
    · intro _ _
      refine ⟨s.seenRev, Nat.le_refl _, hle, ?_⟩
      show s.published = s.hist s.seenRev
      rw [← hi.active_pub, ← h2, hi.seen_hist hsp]
  | observeBuild hu hb h1 h2 =>
    have hsp := hi.unseen_pos hu
    refine ⟨hi.hub_pos, hi.seen_le, hi.hist_hub, hi.seen_hist, ?_, hi.active_pub, hi.fail_sel,
      hi.ack_fail, ?_, ?_, hi.ack_le, hi.ack_sound⟩
    · intro hc; cases hc
    · intro next rev hb'
      have hb'' : some (s.seen, s.seenRev) = some (next, rev) := hb'
      cases hb''
      exact ⟨hsp, Nat.le_refl _, Or.inr ⟨rfl, rfl⟩⟩
    · intro hq
      have : some (s.seen, s.seenRev) = (none : Option (S × Nat)) := hq.2.2
      cases this
  | @builtStale next rev ok hb h =>
    have hbi := hi.build_inv next rev hb
    refine ⟨hi.hub_pos, hi.seen_le, hi.hist_hub, hi.seen_hist, hi.unseen_pos, hi.active_pub,
      hi.fail_sel, hi.ack_fail, ?_, ?_, hi.ack_le, hi.ack_sound⟩
    · intro next' rev' hb'
      cases hb'
    · intro hq
      have h1 : s.seenRev = s.hubRev := hq.1
      have h2 : s.unseen = false := hq.2.1
      rcases hbi.2.2 with hu | ⟨hr, hn⟩
      · rw [h2] at hu; cases hu
      · exfalso
        apply h
        have hsp : 0 < s.seenRev := by omega
        rw [hn, hi.seen_hist hsp, h1, hi.hist_hub]
  | @builtPublish next rev hb h =>
    have hbi := hi.build_inv next rev hb
    refine ⟨hi.hub_pos, hi.seen_le, hi.hist_hub, hi.seen_hist, hi.unseen_pos, rfl, ?_, rfl, ?_,
      ?_, ?_, ?_⟩
    · intro _; rfl
    · intro next' rev' hb'
      cases hb'
    · intro hq
      have h1 : s.seenRev = s.hubRev := hq.1
      have h2 : s.unseen = false := hq.2.1
      refine ⟨h.symm, ?_⟩
      show rev = s.hubRev
      rcases hbi.2.2 with hu | ⟨hr, _⟩
      · rw [h2] at hu; cases hu
      · omega
    · exact hbi.2.1
    · intro _ _
      refine ⟨s.hubRev, ?_, Nat.le_refl _, ?_⟩
      · show rev ≤ s.hubRev
        exact Nat.le_trans hbi.2.1 hle
      · show next = s.hist s.hubRev
        rw [hi.hist_hub]; exact h.symm
  | @builtFail next rev hb h =>
    have hbi := hi.build_inv next rev hb
    refine ⟨hi.hub_pos, hi.seen_le, hi.hist_hub, hi.seen_hist, hi.unseen_pos, hi.active_pub, ?_,
      rfl, ?_, ?_, ?_, ?_⟩
    · intro hc; cases hc
    · intro next' rev' hb'
      cases hb'
    · intro hq
      have h1 : s.seenRev = s.hubRev := hq.1
      have h2 : s.unseen = false := hq.2.1
      refine ⟨h.symm, ?_⟩
      show rev = s.hubRev
      rcases hbi.2.2 with hu | ⟨hr, _⟩
      · rw [h2] at hu; cases hu
      · omega
    · exact hbi.2.1
    · intro hc; cases hc

theorem inv_of_reachable {s : State S} (h : Reachable s) : Inv s := by
  induction h with
  | init hi => exact inv_init hi
  | step _ hs ih =>
    cases hs with
    | env v => exact inv_accept ih v
    | task ht => exact inv_task ih ht

/-! ## Safety theorems -/

/-- **Only current settings are published.** Whenever the generation in the slot
changes, the new one was built from exactly the section of the hub's current
snapshot at that instant: an obsolete build cannot overwrite a newer selection,
and a superseded candidate is never published (config/src/runtime.rs:209-218). -/
theorem publish_only_current {s s' : State S} (hs : Step s s')
    (hc : s'.published ≠ s.published ∨ s'.gens ≠ s.gens) :
    s'.published = s'.hub ∧ s'.gens = s.gens + 1 ∧ s'.failure = false := by
  cases hs with
  | env v => rcases hc with h | h <;> exact absurd rfl h
  | task ht =>
    cases ht with
    | forward _ => rcases hc with h | h <;> exact absurd rfl h
    | observeSame _ _ _ => rcases hc with h | h <;> exact absurd rfl h
    | observeRevert _ _ _ _ => rcases hc with h | h <;> exact absurd rfl h
    | observeBuild _ _ _ _ => rcases hc with h | h <;> exact absurd rfl h
    | builtStale _ _ _ => rcases hc with h | h <;> exact absurd rfl h
    | builtPublish hb h => exact ⟨h.symm, rfl, rfl⟩
    | builtFail _ _ => rcases hc with h | h <;> exact absurd rfl h

/-- **A failed construction keeps the active generation.** A step that records
a failure leaves the slot exactly as it was (config/src/runtime.rs:235-239). -/
theorem failure_keeps_generation {s s' : State S} (hs : Task s s')
    (hf : s.failure = false) (hf' : s'.failure = true) :
    s'.published = s.published ∧ s'.gens = s.gens ∧ s'.selected = s.hub := by
  cases hs with
  | forward _ => rw [hf] at hf'; cases hf'
  | observeSame _ _ _ => rw [hf] at hf'; cases hf'
  | observeRevert _ _ _ _ => cases hf'
  | observeBuild _ _ _ _ => rw [hf] at hf'; cases hf'
  | builtStale _ _ _ => rw [hf] at hf'; cases hf'
  | builtPublish _ _ => cases hf'
  | builtFail hb h => exact ⟨rfl, rfl, h.symm⟩

/-- **Settings that failed are not retried on an unrelated edit.** Observing a
value equal to `selected` starts no construction, whether or not `selected` is a
failure (config/src/runtime.rs:190-193). -/
theorem same_settings_not_rebuilt {s s' : State S} (hs : Task s s')
    (hb : s.building = none) (h : s.seen = s.selected) :
    s'.building = none ∧ s'.gens = s.gens ∧ s'.failure = s.failure := by
  cases hs with
  | forward _ => exact ⟨hb, rfl, rfl⟩
  | observeSame _ _ _ => exact ⟨hb, rfl, rfl⟩
  | observeRevert _ _ h1 _ => exact absurd h h1
  | observeBuild _ _ h1 _ => exact absurd h h1
  | builtStale _ hb' _ => rw [hb] at hb'; cases hb'
  | builtPublish hb' _ => rw [hb] at hb'; cases hb'
  | builtFail hb' _ => rw [hb] at hb'; cases hb'

/-- **Reverting to the active settings clears a failure without rebuilding**
(config/src/runtime.rs:194-199). -/
theorem revert_clears_failure {s s' : State S} (hs : Task s s')
    (hb : s.building = none) (h1 : s.seen ≠ s.selected) (h2 : s.seen = s.active)
    (hne : s.seenRev = s.hubRev) :
    s'.failure = false ∧ s'.building = none ∧ s'.gens = s.gens ∧ s'.published = s.published := by
  cases hs with
  | forward h => exact absurd hne h
  | observeSame _ _ h => exact absurd h h1
  | observeRevert _ _ _ _ => exact ⟨rfl, hb, rfl, rfl⟩
  | observeBuild _ _ _ h => exact absurd h2 h
  | builtStale _ hb' _ => rw [hb] at hb'; cases hb'
  | builtPublish hb' _ => rw [hb] at hb'; cases hb'
  | builtFail hb' _ => rw [hb] at hb'; cases hb'

/-- **At rest the section reflects the latest accepted snapshot.** In a
quiescent state the task's decision is the hub's current section; either the
slot holds a generation built from it, or exactly these settings failed to
build and the previous generation is still active. -/
theorem quiescent_current {s : State S} (h : Reachable s) (hq : Quiescent s) :
    s.selected = s.hub ∧ (s.failure = false → s.published = s.hub) ∧ s.ackRev = s.hubRev := by
  have hi := inv_of_reachable h
  obtain ⟨hsel, hack⟩ := hi.quiet hq
  refine ⟨hsel, ?_, hack⟩
  intro hf
  rw [← hi.active_pub, ← hi.fail_sel hf, hsel]

/-- **The settle barrier is sound.** `Runtime::settle` (config/src/runtime.rs:444-461)
returns `Ok` for target revision `r` once `Applied.revision ≥ r` with no error.
Then the generation in the slot was built from the section of some accepted
revision `q` with `r ≤ q`, and it still is at every later moment until the
owner reports an error. -/
theorem settle_sound {s : State S} (h : Reachable s) {r : Nat} (hr : 0 < r)
    (hack : r ≤ s.ackRev) (herr : s.ackErr = false) :
    ∃ q, r ≤ q ∧ q ≤ s.hubRev ∧ s.published = s.hist q := by
  have hi := inv_of_reachable h
  obtain ⟨q, h1, h2, h3⟩ := hi.ack_sound herr (by omega)
  exact ⟨q, by omega, h2, h3⟩

/-- The error `settle` reports is the task's current failure. -/
theorem ack_error_is_failure {s : State S} (h : Reachable s) : s.ackErr = s.failure :=
  (inv_of_reachable h).ack_fail

/-! ## Convergence

With no further acceptance by the hub, the runtime's own steps terminate in a
quiescent state after at most seven of them. Liveness follows under weak
fairness of the forwarder and the section task, and termination of every
construction (the 30 s deadline, config/src/runtime.rs:16, 477-481).
-/

/-- Proof-side: work left. The watch lags (4), a value is unobserved (2), a
construction is in flight (1). -/
def rank (s : State S) : Nat :=
  (if s.seenRev = s.hubRev then 0 else 4) + (if s.unseen = true then 2 else 0)
    + (if s.building = none then 0 else 1)

theorem rank_le (s : State S) : rank s ≤ 7 := by
  unfold rank
  split <;> split <;> split <;> omega

/-- Every step of the runtime strictly decreases `rank`. -/
theorem task_rank_decreases {s s' : State S} (hs : Task s s') : rank s' < rank s := by
  cases hs with
  | forward h =>
    show (if s.hubRev = s.hubRev then 0 else 4) + (if true = true then 2 else 0)
      + (if s.building = none then 0 else 1) < rank s
    unfold rank
    simp [h]
    split <;> omega
  | observeSame hu hb h =>
    show (if s.seenRev = s.hubRev then 0 else 4) + (if false = true then 2 else 0)
      + (if s.building = none then 0 else 1) < rank s
    unfold rank
    simp [hu, hb]
  | observeRevert hu hb h1 h2 =>
    show (if s.seenRev = s.hubRev then 0 else 4) + (if false = true then 2 else 0)
      + (if s.building = none then 0 else 1) < rank s
    unfold rank
    simp [hu, hb]
  | observeBuild hu hb h1 h2 =>
    show (if s.seenRev = s.hubRev then 0 else 4) + (if false = true then 2 else 0)
      + (if some (s.seen, s.seenRev) = none then 0 else 1) < rank s
    unfold rank
    simp [hu, hb]
  | builtStale ok hb h =>
    show (if s.seenRev = s.hubRev then 0 else 4) + (if s.unseen = true then 2 else 0)
      + (if (none : Option (S × Nat)) = none then 0 else 1) < rank s
    unfold rank
    simp [hb]
  | builtPublish hb h =>
    show (if s.seenRev = s.hubRev then 0 else 4) + (if s.unseen = true then 2 else 0)
      + (if (none : Option (S × Nat)) = none then 0 else 1) < rank s
    unfold rank
    simp [hb]
  | builtFail hb h =>
    show (if s.seenRev = s.hubRev then 0 else 4) + (if s.unseen = true then 2 else 0)
      + (if (none : Option (S × Nat)) = none then 0 else 1) < rank s
    unfold rank
    simp [hb]

/-- **No stuck state short of quiescence.** A state that is not quiescent
always has an enabled runtime step. -/
theorem quiescent_or_enabled (s : State S) : Quiescent s ∨ ∃ s', Task s s' := by
  by_cases h1 : s.seenRev = s.hubRev
  · cases hb : s.building with
    | some p =>
      right
      obtain ⟨next, rev⟩ := p
      by_cases hh : s.hub = next
      · exact ⟨_, Task.builtPublish hb hh⟩
      · exact ⟨_, Task.builtStale true hb hh⟩
    | none =>
      cases hu : s.unseen with
      | false => left; exact ⟨h1, hu, hb⟩
      | true =>
        right
        by_cases hs : s.seen = s.selected
        · exact ⟨_, Task.observeSame hu hb hs⟩
        · by_cases ha : s.seen = s.active
          · exact ⟨_, Task.observeRevert hu hb hs ha⟩
          · exact ⟨_, Task.observeBuild hu hb hs ha⟩
  · right; exact ⟨_, Task.forward h1⟩

/-- Proof-side: a run of `n` runtime steps, with no acceptance by the hub in
between. -/
inductive TaskRun : Nat → State S → State S → Prop where
  | nil {s : State S} : TaskRun 0 s s
  | cons {n : Nat} {s s' s'' : State S} : Task s s' → TaskRun n s' s'' → TaskRun (n + 1) s s''

/-- **Convergence.** Without further acceptances, the runtime takes at most
`rank s ≤ 7` steps; when it can take no more it is quiescent, and then (by
`quiescent_current`) the slot reflects the latest accepted snapshot. -/
theorem task_run_bounded {n : Nat} {s s' : State S} (h : TaskRun n s s') :
    n + rank s' ≤ rank s := by
  induction h with
  | nil => omega
  | cons ht _ ih =>
    have := task_rank_decreases ht
    omega

end Bruh.Config.Runtime
