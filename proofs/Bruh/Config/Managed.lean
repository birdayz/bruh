import Bruh.Config.Basic

/-!
# Managed component generations and leases

Abstract model of `crates/core/src/managed.rs` (`Managed`, `Lease`, `Publisher`,
`Retired`) together with the retirement job the configuration runtime spawns for
a replaced generation (`crates/config/src/runtime.rs:498-511`).

What is abstracted away:

* A generation's value. `Generation.value` (core/src/managed.rs:11) is only ever handed
  out as `&T` (core/src/managed.rs:41, core/src/managed.rs:67), so a generation is identified here
  by its allocation index. Interior mutability inside `T` is *not* covered:
  "one generation" means one `T`, not one frozen heap. For compaction the
  generation holds settings (core/src/compaction.rs:607-615), not the mutable
  engine each agent owns (core/src/compaction.rs:642-657).
* Atomics are modelled as sequentially consistent. The lease counter is only
  touched by `fetch_add`/`fetch_sub`/`load` (core/src/managed.rs:33, 47, 61); read-modify-
  write operations on one atomic are totally ordered, and `pin` runs under the
  slot's read lock while `replace`/`close` hold its write lock (core/src/managed.rs:29,
  75, 81), which is the only ordering the proofs below rely on.
* `Lease` is not `Clone` and its `Drop` decrements exactly once (core/src/managed.rs:38,
  45-51); a lease is therefore a linear token, modelled by a fresh identifier.
-/

namespace Bruh.Config.Managed

open Bruh.Config (upd upd_same upd_other)

/-- Models `crates/config/src/runtime.rs:18-22` (`Retirement`): whether cleanup
waits for the generation's leases (`Drain`) or runs at once (`Revoke`). -/
inductive Mode where
  | drain
  | revoke
  deriving DecidableEq, Repr

/-! Generations and leases are identified by natural numbers: a generation index
stands for one `Arc<Generation<T>>` (core/src/managed.rs:10-14, 84-90) in allocation
order, a lease index for one `Lease<T>` value (core/src/managed.rs:38). -/

/-- Models the state reachable through one `Managed<T>` handle and its
`Publisher` (core/src/managed.rs:16, 53), plus the retirement bookkeeping of
`config/src/runtime.rs:179, 498-511`. -/
structure State where
  /-- `Factory::retirement()` (config/src/runtime.rs:31); fixed per component. -/
  mode : Mode
  /-- Next unused generation index (model-only allocation counter). -/
  nextGen : Nat
  /-- The slot `RwLock<Option<Arc<Generation<T>>>>` (core/src/managed.rs:16). -/
  current : Option Nat
  /-- `Publisher::close` has run (core/src/managed.rs:80; config/src/runtime.rs:245). -/
  closed : Bool
  /-- `Generation.leases` (core/src/managed.rs:12). -/
  count : Nat → Nat
  /-- A `Retired<T>` exists for the generation: `replace`/`close` took it out
  of the slot (core/src/managed.rs:72-82). -/
  retired : Nat → Bool
  /-- `Factory::retire` has been invoked for the generation (config/src/runtime.rs:509). -/
  cleaned : Nat → Bool
  /-- Outstanding `Lease` values and the generation each one pins
  (core/src/managed.rs:34: `Lease(generation.clone())`). -/
  holder : Nat → Option Nat
  /-- Next unused lease identifier (model-only). -/
  nextLease : Nat

/-- The transitions of the model: the operations of `core/src/managed.rs:28-82`
and the retirement job of `config/src/runtime.rs:498-511`. -/
inductive Event where
  /-- `Managed::pin` succeeding (core/src/managed.rs:28-35). -/
  | pin
  /-- `Drop for Lease` (core/src/managed.rs:45-51). -/
  | release (l : Nat)
  /-- `Publisher::replace` (core/src/managed.rs:72-79), called by the section task at
  `config/src/runtime.rs:211`. -/
  | replace
  /-- `Publisher::close` (core/src/managed.rs:80-82), called at `config/src/runtime.rs:245`. -/
  | close
  /-- The retirement job reaching `factory.retire(old.value())`
  (config/src/runtime.rs:505-510). -/
  | cleanup (g : Nat)

/-- `cleanup g` may run: a `Retired` handle exists, its job has not run yet
(the job owns the handle, config/src/runtime.rs:505), and under `Drain` the counter read
by `Retired::drained` is zero (config/src/runtime.rs:506-508, core/src/managed.rs:61). -/
@[reducible] def CleanupEnabled (s : State) (g : Nat) : Prop :=
  s.retired g = true ∧ s.cleaned g = false ∧ (s.mode = .drain → s.count g = 0)

