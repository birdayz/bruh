/-
# The durable inbox: accepted once, never lost

Queued input is kept beside the journal until the journal accepts it. Putting
an entry needs no lease; accepting it is one journal batch that carries the
input and the `InputAccepted` fact naming it.

Code modelled:

* `crates/core/src/inbox.rs:791-825`    `push_user`, `persist` at the pin; now `push_user` and `push_input`
* `crates/core/src/inbox.rs:1026-1078`    `push_plugin` (agent-origin input is kept)
* `crates/core/src/agent.rs:3002-3139`  `accept_inbox` (commit, then forget)
* `crates/core/src/agent.rs:3503-3518`  `acceptance_facts`
* `crates/core/src/inbox.rs:94-113`     `Stored::forget`
* `crates/core/src/inbox.rs:902-1014`    `Inbox::restore_durable`
* `crates/core/src/agent.rs:979-995`    `Agent::restore_inbox`
* `crates/core/src/inbox.rs:1212-1217`  `Inbox::reload_session`, through
  `replace_session_identity` (`crates/core/src/inbox.rs:1230-1313`)
* `crates/core/src/agent.rs:846-864`    `Agent::install_replayed` (reload, then restore)
* `crates/core/src/agent.rs:1151-1162`  `Agent::install_session`, reloading the current session
* `crates/session-store/src/inbox.rs:207-268` `FileInbox::{put, remove, list}`

Not modelled: order. `restore_durable` re-queues in ascending `(seq, id)`
(`crates/session-store/src/inbox.rs:266`), where `seq` is wall-clock nanoseconds made
strictly increasing within one process (`crates/core/src/inbox.rs:1970-1984`); on a
reload the restored entries are spliced among the queued ones by that order
(`crates/core/src/inbox.rs:976-1005`).

Not modelled: input queued without a copy in the store, whether because there
is no durable inbox or because a put failed before publication. Every entry
here has its copy. The code keeps the same id when its put reports an error,
whether the file became visible or not.

A put is one step here. The code reserves its id before writing and keeps
that reservation until queueing. A live reload does not restore an id while
its producer still owns that enqueue. `Overlap` below transcribes the
counterexample at the pinned revision, before the #162 fix.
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
  `crates/core/src/inbox.rs:1067-1080`, `inbox.rs:1298-1303, 1316`,
  `inbox.rs:1821-1830`, and `crates/core/src/agent.rs:3079-3090`).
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
takes the accepted ones out of the queue (`crates/core/src/inbox.rs:1283-1297`);
`restore_durable` then queues the stored entries that are not queued
(`inbox.rs:921-942`) and removes the accepted ones from the store
(`inbox.rs:936-939, 1018-1020`). No entry of the store is dropped. -/
def reloaded (s : St) : St :=
  { s with stored := fun i => s.stored i && !s.accepted i,
           queued := fun i => (s.queued i || s.stored i) && !s.accepted i }

/-- The transitions of one journal's inbox: producers, the executor's acceptance, exits, restores and reloads (`crates/core/src/inbox.rs:790`). -/
inductive Step : St → St → Prop
  /-- A producer queues input: the entry is written durably, then queued
  (`persist` then `push_stored`, `crates/core/src/inbox.rs:799-832`;
  `FileInbox::put`, `crates/session-store/src/inbox.rs:208-224`). Ids are fresh
  (a UUID, `crates/core/src/inbox.rs:813`). -/
  | put (s : St) (i : Id) (ha : s.alive = true) (hf : s.put i = false) :
      Step s { s with stored := upd s.stored i true, put := upd s.put i true,
                      queued := upd s.queued i true }
  /-- The entry is accepted: one batch commits the input and
  `InputAccepted {ids: [i]}` (`crates/core/src/agent.rs:3032-3033`, `agent.rs:3078-3092`, `agent.rs:3503-3518`). -/
  | accept (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with accepted := upd s.accepted i true, count := upd s.count i (s.count i + 1),
                      queued := upd s.queued i false }
  /-- After the commit the entry is removed from the store, best effort
  (`Stored::forget`, `crates/core/src/inbox.rs:94-113`, called at `crates/core/src/agent.rs:3034`,
  `agent.rs:3093`; also what `restore_durable` does with accepted entries,
  `crates/core/src/inbox.rs:936-939`, `inbox.rs:1018-1020`). -/
  | forget (s : St) (i : Id) (hacc : s.accepted i = true) :
      Step s { s with stored := upd s.stored i false }
  /-- Queued input is dropped on purpose, and its entry with it:
  `Inbox::withdraw` (`crates/core/src/inbox.rs:1067-1080`); `replace_session_identity`
  for a replacement (`inbox.rs:1298-1303, 1316`), followed by `Agent::accept_inbox`
  for plugin input left stale (`crates/core/src/agent.rs:3051-3060`); plugin input
  its plugin refuses (`agent.rs:3079-3090`); or `Inbox::clear_users`
  (`inbox.rs:1821-1830`). A reload of the same journal drops none of the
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
  `crates/core/src/inbox.rs:902-1014`, from `Agent::restore_inbox`, `crates/core/src/agent.rs:980-995`),
  into an empty queue. -/
  | restore (s : St) (ha : s.alive = false) :
      Step s { s with stored := fun i => s.stored i && !s.accepted i,
                      queued := fun i => s.stored i && !s.accepted i, alive := true }
  /-- A live executor reloads its own journal: `Agent::resume` and
  `Agent::recover` through `install_replayed` (`crates/core/src/agent.rs:846-864`),
  and a queued resume of the current session through `install_session`
  (`crates/core/src/agent.rs:1151-1162`). Both reload, then restore: `reloaded`. -/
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

