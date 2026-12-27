/-
# Bruh.Loop.Deadlock — who waits for whom, and why it ends

Models the synchronous waits between agents: `docs/specs/agents.md` "Awaiting an answer", "A
request waits for the task its turn waits on"; `docs/specs/scheduling.md` "The decision";
`docs/specs/session-messaging.md` "Interfaces" (awaiting a remote request).

What is modelled
* A *wait*: a request whose answer its requester awaits. It is *blocking* while the requester
  cannot end its turn or answer its own requesters before the answer comes: a foreground script
  awaits it (`agents.ask`, `agents.spawn` with `wait: true`: crates/agents/src/script.rs:383-424,
  crates/agents/src/answer.rs), or the requester's requests are held for the background script
  that awaits it (crates/agents/src/lib.rs:3911, 3940-3963).
* An agent is *active* while its turn runs or it holds requests for a task.
* `ask`: only with the guard. In one session the guard is "the target is below the requester in
  the tree" (`Agents::queue`, crates/agents/src/lib.rs:2064-2070, `is_descendant`,
  lib.rs:3024-3037), which makes the target strictly deeper (`depth_of`, lib.rs:2970-2979;
  creation sets `depth = depth_of(creator) + 1`, lib.rs:1597). Across sessions the only guard is
  "not itself" (`Inbox::admit_message`, crates/core/src/inbox.rs:490-492).
* `start` / `accept`: the target's turn takes queued requests at a boundary (at least one).
* `finish`: an agent with no blocking wait of its own releases every consumed request
  (crates/agents/src/lib.rs:3940-3970, 4056-4080). A task hold spans turns. Keeping it is not
  a graph step; accepting another request while held is `accept`, not `start`.
* `timeout`: a wait stops blocking its requester because its script reached a deadline or was
  handed to the background without holding the requester’s replies (`FOREGROUND_WAIT` = 120 s, crates/core/src/tool.rs:1137,
  crates/core/src/scheduling.rs:113-125; script wall time, crates/script/src/lib.rs:71-72,
  312-325). The request stays owed; this graph does not track delivery.

What the model hides, and the assumptions the theorems rest on
* `fuel`: the number of requests agents can still send. Finite fuel is the assumption that
  models issue finitely many requests; a turn that needs no answer can always end (providers and
  tools terminate: taken from `Bruh.Lifecycle`, and false behind an exhausted foreground pool).
* Task termination and the wake to release held work are assumed, not timed. No bound on
  repeated holds is proved. A held forward is not a numbered request or a blocking wait.
* Failure, pause and deletion can remove waits. A late Stop leaves unread requests queued
  (crates/agents/src/lib.rs:3899-3918, 4101-4104). The graph does not model cancellation or
  loss of wakeups; a surviving dependency must separately cease blocking before `finish`.
* A blocking `tasks collect` and a held request have no deadline of their own
  (crates/core/src/tool.rs:1472-1490): they are `blocking` waits without `timeout` unless the
  script they observe has one.
-/

namespace Bruh.Loop.Deadlock

/-- One awaited request: a `Request` whose `Waiter` an `Answer` holds
(crates/agents/src/lib.rs:752-767, crates/agents/src/answer.rs:86-125). -/
structure Wait where
  requester : Nat
  target : Nat
  /-- The requester cannot end its turn or answer its own requesters before this is answered. -/
  blocking : Bool
  /-- Already served, including a request held across turns. -/
  consumed : Bool
  deriving DecidableEq, Repr

/-- The agents table as far as waiting goes (crates/agents/src/lib.rs:564-596, 677-719). -/
structure Sys where
  /-- Requests agents can still send. -/
  fuel : Nat
  /-- Agents whose turn runs, or that hold requests for a task. -/
  active : List Nat
  waits : List Wait

/-- Proof-side: nothing runs and nothing is awaited. -/
def Sys.quiescent (s : Sys) : Prop := s.active = [] ∧ s.waits = []

/-- The target's turn consumes the selected queued requests addressed to it
(crates/core/src/agent.rs:3067-3134; recorded at crates/agents/src/lib.rs:3257-3267). -/
def consume (b : Nat) (sel : Wait → Bool) (w : Wait) : Wait :=
  if w.target = b ∧ w.consumed = false ∧ sel w = true then { w with consumed := true } else w

