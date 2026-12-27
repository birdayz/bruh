/-
# Bruh.Loop.Requests — requests down the tree and exactly one reply

Models the request bookkeeping of one agent's slot in the session's agents table
(`crates/agents/src/lib.rs`) and the awaited answer (`crates/agents/src/answer.rs`):
`docs/specs/agents.md`, "Requests, notes and replies", "A request waits for the task its turn
waits on", "Awaiting an answer".

What is modelled
* `Slot::pending` and `Request` (lib.rs:732-774, 811-826), the request envelopes still queued in
  the agent's inbox, and the ids the running turn consumed (`TurnReply::ids`, lib.rs:3579-3612).
* Successful admission (`Agents::queue`, lib.rs:2222-2237; awaited through `ask_at`, lib.rs:2100-2122).
* The driver's turn: start (lib.rs:3847-3889), acceptance of queued requests at a boundary, and the
  answer block at the turn's end (lib.rs:4232-4456): answer what was consumed, or hold it for a
  waited-on task; failure answers everything (`cancel_requests`, lib.rs:3122-3157). Stop
  answers through the watermark and also answers any requests the turn actually accepted.
* Pause (lib.rs:3235-3269), a stop while idle holding requests (lib.rs:3799-3831, 3186-3224), deletion
  (`delete_as`, lib.rs:2342-2483), and the end of the table (`Shared::close`, lib.rs:520-545;
  `attach_root`, lib.rs:1105-1117) where `Waiter::drop` rejects awaited answers (answer.rs:129-140).
* `settle_driver_requests` and `reply_to` (lib.rs:3044-3100, 2892-2910): an awaited request resolves its `Answer` (`Cell::offer`,
  answer.rs:66-82) unless that was let go; every other request is delivered to its requester's
  inbox (`reply_to_one`, lib.rs:2928-2940), or dropped when the requester has no inbox.
* The holder's side of an `Answer`: taking it (`Answer::poll`, answer.rs:224-237) and dropping it
  (`Answer::drop`, answer.rs:240-261, with `late_reply`, answer.rs:358-397).

What the model hides
* `Step.delete` is successful live settlement. A failure before manifest rename
  leaves the slot unchanged; a directory sync or stage failure after rename can
  retire the waiter locally without an inbox answer (lib.rs:2400-2417, 2450-2467).
  See `Bruh.Durable.Deletion` for tombstone replay, outside the live slot.
* Successful cancellation assumes any needed exact discard committed and the rejection
  could be transferred. A failed fence parks the waiter outside `pending` (lib.rs:3132-3156);
  a failed rejection transfer also parks any waiter and leaves the rejection owed
  (lib.rs:3056-3082, 4423-4424). Neither is a slot step here. Suspension marks pending
  waiters only for journalled slots taken by `Shared::close`, not slots already
  deleted (lib.rs:525-541, 972-985). Retirement of a marked
  waiter rejects locally without inbox fallback (answer.rs:103-105, 129-140, 240-246,
  279-280), also outside this model. So is the separate settlement of a durable preflight rejection (lib.rs:4207-4213,
  4281-4284, 4400-4405). See `Bruh.Durable.Inbox` for replay and `Bruh.Durable.Fold`
  for the saved obligation. A stale or non-durable discard that never informs the slot
  is outside `Step`; see `XStep` below.
* Only live delivery counts. A durable stage does not wake the requester. `Bruh.Durable.Awaited` models the requester-owned copy
  across restarts, separately from this live answer (lib.rs:3076-3097).
* A script's provisional take and its inbox fallback: the model treats a take as final. A take
  through a script's handoff is kept with its `Settle` (core/src/execution/handoffs.rs:160-175),
  and when the execution fails or is cancelled the answer it took goes to the requester's inbox
  after all (`Handoffs::fail`, `cancel`, handoffs.rs:235-243; `Settle::lost`, answer.rs:274-295).
* One slot: requests to different agents do not interact except through the table lock, and every
  transition here is one critical section of that lock (`Shared.table`, lib.rs:457). Deleting a
  subtree applies `Step.delete` to each of its slots in one critical section.
* Message text, the grouping of several requests of one requester into one inbox message (the
  ghost counter `inboxed` counts per request), notes, and replies passed uphill.
* IDs are dense zero-based ranks in this slot's admission order. The per-inbox
  order lock spans physical reservation, preparation and final admission (lib.rs:2166-2241).
  A reserved number is not pending; `Step.send` occurs only at enqueue and installation
  under the table lock (lib.rs:2222-2237; `crates/core/src/inbox.rs:434-454`). Refusal,
  preparation and other targets' allocations do not advance `next`. Cleanup and any
  recovery of an uncertain put are outside this live trace (lib.rs:2242-2263).
* At a cutoff, all pending IDs are at most their maximum (zero if empty) and all their
  ranks are below `next`. New admissions exceed that maximum, even a put in flight:
  no later reservation to this target can pass it. Gaps and settled IDs therefore
  do not matter. The numeric maximum may decrease, but settled requests never return.
  Recovered obligations form an initial prefix before new admissions (lib.rs:1385-1393).
* This models the request watermark, not `Notify` scheduling. Repeated idle signals replace
  the watermark; the model allows the driver either to use it for the next turn or to settle
  held work directly. A forward alone with no queued input has no numbered bookkeeping.
* Whether the requester still has an inbox is the parameter `gone` of each replying step.
* The turn itself (`Bruh.Loop.Turn`) and which input a boundary takes (`Bruh.Loop.Inbox`): a
  boundary takes a prefix of the queued requests (`Bruh.Loop.Inbox.no_overtaking`).
* Restart: requests recovered from a journal enter as `Step.restore` (lib.rs:1429-1572); whether
  one of them was already answered by the process that died is `Bruh.Durable`'s subject.
-/

namespace Bruh.Loop.Requests

/- Request numbers (`Request::id`, the `N` of `[request #N from X]`) and agent identities are
natural numbers. -/

/-- Models `answer::State` (crates/agents/src/answer.rs:52-61), with `none` for a request nobody
awaits (`Request::waiter` is `None`, lib.rs:817). -/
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

/-- Models `Request` (crates/agents/src/lib.rs:811-826). -/
structure Req where
  id : Nat
  sender : Nat
  /-- Accepted by an earlier life of the agent (lib.rs:818-820). -/
  carried : Bool
  /-- Held for a background task (lib.rs:821-825). -/
  held : Bool
  deriving DecidableEq, Repr

/-- Proof-side: pointwise update. -/
def upd {α : Type} (f : Nat → α) (k : Nat) (v : α) : Nat → α := fun i => if i = k then v else f i

@[simp] theorem upd_same {α : Type} (f : Nat → α) (k : Nat) (v : α) : upd f k v k = v := by
  simp [upd]

@[simp] theorem upd_other {α : Type} (f : Nat → α) {k i : Nat} (v : α) (h : i ≠ k) :
    upd f k v i = f i := by
  simp [upd, h]

/-- One agent's slot (`Slot`, crates/agents/src/lib.rs:732-774) with ghost delivery counters. -/
structure Slot where
  /-- The slot is in the table: not deleted, table not closed. -/
  alive : Bool
  /-- `State::Running` (lib.rs:329-334). -/
  running : Bool
  /-- `State::Paused`. -/
  paused : Bool
  /-- `Slot::pending` (lib.rs:749). -/
  pending : List Req
  /-- The request envelopes still queued in the agent's inbox, in order. -/
  inbox : List Nat
  /-- `TurnReply::ids` of the running turn (lib.rs:3582). -/
  consumed : List Nat
  /-- Exclusive frontier of admissions to this slot. For Stop it represents
  `Slot::request_watermark` (lib.rs:777-779), not `Table::next_request`. -/
  next : Nat
  /-- Watermark with an idle Stop permit (`idle_stop_through`, lib.rs:753-754, 3177). -/
  idleCut : Option Nat := none
  /-- Watermark used if the running turn is interrupted (`stop_through`, lib.rs:3873-3886). -/
  cut : Nat := 0
  /-- The `Answer` cell of each request. -/
  cell : Nat → Cell
  /-- Ghost: inbox replies delivered to the requester for this request. -/
  inboxed : Nat → Nat
  /-- Ghost: times the holder of the `Answer` received the outcome. -/
  taken : Nat → Nat
  /-- Ghost: the reply was dropped because its requester has no inbox any more or the session
  ended (lib.rs:2929-2931, answer.rs:369-372, answer.rs:129-140). -/
  lost : Nat → Bool

