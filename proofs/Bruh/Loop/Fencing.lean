/-
# Bruh.Loop.Fencing — cross-session messages and generation-fenced inbox owners

Models the messaging part of the inbox (`crates/core/src/inbox.rs`) and its ledger
(`crates/core/src/messaging.rs`): `docs/specs/session-messaging.md` "Shared core boundary",
`docs/specs/input.md` (prepared input is tied to a session generation),
`docs/specs/scheduling.md` "Ordering and commands" (old-generation input cannot enter a
replacement conversation).

What is modelled
* The identity of an inbox owner: `(owner, generation, session)` with `Ledger::live`
  (inbox.rs:334-348, messaging.rs:168-173). Only the generation and `live` vary here.
* Admission (`Inbox::admit_message`, inbox.rs:454-512): identity check and enqueue in one
  critical section of the queue lock; the entry carries the generation (inbox.rs:502-504).
* Acceptance in two steps, as in the code: the agent drains the entry (`drain_tracked`,
  inbox.rs:1821-1873) and later commits it and publishes acceptance (`Agent::accept_inbox`,
  crates/core/src/agent.rs:3024-3075; `Inbox::accepted_delivery`, inbox.rs:663-679;
  `Ledger::accept`, messaging.rs:204-229). An entry of another generation is discarded instead
  (agent.rs:3025-3034; `Ledger::discard`, messaging.rs:248-268). A drained entry whose commit
  was not attempted goes back to the queue (`Drained::retry`, `Drained::drop`,
  inbox.rs:1900-1931).
* The turn's end (`Inbox::finish_message_turn`, inbox.rs:530-536; `Ledger::settle`,
  messaging.rs:270-317): a completed turn settles accepted requests; a failed or stopped one also
  settles and withdraws unread requests; notes stay queued.
* Revocation by an owner handle (`Recipient::revoke`, messaging.rs:111-113; `revoke_messages`,
  inbox.rs:538-545, with the identity check at inbox.rs:600-602), the end of the agent
  (`close_messages`, inbox.rs:547-554), and replacement of the conversation
  (`replace_session_identity`, inbox.rs:1206-1289).

What the model hides
* The transport, its durable receipt/outcome ledger and waiters (`crates/web/src/session_messaging.rs`):
  the model is core's side. It takes from the adapter that a request id is admitted at most once
  (one ledger file per id, decided under a per-request lock).
* Message text and which final text an outcome carries (`Bruh.Loop.Reply`).
* The order of queued entries (`Bruh.Loop.Inbox`).
* Thread discipline: in the code the turn's end and replacement run on the agent's own thread,
  so no entry is between drain and commit when they happen. The model does not rely on it: it
  allows every interleaving, a superset of the code's.
-/

namespace Bruh.Loop.Fencing

/-- `messaging::Kind` (crates/core/src/messaging.rs:14-17). -/
inductive Kind where
  | note
  | request
  deriving DecidableEq, Repr

/-- Where a message's inbox entry is: in `Queue::entries` (crates/core/src/inbox.rs:125), taken
by `drain_tracked` (inbox.rs:1854), or gone. -/
inductive Loc where
  /-- In `Queue::entries`. -/
  | queued
  /-- Drained by the agent, not committed yet; it can still go back to the queue. -/
  | inflight
  /-- Committed, discarded or withdrawn. -/
  | gone
  deriving DecidableEq, Repr

/-- Membership in `Ledger::pending` (crates/core/src/messaging.rs:148-152, 170). -/
inductive Pend where
  /-- Pending, `accepted == false`. -/
  | unaccepted
  /-- Pending, `accepted == true` (requests only). -/
  | accepted
  /-- Not pending: never, or settled. -/
  | no
  deriving DecidableEq, Repr

/-- One admitted message (`Pending`, crates/core/src/messaging.rs:148-152, and its queue entry,
crates/core/src/inbox.rs:502-506) with its ghost history. -/
structure Msg where
  kind : Kind
  /-- The generation it was admitted under: `Receipt::recipient.generation` and the entry's tag. -/
  gen : Nat
  entry : Loc
  pend : Pend
  /-- Ghost: `Observer::accepted` calls for it. -/
  accN : Nat
  /-- Ghost: `Observer::finished` calls for it. -/
  finN : Nat
  /-- Ghost: the generation whose conversation it was committed to, if any. -/
  journaled : Option Nat
  deriving DecidableEq, Repr