/-! ## Counterexample: a put that overlaps a reload (#162)

`accepted_once` is about a put that is one step. This counterexample models
one entry with the put as it was before the reservation fix, at the pinned
revision. The regression test for #162 exercises the same overlap.
-/

namespace Overlap

/-- One entry of the inbox while an executor has the journal open, with its
put in two steps (`push_user`, `crates/core/src/inbox.rs:791-798`).

* `put`: its producer has started (a ghost; ids are fresh).
* `stored`: it is in the store.
* `pending`: its producer has written it and has not queued it yet.
* `copies`: how many envelopes of it the queue holds.
* `count`: how many times it was accepted into history (a ghost). -/
structure St where
  put : Bool
  stored : Bool
  pending : Bool
  copies : Nat
  count : Nat

/-- The steps of that entry: the two halves of the put, a reload of the
journal, and acceptance (`crates/core/src/inbox.rs:799-832`). -/
inductive Step : St → St → Prop
  /-- The producer writes the entry to the store (`persist`,
  `crates/core/src/inbox.rs:799-822`), holding no lock of the queue. -/
  | write (s : St) (h : s.put = false) :
      Step s { s with put := true, stored := true, pending := true }
  /-- The producer queues it (`push_stored`, `crates/core/src/inbox.rs:824-832`).
  `enqueue_stored` does not look for a copy that is already queued
  (`inbox.rs:163-186`). -/
  | enqueue (s : St) (h : s.pending = true) :
      Step s { s with pending := false, copies := s.copies + 1 }
  /-- The executor reloads the journal: `restore_durable` queues a stored entry
  that the journal has not accepted and the queue does not hold
  (`crates/core/src/inbox.rs:921-942, 967`). -/
  | reload (s : St) (hs : s.stored = true) (hq : s.copies = 0) (ha : s.count = 0) :
      Step s { s with copies := 1 }
  /-- `accept_inbox` commits one envelope with its `InputAccepted` fact and
  forgets the entry (`crates/core/src/agent.rs:3023-3034`). -/
  | accept (s : St) (h : 0 < s.copies) :
      Step s { s with copies := s.copies - 1, count := s.count + 1, stored := false }

/-- Proof-side. The states the entry can reach. -/
inductive Reach : St → Prop
  | init : Reach ⟨false, false, false, 0, 0⟩
  | step {s s' : St} : Reach s → Step s s' → Reach s'

/-- **Refuted for the historical code: accepted once.** The producer writes the entry, the
executor reloads its journal and queues it from the store, the producer queues
its own copy, and both are accepted: the entry is in history twice. -/
theorem put_overlapping_a_reload_is_accepted_twice : ∃ s, Reach s ∧ s.count = 2 := by
  have r0 : Reach ⟨false, false, false, 0, 0⟩ := Reach.init
  have r1 := Reach.step r0 (Step.write _ rfl)
  have r2 := Reach.step r1 (Step.reload _ rfl rfl rfl)
  have r3 := Reach.step r2 (Step.enqueue _ rfl)
  have r4 := Reach.step r3 (Step.accept _ (by decide))
  have r5 := Reach.step r4 (Step.accept _ (by decide))
  exact ⟨_, r5, rfl⟩

end Overlap

end Bruh.Durable.Inbox