/-- Live delivery of one request (crates/agents/src/lib.rs:2894-2902, 2928-2940, 3076-3097). -/
def replyOne (gone : Nat → Bool) (s : Slot) (r : Req) : Slot :=
  if s.cell r.id = .waiting then { s with cell := upd s.cell r.id .ready }
  else if gone r.sender = true then { s with lost := upd s.lost r.id true }
  else { s with inboxed := upd s.inboxed r.id (s.inboxed r.id + 1) }

/-- Models `reply_to` (crates/agents/src/lib.rs:2892-2910). -/
def replyAll (gone : Nat → Bool) (s : Slot) (rs : List Req) : Slot := rs.foldl (replyOne gone) s

theorem replyOne_frame (gone : Nat → Bool) (s : Slot) (r : Req) :
    (replyOne gone s r).alive = s.alive ∧ (replyOne gone s r).running = s.running ∧
    (replyOne gone s r).paused = s.paused ∧ (replyOne gone s r).pending = s.pending ∧
    (replyOne gone s r).inbox = s.inbox ∧ (replyOne gone s r).consumed = s.consumed ∧
    (replyOne gone s r).next = s.next ∧ (replyOne gone s r).taken = s.taken := by
  unfold replyOne
  split
  · simp
  · split <;> simp

theorem replyAll_frame (gone : Nat → Bool) (s : Slot) (rs : List Req) :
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

theorem replyOne_other (gone : Nat → Bool) (s : Slot) (r : Req) {i : Nat} (h : i ≠ r.id) :
    (replyOne gone s r).cell i = s.cell i ∧ (replyOne gone s r).inboxed i = s.inboxed i ∧
    (replyOne gone s r).lost i = s.lost i := by
  unfold replyOne
  split
  · simp [h]
  · split <;> simp [h]

/-- Replying leaves every other request's answer untouched. -/
theorem replyAll_other (gone : Nat → Bool) (s : Slot) (rs : List Req) {i : Nat}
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

/-- What replying does to one request's answer (crates/agents/src/lib.rs:2894-2909). -/
theorem replyOne_self (gone : Nat → Bool) (s : Slot) (r : Req) :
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
theorem replyAll_mem (gone : Nat → Bool) (s : Slot) (rs : List Req)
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

/-! ## The slot as a system -/

/-- Proof-side: the request numbers of a list of requests. -/
def ids (rs : List Req) : List Nat := rs.map Req.id

theorem mem_ids {rs : List Req} {i : Nat} : i ∈ ids rs ↔ ∃ r ∈ rs, r.id = i := by
  simp [ids]

/-- The ending turn serves this request (crates/agents/src/lib.rs:4286-4288): it was carried over
a restart, is held for a task, or the turn consumed it. -/
def served (s : Slot) (r : Req) : Bool := r.carried || r.held || decide (r.id ∈ s.consumed)

/-- `request.held = Some(task)` (crates/agents/src/lib.rs:4294-4297). -/
def hold (r : Req) : Req := { r with held := true }

/-- With successful fences and delivery, models `cancel_requests` (crates/agents/src/lib.rs:3122-3157) followed by `reply_to`: every
request the agent holds is answered, and those it had not read leave its queue. -/
def answerAll (gone : Nat → Bool) (s : Slot) : Slot :=
  replyAll gone
    { s with pending := [], inbox := s.inbox.filter (fun i => decide (i ∉ ids s.pending)) } s.pending

/-- For pending requests the inclusive `id ≤ through` test corresponds to
`rank < cut` here (crates/agents/src/lib.rs:777-779, 3197-3199, 4309-4311). An idle stop
does not consult the previous turn's consumed ids. -/
def stopped (s : Slot) (r : Req) : Bool :=
  if s.running then decide (r.id < s.cut) || decide (r.id ∈ s.consumed)
  else decide (r.id < s.idleCut.getD 0)

/-- With successful fences and delivery, `cancel_matching_requests` and `reply_to` (crates/agents/src/lib.rs:3126-3157,
3197-3199, 4309-4311). Accepted inputs have already left the queue. -/
def stop (gone : Nat → Bool) (s : Slot) : Slot :=
  replyAll gone { s with
    running := false, idleCut := none, pending := s.pending.filter (fun r => !stopped s r)
    inbox := s.inbox.filter (fun i => decide ((if s.running then s.cut else s.idleCut.getD 0) ≤ i)) }
    (s.pending.filter (stopped s))

/-- Models the answer block of a turn that ended normally (crates/agents/src/lib.rs:4255,
4284-4314, 4400-4424). `waited` is `slot.operations.waited_on().is_some()` (task.rs:437-444).
This is also the numbered accounting projection of late Stop with `waited` set to false:
all served requests settle, possibly with different outcomes. `Bruh.Loop.Settlement` separates
those cases (lib.rs:4243-4262, 4445-4448). -/
def endOk (gone : Nat → Bool) (s : Slot) (waited : Bool) : Slot :=
  if s.pending.filter (served s) ≠ [] ∧ waited = true then
    { s with
      pending := (s.pending.filter (served s)).map hold ++ s.pending.filter (fun r => !served s r),
      running := false }
  else
    replyAll gone { s with pending := s.pending.filter (fun r => !served s r), running := false }
      (s.pending.filter (served s))

/-- Models the slot being dropped with the table (`Shared::close`, crates/agents/src/lib.rs:520-545;
`attach_root`, lib.rs:1117): nothing is replied; `Waiter::drop` rejects an `Answer` still waiting
(answer.rs:129-140). -/
def closeAll (s : Slot) : Slot :=
  { s with
    alive := false, running := false, pending := [], inbox := [],
    cell := fun i => if i ∈ ids s.pending ∧ s.cell i = .waiting then .ready else s.cell i,
    lost := fun i => if i ∈ ids s.pending ∧ s.cell i ≠ .waiting then true else s.lost i }

/-- Models `Answer::drop` (crates/agents/src/answer.rs:240-261): an unresolved answer is let go; a
resolved one never taken goes to the requester's inbox (`late_reply`, answer.rs:358-397), unless
the table generation changed or the requester is gone (`deliverable = false`). -/
def dropAnswer (s : Slot) (i : Nat) (deliverable : Bool) : Slot :=
  if s.cell i = .ready then
    if deliverable = true then
      { s with cell := upd s.cell i .released, inboxed := upd s.inboxed i (s.inboxed i + 1) }
    else { s with cell := upd s.cell i .released, lost := upd s.lost i true }
  else { s with cell := upd s.cell i .released }

