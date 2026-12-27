/-
# The durable inbox: accepted once, never lost

This models ordinary inputs, not the silently staged replies in `Bruh.Durable.Awaited`.
Queued input is kept beside the journal until the journal accepts it. Putting
an entry needs no lease; accepting it is one journal batch that carries the
input and the `InputAccepted` fact naming it.

Code modelled:

* `crates/core/src/inbox.rs:796-864`    `push_user`, `push_input`
* `crates/core/src/inbox.rs:1045-1056, 1151-1175`    `push_plugin`, `push_plugin_at` (agent-origin input is kept)
* `crates/core/src/agent.rs:3011-3148`  `accept_inbox` (commit, then forget)
* `crates/core/src/agent.rs:3515-3530`  `acceptance_facts`
* `crates/core/src/inbox.rs:94-113`     `Stored::forget`
* `crates/core/src/inbox.rs:915-1041`    `Inbox::restore_durable`
* `crates/core/src/agent.rs:979-996`    `Agent::restore_inbox`
* `crates/core/src/inbox.rs:1325-1330`  `Inbox::reload_session`, through
  `replace_session_identity` (`crates/core/src/inbox.rs:1343-1443`)
* `crates/core/src/agent.rs:846-865`    `Agent::install_replayed` (reload, then restore)
* `crates/core/src/agent.rs:1152-1163`  `Agent::install_session`, reloading the current session
* `crates/session-store/src/inbox.rs:207-268` `FileInbox::{put, remove, list}`

Not modelled: order. `restore_durable` re-queues in ascending `(seq, id)`
(`crates/session-store/src/inbox.rs:266`), where `seq` is wall-clock nanoseconds made
strictly increasing within one process (`crates/core/src/inbox.rs:2089-2103`); on a
reload the restored entries are spliced among the queued ones by that order
(`crates/core/src/inbox.rs:995-1024`).

Not modelled: input queued without a copy in the store, whether because there
is no durable inbox or because a put failed before publication. Every entry
here has its copy. The code keeps the same id when its put reports an error,
whether the file became visible or not.

