/-
# Bruh.Loop.Requests — requests down the tree and exactly one reply

Models the request bookkeeping of one agent's slot in the session's agents table
(`crates/agents/src/lib.rs`) and the awaited answer (`crates/agents/src/answer.rs`):
`docs/specs/agents.md`, "Requests, notes and replies", "A request waits for the task its turn
waits on", "Awaiting an answer".

What is modelled
* `Slot::pending` and `Request` (lib.rs:629-660, 693-708), the request envelopes still queued in
  the agent's inbox, and the ids the running turn consumed (`TurnReply::ids`, lib.rs:2881-2912).
* Sending (`Agents::queue`, lib.rs:1877-1949; awaited through `ask_at`, lib.rs:1860-1873).
* The driver's turn: start (lib.rs:3139-3173), acceptance of queued requests at a boundary, and the
  answer block at the turn's end (lib.rs:3466-3573): answer what was consumed, or hold it for a
  waited-on task; a failed or stopped turn answers everything (`cancel_requests`, lib.rs:2539-2548).
* Pause (lib.rs:2559-2585), a stop while idle holding requests (lib.rs:3093-3125), deletion
  (`delete_as`, lib.rs:2037-2106), and the end of the table (`Shared::close`, lib.rs:451-463;
  `attach_root`, lib.rs:965-977) where `Waiter::drop` rejects awaited answers (answer.rs:101-108).
* `reply_to` (lib.rs:2461-2479): an awaited request resolves its `Answer` (`Cell::offer`,
  answer.rs:59-75) unless that was let go; every other request is delivered to its requester's
  inbox (`reply_to_one`, lib.rs:2497-2509), or dropped when the requester has no inbox.
* The holder's side of an `Answer`: taking it (`Answer::poll`, answer.rs:170-183) and dropping it
  (`Answer::drop`, answer.rs:186-203, with `late_reply`, answer.rs:266-280).

What the model hides
* One slot: requests to different agents do not interact except through the table lock, and every
  transition here is one critical section of that lock (`Shared.table`, lib.rs:430). Deleting a
  subtree applies `Step.delete` to each of its slots in one critical section.
* Message text, the grouping of several requests of one requester into one inbox message (the
  ghost counter `inboxed` counts per request), notes, and replies passed uphill.
* Whether the requester still has an inbox is the parameter `gone` of each replying step.
* The turn itself (`Bruh.Loop.Turn`) and which input a boundary takes (`Bruh.Loop.Inbox`): a
  boundary takes a prefix of the queued requests (`Bruh.Loop.Inbox.no_overtaking`).
* Restart: requests recovered from a journal enter as `Step.restore` (lib.rs:1270-1381); whether
  one of them was already answered by the process that died is `Bruh.Durable`'s subject.
-/

namespace Bruh.Loop.Requests

abbrev ReqId := Nat
abbrev AgentId := Nat

/-- Models `answer::State` (crates/agents/src/answer.rs:45-54), with `none` for a request nobody
awaits (`Request::waiter` is `None`, lib.rs:699). -/
inductive Cell where
  /-- No `Answer` exists for the request. -/
  | none
  /-- `Waiting` / `WaitingOn`: an `Answer` is held and unresolved. -/
  | waiting
  /-- `Ready`: resolved, not taken yet. -/
  | ready
  /-- `Closed` by `Answer::poll` returning the outcome. -/
  | taken
  /-- `Closed` by dropping the `Answer`. -/
  | released
  deriving DecidableEq, Repr

/-- Models `Request` (crates/agents/src/lib.rs:693-708). -/
structure Req where
  id : ReqId
  sender : AgentId
  /-- Accepted by an earlier life of the agent (lib.rs:700-702). -/
  carried : Bool
  /-- Held for a background task (lib.rs:703-707). -/
  held : Bool
  deriving DecidableEq, Repr

/-- Pointwise update. -/
def upd {α : Type} (f : Nat → α) (k : Nat) (v : α) : Nat → α := fun i => if i = k then v else f i

@[simp] theorem upd_same {α : Type} (f : Nat → α) (k : Nat) (v : α) : upd f k v k = v := by
  simp [upd]

