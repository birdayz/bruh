/-
# The journal as a state machine: the fold

"An agent's execution state is a fold over its journal" (RFC 0035, principle 1).
This module is that fold: `Durable::fold` and the part of the conversation
projection that recovery reads (which calls are unanswered, and whether the
model still owes an answer).

Code modelled:

* `crates/core/src/durable.rs:38-87`    `Fact`
* `crates/core/src/durable.rs:116-144`   `Durable`
* `crates/core/src/durable.rs:149-235`  `Durable::fold` / `Durable::apply`
* `crates/core/src/durable.rs:248-255`  `needs_work`, `may_resume`
* `crates/core/src/durable.rs:311-327`  `needs_work_at`
* `crates/core/src/state.rs:232-252`    `State::recovered` (phase from history)
* `crates/core/src/state.rs:456-474`    `State::pending`
* `crates/core/src/item.rs:419-424`     `Item::is_progress`
-/

namespace Bruh.Durable

/-- Identifiers (call ids, durable input ids, request ids, task handles).
Strings in the code; only equality matters. (`crates/core/src/durable.rs:44`). -/
abbrev Id := Nat

/-- Models `Outcome` (`crates/core/src/durable.rs:23-33`). The failure reason is dropped. -/
inductive Outcome where
  | done | stopped | failed
  deriving DecidableEq, Repr

/-- What a tool result item says about its call.

* `real`: the tool returned it (`Agent::commit_result`, `crates/core/src/agent.rs:2379`).
* `lost`: recovery answered a call that may have run (`durable::LOST`,
  `crates/core/src/agent.rs:1295-1301`, `Synthetic::MayHaveRun`).
* `interrupted`: a repair invented for a turn that was ended, not continued
  (`State::repair_with`, `crates/core/src/state.rs:488-510`).
* `cutOff`: a supervised command's own report that it started and never
  finished (`crates/core/src/tools/bash.rs:1012-1020`).
* `refused`: the router's report that the call did not run, because the
  computer the agent is attached to is not connected (`Routed::target`,
  `crates/computers/src/lib.rs:1414`). -/
inductive Res where
  | real | lost | interrupted | cutOff | refused
  deriving DecidableEq, Repr

/-- Models `Fact` (`crates/core/src/durable.rs:38-87`). A task fact keeps only the task's
handle and whether this journal wrote it (`StartedTask::journal`,
`crates/core/src/durable.rs:101-103`). `attached remote` is
`Fact::Attached { computer }` (`crates/core/src/durable.rs:47-53`): where the agent's calls
run from here on, `false` for `"local"`. `suspended` is `Fact::Suspended`
(`crates/core/src/durable.rs:56-59`): a graceful shutdown handed the running turn over.
`copiedHistory` is `Fact::CopiedHistory` (`crates/core/src/durable.rs:71-73`): a history copy
gives up the replies its source still owes. -/
inductive Fact where
  | turnStarted
  | callsStarted (ids : List Id)
  | turnEnded (o : Outcome)
  | resumed (attempt : Nat)
  | inputAccepted (ids : List Id)
  | requestAccepted (src : Id) (id : Id)
  | requestDiscarded (input src id : Id) (reason : String)
  | replied (id : Id)
  | requestHeld (id : Id) (task : Id)
  | copiedHistory
  | taskStarted (id : Id) (own : Bool)
  | taskNotified (ids : List Id)
  | taskSettled (ids : List Id)
  | attached (remote : Bool)
  | suspended

/-- Models `SessionRecord` (`crates/core/src/session.rs:153-163`) as far as
execution reads it.

* `user`: a user-role message item (human, agent or runtime input). Not
  progress (`crates/core/src/item.rs:421`).
* `assistant calls`: the items of one model step, among them the tool calls
  `calls`. Progress.
* `results ids k`: tool result items for `ids`, each of kind `k`. Progress
  when there is one.
* `compacted`: a compaction replacement.
* `other`: usage, plugin, auxiliary and execution records. -/
inductive Rec where
  | fact (f : Fact)
  | user
  | assistant (calls : List Id)
  | results (ids : List Id) (k : Res)
  | compacted
  | other

