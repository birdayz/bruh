/-
# Bruh.Loop.Settlement — held answers and the separate result passed uphill

One settlement under the agents table lock, with the same exclusions as `Requests`
(no separate preflight rejections, parking or failed rejection or deletion transfers). `Requests` counts deliveries but not text;
`Reply` supplies the watcher's candidate. Outcomes here precede the staging attempt
(`crates/agents/src/lib.rs:3044-3100`); a persistence error may replace one.
Here we distinguish stopped, held and released numbered requests and the optional unnumbered forward. No journal replay or delivery proof
for the forward: routing means attempting to send, not that the creator still has an inbox.

Inputs are the driver's observations: one `waited_on` result, whether Stop was noticed after
success, whether a descendant supplied a reply, and the last assistant text for diagnostics.
As in `Reply`, numbers stand for text. For comparing outcomes reserve 0 for the literal
`(no reply)`; the absence of a final is still distinct from a final saying that literally.
-/
import Bruh.Loop.Requests
import Bruh.Loop.Reply

namespace Bruh.Loop.Settlement
open Requests

/-- `Slot`'s in-memory fallbacks (crates/agents/src/lib.rs:764-773). A reopened slot starts
empty even if it recovers held requests (lib.rs:1892-1895). -/
structure Saved where
  said : Option (Nat × List Nat) := none
  last : Option Nat := none
  forward : Option Nat := none
  deriving DecidableEq, Repr

/-- Candidate for a successful turn, initialized from the requests owed at start
(crates/agents/src/lib.rs:3881-3886, 3907-3910, 3924-3927). -/
def candidate (pending : List Req) (events : List Reply.Ev) : Option Nat :=
  (events.foldl Reply.watch (Reply.watch_start (pending.any fun r => r.carried || r.held))).final

theorem inherited_candidate {pending : List Req} {r : Req} (hr : r ∈ pending)
    (h : r.carried || r.held) (events : List Reply.Ev) :
    candidate pending events = Reply.answer events := by
  have ha : (pending.any fun q => q.carried || q.held) = true := List.any_eq_true.mpr ⟨r, hr, h⟩
  unfold candidate
  rw [ha]
  exact Reply.watcher_inherited_answer_is_answer events

/-- Re-holding served ids saves a new eligible final with its coverage or preserves the old
pair intact (crates/agents/src/lib.rs:4290-4301, 4315-4320). -/
def remember (old : Saved) (servedIds : List Nat) (final : Option Nat) : Option (Nat × List Nat) :=
  match final with
  | some text => some (text, servedIds)
  | none => old.said

/-- Successful release of a numbered request (crates/agents/src/lib.rs:4350-4356, 4400-4424).
A saved text equal to the default outcome needs no separate delivery. -/
def release (said : Option (Nat × List Nat)) (final : Option Nat) (id : Nat) : Nat :=
  match final, said with
  | some text, _ => text
  | none, some (text, covered) => if id ∈ covered then text else 0
  | none, none => 0

/-- A quiet re-hold may add ids to the wait but not to the old final's coverage. -/
theorem quiet_rehold (old : Saved) (text : Nat) (covered joined : List Nat)
    (h : old.said = some (text, covered)) (id : Nat) :
    release (remember old joined none) none id = if id ∈ covered then text else 0 := by
  simp [remember, h, release]

/-- For a successful execution, the numbered ledger ignores outcome text and reply order.
Late Stop without a wait stops the old holds before fresh success; with a wait it stops the
newly formed holds. Either way all and only served requests settle (crates/agents/src/lib.rs:4243-4262,
4284-4314, 4445-4448). -/
def ledger (gone : Nat → Bool) (s : Slot) (waited late : Bool) : Slot :=
  endOk gone s (waited && !late)

/-- The accounting step is already covered by the single-delivery invariant. -/
theorem ledger_step (gone : Nat → Bool) (s : Slot) (waited late : Bool)
    (ha : s.alive = true) (hr : s.running = true) : Step s (ledger gone s waited late) :=
  Step.endOk s gone _ ha hr