/-- The inbox owner's messaging state (crates/core/src/inbox.rs:124-148,
crates/core/src/messaging.rs:168-173). -/
structure Sys where
  /-- `Queue::generation` (inbox.rs:135). -/
  gen : Nat
  /-- `Ledger::live` (messaging.rs:169). -/
  live : Bool
  /-- Messages by request id. -/
  msg : Nat → Option Msg

/-- Proof-side: pointwise update. -/
def set (f : Nat → Option Msg) (k : Nat) (v : Msg) : Nat → Option Msg :=
  fun i => if i = k then some v else f i

/-- `Ledger::settle` for one pending entry: one `Finished` notice, no longer pending; a still
queued entry is withdrawn (`queue.entries.retain`, inbox.rs:612-614). -/
def settleOne (m : Msg) : Msg :=
  { m with pend := .no, finN := m.finN + 1, entry := if m.entry = .queued then .gone else m.entry }

/-- `Ledger::settle(.., queued = true, notes = true)` (crates/core/src/messaging.rs:270-317):
everything pending. -/
def settleAll (m : Msg) : Msg := if m.pend = .no then m else settleOne m

/-- `Ledger::settle(Completed, .., queued = false, ..)` (crates/core/src/messaging.rs:270-317):
accepted requests only. -/
def settleCompleted (m : Msg) : Msg := if m.pend = .accepted then settleOne m else m

/-- `Ledger::settle(Failed | Stopped, .., queued = true, notes = false)`
(crates/core/src/messaging.rs:270-317): accepted requests and unread requests; notes stay. -/
def settleFailed (m : Msg) : Msg :=
  if m.pend = .accepted ∨ (m.pend = .unaccepted ∧ m.kind = .request) then settleOne m else m

/-- Models `Inbox::admit_message` (crates/core/src/inbox.rs:454-512) called through a
`Recipient` captured in generation `g`. Refused, with no effect, unless that incarnation is the
live current one (`validate_message_identity`, inbox.rs:334-348) and the id is new. -/
def admit (s : Sys) (g : Nat) (id : Nat) (kind : Kind) : Sys :=
  if s.live = true ∧ g = s.gen ∧ s.msg id = none then
    { s with msg := set s.msg id ⟨kind, s.gen, .queued, .unaccepted, 0, 0, none⟩ }
  else s

/-- Models `Recipient::revoke` (messaging.rs:111-113, inbox.rs:538-545, 588-631) through a
handle captured in generation `g`: nothing for a stale handle (inbox.rs:600-602). -/
def revoke (s : Sys) (g : Nat) : Sys :=
  if s.live = true ∧ g = s.gen then { s with live := false, msg := fun i => (s.msg i).map settleAll }
  else s

/-- Models `Inbox::close_messages` (inbox.rs:547-554), from `Agent::drop` (agent.rs:312-316). -/
def close (s : Sys) : Sys := { s with live := false, msg := fun i => (s.msg i).map settleAll }

/-- Models `Inbox::replace_session_identity` (inbox.rs:1206-1289), for a replacement and for a
reload of the same journal alike: everything pending is settled `Discarded` (inbox.rs:1220-1225),
the generation advances, the new incarnation is live. Queued plugin entries stay, now stale
(inbox.rs:1263-1268). The entries a reload keeps and tags with the new generation
(inbox.rs:1248-1262) are those with a copy in the durable inbox, and a session message's entry has
none (`admit_message` queues it without one, inbox.rs:502-505). -/
def replace (s : Sys) : Sys :=
  { gen := s.gen + 1, live := true,
    msg := fun i => (s.msg i).map (fun m =>
      if m.pend = .no then m else { m with pend := .no, finN := m.finN + 1 }) }