/-- The transitions. `guard a b`: `a` may await `b`. `deadlines`: waits can time out.
`ask`: crates/agents/src/lib.rs:2048-2128; `start`, `accept`: lib.rs:3502-3544 and
crates/core/src/agent.rs:3019-3174; `finish`: lib.rs:3940-3970, 4056-4080; `timeout`:
crates/core/src/scheduling.rs:113-125. -/
inductive Step (guard : Nat → Nat → Prop) (deadlines : Bool) : Sys → Sys → Prop
  | ask (s : Sys) (a b : Nat) (blocking : Bool) (f : Nat) :
      a ∈ s.active → guard a b → s.fuel = f + 1 →
      Step guard deadlines s { s with fuel := f, waits := ⟨a, b, blocking, false⟩ :: s.waits }
  | start (s : Sys) (b : Nat) (sel : Wait → Bool) :
      b ∉ s.active → (∃ w ∈ s.waits, w.target = b ∧ w.consumed = false ∧ sel w = true) →
      Step guard deadlines s { s with active := b :: s.active, waits := s.waits.map (consume b sel) }
  | accept (s : Sys) (b : Nat) (sel : Wait → Bool) :
      b ∈ s.active → (∃ w ∈ s.waits, w.target = b ∧ w.consumed = false ∧ sel w = true) →
      Step guard deadlines s { s with waits := s.waits.map (consume b sel) }
  | finish (s : Sys) (b : Nat) :
      b ∈ s.active → (∀ w ∈ s.waits, w.requester = b → w.blocking = false) →
      Step guard deadlines s { s with
        active := s.active.erase b,
        waits := s.waits.filter (fun w => !(decide (w.target = b) && w.consumed)) }
  | timeout (s : Sys) (pre post : List Wait) (w : Wait) :
      deadlines = true → s.waits = pre ++ w :: post → w.blocking = true →
      Step guard deadlines s { s with waits := pre ++ { w with blocking := false } :: post }

/-- Project one successful settlement onto the wait graph (crates/agents/src/lib.rs:3909-3912,
3940-3970, 4101-4104). A hold is not a `finish`: active includes held agents. A late Stop
settles the served requests instead. Unnumbered forwards have no requester waiting here. -/
def settle (s : Sys) (b : Nat) (waited late : Bool) : Sys :=
  if waited && !late then s else
    { s with
      active := s.active.erase b
      waits := s.waits.filter (fun w => !(decide (w.target = b) && w.consumed)) }

/-- A task hold preserves the wait graph. Once no child blocks the agent, release (including
late Stop) is a `finish`; an outstanding child dependency must be discharged separately. -/
theorem hold_or_finish (guard : Nat → Nat → Prop) (deadlines : Bool) (s : Sys) (b : Nat)
    (waited late : Bool) (ha : b ∈ s.active)
    (hf : ∀ w ∈ s.waits, w.requester = b → w.blocking = false) :
    (waited = true ∧ late = false ∧ settle s b waited late = s) ∨
      Step guard deadlines s (settle s b waited late) := by
  unfold settle
  split
  · rename_i h
    exact .inl (by simpa using h)
  · exact .inr (Step.finish s b ha hf)

/-- A queued request remains in the graph even when a late Stop settles held work. -/
theorem unread_still_waiting (s : Sys) (b : Nat) (waited : Bool) (w : Wait)
    (hw : w ∈ s.waits) (hu : w.consumed = false) : w ∈ (settle s b waited true).waits := by
  simp [settle, hw, hu]

/-- Proof-side: reachable from some agents' turns running with nothing awaited yet. -/
inductive Reach (guard : Nat → Nat → Prop) (deadlines : Bool) : Sys → Prop
  | init (fuel : Nat) (active : List Nat) : active.Nodup → Reach guard deadlines ⟨fuel, active, []⟩
  | step {s t : Sys} : Reach guard deadlines s → Step guard deadlines s t → Reach guard deadlines t

