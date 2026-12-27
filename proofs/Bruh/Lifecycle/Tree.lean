/-
  Bruh.Lifecycle.Tree — the agents table as an ownership tree.

  Models `bruh_agents::Agents` (crates/agents/src/lib.rs): the table of live
  agents of one session (`Table::slots`, lib.rs:617-651), creation in two critical
  sections around an await (`build_agent` lib.rs:1652-1790: `reserve` lib.rs:3414-3422, then
  `install` lib.rs:1794-1900), `delete_as` (lib.rs:2342-2483), `Shared::close` (lib.rs:520-545) and
  `attach_root` (lib.rs:1105-1146).

  A failed delete that leaves the slots in place is a no-op here. The restore
  check against unopened specs (lib.rs:1828-1831) is outside the live tree.

  The root is agent `0`; it has no slot and is always live. A slot records its
  chain of ancestors, parent first, ending in the root: the abstraction of the
  parent-name walk of `is_descendant` (lib.rs:3360-3373), justified by
  `tree_is_closed`, which says the walk only ever meets live slots.

  Proved, for every interleaving of creations, deletions, closes and session
  switches:
  * `tree_is_closed` — every live agent's parent is the root or a live agent
    (no orphan agent), and its recorded ancestors are its parent's plus the
    parent;
  * `delete_removes_subtree` — after `delete a`, neither `a` nor any agent
    below it is in the table;
  * `closed_table_is_empty` — once closed, the table holds no agent, and no
    creation in flight can install one;
  * `stale_build_cannot_install` — a creation started before a session switch
    cannot install after it;
  * `dead_creator_cannot_install` — a creation in flight whose creator was
    deleted (or retired any other way) never installs, even if a new agent
    takes the creator's name;
  * `suspending_table_admits_nothing`, `suspension_gains_no_agent` — once a
    suspension has read the table, no creation installs, so the agents it
    asks are the agents it retires.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Tree

open Bruh.Lifecycle

/-- A live agent (`Slot`, crates/agents/src/lib.rs:732-774). -/
structure Slot where
  name : Nat
  /-- `SlotSpec::parent`: its creator. -/
  parent : Nat
  /-- `Slot::life`: the incarnation's serial, never reused (`Table::next_life`). -/
  life : Nat
  /-- Its creator, its creator's creator, …, the root. -/
  ancestors : List Nat
  deriving DecidableEq, Repr

/-- A creation in flight: between `reserve` (crates/agents/src/lib.rs:3414-3422)
    and `install` (crates/agents/src/lib.rs:1794-1900). -/
structure Build where
  name : Nat
  creator : Nat
  /-- The creator's incarnation, for `check_life` (lib.rs:676-691); none for the root. -/
  creatorLife : Option Nat
  /-- `Life::generation` of the build (lib.rs:3416-3419). -/
  gen : Nat
  deriving DecidableEq, Repr

/-- The agents table (`Table`, crates/agents/src/lib.rs:617-651) with
    `Shared::closed`. -/
structure Table where
  /-- `Table::generation`, bumped by `attach_root`. -/
  gen : Nat := 0
  /-- `Shared::closed`. -/
  closed : Bool := false
  /-- `Table::suspending` (lib.rs:628): a suspension has read the table. -/
  suspending : Bool := false
  slots : List Slot := []
  /-- Creations in flight, of this generation or an older one. -/
  builds : List Build := []
  nextLife : Nat := 0
  deriving DecidableEq, Repr

/-- The table's operations: `reserve` (crates/agents/src/lib.rs:3414-3422),
    `install` (lib.rs:1794-1900), `delete_as` (lib.rs:2342-2483),
    `Shared::close` (lib.rs:520-545), `attach_root` (lib.rs:1105-1146). -/
inductive Act where
  /-- `build_agent`'s first critical section: `creator` reserves `name`. -/
  | reserve (name creator : Nat)
  /-- `install`: the creation of `name` completes. -/
  | install (name : Nat)
  /-- The creation fails or is dropped (`Reservation::drop`, lib.rs:3432-3447). -/
  | abandon (name : Nat)
  | delete (name : Nat)
  /-- `Shared::close`: `Agents::shutdown`, `suspend`, the last owner's drop. -/
  | close
  /-- `attach_root`: the root changed session. -/
  | attachRoot
  /-- `Agents::suspend` reads the table and fences it, in one critical
      section (lib.rs:973-981). -/
  | suspendSnapshot
  deriving DecidableEq, Repr