/-- The commit of a drained entry (agent.rs:3024-3075). -/
def commitOne (gen : Nat) (m : Msg) : Msg :=
  if m.gen ≠ gen then
    -- stale: discarded, never delivered (agent.rs:3025-3034; `Ledger::discard`)
    if m.pend = .unaccepted then { m with entry := .gone, pend := .no, finN := m.finN + 1 }
    else { m with entry := .gone }
  else if m.pend = .unaccepted then
    -- committed, then `Ledger::accept`: one `Accepted`; a note is done, a request stays pending
    { m with entry := .gone, journaled := some gen, accN := m.accN + 1,
             pend := if m.kind = .note then .no else .accepted }
  else
    -- committed, but its outcome was already published by a racing revocation: no notice
    { m with entry := .gone, journaled := some gen }

/-- The transitions of the messaging state. Admission, acceptance, settlement and replacement
are critical sections of the queue lock (crates/core/src/inbox.rs:359). -/
inductive Step : Sys → Sys → Prop
  | admit (s : Sys) (g id : Nat) (kind : Kind) : Step s (admit s g id kind)
  /-- `drain_tracked` takes the entry (inbox.rs:1854). -/
  | drain (s : Sys) (id : Nat) (m : Msg) : s.msg id = some m → m.entry = .queued →
      Step s { s with msg := set s.msg id { m with entry := .inflight } }
  | commit (s : Sys) (id : Nat) (m : Msg) : s.msg id = some m → m.entry = .inflight →
      Step s { s with msg := set s.msg id (commitOne s.gen m) }
  /-- A drained entry goes back to the queue as it was: an earlier entry of its slice failed, or
  its own commit was refused before it wrote (`Drained::retry`, inbox.rs:1900-1909, from
  agent.rs:2981-2992, 3104-3108; `Drained::drop`, inbox.rs:1911-1931). -/
  | retry (s : Sys) (id : Nat) (m : Msg) : s.msg id = some m → m.entry = .inflight →
      Step s { s with msg := set s.msg id { m with entry := .queued } }
  /-- `finish_message_turn(Completed)` (agent.rs:1827-1829). -/
  | turnCompleted (s : Sys) : Step s { s with msg := fun i => (s.msg i).map settleCompleted }
  /-- `finish_message_turn(Failed | Stopped)` (agent.rs:1830-1833, 1573-1580). -/
  | turnFailed (s : Sys) : Step s { s with msg := fun i => (s.msg i).map settleFailed }
  | revoke (s : Sys) (g : Nat) : Step s (revoke s g)
  | close (s : Sys) : Step s (close s)
  | replace (s : Sys) : Step s (replace s)

/-- Proof-side: reachable from a fresh inbox. -/
inductive Reach : Sys → Prop
  | init : Reach ⟨0, true, fun _ => none⟩
  | step {s t : Sys} : Reach s → Step s t → Reach t

/-! ## Property 4: a stale owner can neither deliver nor consume -/

/-- **A stale recipient handle cannot admit.** A handle captured in another generation, or of
an incarnation that is no longer live, changes nothing. -/
theorem stale_admit_is_refused (s : Sys) (g id : Nat) (kind : Kind)
    (h : g ≠ s.gen ∨ s.live = false) : admit s g id kind = s := by
  unfold admit
  rcases h with h | h <;> simp [h]

/-- **A stale owner handle cannot revoke or settle.** It leaves the current incarnation, its
queue and its pending messages untouched. -/
theorem stale_revoke_is_refused (s : Sys) (g : Nat) (h : g ≠ s.gen ∨ s.live = false) :
    revoke s g = s := by
  unfold revoke
  rcases h with h | h <;> simp [h]

/-- **A stale entry is discarded, not delivered.** Committing a drained entry whose generation
is not the queue's never puts it in the conversation. -/
theorem stale_entry_is_never_committed (gen : Nat) (m : Msg) (h : m.gen ≠ gen) :
    (commitOne gen m).journaled = m.journaled := by
  unfold commitOne
  simp only [h, ne_eq, not_false_eq_true, ite_true]
  split <;> rfl

