/-!
# bruh's own writers of the configuration file

Model of the read-modify-write every in-process writer performs
(`crates/config/src/schema.rs`): `save_selection` (schema.rs:1426-1444),
`save_mcp_enabled` (schema.rs:1446-1467), `update_mcp_server` (schema.rs:1474-1501),
`save_mcp_settings` (schema.rs:1506-1550), `save_computer_provider` (schema.rs:1565-1584),
`remove_computer_provider` (schema.rs:1587-1613).

Each one takes the advisory lock on `<path>.lock` (`config_write_lock`,
config/src/schema.rs:1760-1774), reads the file at that point (`read_config_text`,
config/src/schema.rs:1776-1782), computes the new content, validates it where it does
(`validate_for_write`, config/src/schema.rs:1553-1561) and replaces the file by a
temporary file and `rename` (`write_private`, config/src/schema.rs:2429-2446).

`V` is the file's content, `f` an edit, `ok` what the writer checks before it
writes. An editor or any other program writes without the lock (`external`).
-/

namespace Bruh.Config.Writers

/-- The file and the advisory lock on `<path>.lock`
(`config/src/schema.rs:1760-1774`). -/
structure State (V : Type) where
  /-- The configuration file. -/
  file : V
  /-- Holder of the lock on `<path>.lock` (config/src/schema.rs:1771-1773). -/
  lock : Option Nat
  /-- What the holder read (config/src/schema.rs:1430, 1448, 1480, 1513). -/
  snap : Option V
  /-- Ghost: a program without the lock wrote the file after the holder read it. -/
  overtaken : Bool

variable {V : Type}

/-- A writer's read-modify-write (`config/src/schema.rs:1474-1501` shows the
pattern), and a write by a program that does not take the lock. -/
inductive Step (ok : V → Prop) : State V → State V → Prop where
  /-- `config_write_lock` returns (config/src/schema.rs:1760-1774). -/
  | acquire {s : State V} (i : Nat) (h : s.lock = none) :
      Step ok s { s with lock := some i, snap := none, overtaken := false }
  /-- The holder reads the file at the write point (config/src/schema.rs:1776-1782). -/
  | read {s : State V} {i : Nat} (h : s.lock = some i) (hs : s.snap = none) :
      Step ok s { s with snap := some s.file, overtaken := false }
  /-- The edited content passes the writer's checks and replaces the file
  atomically (config/src/schema.rs:2429-2446); the lock is released on return. -/
  | commit {s : State V} {i : Nat} {r : V} (f : V → V) (h : s.lock = some i)
      (hs : s.snap = some r) (hok : ok (f r)) :
      Step ok s { s with file := f r, lock := none, snap := none }
  /-- The edited content is refused: nothing is written (config/src/schema.rs:1494, 1539,
  1576, 1609: every check precedes `write_private`). -/
  | refuse {s : State V} {i : Nat} {r : V} (f : V → V) (h : s.lock = some i)
      (hs : s.snap = some r) (hbad : ¬ ok (f r)) :
      Step ok s { s with lock := none, snap := none }
  /-- A program that does not take the lock writes the file. -/
  | external {s : State V} (v : V) : Step ok s { s with file := v, overtaken := true }

/-- Proof-side: no writer holds the lock. -/
def Init (s : State V) : Prop := s.lock = none ∧ s.snap = none

/-- Proof-side: states reachable from an `Init` state. -/
inductive Reachable (ok : V → Prop) : State V → Prop where
  | init {s : State V} : Init s → Reachable ok s
  | step {s s' : State V} : Reachable ok s → Step ok s s' → Reachable ok s'

theorem inv {ok : V → Prop} {s : State V} (h : Reachable ok s) :
    (∀ r, s.snap = some r → s.overtaken = false → r = s.file) ∧ (s.lock = none → s.snap = none) := by
  induction h with
  | init hi =>
    refine ⟨?_, fun _ => hi.2⟩
    intro r hr
    rw [hi.2] at hr; cases hr
  | @step s s' _ hs ih =>
    cases hs with
    | acquire i h =>
      refine ⟨?_, ?_⟩
      · intro r hr; cases hr
      · intro hl; cases hl
    | read h hs' =>
      refine ⟨?_, fun hl => ?_⟩
      · intro r hr _
        have hr' : some s.file = some r := hr
        cases hr'; rfl
      · have hl' : s.lock = none := hl
        rw [h] at hl'; cases hl'
    | commit f h hs' hok =>
      refine ⟨?_, fun _ => rfl⟩
      intro r hr; cases hr
    | refuse f h hs' hbad =>
      refine ⟨?_, fun _ => rfl⟩
      intro r hr; cases hr
    | external v =>
      refine ⟨?_, ih.2⟩
      intro r _ ho
      cases ho

/-- **Edits made under the lock compose: no lost update.** When a writer
commits and no lock-less program wrote in between, the file becomes the edit
applied to the file's content at that very moment, whatever other writers did
before: bruh's own concurrent edits (a picker, an MCP toggle, the web settings)
serialize. -/
theorem locked_edit_applies_to_latest {ok : V → Prop} {s s' : State V} (h : Reachable ok s)
    (hs : Step ok s s') (hl : s'.lock = none) (hheld : s.lock ≠ none) (ho : s.overtaken = false) :
    s'.file = s.file ∨ ∃ f : V → V, s'.file = f s.file ∧ ok (f s.file) := by
  have hi := inv h
  cases hs with
  | acquire i h' => cases hl
  | read h' hs' => have : s.lock = none := hl; exact absurd this hheld
  | @commit i r f h' hs' hok =>
    right
    have hr := hi.1 r hs' ho
    subst hr
    exact ⟨f, rfl, hok⟩
  | refuse f h' hs' hbad => exact Or.inl rfl
  | external v => have : s.lock = none := hl; exact absurd this hheld

/-- **A refused edit writes nothing.** -/
theorem refused_edit_is_noop {ok : V → Prop} {s s' : State V} (hs : Step ok s s')
    (hsame : s'.file ≠ s.file) :
    (∃ (f : V → V) (r : V), s.snap = some r ∧ s'.file = f r ∧ ok (f r)) ∨ s'.overtaken = true := by
  cases hs with
  | acquire i h => exact absurd rfl hsame
  | read h hs' => exact absurd rfl hsame
  | @commit i r f h hs' hok => exact Or.inl ⟨f, r, hs', rfl, hok⟩
  | refuse f h hs' hbad => exact absurd rfl hsame
  | external v => exact Or.inr rfl

/-- **Refuted for lock-less programs: an edit can be lost.** A save by an
editor between a writer's read and its rename is overwritten. Trace over `Nat`
with the edit `+1`: file `0`; acquire; read `0`; the editor writes `5`; commit
writes `1`. Inherent to an advisory lock that only bruh takes. -/
theorem external_edit_can_be_lost :
    ∃ s s' : State Nat, Reachable (fun _ => True) s ∧ Step (fun _ => True) s s' ∧
      s.file = 5 ∧ s'.file = 1 := by
  let s0 : State Nat := { file := 0, lock := none, snap := none, overtaken := false }
  have r0 : Reachable (fun _ => True) s0 := Reachable.init ⟨rfl, rfl⟩
  have r1 := Reachable.step r0 (Step.acquire (s := s0) 7 rfl)
  have r2 := Reachable.step r1 (Step.read (i := 7) rfl rfl)
  have r3 := Reachable.step r2 (Step.external 5)
  exact ⟨_, _, r3, Step.commit (i := 7) (r := 0) (fun x => x + 1) rfl rfl trivial, rfl, rfl⟩

end Bruh.Config.Writers