/-- The slot of `name` in `Table::slots` (crates/agents/src/lib.rs:617-651). -/
def slotOf (t : Table) (name : Nat) : Option Slot := t.slots.find? (fun s => s.name == name)

/-- `name` is live: the root, or it has a slot (`Table::slots`,
    crates/agents/src/lib.rs:617-651). -/
def live (t : Table) (name : Nat) : Bool := name == 0 || (slotOf t name).isSome

/-- `name_taken` (crates/agents/src/lib.rs:3378-3391): a slot, or a creation
    of this generation. -/
def taken (t : Table) (name : Nat) : Bool :=
  (slotOf t name).isSome || t.builds.any (fun b => b.name == name && b.gen == t.gen)

/-- `install`'s admission (crates/agents/src/lib.rs:1804-1836) for build `b`:
    refused once the table is closed or a suspension has read it
    (lib.rs:1805-1812). -/
def admits (t : Table) (b : Build) : Bool :=
  !t.closed && !t.suspending && b.gen == t.gen &&
  (match b.creatorLife with
   | none => b.creator == 0
   | some l => (slotOf t b.creator).any (fun s => s.life == l)) &&
  !(slotOf t b.name).isSome && b.name != 0

/-- The chain a new slot records: its creator, then the creator's own chain.
    The abstraction of the parent-name walk of `is_descendant`
    (crates/agents/src/lib.rs:3360-3373). -/
def ancestorsOf (t : Table) (creator : Nat) : List Nat :=
  match slotOf t creator with
  | some s => creator :: s.ancestors
  | none => [creator]

/-- `is_descendant` (crates/agents/src/lib.rs:3360-3373): `name` is below `a`. -/
def below (a : Nat) (s : Slot) : Bool := s.ancestors.contains a

/-- The slots `delete_as` retires: `a` and everything below it
    (crates/agents/src/lib.rs:2371-2417). -/
def doomed (a : Nat) (s : Slot) : Bool := s.name == a || below a s

/-- The table's step function: one case per critical section of
    crates/agents/src/lib.rs:1652-1900 (creation), lib.rs:2342-2483 (deletion),
    lib.rs:520-545 (close) and lib.rs:1105-1146 (session switch), as listed at `Act`. -/
def apply (t : Table) : Act → Table
  | .reserve name creator =>
    if name != 0 && !taken t name && live t creator then
      { t with builds := t.builds ++
          [{ name := name, creator := creator,
             creatorLife := (slotOf t creator).map (·.life), gen := t.gen }] }
    else t
  | .install name =>
    match t.builds.find? (fun b => b.name == name) with
    | none => t
    | some b =>
      let rest := t.builds.filter (fun x => x != b)
      if admits t b then
        { t with builds := rest, nextLife := t.nextLife + 1,
                 slots := t.slots ++ [{ name := b.name, parent := b.creator, life := t.nextLife + 1,
                                        ancestors := ancestorsOf t b.creator }] }
      else { t with builds := rest }
  | .abandon name => { t with builds := t.builds.filter (fun b => b.name != name) }
  | .delete a =>
    if !t.closed && (slotOf t a).isSome then
      { t with slots := t.slots.filter (fun s => !doomed a s) }
    else t
  | .close => { t with closed := true, slots := [] }
  | .attachRoot => { t with slots := [], gen := t.gen + 1 }
  | .suspendSnapshot => { t with suspending := true }

/-! ## The invariant -/

/-- Proof-side: the table's invariant. -/
structure Wf (t : Table) : Prop where
  /-- No slot is the root, and lives were all issued by this table. -/
  named : ∀ s ∈ t.slots, s.name ≠ 0 ∧ s.life ≤ t.nextLife
  /-- Every agent's parent is the root or a live agent, whose ancestors are
      the rest of its own. -/
  parents : ∀ s ∈ t.slots,
    (s.parent = 0 ∧ s.ancestors = [0]) ∨
    (∃ p ∈ t.slots, p.name = s.parent ∧ s.ancestors = p.name :: p.ancestors)
  /-- A closed table holds nothing. -/
  closed_empty : t.closed = true → t.slots = []
  builds_gen : ∀ b ∈ t.builds, b.gen ≤ t.gen
  /-- A creation by the root carries no life; by an agent, that agent's. -/
  builds_root : ∀ b ∈ t.builds, b.creatorLife = none → b.creator = 0

theorem wf_init : Wf {} := by
  constructor <;> simp

