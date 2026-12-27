/-
# An awaited deletion across manifest replacement and restart (#241)

Project one open waiter to a surviving requester with a backed durable inbox.
Grouping ordinary replies and held forwards is outside this proof. Fix a fresh reply
key, its deletion body and the original journal (`crates/agents/src/lib.rs:2388-2399,
2975-3011, 3022-3029`). Assume a readable manifest, serialized replacements, atomic rename,
a stable synced directory and complete requester inventory on the same journal.
No other writer of this key, input discard, overlapping journal switch or file
loss. A failed put that left a recoverable file counts as a copy, not an offer.

This is the ownership handoff, not live routing, progress or filesystem code.
We count durable copies, not attempts or live observations. The requester side
of a staged key is modelled in `Bruh.Durable.Awaited`; here acceptance subsumes
both the staged file and its eventual cleanup. Failed operations without a
persisted effect and restarts that preserve the manifest stutter.
-/
namespace Bruh.Durable.Deletion

/-- One manifest entry and reply intent (`crates/agents/src/lib.rs:77-103`),
requester ownership (`crates/core/src/inbox.rs:1180-1187, 1243-1258`) and two ghosts:
the number of successful transfers and whether the waiter saw the deletion. -/
structure State where
  deleted : Bool := false
  synced : Bool := false
  saved : Bool := false
  file : Bool := false
  accepted : Bool := false
  transfers : Nat := 0
  offered : Bool := false

/-- `delete_as` saves the intent in the same rename as the tombstone,
before taking slots or publishing (`crates/agents/src/lib.rs:2378-2417, 3549-3566`). -/
def replace (s : State) (renamed : Bool) : State :=
  if renamed then { s with deleted := true, saved := true } else s

/-- Replay for the original journal after directory sync, skipping existing
keys (`crates/agents/src/lib.rs:2492-2517, 3022-3034`). -/
def retry (s : State) : Bool := s.synced && s.saved && !s.file && !s.accepted

/-- Live transfer and recovery (`crates/agents/src/lib.rs:1194-1204, 1828-1835,
2439-2478, 2492-2517, 3015-3042`). One step per durable effect. -/
inductive Reach : State → Prop where
  | pending : Reach {}
  | delete {s} : Reach s → s.deleted = false → (ok : Bool) → Reach (replace s ok)
  /-- A crash can lose an unsynced rename. Otherwise replay syncs before transfer. -/
  | rollback {s} : Reach s → s.synced = false →
      Reach { s with deleted := false, saved := false }
  | sync {s} : Reach s → s.deleted = true → Reach { s with synced := true }
  /-- A successful live put may offer immediately. Replay never offers.
  A crash after staging but before an offer is represented by `false`. -/
  | stage {s} : Reach s → retry s = true → (offer : Bool) →
      Reach { s with file := true, transfers := s.transfers + 1, offered := offer }
  /-- A later manifest save can omit a transferred intent
  (`crates/agents/src/lib.rs:2445-2467, 2504-2515, 2784-2801`). -/
  | prune {s} : Reach s → (s.file = true ∨ s.accepted = true) → Reach { s with saved := false }
  | accept {s} : Reach s → s.file = true → Reach { s with file := false, accepted := true }

/-- Proof-side: an untransferred deletion always retains its manifest intent. -/
structure Inv (s : State) : Prop where
  synced : s.synced = true → s.deleted = true
  saved : s.saved = true → s.deleted = true
  backlog : s.deleted = true → s.file = false → s.accepted = false → s.saved = true
  durable : (s.file = true ∨ s.accepted = true) → s.synced = true
  offered : s.offered = true → s.file = true ∨ s.accepted = true
  count : s.transfers = if s.file || s.accepted then 1 else 0

theorem Reach.inv {s} (h : Reach s) : Inv s := by
  induction h with
  | pending => constructor <;> simp
  | delete _ _ ok ih => cases ok <;> constructor <;> simp [replace] <;> grind [Inv]
  | _ => constructor <;> simp_all only [retry, Bool.and_eq_true, Bool.not_eq_true'] <;> grind [Inv]

/-- Failure before rename leaves even the live observation unchanged. -/
theorem before_rename (s : State) : replace s false = s := rfl

/-- Offering implies a synced tombstone and durable requester ownership.
Restore excludes tombstones (`crates/agents/src/lib.rs:1194-1197`). -/
theorem offer_is_durable {s} (h : Reach s) (ho : s.offered = true) :
    s.deleted = true ∧ s.synced = true ∧ (s.file = true ∨ s.accepted = true) := by
  have owned := h.inv.offered ho
  have synced := h.inv.durable owned
  exact ⟨h.inv.synced synced, synced, owned⟩

/-- Once synced, replay must transfer exactly when the requester lacks the key,
even if the manifest still has an old copy of the intent. -/
theorem retry_exact {s} (h : Reach s) (hs : s.synced = true) :
    retry s = true ↔ s.file = false ∧ s.accepted = false := by
  have saved := h.inv.backlog (h.inv.synced hs)
  simp [retry, hs]
  grind

theorem transfer_once {s} (h : Reach s) : s.transfers ≤ 1 := by
  rw [h.inv.count]
  split <;> decide

end Bruh.Durable.Deletion
