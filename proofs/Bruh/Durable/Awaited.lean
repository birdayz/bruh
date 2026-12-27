/-
# Awaited agent replies across a restart (#110)

One fresh reply key, projected out of two journals. Start at the successful
inbox write, before the waiter sees anything (`settle_driver_requests`,
crates/agents/src/lib.rs:2708-2764). A failed stage skips acknowledgement; for
a discarded request the driver parks any waiter and keeps the rejection owed
instead of reporting a different error. Unkeyed replies and deletion do not take this path.

Assume the same journals, no key reuse (`durable_reply_key`, lib.rs:2697-2706),
a complete inventory on fresh restore (lib.rs:1336-1348), and no input discard.
This excludes withdrawal and plugin preflight refusal of a queued reply: the
latter can remove the file without acceptance (`crates/core/src/agent.rs:3095-3126`,
`crates/core/src/inbox.rs:96-110`, modelled as `discard` in `Bruh.Durable.Inbox`).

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

/-- The volatile destination of this key (`crates/agents/src/answer.rs:64-80,
219-256`, `crates/core/src/inbox.rs:1062-1108`). A restart loses the waiter. -/
inductive Live where
  | staged | ready | taken | queued (body : String) | done
  deriving DecidableEq

/-- The requester's inbox file and journal, and whether the worker recorded
`Replied` (`crates/agents/src/lib.rs:2938-2942`, `crates/core/src/agent.rs:981-1000`). -/
structure State where
  file : Option String
  journal : List Rec := []
  replied : Bool := false
  live : Live := .staged

/-- With no discards, fresh restore folds the requester journal, skips accepted
ids, and queues each remaining message from disk (`crates/core/src/agent.rs:990-994`,
`crates/core/src/inbox.rs:933-988, 1040-1042`). Cleanup is separate. -/
def restart (key : Id) (s : State) : State :=
  { s with live := if (fold s.journal).accepted key then .done
                   else (s.file.map Live.queued).getD .done }

/-- The worker can reconstruct an outstanding reply only when the requester
has neither the file nor the acceptance (`crates/agents/src/lib.rs:1397-1409`,
`crates/core/src/inbox.rs:952-960, 1119-1130`). -/
def needsFallback (key : Id) (s : State) : Bool :=
  !s.replied && !(s.file.isSome || (fold s.journal).accepted key)

/-- One successful journal batch: the tool result or inbox input and its key
(`crates/core/src/agent.rs:2377-2419, 3019-3126, 3541-3556`). -/
def commit (key : Id) (item : Rec) (s : State) : State :=
  { s with live := .done, journal := s.journal ++ [item, .fact (.inputAccepted [key])] }

/-- Steps for one staged reply (`crates/agents/src/lib.rs:2738-2763, 4110`). -/
inductive Reach (key : Id) (body : String) : State → Prop where
  | stage : Reach key body { file := some body }
  | offer {s} : Reach key body s → s.live = .staged → Reach key body { s with live := .ready }
  | take {s} : Reach key body s → s.live = .ready → Reach key body { s with live := .taken }
  /-- Dropped waiter, failed handoff or a lost race to offer (`crates/agents/src/answer.rs:235-256,
  274-290, 353-392`, `crates/core/src/inbox.rs:1093-1108`). -/
  | fallback {s} : Reach key body s → (s.live = .staged ∨ s.live = .ready ∨ s.live = .taken) →
      Reach key body { s with live := .queued body }
  /-- Live acknowledgement or reconciliation after restart. -/
  | ack {s} : Reach key body s → Reach key body { s with replied := true }
  /-- The successful result carries the taken key (`crates/core/src/execution.rs:870-874`). -/
  | result {s} (call : Id) : Reach key body s → s.live = .taken →
      Reach key body (commit key (.results [call] .real) s)
  | input {s} : Reach key body s → s.live = .queued body → Reach key body (commit key .user s)
  /-- Best-effort removal only after acceptance (`crates/core/src/agent.rs:3499-3508`,
  `crates/core/src/inbox.rs:1132-1147`). -/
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
