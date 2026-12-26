/-
# Bruh.Loop.Inbox — the input queue and its bounded drain at a model-step boundary

Models `crates/core/src/inbox.rs` (the one core-owned input authority, `docs/specs/input.md`,
`docs/specs/scheduling.md` "Ordering and commands", "Draining and waking").

What is modelled
* `Entry` and its two predicates `is_feedback` / `is_stale` (inbox.rs:24-49).
* `Inbox::drain_tracked` (inbox.rs:1711-1761): one bounded slice per boundary.
* The queue as a system: producers enqueue at the back (inbox.rs:149-174, 813-821, 1696-1704),
  the agent drains at a boundary (agent.rs:1897 -> agent.rs:2936-3045), an idle agent claims the
  next command (inbox.rs:209-233, 1475-1485) and finishes it (inbox.rs:1506-1518).

What the model hides (abstractions)
* Text, origins and plugin payloads: an entry is an id, a kind and its byte count.
* The delivery ledger (diagnostics only) and wake-ups (`Notify`/`watch`): the model is the
  authoritative queue state; `Bruh.Loop.Inbox.feedback_accepted_within` assumes boundaries occur.
* Journal commits: `Step.drain` accepts the whole drained slice. The code commits the slice entry
  by entry and returns early on the first failed commit (agent.rs:2941-3045); that is modelled
  separately by `FStep.drainFail` (see `commit_failure_keeps_slice_tail`). Task markers are
  committed in batches: when a batch of claimed notices fails, the code discards every marker of
  that batch and queues again the entry that was to follow, where `drainFail` drops one entry.
  The failure step is atomic here: the code also filters tracked inputs revoked between drain
  and reinsertion.
* Concurrency: every transition is one critical section of `Inner.queue` (inbox.rs:355), so
  interleaving is exactly the nondeterministic choice of the next `Step`.
-/

namespace Bruh.Loop.Inbox

/-- Models `Entry` (crates/core/src/inbox.rs:24-29) up to what `drain_tracked` distinguishes. -/
inductive Kind where
  /-- `Entry::User`: a human message (a user intent). -/
  | user
  /-- `Entry::Plugin` with human origin and the current generation (a user intent). -/
  | prepared
  /-- `Entry::Plugin` with origin `Agent | Runtime`, current generation (feedback, inbox.rs:32-44). -/
  | feedback
  /-- `Entry::TaskFinished` (feedback, inbox.rs:35). -/
  | marker
  /-- `Entry::Plugin` whose generation is not the queue's (inbox.rs:46-48): drained for
  disposition only, never delivered (agent.rs:2974-2983). -/
  | stale
  /-- `Entry::Action`: an idle-only command, a FIFO barrier for later user intents. -/
  | action
  /-- `Entry::Action` holding `Action::Compact`: an idle-only command that
  `Inbox::request_compaction_for` may make eligible at the next complete-history boundary
  (inbox.rs:1347-1349, 1375-1383, 1490-1504), out of command order. -/
  | compact
  deriving DecidableEq, Repr

/-- `matches!(next.entry, Entry::Action(_))` (inbox.rs:1724). -/
def Kind.isAction : Kind → Bool
  | .action | .compact => true
  | _ => false

/-- `next.is_feedback() || stale` (inbox.rs:1729-1730): not subject to the user-intent barrier. -/
def Kind.passes : Kind → Bool
  | .feedback | .marker | .stale => true
  | _ => false

/-- One queued `Envelope` (inbox.rs:52-57). `id` is the enqueue sequence; `bytes` is `next_bytes`
(inbox.rs:1734-1739). -/
structure Entry where
  id : Nat
  kind : Kind
  bytes : Nat
  deriving DecidableEq, Repr

/-- The user-intent ordering class: human input and idle-only commands
(docs/specs/scheduling.md:223; the complement of crates/core/src/inbox.rs:1729-1730). -/
def Entry.intent (e : Entry) : Bool := !e.kind.passes

/-- The current-work-feedback class plus stale entries (docs/specs/scheduling.md:227;
crates/core/src/inbox.rs:1729-1730). -/
def Entry.passes (e : Entry) : Bool := e.kind.passes

/--
Models the loop of `Inbox::drain_tracked` (crates/core/src/inbox.rs:1720-1745).

`M` = `MAX_DRAIN_ENTRIES` (inbox.rs:19), `B` = `MAX_DRAIN_BYTES` (inbox.rs:21),
`blocked` = `user_blocked`, `n` = `out.len()`, `bytes` = the running byte count.
Returns `(out, remaining queue)`.
-/
def drainAux (M B : Nat) : Bool → Nat → Nat → List Entry → List Entry × List Entry
  | _, _, _, [] => ([], [])
  | blocked, n, bytes, e :: rest =>
    if M ≤ n then ([], e :: rest)                              -- `while out.len() < MAX_DRAIN_ENTRIES`
    else if e.kind.isAction then                               -- inbox.rs:1724-1728
      let r := drainAux M B true n bytes rest
      (r.1, e :: r.2)
    else if blocked && !e.kind.passes then                     -- inbox.rs:1730-1733
      let r := drainAux M B blocked n bytes rest
      (r.1, e :: r.2)
    else if n ≠ 0 ∧ B < bytes + e.bytes then ([], e :: rest)   -- inbox.rs:1740-1742
    else
      let r := drainAux M B blocked (n + 1) (bytes + e.bytes) rest
      (e :: r.1, r.2)                                          -- inbox.rs:1743-1744

/-- `Inbox::drain_tracked` from its initial loop state (inbox.rs:1713-1718): `blocked` is
`Queue::user_intents_blocked` (inbox.rs:235-239), a running command of this generation. -/
def drain (M B : Nat) (blocked : Bool) (q : List Entry) : List Entry × List Entry :=
  drainAux M B blocked 0 0 q

/-! ## Properties of one drain -/