theorem slotOf_mem {t : Table} {name : Nat} {s : Slot} (h : slotOf t name = some s) :
    s ∈ t.slots ∧ s.name = name := by
  unfold slotOf at h
  have h1 := List.mem_of_find?_eq_some h
  have h2 := List.find?_some h
  exact ⟨h1, by simpa using h2⟩

theorem wf_step (t : Table) (a : Act) (w : Wf t) : Wf (apply t a) := by
  obtain ⟨hn, hp, hc, hb, hr⟩ := w
  cases a with
  | reserve name creator =>
    simp only [apply]
    split
    · rename_i hguard
      refine ⟨hn, hp, hc, ?_, ?_⟩
      · intro b hbm
        simp only [List.mem_append, List.mem_singleton] at hbm
        rcases hbm with h | h
        · exact hb b h
        · subst h; exact Nat.le_refl _
      · intro b hbm hnone
        simp only [List.mem_append, List.mem_singleton] at hbm
        rcases hbm with h | h
        · exact hr b h hnone
        · subst h
          simp only [Option.map_eq_none_iff] at hnone
          simp only [Bool.and_eq_true, live, Bool.or_eq_true, beq_iff_eq] at hguard
          rcases hguard.2 with h0 | h1
          · exact h0
          · simp [hnone] at h1
    · exact ⟨hn, hp, hc, hb, hr⟩
  | install name =>
    simp only [apply]
    split
    · exact ⟨hn, hp, hc, hb, hr⟩
    · rename_i b hfind
      have hbmem : b ∈ t.builds := List.mem_of_find?_eq_some hfind
      have restB : ∀ x ∈ t.builds.filter (fun x => x != b), x ∈ t.builds :=
        fun x hx => (List.mem_filter.mp hx).1
      split
      · rename_i hadm
        simp only [admits, Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq, bne_iff_ne,
          ne_eq] at hadm
        obtain ⟨⟨⟨⟨⟨hopen, _⟩, hgen⟩, hcre⟩, hfree⟩, hname⟩ := hadm
        refine ⟨?_, ?_, ?_, ?_, ?_⟩
        · intro s hs
          simp only [List.mem_append, List.mem_singleton] at hs
          rcases hs with h | h
          · exact ⟨(hn s h).1, Nat.le_succ_of_le (hn s h).2⟩
          · subst h; exact ⟨hname, Nat.le_refl _⟩
        · intro s hs
          simp only [List.mem_append, List.mem_singleton] at hs
          rcases hs with h | h
          · rcases hp s h with h0 | ⟨p, hpm, e1, e2⟩
            · exact Or.inl h0
            · exact Or.inr ⟨p, List.mem_append_left _ hpm, e1, e2⟩
          · subst h
            cases hcl : b.creatorLife with
            | none =>
              have h0 := hr b hbmem hcl
              left
              refine ⟨h0, ?_⟩
              simp only [ancestorsOf]
              cases hs0 : slotOf t b.creator with
              | none => simp [h0]
              | some s0 =>
                have := (slotOf_mem hs0).2
                have := (hn s0 (slotOf_mem hs0).1).1
                omega
            | some l =>
              rw [hcl] at hcre
              cases hs0 : slotOf t b.creator with
              | none => simp [hs0] at hcre
              | some s0 =>
                right
                refine ⟨s0, List.mem_append_left _ (slotOf_mem hs0).1, (slotOf_mem hs0).2, ?_⟩
                simp [ancestorsOf, hs0, (slotOf_mem hs0).2]
        · intro hcl
          simp [hopen] at hcl
        · intro x hx; exact hb x (restB x hx)
        · intro x hx; exact hr x (restB x hx)
      · exact ⟨hn, hp, hc, fun x hx => hb x (restB x hx), fun x hx => hr x (restB x hx)⟩
  | abandon name =>
    exact ⟨hn, hp, hc, fun x hx => hb x (List.mem_filter.mp hx).1,
      fun x hx => hr x (List.mem_filter.mp hx).1⟩
  | delete a =>
    simp only [apply]
    split
    · refine ⟨?_, ?_, ?_, hb, hr⟩
      · intro s hs; exact hn s (List.mem_filter.mp hs).1
      · intro s hs
        obtain ⟨hsm, hkeep⟩ := List.mem_filter.mp hs
        simp only [doomed, below, Bool.not_eq_true', Bool.or_eq_false_iff, beq_eq_false_iff_ne,
          ne_eq, List.contains_eq_mem, decide_eq_false_iff_not] at hkeep
        rcases hp s hsm with h0 | ⟨p, hpm, e1, e2⟩
        · exact Or.inl h0
        · right
          refine ⟨p, List.mem_filter.mpr ⟨hpm, ?_⟩, e1, e2⟩
          simp only [doomed, below, Bool.not_eq_true', Bool.or_eq_false_iff, beq_eq_false_iff_ne,
            ne_eq, List.contains_eq_mem, decide_eq_false_iff_not]
          have hnot := hkeep.2
          rw [e2] at hnot
          simp only [List.mem_cons, not_or] at hnot
          exact ⟨fun e => hnot.1 e.symm, hnot.2⟩
      · intro hcl
        have := hc hcl
        simp [this]
    · exact ⟨hn, hp, hc, hb, hr⟩
  | close =>
    refine ⟨?_, ?_, fun _ => rfl, hb, hr⟩
    · intro s hs; simp [apply] at hs
    · intro s hs; simp [apply] at hs
  | attachRoot =>
    refine ⟨?_, ?_, fun _ => rfl, ?_, hr⟩
    · intro s hs; simp [apply] at hs
    · intro s hs; simp [apply] at hs
    · intro b hbm; exact Nat.le_succ_of_le (hb b hbm)
  | suspendSnapshot => exact ⟨hn, hp, hc, hb, hr⟩