/-- An open background task as the fold keeps it (`OpenTask`, `crates/core/src/durable.rs:107-112`). -/
structure OpenTask where
  own : Bool
  notified : Bool
  deriving DecidableEq, Repr

/-- Proof-side. Point update of a function (core has no `Function.update`). -/
def upd {β : Type} (f : Id → β) (a : Id) (b : β) : Id → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {β : Type} (f : Id → β) (a : Id) (b : β) : upd f a b a = b := by
  simp [upd]

@[simp] theorem upd_other {β : Type} (f : Id → β) (a x : Id) (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- What the journal says about execution.

The first group of fields models `Durable` (`crates/core/src/durable.rs:116-144`); maps and sets
are functions. `computer` is `Durable::computer` (`crates/core/src/durable.rs:125-127`):
whether the journal last recorded an attached computer; it outlives turns.
`suspends` is a ghost: how many `Suspended` facts the journal holds.
`ever` is a ghost: every call id any `CallsStarted` ever named
(the code clears `started` at turn boundaries and keeps no such set). The last
group is the conversation projection recovery reads: `called`/`answer` give
`State::pending` (`crates/core/src/state.rs:456-474`, assuming call ids are unique in a
journal), `mustAnswer` is `State::recovered`'s `owed` (`crates/core/src/state.rs:234-241`:
history is non-empty and its last item is not an assistant message). -/
structure D where
  working : Bool
  attempts : Nat
  started : Id → Bool
  accepted : Id → Bool
  discardedInputs : Id → Bool
  discardedReplies : Id → Option String
  last : Option Outcome
  owed : Id → Option Id
  held : Id → Option Id
  tasks : Id → Option OpenTask
  issued : Id → Bool
  ever : Id → Bool
  called : Id → Bool
  answer : Id → Option Res
  mustAnswer : Bool
  computer : Bool
  suspends : Nat

/-- The fold of the empty journal (`Durable::default`, an empty history). (`crates/core/src/durable.rs:116`). -/
def D.init : D where
  working := false
  attempts := 0
  started := fun _ => false
  accepted := fun _ => false
  discardedInputs := fun _ => false
  discardedReplies := fun _ => none
  last := none
  owed := fun _ => none
  held := fun _ => none
  tasks := fun _ => none
  issued := fun _ => false
  ever := fun _ => false
  called := fun _ => false
  answer := fun _ => none
  mustAnswer := false
  computer := false
  suspends := 0

/-- Models `Durable::apply` (`crates/core/src/durable.rs:157-235`) and the item projection.

`CallsStarted` resets the attempt count only when it names a call that was not
started before (`crates/core/src/durable.rs:165-173`): a rerun's `CallsStarted` is not
progress. `Suspended` resets it too (`crates/core/src/durable.rs:182-183`): only
exits that are not a graceful hand-off count toward the bound.

