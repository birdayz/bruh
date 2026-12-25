/-!
# Shared definitions for the configuration-runtime models

Core Lean only; no Mathlib.
-/

namespace Bruh.Config

/-- Proof-side: pointwise update of a function on naturals (core Lean has no
`Function.update`). -/
def upd {β : Type} (f : Nat → β) (k : Nat) (v : β) : Nat → β :=
  fun x => if x = k then v else f x

@[simp] theorem upd_same {β : Type} (f : Nat → β) (k : Nat) (v : β) : upd f k v k = v := by
  simp [upd]

theorem upd_other {β : Type} (f : Nat → β) (k : Nat) (v : β) (x : Nat) (h : x ≠ k) :
    upd f k v x = f x := by
  simp [upd, h]

end Bruh.Config