theorem wf_run (acts : List Act) : Wf (run apply {} acts) :=
  invariant_run apply Wf wf_step acts {} wf_init

/-- **`tree_is_closed`.** In every reachable table, every live agent's parent
    is the root or a live agent, and its ancestors are that parent followed by
    the parent's own: the tree has no orphan, whatever creations, deletions,
    closes and session switches interleaved. -/
theorem tree_is_closed (acts : List Act) (s : Slot) (hs : s ∈ (run apply {} acts).slots) :
    (s.parent = 0 ∧ s.ancestors = [0]) ∨
    (∃ p ∈ (run apply {} acts).slots, p.name = s.parent ∧ s.ancestors = p.name :: p.ancestors) :=
  (wf_run acts).parents s hs

/-- **`delete_removes_subtree`.** After `delete a` of a live agent in an open
    table, no slot is `a` or has `a` among its ancestors: the agent and
    everything below it left the table in one critical section. -/
theorem delete_removes_subtree (t : Table) (a : Nat) (hopen : t.closed = false)
    (hlive : (slotOf t a).isSome = true) :
    ∀ s ∈ (apply t (.delete a)).slots, s.name ≠ a ∧ a ∉ s.ancestors := by
  intro s hs
  simp only [apply, hopen, hlive, Bool.not_false, Bool.and_self, ite_true] at hs
  have := (List.mem_filter.mp hs).2
  simp only [doomed, below, Bool.not_eq_true', Bool.or_eq_false_iff, beq_eq_false_iff_ne, ne_eq,
    List.contains_eq_mem, decide_eq_false_iff_not] at this
  exact this

/-- **`closed_table_is_empty`.** Once `Shared::close` ran, the table holds no
    agent, in that state and every later one: a creation still in flight
    cannot install (lib.rs:1805-1812). -/
theorem closed_table_is_empty (acts more : List Act)
    (hc : (run apply {} acts).closed = true) :
    (run apply (run apply {} acts) more).slots = [] := by
  have stable : ∀ (t : Table) (a : Act), t.closed = true → (apply t a).closed = true := by
    intro t a h
    cases a with
    | reserve name creator => simp only [apply]; split <;> simp [h]
    | install name =>
      simp only [apply]
      split
      · exact h
      · split <;> simp [h]
    | abandon name => simp [apply, h]
    | delete a => simp only [apply]; split <;> simp [h]
    | close => simp [apply]
    | attachRoot => simp [apply, h]
    | suspendSnapshot => simp [apply, h]
  have hc' := invariant_run apply (fun t => t.closed = true) stable more _ hc
  rw [← run_append] at hc' ⊢
  exact (wf_run (acts ++ more)).closed_empty hc'

/-- **`stale_build_cannot_install`.** A creation whose generation is not the
    table's (it was started before `attach_root`) installs nothing. -/
theorem stale_build_cannot_install (t : Table) (b : Build)
    (hfind : t.builds.find? (fun x => x.name == b.name) = some b) (hgen : b.gen ≠ t.gen) :
    (apply t (.install b.name)).slots = t.slots := by
  have : admits t b = false := by
    simp [admits, hgen]
  simp [apply, hfind, this]

/-- A life that no slot has, and that was already issued, is never a slot's
    again: lives are issued once (`Table::next_life`). -/