/-- Unlike a stopped execution, late Stop leaves the unread queue intact. -/
theorem late_stop_keeps_unread (gone : Nat → Bool) (s : Slot) (waited : Bool) :
    (ledger gone s waited true).pending = s.pending.filter (fun r => !served s r) ∧
    (ledger gone s waited true).inbox = s.inbox := by
  simp only [ledger, Bool.not_true, Bool.and_false]
  refine ⟨ok_turn_answers_served gone s, ?_⟩
  unfold endOk
  simp only [Bool.false_eq_true, and_false, ite_false]
  exact (replyAll_frame gone _ _).2.2.2.2.1

/-- Outcome of an individual pending request (crates/agents/src/lib.rs:3190-3214, 4284-4322,
4400-4424, 4445-4448). `stopped` carries the optional diagnostic, not the saved final. -/
inductive Outcome where
  | unread
  | held
  | stopped (diagnostic : Option Nat)
  | success (text : Nat)
  deriving DecidableEq, Repr

/-- Successful execution, including a late Stop; `last` is `TurnReply::last`, not `final_reply`
(crates/agents/src/lib.rs:3635-3644, 4243-4262, 4315-4323, 4445-4448). -/
def numbered (s : Slot) (old : Saved) (waited late : Bool) (final last : Option Nat)
    (r : Req) : Outcome :=
  if !served s r then .unread
  else if waited then
    if late then .stopped (last.or (old.last.or old.forward)) else .held
  else if late && r.held then .stopped (old.last.or old.forward)
  else .success (release (if late then none else old.said) final r.id)

theorem late_stop_releasing (s : Slot) (old : Saved) (final last : Option Nat)
    (r : Req) (h : served s r = true) :
    numbered s old false true final last r =
      if r.held then .stopped (old.last.or old.forward) else .success (final.getD 0) := by
  cases final <;> simp [numbered, h, release]


/-- With a wait outstanding, Stop applies after the turn forms its holds, so even newly
served requests are stopped with the diagnostic, not the eligible final. -/
theorem late_stop_waiting (s : Slot) (old : Saved) (final last : Option Nat)
    (r : Req) (h : served s r = true) :
    numbered s old true true final last r = .stopped (last.or (old.last.or old.forward)) := by
  simp [numbered, h]

/-- The extra message to the creator, distinct from numbered replies
(crates/agents/src/lib.rs:4359-4436, 3190-3222). -/
inductive Forward where
  | none
  | hold (text : Nat)
  | send (text : Nat)
  | error
  deriving DecidableEq, Repr

/-- Route a failure, idle Stop, pause or deletion. The diagnostic is opaque. A numbered
answer to the creator already carries that failure (crates/agents/src/lib.rs:2441-2476,
3208-3222, 3249-3257, 4364-4398, 4425-4435). For an active failure only, a descendant reply
can also start a forward when nothing was answered. -/
def failForward (prior : Option Nat) (creator : Nat) (answered : List Req)
    (descendant : Bool := false) : Forward :=
  if (prior.isSome || (descendant && answered.isEmpty)) &&
      !(answered.any fun r => r.sender == creator) then .error else .none

/-- The idle, unpaused branch of `signal_stop` (crates/agents/src/lib.rs:3167-3180).
Returns the immediate forward action and whether to leave a permit for the driver. This
path uses the table only; the independent task is outside the model. -/
def idleStop (pending : List Req) (inboxEmpty : Bool) (creator : Nat) (old : Saved) :
    Forward × Bool :=
  if !pending.isEmpty || !inboxEmpty then (.none, true)
  else (failForward old.forward creator [], false)

theorem idle_forward_only (old : Saved) (creator text : Nat) (h : old.forward = some text) :
    idleStop [] true creator old = (.error, false) := by
  simp [idleStop, failForward, h]

theorem failure_not_duplicated (prior : Option Nat) (creator : Nat) (answered : List Req)
    (descendant : Bool) (r : Req) (hr : r ∈ answered) (hc : r.sender = creator) :
    failForward prior creator answered descendant = .none := by
  have ha : (answered.any fun q => q.sender == creator) = true :=
    List.any_eq_true.mpr ⟨r, hr, by simp [hc]⟩
  simp [failForward, ha]