Compaction is taken to change no unanswered call: it is only committed over
complete history (`commit_projection`, `crates/core/src/agent.rs:3805-3839`, refuses malformed
history; `State::replace_history`, `crates/core/src/state.rs:279-289`, refuses while tools
run), so the calls it drops are answered ones. -/
def D.apply (d : D) : Rec → D
  | .fact .turnStarted =>
    { d with working := true, attempts := 0, started := fun _ => false }
  | .fact (.callsStarted ids) =>
    { d with started := fun c => d.started c || ids.contains c,
             ever := fun c => d.ever c || ids.contains c,
             attempts := if ids.all d.started then d.attempts else 0 }
  | .fact (.turnEnded o) =>
    { d with working := false, attempts := 0, started := fun _ => false, last := some o }
  | .fact (.resumed n) => { d with attempts := n }
  | .fact (.inputAccepted ids) =>
    { d with accepted := fun i => d.accepted i || ids.contains i }
  | .fact (.requestAccepted src id) => { d with owed := upd d.owed id (some src) }
  | .fact (.requestDiscarded input src id reason) =>
    { d with discardedInputs := upd d.discardedInputs input true,
             discardedReplies := upd d.discardedReplies id (some reason),
             owed := upd d.owed id (some src) }
  | .fact (.replied id) =>
    { d with owed := upd d.owed id none, held := upd d.held id none,
             discardedReplies := upd d.discardedReplies id none }
  | .fact (.requestHeld id task) =>
    if (d.owed id).isSome then { d with held := upd d.held id (some task) } else d
  | .fact .copiedHistory =>
    { d with owed := fun _ => none, held := fun _ => none, discardedReplies := fun _ => none }
  | .fact (.taskStarted id own) =>
    { d with issued := upd d.issued id true,
             tasks := if (d.tasks id).isSome then d.tasks else upd d.tasks id (some ⟨own, false⟩) }
  | .fact (.taskNotified ids) =>
    { d with tasks := fun t =>
        (d.tasks t).map fun o => if ids.contains t then { o with notified := true } else o }
  | .fact (.taskSettled ids) =>
    { d with tasks := fun t => if ids.contains t then none else d.tasks t }
  | .fact (.attached remote) => { d with computer := remote }
  | .fact .suspended => { d with attempts := 0, suspends := d.suspends + 1 }
  | .user => { d with mustAnswer := true }
  | .assistant calls =>
    { d with attempts := 0,
             called := fun c => d.called c || calls.contains c,
             mustAnswer := !calls.isEmpty }
  | .results ids k =>
    { d with attempts := if ids.isEmpty then d.attempts else 0,
             answer := fun c => if ids.contains c then some k else d.answer c,
             mustAnswer := d.mustAnswer || !ids.isEmpty }
  | .compacted => { d with attempts := 0 }
  | .other => d

/-- Models `Durable::fold` (`crates/core/src/durable.rs:149-155`), from any starting state. -/
def D.run (d : D) (rs : List Rec) : D := rs.foldl D.apply d

/-- The fold of a journal. (`crates/core/src/durable.rs:149`). -/
def fold (rs : List Rec) : D := D.init.run rs

/-- Models `MAX_ATTEMPTS` (`crates/core/src/durable.rs:18`). -/
def maxAttempts : Nat := 3

/-- Models `Durable::needs_work` (`crates/core/src/durable.rs:248-250`). -/
def D.needsWork (d : D) : Prop := d.working = true ∨ ∃ id, (d.owed id).isSome

/-- Models `Durable::may_resume` (`crates/core/src/durable.rs:253-255`). -/
def D.mayResume (d : D) : Bool := d.working && decide (d.attempts < maxAttempts)

/-- Models `Durable::needs_work_at` (`crates/core/src/durable.rs:311-327`): besides a turn or a
reply, an own open task whose completion notice is still owed. -/
def D.needsWorkAt (d : D) : Prop :=
  d.needsWork ∨ ∃ t o, d.tasks t = some o ∧ o.own = true ∧ o.notified = false

/-- An unanswered call: `State::pending` (`crates/core/src/state.rs:456-474`). -/
def D.pending (d : D) (c : Id) : Prop := d.called c = true ∧ d.answer c = none

/-! ## Replay is a function of the journal, and composes -/

@[simp] theorem D.run_nil (d : D) : d.run [] = d := rfl

@[simp] theorem D.run_cons (d : D) (r : Rec) (rs : List Rec) :
    d.run (r :: rs) = (d.apply r).run rs := rfl

/-- **Replay composes**: folding a journal and then a batch is folding the
journal with the batch appended. This is why the state a live agent holds
after committing a batch is the state a later executor rebuilds from the
journal, and why replaying a prefix and continuing is the same as replaying
the whole. -/
theorem D.run_append (d : D) (rs ss : List Rec) : d.run (rs ++ ss) = (d.run rs).run ss := by
  simp [D.run, List.foldl_append]

theorem fold_append (rs ss : List Rec) : fold (rs ++ ss) = (fold rs).run ss :=
  D.run_append _ _ _

/-- **Replay is deterministic**: equal journals fold to equal states. (The fold
is a function: it reads nothing but the records.) -/
theorem fold_deterministic (rs ss : List Rec) (h : rs = ss) : fold rs = fold ss := by
  rw [h]