/-- One transition of the model.

* `pin` needs an open slot (core/src/managed.rs:30-32) and increments the counter of
  the generation found there while holding the read lock (core/src/managed.rs:29-34).
* `release` is `Drop for Lease` (core/src/managed.rs:45-51).
* `replace`/`close` swap the slot under the write lock and return the old
  generation as `Retired` (core/src/managed.rs:72-82). `replace` is only issued by the
  section task before it closes the publisher (config/src/runtime.rs:180-245).
* `cleanup` is `factory.retire` in the retirement job (config/src/runtime.rs:505-510). -/
inductive Step : State → Event → State → Prop where
  | pin {s : State} {g : Nat} (hc : s.current = some g) :
      Step s .pin { s with
        count := upd s.count g (s.count g + 1)
        holder := upd s.holder s.nextLease (some g)
        nextLease := s.nextLease + 1 }
  | release {s : State} {l : Nat} {g : Nat} (hh : s.holder l = some g) :
      Step s (.release l) { s with
        count := upd s.count g (s.count g - 1)
        holder := upd s.holder l none }
  | replace {s : State} {g : Nat} (ho : s.closed = false) (hc : s.current = some g) :
      Step s .replace { s with
        current := some s.nextGen
        nextGen := s.nextGen + 1
        retired := upd s.retired g true }
  | close {s : State} {g : Nat} (ho : s.closed = false) (hc : s.current = some g) :
      Step s .close { s with
        current := none
        closed := true
        retired := upd s.retired g true }
  | cleanup {s : State} {g : Nat} (he : CleanupEnabled s g) :
      Step s (.cleanup g) { s with cleaned := upd s.cleaned g true }

/-- `managed::channel(value)` (core/src/managed.rs:91-94): one current generation, no leases. -/
def init (m : Mode) : State where
  mode := m
  nextGen := 1
  current := some 0
  closed := false
  count := fun _ => 0
  retired := fun _ => false
  cleaned := fun _ => false
  holder := fun _ => none
  nextLease := 0

