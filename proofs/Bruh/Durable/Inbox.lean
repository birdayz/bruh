/-
# The durable inbox: accepted once, never lost

Queued input is kept beside the journal until the journal accepts it. Putting
an entry needs no lease; accepting it is one journal batch that carries the
input and the `InputAccepted` fact naming it.

Code modelled:

* `crates/core/src/inbox.rs:773-807`    `push_user`, `persist` (put, then queue)
* `crates/core/src/inbox.rs:932-984`    `push_plugin` (agent-origin input is kept)
* `crates/core/src/agent.rs:2949-3058`  `accept_inbox` (commit, then forget)
* `crates/core/src/agent.rs:3338-3353`  `acceptance_facts`
* `crates/core/src/inbox.rs:94-113`     `Stored::forget`
* `crates/core/src/inbox.rs:866-905`    `Inbox::restore_durable`
* `crates/core/src/agent.rs:957-973`    `Agent::restore_inbox`
* `crates/session-store/src/inbox.rs:189-247` `FileInbox::{put, remove, list}`

Not modelled: order. `restore_durable` re-queues in ascending `(seq, id)`
(`crates/session-store/src/inbox.rs:245`), where `seq` is wall-clock nanoseconds made
strictly increasing within one process (`crates/core/src/inbox.rs:1828-1842`).
-/
import Bruh.Durable.Fold

namespace Bruh.Durable.Inbox

/-- The inbox of one journal.

* `stored`: the entry is in `<journal>.inbox/` (durable).
* `accepted`: an `InputAccepted` fact names it (`Durable::accepted`, the fold).
* `count`: how many times it was accepted into history (a ghost).
* `put`: it was ever put (a ghost).
* `discarded`: it was explicitly dropped: withdrawn, cleared, or its
  conversation was replaced (`Inbox::withdraw`, `replace_session_identity`
  for a replacement, `clear_users`; see `crates/core/src/inbox.rs:989-1002`,
  `inbox.rs:1186-1195`, `inbox.rs:1732-1741` at the cited revision).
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

/-- The transitions of one journal's inbox: producers, the executor's acceptance, exits and restores (`crates/core/src/inbox.rs:772`). -/
inductive Step : St → St → Prop
  /-- A producer queues input: the entry is written durably, then queued
  (`persist` then `push_stored`, `crates/core/src/inbox.rs:784-817`;
  `FileInbox::put`, `crates/session-store/src/inbox.rs:190-203`). Ids are fresh
  (a UUID, `crates/core/src/inbox.rs:798`). -/
  | put (s : St) (i : Id) (ha : s.alive = true) (hf : s.put i = false) :
      Step s { s with stored := upd s.stored i true, put := upd s.put i true,
                      queued := upd s.queued i true }
  /-- The entry is accepted: one batch commits the input and
  `InputAccepted {ids: [i]}` (`crates/core/src/agent.rs:2967-2968`, `agent.rs:3014-3028`, `agent.rs:3338-3353`). -/
  | accept (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with accepted := upd s.accepted i true, count := upd s.count i (s.count i + 1),
                      queued := upd s.queued i false }
  /-- After the commit the entry is removed from the store, best effort
  (`Stored::forget`, `crates/core/src/inbox.rs:94-113`, called at `crates/core/src/agent.rs:2969`,
  `agent.rs:3029`; also what `restore_durable` does with accepted entries,
  `crates/core/src/inbox.rs:883-886`, `inbox.rs:924-926`). -/
  | forget (s : St) (i : Id) (hacc : s.accepted i = true) :
      Step s { s with stored := upd s.stored i false }
  /-- Queued input is dropped on purpose, and its entry with it
  (`Inbox::withdraw`; `replace_session_identity` for a replacement, followed by
  `Agent::accept_inbox` for stale plugin input; or `Inbox::clear_users`).
  Read at e905bffb and carried to the commit in `cited-at` without being read
  again: `crates/core/src/inbox.rs:989-1002`,
  `inbox.rs:1186-1195`, `crates/core/src/agent.rs:2987-2995`,
  `inbox.rs:1732-1741`. Since #143 a same-journal reload preserves queued durable input. -/
  | discard (s : St) (i : Id) (ha : s.alive = true) (hq : s.queued i = true) :
      Step s { s with stored := upd s.stored i false, discarded := upd s.discarded i true,
                      queued := upd s.queued i false }
  /-- The executor exits: the in-memory queue (`Queue::entries`,
  `crates/core/src/inbox.rs:123-124`) is gone. -/
  | crash (s : St) (ha : s.alive = true) :
      Step s { s with queued := fun _ => false, alive := false }
  /-- The next executor restores the queue from the store: entries the journal
  already accepted are removed, the others are queued (`restore_durable`,
  `crates/core/src/inbox.rs:866-905`, from `Agent::restore_inbox`, `crates/core/src/agent.rs:958-973`),
  into an empty queue. -/
  | restore (s : St) (ha : s.alive = false) :
      Step s { s with stored := fun i => s.stored i && !s.accepted i,
                      queued := fun i => s.stored i && !s.accepted i, alive := true }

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
  | step _ st ih =>
    obtain ⟨qs, sq, cnt, keep, dead, sp, ap⟩ := ih
    cases st <;> (constructor <;> grind [upd])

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

end Bruh.Durable.Inbox