/-! ## What the folded fields mean -/

/-- Proof-side. The last turn boundary in a list of records: `some true` for `TurnStarted`,
`some false` for `TurnEnded`. -/
def lastBoundary : List Rec → Option Bool
  | [] => none
  | r :: rs =>
    match lastBoundary rs with
    | some b => some b
    | none =>
      match r with
      | .fact .turnStarted => some true
      | .fact (.turnEnded _) => some false
      | _ => none

theorem lastBoundary_cons (r : Rec) (rs : List Rec) :
    lastBoundary (r :: rs) =
      match lastBoundary rs with
      | some b => some b
      | none =>
        match r with
        | .fact .turnStarted => some true
        | .fact (.turnEnded _) => some false
        | _ => none := rfl

/-- `working` is decided by the last turn boundary. -/
theorem run_working (d : D) (rs : List Rec) :
    (d.run rs).working = (lastBoundary rs).getD d.working := by
  induction rs generalizing d with
  | nil => rfl
  | cons r rs ih =>
    rw [D.run_cons, ih, lastBoundary_cons]
    cases h : lastBoundary rs with
    | some b => simp
    | none =>
      simp only [Option.getD_none]
      cases r with
      | fact f =>
        cases f <;> simp [D.apply]
        case requestHeld id task => split <;> rfl
      | _ => simp [D.apply]

/-- **A turn is running exactly when the journal's last turn boundary is
`TurnStarted`.** A journal with no durable facts is not working, so sessions
written before the facts existed never resume. -/
theorem fold_working (rs : List Rec) :
    (fold rs).working = true ↔ lastBoundary rs = some true := by
  unfold fold
  rw [run_working]
  cases lastBoundary rs with
  | none => simp [D.init]
  | some b => simp

/-- Proof-side. The last word on request `id`: `some (some src)` when accepted or discarded from
`src`, `some none` when it was replied to or given up by a history copy. -/
def lastRequest (id : Id) : List Rec → Option (Option Id)
  | [] => none
  | r :: rs =>
    match lastRequest id rs with
    | some x => some x
    | none =>
      match r with
      | .fact (.requestAccepted src i) | .fact (.requestDiscarded _ src i _) =>
        if i = id then some (some src) else none
      | .fact (.replied i) => if i = id then some none else none
      | .fact .copiedHistory => some none
      | _ => none

theorem lastRequest_cons (id : Id) (r : Rec) (rs : List Rec) :
    lastRequest id (r :: rs) =
      match lastRequest id rs with
      | some x => some x
      | none =>
        match r with
        | .fact (.requestAccepted src i) | .fact (.requestDiscarded _ src i _) =>
          if i = id then some (some src) else none
        | .fact (.replied i) => if i = id then some none else none
        | .fact .copiedHistory => some none
        | _ => none := rfl

theorem run_owed (d : D) (rs : List Rec) (id : Id) :
    (d.run rs).owed id = (lastRequest id rs).getD (d.owed id) := by
  induction rs generalizing d with
  | nil => rfl
  | cons r rs ih =>
    rw [D.run_cons, ih, lastRequest_cons]
    cases h : lastRequest id rs with
    | some b => simp
    | none =>
      simp only [Option.getD_none]
      cases r with
      | fact f =>
        cases f <;> simp [D.apply]
        case requestAccepted src i | requestDiscarded _ src i _ =>
          by_cases hi : i = id
          · subst hi; simp
          · have : id ≠ i := fun e => hi e.symm
            simp [hi, upd, this]
        case replied i =>
          by_cases hi : i = id
          · subst hi; simp
          · have : id ≠ i := fun e => hi e.symm
            simp [hi, upd, this]
        case requestHeld i task => split <;> rfl
      | _ => simp [D.apply]

/-- **A reply is owed for request `id` exactly when the last
request disposition for `id` is `RequestAccepted` or `RequestDiscarded`** and no
`CopiedHistory` follows it, and it is owed to the agent that fact names. -/
theorem fold_owed (rs : List Rec) (id src : Id) :
    (fold rs).owed id = some src ↔ lastRequest id rs = some (some src) := by
  unfold fold
  rw [run_owed]
  cases lastRequest id rs with
  | none => simp [D.init]
  | some b => simp