/-- Forward path on success (crates/agents/src/lib.rs:4256-4262, 4359-4436, 4445-4448).
On release, first stop any old hold if requested. While waiting, create or update the
hold before applying late Stop. A quiet turn cannot create a forward. -/
def uphill (s : Slot) (old : Saved) (creator : Nat) (waited late descendant : Bool)
    (final : Option Nat) : Forward :=
  let servedNow := s.pending.filter (served s)
  let oldHeld := s.pending.filter Req.held
  if late && !waited && (old.forward.isSome || !oldHeld.isEmpty) then
    failForward old.forward creator oldHeld
  else
    let fresh := descendant && servedNow.isEmpty && final.isSome
    if old.forward.isNone && !fresh then .none
    else
      let text := if fresh || !waited then final.or old.forward else old.forward
      match text with
      | none => .none
      | some t =>
        if waited then
          if late then failForward (some t) creator servedNow else .hold t
        else if servedNow.any (fun r => r.sender == creator &&
            release old.said final r.id == t) then .none
        else .send t

/-- An unrelated wake does not overwrite the descendant result, even if it speaks. -/
theorem unrelated_keeps_forward (s : Slot) (old : Saved) (creator text : Nat)
    (h : old.forward = some text) (final : Option Nat) :
    uphill s old creator true false false final = .hold text := by
  simp [uphill, h]

/-- Late Stop at release cannot turn a stopped forward into a fresh success. -/
theorem stopped_forward_not_recreated (s : Slot) (old : Saved) (creator text : Nat)
    (h : old.forward = some text) (descendant : Bool) (final : Option Nat) :
    uphill s old creator false true descendant final =
      failForward old.forward creator (s.pending.filter Req.held) := by
  simp [uphill, h]

/-- State retained for the next turn after successful execution (crates/agents/src/lib.rs:4315-4323,
4425-4435, 4445-4448). The three fields have different replacement rules. -/
def save (s : Slot) (old : Saved) (creator : Nat) (waited late descendant : Bool)
    (final last : Option Nat) : Saved :=
  let covered := ids (s.pending.filter (served s))
  let holding := waited && !late && !covered.isEmpty
  { said := if holding then remember old covered final else none
    last := if holding then last.or old.last else none
    forward := match uphill s old creator waited late descendant final with
      | .hold text => some text
      | _ => none }

/-- Even when a newly consumed request joins an inherited one, a quiet re-hold never
extends the saved final to that new id. -/
theorem joined_not_covered (s : Slot) (old : Saved) (creator : Nat) (descendant : Bool)
    (last : Option Nat) (text id : Nat) (covered : List Nat)
    (h : old.said = some (text, covered)) (hi : id ∉ covered) :
    release (save s old creator true false descendant none last).said none id = 0 := by
  simp only [save]
  split <;> simp [remember, h, release, hi]

/-- A numbered success already giving the creator the saved forward suppresses a duplicate,
even on quiet release. -/
theorem quiet_forward_not_duplicated (s : Slot) (old : Saved) (creator text : Nat)
    (descendant : Bool) (r : Req) (hr : r ∈ s.pending) (hs : served s r = true)
    (hc : r.sender = creator) (hf : old.forward = some text) (ha : release old.said none r.id = text) :
    uphill s old creator false false descendant none = .none := by
  have h : ((s.pending.filter (served s)).any fun q => q.sender == creator &&
      release old.said none q.id == text) = true :=
    List.any_eq_true.mpr ⟨r, List.mem_filter.mpr ⟨hr, hs⟩, by simp [hc, ha]⟩
  simp [uphill, hf, h]

/-- When an inherited request releases without Stop, the watcher's eligible final outranks
any saved answer. Here `r` is present at both startup and settlement. -/
theorem inherited_release (s : Slot) (old : Saved) (start : List Req) (events : List Reply.Ev)
    (r : Req) (hs : r ∈ start) (hp : r ∈ s.pending) (hi : r.carried || r.held)
    (text : Nat) (he : Reply.answer events = some text) (last : Option Nat) :
    r ∈ s.pending.filter (served s) ∧
      numbered s old false false (candidate start events) last r = .success text := by
  have h : served s r = true := by simp [served, hi]
  rw [inherited_candidate hs hi, he]
  simp [hp, h, numbered, release]