The first model takes a put as one step. `Overlap` below splits it at the
reservation and the write to check what a live reload can see (#162).
-/
import Bruh.Durable.Fold

namespace Bruh.Durable.Inbox

/-- The inbox of one journal.

* `stored`: the entry is in `<journal>.inbox/` (durable).
* `accepted`: an `InputAccepted` fact names it (`Durable::accepted`, the fold).
* `count`: how many times it was accepted into history (a ghost).
* `put`: it was ever put (a ghost).
* `discarded`: it was explicitly dropped: withdrawn, cleared, refused by its
  plugin, or its conversation was replaced (`Inbox::withdraw`,
  `replace_session_identity` for a replacement, `clear_users`; see
  `crates/core/src/inbox.rs:1180-1193`, `inbox.rs:1417-1422, 1435`,
  `inbox.rs:1940-1949`, and `crates/core/src/agent.rs:3088-3099`).
* `queued`: it is in the executor's in-memory queue.
* `alive`: an executor has the journal open. -/
structure St where
  stored : Id → Bool
  accepted : Id → Bool
  count : Id → Nat
  put : Id → Bool
  discarded : Id → Bool
  queued : Id → Bool
  alive : Bool

/-- Proof-side. The inbox of a new journal, with an executor. -/
def St.init : St :=
  ⟨fun _ => false, fun _ => false, fun _ => 0, fun _ => false, fun _ => false, fun _ => false, true⟩

/-- The inbox after a live executor reloaded its own journal. `reload_session`
keeps the queued entries of this store that the journal has not accepted and
takes the accepted ones out of the queue (`crates/core/src/inbox.rs:1402-1416`);
`restore_durable` then queues the stored entries that are not queued
(`inbox.rs:936-966, 986`) and removes the accepted ones from the store
(`inbox.rs:955-958, 1037-1039`). No entry of the store is dropped. -/
def reloaded (s : St) : St :=
  { s with stored := fun i => s.stored i && !s.accepted i,
           queued := fun i => (s.queued i || s.stored i) && !s.accepted i }

/-- The transitions of one journal's inbox: producers, the executor's acceptance, exits, restores and reloads (`crates/core/src/inbox.rs:795`). -/
inductive Step : St → St → Prop
  /-- A producer queues input: the entry is written durably, then queued
  (`push_input`, `crates/core/src/inbox.rs:804-864`;
  `FileInbox::put`, `crates/session-store/src/inbox.rs:208-224`). Ids are fresh
  (a UUID, `crates/core/src/inbox.rs:821`). -/
  | put (s : St) (i : Id) (ha : s.alive = true) (hf : s.put i = false) :
      Step s { s with stored := upd s.stored i true, put := upd s.put i true,
                      queued := upd s.queued i true }
  /-- The entry is accepted: one batch commits the input and
  `InputAccepted {ids: [i]}` (`crates/core/src/agent.rs:3041-3042`, `agent.rs:3087-3101`, `agent.rs:3515-3530`). -/
  | accept (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with accepted := upd s.accepted i true, count := upd s.count i (s.count i + 1),
                      queued := upd s.queued i false }
  /-- After the commit the entry is removed from the store, best effort
  (`Stored::forget`, `crates/core/src/inbox.rs:94-113`, called at `crates/core/src/agent.rs:3043`,
  `agent.rs:3102`; also what `restore_durable` does with accepted entries,
  `crates/core/src/inbox.rs:955-958`, `inbox.rs:1037-1039`). -/
  | forget (s : St) (i : Id) (hacc : s.accepted i = true) :
      Step s { s with stored := upd s.stored i false }
  /-- Queued input is dropped on purpose, and its entry with it:
  `Inbox::withdraw` (`crates/core/src/inbox.rs:1180-1193`); `replace_session_identity`
  for a replacement (`inbox.rs:1417-1422, 1435`), followed by `Agent::accept_inbox`
  for plugin input left stale (`crates/core/src/agent.rs:3060-3069`); plugin input
  its plugin refuses (`agent.rs:3088-3099`); or `Inbox::clear_users`
  (`inbox.rs:1940-1949`). A reload of the same journal drops none of the
  journal's entries: that is `reload`. -/
  | discard (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with stored := upd s.stored i false, discarded := upd s.discarded i true,
                      queued := upd s.queued i false }
  /-- The executor exits: the in-memory queue (`Queue::entries`,
  `crates/core/src/inbox.rs:131-132`) is gone. -/
  | crash (s : St) (ha : s.alive = true) :
      Step s { s with queued := fun _ => false, alive := false }
  /-- The next executor restores the queue from the store: entries the journal
  already accepted are removed, the others are queued (`restore_durable`,
  `crates/core/src/inbox.rs:915-1041`, from `Agent::restore_inbox`, `crates/core/src/agent.rs:980-996`),
  into an empty queue. -/
  | restore (s : St) (ha : s.alive = false) :
      Step s { s with stored := fun i => s.stored i && !s.accepted i,
                      queued := fun i => s.stored i && !s.accepted i, alive := true }
  /-- A live executor reloads its own journal: `Agent::resume` and
  `Agent::recover` through `install_replayed` (`crates/core/src/agent.rs:846-865`),
  and a queued resume of the current session through `install_session`
  (`crates/core/src/agent.rs:1152-1163`). Both reload, then restore: `reloaded`. -/
  | reload (s : St) (ha : s.alive = true) : Step s (reloaded s)

/-- Proof-side. The states an inbox can reach. -/
inductive Reach : St → Prop
  | init : Reach St.init
  | step {s s' : St} : Reach s → Step s s' → Reach s'

/-- Proof-side. The inductive invariant of the inbox. -/
structure Inv (s : St) : Prop where
  qs : ∀ i, s.queued i = true → s.stored i = true ∧ s.accepted i = false
  sq : s.alive = true → ∀ i, s.stored i = true → s.accepted i = false → s.queued i = true
  cnt : ∀ i, s.count i = if s.accepted i then 1 else 0
  keep : ∀ i, s.put i = true → s.accepted i = true ∨ s.discarded i = true ∨ s.stored i = true
  dead : s.alive = false → ∀ i, s.queued i = false
  sp : ∀ i, s.stored i = true → s.put i = true
  ap : ∀ i, s.accepted i = true → s.put i = true

theorem Reach.inv {s : St} (h : Reach s) : Inv s := by
  induction h with
  | init => constructor <;> simp [St.init]
  | @step s _ _ st ih =>
    obtain ⟨qs, sq, cnt, keep, dead, sp, ap⟩ := ih
    cases st with
    | reload ha =>
      refine ⟨?_, ?_, cnt, ?_, ?_, ?_, ap⟩
      · intro i h
        have h1 := qs i
        cases hq : s.queued i <;> cases hst : s.stored i <;> cases hac : s.accepted i <;>
          simp_all [reloaded]
      · intro _ i h1 h2
        cases hq : s.queued i <;> cases hst : s.stored i <;> cases hac : s.accepted i <;>
          simp_all [reloaded]
      · intro i h
        have h1 := keep i h
        cases hst : s.stored i <;> cases hac : s.accepted i <;> simp_all [reloaded]
      · intro h
        have h1 : s.alive = false := h
        rw [ha] at h1
        cases h1
      · intro i h
        have h1 := sp i
        cases hst : s.stored i <;> cases hac : s.accepted i <;> simp_all [reloaded]
    | _ => constructor <;> grind [upd]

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

/-- **Restored exactly.** While an executor has the journal open, its queue
holds exactly the stored entries the journal has not accepted: a restart
re-queues those, each once, and nothing else. -/
theorem queue_is_unaccepted_store {s : St} (h : Reach s) (ha : s.alive = true) (i : Id) :
    s.queued i = true ↔ (s.stored i = true ∧ s.accepted i = false) :=
  ⟨(Reach.inv h).qs i, fun ⟨h1, h2⟩ => (Reach.inv h).sq ha i h1 h2⟩

/-- **A reload keeps the queue.** When a live executor reloads its own journal,
every queued entry stays queued and stays in the store, and nothing is marked
discarded: unaccepted input that has its copy in the store survives the reload.
Every entry of this model has one. -/
theorem reload_keeps_queued {s : St} (h : Reach s) (i : Id) (hq : s.queued i = true) :
    (reloaded s).queued i = true ∧ (reloaded s).stored i = true ∧
      (reloaded s).discarded = s.discarded := by
  obtain ⟨hs, ha⟩ := (Reach.inv h).qs i hq
  simp [reloaded, hq, hs, ha]

/-! ## A put that overlaps a live reload (#162)

Follow one fresh id in the same journal, without a switch or an exit. The
producer reserves the id before publishing the file. A reload retags the
reservation for the new generation (`crates/core/src/inbox.rs:1388-1398`), so
`pending` always belongs to the current generation. The queue lock serializes
the reload's check with the producer removing its reservation and enqueueing.
-/

namespace Overlap

/-- One entry of the inbox during `push_input` (`crates/core/src/inbox.rs:804-864`).

* `put`: its producer has started (a ghost; ids are fresh).
* `stored`: the file has become visible, even if the put reports an error.
* `pending`: the producer owns the enqueue (`Queue::putting`, `inbox.rs:122-136`).
* `copies`: how many envelopes of it the queue holds.
* `count`: how many times it was accepted into history (a ghost). -/
structure St where
  put : Bool
  stored : Bool
  pending : Bool
  copies : Nat
  count : Nat

/-- The steps of that entry during a put (`crates/core/src/inbox.rs:811-860`),
reload or acceptance. -/
inductive Step : St → St → Prop
  /-- Reserve a fresh id while holding the queue lock (`inbox.rs:811-830`). -/
  | reserve (s : St) (h : s.put = false) :
      Step s { s with put := true, pending := true }
  /-- Publish the file outside the lock (`inbox.rs:836-839`). -/
  | write (s : St) (hp : s.pending = true) (hs : s.stored = false) :
      Step s { s with stored := true }
  /-- Remove the reservation and enqueue in one critical section
  (`inbox.rs:840-860`). We follow a put that published its file. -/
  | enqueue (s : St) (hp : s.pending = true) (hs : s.stored = true) :
      Step s { s with pending := false, copies := s.copies + 1 }
  /-- `restore_durable` skips accepted, reserved and queued ids
  (`inbox.rs:932-966, 986`). A list taken before the write misses this id
  and leaves the queue unchanged. -/
  | reload (s : St) :
      Step s (if s.stored && !s.pending && s.copies == 0 && s.count == 0 then
        { s with copies := 1 } else s)
  /-- Commit one envelope with its `InputAccepted` fact and forget the entry
  (`accept_inbox`, `crates/core/src/agent.rs:3032-3043`). -/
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