/-- Proof-side: the invariant. -/
structure Inv (guard : Nat → Nat → Prop) (s : Sys) : Prop where
  /-- A blocked requester is active. -/
  blocked_active : ∀ w ∈ s.waits, w.blocking = true → w.requester ∈ s.active
  /-- A consumed request belongs to an active turn. -/
  consumed_active : ∀ w ∈ s.waits, w.consumed = true → w.target ∈ s.active
  /-- Every wait was allowed by the guard. -/
  guarded : ∀ w ∈ s.waits, guard w.requester w.target
  nodup : s.active.Nodup

theorem consume_requester (b : Nat) (sel : Wait → Bool) (w : Wait) :
    (consume b sel w).requester = w.requester ∧ (consume b sel w).target = w.target ∧
    (consume b sel w).blocking = w.blocking := by
  unfold consume
  split <;> simp

theorem consume_consumed (b : Nat) (sel : Wait → Bool) (w : Wait)
    (h : (consume b sel w).consumed = true) : w.consumed = true ∨ w.target = b := by
  unfold consume at h
  split at h
  · rename_i hc
    exact Or.inr hc.1
  · exact Or.inl h

theorem step_inv {guard : Nat → Nat → Prop} {deadlines : Bool} {s t : Sys}
    (h : Step guard deadlines s t) (inv : Inv guard s) : Inv guard t := by
  cases h with
  | ask a b blocking f ha hg hf =>
    refine ⟨?_, ?_, ?_, inv.nodup⟩
    · intro w hw hb
      rcases List.mem_cons.mp hw with rfl | hw
      · exact ha
      · exact inv.blocked_active w hw hb
    · intro w hw hc
      rcases List.mem_cons.mp hw with rfl | hw
      · simp at hc
      · exact inv.consumed_active w hw hc
    · intro w hw
      rcases List.mem_cons.mp hw with rfl | hw
      · exact hg
      · exact inv.guarded w hw
  | start b sel hb hex =>
    refine ⟨?_, ?_, ?_, List.nodup_cons.mpr ⟨hb, inv.nodup⟩⟩
    · intro w hw hbl
      rcases List.mem_map.mp hw with ⟨w0, hw0, rfl⟩
      have hc := consume_requester b sel w0
      rw [hc.1]
      rw [hc.2.2] at hbl
      exact List.mem_cons_of_mem _ (inv.blocked_active w0 hw0 hbl)
    · intro w hw hcn
      rcases List.mem_map.mp hw with ⟨w0, hw0, rfl⟩
      have hc := consume_requester b sel w0
      rw [hc.2.1]
      rcases consume_consumed b sel w0 hcn with h | h
      · exact List.mem_cons_of_mem _ (inv.consumed_active w0 hw0 h)
      · rw [h]; exact List.mem_cons_self
    · intro w hw
      rcases List.mem_map.mp hw with ⟨w0, hw0, rfl⟩
      have hc := consume_requester b sel w0
      rw [hc.1, hc.2.1]
      exact inv.guarded w0 hw0
  | accept b sel hb hex =>
    refine ⟨?_, ?_, ?_, inv.nodup⟩
    · intro w hw hbl
      rcases List.mem_map.mp hw with ⟨w0, hw0, rfl⟩
      have hc := consume_requester b sel w0
      rw [hc.1]
      rw [hc.2.2] at hbl
      exact inv.blocked_active w0 hw0 hbl
    · intro w hw hcn
      rcases List.mem_map.mp hw with ⟨w0, hw0, rfl⟩
      have hc := consume_requester b sel w0
      rw [hc.2.1]
      rcases consume_consumed b sel w0 hcn with h | h
      · exact inv.consumed_active w0 hw0 h
      · rw [h]; exact hb
    · intro w hw
      rcases List.mem_map.mp hw with ⟨w0, hw0, rfl⟩
      have hc := consume_requester b sel w0
      rw [hc.1, hc.2.1]
      exact inv.guarded w0 hw0
  | finish b hb hfree =>
    refine ⟨?_, ?_, ?_, inv.nodup.erase b⟩
    · intro w hw hbl
      have hw0 := (List.mem_filter.mp hw).1
      have hne : w.requester ≠ b := fun heq => by
        have := hfree w hw0 heq
        simp [this] at hbl
      exact (List.mem_erase_of_ne hne).mpr (inv.blocked_active w hw0 hbl)
    · intro w hw hcn
      have hw' := List.mem_filter.mp hw
      have hne : w.target ≠ b := fun heq => by
        have := hw'.2
        simp [heq, hcn] at this
      exact (List.mem_erase_of_ne hne).mpr (inv.consumed_active w hw'.1 hcn)
    · intro w hw
      exact inv.guarded w (List.mem_filter.mp hw).1
  | timeout pre post w hd hq hbl =>
    have hmem : ∀ x, x ∈ pre ++ { w with blocking := false } :: post →
        x = { w with blocking := false } ∨ x ∈ s.waits := by
      intro x hx
      rw [hq]
      simp only [List.mem_append, List.mem_cons] at hx ⊢
      rcases hx with h | h | h
      · exact Or.inr (Or.inl h)
      · exact Or.inl h
      · exact Or.inr (Or.inr (Or.inr h))
    have hwm : w ∈ s.waits := by rw [hq]; simp
    refine ⟨?_, ?_, ?_, inv.nodup⟩
    · intro x hx hb
      rcases hmem x hx with rfl | h
      · simp at hb
      · exact inv.blocked_active x h hb
    · intro x hx hc
      rcases hmem x hx with rfl | h
      · exact inv.consumed_active w hwm hc
      · exact inv.consumed_active x h hc
    · intro x hx
      rcases hmem x hx with rfl | h
      · exact inv.guarded w hwm
      · exact inv.guarded x h

theorem reach_inv {guard : Nat → Nat → Prop} {deadlines : Bool} {s : Sys}
    (h : Reach guard deadlines s) : Inv guard s := by
  induction h with
  | init fuel active hn => exact ⟨by simp, by simp, by simp, hn⟩
  | step _ hs ih => exact step_inv hs ih

/-! ## Property 3: no deadlock inside one session -/

theorem exists_max_depth (depth : Nat → Nat) :
    ∀ l : List Nat, l ≠ [] → ∃ a ∈ l, ∀ c ∈ l, depth c ≤ depth a := by
  intro l
  induction l with
  | nil => intro h; exact absurd rfl h
  | cons x rest ih =>
    intro _
    cases rest with
    | nil => exact ⟨x, by simp, by simp⟩
    | cons y rest' =>
      rcases ih (by simp) with ⟨m, hm, hmax⟩
      by_cases hx : depth m ≤ depth x
      · refine ⟨x, by simp, ?_⟩
        intro c hc
        rcases List.mem_cons.mp hc with rfl | hc
        · exact Nat.le_refl _
        · exact Nat.le_trans (hmax c hc) hx
      · refine ⟨m, List.mem_cons_of_mem _ hm, ?_⟩
        intro c hc
        rcases List.mem_cons.mp hc with rfl | hc
        · omega
        · exact hmax c hc

/-- **No deadlock in one session.** When an agent may only await agents strictly deeper in the
tree, every reachable state in which something still runs or is awaited has a next step: some
turn can start, or some turn can end. No deadline is needed. -/
theorem no_deadlock (depth : Nat → Nat) {guard : Nat → Nat → Prop}
    (hg : ∀ a b, guard a b → depth a < depth b) {deadlines : Bool} {s : Sys}
    (h : Reach guard deadlines s) (hne : ¬ s.quiescent) : ∃ t, Step guard deadlines s t := by
  have inv := reach_inv h
  by_cases hact : s.active = []
  · -- nothing runs: some request is queued for an idle agent
    have hw : s.waits ≠ [] := fun hw => hne ⟨hact, hw⟩
    obtain ⟨w, rest, hq⟩ := List.exists_cons_of_ne_nil hw
    have hwm : w ∈ s.waits := by rw [hq]; simp
    have hnc : w.consumed = false := by
      cases hc : w.consumed with
      | false => rfl
      | true =>
        have := inv.consumed_active w hwm hc
        simp [hact] at this
    exact ⟨_, Step.start s w.target (fun _ => true) (by simp [hact]) ⟨w, hwm, rfl, hnc, rfl⟩⟩
  · obtain ⟨a, ha, hmax⟩ := exists_max_depth depth s.active hact
    by_cases hblk : ∃ w ∈ s.waits, w.requester = a ∧ w.blocking = true
    · -- the deepest active agent awaits a deeper, idle agent: that one can start
      obtain ⟨w, hwm, hwa, hwb⟩ := hblk
      have hdepth : depth a < depth w.target := by
        have := hg _ _ (inv.guarded w hwm)
        rwa [hwa] at this
      have hidle : w.target ∉ s.active := fun hin => by
        have := hmax w.target hin
        omega
      have hnc : w.consumed = false := by
        cases hc : w.consumed with
        | false => rfl
        | true => exact absurd (inv.consumed_active w hwm hc) hidle
      exact ⟨_, Step.start s w.target (fun _ => true) hidle ⟨w, hwm, rfl, hnc, rfl⟩⟩
    · -- the deepest active agent awaits nobody: its turn can end
      refine ⟨_, Step.finish s a ha ?_⟩
      intro w hwm hwa
      cases hb : w.blocking with
      | false => rfl
      | true => exact absurd ⟨w, hwm, hwa, hb⟩ hblk

/-- **No deadlock with deadlines.** Whatever the guard, when every blocking wait can time out,
every non-quiescent reachable state has a next step. -/
theorem no_deadlock_with_deadlines {guard : Nat → Nat → Prop} {s : Sys}
    (h : Reach guard true s) (hne : ¬ s.quiescent) : ∃ t, Step guard true s t := by
  have inv := reach_inv h
  by_cases hact : s.active = []
  · have hw : s.waits ≠ [] := fun hw => hne ⟨hact, hw⟩
    obtain ⟨w, rest, hq⟩ := List.exists_cons_of_ne_nil hw
    have hwm : w ∈ s.waits := by rw [hq]; simp
    have hnc : w.consumed = false := by
      cases hc : w.consumed with
      | false => rfl
      | true =>
        have := inv.consumed_active w hwm hc
        simp [hact] at this
    exact ⟨_, Step.start s w.target (fun _ => true) (by simp [hact]) ⟨w, hwm, rfl, hnc, rfl⟩⟩
  · by_cases hblk : ∃ w ∈ s.waits, w.blocking = true
    · obtain ⟨w, hwm, hwb⟩ := hblk
      obtain ⟨pre, post, hq⟩ := List.append_of_mem hwm
      exact ⟨_, Step.timeout s pre post w rfl hq hwb⟩
    · obtain ⟨a, rest, hq⟩ := List.exists_cons_of_ne_nil hact
      refine ⟨_, Step.finish s a (by rw [hq]; simp) ?_⟩
      intro w hwm _
      cases hb : w.blocking with
      | false => rfl
      | true => exact absurd ⟨w, hwm, hb⟩ hblk

/-! ## Termination: every wait ends -/

/-- Proof-side: the weight of a wait. Queued requests weigh more than consumed ones, blocking
ones more than those whose requester moved on. -/
def weight (w : Wait) : Nat := (if w.consumed = true then 1 else 3) + (if w.blocking = true then 1 else 0)

/-- Proof-side: the total weight of the waits. -/
def weights (ws : List Wait) : Nat := (ws.map weight).sum

/-- Proof-side: the measure. It strictly decreases with every step. -/
def measure (s : Sys) : Nat := 5 * s.fuel + weights s.waits + s.active.length

theorem weight_consume_le (b : Nat) (sel : Wait → Bool) (w : Wait) :
    weight (consume b sel w) ≤ weight w := by
  unfold consume
  split
  · rename_i hc
    simp [weight, hc.2.1]
  · exact Nat.le_refl _

theorem weights_consume_le (b : Nat) (sel : Wait → Bool) (ws : List Wait) :
    weights (ws.map (consume b sel)) ≤ weights ws := by
  induction ws with
  | nil => simp [weights]
  | cons w rest ih =>
    have := weight_consume_le b sel w
    simp only [weights, List.map_cons, List.sum_cons] at ih ⊢
    omega

theorem weights_consume_lt (b : Nat) (sel : Wait → Bool) (ws : List Wait)
    (h : ∃ w ∈ ws, w.target = b ∧ w.consumed = false ∧ sel w = true) :
    weights (ws.map (consume b sel)) + 2 ≤ weights ws := by
  induction ws with
  | nil => simp at h
  | cons w rest ih =>
    obtain ⟨x, hx, hxt, hxc, hxs⟩ := h
    simp only [weights, List.map_cons, List.sum_cons] at ih ⊢
    rcases List.mem_cons.mp hx with rfl | hx'
    · have h1 : weight (consume b sel x) + 2 ≤ weight x := by
        cases hb : x.blocking <;> simp [consume, hxt, hxc, hxs, weight, hb]
      have h2 := weights_consume_le b sel rest
      simp only [weights] at h2
      omega
    · have h1 := weight_consume_le b sel w
      have h2 := ih ⟨x, hx', hxt, hxc, hxs⟩
      omega

theorem weights_filter_le (p : Wait → Bool) (ws : List Wait) : weights (ws.filter p) ≤ weights ws := by
  induction ws with
  | nil => simp [weights]
  | cons w rest ih =>
    simp only [weights, List.filter_cons, List.map_cons, List.sum_cons] at ih ⊢
    split
    · simp only [List.map_cons, List.sum_cons]; omega
    · omega

theorem weights_append (xs ys : List Wait) : weights (xs ++ ys) = weights xs + weights ys := by
  simp [weights]

/-- Every step strictly decreases the measure. -/
theorem step_decreases {guard : Nat → Nat → Prop} {deadlines : Bool} {s t : Sys}
    (h : Step guard deadlines s t) : measure t < measure s := by
  cases h with
  | ask a b blocking f ha hg hf =>
    have hw : weight ⟨a, b, blocking, false⟩ ≤ 4 := by
      cases blocking <;> simp [weight]
    simp only [measure, weights, List.map_cons, List.sum_cons] at *
    omega
  | start b sel hb hex =>
    have := weights_consume_lt b sel s.waits hex
    simp only [measure, List.length_cons]
    omega
  | accept b sel hb hex =>
    have := weights_consume_lt b sel s.waits hex
    simp only [measure]
    omega
  | finish b hb hfree =>
    have h1 := weights_filter_le (fun w => !(decide (w.target = b) && w.consumed)) s.waits
    have h2 := List.length_erase_of_mem hb
    have h3 : 0 < s.active.length := List.length_pos_of_mem hb
    simp only [measure]
    omega
  | timeout pre post w hd hq hbl =>
    have h1 : weight { w with blocking := false } + 1 = weight w := by
      simp [weight, hbl]
    have h2 : weights (pre ++ { w with blocking := false } :: post) + 1 = weights s.waits := by
      rw [hq, weights_append, weights_append]
      simp only [weights, List.map_cons, List.sum_cons] at *
      omega
    simp only [measure]
    omega

/-- Proof-side: `Run n s t` says `t` is reached from `s` in `n` steps. -/
inductive Run (guard : Nat → Nat → Prop) (deadlines : Bool) : Nat → Sys → Sys → Prop
  | refl (s : Sys) : Run guard deadlines 0 s s
  | step {n : Nat} {s t u : Sys} :
      Run guard deadlines n s t → Step guard deadlines t u → Run guard deadlines (n + 1) s u

theorem run_measure {guard : Nat → Nat → Prop} {deadlines : Bool} {n : Nat} {s t : Sys}
    (h : Run guard deadlines n s t) : measure t + n ≤ measure s := by
  induction h with
  | refl => simp
  | step _ hs ih =>
    have := step_decreases hs
    omega

/-- **Every execution is finite.** From a state `s`, no execution has more than `measure s`
steps: agents cannot keep each other waiting for ever by taking steps. -/
theorem run_bounded {guard : Nat → Nat → Prop} {deadlines : Bool} {n : Nat} {s t : Sys}
    (h : Run guard deadlines n s t) : n ≤ measure s := by
  have := run_measure h
  omega

theorem run_reach {guard : Nat → Nat → Prop} {deadlines : Bool} {n : Nat} {s t : Sys}
    (hs : Reach guard deadlines s) (h : Run guard deadlines n s t) : Reach guard deadlines t := by
  induction h with
  | refl => exact hs
  | step _ hstep ih => exact Reach.step (ih hs) hstep

/-- **Synchronous waits always end (one session).** An execution that cannot be extended ends
with nothing running and nothing awaited: every `agents.ask` and every `agents.spawn` with
`wait: true` was answered. With `run_bounded`, every execution reaches such a state. -/
theorem waits_end (depth : Nat → Nat) {guard : Nat → Nat → Prop}
    (hg : ∀ a b, guard a b → depth a < depth b) {deadlines : Bool} {n : Nat} {s t : Sys}
    (hs : Reach guard deadlines s) (h : Run guard deadlines n s t)
    (hstuck : ∀ u, ¬ Step guard deadlines t u) : t.quiescent := by
  apply Classical.byContradiction
  intro hne
  obtain ⟨u, hu⟩ := no_deadlock depth hg (run_reach hs h) hne
  exact hstuck u hu

/-! ## Across sessions the guard does not order agents: a deadlock exists -/

/-- Proof-side: two sessions' roots, each awaiting the other in the foreground, both requests
consumed. -/
def crossed : Sys :=
  ⟨0, [0, 1], [⟨1, 0, true, true⟩, ⟨0, 1, true, true⟩]⟩

theorem crossed_reachable : Reach (fun a b => a ≠ b) false crossed := by
  have h0 : Reach (fun a b => a ≠ b) false ⟨2, [0, 1], []⟩ := Reach.init 2 [0, 1] (by decide)
  have h1 : Reach (fun a b => a ≠ b) false ⟨1, [0, 1], [⟨0, 1, true, false⟩]⟩ :=
    Reach.step h0 (Step.ask _ 0 1 true 1 (by decide) (by decide) rfl)
  have h2 : Reach (fun a b => a ≠ b) false ⟨0, [0, 1], [⟨1, 0, true, false⟩, ⟨0, 1, true, false⟩]⟩ :=
    Reach.step h1 (Step.ask _ 1 0 true 0 (by decide) (by decide) rfl)
  have h3 : Reach (fun a b => a ≠ b) false ⟨0, [0, 1], [⟨1, 0, true, true⟩, ⟨0, 1, true, false⟩]⟩ :=
    Reach.step h2 (Step.accept _ 0 (fun _ => true) (by decide)
      ⟨⟨1, 0, true, false⟩, by decide, rfl, rfl, rfl⟩)
  exact Reach.step h3 (Step.accept _ 1 (fun _ => true) (by decide)
    ⟨⟨0, 1, true, false⟩, by decide, rfl, rfl, rfl⟩)

/-- **Where "no deadlock" ends: across sessions.** With the only guard "not itself" and no
deadline, two session roots can each await the other: a reachable state where both turns run,
both requests are consumed, and no step is possible. Only a deadline ends it; that is the
decided behaviour, with the deadlines as its bound (`docs/specs/session-messaging.md`, #111). -/
theorem cross_session_ask_cycle_deadlocks :
    Reach (fun a b => a ≠ b) false crossed ∧ ¬ crossed.quiescent ∧
      ∀ t, ¬ Step (fun a b => a ≠ b) false crossed t := by
  refine ⟨crossed_reachable, by simp [Sys.quiescent, crossed], ?_⟩
  intro t h
  cases h with
  | ask a b blocking f ha hg hf => simp [crossed] at hf
  | start b sel hb hex =>
    obtain ⟨w, hw, hwt, hwc, _⟩ := hex
    simp [crossed] at hw
    rcases hw with rfl | rfl <;> simp at hwc
  | accept b sel hb hex =>
    obtain ⟨w, hw, hwt, hwc, _⟩ := hex
    simp [crossed] at hw
    rcases hw with rfl | rfl <;> simp at hwc
  | finish b hb hfree =>
    simp [crossed] at hb hfree
    rcases hb with rfl | rfl
    · exact absurd hfree.2 (by decide)
    · exact absurd hfree.1 (by decide)
  | timeout pre post w hd hq hbl => simp at hd

end Bruh.Loop.Deadlock