/-- A held request is an owed one (`crates/core/src/durable.rs:205-209`, `durable.rs:195-204`). -/
theorem run_held_owed (d : D) (rs : List Rec)
    (h : ∀ id, (d.held id).isSome → (d.owed id).isSome) :
    ∀ id, ((d.run rs).held id).isSome → ((d.run rs).owed id).isSome := by
  induction rs generalizing d with
  | nil => exact h
  | cons r rs ih =>
    rw [D.run_cons]
    apply ih
    intro id
    cases r with
    | fact f =>
      cases f <;> simp only [D.apply] <;> try exact h id
      case requestAccepted src i | requestDiscarded _ src i _ =>
        by_cases hi : id = i
        · subst hi; simp
        · simp only [upd, hi, ↓reduceIte]; exact h id
      case replied i =>
        by_cases hi : id = i
        · subst hi; simp
        · simp only [upd, hi, ↓reduceIte]; exact h id
      case requestHeld i task =>
        split
        · rename_i ho
          by_cases hi : id = i
          · subst hi; intro _; exact ho
          · simp only [upd, hi, ↓reduceIte]; exact h id
        · exact h id
      case copiedHistory => simp
    | _ => exact h id

/-- **Every held request is owed.** -/
theorem fold_held_owed (rs : List Rec) (id : Id) :
    ((fold rs).held id).isSome → ((fold rs).owed id).isSome :=
  run_held_owed D.init rs (by simp [D.init]) id

/-- Proof-side. Whether some `InputAccepted` fact in the list names `i`. -/
def acceptedIn (i : Id) : List Rec → Bool
  | [] => false
  | .fact (.inputAccepted ids) :: rs => ids.contains i || acceptedIn i rs
  | _ :: rs => acceptedIn i rs

theorem run_accepted (d : D) (rs : List Rec) (i : Id) :
    (d.run rs).accepted i = (d.accepted i || acceptedIn i rs) := by
  induction rs generalizing d with
  | nil => simp [acceptedIn]
  | cons r rs ih =>
    rw [D.run_cons, ih]
    cases r with
    | fact f =>
      cases f <;> simp [D.apply, acceptedIn, Bool.or_assoc]
      case requestHeld id task => split <;> rfl
    | _ => simp [D.apply, acceptedIn]

/-- **A durable input id is accepted exactly when some `InputAccepted` fact
names it**; acceptance is never undone (turn boundaries, compaction and
recovery do not clear it). -/
theorem fold_accepted (rs : List Rec) (i : Id) :
    (fold rs).accepted i = acceptedIn i rs := by
  unfold fold
  rw [run_accepted]
  simp [D.init]

/-- The fence uses the durable input key, not the potentially reused request
number. It saves the rejection and its destination without accepting input. -/
theorem discard_exact (d : D) (input src id : Id) (reason : String) :
    let next := d.apply (.fact (.requestDiscarded input src id reason))
    next.discardedInputs input = true ∧ next.accepted = d.accepted ∧
    next.owed id = some src ∧ next.discardedReplies id = some reason ∧
    ∀ other, other ≠ input → next.discardedInputs other = d.discardedInputs other := by
  simp [D.apply, upd]
  grind

/-- Even a later `Replied` or history copy cannot undo a discard fence. -/
theorem discard_persists (d : D) (rs : List Rec) (i : Id) (h : d.discardedInputs i = true) :
    (d.run rs).discardedInputs i = true := by
  induction rs generalizing d with
  | nil => exact h
  | cons r rs ih =>
    rw [D.run_cons]
    apply ih
    cases r with
    | fact f =>
      cases f <;> simp only [D.apply] <;> try exact h
      case requestHeld => split <;> exact h
      case requestDiscarded => simp [upd, h]
    | _ => exact h