@[simp] theorem upd_other {α : Type} (f : Nat → α) {k i : Nat} (v : α) (h : i ≠ k) :
    upd f k v i = f i := by
  simp [upd, h]

/-- One agent's slot (`Slot`, crates/agents/src/lib.rs:629-660) with ghost delivery counters. -/
structure Slot where
  /-- The slot is in the table: not deleted, table not closed. -/
  alive : Bool
  /-- `State::Running` (lib.rs:302-307). -/
  running : Bool
  /-- `State::Paused`. -/
  paused : Bool
  /-- `Slot::pending` (lib.rs:646). -/
  pending : List Req
  /-- The request envelopes still queued in the agent's inbox, in order. -/
  inbox : List ReqId
  /-- `TurnReply::ids` of the running turn (lib.rs:2882). -/
  consumed : List ReqId
  /-- `Table::next_request` (lib.rs:546). -/
  next : ReqId
  /-- The `Answer` cell of each request. -/
  cell : ReqId → Cell
  /-- Ghost: inbox replies delivered to the requester for this request. -/
  inboxed : ReqId → Nat
  /-- Ghost: times the holder of the `Answer` received the outcome. -/
  taken : ReqId → Nat
  /-- Ghost: the reply was dropped because its requester has no inbox any more or the session
  ended (lib.rs:2498-2500, answer.rs:268-271, answer.rs:101-108). -/
  lost : ReqId → Bool

/-- Models `reply_to` for one request (crates/agents/src/lib.rs:2463-2471, 2497-2509). -/
def replyOne (gone : AgentId → Bool) (s : Slot) (r : Req) : Slot :=
  if s.cell r.id = .waiting then { s with cell := upd s.cell r.id .ready }
  else if gone r.sender = true then { s with lost := upd s.lost r.id true }
  else { s with inboxed := upd s.inboxed r.id (s.inboxed r.id + 1) }

/-- Models `reply_to` (crates/agents/src/lib.rs:2461-2479). -/
def replyAll (gone : AgentId → Bool) (s : Slot) (rs : List Req) : Slot := rs.foldl (replyOne gone) s

theorem replyOne_frame (gone : AgentId → Bool) (s : Slot) (r : Req) :
    (replyOne gone s r).alive = s.alive ∧ (replyOne gone s r).running = s.running ∧
    (replyOne gone s r).paused = s.paused ∧ (replyOne gone s r).pending = s.pending ∧
    (replyOne gone s r).inbox = s.inbox ∧ (replyOne gone s r).consumed = s.consumed ∧
    (replyOne gone s r).next = s.next ∧ (replyOne gone s r).taken = s.taken := by
  unfold replyOne
  split
  · simp
  · split <;> simp

theorem replyAll_frame (gone : AgentId → Bool) (s : Slot) (rs : List Req) :
    (replyAll gone s rs).alive = s.alive ∧ (replyAll gone s rs).running = s.running ∧
    (replyAll gone s rs).paused = s.paused ∧ (replyAll gone s rs).pending = s.pending ∧
    (replyAll gone s rs).inbox = s.inbox ∧ (replyAll gone s rs).consumed = s.consumed ∧
    (replyAll gone s rs).next = s.next ∧ (replyAll gone s rs).taken = s.taken := by
  induction rs generalizing s with
  | nil => simp [replyAll]
  | cons r rest ih =>
    have h1 := replyOne_frame gone s r
    have h2 := ih (replyOne gone s r)
    simp only [replyAll, List.foldl_cons] at h2 ⊢
    refine ⟨h2.1.trans h1.1, h2.2.1.trans h1.2.1, h2.2.2.1.trans h1.2.2.1, h2.2.2.2.1.trans h1.2.2.2.1,
      h2.2.2.2.2.1.trans h1.2.2.2.2.1, h2.2.2.2.2.2.1.trans h1.2.2.2.2.2.1,
      h2.2.2.2.2.2.2.1.trans h1.2.2.2.2.2.2.1, h2.2.2.2.2.2.2.2.trans h1.2.2.2.2.2.2.2⟩