/-- The text-level decision agrees with the numbered ledger: a served request remains owed
exactly when its outcome is a hold, never after success or Stop. -/
theorem served_still_owed (s : Slot) (inv : Inv s) (gone : Nat → Bool) (old : Saved)
    (waited late : Bool) (final last : Option Nat) (r : Req) (hr : r ∈ s.pending)
    (hs : served s r = true) :
    r.id ∈ ids (ledger gone s waited late).pending ↔
      numbered s old waited late final last r = .held := by
  have hmem : r ∈ s.pending.filter (served s) := List.mem_filter.mpr ⟨hr, hs⟩
  have releaseId : r.id ∉ ids (endOk gone s false).pending := by
    rw [ok_turn_answers_served]
    exact not_mem_ids_filter inv.nodup (mem_ids.mpr ⟨r, hmem, rfl⟩)
  have holdId : r.id ∈ ids (endOk gone s true).pending := by
    rw [(waiting_turn_holds_served gone s (List.ne_nil_of_mem hmem)).1]
    exact mem_ids.mpr ⟨hold r, List.mem_append_left _ (List.mem_map.mpr ⟨r, hmem, rfl⟩), rfl⟩
  cases waited <;> cases late <;> cases hh : r.held <;>
    simp [ledger, numbered, hs, hh, holdId, releaseId]

/-- When a running turn is stopped without assistant text, its old forward has a saved
stop diagnostic. Only a creator answer carrying that same diagnostic suppresses it.
`none` on a fresh request means the bare stop reason (crates/agents/src/lib.rs:4273-4280,
4309-4311, 4376-4399, 4415-4435). The common stop prefix is implicit. -/
def quietStopForward (s : Slot) (creator saved : Nat) (last : Option Nat) : Option Nat :=
  let diagnostic := last.getD saved
  let covered := s.pending.filter (stopped s)
  if covered.any (fun r => r.sender == creator &&
      (if r.held then last else none) == some diagnostic) then none else some diagnostic

/-- A bare stopped answer to a fresh request cannot suppress the saved diagnostic.
This includes a fresh request within the Stop watermark. -/
theorem bare_stop_keeps_forward (s : Slot) (creator saved : Nat) (last : Option Nat)
    (fresh : ∀ r ∈ s.pending, stopped s r = true → r.sender = creator → r.held = false) :
    quietStopForward s creator saved last = some (last.getD saved) := by
  simp only [quietStopForward]
  split
  · rename_i h
    obtain ⟨r, hr, h⟩ := List.any_eq_true.mp h
    obtain ⟨hr, hs⟩ := List.mem_filter.mp hr
    obtain ⟨hc, ht⟩ := Bool.and_eq_true_iff.mp h
    simp [fresh r hr hs (by simpa using hc)] at ht
  · rfl

/-- A descendant final starts a forward. A fresh request from the creator joins the
release turn and gets the default reply, not the saved text. That different numbered
outcome does not replace delivery of the saved forward. -/
theorem different_answer_still_forwards :
    let first := { Slot.init with running := true }
    let saved := save first {} 7 true false true (some 42) (some 42)
    let fresh : Req := ⟨0, 7, false, false⟩
    let next := { first with next := 1, pending := [fresh], consumed := [0] }
    saved.forward = some 42 ∧
      numbered next saved false false none none fresh = .success 0 ∧
      uphill next saved 7 false false false none = .send 42 := by
  decide

/-- The first turn says 42 while waiting. A second request joins a quiet re-hold.
On quiet release both are served but only the original request gets 42. -/
theorem quiet_release_after_join :
    let original : Req := ⟨0, 7, false, false⟩
    let fresh : Req := ⟨1, 7, false, false⟩
    let first := { Slot.init with running := true, next := 1, pending := [original], consumed := [0] }
    let saved := save first {} 7 true false false (some 42) (some 42)
    let second := { first with next := 2, pending := [hold original, fresh], consumed := [1] }
    let again := save second saved 7 true false false none none
    let third := { second with pending := [hold original, hold fresh], consumed := [] }
    numbered third again false false none none (hold original) = .success 42 ∧
      numbered third again false false none none (hold fresh) = .success 0 := by
  decide

end Bruh.Loop.Settlement
