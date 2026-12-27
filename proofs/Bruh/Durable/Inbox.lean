/-
# The durable inbox: accepted once, never lost

This models ordinary inputs, not the silently staged replies in `Bruh.Durable.Awaited`.
Queued input is kept beside the journal until accepted or discarded. Putting
an entry needs no lease; accepting it is one journal batch that carries the
input and the `InputAccepted` fact naming it.

Code modelled:

* `crates/core/src/inbox.rs:856-924`    `push_user`, `push_input`
* `crates/core/src/inbox.rs:1167-1178, 1282-1306`    `push_plugin`, `push_plugin_at` (agent-origin input is kept)
* `crates/core/src/agent.rs:3019-3199`  `accept_inbox` (commit, then forget)
* `crates/core/src/agent.rs:3593-3608`  `acceptance_facts`
* `crates/core/src/inbox.rs:94-113`     `Stored::forget`
* `crates/core/src/inbox.rs:1035-1163`    `Inbox::restore_durable`
* `crates/core/src/agent.rs:981-1000`    `Agent::restore_inbox`
* `crates/core/src/inbox.rs:1486-1491`  `Inbox::reload_session`, through
  `replace_session_identity` (`crates/core/src/inbox.rs:1504-1605`)
* `crates/core/src/agent.rs:846-867`    `Agent::install_replayed` (reload, then restore)
* `crates/core/src/agent.rs:1158-1171`  `Agent::install_session`, reloading the current session
* `crates/session-store/src/inbox.rs:207-268` `FileInbox::{put, remove, list}`

Not modelled: order. `restore_durable` re-queues in ascending `(seq, id)`
(`crates/session-store/src/inbox.rs:266`), where `seq` is wall-clock nanoseconds made
strictly increasing within one process (`crates/core/src/inbox.rs:2249-2263`); on a
reload the restored entries are spliced among the queued ones by that order
(`crates/core/src/inbox.rs:1117-1146`).

Not modelled: input queued without a copy in the store, whether because there
is no durable inbox or because a put failed before publication. Every entry
here has its copy. The code keeps the same id when its put reports an error,
whether the file became visible or not.

For local agent messages this covers successful admission only: preparation
reserves the put and enqueue releases it (`crates/core/src/inbox.rs:957-989,
434-454`). Refused admission and uncertain cleanup (`inbox.rs:460-475`)
are outside both models.