/-- Proof-side: states reachable from `init m`. -/
inductive Reachable (m : Mode) : State → Prop where
  | init : Reachable m (init m)
  | step {s s' : State} {e : Event} : Reachable m s → Step s e s' → Reachable m s'

/-! ## Counting outstanding leases -/

/-- Proof-side: number of lease identifiers below `n` that pin generation `g`. -/
def held (h : Nat → Option Nat) (g : Nat) : Nat → Nat
  | 0 => 0
  | n + 1 => held h g n + (if h n = some g then 1 else 0)

theorem held_upd_ge (h : Nat → Option Nat) (g : Nat) (k : Nat) (v : Option Nat) :
    ∀ n, n ≤ k → held (upd h k v) g n = held h g n := by
  intro n
  induction n with
  | zero => intro _; rfl
  | succ n ih =>
    intro hk
    have hne : n ≠ k := by omega
    simp [held, upd_other _ _ _ _ hne, ih (by omega)]

theorem held_pos_iff (h : Nat → Option Nat) (g : Nat) :
    ∀ n, 0 < held h g n ↔ ∃ l, l < n ∧ h l = some g := by
  intro n
  induction n with
  | zero => simp [held]
  | succ n ih =>
    constructor
    · intro hpos
      by_cases hn : h n = some g
      · exact ⟨n, by omega, hn⟩
      · simp [held, hn] at hpos
        obtain ⟨l, hl, hh⟩ := ih.mp hpos
        exact ⟨l, by omega, hh⟩
    · rintro ⟨l, hl, hh⟩
      by_cases hln : l = n
      · subst hln; simp [held, hh]
      · have : 0 < held h g n := ih.mpr ⟨l, by omega, hh⟩
        simp [held]; omega

/-- Releasing lease `k` (which pins `g0`) removes exactly one unit from `g0`'s
count and nothing from any other generation's. -/
theorem held_upd_release (h : Nat → Option Nat) (g g0 : Nat) (k : Nat) (hk : h k = some g0) :
    ∀ n, k < n → held (upd h k none) g n + (if g = g0 then 1 else 0) = held h g n := by
  intro n
  induction n with
  | zero => intro hlt; omega
  | succ n ih =>
    intro hlt
    by_cases hkn : k = n
    · subst hkn
      have h1 : held (upd h k none) g k = held h g k := held_upd_ge h g k none k (Nat.le_refl k)
      by_cases hg : g = g0
      · subst hg; simp [held, h1, hk]
      · have hne : ¬ (g0 = g) := fun e => hg e.symm
        simp [held, h1, hk, hg, hne]
    · have hne : n ≠ k := fun e => hkn e.symm
      have := ih (by omega)
      simp [held, upd_other _ _ _ _ hne]
      omega

/-! ## The invariant -/

/-- Proof-side: everything the proofs below need about a reachable state. -/
structure Inv (m : Mode) (s : State) : Prop where
  mode_eq : s.mode = m
  /-- The atomic counter equals the number of `Lease` values alive. -/
  count_exact : ∀ g, s.count g = held s.holder g s.nextLease
  fresh : ∀ l, s.nextLease ≤ l → s.holder l = none
  current_live : ∀ g, s.current = some g → g < s.nextGen ∧ s.retired g = false
  retired_lt : ∀ g, s.retired g = true → g < s.nextGen
  cleaned_retired : ∀ g, s.cleaned g = true → s.retired g = true
  drain_clean : m = .drain → ∀ g, s.cleaned g = true → s.count g = 0
  holder_lt : ∀ l g, s.holder l = some g → g < s.nextGen
  closed_none : s.closed = true → s.current = none
  /-- Every allocated generation is the current one or has a `Retired` handle. -/
  accounted : ∀ g, g < s.nextGen → s.current = some g ∨ s.retired g = true

theorem inv_init (m : Mode) : Inv m (init m) := by
  refine ⟨rfl, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩ <;> simp [init, held]

theorem holder_lt_nextLease {m : Mode} {s : State} (hi : Inv m s) {l : Nat} {g : Nat}
    (hl : s.holder l = some g) : l < s.nextLease := by
  apply Classical.byContradiction
  intro hge
  have := hi.fresh l (by omega)
  simp [hl] at this

theorem inv_step {m : Mode} {s s' : State} {e : Event} (hi : Inv m s) (hs : Step s e s') :
    Inv m s' := by
  cases hs with
  | @pin g hc =>
    have ⟨hglt, hgret⟩ := hi.current_live g hc
    refine ⟨hi.mode_eq, ?_, ?_, hi.current_live, hi.retired_lt, hi.cleaned_retired, ?_, ?_,
      hi.closed_none, hi.accounted⟩
    · intro g'
      show upd s.count g (s.count g + 1) g'
        = held (upd s.holder s.nextLease (some g)) g' (s.nextLease + 1)
      simp only [held, upd_same]
      rw [held_upd_ge s.holder g' s.nextLease (some g) s.nextLease (Nat.le_refl _)]
      by_cases hgg : g' = g
      · subst hgg; simp [hi.count_exact g']
      · have hne : ¬ (g = g') := fun e => hgg e.symm
        simp [upd_other _ _ _ _ hgg, hi.count_exact g', hne]
    · intro l hl
      have hl' : s.nextLease + 1 ≤ l := hl
      show upd s.holder s.nextLease (some g) l = none
      rw [upd_other _ _ _ _ (by omega)]
      exact hi.fresh l (by omega)
    · intro hm g' hcl
      have hcl' : s.cleaned g' = true := hcl
      have hret := hi.cleaned_retired g' hcl'
      have hne : g' ≠ g := by
        intro e; subst e; simp [hgret] at hret
      show upd s.count g (s.count g + 1) g' = 0
      rw [upd_other _ _ _ _ hne]
      exact hi.drain_clean hm g' hcl'
    · intro l g' hh
      have hh' : upd s.holder s.nextLease (some g) l = some g' := hh
      show g' < s.nextGen
      by_cases hl : l = s.nextLease
      · subst hl
        rw [upd_same] at hh'
        cases hh'; exact hglt
      · rw [upd_other _ _ _ _ hl] at hh'
        exact hi.holder_lt l g' hh'
  | @release l g0 hh =>
    have hlt : l < s.nextLease := holder_lt_nextLease hi hh
    refine ⟨hi.mode_eq, ?_, ?_, hi.current_live, hi.retired_lt, hi.cleaned_retired, ?_, ?_,
      hi.closed_none, hi.accounted⟩
    · intro g
      show upd s.count g0 (s.count g0 - 1) g = held (upd s.holder l none) g s.nextLease
      have hrel := held_upd_release s.holder g g0 l hh s.nextLease hlt
      have hce := hi.count_exact g
      by_cases hg : g = g0
      · subst hg
        rw [upd_same]
        simp at hrel
        omega
      · rw [upd_other _ _ _ _ hg]
        simp [hg] at hrel
        omega
    · intro l' hl'
      have hl'' : s.nextLease ≤ l' := hl'
      show upd s.holder l none l' = none
      by_cases hll : l' = l
      · subst hll; simp
      · rw [upd_other _ _ _ _ hll]; exact hi.fresh l' hl''
    · intro hm g hcl
      have hcl' : s.cleaned g = true := hcl
      have := hi.drain_clean hm g hcl'
      show upd s.count g0 (s.count g0 - 1) g = 0
      by_cases hg : g = g0
      · subst hg; rw [upd_same]; omega
      · rw [upd_other _ _ _ _ hg]; exact this
    · intro l' g hh'
      have hh'' : upd s.holder l none l' = some g := hh'
      show g < s.nextGen
      by_cases hll : l' = l
      · subst hll; simp at hh''
      · rw [upd_other _ _ _ _ hll] at hh''; exact hi.holder_lt l' g hh''
  | @replace g ho hc =>
    have ⟨hglt, hgret⟩ := hi.current_live g hc
    refine ⟨hi.mode_eq, hi.count_exact, hi.fresh, ?_, ?_, ?_, hi.drain_clean, ?_, ?_, ?_⟩
    · intro g' hg'
      have hg'' : some s.nextGen = some g' := hg'
      cases hg''
      refine ⟨Nat.lt_succ_self _, ?_⟩
      show upd s.retired g true s.nextGen = false
      rw [upd_other _ _ _ _ (by omega)]
      cases hr : s.retired s.nextGen with
      | false => rfl
      | true => have := hi.retired_lt s.nextGen hr; omega
    · intro g' hr
      have hr' : upd s.retired g true g' = true := hr
      show g' < s.nextGen + 1
      by_cases hgg : g' = g
      · subst hgg; omega
      · rw [upd_other _ _ _ _ hgg] at hr'
        have := hi.retired_lt g' hr'; omega
    · intro g' hcl'
      have hcl'' : s.cleaned g' = true := hcl'
      have := hi.cleaned_retired g' hcl''
      show upd s.retired g true g' = true
      by_cases hgg : g' = g
      · subst hgg; simp
      · rw [upd_other _ _ _ _ hgg]; exact this
    · intro l g' hh
      have := hi.holder_lt l g' hh
      show g' < s.nextGen + 1
      omega
    · intro h
      have h' : s.closed = true := h
      simp [ho] at h'
    · intro g' hg'
      have hg'' : g' < s.nextGen + 1 := hg'
      show some s.nextGen = some g' ∨ upd s.retired g true g' = true
      by_cases hgn : g' = s.nextGen
      · left; rw [hgn]
      · right
        by_cases hgg : g' = g
        · subst hgg; simp
        · rw [upd_other _ _ _ _ hgg]
          rcases hi.accounted g' (by omega) with h | h
          · rw [hc] at h; cases h; exact absurd rfl hgg
          · exact h
  | @close g ho hc =>
    have ⟨hglt, hgret⟩ := hi.current_live g hc
    refine ⟨hi.mode_eq, hi.count_exact, hi.fresh, ?_, ?_, ?_, hi.drain_clean, hi.holder_lt,
      ?_, ?_⟩
    · intro g' hg'
      have hg'' : (none : Option Nat) = some g' := hg'
      cases hg''
    · intro g' hr
      have hr' : upd s.retired g true g' = true := hr
      show g' < s.nextGen
      by_cases hgg : g' = g
      · subst hgg; exact hglt
      · rw [upd_other _ _ _ _ hgg] at hr'; exact hi.retired_lt g' hr'
    · intro g' hcl'
      have hcl'' : s.cleaned g' = true := hcl'
      have := hi.cleaned_retired g' hcl''
      show upd s.retired g true g' = true
      by_cases hgg : g' = g
      · subst hgg; simp
      · rw [upd_other _ _ _ _ hgg]; exact this
    · intro _; rfl
    · intro g' hg'
      have hg'' : g' < s.nextGen := hg'
      right
      show upd s.retired g true g' = true
      by_cases hgg : g' = g
      · subst hgg; simp
      · rw [upd_other _ _ _ _ hgg]
        rcases hi.accounted g' hg'' with h | h
        · rw [hc] at h; cases h; exact absurd rfl hgg
        · exact h
  | @cleanup g he =>
    refine ⟨hi.mode_eq, hi.count_exact, hi.fresh, hi.current_live, hi.retired_lt, ?_, ?_,
      hi.holder_lt, hi.closed_none, hi.accounted⟩
    · intro g' hcl
      have hcl' : upd s.cleaned g true g' = true := hcl
      show s.retired g' = true
      by_cases hgg : g' = g
      · subst hgg; exact he.1
      · rw [upd_other _ _ _ _ hgg] at hcl'; exact hi.cleaned_retired g' hcl'
    · intro hm g' hcl
      have hcl' : upd s.cleaned g true g' = true := hcl
      show s.count g' = 0
      by_cases hgg : g' = g
      · subst hgg; exact he.2.2 (hi.mode_eq.trans hm)
      · rw [upd_other _ _ _ _ hgg] at hcl'; exact hi.drain_clean hm g' hcl'

theorem inv_of_reachable {m : Mode} {s : State} (h : Reachable m s) : Inv m s := by
  induction h with
  | init => exact inv_init m
  | step _ hs ih => exact inv_step ih hs

/-! ## Safety theorems -/

/-- **The lease counter is exact.** `Generation.leases` is zero exactly when no
`Lease` value pins the generation. -/
theorem lease_count_exact {m : Mode} {s : State} (h : Reachable m s) (g : Nat) :
    s.count g = 0 ↔ ∀ l, s.holder l ≠ some g := by
  have hi := inv_of_reachable h
  rw [hi.count_exact g]
  constructor
  · intro hz l hl
    have hlt : l < s.nextLease := holder_lt_nextLease hi hl
    have := (held_pos_iff s.holder g s.nextLease).mpr ⟨l, hlt, hl⟩
    omega
  · intro hall
    apply Classical.byContradiction
    intro hne
    have hpos : 0 < held s.holder g s.nextLease := by omega
    obtain ⟨l, _, hl⟩ := (held_pos_iff s.holder g s.nextLease).mp hpos
    exact hall l hl

/-- **`pin` hands out the generation current at that instant**, under a fresh
lease (core/src/managed.rs:28-35). -/
theorem pin_gets_current {s s' : State} (hs : Step s .pin s') :
    ∃ g, s.current = some g ∧ s'.holder s.nextLease = some g := by
  cases hs with
  | @pin g hc => exact ⟨g, hc, upd_same _ _ _⟩

/-- **A lease pins one generation for its whole life.** In a reachable state, no
transition other than dropping that very lease changes which generation it
refers to. This is the per-component half of "an operation runs under exactly
one generation". -/
theorem lease_generation_stable {m : Mode} {s s' : State} {e : Event} (hr : Reachable m s)
    (hs : Step s e s') {l : Nat} {g : Nat} (hl : s.holder l = some g) :
    s'.holder l = some g ∨ (e = .release l ∧ s'.holder l = none) := by
  have hi := inv_of_reachable hr
  cases hs with
  | @pin g' hc =>
    left
    have hlt := holder_lt_nextLease hi hl
    show upd s.holder s.nextLease (some g') l = some g
    rw [upd_other _ _ _ _ (by omega)]; exact hl
  | @release l' g0 hh =>
    by_cases hll : l = l'
    · subst hll; right; exact ⟨rfl, upd_same _ _ _⟩
    · left
      show upd s.holder l' none l = some g
      rw [upd_other _ _ _ _ hll]; exact hl
  | replace ho hc => left; exact hl
  | close ho hc => left; exact hl
  | cleanup he => left; exact hl

/-- A retired generation stays retired. -/
theorem retired_mono {s s' : State} {e : Event} (hs : Step s e s') {g : Nat}
    (hr : s.retired g = true) : s'.retired g = true := by
  cases hs with
  | pin hc => exact hr
  | release hh => exact hr
  | @replace g' ho hc =>
    show upd s.retired g' true g = true
    by_cases hgg : g = g'
    · subst hgg; simp
    · rw [upd_other _ _ _ _ hgg]; exact hr
  | @close g' ho hc =>
    show upd s.retired g' true g = true
    by_cases hgg : g = g'
    · subst hgg; simp
    · rw [upd_other _ _ _ _ hgg]; exact hr
  | cleanup he => exact hr

/-- A cleaned-up generation stays cleaned up. -/
theorem cleaned_mono {s s' : State} {e : Event} (hs : Step s e s') {g : Nat}
    (hc : s.cleaned g = true) : s'.cleaned g = true := by
  cases hs with
  | pin _ => exact hc
  | release _ => exact hc
  | replace _ _ => exact hc
  | close _ _ => exact hc
  | @cleanup g' he =>
    show upd s.cleaned g' true g = true
    by_cases hgg : g = g'
    · subst hgg; simp
    · rw [upd_other _ _ _ _ hgg]; exact hc

/-- **No new lease on a retired generation.** Once `replace`/`close` has taken a
generation out of the slot, `pin` can no longer reach it, so its counter never
grows again (it is the write lock of core/src/managed.rs:75/81 against the read lock of
core/src/managed.rs:29 that makes this hold in the code). -/
theorem retired_count_nonincreasing {m : Mode} {s s' : State} {e : Event} (hr : Reachable m s)
    (hs : Step s e s') {g : Nat} (hret : s.retired g = true) : s'.count g ≤ s.count g := by
  have hi := inv_of_reachable hr
  cases hs with
  | @pin g' hc =>
    have hne : g ≠ g' := by
      intro e; subst e
      have := (hi.current_live g hc).2
      simp [hret] at this
    show upd s.count g' (s.count g' + 1) g ≤ s.count g
    rw [upd_other _ _ _ _ hne]; exact Nat.le_refl _
  | @release l g0 hh =>
    show upd s.count g0 (s.count g0 - 1) g ≤ s.count g
    by_cases hg : g = g0
    · subst hg; rw [upd_same]; omega
    · rw [upd_other _ _ _ _ hg]; exact Nat.le_refl _
  | replace _ _ => exact Nat.le_refl _
  | close _ _ => exact Nat.le_refl _
  | cleanup _ => exact Nat.le_refl _

/-- No transition creates a lease on a retired generation. -/
theorem no_new_lease_on_retired {m : Mode} {s s' : State} {e : Event} (hr : Reachable m s)
    (hs : Step s e s') {g : Nat} (hret : s.retired g = true) {l : Nat}
    (hl : s.holder l ≠ some g) : s'.holder l ≠ some g := by
  have hi := inv_of_reachable hr
  cases hs with
  | @pin g' hc =>
    have hne : g' ≠ g := by
      intro e; subst e
      have := (hi.current_live g' hc).2
      simp [hret] at this
    show upd s.holder s.nextLease (some g') l ≠ some g
    by_cases hll : l = s.nextLease
    · subst hll; rw [upd_same]; intro h; cases h; exact hne rfl
    · rw [upd_other _ _ _ _ hll]; exact hl
  | @release l' g0 hh =>
    show upd s.holder l' none l ≠ some g
    by_cases hll : l = l'
    · subst hll; rw [upd_same]; intro h; cases h
    · rw [upd_other _ _ _ _ hll]; exact hl
  | replace _ _ => exact hl
  | close _ _ => exact hl
  | cleanup _ => exact hl

/-- **Drain: no use after cleanup.** Under `Retirement::Drain`, a generation
whose cleanup hook has run is pinned by no lease, in any reachable state: the
hook runs only at a zero counter, the counter is exact, and a retired
generation gains no leases. -/
theorem drain_no_use_after_cleanup {s : State} (h : Reachable .drain s) {l : Nat} {g : Nat}
    (hl : s.holder l = some g) : s.cleaned g = false := by
  have hi := inv_of_reachable h
  cases hc : s.cleaned g with
  | false => rfl
  | true =>
    have hz := hi.drain_clean rfl g hc
    exact absurd hl ((lease_count_exact h g).mp hz l)

/-- **Revoke: use after cleanup is reachable.** Under `Retirement::Revoke` the
cleanup hook may run while a lease is outstanding (config/src/runtime.rs:506 skips the
drain). Trace: `pin`, `replace`, `cleanup 0`. The component itself must fence
its own use; the runtime gives no protection. -/
theorem revoke_use_after_cleanup_reachable :
    ∃ s l g, Reachable .revoke s ∧ s.holder l = some g ∧ s.cleaned g = true := by
  have r0 : Reachable .revoke (init .revoke) := Reachable.init
  have r1 := Reachable.step r0 (Step.pin (s := init .revoke) (g := 0) rfl)
  have r2 := Reachable.step r1 (Step.replace (g := 0) rfl rfl)
  have r3 := Reachable.step r2
    (Step.cleanup (g := 0) ⟨by simp [upd], rfl, fun h => by cases h⟩)
  exact ⟨_, 0, 0, r3, by simp [init, upd], by simp [upd]⟩

/-- **A closed component hands out nothing.** After `Publisher::close`
(config/src/runtime.rs:245) `pin` is not enabled: `Managed::pin` returns
"component is closed" (core/src/managed.rs:32). -/
theorem closed_no_pin {m : Mode} {s s' : State} (hr : Reachable m s) (hc : s.closed = true) :
    ¬ Step s .pin s' := by
  intro hs
  have hi := inv_of_reachable hr
  cases hs with
  | @pin g hcur =>
    have := hi.closed_none hc
    rw [this] at hcur; cases hcur

/-- **Every generation is accounted for.** A generation that was ever allocated
is the current one or has a `Retired` handle whose job will clean it up; none is
dropped on the floor. -/
theorem generation_accounted {m : Mode} {s : State} (h : Reachable m s) (g : Nat)
    (hg : g < s.nextGen) : s.current = some g ∨ s.retired g = true :=
  (inv_of_reachable h).accounted g hg

/-- **Cleanup runs at most once per generation**: it is disabled once it ran. -/
theorem cleanup_at_most_once {s s' : State} {g : Nat} (hc : s.cleaned g = true) :
    ¬ Step s (.cleanup g) s' := by
  intro hs
  cases hs with
  | cleanup he => have := he.2.1; simp [hc] at this

/-! ## Liveness: a retired generation is eventually cleaned up

An execution is an infinite sequence of states, each a transition (or a
stutter) from the previous one. Two fairness assumptions are explicit:

* `LeasesReleased`: every lease is eventually dropped, i.e. every operation that
  pinned a generation ends. This is an obligation on the *users* of a handle.
* `CleanupFair`: weak fairness of the retirement job (config/src/runtime.rs:505-510): if
  `factory.retire` stays enabled it eventually runs. For `Drain` this needs
  `Retired::drained` (core/src/managed.rs:56-66) to return once the counter is zero, which
  `Bruh.Config.Drained.no_lost_wakeup` establishes, and the section task to keep
  polling its `JoinSet` (config/src/runtime.rs:183, 246).
-/

/-- Proof-side: an infinite execution of the model, with stuttering. -/
structure Exec (m : Mode) where
  σ : Nat → State
  start : Reachable m (σ 0)
  next : ∀ n, σ (n + 1) = σ n ∨ ∃ e, Step (σ n) e (σ (n + 1))

namespace Exec

variable {m : Mode} (x : Exec m)

theorem reachable : ∀ n, Reachable m (x.σ n) := by
  intro n
  induction n with
  | zero => exact x.start
  | succ n ih =>
    rcases x.next n with h | ⟨e, h⟩
    · rw [h]; exact ih
    · exact Reachable.step ih h

theorem retired_le {g : Nat} : ∀ {n k : Nat}, n ≤ k → (x.σ n).retired g = true →
    (x.σ k).retired g = true := by
  intro n k hnk
  induction hnk with
  | refl => exact id
  | @step k _ ih =>
    intro h
    rcases x.next k with he | ⟨e, he⟩
    · rw [he]; exact ih h
    · exact retired_mono he (ih h)

theorem cleaned_le {g : Nat} : ∀ {n k : Nat}, n ≤ k → (x.σ n).cleaned g = true →
    (x.σ k).cleaned g = true := by
  intro n k hnk
  induction hnk with
  | refl => exact id
  | @step k _ ih =>
    intro h
    rcases x.next k with he | ⟨e, he⟩
    · rw [he]; exact ih h
    · exact cleaned_mono he (ih h)

/-- Once a lease no longer pins a retired generation, it never does again. -/
theorem not_held_le {g : Nat} {l : Nat} : ∀ {n k : Nat}, n ≤ k →
    (x.σ n).retired g = true → (x.σ n).holder l ≠ some g → (x.σ k).holder l ≠ some g := by
  intro n k hnk
  induction hnk with
  | refl => intro _ h; exact h
  | @step k hk ih =>
    intro hret h
    rcases x.next k with he | ⟨e, he⟩
    · rw [he]; exact ih hret h
    · exact no_new_lease_on_retired (x.reachable k) he (x.retired_le hk hret) (ih hret h)

/-- Proof-side: the fairness assumption on the users of a handle. Every lease
is eventually dropped. -/
def LeasesReleased : Prop :=
  ∀ n l g, (x.σ n).holder l = some g → ∃ k, n ≤ k ∧ (x.σ k).holder l ≠ some g

/-- Weak fairness of the retirement job (`config/src/runtime.rs:505-510`): if
`factory.retire` stays enabled, it eventually runs. -/
def CleanupFair : Prop :=
  ∀ n g, (∀ k, n ≤ k → CleanupEnabled (x.σ k) g) → ∃ k, n ≤ k ∧ (x.σ k).cleaned g = true

/-- Under `LeasesReleased`, the first `N` lease identifiers all stop pinning a
retired generation by some common time. -/
theorem leases_below_released (hrel : x.LeasesReleased) {n : Nat} {g : Nat}
    (hret : (x.σ n).retired g = true) :
    ∀ N, ∃ K, n ≤ K ∧ ∀ l, l < N → ∀ k, K ≤ k → (x.σ k).holder l ≠ some g := by
  intro N
  induction N with
  | zero => exact ⟨n, Nat.le_refl _, fun l hl => by omega⟩
  | succ N ih =>
    obtain ⟨K, hK, hall⟩ := ih
    have hN : ∃ K', n ≤ K' ∧ ∀ k, K' ≤ k → (x.σ k).holder N ≠ some g := by
      by_cases hh : (x.σ n).holder N = some g
      · obtain ⟨k0, hk0, hne⟩ := hrel n N g hh
        exact ⟨k0, hk0, fun k hk => x.not_held_le hk (x.retired_le hk0 hret) hne⟩
      · exact ⟨n, Nat.le_refl _, fun k hk => x.not_held_le hk hret hh⟩
    obtain ⟨K', hK', hN'⟩ := hN
    refine ⟨max K K', by omega, ?_⟩
    intro l hl k hk
    by_cases hlN : l = N
    · subst hlN; exact hN' k (by omega)
    · exact hall l (by omega) k (by omega)

/-- Under `LeasesReleased`, a retired generation's counter reaches zero and
stays there. -/
theorem retired_eventually_unleased (hrel : x.LeasesReleased) {n : Nat} {g : Nat}
    (hret : (x.σ n).retired g = true) :
    ∃ K, n ≤ K ∧ ∀ k, K ≤ k → (x.σ k).count g = 0 := by
  obtain ⟨K, hK, hall⟩ := x.leases_below_released hrel hret (x.σ n).nextLease
  refine ⟨K, hK, ?_⟩
  intro k hk
  apply (lease_count_exact (x.reachable k) g).mpr
  intro l
  by_cases hln : l < (x.σ n).nextLease
  · exact hall l hln k hk
  · have hnone : (x.σ n).holder l = none :=
      (inv_of_reachable (x.reachable n)).fresh l (by omega)
    have hne : (x.σ n).holder l ≠ some g := by rw [hnone]; intro h; cases h
    exact x.not_held_le (by omega) hret hne

/-- **A retired generation is eventually cleaned up** (no leaked generation),
given that every lease is eventually dropped and the retirement job is weakly
fair. Holds for both retirement modes. -/
theorem retired_eventually_cleaned (hrel : x.LeasesReleased) (hfair : x.CleanupFair)
    {n : Nat} {g : Nat} (hret : (x.σ n).retired g = true) :
    ∃ k, n ≤ k ∧ (x.σ k).cleaned g = true := by
  obtain ⟨K, hK, hzero⟩ := x.retired_eventually_unleased hrel hret
  by_cases hex : ∃ k, K ≤ k ∧ (x.σ k).cleaned g = true
  · obtain ⟨k, hk, hc⟩ := hex
    exact ⟨k, by omega, hc⟩
  · have hen : ∀ k, K ≤ k → CleanupEnabled (x.σ k) g := by
      intro k hk
      refine ⟨x.retired_le (by omega) hret, ?_, fun _ => hzero k hk⟩
      cases hc : (x.σ k).cleaned g with
      | false => rfl
      | true => exact absurd ⟨k, hk, hc⟩ hex
    obtain ⟨k, hk, hc⟩ := hfair K g hen
    exact ⟨k, by omega, hc⟩

/-- **After `close`, every generation is eventually cleaned up**: nothing the
component ever built outlives shutdown, under the same two assumptions. -/
theorem closed_all_eventually_cleaned (hrel : x.LeasesReleased) (hfair : x.CleanupFair)
    {n : Nat} (hclosed : (x.σ n).closed = true) {g : Nat} (hg : g < (x.σ n).nextGen) :
    ∃ k, n ≤ k ∧ (x.σ k).cleaned g = true := by
  have hi := inv_of_reachable (x.reachable n)
  have hnone := hi.closed_none hclosed
  rcases hi.accounted g hg with h | h
  · rw [hnone] at h; cases h
  · exact x.retired_eventually_cleaned hrel hfair h

end Exec

end Bruh.Config.Managed