/-- Proof-side: what holds for every admitted message. -/
structure Good (gen : Nat) (live : Bool) (m : Msg) : Prop where
  /-- A pending message belongs to the current, live incarnation. -/
  current : m.pend ≠ .no → m.gen = gen ∧ live = true
  le : m.gen ≤ gen
  /-- A note never becomes an accepted pending entry. -/
  note : m.kind = .note → m.pend ≠ .accepted
  /-- Unaccepted: nothing was published yet. -/
  unacc : m.pend = .unaccepted → m.accN = 0 ∧ m.finN = 0 ∧ m.journaled = none
  /-- Accepted: one acceptance, no outcome yet. -/
  acc : m.pend = .accepted → m.accN = 1 ∧ m.finN = 0
  /-- Settled request: exactly one outcome. -/
  doneRequest : m.pend = .no → m.kind = .request → m.finN = 1 ∧ m.accN ≤ 1
  /-- Settled note: accepted once, or one outcome, never both. -/
  doneNote : m.pend = .no → m.kind = .note → m.accN + m.finN = 1
  /-- Committed only into the conversation it was admitted to. -/
  journal : ∀ g, m.journaled = some g → g = m.gen
  /-- Acceptance is published only after the commit. -/
  accAfterCommit : m.accN = 1 → m.journaled = some m.gen
  /-- A queued entry of the current generation is not an accepted one: it is pending
  unaccepted, or its message was settled while it was drained and it came back (`Step.retry`). -/
  queued : m.entry = .queued → m.gen = gen → m.pend ≠ .accepted
  /-- An entry not yet committed was neither journaled nor accepted. -/
  fresh : m.entry ≠ .gone → m.journaled = none ∧ m.accN = 0 ∧ m.pend ≠ .accepted

/-- Proof-side: the invariant. -/
def Inv (s : Sys) : Prop := ∀ i m, s.msg i = some m → Good s.gen s.live m

theorem pend_cases (p : Pend) : p = .unaccepted ∨ p = .accepted ∨ p = .no := by
  cases p <;> simp