/-- The transitions of one slot. Each is one critical section of the table lock
(crates/agents/src/lib.rs:457). -/
inductive Step : Slot → Slot → Prop
  /-- `Agents::queue` admits an ancestor's request (lib.rs:2222-2237) after rechecking
  pause (lib.rs:2138-2144, 2181-2193); `awaited` when it came through `ask_at` (lib.rs:2100-2122). -/
  | send (s : Slot) (sender : Nat) (awaited : Bool) : s.alive = true → s.paused = false →
      Step s { s with
        pending := s.pending ++ [⟨s.next, sender, false, false⟩], inbox := s.inbox ++ [s.next],
        cell := upd s.cell s.next (if awaited = true then .waiting else .none), next := s.next + 1 }
  /-- A request a reopened agent still owes (`recovered_requests`, lib.rs:1507-1530): carried by
  the turn it continues, or still held for a task. Nobody awaits it. -/
  | restore (s : Slot) (sender : Nat) (carried held : Bool) : s.alive = true →
      s.running = false → carried = true ∨ held = true →
      Step s { s with pending := s.pending ++ [⟨s.next, sender, carried, held⟩], next := s.next + 1 }
  /-- Idle Stop records the admitted frontier with the permit (lib.rs:3161-3180).
  `other` accounts for a queued input that is not a request. -/
  | signalIdle (s : Slot) (other : Bool) : s.alive = true → s.running = false → s.paused = false →
      (s.pending ≠ [] ∨ other = true) → Step s { s with idleCut := some s.next }
  /-- Running uses the idle cutoff if present, else the admitted frontier at
  publication (lib.rs:3847-3889). -/
  | start (s : Slot) : s.alive = true → s.running = false → s.paused = false →
      Step s { s with running := true, consumed := [], cut := s.idleCut.getD s.next, idleCut := none }
  /-- The running turn accepts the first `k` queued requests at a boundary; the watcher records
  their ids (lib.rs:3602-3612, 3925). -/
  | accept (s : Slot) (k : Nat) : s.alive = true → s.running = true →
      Step s { s with consumed := s.consumed ++ s.inbox.take k, inbox := s.inbox.drop k }
  /-- The turn ended normally (lib.rs:4220-4221, 4255, 4284-4314, 4400-4424). -/
  | endOk (s : Slot) (gone : Nat → Bool) (waited : Bool) : s.alive = true → s.running = true →
      Step s (endOk gone s waited)
  /-- The turn failed (lib.rs:4222-4230, 4312); `pause`: it failed before reading
  anything with input still queued (lib.rs:4439-4444). -/
  | endErr (s : Slot) (gone : Nat → Bool) (pause : Bool) : s.alive = true → s.running = true →
      Step s { answerAll gone s with running := false, paused := pause }
  /-- The agent cannot accept input: it pauses, answering what it holds (lib.rs:3858-3865,
  3235-3269). -/
  | pauseIdle (s : Slot) (gone : Nat → Bool) : s.alive = true → s.running = false →
      Step s { answerAll gone s with paused := true, idleCut := none }
  /-- A Stop wins the running turn (lib.rs:4309-4311). -/
  | stopRunning (s : Slot) (gone : Nat → Bool) : s.alive = true → s.running = true →
      Step s (stop gone s)
  /-- The idle driver consumes the permit while work is held (lib.rs:3812-3824, 3197-3199).
  An unnumbered forward is outside the ledger; only its presence matters here. -/
  | stopHeld (s : Slot) (gone : Nat → Bool) (forward : Bool) : s.alive = true → s.running = false →
      s.idleCut.isSome = true → (forward = true ∨ ∃ r ∈ s.pending, r.held = true) → Step s (stop gone s)
  /-- Successful `Agents::delete_as` and transfers (lib.rs:2342-2483): the slot leaves the table and everything it holds is
  answered `was deleted`, in one critical section. -/
  | delete (s : Slot) (gone : Nat → Bool) : s.alive = true →
      Step s { answerAll gone s with alive := false, running := false }
  /-- The table ends (`Shared::close`, lib.rs:520-545; `attach_root`, lib.rs:1105-1117). -/
  | close (s : Slot) : s.alive = true → Step s (closeAll s)
  /-- `Agents::human_input` (lib.rs:2520-2530). -/
  | resume (s : Slot) : Step s { s with paused := false }
  /-- The holder takes a resolved answer (`Answer::poll`, answer.rs:224-237; through
  `Handoffs::poll`, core/src/execution/handoffs.rs:149-183). -/
  | poll (s : Slot) (i : Nat) : s.cell i = .ready →
      Step s { s with cell := upd s.cell i .taken, taken := upd s.taken i (s.taken i + 1) }
  /-- The holder drops its `Answer` (answer.rs:240-261; `Handoffs::finish` / `cancel`,
  handoffs.rs:227-243). -/
  | drop (s : Slot) (i : Nat) (deliverable : Bool) : s.cell i = .waiting ∨ s.cell i = .ready →
      Step s (dropAnswer s i deliverable)

/-- A new slot (`Agents::install`, lib.rs:1865-1896). -/
def Slot.init : Slot :=
  { alive := true, running := false, paused := false, pending := [], inbox := [], consumed := [],
    next := 0, cell := fun _ => .none, inboxed := fun _ => 0, taken := fun _ => 0,
    lost := fun _ => false }

/-- Proof-side: reachable from a new slot. -/
inductive Reach : Slot → Prop
  | init : Reach Slot.init
  | step {s t : Slot} : Reach s → Step s t → Reach t

/-! ## The invariant -/

/-- Proof-side: a request still owed. Nothing was delivered for it, and its `Answer`, if any,
is unresolved or was let go. -/
def OwedV (c : Cell) (ib tk : Nat) (lo : Bool) : Prop :=
  (c = .none ∨ c = .waiting ∨ c = .released) ∧ ib = 0 ∧ tk = 0 ∧ lo = false

/-- Proof-side: a request number that is not owed. Never used, or answered in exactly one
place. -/
def SettledV (fresh : Prop) (c : Cell) (ib tk : Nat) (lo : Bool) : Prop :=
  (fresh ∧ c = .none ∧ ib = 0 ∧ tk = 0 ∧ lo = false) ∨
  (¬fresh ∧
    (((c = .none ∨ c = .released) ∧ ib = 1 ∧ tk = 0 ∧ lo = false) ∨   -- one inbox reply
     (c = .ready ∧ ib = 0 ∧ tk = 0 ∧ lo = false) ∨                    -- resolved, waiting to be taken
     (c = .taken ∧ ib = 0 ∧ tk = 1 ∧ lo = false) ∨                    -- taken by its holder
     ((c = .none ∨ c = .released) ∧ ib = 0 ∧ tk = 0 ∧ lo = true)))    -- dropped: nobody to tell

/-- Proof-side: `OwedV` of a slot's request. -/
def Owed (s : Slot) (i : Nat) : Prop := OwedV (s.cell i) (s.inboxed i) (s.taken i) (s.lost i)

/-- Proof-side: `SettledV` of a slot's request number. -/
def Settled (s : Slot) (i : Nat) : Prop :=
  SettledV (s.next ≤ i) (s.cell i) (s.inboxed i) (s.taken i) (s.lost i)

/-- Proof-side: the invariant of a slot. -/
structure Inv (s : Slot) : Prop where
  nodup : (ids s.pending).Nodup
  lt : ∀ r ∈ s.pending, r.id < s.next
  inbox_nodup : s.inbox.Nodup
  /-- A queued request is still owed and was not read. -/
  inbox_owed : ∀ i ∈ s.inbox, ∃ r ∈ s.pending, r.id = i ∧ r.held = false ∧ r.carried = false
  inbox_fresh : ∀ i ∈ s.inbox, i ∉ s.consumed
  consumed_lt : ∀ i ∈ s.consumed, i < s.next
  /-- An owed request is held for a task, carried by the continued turn, still queued, or being
  served by the running turn: something will end with it answered. -/
  reachable : ∀ r ∈ s.pending,
    r.held = true ∨ r.carried = true ∨ r.id ∈ s.inbox ∨ (s.running = true ∧ r.id ∈ s.consumed)
  owed : ∀ r ∈ s.pending, Owed s r.id
  settled : ∀ i, i ∉ ids s.pending → Settled s i
  /-- A slot that left the table owes nothing and has nothing queued. -/
  dead : s.alive = false → s.pending = [] ∧ s.inbox = []

/-- What `reply_to` does to an owed request settles it, in exactly one place. -/
theorem reply_settles {c : Cell} {ib tk : Nat} {lo : Bool} (g : Bool) (h : OwedV c ib tk lo) :
    SettledV False (if c = .waiting then .ready else c)
      (if c ≠ .waiting ∧ g = false then ib + 1 else ib) tk
      (if c ≠ .waiting ∧ g = true then true else lo) := by
  obtain ⟨hc, rfl, rfl, rfl⟩ := h
  right
  refine ⟨fun h => h, ?_⟩
  rcases hc with rfl | rfl | rfl <;> cases g <;> simp

theorem settled_mono {P Q : Prop} {c : Cell} {ib tk : Nat} {lo : Bool} (hpq : P → Q) (hqp : ¬P → ¬Q)
    (h : SettledV P c ib tk lo) : SettledV Q c ib tk lo := by
  rcases h with ⟨hp, h⟩ | ⟨hp, h⟩
  · exact Or.inl ⟨hpq hp, h⟩
  · exact Or.inr ⟨hqp hp, h⟩