The first model takes a put as one step. `Overlap` below splits it at the
reservation and the write to check what a live reload can see (#162),
for one input without any discard.
-/
import Bruh.Durable.Fold

namespace Bruh.Durable.Inbox

/-- The inbox of one journal.

* `stored`: the entry is in `<journal>.inbox/` (durable).
* `accepted`: an `InputAccepted` fact names it (`Durable::accepted`, the fold).
* `count`: how many times it was accepted into history (a ghost).
* `put`: it was ever put (a ghost).
* `parked`: the executor could not confirm a discard (`crates/core/src/inbox.rs:1308-1319`).
* `discarded`: a durable `RequestDiscarded` names it (`crates/core/src/durable.rs:190-194`),
  or it was removed successfully by another path: withdrawn, cleared, refused by its
  plugin, or its conversation was replaced (`Inbox::withdraw`,
  `replace_session_identity` for a replacement, `clear_users`; see
  `crates/core/src/inbox.rs:1343-1356`, `inbox.rs:1581-1586, 1599`,
  `inbox.rs:2102-2111`, and `crates/core/src/agent.rs:3121-3148`).
* `queued`: it is in the executor's in-memory queue.
* `alive`: an executor has the journal open. -/
structure St where
  stored : Id → Bool
  accepted : Id → Bool
  count : Id → Nat
  put : Id → Bool
  discarded : Id → Bool
  parked : Id → Bool
  queued : Id → Bool
  alive : Bool

/-- Proof-side. The inbox of a new journal, with an executor. -/
def St.init : St :=
  ⟨fun _ => false, fun _ => false, fun _ => 0, fun _ => false, fun _ => false, fun _ => false, fun _ => false, true⟩

/-- Live reload suppresses accepted and fenced keys, as well as requests
blocked in this executor (`crates/core/src/agent.rs:853-860, 990-994`,
`crates/core/src/inbox.rs:1071-1088, 1566-1580`). Best-effort unlink is a separate
step, so a failed removal can leave the file through any number of reloads. -/
def reloaded (s : St) : St :=
  { s with queued := fun i => (s.queued i || s.stored i) && !s.accepted i &&
                               !s.discarded i && !s.parked i }

/-- The transitions of one journal's inbox: producers, the executor's acceptance, exits, restores and reloads (`crates/core/src/inbox.rs:855`). -/
inductive Step : St → St → Prop
  /-- A producer queues input: the entry is written durably, then queued
  (`push_input`, `crates/core/src/inbox.rs:864-924`;
  `FileInbox::put`, `crates/session-store/src/inbox.rs:208-224`). Ids are fresh
  (a UUID, `crates/core/src/inbox.rs:881`). -/
  | put (s : St) (i : Id) (ha : s.alive = true) (hf : s.put i = false) :
      Step s { s with stored := upd s.stored i true, put := upd s.put i true,
                      queued := upd s.queued i true }
  /-- The entry is accepted: one batch commits the input and
  `InputAccepted {ids: [i]}` (`crates/core/src/agent.rs:3049-3050`, `agent.rs:3095-3149`, `agent.rs:3593-3608`). -/
  | accept (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with accepted := upd s.accepted i true, count := upd s.count i (s.count i + 1),
                      queued := upd s.queued i false }
  /-- Commit the exact discard before attempting unlink (`crates/core/src/agent.rs:3121-3139`,
  `crates/agents/src/lib.rs:3132-3156`). This step includes removing the live envelope,
  not publishing the rejection. A crash before unlink leaves the same file. -/
  | fence (s : St) (i : Id) (hq : s.queued i = true) :
      Step s { s with discarded := upd s.discarded i true, queued := upd s.queued i false }
  /-- Parking removes the live entry but not its file (`crates/core/src/inbox.rs:1308-1319`,
  `crates/agents/src/lib.rs:3134-3151`). `survives` picks whether an uncertain write
  is present on reopen; pre-write rejection uses false. No unlink while parked. The delivery
  ledger notification is outside this queue model. -/
  | park (s : St) (i : Id) (hq : s.queued i = true) (survives : Bool) :
      Step s { s with parked := upd s.parked i true, discarded := upd s.discarded i survives,
                      queued := upd s.queued i false }
  /-- After the commit the entry is removed from the store, best effort
  (`Stored::forget`, `crates/core/src/inbox.rs:94-113`, called at `crates/core/src/agent.rs:3051`,
  `agent.rs:3151`; also what `restore_durable` does with accepted entries,
  `crates/core/src/inbox.rs:1077-1080`, `inbox.rs:1159-1161`). -/
  | forget (s : St) (i : Id) (hacc : s.accepted i = true ∨ s.discarded i = true)
      (hp : s.parked i = false) :
      Step s { s with stored := upd s.stored i false }
  /-- Non-fenced discard with successful removal only (not durable request rejection):
  `Inbox::withdraw` (`crates/core/src/inbox.rs:1343-1356`); `replace_session_identity`
  for a replacement (`inbox.rs:1581-1586, 1599`), followed by `Agent::accept_inbox`
  for plugin input left stale (`crates/core/src/agent.rs:3068-3077`); plugin input
  its plugin refuses (`agent.rs:3121-3148`); or `Inbox::clear_users`
  (`inbox.rs:2102-2111`). A reload of the same journal drops none of the
  journal's entries: that is `reload`. -/
  | discard (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with stored := upd s.stored i false, discarded := upd s.discarded i true,
                      queued := upd s.queued i false }
  /-- The executor exits: the in-memory queue (`Queue::entries`,
  `crates/core/src/inbox.rs:131-132`) is gone. -/
  | crash (s : St) (ha : s.alive = true) :
      Step s { s with queued := fun _ => false, parked := fun _ => false, alive := false }
  /-- The next executor restores the queue from the store: entries the journal
  already accepted or discarded are skipped, the others are queued (`restore_durable`,
  `crates/core/src/inbox.rs:1035-1163`, from `Agent::restore_inbox`, `crates/core/src/agent.rs:982-1000`),
  into an empty queue. -/
  | restore (s : St) (ha : s.alive = false) :
      Step s { s with queued := fun i => s.stored i && !s.accepted i && !s.discarded i,
                      alive := true }
  /-- A live executor reloads its own journal: `Agent::resume` and
  `Agent::recover` through `install_replayed` (`crates/core/src/agent.rs:846-867`),
  and a queued resume of the current session through `install_session`
  (`crates/core/src/agent.rs:1158-1171`). Both reload, then restore: `reloaded`. -/
  | reload (s : St) (ha : s.alive = true) : Step s (reloaded s)

/-- Proof-side. The states an inbox can reach. -/
inductive Reach : St → Prop
  | init : Reach St.init
  | step {s s' : St} : Reach s → Step s s' → Reach s'

/-- Proof-side. The inductive invariant of the inbox. -/
structure Inv (s : St) : Prop where
  qs : ∀ i, s.queued i = true → s.stored i = true ∧ s.accepted i = false ∧
      s.discarded i = false ∧ s.parked i = false
  sq : s.alive = true → ∀ i, s.stored i = true → s.accepted i = false →
      s.discarded i = false → s.parked i = false → s.queued i = true
  dp : ∀ i, s.discarded i = true → s.put i = true
  park : ∀ i, s.parked i = true → s.alive = true ∧ s.stored i = true ∧ s.accepted i = false
  cnt : ∀ i, s.count i = if s.accepted i then 1 else 0
  keep : ∀ i, s.put i = true → s.accepted i = true ∨ s.discarded i = true ∨ s.stored i = true
  dead : s.alive = false → ∀ i, s.queued i = false
  sp : ∀ i, s.stored i = true → s.put i = true
  ap : ∀ i, s.accepted i = true → s.put i = true

theorem Reach.inv {s : St} (h : Reach s) : Inv s := by
  induction h with
  | init => constructor <;> simp [St.init]
  | @step s _ _ st ih =>
    obtain ⟨qs, sq, dp, park, cnt, keep, dead, sp, ap⟩ := ih
    cases st <;> constructor <;> simp only [reloaded, upd] <;> grind

/-- **Accepted once.** However often an entry is restored and however executors
exit, it enters history at most once. -/
theorem accepted_once {s : St} (h : Reach s) (i : Id) : s.count i ≤ 1 := by
  have := (Reach.inv h).cnt i
  split at this <;> omega

/-- **Never lost.** An entry that was put is accepted, was explicitly
discarded, or is still in the durable store. -/
theorem never_lost {s : St} (h : Reach s) (i : Id) (hp : s.put i = true) :
    s.accepted i = true ∨ s.discarded i = true ∨ s.stored i = true :=
  (Reach.inv h).keep i hp

/-- **Runnable input.** A stored key is queued unless it is accepted,
fenced, or temporarily blocked by a failed disposition in this executor. -/
theorem queue_is_unaccepted_store {s : St} (h : Reach s) (ha : s.alive = true) (i : Id) :
    s.queued i = true ↔ (s.stored i = true ∧ s.accepted i = false ∧
      s.discarded i = false ∧ s.parked i = false) :=
  ⟨(Reach.inv h).qs i, fun ⟨h1, h2, h3, h4⟩ => (Reach.inv h).sq ha i h1 h2 h3 h4⟩

/-- **A reload keeps the queue.** Suppressed keys are not in the live queue. -/
theorem reload_keeps_queued {s : St} (h : Reach s) (i : Id) (hq : s.queued i = true) :
    (reloaded s).queued i = true ∧ (reloaded s).stored i = true ∧
      (reloaded s).discarded = s.discarded := by
  obtain ⟨hs, ha, hd, hp⟩ := (Reach.inv h).qs i hq
  simp [reloaded, hq, hs, ha, hd, hp]

/-- The crash window after a discard fence, before unlink: the original file
can outlive both a reload and a fresh restore without becoming runnable. -/
theorem fenced_file_stays_suppressed {s : St} (h : Reach s) (i : Id) (hq : s.queued i = true) :
    ∃ fenced off next, Step s fenced ∧ Step fenced off ∧ Step off next ∧
      (reloaded fenced).queued i = false ∧ next.stored i = true ∧ next.accepted i = false ∧
      next.discarded i = true ∧ next.queued i = false := by
  have inv := h.inv
  obtain ⟨hs, hn, _, _⟩ := inv.qs i hq
  have ha : s.alive = true := by grind [Inv]
  refine ⟨_, _, _, Step.fence s i hq, Step.crash _ ha, Step.restore _ rfl, ?_⟩
  simp [reloaded, hs, hn]

/-- An unfenced parked input survives live reload but cannot run there.
A fresh executor queues it; a recovered fence prevents that retry. -/
theorem parked_restart {s : St} (h : Reach s) (i : Id) (hp : s.parked i = true) :
    (reloaded s).queued i = false ∧ (reloaded s).stored i = true ∧
    ∃ off next, Step s off ∧ Step off next ∧ next.queued i = !s.discarded i := by
  obtain ⟨ha, hs, hn⟩ := (Reach.inv h).park i hp
  refine ⟨by simp [reloaded, hp], hs, _, _, Step.crash s ha, Step.restore _ rfl, ?_⟩
  simp [hs, hn]

/-! ## A put that overlaps a live reload (#162)

Follow one fresh id in the same journal, without a switch or an exit. The
producer reserves the id before publishing the file. A reload retags the
reservation for the new generation (`crates/core/src/inbox.rs:1552-1562`), so
`pending` always belongs to the current generation. The queue lock serializes
the reload's check with the producer removing its reservation and enqueueing.
-/

namespace Overlap

/-- One entry of the inbox during `push_input` (`crates/core/src/inbox.rs:864-924`).

* `put`: its producer has started (a ghost; ids are fresh).
* `stored`: the file has become visible, even if the put reports an error.
* `pending`: the producer owns the enqueue (`Queue::putting`, `inbox.rs:122-137`).
* `copies`: how many envelopes of it the queue holds.
* `count`: how many times it was accepted into history (a ghost). -/
structure St where
  put : Bool
  stored : Bool
  pending : Bool
  copies : Nat
  count : Nat

/-- The steps of that entry during a put (`crates/core/src/inbox.rs:871-920`),
reload or acceptance. -/
inductive Step : St → St → Prop
  /-- Reserve a fresh id while holding the queue lock (`inbox.rs:871-890`). -/
  | reserve (s : St) (h : s.put = false) :
      Step s { s with put := true, pending := true }
  /-- Publish the file outside the lock (`inbox.rs:896-899`). -/
  | write (s : St) (hp : s.pending = true) (hs : s.stored = false) :
      Step s { s with stored := true }
  /-- Remove the reservation and enqueue in one critical section
  (`inbox.rs:900-920`). We follow a put that published its file. -/
  | enqueue (s : St) (hp : s.pending = true) (hs : s.stored = true) :
      Step s { s with pending := false, copies := s.copies + 1 }
  /-- `restore_durable` skips accepted, reserved and queued ids
  (`inbox.rs:1053-1088, 1108`). A list taken before the write misses this id
  and leaves the queue unchanged. -/
  | reload (s : St) :
      Step s (if s.stored && !s.pending && s.copies == 0 && s.count == 0 then
        { s with copies := 1 } else s)
  /-- Commit one envelope with its `InputAccepted` fact and forget the entry
  (`accept_inbox`, `crates/core/src/agent.rs:3040-3051`). -/
  | accept (s : St) (h : 0 < s.copies) :
      Step s { s with copies := s.copies - 1, count := s.count + 1, stored := false }

/-- Proof-side. The states the entry can reach. -/
inductive Reach : St → Prop
  | init : Reach ⟨false, false, false, 0, 0⟩
  | step {s s' : St} : Reach s → Step s s' → Reach s'

/-- Only one of the producer, queue and history owns the id. -/
theorem Reach.inv {s : St} (h : Reach s) :
    (s.stored = true → s.put = true) ∧
      s.count + s.copies + (if s.pending then 1 else 0) = (if s.put then 1 else 0) := by
  induction h with
  | init => decide
  | step _ st ih => cases st <;> grind

/-- **Accepted at most once, even across a live reload.** In particular a
reload between `write` and `enqueue` cannot add a second copy. -/
theorem accepted_at_most_once {s : St} (h : Reach s) : s.count ≤ 1 := by
  have := h.inv.2
  grind

end Overlap

end Bruh.Durable.Inbox