theorem good_settleOne {gen : Nat} {live live' : Bool} {m : Msg} (h : Good gen live m)
    (hp : m.pend ≠ .no) : Good gen live' (settleOne m) := by
  refine ⟨by simp [settleOne], h.le, by simp [settleOne], by simp [settleOne], by simp [settleOne],
    ?_, ?_, h.journal, h.accAfterCommit, ?_, ?_⟩
  · intro _ hk
    simp only [settleOne]
    rcases pend_cases m.pend with hpd | hpd | hpd
    · have := h.unacc hpd; omega
    · have := h.acc hpd; omega
    · exact absurd hpd hp
  · intro _ hk
    simp only [settleOne]
    rcases pend_cases m.pend with hpd | hpd | hpd
    · have := h.unacc hpd; omega
    · exact absurd hpd (h.note hk)
    · exact absurd hpd hp
  · intro he _
    simp only [settleOne] at he
    split at he <;> simp_all
  · intro he
    simp only [settleOne] at he ⊢
    split at he
    · exact absurd rfl he
    · have := h.fresh he
      exact ⟨this.1, this.2.1, by simp⟩

theorem good_keep {gen : Nat} {live live' : Bool} {m : Msg} (h : Good gen live m)
    (hp : m.pend = .no) : Good gen live' m :=
  ⟨fun hne => absurd hp hne, h.le, h.note, h.unacc, h.acc, h.doneRequest, h.doneNote, h.journal,
    h.accAfterCommit, h.queued, h.fresh⟩

theorem good_settleAll {gen : Nat} {live live' : Bool} {m : Msg} (h : Good gen live m) :
    Good gen live' (settleAll m) := by
  unfold settleAll
  split
  · rename_i hp
    exact good_keep h hp
  · rename_i hp
    exact good_settleOne h hp

theorem settleAll_pend (m : Msg) : (settleAll m).pend = .no := by
  unfold settleAll
  split
  · assumption
  · simp [settleOne]

theorem good_commitOne {gen : Nat} {live : Bool} {m : Msg} (h : Good gen live m)
    (hin : m.entry = .inflight) : Good gen live (commitOne gen m) := by
  have hf := h.fresh (by simp [hin])
  by_cases hgen : m.gen = gen
  · by_cases hu : m.pend = .unaccepted
    · have hun := h.unacc hu
      have hcur := h.current (by simp [hu])
      have hc : commitOne gen m =
          { m with entry := .gone, journaled := some gen, accN := m.accN + 1,
                   pend := if m.kind = .note then .no else .accepted } := by
        simp [commitOne, hgen, hu]
      rw [hc]
      refine ⟨fun _ => ⟨hgen, hcur.2⟩, h.le, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
      · intro hk
        have hk' : m.kind = .note := hk
        simp [hk']
      · intro hp
        have hp' : (if m.kind = .note then Pend.no else Pend.accepted) = .unaccepted := hp
        by_cases hk : m.kind = .note <;> simp [hk] at hp'
      · intro _
        show m.accN + 1 = 1 ∧ m.finN = 0
        omega
      · intro hp hk
        have hk' : m.kind = .request := hk
        have hp' : (if m.kind = .note then Pend.no else Pend.accepted) = .no := hp
        simp [hk'] at hp'
      · intro _ _
        show m.accN + 1 + m.finN = 1
        omega
      · intro g hg
        have hg' : some gen = some g := hg
        cases hg'
        exact hgen.symm
      · intro _
        show some gen = some m.gen
        rw [hgen]
      · intro he
        have he' : Loc.gone = .queued := he
        cases he'
      · intro he
        exact absurd rfl he
    · have hno : m.pend = .no := by
        rcases pend_cases m.pend with hp | hp | hp
        · exact absurd hp hu
        · exact absurd hp hf.2.2
        · exact hp
      have hc : commitOne gen m = { m with entry := .gone, journaled := some gen } := by
        simp [commitOne, hgen, hno]
      rw [hc]
      refine ⟨fun hne => absurd hno hne, h.le, h.note, ?_, h.acc, h.doneRequest, h.doneNote, ?_, ?_,
        ?_, ?_⟩
      · intro hp
        exact absurd hp (by simp [hno])
      · intro g hg
        have hg' : some gen = some g := hg
        cases hg'
        exact hgen.symm
      · intro ha
        have ha' : m.accN = 1 := ha
        omega
      · intro he
        have he' : Loc.gone = .queued := he
        cases he'
      · intro he
        exact absurd rfl he
  · have hno : m.pend = .no := by
      rcases pend_cases m.pend with hp | hp | hp
      · exact absurd (h.current (by simp [hp])).1 hgen
      · exact absurd hp hf.2.2
      · exact hp
    have hc : commitOne gen m = { m with entry := .gone } := by
      simp [commitOne, hgen, hno]
    rw [hc]
    refine ⟨fun hne => absurd hno hne, h.le, h.note, h.unacc, h.acc, h.doneRequest, h.doneNote,
      h.journal, h.accAfterCommit, ?_, ?_⟩
    · intro he
      have he' : Loc.gone = .queued := he
      cases he'
    · intro he
      exact absurd rfl he

theorem good_replace {gen : Nat} {live : Bool} {m : Msg} (h : Good gen live m) :
    Good (gen + 1) true (if m.pend = .no then m else { m with pend := .no, finN := m.finN + 1 }) := by
  split
  · rename_i hp
    exact ⟨fun hne => absurd hp hne, Nat.le_succ_of_le h.le, h.note, h.unacc, h.acc, h.doneRequest,
      h.doneNote, h.journal, h.accAfterCommit,
      fun _ hg => by have := h.le; omega, h.fresh⟩
  · rename_i hp
    refine ⟨by simp, Nat.le_succ_of_le h.le, by simp, by simp, by simp, ?_, ?_, h.journal,
      h.accAfterCommit, fun _ hg => by have := h.le; simp at hg; omega, ?_⟩
    · intro _ hk
      rcases pend_cases m.pend with hpd | hpd | hpd
      · have := h.unacc hpd; simp; omega
      · have := h.acc hpd; simp; omega
      · exact absurd hpd hp
    · intro _ hk
      rcases pend_cases m.pend with hpd | hpd | hpd
      · have := h.unacc hpd; simp; omega
      · exact absurd hpd (h.note hk)
      · exact absurd hpd hp
    · intro he
      have := h.fresh he
      exact ⟨this.1, this.2.1, by simp⟩

theorem step_inv {s t : Sys} (h : Step s t) (inv : Inv s) : Inv t := by
  cases h with
  | admit g id kind =>
    unfold admit
    split
    · rename_i hc
      intro i m hm
      simp only [set] at hm
      split at hm
      · cases hm
        exact ⟨fun _ => ⟨rfl, hc.1⟩, Nat.le_refl _, by simp, by simp, by simp, by simp, by simp,
          by simp, by simp, by simp, by simp⟩
      · exact inv i m hm
    · exact inv
  | drain id m0 hm0 hq =>
    intro i m hm
    simp only [set] at hm
    split at hm
    · cases hm
      have g := inv id m0 hm0
      exact ⟨g.current, g.le, g.note, g.unacc, g.acc, g.doneRequest, g.doneNote, g.journal,
        g.accAfterCommit, by simp, fun _ => g.fresh (by simp [hq])⟩
    · exact inv i m hm
  | commit id m0 hm0 hin =>
    intro i m hm
    simp only [set] at hm
    split at hm
    · cases hm
      exact good_commitOne (inv id m0 hm0) hin
    · exact inv i m hm
  | retry id m0 hm0 hin =>
    intro i m hm
    simp only [set] at hm
    split at hm
    · cases hm
      have g := inv id m0 hm0
      have hf := g.fresh (by simp [hin])
      exact ⟨g.current, g.le, g.note, g.unacc, g.acc, g.doneRequest, g.doneNote, g.journal,
        g.accAfterCommit, fun _ _ => hf.2.2, fun _ => hf⟩
    · exact inv i m hm
  | turnCompleted =>
    intro i m hm
    simp only [Option.map_eq_some_iff] at hm
    obtain ⟨m0, hm0, rfl⟩ := hm
    have g := inv i m0 hm0
    unfold settleCompleted
    split
    · rename_i hp
      exact good_settleOne g (by simp [hp])
    · exact g
  | turnFailed =>
    intro i m hm
    simp only [Option.map_eq_some_iff] at hm
    obtain ⟨m0, hm0, rfl⟩ := hm
    have g := inv i m0 hm0
    unfold settleFailed
    split
    · rename_i hp
      refine good_settleOne g ?_
      rcases hp with hp | hp <;> simp [hp]
    · exact g
  | revoke g =>
    unfold revoke
    split
    · intro i m hm
      simp only [Option.map_eq_some_iff] at hm
      obtain ⟨m0, hm0, rfl⟩ := hm
      exact good_settleAll (inv i m0 hm0)
    · exact inv
  | close =>
    intro i m hm
    simp only [close, Option.map_eq_some_iff] at hm
    obtain ⟨m0, hm0, rfl⟩ := hm
    exact good_settleAll (inv i m0 hm0)
  | replace =>
    intro i m hm
    simp only [replace, Option.map_eq_some_iff] at hm
    obtain ⟨m0, hm0, rfl⟩ := hm
    exact good_replace (inv i m0 hm0)

theorem reach_inv {s : Sys} (h : Reach s) : Inv s := by
  induction h with
  | init => intro i m hm; simp at hm
  | step _ hs ih => exact step_inv hs ih

/-- **One terminal outcome.** For every admitted message `Observer::finished` is called at most
once and `Observer::accepted` at most once; a note gets one or the other, never both. -/
theorem one_terminal_outcome {s : Sys} (h : Reach s) {i : Nat} {m : Msg} (hm : s.msg i = some m) :
    m.finN ≤ 1 ∧ m.accN ≤ 1 ∧ (m.kind = .note → m.accN + m.finN ≤ 1) := by
  have g := reach_inv h i m hm
  rcases pend_cases m.pend with hp | hp | hp
  · have := g.unacc hp
    exact ⟨by omega, by omega, fun _ => by omega⟩
  · have := g.acc hp
    exact ⟨by omega, by omega, fun hk => absurd hp (g.note hk)⟩
  · cases hk : m.kind with
    | note =>
      have := g.doneNote hp hk
      exact ⟨by omega, by omega, fun _ => by omega⟩
    | request =>
      have := g.doneRequest hp hk
      exact ⟨by omega, by omega, fun hk' => by simp at hk'⟩

/-- **A request is pending or has exactly one outcome.** No admitted request is forgotten: it
is still pending with its owner live, or its one terminal outcome was published. -/
theorem request_pending_or_settled {s : Sys} (h : Reach s) {i : Nat} {m : Msg}
    (hm : s.msg i = some m) (hk : m.kind = .request) :
    (m.pend ≠ .no ∧ m.finN = 0 ∧ m.gen = s.gen ∧ s.live = true) ∨ (m.pend = .no ∧ m.finN = 1) := by
  have g := reach_inv h i m hm
  rcases pend_cases m.pend with hp | hp | hp
  · have := g.unacc hp
    have hc := g.current (by simp [hp])
    exact Or.inl ⟨by simp [hp], this.2.1, hc.1, hc.2⟩
  · have := g.acc hp
    have hc := g.current (by simp [hp])
    exact Or.inl ⟨by simp [hp], this.2, hc.1, hc.2⟩
  · exact Or.inr ⟨hp, (g.doneRequest hp hk).1⟩

/-- **Acceptance stays inside its generation.** A message is committed only to the conversation
of the generation it was admitted under: an old-generation message never enters a replacement
conversation; and acceptance is published only for a committed message. -/
theorem accepted_in_own_generation {s : Sys} (h : Reach s) {i : Nat} {m : Msg}
    (hm : s.msg i = some m) :
    (∀ g, m.journaled = some g → g = m.gen) ∧ (m.accN = 1 → m.journaled = some m.gen) ∧
      m.gen ≤ s.gen :=
  let g := reach_inv h i m hm
  ⟨g.journal, g.accAfterCommit, g.le⟩

/-- **Nothing pending survives the end of an incarnation.** After `close`, after a current
`revoke`, and after `replace`, no message is pending: each got its outcome. -/
theorem nothing_pending_after_close (s : Sys) {i : Nat} {m : Msg} (hm : (close s).msg i = some m) :
    m.pend = .no := by
  simp only [close, Option.map_eq_some_iff] at hm
  obtain ⟨m0, _, rfl⟩ := hm
  exact settleAll_pend m0

theorem nothing_pending_after_replace (s : Sys) {i : Nat} {m : Msg}
    (hm : (replace s).msg i = some m) : m.pend = .no := by
  simp only [replace, Option.map_eq_some_iff] at hm
  obtain ⟨m0, _, rfl⟩ := hm
  split <;> simp_all

/-- After its owner ended, an inbox admits nothing until a new incarnation replaces it. -/
theorem closed_inbox_admits_nothing (s : Sys) (g id : Nat) (kind : Kind) :
    admit (close s) g id kind = close s :=
  stale_admit_is_refused (close s) g id kind (Or.inr rfl)

/-- **`Interrupted` does not mean "not delivered".** A request is admitted and drained; its
owner handle is revoked from another thread before the agent commits it; the agent then commits
it. The sender got exactly one outcome and no acceptance, yet the message is in the recipient's
conversation (crates/core/src/messaging/tests.rs:1469-1630 asserts this behaviour). -/
theorem revoked_yet_delivered :
    ∃ s : Sys, Reach s ∧ ∃ m, s.msg 7 = some m ∧ m.finN = 1 ∧ m.accN = 0 ∧
      m.journaled = some m.gen := by
  have h1 : Reach (admit ⟨0, true, fun _ => none⟩ 0 7 .request) := Reach.step Reach.init (Step.admit _ 0 7 .request)
  have h2 := Reach.step h1 (Step.drain _ 7 ⟨.request, 0, .queued, .unaccepted, 0, 0, none⟩ (by decide) rfl)
  have h3 := Reach.step h2 (Step.revoke _ 0)
  have h4 := Reach.step h3 (Step.commit _ 7 ⟨.request, 0, .inflight, .no, 0, 1, none⟩ (by decide) rfl)
  exact ⟨_, h4, ⟨.request, 0, .gone, .no, 0, 1, some 0⟩, by decide, rfl, rfl, rfl⟩

end Bruh.Loop.Fencing