/-- Acknowledgement clears the rejection, not any input suppression. -/
theorem replied_keeps_fences (d : D) (id : Id) :
    let next := d.apply (.fact (.replied id))
    next.owed id = none ∧ next.discardedReplies id = none ∧
      next.discardedInputs = d.discardedInputs := by
  simp [D.apply]

/-- Proof-side. Whether some `CallsStarted` fact in the list names call `c`. -/
def namedIn (c : Id) : List Rec → Bool
  | [] => false
  | .fact (.callsStarted ids) :: rs => ids.contains c || namedIn c rs
  | _ :: rs => namedIn c rs

theorem run_ever (d : D) (rs : List Rec) (c : Id) :
    (d.run rs).ever c = (d.ever c || namedIn c rs) := by
  induction rs generalizing d with
  | nil => simp [namedIn]
  | cons r rs ih =>
    rw [D.run_cons, ih]
    cases r with
    | fact f =>
      cases f <;> simp [D.apply, namedIn, Bool.or_assoc]
      case requestHeld id task => split <;> rfl
    | _ => simp [D.apply, namedIn]

/-- **The ghost `ever` is the journal's own record**: a call id is in it exactly
when some `CallsStarted` fact in the journal names it. -/
theorem fold_ever (rs : List Rec) (c : Id) : (fold rs).ever c = namedIn c rs := by
  unfold fold
  rw [run_ever]
  simp [D.init]

/-- Proof-side. The resume count never exceeds the largest `Resumed` attempt recorded. -/
def maxResumed : List Rec → Nat
  | [] => 0
  | .fact (.resumed n) :: rs => max n (maxResumed rs)
  | _ :: rs => maxResumed rs

theorem run_attempts_le (d : D) (rs : List Rec) :
    (d.run rs).attempts ≤ max d.attempts (maxResumed rs) := by
  induction rs generalizing d with
  | nil => simp [maxResumed]
  | cons r rs ih =>
    rw [D.run_cons]
    have := ih (d.apply r)
    cases r with
    | fact f =>
      cases f <;> simp only [D.apply, maxResumed] at this ⊢ <;> try omega
      case callsStarted ids =>
        by_cases h : ids.all d.started = true <;>
          simp only [h, ↓reduceIte, Bool.false_eq_true] at this ⊢ <;> omega
      case requestHeld id task =>
        by_cases h : (d.owed id).isSome = true <;> simp only [h, ↓reduceIte, Bool.false_eq_true] at this ⊢ <;> omega
    | results ids k =>
      simp only [D.apply, maxResumed] at this ⊢
      by_cases h : ids.isEmpty = true <;> simp only [h, ↓reduceIte, Bool.false_eq_true] at this ⊢ <;> omega
    | _ => simp only [D.apply, maxResumed] at this ⊢; omega

/-- Proof-side. A record that is not an `Attached` fact: it neither reads nor writes
`computer`. -/
def Rec.plain : Rec → Bool
  | .fact (.attached _) => false
  | _ => true

/-- No record but `Attached` reads or writes the recorded target. -/
theorem D.apply_computer (d : D) (x : Bool) (r : Rec) (h : r.plain = true) :
    ({ d with computer := x } : D).apply r = { d.apply r with computer := x } := by
  cases r with
  | fact f =>
    cases f
    case attached remote =>
      first | (simp [Rec.plain] at h) | (cases h)
    case requestHeld id task =>
      first
        | (simp only [D.apply]; split <;> rfl)
        | (by_cases ho : (d.owed id).isSome = true <;> simp [D.apply, ho])
    all_goals rfl
  | _ => rfl

/-- **Where in a batch `Attached` stands does not matter to the fold.** Folding
a batch without one from a state with the target set is folding it and then
setting the target. -/
theorem D.run_computer (d : D) (x : Bool) (b : List Rec) (h : b.all Rec.plain = true) :
    ({ d with computer := x } : D).run b = { d.run b with computer := x } := by
  induction b generalizing d with
  | nil => rfl
  | cons r rs ih =>
    simp only [List.all_cons, Bool.and_eq_true] at h
    rw [D.run_cons, D.run_cons, D.apply_computer d x r h.1, ih _ h.2]

end Bruh.Durable