theorem dead_life_stays_dead (l : Nat) (t : Table) (a : Act)
    (h : l ≤ t.nextLife ∧ ∀ s ∈ t.slots, s.life ≠ l) :
    l ≤ (apply t a).nextLife ∧ ∀ s ∈ (apply t a).slots, s.life ≠ l := by
  obtain ⟨hle, hno⟩ := h
  cases a with
  | reserve name creator => simp only [apply]; split <;> exact ⟨hle, hno⟩
  | install name =>
    simp only [apply]
    split
    · exact ⟨hle, hno⟩
    · split
      · refine ⟨Nat.le_succ_of_le hle, ?_⟩
        intro s hs
        simp only [List.mem_append, List.mem_singleton] at hs
        rcases hs with h | h
        · exact hno s h
        · subst h; simp only []; omega
      · exact ⟨hle, hno⟩
  | abandon name => exact ⟨hle, hno⟩
  | delete a =>
    simp only [apply]
    split
    · exact ⟨hle, fun s hs => hno s (List.mem_filter.mp hs).1⟩
    · exact ⟨hle, hno⟩
  | close => exact ⟨hle, by intro s hs; simp [apply] at hs⟩
  | attachRoot => exact ⟨hle, by intro s hs; simp [apply] at hs⟩
  | suspendSnapshot => exact ⟨hle, hno⟩

/-- **`dead_creator_cannot_install`.** If the incarnation `l` of a creator is
    no longer in the table (it was deleted, or the table was closed or
    switched), a creation it started never installs, in any continuation —
    even after a new agent took the creator's name, because that agent has
    another life. -/
theorem dead_creator_cannot_install (t : Table) (l : Nat) (more : List Act)
    (hissued : l ≤ t.nextLife) (hdead : ∀ s ∈ t.slots, s.life ≠ l) (b : Build)
    (hb : b.creatorLife = some l) :
    admits (run apply t more) b = false := by
  have := invariant_run apply (fun t => l ≤ t.nextLife ∧ ∀ s ∈ t.slots, s.life ≠ l)
    (dead_life_stays_dead l) more t ⟨hissued, hdead⟩
  obtain ⟨_, hno⟩ := this
  have hcre : (slotOf (run apply t more) b.creator).any (fun s => s.life == l) = false := by
    cases hs : slotOf (run apply t more) b.creator with
    | none => rfl
    | some s =>
      have := hno s (slotOf_mem hs).1
      simp [this]
  simp [admits, hb, hcre]

/-- **`suspending_table_admits_nothing`.** Once a suspension has read the
    table, no creation installs: one that was in flight is refused. -/
theorem suspending_table_admits_nothing (t : Table) (b : Build) (h : t.suspending = true) :
    admits t b = false := by
  simp [admits, h]

/-- **`suspension_gains_no_agent`.** From the moment a suspension reads the
    table, in every continuation, every agent in the table was in it then:
    the agents a suspension asks are the agents it retires (#152). -/
theorem suspension_gains_no_agent (t : Table) (more : List Act) (h : t.suspending = true) :
    ∀ s ∈ (run apply t more).slots, s ∈ t.slots := by
  have step : ∀ (u : Table) (a : Act),
      (u.suspending = true ∧ ∀ s ∈ u.slots, s ∈ t.slots) →
      ((apply u a).suspending = true ∧ ∀ s ∈ (apply u a).slots, s ∈ t.slots) := by
    intro u a ⟨hs, hsub⟩
    cases a with
    | reserve name creator => simp only [apply]; split <;> exact ⟨hs, hsub⟩
    | install name =>
      simp only [apply]
      split
      · exact ⟨hs, hsub⟩
      · rename_i b _
        have hno : admits u b = false := suspending_table_admits_nothing u b hs
        simp only [hno]
        exact ⟨hs, hsub⟩
    | abandon name => exact ⟨hs, hsub⟩
    | delete a =>
      simp only [apply]
      split
      · exact ⟨hs, fun s h => hsub s (List.mem_filter.mp h).1⟩
      · exact ⟨hs, hsub⟩
    | close => exact ⟨hs, by intro s h; simp [apply] at h⟩
    | attachRoot => exact ⟨hs, by intro s h; simp [apply] at h⟩
    | suspendSnapshot => exact ⟨rfl, hsub⟩
  exact (invariant_run apply (fun u => u.suspending = true ∧ ∀ s ∈ u.slots, s ∈ t.slots)
    step more t ⟨h, fun s hs => hs⟩).2

end Bruh.Lifecycle.Tree