theorem eq_of_nodup_ids {rs : List Req} (hn : (ids rs).Nodup) {a b : Req} (ha : a ∈ rs) (hb : b ∈ rs)
    (h : a.id = b.id) : a = b := by
  induction rs with
  | nil => simp at ha
  | cons x rest ih =>
    simp only [ids, List.map_cons, List.nodup_cons] at hn
    rcases List.mem_cons.mp ha with rfl | ha' <;> rcases List.mem_cons.mp hb with rfl | hb'
    · rfl
    · exact absurd (List.mem_map.mpr ⟨b, hb', h.symm⟩) hn.1
    · exact absurd (List.mem_map.mpr ⟨a, ha', h⟩) hn.1
    · exact ih hn.2 ha' hb'

theorem not_mem_ids_filter {rs : List Req} {p : Req → Bool} {i : Nat} (hn : (ids rs).Nodup)
    (hi : i ∈ ids (rs.filter p)) : i ∉ ids (rs.filter (fun r => !p r)) := by
  intro h2
  rcases mem_ids.mp hi with ⟨r, hr, rfl⟩
  rcases mem_ids.mp h2 with ⟨r', hr', heq⟩
  simp only [List.mem_filter] at hr hr'
  have : r' = r := eq_of_nodup_ids hn hr'.1 hr.1 heq
  subst this
  simp [hr.2] at hr'

theorem ids_filter_sublist (rs : List Req) (p : Req → Bool) : (ids (rs.filter p)).Sublist (ids rs) :=
  List.filter_sublist.map _

theorem mem_ids_split {rs : List Req} (p : Req → Bool) {i : Nat} (h : i ∈ ids rs) :
    i ∈ ids (rs.filter p) ∨ i ∈ ids (rs.filter (fun r => !p r)) := by
  rcases mem_ids.mp h with ⟨r, hr, rfl⟩
  by_cases hp : p r = true
  · exact Or.inl (mem_ids.mpr ⟨r, by simp [hr, hp], rfl⟩)
  · exact Or.inr (mem_ids.mpr ⟨r, by simp [hr, hp], rfl⟩)

/-- A state that owes nothing and has nothing queued satisfies the invariant once every request
number is settled. -/
theorem inv_of_empty {t : Slot} (hp : t.pending = []) (hi : t.inbox = [])
    (hc : ∀ i ∈ t.consumed, i < t.next) (hs : ∀ i, Settled t i) : Inv t := by
  refine ⟨by simp [hp, ids], by simp [hp], by simp [hi], by simp [hi], by simp [hi], hc,
    by simp [hp], by simp [hp], fun i _ => hs i, fun _ => ⟨hp, hi⟩⟩

/-- Answering everything settles every request number. -/
theorem answerAll_spec (gone : Nat → Bool) (s : Slot) (inv : Inv s) :
    (answerAll gone s).pending = [] ∧ (answerAll gone s).inbox = [] ∧
    (answerAll gone s).next = s.next ∧ (answerAll gone s).consumed = s.consumed ∧
    (answerAll gone s).alive = s.alive ∧ (answerAll gone s).running = s.running ∧
    (answerAll gone s).paused = s.paused ∧ (∀ i, Settled (answerAll gone s) i) := by
  have hf := replyAll_frame gone
    { s with pending := [], inbox := s.inbox.filter (fun i => decide (i ∉ ids s.pending)) } s.pending
  have hinbox : s.inbox.filter (fun i => decide (i ∉ ids s.pending)) = [] := by
    rw [List.filter_eq_nil_iff]
    intro i hi
    rcases inv.inbox_owed i hi with ⟨r, hr, rfl, _⟩
    simp [mem_ids.mpr ⟨r, hr, rfl⟩]
  refine ⟨hf.2.2.2.1, ?_, hf.2.2.2.2.2.2.1, hf.2.2.2.2.2.1, hf.1, hf.2.1, hf.2.2.1, ?_⟩
  · unfold answerAll
    rw [hf.2.2.2.2.1]
    exact hinbox
  · intro i
    unfold Settled
    unfold answerAll
    rw [hf.2.2.2.2.2.2.1, hf.2.2.2.2.2.2.2]
    by_cases hi : i ∈ ids s.pending
    · rcases mem_ids.mp hi with ⟨r, hr, rfl⟩
      have hm := replyAll_mem gone
        { s with pending := [], inbox := s.inbox.filter (fun i => decide (i ∉ ids s.pending)) }
        s.pending inv.nodup hr
      rw [hm.1, hm.2.1, hm.2.2]
      have := reply_settles (gone r.sender) (inv.owed r hr)
      exact settled_mono (fun h => h.elim) (fun _ h => Nat.not_le.mpr (inv.lt r hr) h) this
    · have ho := replyAll_other gone
        { s with pending := [], inbox := s.inbox.filter (fun i => decide (i ∉ ids s.pending)) }
        s.pending (i := i) (fun r hr heq => hi (mem_ids.mpr ⟨r, hr, heq.symm⟩))
      rw [ho.1, ho.2.1, ho.2.2]
      exact inv.settled i hi

theorem nodup_take_drop {l : List Nat} (h : l.Nodup) (k : Nat) {i : Nat} (hi : i ∈ l.drop k) :
    i ∉ l.take k := by
  intro ht
  have := List.take_append_drop k l
  rw [← this, List.nodup_append] at h
  exact h.2.2 i ht i hi rfl

/-- Success and Stop both answer a partition of the pending requests. The rest must
still be reachable, and the remaining inbox may contain only their unread entries. -/
theorem filtered_inv (gone : Nat → Bool) (s : Slot) (inv : Inv s) (halive : s.alive = true)
    (p : Req → Bool) (inbox : List Nat) (idle : Option Nat) (sub : inbox.Sublist s.inbox)
    (hi : ∀ i ∈ inbox, ∃ r ∈ s.pending.filter (fun r => !p r),
      r.id = i ∧ r.held = false ∧ r.carried = false)
    (hr : ∀ r ∈ s.pending.filter (fun r => !p r),
      r.held = true ∨ r.carried = true ∨ r.id ∈ inbox) :
    Inv (replyAll gone { s with
      running := false, idleCut := idle, inbox := inbox,
      pending := s.pending.filter (fun r => !p r) } (s.pending.filter p)) := by
  let keep := { s with
    running := false, idleCut := idle, inbox := inbox, pending := s.pending.filter (fun r => !p r) }
  have hf := replyAll_frame gone keep (s.pending.filter p)
  have hnd : (ids (s.pending.filter p)).Nodup := inv.nodup.sublist (ids_filter_sublist _ _)
  change Inv (replyAll gone keep (s.pending.filter p))
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [hf.2.2.2.1]
    exact inv.nodup.sublist (ids_filter_sublist _ _)
  · rw [hf.2.2.2.1, hf.2.2.2.2.2.2.1]
    intro r hr
    exact inv.lt r (List.mem_filter.mp hr).1
  · rw [hf.2.2.2.2.1]
    exact inv.inbox_nodup.sublist sub
  · rw [hf.2.2.2.1, hf.2.2.2.2.1]
    exact hi
  · rw [hf.2.2.2.2.1, hf.2.2.2.2.2.1]
    exact fun i h => inv.inbox_fresh i (sub.subset h)
  · rw [hf.2.2.2.2.2.1, hf.2.2.2.2.2.2.1]
    exact inv.consumed_lt
  · rw [hf.2.2.2.1, hf.2.2.2.2.1]
    intro r h
    rcases hr r h with h | h | h
    · exact Or.inl h
    · exact Or.inr (Or.inl h)
    · exact Or.inr (Or.inr (Or.inl h))
  · rw [hf.2.2.2.1]
    intro r hr
    have hne : ∀ r' ∈ s.pending.filter p, r.id ≠ r'.id := by
      intro r' hr' heq
      have h1 : r.id ∈ ids (s.pending.filter p) := mem_ids.mpr ⟨r', hr', heq.symm⟩
      exact not_mem_ids_filter inv.nodup h1 (mem_ids.mpr ⟨r, hr, rfl⟩)
    have ho := replyAll_other gone
      keep
      (s.pending.filter p) hne
    unfold Owed
    rw [ho.1, ho.2.1, ho.2.2, hf.2.2.2.2.2.2.2]
    exact inv.owed r (List.mem_filter.mp hr).1
  · rw [hf.2.2.2.1]
    intro i hi
    unfold Settled
    rw [hf.2.2.2.2.2.2.1, hf.2.2.2.2.2.2.2]
    by_cases hp : i ∈ ids s.pending
    · rcases mem_ids_split p hp with h1 | h1
      · rcases mem_ids.mp h1 with ⟨r, hr, rfl⟩
        have hm := replyAll_mem gone
          keep
          (s.pending.filter p) hnd hr
        rw [hm.1, hm.2.1, hm.2.2]
        have hr0 := (List.mem_filter.mp hr).1
        have := reply_settles (gone r.sender) (inv.owed r hr0)
        exact settled_mono (fun h => h.elim) (fun _ h => Nat.not_le.mpr (inv.lt r hr0) h) this
      · exact absurd h1 hi
    · have ho := replyAll_other gone
        keep
        (s.pending.filter p) (i := i)
        (fun r hr heq => hp (mem_ids.mpr ⟨r, (List.mem_filter.mp hr).1, heq.symm⟩))
      rw [ho.1, ho.2.1, ho.2.2]
      exact inv.settled i hp
  · intro hd
    rw [hf.1] at hd
    simp [keep, halive] at hd

theorem stop_inv (gone : Nat → Bool) (s : Slot) (inv : Inv s) (halive : s.alive = true) :
    Inv (stop gone s) := by
  refine filtered_inv gone s inv halive (stopped s) _ none List.filter_sublist ?_ ?_
  · intro i hi
    obtain ⟨hi, hcut⟩ := List.mem_filter.mp hi
    obtain ⟨r, hr, rfl, hh, hc⟩ := inv.inbox_owed i hi
    refine ⟨r, List.mem_filter.mpr ⟨hr, ?_⟩, rfl, hh, hc⟩
    cases h : s.running <;> simp [h, stopped, inv.inbox_fresh _ hi] at hcut ⊢ <;> exact hcut
  · intro r hr
    obtain ⟨hr, hn⟩ := List.mem_filter.mp hr
    rcases inv.reachable r hr with h | h | h | h
    · exact Or.inl h
    · exact Or.inr (Or.inl h)
    · refine Or.inr (Or.inr (List.mem_filter.mpr ⟨h, ?_⟩))
      cases hs : s.running <;> simp [stopped, hs, inv.inbox_fresh _ h] at hn ⊢ <;> exact hn
    · simp [stopped, h.1, h.2] at hn

theorem step_inv {s t : Slot} (h : Step s t) (inv : Inv s) : Inv t := by
  cases h with
  | send sender awaited halive hpaused =>
    have hnext : s.next ∉ ids s.pending := fun hm => by
      rcases mem_ids.mp hm with ⟨r, hr, heq⟩
      have := inv.lt r hr
      omega
    have hset := inv.settled s.next hnext
    have hfresh : s.cell s.next = .none ∧ s.inboxed s.next = 0 ∧ s.taken s.next = 0 ∧ s.lost s.next = false := by
      rcases hset with ⟨_, h⟩ | ⟨hn, _⟩
      · exact h
      · exact absurd (Nat.le_refl _) hn
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
    · simp only [ids, List.map_append, List.map_cons, List.map_nil]
      rw [List.nodup_append]
      refine ⟨inv.nodup, by simp, ?_⟩
      intro a ha b hb
      simp only [List.mem_singleton] at hb
      subst hb
      intro heq
      subst heq
      exact hnext ha
    · intro r hr
      simp only [List.mem_append, List.mem_singleton] at hr
      rcases hr with hr | rfl
      · exact Nat.lt_succ_of_lt (inv.lt r hr)
      · exact Nat.lt_succ_self _
    · rw [List.nodup_append]
      refine ⟨inv.inbox_nodup, by simp, ?_⟩
      intro a ha b hb
      simp only [List.mem_singleton] at hb
      subst hb
      intro heq
      subst heq
      rcases inv.inbox_owed _ ha with ⟨r, hr, heq, _⟩
      exact hnext (mem_ids.mpr ⟨r, hr, heq⟩)
    · intro i hi
      simp only [List.mem_append, List.mem_singleton] at hi
      rcases hi with hi | rfl
      · rcases inv.inbox_owed i hi with ⟨r, hr, h1, h2, h3⟩
        exact ⟨r, List.mem_append_left _ hr, h1, h2, h3⟩
      · exact ⟨⟨s.next, sender, false, false⟩, by simp, rfl, rfl, rfl⟩
    · intro i hi
      simp only [List.mem_append, List.mem_singleton] at hi
      rcases hi with hi | rfl
      · exact inv.inbox_fresh i hi
      · intro hc
        have := inv.consumed_lt _ hc
        omega
    · intro i hi
      exact Nat.lt_succ_of_lt (inv.consumed_lt i hi)
    · intro r hr
      simp only [List.mem_append, List.mem_singleton] at hr
      rcases hr with hr | rfl
      · rcases inv.reachable r hr with h | h | h | h
        · exact Or.inl h
        · exact Or.inr (Or.inl h)
        · exact Or.inr (Or.inr (Or.inl (List.mem_append_left _ h)))
        · exact Or.inr (Or.inr (Or.inr h))
      · exact Or.inr (Or.inr (Or.inl (by simp)))
    · intro r hr
      simp only [List.mem_append, List.mem_singleton] at hr
      rcases hr with hr | rfl
      · have hne : r.id ≠ s.next := Nat.ne_of_lt (inv.lt r hr)
        have := inv.owed r hr
        simpa [Owed, upd_other _ _ hne] using this
      · simp only [Owed, upd_same]
        refine ⟨?_, hfresh.2.1, hfresh.2.2.1, hfresh.2.2.2⟩
        cases awaited <;> simp
    · intro i hi
      have hi' : i ∉ ids s.pending ∧ i ≠ s.next := by
        simp only [ids, List.map_append, List.map_cons, List.map_nil, List.mem_append,
          List.mem_singleton, not_or] at hi
        exact ⟨hi.1, hi.2⟩
      have := inv.settled i hi'.1
      simp only [Settled, upd_other _ _ hi'.2]
      exact settled_mono (fun h => by omega) (fun h => by omega) this
    · intro hd
      simp [halive] at hd
  | restore sender carried held halive hrun hch =>
    have hnext : s.next ∉ ids s.pending := fun hm => by
      rcases mem_ids.mp hm with ⟨r, hr, heq⟩
      have := inv.lt r hr
      omega
    have hset := inv.settled s.next hnext
    have hfresh : s.cell s.next = .none ∧ s.inboxed s.next = 0 ∧ s.taken s.next = 0 ∧ s.lost s.next = false := by
      rcases hset with ⟨_, h⟩ | ⟨hn, _⟩
      · exact h
      · exact absurd (Nat.le_refl _) hn
    refine ⟨?_, ?_, inv.inbox_nodup, ?_, inv.inbox_fresh, ?_, ?_, ?_, ?_, ?_⟩
    · simp only [ids, List.map_append, List.map_cons, List.map_nil]
      rw [List.nodup_append]
      refine ⟨inv.nodup, by simp, ?_⟩
      intro a ha b hb
      simp only [List.mem_singleton] at hb
      subst hb
      intro heq
      subst heq
      exact hnext ha
    · intro r hr
      simp only [List.mem_append, List.mem_singleton] at hr
      rcases hr with hr | rfl
      · exact Nat.lt_succ_of_lt (inv.lt r hr)
      · exact Nat.lt_succ_self _
    · intro i hi
      rcases inv.inbox_owed i hi with ⟨r, hr, h1, h2, h3⟩
      exact ⟨r, List.mem_append_left _ hr, h1, h2, h3⟩
    · intro i hi
      exact Nat.lt_succ_of_lt (inv.consumed_lt i hi)
    · intro r hr
      simp only [List.mem_append, List.mem_singleton] at hr
      rcases hr with hr | rfl
      · exact inv.reachable r hr
      · rcases hch with h | h
        · exact Or.inr (Or.inl h)
        · exact Or.inl h
    · intro r hr
      simp only [List.mem_append, List.mem_singleton] at hr
      rcases hr with hr | rfl
      · exact inv.owed r hr
      · exact ⟨Or.inl hfresh.1, hfresh.2.1, hfresh.2.2.1, hfresh.2.2.2⟩
    · intro i hi
      have hi' : i ∉ ids s.pending ∧ i ≠ s.next := by
        simp only [ids, List.map_append, List.map_cons, List.map_nil, List.mem_append,
          List.mem_singleton, not_or] at hi
        exact ⟨hi.1, hi.2⟩
      have := inv.settled i hi'.1
      exact settled_mono (P := s.next ≤ i) (Q := s.next + 1 ≤ i) (fun h => by omega) (fun h => by omega) this
    · intro hd
      simp [halive] at hd
  | signalIdle other halive hrun hpaused hwork =>
    exact ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, inv.inbox_fresh, inv.consumed_lt,
      inv.reachable, inv.owed, inv.settled, inv.dead⟩
  | start halive hrun hpaused =>
    refine ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, by simp, by simp, ?_, inv.owed,
      inv.settled, inv.dead⟩
    intro r hr
    rcases inv.reachable r hr with h | h | h | h
    · exact Or.inl h
    · exact Or.inr (Or.inl h)
    · exact Or.inr (Or.inr (Or.inl h))
    · simp [hrun] at h
  | accept k halive hrun =>
    refine ⟨inv.nodup, inv.lt, inv.inbox_nodup.sublist (List.drop_sublist _ _), ?_, ?_, ?_, ?_,
      inv.owed, inv.settled, ?_⟩
    · intro i hi
      exact inv.inbox_owed i (List.mem_of_mem_drop hi)
    · intro i hi hc
      simp only [List.mem_append] at hc
      rcases hc with hc | hc
      · exact inv.inbox_fresh i (List.mem_of_mem_drop hi) hc
      · exact nodup_take_drop inv.inbox_nodup k hi hc
    · intro i hi
      simp only [List.mem_append] at hi
      rcases hi with hi | hi
      · exact inv.consumed_lt i hi
      · rcases inv.inbox_owed i (List.mem_of_mem_take hi) with ⟨r, hr, rfl, _⟩
        exact inv.lt r hr
    · intro r hr
      rcases inv.reachable r hr with h | h | h | h
      · exact Or.inl h
      · exact Or.inr (Or.inl h)
      · have : r.id ∈ s.inbox.take k ++ s.inbox.drop k := by rw [List.take_append_drop]; exact h
        rcases List.mem_append.mp this with h | h
        · exact Or.inr (Or.inr (Or.inr ⟨hrun, List.mem_append_right _ h⟩))
        · exact Or.inr (Or.inr (Or.inl h))
      · exact Or.inr (Or.inr (Or.inr ⟨h.1, List.mem_append_left _ h.2⟩))
    · intro hd
      simp [halive] at hd
  | endOk gone waited halive hrun =>
    -- facts shared by both branches
    have hkeep_reach : ∀ r ∈ s.pending.filter (fun r => !served s r), r.id ∈ s.inbox := by
      intro r hr
      simp only [List.mem_filter, served, Bool.not_eq_true', Bool.or_eq_false_iff,
        decide_eq_false_iff_not] at hr
      rcases inv.reachable r hr.1 with h | h | h | h
      · simp [hr.2.1.2] at h
      · simp [hr.2.1.1] at h
      · exact h
      · exact absurd h.2 hr.2.2
    have hinbox_keep : ∀ i ∈ s.inbox, ∃ r ∈ s.pending.filter (fun r => !served s r),
        r.id = i ∧ r.held = false ∧ r.carried = false := by
      intro i hi
      rcases inv.inbox_owed i hi with ⟨r, hr, rfl, h2, h3⟩
      refine ⟨r, ?_, rfl, h2, h3⟩
      simp only [List.mem_filter, served, Bool.not_eq_true', Bool.or_eq_false_iff,
        decide_eq_false_iff_not]
      exact ⟨hr, ⟨h3, h2⟩, inv.inbox_fresh _ hi⟩
    unfold endOk
    split
    · -- held for the waited-on task
      have hids : ids ((s.pending.filter (served s)).map hold ++ s.pending.filter (fun r => !served s r))
          = ids (s.pending.filter (served s)) ++ ids (s.pending.filter (fun r => !served s r)) := by
        simp [ids, hold, Function.comp_def]
      have hperm : (ids (s.pending.filter (served s)) ++ ids (s.pending.filter (fun r => !served s r))).Perm
          (ids s.pending) := by
        have := List.filter_append_perm (served s) s.pending
        simpa [ids] using this.map Req.id
      refine ⟨?_, ?_, inv.inbox_nodup, ?_, inv.inbox_fresh, inv.consumed_lt, ?_, ?_, ?_, ?_⟩
      · rw [hids]
        exact hperm.nodup_iff.mpr inv.nodup
      · intro r hr
        simp only [List.mem_append, List.mem_map, List.mem_filter] at hr
        rcases hr with ⟨r', hr', rfl⟩ | hr
        · exact inv.lt r' hr'.1
        · exact inv.lt r hr.1
      · intro i hi
        rcases hinbox_keep i hi with ⟨r, hr, h1, h2, h3⟩
        exact ⟨r, List.mem_append_right _ hr, h1, h2, h3⟩
      · intro r hr
        simp only [List.mem_append, List.mem_map] at hr
        rcases hr with ⟨r', _, rfl⟩ | hr
        · exact Or.inl rfl
        · exact Or.inr (Or.inr (Or.inl (hkeep_reach r hr)))
      · intro r hr
        have hmem : r.id ∈ ids s.pending := by
          have : r.id ∈ ids ((s.pending.filter (served s)).map hold ++ s.pending.filter (fun r => !served s r)) :=
            mem_ids.mpr ⟨r, hr, rfl⟩
          rw [hids] at this
          exact hperm.mem_iff.mp this
        rcases mem_ids.mp hmem with ⟨r0, hr0, heq⟩
        have := inv.owed r0 hr0
        rw [heq] at this
        exact this
      · intro i hi
        have : i ∉ ids s.pending := by
          intro hm
          apply hi
          rw [hids]
          exact hperm.mem_iff.mpr hm
        exact inv.settled i this
      · intro hd
        simp [halive] at hd
    · exact filtered_inv gone s inv halive (served s) s.inbox s.idleCut (.refl _) hinbox_keep
        (fun r hr => Or.inr (Or.inr (hkeep_reach r hr)))
  | endErr gone pause halive hrun =>
    have hs := answerAll_spec gone s inv
    refine inv_of_empty hs.1 hs.2.1 ?_ hs.2.2.2.2.2.2.2
    show ∀ i ∈ (answerAll gone s).consumed, i < (answerAll gone s).next
    rw [hs.2.2.2.1, hs.2.2.1]
    exact inv.consumed_lt
  | pauseIdle gone halive hrun =>
    have hs := answerAll_spec gone s inv
    refine inv_of_empty hs.1 hs.2.1 ?_ hs.2.2.2.2.2.2.2
    show ∀ i ∈ (answerAll gone s).consumed, i < (answerAll gone s).next
    rw [hs.2.2.2.1, hs.2.2.1]
    exact inv.consumed_lt
  | stopHeld gone forward halive _ _ _ => exact stop_inv gone s inv halive
  | stopRunning gone halive _ => exact stop_inv gone s inv halive
  | delete gone halive =>
    have hs := answerAll_spec gone s inv
    refine inv_of_empty hs.1 hs.2.1 ?_ hs.2.2.2.2.2.2.2
    show ∀ i ∈ (answerAll gone s).consumed, i < (answerAll gone s).next
    rw [hs.2.2.2.1, hs.2.2.1]
    exact inv.consumed_lt
  | close halive =>
    refine inv_of_empty rfl rfl inv.consumed_lt ?_
    intro i
    show SettledV (s.next ≤ i) (if i ∈ ids s.pending ∧ s.cell i = .waiting then .ready else s.cell i)
      (s.inboxed i) (s.taken i) (if i ∈ ids s.pending ∧ s.cell i ≠ .waiting then true else s.lost i)
    by_cases hp : i ∈ ids s.pending
    · rcases mem_ids.mp hp with ⟨r, hr, rfl⟩
      obtain ⟨hc, h1, h2, h3⟩ := inv.owed r hr
      have hlt := inv.lt r hr
      right
      refine ⟨by omega, ?_⟩
      rcases hc with hc | hc | hc <;> simp [hp, hc, h1, h2, h3]
    · simp only [hp, false_and, ite_false]
      exact inv.settled i hp
  | resume =>
    exact ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, inv.inbox_fresh, inv.consumed_lt,
      inv.reachable, inv.owed, inv.settled, inv.dead⟩
  | poll i hready =>
    have hnp : i ∉ ids s.pending := by
      intro hm
      rcases mem_ids.mp hm with ⟨r, hr, rfl⟩
      obtain ⟨hc, _⟩ := inv.owed r hr
      rcases hc with hc | hc | hc <;> simp [hc] at hready
    refine ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, inv.inbox_fresh, inv.consumed_lt,
      inv.reachable, ?_, ?_, inv.dead⟩
    · intro r hr
      have hne : r.id ≠ i := fun heq => hnp (mem_ids.mpr ⟨r, hr, heq⟩)
      have := inv.owed r hr
      simpa [Owed, upd_other _ _ hne] using this
    · intro j hj
      by_cases hji : j = i
      · subst hji
        have := inv.settled j hj
        simp only [Settled, upd_same]
        rcases this with ⟨_, hc, _⟩ | ⟨hn, h⟩
        · simp [hc] at hready
        · right
          refine ⟨hn, ?_⟩
          rcases h with ⟨hc, _⟩ | ⟨_, h1, h2, h3⟩ | ⟨hc, _⟩ | ⟨hc, _⟩
          · rcases hc with hc | hc <;> simp [hc] at hready
          · simp [h1, h2, h3]
          · simp [hc] at hready
          · rcases hc with hc | hc <;> simp [hc] at hready
      · have := inv.settled j hj
        simpa [Settled, upd_other _ _ hji] using this
  | drop i deliverable hcell =>
    unfold dropAnswer
    by_cases hready : s.cell i = .ready
    · have hnp : i ∉ ids s.pending := by
        intro hm
        rcases mem_ids.mp hm with ⟨r, hr, rfl⟩
        obtain ⟨hc, _⟩ := inv.owed r hr
        rcases hc with hc | hc | hc <;> simp [hc] at hready
      have hset := inv.settled i hnp
      have hres : ¬ s.next ≤ i ∧ s.inboxed i = 0 ∧ s.taken i = 0 ∧ s.lost i = false := by
        rcases hset with ⟨_, hc, _⟩ | ⟨hn, h⟩
        · simp [hc] at hready
        · rcases h with ⟨hc, _⟩ | ⟨_, h1, h2, h3⟩ | ⟨hc, _⟩ | ⟨hc, _⟩
          · rcases hc with hc | hc <;> simp [hc] at hready
          · exact ⟨hn, h1, h2, h3⟩
          · simp [hc] at hready
          · rcases hc with hc | hc <;> simp [hc] at hready
      simp only [hready, ite_true]
      split
      · refine ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, inv.inbox_fresh, inv.consumed_lt,
          inv.reachable, ?_, ?_, inv.dead⟩
        · intro r hr
          have hne : r.id ≠ i := fun heq => hnp (mem_ids.mpr ⟨r, hr, heq⟩)
          have := inv.owed r hr
          simpa [Owed, upd_other _ _ hne] using this
        · intro j hj
          by_cases hji : j = i
          · subst hji
            simp only [Settled, upd_same]
            right
            exact ⟨hres.1, Or.inl ⟨Or.inr rfl, by simp [hres.2.1], hres.2.2.1, hres.2.2.2⟩⟩
          · have := inv.settled j hj
            simpa [Settled, upd_other _ _ hji] using this
      · refine ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, inv.inbox_fresh, inv.consumed_lt,
          inv.reachable, ?_, ?_, inv.dead⟩
        · intro r hr
          have hne : r.id ≠ i := fun heq => hnp (mem_ids.mpr ⟨r, hr, heq⟩)
          have := inv.owed r hr
          simpa [Owed, upd_other _ _ hne] using this
        · intro j hj
          by_cases hji : j = i
          · subst hji
            simp only [Settled, upd_same]
            right
            exact ⟨hres.1, Or.inr (Or.inr (Or.inr ⟨Or.inr rfl, hres.2.1, hres.2.2.1, rfl⟩))⟩
          · have := inv.settled j hj
            simpa [Settled, upd_other _ _ hji] using this
    · have hwait : s.cell i = .waiting := by
        rcases hcell with h | h
        · exact h
        · exact absurd h hready
      have hp : i ∈ ids s.pending := by
        apply Classical.byContradiction
        intro hnp
        rcases inv.settled i hnp with ⟨_, hc, _⟩ | ⟨_, h⟩
        · simp [hc] at hwait
        · rcases h with ⟨hc, _⟩ | ⟨hc, _⟩ | ⟨hc, _⟩ | ⟨hc, _⟩
          · rcases hc with hc | hc <;> simp [hc] at hwait
          · simp [hc] at hwait
          · simp [hc] at hwait
          · rcases hc with hc | hc <;> simp [hc] at hwait
      simp only [hready, ite_false]
      refine ⟨inv.nodup, inv.lt, inv.inbox_nodup, inv.inbox_owed, inv.inbox_fresh, inv.consumed_lt,
        inv.reachable, ?_, ?_, inv.dead⟩
      · intro r hr
        by_cases hri : r.id = i
        · obtain ⟨_, h1, h2, h3⟩ := inv.owed r hr
          simp only [Owed, hri, upd_same]
          rw [hri] at h1 h2 h3
          exact ⟨Or.inr (Or.inr rfl), h1, h2, h3⟩
        · have := inv.owed r hr
          simpa [Owed, upd_other _ _ hri] using this
      · intro j hj
        have hji : j ≠ i := fun heq => hj (heq ▸ hp)
        have := inv.settled j hj
        simpa [Settled, upd_other _ _ hji] using this

theorem inv_init : Inv Slot.init := by
  refine ⟨by simp [Slot.init, ids], by simp [Slot.init], by simp [Slot.init], by simp [Slot.init],
    by simp [Slot.init], by simp [Slot.init], by simp [Slot.init], by simp [Slot.init], ?_,
    by simp [Slot.init]⟩
  intro i _
  exact Or.inl ⟨Nat.zero_le _, rfl, rfl, rfl, rfl⟩

/-- The slot invariant holds in every reachable state. -/
theorem reach_inv {s : Slot} (h : Reach s) : Inv s := by
  induction h with
  | init => exact inv_init
  | step _ hs ih => exact step_inv hs ih

/-! ## Property 2: every request gets exactly one reply, or an explicit failure -/

/-- **At most once.** For final takes only (not provisional script observations), the inbox
replies delivered for a request and the times its `Answer` was taken add up to at most one. -/
theorem at_most_once {s : Slot} (h : Reach s) (i : Nat) : s.inboxed i + s.taken i ≤ 1 := by
  have inv := reach_inv h
  by_cases hp : i ∈ ids s.pending
  · rcases mem_ids.mp hp with ⟨r, hr, rfl⟩
    obtain ⟨_, h1, h2, _⟩ := inv.owed r hr
    omega
  · rcases inv.settled i hp with ⟨_, _, h1, h2, _⟩ | ⟨_, h⟩
    · omega
    · rcases h with ⟨_, h1, h2, _⟩ | ⟨_, h1, h2, _⟩ | ⟨_, h1, h2, _⟩ | ⟨_, h1, h2, _⟩ <;> omega

/-- **Never silently lost.** Every request ever sent is still owed, or was answered exactly once
(one inbox reply, or its `Answer` taken once), or is resolved in its `Answer` waiting to be taken
or dropped, or was dropped for an explicit reason: its requester has no inbox any more, or the
session ended. There is no other state. -/
theorem never_silently_lost {s : Slot} (h : Reach s) {i : Nat} (hi : i < s.next) :
    i ∈ ids s.pending ∨ s.inboxed i + s.taken i = 1 ∨ s.cell i = .ready ∨ s.lost i = true := by
  have inv := reach_inv h
  by_cases hp : i ∈ ids s.pending
  · exact Or.inl hp
  · right
    rcases inv.settled i hp with ⟨hn, _⟩ | ⟨_, h⟩
    · omega
    · rcases h with ⟨_, h1, h2, _⟩ | ⟨hc, _⟩ | ⟨_, h1, h2, _⟩ | ⟨_, _, _, hl⟩
      · exact Or.inl (by omega)
      · exact Or.inr (Or.inl hc)
      · exact Or.inl (by omega)
      · exact Or.inr (Or.inr hl)

/-- A request whose reply was dropped was never also delivered. -/
theorem lost_not_delivered {s : Slot} (h : Reach s) {i : Nat} (hl : s.lost i = true) :
    s.inboxed i = 0 ∧ s.taken i = 0 := by
  have inv := reach_inv h
  by_cases hp : i ∈ ids s.pending
  · rcases mem_ids.mp hp with ⟨r, hr, rfl⟩
    obtain ⟨_, _, _, h3⟩ := inv.owed r hr
    simp [h3] at hl
  · rcases inv.settled i hp with ⟨_, _, _, _, h3⟩ | ⟨_, h⟩
    · simp [h3] at hl
    · rcases h with ⟨_, _, _, h3⟩ | ⟨_, _, _, h3⟩ | ⟨_, _, _, h3⟩ | ⟨_, h1, h2, _⟩
      · simp [h3] at hl
      · simp [h3] at hl
      · simp [h3] at hl
      · exact ⟨h1, h2⟩

/-- **An answered request never runs.** A request still queued in the agent's inbox is still
owed; once a request was answered its envelope is no longer queued, so no later turn reads it. -/
theorem answered_never_runs {s : Slot} (h : Reach s) : ∀ i ∈ s.inbox, i ∈ ids s.pending := by
  intro i hi
  rcases (reach_inv h).inbox_owed i hi with ⟨r, hr, heq, _⟩
  exact mem_ids.mpr ⟨r, hr, heq⟩

/-- **An owed request is not stranded.** Every request still owed is held for a background task,
carried by the turn recovery continues, still queued in the agent's inbox (which wakes it), or
was consumed by the turn now running (whose end answers or holds it). -/
theorem owed_request_reachable {s : Slot} (h : Reach s) :
    ∀ r ∈ s.pending,
      r.held = true ∨ r.carried = true ∨ r.id ∈ s.inbox ∨ (s.running = true ∧ r.id ∈ s.consumed) :=
  (reach_inv h).reachable

/-- An `Answer` that is still waiting belongs to a request that is still owed. -/
theorem waiting_answer_is_owed {s : Slot} (h : Reach s) {i : Nat} (hw : s.cell i = .waiting) :
    i ∈ ids s.pending := by
  have inv := reach_inv h
  apply Classical.byContradiction
  intro hnp
  rcases inv.settled i hnp with ⟨_, hc, _⟩ | ⟨_, h⟩
  · simp [hc] at hw
  · rcases h with ⟨hc, _⟩ | ⟨hc, _⟩ | ⟨hc, _⟩ | ⟨hc, _⟩
    · rcases hc with hc | hc <;> simp [hc] at hw
    · simp [hc] at hw
    · simp [hc] at hw
    · rcases hc with hc | hc <;> simp [hc] at hw

/-- **No wait outlives its request.** When nothing is owed, no `Answer` is waiting. -/
theorem no_waiting_when_nothing_owed {s : Slot} (h : Reach s) (hp : s.pending = []) (i : Nat) :
    s.cell i ≠ .waiting := by
  intro hw
  have := waiting_answer_is_owed h hw
  simp [hp, ids] at this

/-- **Teardown resolves every wait.** A slot that left the table (deleted, or its table closed)
owes nothing, has nothing queued, and has no `Answer` left waiting: each was resolved with its
reply or with a failure. -/
theorem dead_slot_resolved {s : Slot} (h : Reach s) (hd : s.alive = false) :
    s.pending = [] ∧ s.inbox = [] ∧ ∀ i, s.cell i ≠ .waiting := by
  have := (reach_inv h).dead hd
  exact ⟨this.1, this.2, no_waiting_when_nothing_owed h this.1⟩

/-- Stop preserves exactly the unread requests after its watermark. In the zero-based
model that means ids at or above the saved next id. -/
theorem stop_unread (s : Slot) (gone : Nat → Bool) :
    (stop gone s).inbox = s.inbox.filter (fun i =>
      decide ((if s.running then s.cut else s.idleCut.getD 0) ≤ i)) :=
  (replyAll_frame gone _ _).2.2.2.2.1

/-- Even past the cutoff, a request the running turn actually consumed is settled. -/
theorem stop_answers_consumed {s : Slot} (h : Reach s) (gone : Nat → Bool)
    (hr : s.running = true) (r : Req) (hp : r ∈ s.pending) (hc : r.id ∈ s.consumed) :
    r.id ∉ ids (stop gone s).pending := by
  unfold stop
  rw [(replyAll_frame gone _ _).2.2.2.1]
  exact not_mem_ids_filter (reach_inv h).nodup
    (mem_ids.mpr ⟨r, List.mem_filter.mpr ⟨hp, by simp [stopped, hr, hc]⟩, rfl⟩)

/-- An idle Stop signal before publication, a second request before the driver starts,
then a stopped execution. The later request remains queued and its `Answer` still waits. -/
theorem idle_stop_preserves_later_request :
    ∃ s, Reach s ∧ s.running = false ∧ s.inbox = [1] ∧ ids s.pending = [1] ∧
      s.cell 0 = .ready ∧ s.cell 1 = .waiting := by
  refine ⟨_, .step (.step (.step (.step (.step .init
    (Step.send _ 7 true rfl rfl)) (Step.signalIdle _ false rfl rfl rfl (by decide)))
    (Step.send _ 7 true rfl rfl)) (Step.start _ rfl rfl rfl))
    (Step.stopRunning _ (fun _ => false) rfl rfl), ?_⟩
  decide

/-- **A failed turn answers everything.** After a failure, a pause or a deletion, nothing
is owed, nothing is queued and no `Answer` is waiting. Stop is separate. -/
theorem failure_answers_everything {s : Slot} (h : Reach s) (gone : Nat → Bool) :
    (answerAll gone s).pending = [] ∧ (answerAll gone s).inbox = [] ∧
      ∀ i, (answerAll gone s).cell i ≠ .waiting := by
  have hs := answerAll_spec gone s (reach_inv h)
  refine ⟨hs.1, hs.2.1, fun i hw => ?_⟩
  rcases hs.2.2.2.2.2.2.2 i with ⟨_, hc, _⟩ | ⟨_, h⟩
  · simp [hc] at hw
  · rcases h with ⟨hc, _⟩ | ⟨hc, _⟩ | ⟨hc, _⟩ | ⟨hc, _⟩
    · rcases hc with hc | hc <;> simp [hc] at hw
    · simp [hc] at hw
    · simp [hc] at hw
    · rcases hc with hc | hc <;> simp [hc] at hw

/-- **A finished turn answers what it served.** A turn that ends normally with no waited-on task
outstanding leaves owed exactly the requests it did not serve. -/
theorem ok_turn_answers_served (gone : Nat → Bool) (s : Slot) :
    (endOk gone s false).pending = s.pending.filter (fun r => !served s r) := by
  unfold endOk
  simp only [Bool.false_eq_true, and_false, ite_false]
  exact (replyAll_frame gone _ _).2.2.2.1

/-- **A turn waiting on a task answers nothing.** What it would have answered stays owed, held. -/
theorem waiting_turn_holds_served (gone : Nat → Bool) (s : Slot)
    (hne : s.pending.filter (served s) ≠ []) :
    (endOk gone s true).pending =
      (s.pending.filter (served s)).map hold ++ s.pending.filter (fun r => !served s r) ∧
    (endOk gone s true).cell = s.cell ∧ (endOk gone s true).inboxed = s.inboxed := by
  unfold endOk
  simp [hne]

/-! ## What breaks the "not stranded" invariant (refutation under a core discard) -/

/-- The slot together with the one core behaviour the agents table is never told about: core
drops a drained request without accepting it. `Agent::accept_inbox` does so for an entry of an
older generation (crates/core/src/agent.rs:3068-3077) or for a plugin refusal without a
stored request (agent.rs:3121-3148). This trace assumes the slot survives the discard.
It does not apply to a current durable request: its preflight refusal is fenced and
reported to the driver, or blocked on write failure. -/
inductive XStep : Slot → Slot → Prop
  | ok {s t : Slot} : Step s t → XStep s t
  | discardUnread (s : Slot) (k : Nat) : s.running = true →
      XStep s { s with inbox := s.inbox.eraseIdx k }

/-- Proof-side: reachable when core may discard a drained request. -/
inductive XReach : Slot → Prop
  | init : XReach Slot.init
  | step {s t : Slot} : XReach s → XStep s t → XReach t

/-- **Refuted under a core discard: "an owed request is never stranded".** A request is sent;
its turn starts; core discards the queued envelope instead of accepting it; the turn ends
normally having consumed nothing. The request is then still owed, not held, not carried, not
queued, and the agent is idle: nothing will ever answer it except a later failure, stop of a
running turn, pause or deletion. -/
theorem discarded_request_is_stranded :
    ∃ s : Slot, XReach s ∧ s.running = false ∧ s.alive = true ∧
      ∃ r ∈ s.pending, r.held = false ∧ r.carried = false ∧ r.id ∉ s.inbox := by
  refine ⟨_, XReach.step (XReach.step (XReach.step (XReach.step XReach.init
    (XStep.ok (Step.send Slot.init 7 false rfl rfl)))
    (XStep.ok (Step.start _ rfl rfl rfl)))
    (XStep.discardUnread _ 0 rfl))
    (XStep.ok (Step.endOk _ (fun _ => false) false rfl rfl)), ?_⟩
  refine ⟨by decide, by decide, ⟨0, 7, false, false⟩, by decide, rfl, rfl, by decide⟩

end Bruh.Loop.Requests
