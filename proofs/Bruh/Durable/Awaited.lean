/-
# Awaited agent replies across a restart (#110)

One fresh reply key, projected out of two journals. Start at the successful
inbox write, before the waiter sees anything (`settle_driver_requests`,
crates/agents/src/lib.rs:3044-3100). A failed stage skips acknowledgement; for
a discarded request the driver parks any waiter and keeps the rejection owed
instead of reporting a different error. Unkeyed replies do not take this path.
Deletion uses a manifest intent instead of worker acknowledgement; see
`Bruh.Durable.Deletion` for ownership through staging.

Assume the same journals, no key reuse (`durable_reply_key`, lib.rs:2952-2964),
a complete inventory on fresh restore (lib.rs:1406-1418), and no input discard.
Withdrawal and plugin preflight refusal of a queued reply are outside the
proof. On refusal the runtime proposes a replacement message accepting the
same key, not an ordinary inbox discard. Both proposals preflight their final
batch. A veto of the replacement or a failed append leaves the staged file
for recovery; only success reaches `Stored::forget`
(`crates/core/src/agent.rs:3097-3119, 3151, 3465-3572`).

No overlapping live reload, delivery scheduling or script execution: a result
commit here is one that carries this key. A journal append rejected before
writing is a no-op. An append can fail at sync after writing a complete batch
(`crates/session-store/src/file_writer.rs:147-152, 160-163`). As in
`Bruh.Durable.Journal`, count an uncertain append as committed if the batch
survives reopening, otherwise as a no-op.

We allow `Replied` any time after staging, even before
the offer. In the live driver it follows the offer; the requester may take
and commit independently. Numbers represent the opaque ids, not text.
-/
import Bruh.Durable.Fold

namespace Bruh.Durable.Awaited

/-- The volatile destination of this key (`crates/agents/src/answer.rs:66-82,
224-261`, `crates/core/src/inbox.rs:1190-1236`). A restart loses the waiter. -/
inductive Live where
  | staged | ready | taken | queued (body : String) | done
  deriving DecidableEq

/-- The requester's inbox file and journal, and whether the worker recorded
`Replied` (`crates/agents/src/lib.rs:3274-3278`, `crates/core/src/agent.rs:981-1000`). -/
structure State where
  file : Option String
  journal : List Rec := []
  replied : Bool := false
  live : Live := .staged

/-- With no discards, fresh restore folds the requester journal, skips accepted
ids, and queues each remaining message from disk (`crates/core/src/agent.rs:990-994`,
`crates/core/src/inbox.rs:1052-1107, 1159-1161`). Cleanup is separate. -/
def restart (key : Id) (s : State) : State :=
  { s with live := if (fold s.journal).accepted key then .done
                   else (s.file.map Live.queued).getD .done }

/-- The worker can reconstruct an outstanding reply only when the requester
has neither the file nor the acceptance (`crates/agents/src/lib.rs:1467-1479`,
`crates/core/src/inbox.rs:1071-1079, 1247-1258`). -/
def needsFallback (key : Id) (s : State) : Bool :=
  !s.replied && !(s.file.isSome || (fold s.journal).accepted key)

/-- One successful journal batch: the tool result or inbox input and its key
(`crates/core/src/agent.rs:2377-2419, 3019-3151, 3593-3608`). -/
def commit (key : Id) (item : Rec) (s : State) : State :=
  { s with live := .done, journal := s.journal ++ [item, .fact (.inputAccepted [key])] }

/-- Steps for one staged reply (`crates/agents/src/lib.rs:3074-3099, 4454`). -/
inductive Reach (key : Id) (body : String) : State → Prop where
  | stage : Reach key body { file := some body }
  | offer {s} : Reach key body s → s.live = .staged → Reach key body { s with live := .ready }
  | take {s} : Reach key body s → s.live = .ready → Reach key body { s with live := .taken }
  /-- Dropped waiter, failed handoff or a lost race to offer (`crates/agents/src/answer.rs:240-261,
  279-295, 358-397`, `crates/core/src/inbox.rs:1221-1236`). -/
  | fallback {s} : Reach key body s → (s.live = .staged ∨ s.live = .ready ∨ s.live = .taken) →
      Reach key body { s with live := .queued body }
  /-- Live acknowledgement or reconciliation after restart. -/
  | ack {s} : Reach key body s → Reach key body { s with replied := true }
  /-- The successful result carries the taken key (`crates/core/src/execution.rs:870-874`). -/
  | result {s} (call : Id) : Reach key body s → s.live = .taken →
      Reach key body (commit key (.results [call] .real) s)
  | input {s} : Reach key body s → s.live = .queued body → Reach key body (commit key .user s)
  /-- Best-effort removal only after acceptance (`crates/core/src/agent.rs:3551-3560`,
  `crates/core/src/inbox.rs:1260-1275`). -/
  | remove {s} : Reach key body s → (fold s.journal).accepted key = true →
      Reach key body { s with file := none }
  | crash {s} : Reach key body s → Reach key body (restart key s)

variable {key : Id} {body : String} {s : State}

theorem commit_accepts (k : Id) (item : Rec) (st : State) :
    (fold (commit k item st).journal).accepted k = true := by
  simp [commit, fold_append, D.run, D.apply]

/-- No later records undo the acceptance, whether the accepting item was a
script result or inbox input. This also covers a stage file left by failed cleanup. -/
theorem committed_never_requeues (k : Id) (item : Rec) (st : State) (later : List Rec) :
    let committed := commit k item st
    (restart k { committed with journal := committed.journal ++ later }).live = .done := by
  simp [restart, fold_append, run_accepted, commit_accepts]

/-- The exact inbox file survives until the requester journal accepts its key.
In particular, neither taking the answer nor recording Replied is acceptance. -/
theorem owned (h : Reach key body s) :
    (fold s.journal).accepted key = true ∨ s.file = some body := by
  induction h with
  | stage => exact .inr rfl
  | result | input => exact .inl (commit_accepts _ _ _)
  | remove _ ha => exact .inl ha
  | offer _ _ ih | take _ _ ih | fallback _ _ ih | ack _ ih | crash _ ih => exact ih

/-- Even a crash between commitment and file removal does not replay the reply. -/
theorem recovery_exact (h : Reach key body s) :
    (restart key s).live = if (fold s.journal).accepted key then .done else .queued body := by
  rcases owned h with ha | hf
  · simp [restart, ha]
  · simp [restart, hf]

/-- A missing worker acknowledgement cannot justify guessing from a later turn. -/
theorem no_last_turn_fallback (h : Reach key body s) : needsFallback key s = false := by
  rcases owned h with ha | hf
  · simp [needsFallback, ha]
  · simp [needsFallback, hf]

/-- A live take and a worker acknowledgement can both precede a replay. -/
theorem take_can_replay (k : Id) (text : String) :
    ∃ st, Reach k text st ∧ st.replied = true ∧ st.live = .taken ∧
      (restart k st).live = .queued text := by
  exact ⟨_, .ack (.take (.offer .stage rfl) rfl), rfl, rfl, rfl⟩

end Bruh.Durable.Awaited