theorem replyOne_other (gone : AgentId → Bool) (s : Slot) (r : Req) {i : ReqId} (h : i ≠ r.id) :
    (replyOne gone s r).cell i = s.cell i ∧ (replyOne gone s r).inboxed i = s.inboxed i ∧
    (replyOne gone s r).lost i = s.lost i := by
  unfold replyOne
  split
  · simp [h]
  · split <;> simp [h]

/-- Replying leaves every other request's answer untouched. -/
theorem replyAll_other (gone : AgentId → Bool) (s : Slot) (rs : List Req) {i : ReqId}
    (h : ∀ r ∈ rs, i ≠ r.id) :
    (replyAll gone s rs).cell i = s.cell i ∧ (replyAll gone s rs).inboxed i = s.inboxed i ∧
    (replyAll gone s rs).lost i = s.lost i := by
  induction rs generalizing s with
  | nil => simp [replyAll]
  | cons r rest ih =>
    have h1 := replyOne_other gone s r (h r (by simp))
    have h2 := ih (replyOne gone s r) (fun r' hr' => h r' (by simp [hr']))
    simp only [replyAll, List.foldl_cons] at h2 ⊢
    exact ⟨h2.1.trans h1.1, h2.2.1.trans h1.2.1, h2.2.2.trans h1.2.2⟩

/-- What replying does to one request's answer (crates/agents/src/lib.rs:2463-2478). -/
theorem replyOne_self (gone : AgentId → Bool) (s : Slot) (r : Req) :
    ((replyOne gone s r).cell r.id = if s.cell r.id = .waiting then .ready else s.cell r.id) ∧
    ((replyOne gone s r).inboxed r.id =
      if s.cell r.id ≠ .waiting ∧ gone r.sender = false then s.inboxed r.id + 1 else s.inboxed r.id) ∧
    ((replyOne gone s r).lost r.id =
      if s.cell r.id ≠ .waiting ∧ gone r.sender = true then true else s.lost r.id) := by
  unfold replyOne
  by_cases hw : s.cell r.id = .waiting
  · simp [hw]
  · by_cases hg : gone r.sender = true
    · simp [hw, hg]
    · simp [hw, hg]

/-- Each request in a reply is answered exactly once, in exactly one place. -/
theorem replyAll_mem (gone : AgentId → Bool) (s : Slot) (rs : List Req)
    (hn : (rs.map Req.id).Nodup) {r : Req} (hr : r ∈ rs) :
    ((replyAll gone s rs).cell r.id = if s.cell r.id = .waiting then .ready else s.cell r.id) ∧
    ((replyAll gone s rs).inboxed r.id =
      if s.cell r.id ≠ .waiting ∧ gone r.sender = false then s.inboxed r.id + 1 else s.inboxed r.id) ∧
    ((replyAll gone s rs).lost r.id =
      if s.cell r.id ≠ .waiting ∧ gone r.sender = true then true else s.lost r.id) := by
  induction rs generalizing s with
  | nil => simp at hr
  | cons x rest ih =>
    simp only [List.map_cons, List.nodup_cons] at hn
    simp only [replyAll, List.foldl_cons]
    rcases List.mem_cons.mp hr with rfl | hmem
    · have hne : ∀ r' ∈ rest, r.id ≠ r'.id := fun r' hr' heq =>
        hn.1 (List.mem_map.mpr ⟨r', hr', heq.symm⟩)
      have h2 := replyAll_other gone (replyOne gone s r) rest hne
      have h1 := replyOne_self gone s r
      simp only [replyAll] at h2
      exact ⟨h2.1.trans h1.1, h2.2.1.trans h1.2.1, h2.2.2.trans h1.2.2⟩
    · have hne : r.id ≠ x.id := fun heq => hn.1 (List.mem_map.mpr ⟨r, hmem, heq⟩)
      have h1 := replyOne_other gone s x hne
      have h2 := ih (replyOne gone s x) hn.2 hmem
      simp only [replyAll] at h2
      rw [h1.1, h1.2.1, h1.2.2] at h2
      exact h2

end Bruh.Loop.Requests