/-- No loss and no duplication inside one drain: the slice and the remaining queue are a
rearrangement of the queue. -/
theorem drainAux_perm (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    ((drainAux M B b n by_ q).1 ++ (drainAux M B b n by_ q).2).Perm q := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · split
      · simpa using (List.perm_middle.trans ((ih true n by_).cons e))
      · split
        · simpa using (List.perm_middle.trans ((ih b n by_).cons e))
        · split
          · simp
          · simpa using (ih b (n + 1) (by_ + e.bytes)).cons e

/-- The drained slice keeps queue order. -/
theorem drainAux_taken_sublist (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    (drainAux M B b n by_ q).1.Sublist q := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · split
      · exact (ih true n by_).cons e
      · split
        · exact (ih b n by_).cons e
        · split
          · simp
          · exact (ih b (n + 1) (by_ + e.bytes)).cons_cons e

/-- What stays queued keeps queue order. -/
theorem drainAux_rest_sublist (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    (drainAux M B b n by_ q).2.Sublist q := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · split
      · exact (ih true n by_).cons_cons e
      · split
        · exact (ih b n by_).cons_cons e
        · split
          · simp
          · exact (ih b (n + 1) (by_ + e.bytes)).cons e

/-- A command is never drained as input (`unreachable!` at agent.rs:3025). -/
theorem drainAux_no_action (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    ∀ e ∈ (drainAux M B b n by_ q).1, e.kind.isAction = false := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · split
      · exact ih true n by_
      · split
        · exact ih b n by_
        · split
          · simp
          · intro x hx
            simp only [List.mem_cons] at hx
            rcases hx with hx | hx
            · subst hx; simp_all
            · exact ih b (n + 1) (by_ + e.bytes) x hx

/-- While user intents are blocked (a command is running, or one was passed in this scan) only
feedback and stale entries are drained. -/
theorem drainAux_blocked_passes (M B : Nat) (n by_ : Nat) (q : List Entry) :
    ∀ e ∈ (drainAux M B true n by_ q).1, e.passes = true := by
  induction q generalizing n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · split
      · exact ih n by_
      · split
        · exact ih n by_
        · split
          · simp
          · intro x hx
            simp only [List.mem_cons] at hx
            rcases hx with hx | hx
            · subst hx; simp_all [Entry.passes]
            · exact ih (n + 1) (by_ + e.bytes) x hx

theorem drainAux_blocked_no_intent (M B : Nat) (n by_ : Nat) (q : List Entry) :
    (drainAux M B true n by_ q).1.filter Entry.intent = [] := by
  rw [List.filter_eq_nil_iff]
  intro e he
  have := drainAux_blocked_passes M B n by_ q e he
  simp [Entry.intent, Entry.passes] at this ⊢
  exact this

/-- FIFO inside the feedback class: the drained feedback is exactly a prefix of the queued
feedback, the rest stays behind it in order. -/
theorem drainAux_filter_passes (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    q.filter Entry.passes =
      (drainAux M B b n by_ q).1.filter Entry.passes ++ (drainAux M B b n by_ q).2.filter Entry.passes := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · rename_i hM
      split
      · rename_i ha
        have hp : e.passes = false := by
          cases e with | mk id k by' => cases k <;> simp_all [Kind.isAction, Entry.passes, Kind.passes]
        simp [hp, ih true n by_]
      · split
        · rename_i hb
          have hp : e.passes = false := by simp [Entry.passes] at *; simp_all
          simp [hp, ih b n by_]
        · split
          · simp
          · by_cases hp : e.passes = true
            · simp [hp, ih b (n + 1) (by_ + e.bytes)]
            · simp [hp, ih b (n + 1) (by_ + e.bytes)]

/-- FIFO inside the user-intent class (human input and commands): the drained user intents are
exactly a prefix of the queued user intents; a command and everything of the class behind it
stays queued, in order. -/
theorem drainAux_filter_intent (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    q.filter Entry.intent =
      (drainAux M B b n by_ q).1.filter Entry.intent ++ (drainAux M B b n by_ q).2.filter Entry.intent := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]
  | cons e rest ih =>
    unfold drainAux
    split
    · simp
    · split
      · rename_i ha
        have hi : e.intent = true := by
          cases e with | mk id k by' => cases k <;> simp_all [Kind.isAction, Entry.intent, Kind.passes]
        have h0 := drainAux_blocked_no_intent M B n by_ rest
        have := ih true n by_
        simp [hi, h0] at this ⊢
        exact this
      · split
        · rename_i hb
          have hbt : b = true := by simp at hb; exact hb.1
          subst hbt
          have hi : e.intent = true := by simp [Entry.intent] at *; simp_all
          have h0 := drainAux_blocked_no_intent M B n by_ rest
          have := ih true n by_
          simp [hi, h0] at this ⊢
          exact this
        · split
          · simp
          · by_cases hi : e.intent = true
            · simp [hi, ih b (n + 1) (by_ + e.bytes)]
            · simp [hi, ih b (n + 1) (by_ + e.bytes)]

/-- The entry bound of one boundary (`MAX_DRAIN_ENTRIES`, inbox.rs:19, 1720). -/
theorem drainAux_length (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) :
    n + (drainAux M B b n by_ q).1.length ≤ max M n := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux]; omega
  | cons e rest ih =>
    unfold drainAux
    split
    · simp; omega
    · split
      · exact ih true n by_
      · split
        · exact ih b n by_
        · split
          · simp; omega
          · have := ih b (n + 1) (by_ + e.bytes)
            simp only [List.length_cons]
            omega

/-- Proof-side: sum of the byte counts of a slice. -/
def bytesOf (l : List Entry) : Nat := (l.map Entry.bytes).sum

/-- The byte bound of one boundary (`MAX_DRAIN_BYTES`, inbox.rs:21, 1740): once the slice is
nonempty it never grows past the budget. -/
theorem drainAux_bytes (M B : Nat) (b : Bool) (n by_ : Nat) (q : List Entry) (hn : n ≠ 0)
    (h : by_ ≤ B) : by_ + bytesOf (drainAux M B b n by_ q).1 ≤ B := by
  induction q generalizing b n by_ with
  | nil => simp [drainAux, bytesOf]; omega
  | cons e rest ih =>
    unfold drainAux
    split
    · simp [bytesOf]; omega
    · split
      · exact ih true n by_ hn h
      · split
        · exact ih b n by_ hn h
        · split
          · simp [bytesOf]; omega
          · rename_i hbr
            have hle : by_ + e.bytes ≤ B := by
              have : ¬ (B < by_ + e.bytes) := fun hlt => hbr ⟨hn, hlt⟩
              omega
            have := ih b (n + 1) (by_ + e.bytes) (by omega) hle
            simp only [bytesOf, List.map_cons, List.sum_cons] at this ⊢
            omega

/-- Proof-side: whether a scan from this state reaches an entry it may take. -/
def hasEligible : Bool → List Entry → Bool
  | _, [] => false
  | b, e :: rest =>
    if e.kind.isAction then hasEligible true rest
    else if b && !e.kind.passes then hasEligible b rest
    else true

/-- Progress: an eligible entry is drained even when it alone exceeds the byte budget
(inbox.rs:1740 `!out.is_empty() &&`), so an oversized head cannot wedge the queue. -/
theorem drainAux_progress (M B : Nat) (b : Bool) (by_ : Nat) (q : List Entry) (hM : 0 < M)
    (h : hasEligible b q = true) : (drainAux M B b 0 by_ q).1 ≠ [] := by
  induction q generalizing b with
  | nil => simp [hasEligible] at h
  | cons e rest ih =>
    unfold drainAux
    unfold hasEligible at h
    split
    · omega
    · split
      · rename_i ha
        simp [ha] at h
        exact ih true h
      · rename_i ha
        split
        · rename_i hb
          simp [ha, hb] at h
          simp at hb
          have := hb.1
          subst this
          exact ih true (by simpa [hb.2] using h)
        · split
          · rename_i hbr
            exact absurd rfl hbr.1
          · simp

/-! ## Bounded waiting: feedback is never starved -/

/-- A drain never moves a queued entry backwards. -/
theorem drainAux_position_le (M B : Nat) (b : Bool) (n by_ : Nat) (pre post : List Entry) (f : Entry) :
    f ∈ (drainAux M B b n by_ (pre ++ f :: post)).1 ∨
      ∃ pre' post', (drainAux M B b n by_ (pre ++ f :: post)).2 = pre' ++ f :: post' ∧
        pre'.length ≤ pre.length := by
  induction pre generalizing b n by_ with
  | nil =>
    simp only [List.nil_append]
    unfold drainAux
    split
    · exact Or.inr ⟨[], post, rfl, Nat.le_refl _⟩
    · split
      · exact Or.inr ⟨[], _, rfl, Nat.le_refl _⟩
      · split
        · exact Or.inr ⟨[], _, rfl, Nat.le_refl _⟩
        · split
          · exact Or.inr ⟨[], post, rfl, Nat.le_refl _⟩
          · exact Or.inl (by simp)
  | cons e pre ih =>
    simp only [List.cons_append]
    unfold drainAux
    split
    · exact Or.inr ⟨e :: pre, post, rfl, Nat.le_refl _⟩
    · split
      · rcases ih true n by_ with h | ⟨p, q, hq, hl⟩
        · exact Or.inl h
        · exact Or.inr ⟨e :: p, q, by simp [hq], by simp; omega⟩
      · split
        · rcases ih b n by_ with h | ⟨p, q, hq, hl⟩
          · exact Or.inl h
          · exact Or.inr ⟨e :: p, q, by simp [hq], by simp; omega⟩
        · split
          · exact Or.inr ⟨e :: pre, post, rfl, Nat.le_refl _⟩
          · rcases ih b (n + 1) (by_ + e.bytes) with h | ⟨p, q, hq, hl⟩
            · exact Or.inl (by simp [h])
            · exact Or.inr ⟨p, q, hq, by simp; omega⟩

/-- One boundary either accepts a queued feedback entry or strictly shortens what is queued in
front of it. Commands and blocked human input in front of it do not hold it back. -/
theorem drainAux_position_lt (M B : Nat) (b : Bool) (by_ : Nat) (pre post : List Entry) (f : Entry)
    (hM : 0 < M) (hf : f.passes = true) :
    f ∈ (drainAux M B b 0 by_ (pre ++ f :: post)).1 ∨
      ∃ pre' post', (drainAux M B b 0 by_ (pre ++ f :: post)).2 = pre' ++ f :: post' ∧
        pre'.length < pre.length := by
  have hfa : f.kind.isAction = false := by
    cases f with | mk id k by' => cases k <;> simp_all [Kind.isAction, Entry.passes, Kind.passes]
  induction pre generalizing b by_ with
  | nil =>
    simp only [List.nil_append]
    unfold drainAux
    split
    · omega
    · split
      · simp_all
      · split
        · rename_i hb
          simp [Entry.passes] at hf
          simp [hf] at hb
        · split
          · rename_i hbr
            exact absurd rfl hbr.1
          · exact Or.inl (by simp)
  | cons e pre ih =>
    simp only [List.cons_append]
    unfold drainAux
    split
    · omega
    · split
      · rcases ih true by_ with h | ⟨p, q, hq, hl⟩
        · exact Or.inl h
        · exact Or.inr ⟨e :: p, q, by simp [hq], by simp; omega⟩
      · split
        · rcases ih b by_ with h | ⟨p, q, hq, hl⟩
          · exact Or.inl h
          · exact Or.inr ⟨e :: p, q, by simp [hq], by simp; omega⟩
        · split
          · rename_i hbr
            exact absurd rfl hbr.1
          · rcases drainAux_position_le M B b (0 + 1) (by_ + e.bytes) pre post f with h | ⟨p, q, hq, hl⟩
            · exact Or.inl (by simp [h])
            · exact Or.inr ⟨p, q, hq, by simp; omega⟩

/-! ## The queue as a system -/

/-- The strict FIFO part of the user-intent class: human input and every command except a
compaction, which `context.compact` may expedite (crates/core/src/inbox.rs:1490-1504). -/
def Entry.fifo (e : Entry) : Bool := e.intent && e.kind != .compact

/-- Authoritative queue state (`Queue`, crates/core/src/inbox.rs:123-146) with ghost history. -/
structure Sys where
  /-- `Queue::entries`. -/
  queue : List Entry := []
  /-- Ghost: what the agent took, in the order it took it: drained input slices
  (agent.rs:2937) and claimed commands (inbox.rs:218-233). -/
  log : List Entry := []
  /-- Ghost: everything producers enqueued, in enqueue order. -/
  sent : List Entry := []
  /-- Ghost: entries a producer or owner removed before the agent took them (`Inbox::withdraw`,
  inbox.rs:970-1001; `settle_messages`, inbox.rs:612-614), each with an explicit disposition. -/
  withdrawn : List Entry := []
  /-- Ghost: the entry of a drained slice whose commit failed (`FStep.drainFail`). -/
  dropped : List Entry := []
  /-- `Queue::running` is a command of this generation (inbox.rs:235-239). -/
  running : Bool := false
  /-- Next enqueue sequence (`Ledger::next_input`, crates/core/src/delivery.rs:156). -/
  next : Nat := 0

/-- Proof-side: the kind of a step, so runs can count boundaries. -/
inductive Label where
  | enqueue | drain | startAction | startCompaction | finishAction | withdraw
  deriving DecidableEq, Repr

/-- The transitions of the queue. Each is one critical section of `Inner.queue`
(crates/core/src/inbox.rs:355). -/
inductive Step (M B : Nat) : Sys → Label → Sys → Prop
  /-- A producer enqueues at the back (`Queue::enqueue_stored`, inbox.rs:153-174). -/
  | enqueue (s : Sys) (k : Kind) (by_ : Nat) :
      Step M B s .enqueue { s with
        queue := s.queue ++ [⟨s.next, k, by_⟩], sent := s.sent ++ [⟨s.next, k, by_⟩], next := s.next + 1 }
  /-- The agent accepts one bounded slice at a boundary (`Agent::accept_inbox`, agent.rs:2936). -/
  | drain (s : Sys) :
      Step M B s .drain { s with
        queue := (drain M B s.running s.queue).2, log := s.log ++ (drain M B s.running s.queue).1 }
  /-- An idle agent claims the next command (`Inbox::start_action`, inbox.rs:1475-1485): no
  command is running and the first entry that is neither feedback nor stale is a command
  (`Queue::next_action_index`, inbox.rs:209-216). -/
  | startAction (s : Sys) (pre post : List Entry) (a : Entry) :
      s.running = false → s.queue = pre ++ a :: post → a.kind.isAction = true →
      (∀ e ∈ pre, e.passes = true) →
      Step M B s .startAction { s with queue := pre ++ post, log := s.log ++ [a], running := true }
  /-- A requested compaction is claimed at a complete-history boundary wherever it is queued
  (`Inbox::start_context_compaction`, inbox.rs:1490-1504). -/
  | startCompaction (s : Sys) (pre post : List Entry) (c : Entry) :
      s.running = false → s.queue = pre ++ c :: post → c.kind = .compact →
      Step M B s .startCompaction { s with queue := pre ++ post, log := s.log ++ [c], running := true }
  /-- `Inbox::finish_action` (inbox.rs:1506-1518). -/
  | finishAction (s : Sys) : Step M B s .finishAction { s with running := false }
  /-- A producer or owner removes a still-queued entry (`Inbox::withdraw`, inbox.rs:970-1001). -/
  | withdraw (s : Sys) (pre post : List Entry) (e : Entry) :
      s.queue = pre ++ e :: post →
      Step M B s .withdraw { s with queue := pre ++ post, withdrawn := s.withdrawn ++ [e] }

/-- Proof-side: states reachable from the empty queue. -/
inductive Reach (M B : Nat) : Sys → Prop
  | init : Reach M B {}
  | step {s t : Sys} {l : Label} : Reach M B s → Step M B s l t → Reach M B t

theorem drain_perm (M B : Nat) (b : Bool) (q : List Entry) :
    ((drain M B b q).1 ++ (drain M B b q).2).Perm q := drainAux_perm M B b 0 0 q

theorem filter_fifo_eq (l : List Entry) :
    l.filter Entry.fifo = (l.filter Entry.intent).filter (fun e => e.kind != .compact) := by
  rw [List.filter_filter]
  congr 1
  funext e
  simp [Entry.fifo, Bool.and_comm]

theorem drain_filter_fifo (M B : Nat) (b : Bool) (q : List Entry) :
    q.filter Entry.fifo = (drain M B b q).1.filter Entry.fifo ++ (drain M B b q).2.filter Entry.fifo := by
  rw [filter_fifo_eq, filter_fifo_eq, filter_fifo_eq, drainAux_filter_intent M B b 0 0 q, List.filter_append]
  rfl

theorem drain_filter_passes (M B : Nat) (b : Bool) (q : List Entry) :
    q.filter Entry.passes = (drain M B b q).1.filter Entry.passes ++ (drain M B b q).2.filter Entry.passes :=
  drainAux_filter_passes M B b 0 0 q

theorem action_not_passes {a : Entry} (h : a.kind.isAction = true) : a.passes = false := by
  cases a with | mk id k by' => cases k <;> simp_all [Kind.isAction, Entry.passes, Kind.passes]

theorem passes_not_fifo {e : Entry} (h : e.passes = true) : e.fifo = false := by
  simp [Entry.fifo, Entry.intent, Entry.passes] at *
  simp [h]

theorem compact_not_fifo {e : Entry} (h : e.kind = .compact) : e.fifo = false := by
  simp [Entry.fifo, h]

theorem compact_not_passes {e : Entry} (h : e.kind = .compact) : e.passes = false := by
  simp [Entry.passes, Kind.passes, h]

theorem filter_all_false {p : Entry → Bool} {l : List Entry} (h : ∀ e ∈ l, p e = false) :
    l.filter p = [] := by
  rw [List.filter_eq_nil_iff]
  intro e he
  simp [h e he]

/-- Proof-side: the invariant of the queue. -/
structure Inv (s : Sys) : Prop where
  /-- Nothing is duplicated and nothing vanishes: what was sent is exactly what was taken, what
  is still queued, and what was withdrawn or dropped with a disposition. -/
  perm : (s.log ++ s.queue ++ s.withdrawn ++ s.dropped).Perm s.sent
  /-- Feedback is taken in enqueue order. -/
  passes : (s.log.filter Entry.passes ++ s.queue.filter Entry.passes).Sublist (s.sent.filter Entry.passes)
  /-- Human input and commands are taken in enqueue order. -/
  fifo : (s.log.filter Entry.fifo ++ s.queue.filter Entry.fifo).Sublist (s.sent.filter Entry.fifo)
  /-- Identities are fresh. -/
  fresh : ∀ e ∈ s.sent, e.id < s.next
  /-- Identities are never reused. -/
  nodup : (s.sent.map Entry.id).Nodup

theorem step_inv {M B : Nat} {s t : Sys} {l : Label} (h : Step M B s l t) (inv : Inv s) : Inv t := by
  cases h with
  | enqueue k by_ =>
    refine ⟨?_, ?_, ?_, ?_, ?_⟩
    · have h1 : (s.log ++ (s.queue ++ [(⟨s.next, k, by_⟩ : Entry)]) ++ s.withdrawn ++ s.dropped).Perm
          ((s.log ++ s.queue ++ s.withdrawn ++ s.dropped) ++ [(⟨s.next, k, by_⟩ : Entry)]) := by
        simp only [List.append_assoc]
        refine List.Perm.append_left _ (List.Perm.append_left _ ?_)
        exact List.perm_append_comm.trans (by simp)
      exact h1.trans (inv.perm.append_right _)
    · simp only [List.filter_append, ← List.append_assoc]
      exact inv.passes.append (List.Sublist.refl _)
    · simp only [List.filter_append, ← List.append_assoc]
      exact inv.fifo.append (List.Sublist.refl _)
    · intro e he
      simp only [List.mem_append, List.mem_singleton] at he
      rcases he with he | rfl
      · exact Nat.lt_succ_of_lt (inv.fresh e he)
      · exact Nat.lt_succ_self _
    · simp only [List.map_append, List.map_cons, List.map_nil]
      rw [List.nodup_append]
      refine ⟨inv.nodup, by simp, ?_⟩
      intro a ha b hb
      simp only [List.mem_singleton] at hb
      subst hb
      rcases List.mem_map.mp ha with ⟨e, he, rfl⟩
      exact Nat.ne_of_lt (inv.fresh e he)
  | drain =>
    refine ⟨?_, ?_, ?_, inv.fresh, inv.nodup⟩
    · have hp := drain_perm M B s.running s.queue
      have h1 : (s.log ++ (drain M B s.running s.queue).1 ++ (drain M B s.running s.queue).2 ++ s.withdrawn
          ++ s.dropped).Perm (s.log ++ s.queue ++ s.withdrawn ++ s.dropped) := by
        simp only [List.append_assoc]
        refine List.Perm.append_left _ ?_
        rw [← List.append_assoc]
        exact hp.append_right _
      exact h1.trans inv.perm
    · simp only [List.filter_append, List.append_assoc]
      rw [← drain_filter_passes]
      exact inv.passes
    · simp only [List.filter_append, List.append_assoc]
      rw [← drain_filter_fifo]
      exact inv.fifo
  | startAction pre post a hrun hq ha hpre =>
    have hap := action_not_passes ha
    refine ⟨?_, ?_, ?_, inv.fresh, inv.nodup⟩
    · have h1 : (s.log ++ [a] ++ (pre ++ post) ++ s.withdrawn ++ s.dropped).Perm
          (s.log ++ (pre ++ a :: post) ++ s.withdrawn ++ s.dropped) := by
        simp only [List.append_assoc]
        refine List.Perm.append_left _ ?_
        simpa using (List.perm_middle (a := a) (l₁ := pre) (l₂ := post ++ (s.withdrawn ++ s.dropped))).symm
      have hp := inv.perm
      rw [hq] at hp
      exact h1.trans hp
    · have := inv.passes
      rw [hq] at this
      simpa [List.filter_append, List.filter_cons, hap] using this
    · have h0 : pre.filter Entry.fifo = [] := filter_all_false (fun e he => passes_not_fifo (hpre e he))
      have := inv.fifo
      rw [hq] at this
      by_cases hf : a.fifo = true
      · simpa [List.filter_append, List.filter_cons, hf, h0] using this
      · simpa [List.filter_append, List.filter_cons, hf, h0] using this
  | startCompaction pre post c hrun hq hc =>
    have hcp := compact_not_passes hc
    have hcf := compact_not_fifo hc
    refine ⟨?_, ?_, ?_, inv.fresh, inv.nodup⟩
    · have h1 : (s.log ++ [c] ++ (pre ++ post) ++ s.withdrawn ++ s.dropped).Perm
          (s.log ++ (pre ++ c :: post) ++ s.withdrawn ++ s.dropped) := by
        simp only [List.append_assoc]
        refine List.Perm.append_left _ ?_
        simpa using (List.perm_middle (a := c) (l₁ := pre) (l₂ := post ++ (s.withdrawn ++ s.dropped))).symm
      have hp := inv.perm
      rw [hq] at hp
      exact h1.trans hp
    · have := inv.passes
      rw [hq] at this
      simpa [List.filter_append, List.filter_cons, hcp] using this
    · have := inv.fifo
      rw [hq] at this
      simpa [List.filter_append, List.filter_cons, hcf] using this
  | finishAction => exact ⟨inv.perm, inv.passes, inv.fifo, inv.fresh, inv.nodup⟩
  | withdraw pre post e hq =>
    refine ⟨?_, ?_, ?_, inv.fresh, inv.nodup⟩
    · have h1 : (s.log ++ (pre ++ post) ++ (s.withdrawn ++ [e]) ++ s.dropped).Perm
          (s.log ++ (pre ++ e :: post) ++ s.withdrawn ++ s.dropped) := by
        simp only [List.append_assoc]
        refine List.Perm.append_left _ (List.Perm.append_left _ ?_)
        have h2 : (post ++ (s.withdrawn ++ ([e] ++ s.dropped))).Perm (e :: (post ++ (s.withdrawn ++ s.dropped))) := by
          have : (post ++ (s.withdrawn ++ ([e] ++ s.dropped))) = (post ++ s.withdrawn) ++ e :: s.dropped := by simp
          rw [this]
          exact List.perm_middle.trans (by simp)
        simpa using h2
      have hp := inv.perm
      rw [hq] at hp
      exact h1.trans hp
    · have := inv.passes
      rw [hq] at this
      refine List.Sublist.trans ?_ this
      simp only [List.filter_append]
      refine List.Sublist.append (List.Sublist.refl _) (List.Sublist.append (List.Sublist.refl _) ?_)
      exact (List.sublist_cons_self e post).filter _
    · have := inv.fifo
      rw [hq] at this
      refine List.Sublist.trans ?_ this
      simp only [List.filter_append]
      refine List.Sublist.append (List.Sublist.refl _) (List.Sublist.append (List.Sublist.refl _) ?_)
      exact (List.sublist_cons_self e post).filter _

theorem inv_init : Inv {} := by
  refine ⟨by simp, by simp, by simp, by simp, by simp⟩

/-- The queue invariant holds in every reachable state. -/
theorem reach_inv {M B : Nat} {s : Sys} (h : Reach M B s) : Inv s := by
  induction h with
  | init => exact inv_init
  | step _ hs ih => exact step_inv hs ih

/-! ## Property 1: every queued input is consumed exactly once, in order -/

/-- **Exactly once.** In every reachable state each enqueued identity occurs exactly once among
what the agent took, what is still queued, and what was withdrawn or dropped with a disposition;
and those are exactly the entries that were enqueued. -/
theorem exactly_once {M B : Nat} {s : Sys} (h : Reach M B s) :
    ((s.log ++ s.queue ++ s.withdrawn ++ s.dropped).map Entry.id).Nodup ∧
      ∀ e, e ∈ s.sent ↔ (e ∈ s.log ∨ e ∈ s.queue ∨ e ∈ s.withdrawn ∨ e ∈ s.dropped) := by
  have inv := reach_inv h
  refine ⟨(inv.perm.map Entry.id).nodup_iff.mpr inv.nodup, fun e => ?_⟩
  rw [← inv.perm.mem_iff]
  simp

/-- **Never twice.** What the agent took, it took once, and it is no longer queued. -/
theorem taken_once {M B : Nat} {s : Sys} (h : Reach M B s) :
    (s.log.map Entry.id).Nodup ∧ ∀ e ∈ s.log, e ∉ s.queue := by
  have hn := (exactly_once h).1
  simp only [List.map_append, List.append_assoc] at hn
  rw [List.nodup_append] at hn
  refine ⟨hn.1, fun e he hq => ?_⟩
  exact hn.2.2 e.id (List.mem_map.mpr ⟨e, he, rfl⟩) e.id
    (List.mem_append_left _ (List.mem_map.mpr ⟨e, hq, rfl⟩)) rfl

/-- **In order.** Within each ordering class the agent takes entries in enqueue order: feedback
(agent messages, runtime input, task markers) among itself, and human input together with
commands among themselves. -/
theorem taken_in_order {M B : Nat} {s : Sys} (h : Reach M B s) :
    (s.log.filter Entry.passes).Sublist (s.sent.filter Entry.passes) ∧
      (s.log.filter Entry.fifo).Sublist (s.sent.filter Entry.fifo) := by
  have inv := reach_inv h
  exact ⟨(List.sublist_append_left _ _).trans inv.passes, (List.sublist_append_left _ _).trans inv.fifo⟩

theorem class_exact {p : Entry → Bool} {l q sent : List Entry} (hperm : (l ++ q).Perm sent)
    (hsub : (l.filter p ++ q.filter p).Sublist (sent.filter p)) :
    sent.filter p = l.filter p ++ q.filter p := by
  have hlen : (l.filter p ++ q.filter p).length = (sent.filter p).length := by
    rw [← List.filter_append]
    exact (hperm.filter p).length_eq
  exact (hsub.eq_of_length hlen).symm

/-- **No gaps.** While nothing was withdrawn or dropped, each class is taken as a prefix of what
was enqueued: no entry of a class is overtaken by a later entry of the same class. -/
theorem no_overtaking {M B : Nat} {s : Sys} (h : Reach M B s) (hw : s.withdrawn = [])
    (hd : s.dropped = []) :
    s.sent.filter Entry.passes = s.log.filter Entry.passes ++ s.queue.filter Entry.passes ∧
      s.sent.filter Entry.fifo = s.log.filter Entry.fifo ++ s.queue.filter Entry.fifo := by
  have inv := reach_inv h
  have hp : (s.log ++ s.queue).Perm s.sent := by
    have := inv.perm
    simpa [hw, hd] using this
  exact ⟨class_exact hp inv.passes, class_exact hp inv.fifo⟩

/-- The transitions of this model never drop an entry: without a failed commit nothing is lost. -/
theorem no_drop {M B : Nat} {s : Sys} (h : Reach M B s) : s.dropped = [] := by
  induction h with
  | init => rfl
  | step _ hs ih => cases hs <;> simpa using ih

/-- **No loss.** Every enqueued entry is taken, still queued, or was withdrawn by its producer. -/
theorem no_loss {M B : Nat} {s : Sys} (h : Reach M B s) :
    ∀ e ∈ s.sent, e ∈ s.log ∨ e ∈ s.queue ∨ e ∈ s.withdrawn := by
  intro e he
  have := ((exactly_once h).2 e).mp he
  simpa [no_drop h] using this

/-- **The command barrier.** While a command runs, a boundary drains no human input. -/
theorem running_command_blocks_human_input (M B : Nat) (q : List Entry) :
    ∀ e ∈ (drain M B true q).1, e.passes = true := drainAux_blocked_passes M B 0 0 q

/-! ## No starvation of feedback -/

theorem append_cons_eq_append_cons {α : Type} {pre0 post0 pre post : List α} {e f : α}
    (h : pre0 ++ e :: post0 = pre ++ f :: post) :
    (pre0 = pre ∧ e = f ∧ post0 = post) ∨
      (∃ mid, pre = pre0 ++ e :: mid ∧ post0 = mid ++ f :: post) ∨
      (∃ mid, pre0 = pre ++ f :: mid ∧ post = mid ++ e :: post0) := by
  induction pre0 generalizing pre with
  | nil =>
    cases pre with
    | nil =>
      simp only [List.nil_append, List.cons.injEq] at h
      exact Or.inl ⟨rfl, h.1, h.2⟩
    | cons y pre' =>
      simp only [List.nil_append, List.cons_append, List.cons.injEq] at h
      exact Or.inr (Or.inl ⟨pre', by simp [h.1], h.2⟩)
  | cons x pre0' ih =>
    cases pre with
    | nil =>
      simp only [List.nil_append, List.cons_append, List.cons.injEq] at h
      exact Or.inr (Or.inr ⟨pre0', by simp [h.1], h.2.symm⟩)
    | cons y pre' =>
      simp only [List.cons_append, List.cons.injEq] at h
      rcases ih h.2 with ⟨h1, h2, h3⟩ | ⟨mid, h1, h2⟩ | ⟨mid, h1, h2⟩
      · exact Or.inl ⟨by simp [h.1, h1], h2, h3⟩
      · exact Or.inr (Or.inl ⟨mid, by simp [h.1, h1], h2⟩)
      · exact Or.inr (Or.inr ⟨mid, by simp [h.1, h1], h2⟩)

/-- Removing another entry never moves a queued entry backwards. -/
theorem remove_position {pre0 post0 pre post : List Entry} {e f : Entry}
    (h : pre0 ++ e :: post0 = pre ++ f :: post) :
    (pre0 = pre ∧ e = f ∧ post0 = post) ∨
      ∃ pre' post', pre0 ++ post0 = pre' ++ f :: post' ∧ pre'.length ≤ pre.length := by
  rcases append_cons_eq_append_cons h with h1 | ⟨mid, h1, h2⟩ | ⟨mid, h1, h2⟩
  · exact Or.inl h1
  · exact Or.inr ⟨pre0 ++ mid, post, by simp [h2], by simp [h1]⟩
  · exact Or.inr ⟨pre, mid ++ post0, by simp [h1], Nat.le_refl _⟩

/-- What the agent took stays taken; what was withdrawn stays withdrawn. -/
theorem step_mono {M B : Nat} {s t : Sys} {l : Label} (h : Step M B s l t) (f : Entry) :
    (f ∈ s.log → f ∈ t.log) ∧ (f ∈ s.withdrawn → f ∈ t.withdrawn) := by
  cases h with
  | enqueue k by_ => exact ⟨id, id⟩
  | drain => exact ⟨fun h => List.mem_append_left _ h, id⟩
  | startAction pre post a _ _ _ _ => exact ⟨fun h => List.mem_append_left _ h, id⟩
  | startCompaction pre post c _ _ _ => exact ⟨fun h => List.mem_append_left _ h, id⟩
  | finishAction => exact ⟨id, id⟩
  | withdraw pre post e _ => exact ⟨id, fun h => List.mem_append_left _ h⟩

/-- A step that is not a drain never moves a queued feedback entry backwards. -/
theorem step_position_le {M B : Nat} {s t : Sys} {l : Label} (h : Step M B s l t)
    {pre post : List Entry} {f : Entry} (hq : s.queue = pre ++ f :: post) (hf : f.passes = true) :
    f ∈ t.log ∨ f ∈ t.withdrawn ∨
      ∃ pre' post', t.queue = pre' ++ f :: post' ∧ pre'.length ≤ pre.length := by
  cases h with
  | enqueue k by_ =>
    exact Or.inr (Or.inr ⟨pre, post ++ [⟨s.next, k, by_⟩], by simp [hq], Nat.le_refl _⟩)
  | drain =>
    simp only
    rw [hq]
    rcases drainAux_position_le M B s.running 0 0 pre post f with h | ⟨p, q, h1, h2⟩
    · exact Or.inl (List.mem_append_right _ h)
    · exact Or.inr (Or.inr ⟨p, q, h1, h2⟩)
  | startAction pre0 post0 a hrun hq0 ha hpre =>
    rw [hq] at hq0
    rcases remove_position hq0.symm with ⟨_, h2, _⟩ | h
    · subst h2
      have := action_not_passes ha
      simp [hf] at this
    · exact Or.inr (Or.inr h)
  | startCompaction pre0 post0 c hrun hq0 hc =>
    rw [hq] at hq0
    rcases remove_position hq0.symm with ⟨_, h2, _⟩ | h
    · subst h2
      have := compact_not_passes hc
      simp [hf] at this
    · exact Or.inr (Or.inr h)
  | finishAction => exact Or.inr (Or.inr ⟨pre, post, hq, Nat.le_refl _⟩)
  | withdraw pre0 post0 e hq0 =>
    rw [hq] at hq0
    rcases remove_position hq0.symm with ⟨_, h2, _⟩ | h
    · subst h2
      exact Or.inr (Or.inl (by simp))
    · exact Or.inr (Or.inr h)

/-- A boundary drain accepts a queued feedback entry or strictly shortens what is ahead of it. -/
theorem drain_step_position {M B : Nat} (hM : 0 < M) {s t : Sys} (h : Step M B s .drain t)
    {pre post : List Entry} {f : Entry} (hq : s.queue = pre ++ f :: post) (hf : f.passes = true) :
    f ∈ t.log ∨ ∃ pre' post', t.queue = pre' ++ f :: post' ∧ pre'.length < pre.length := by
  cases h with
  | drain =>
    simp only [drain]
    rw [hq]
    rcases drainAux_position_lt M B s.running 0 pre post f hM hf with h | ⟨p, q, h1, h2⟩
    · exact Or.inl (List.mem_append_right _ h)
    · exact Or.inr ⟨p, q, h1, h2⟩

/-- Proof-side: `Run k s t` says `t` is reached from `s` by steps of which exactly `k` are
boundary drains. -/
inductive Run (M B : Nat) : Nat → Sys → Sys → Prop
  | refl (s : Sys) : Run M B 0 s s
  | drain {k : Nat} {s t u : Sys} : Run M B k s t → Step M B t .drain u → Run M B (k + 1) s u
  | other {k : Nat} {s t u : Sys} {l : Label} : Run M B k s t → Step M B t l u → Run M B k s u

theorem run_position {M B : Nat} (hM : 0 < M) {k : Nat} {s t : Sys} (h : Run M B k s t)
    {pre post : List Entry} {f : Entry} (hq : s.queue = pre ++ f :: post) (hf : f.passes = true) :
    f ∈ t.log ∨ f ∈ t.withdrawn ∨
      ∃ pre' post', t.queue = pre' ++ f :: post' ∧ pre'.length + k ≤ pre.length := by
  induction h with
  | refl => exact Or.inr (Or.inr ⟨pre, post, hq, Nat.le_refl _⟩)
  | drain _ hs ih =>
    rcases ih hq with h | h | ⟨p, q, h1, h2⟩
    · exact Or.inl ((step_mono hs f).1 h)
    · exact Or.inr (Or.inl ((step_mono hs f).2 h))
    · rcases drain_step_position hM hs h1 hf with h | ⟨p', q', h3, h4⟩
      · exact Or.inl h
      · exact Or.inr (Or.inr ⟨p', q', h3, by omega⟩)
  | other _ hs ih =>
    rcases ih hq with h | h | ⟨p, q, h1, h2⟩
    · exact Or.inl ((step_mono hs f).1 h)
    · exact Or.inr (Or.inl ((step_mono hs f).2 h))
    · rcases step_position_le hs h1 hf with h | h | ⟨p', q', h3, h4⟩
      · exact Or.inl h
      · exact Or.inr (Or.inl h)
      · exact Or.inr (Or.inr ⟨p', q', h3, by omega⟩)

/-- **Bounded waiting.** A queued feedback entry (an agent's request, reply or note, runtime
input, a task completion marker) with `n` entries ahead of it is accepted within `n + 1`
boundaries, whatever is enqueued meanwhile and whatever commands or blocked human input are
ahead of it, unless its producer withdraws it first. Queued commands never strand feedback. -/
theorem feedback_accepted_within {M B : Nat} (hM : 0 < M) {k : Nat} {s t : Sys}
    (h : Run M B k s t) {pre post : List Entry} {f : Entry} (hq : s.queue = pre ++ f :: post)
    (hf : f.passes = true) (hk : pre.length < k) : f ∈ t.log ∨ f ∈ t.withdrawn := by
  rcases run_position hM h hq hf with h | h | ⟨p, q, _, h2⟩
  · exact Or.inl h
  · exact Or.inr h
  · omega

/-! ## What a failed journal commit does -/

/-- The queue with failing commits: `Agent::accept_inbox` commits a drained slice entry by entry
and returns on the first failed commit (the `?` at agent.rs:2945, 2955, 2973, 3015, 3043). Since
#112 the part of the slice after the failing entry goes back to the front of the queue
(`Inbox::requeue_front`), and only the failing entry (for a batch of task notices, that batch's
markers) is marked discarded by `Acceptance::drop` (delivery.rs:211-216). The citations are of the commit in `cited-at`, before
that fix, when the whole uncommitted tail was dropped. -/
inductive FStep (M B : Nat) : Sys → Sys → Prop
  | ok {s t : Sys} {l : Label} : Step M B s l t → FStep M B s t
  /-- The commit of the slice's entry number `k` fails: entries before it were accepted, it is
  dropped, and the entries after it are queued again in front of the rest. -/
  | drainFail (s : Sys) (k : Nat) :
      k < (drain M B s.running s.queue).1.length →
      FStep M B s { s with
        queue := ((drain M B s.running s.queue).1.drop k).drop 1 ++ (drain M B s.running s.queue).2,
        log := s.log ++ (drain M B s.running s.queue).1.take k,
        dropped := s.dropped ++ ((drain M B s.running s.queue).1.drop k).take 1 }

/-- Proof-side: states reachable when commits can fail. -/
inductive FReach (M B : Nat) : Sys → Prop
  | init : FReach M B {}
  | step {s t : Sys} : FReach M B s → FStep M B s t → FReach M B t

/-- Dropping one element of a list leaves a sublist of it. -/
theorem take_drop_one_sublist (l : List Entry) (k : Nat) :
    (l.take k ++ (l.drop k).drop 1).Sublist l := by
  conv => rhs; rw [← List.take_append_drop k l]
  exact List.Sublist.append (List.Sublist.refl _) (List.drop_sublist _ _)

/-- The slice's order survives a failure, for any class `p` the drain splits as `drain_filter_*`
say: what was accepted, then what was queued again, then the rest, is a sublist of the queue. -/
theorem fail_order (p : Entry → Bool) (D R q : List Entry) (k : Nat)
    (hq : q.filter p = D.filter p ++ R.filter p) :
    ((D.take k).filter p ++ (((D.drop k).drop 1) ++ R).filter p).Sublist (q.filter p) := by
  rw [hq, List.filter_append, ← List.append_assoc, ← List.filter_append]
  exact List.Sublist.append ((take_drop_one_sublist D k).filter p) (List.Sublist.refl _)

/-- Even with failed commits nothing is duplicated and order is kept: an entry is taken once, is
still queued, or was withdrawn or dropped. -/
theorem fstep_inv {M B : Nat} {s t : Sys} (h : FStep M B s t) (inv : Inv s) : Inv t := by
  cases h with
  | ok hs => exact step_inv hs inv
  | drainFail k hk =>
    have hp := drain_perm M B s.running s.queue
    have hpa := drain_filter_passes M B s.running s.queue
    have hfi := drain_filter_fifo M B s.running s.queue
    generalize (drain M B s.running s.queue) = d at hp hpa hfi ⊢
    refine ⟨?_, ?_, ?_, inv.fresh, inv.nodup⟩
    · refine List.Perm.trans ?_ inv.perm
      refine List.Perm.trans ?_ (((hp.append_left s.log).append_right s.withdrawn).append_right s.dropped)
      rw [List.perm_iff_count]
      intro a
      have c1 : d.1.count a = (d.1.take k).count a + (d.1.drop k).count a := by
        rw [← List.count_append, List.take_append_drop]
      have c2 : (d.1.drop k).count a = ((d.1.drop k).take 1).count a + ((d.1.drop k).drop 1).count a := by
        rw [← List.count_append, List.take_append_drop]
      simp only [List.count_append]
      omega
    · refine List.Sublist.trans ?_ inv.passes
      have ho := fail_order Entry.passes d.1 d.2 s.queue k hpa
      simp only [List.filter_append, List.append_assoc] at ho ⊢
      exact List.Sublist.append (List.Sublist.refl _) ho
    · refine List.Sublist.trans ?_ inv.fifo
      have ho := fail_order Entry.fifo d.1 d.2 s.queue k hfi
      simp only [List.filter_append, List.append_assoc] at ho ⊢
      exact List.Sublist.append (List.Sublist.refl _) ho

theorem freach_inv {M B : Nat} {s : Sys} (h : FReach M B s) : Inv s := by
  induction h with
  | init => exact inv_init
  | step _ hs ih => exact fstep_inv hs ih

/-- **A failed commit loses only the entry it failed on** (in the model, where a commit is one
entry). Every entry of the drained slice after
the failing one is queued again (issue #112). -/
theorem commit_failure_keeps_slice_tail {M B : Nat} (s : Sys) (k : Nat)
    (hk : k < (drain M B s.running s.queue).1.length) :
    let (slice, rest) := drain M B s.running s.queue
    let tail := (slice.drop k).drop 1
    let t := { s with
      queue := tail ++ rest
      log := s.log ++ slice.take k
      dropped := s.dropped ++ (slice.drop k).take 1 }
    FStep M B s t ∧ ∀ e ∈ tail, e ∈ t.queue :=
  ⟨FStep.drainFail s k hk, fun _ he => List.mem_append_left _ he⟩

/-- Two human messages queued, both drained, the commit of the first fails: the second is queued
again. (The trace that refuted "no loss" before #112 failed the second commit; failing the first
shows the tail coming back.) -/
theorem commit_failure_requeues_the_second :
    ∃ s : Sys, FReach 32 65536 s ∧ (⟨0, .user, 5⟩ : Entry) ∈ s.dropped ∧
      (⟨1, .user, 7⟩ : Entry) ∈ s.queue := by
  refine ⟨_, FReach.step (FReach.step (FReach.step FReach.init
    (FStep.ok (Step.enqueue {} .user 5))) (FStep.ok (Step.enqueue _ .user 7)))
    (FStep.drainFail _ 0 (by decide)), ?_⟩
  decide

end Bruh.Loop.Inbox
