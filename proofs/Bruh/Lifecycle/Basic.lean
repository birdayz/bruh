/-
  Bruh.Lifecycle.Basic — the small kit every lifecycle model uses.

  Models are *total* step functions `apply : σ → α → σ`: an action whose guard
  fails is a no-op, exactly as the code's operations on a missing or already
  settled entry return `false`/an error without changing anything. A reachable
  state is `run init acts` for some finite list of actions, in any order: the
  adversary is every interleaving of every thread, task and model request.

  No Mathlib, no axioms beyond Lean's core (`propext`, `Quot.sound`,
  `Classical.choice` where `simp`/`omega` use them).
-/
namespace Bruh.Lifecycle

/-- Proof-side kit: run a list of actions from a state. -/
def run {σ α : Type} (apply : σ → α → σ) : σ → List α → σ
  | s, [] => s
  | s, a :: as => run apply (apply s a) as

@[simp] theorem run_nil {σ α : Type} (apply : σ → α → σ) (s : σ) : run apply s [] = s := rfl

@[simp] theorem run_cons {σ α : Type} (apply : σ → α → σ) (s : σ) (a : α) (as : List α) :
    run apply s (a :: as) = run apply (apply s a) as := rfl

theorem run_append {σ α : Type} (apply : σ → α → σ) (s : σ) (xs ys : List α) :
    run apply s (xs ++ ys) = run apply (run apply s xs) ys := by
  induction xs generalizing s with
  | nil => rfl
  | cons x xs ih => simp [ih]

/-- An inductive invariant holds in every reachable state. -/
theorem invariant_run {σ α : Type} (apply : σ → α → σ) (P : σ → Prop)
    (step : ∀ s a, P s → P (apply s a)) :
    ∀ (acts : List α) (s : σ), P s → P (run apply s acts) := by
  intro acts
  induction acts with
  | nil => intro s h; exact h
  | cons a as ih => intro s h; exact ih _ (step s a h)

/-- An invariant of the actions actually taken (a restricted adversary). -/
theorem invariant_run_of {σ α : Type} (apply : σ → α → σ) (P : σ → Prop) (ok : α → Prop)
    (step : ∀ s a, ok a → P s → P (apply s a)) :
    ∀ (acts : List α) (s : σ), (∀ a ∈ acts, ok a) → P s → P (run apply s acts) := by
  intro acts
  induction acts with
  | nil => intro s _ h; exact h
  | cons a as ih =>
    intro s hok h
    exact ih _ (fun b hb => hok b (List.mem_cons_of_mem _ hb))
      (step s a (hok a List.mem_cons_self) h)

/-! ### Lists updated in place -/

/-- Proof-side kit: update the element at index `i`, if there is one. -/
def modAt {α : Type} : List α → Nat → (α → α) → List α
  | [], _, _ => []
  | x :: xs, 0, f => f x :: xs
  | x :: xs, n + 1, f => x :: modAt xs n f

@[simp] theorem length_modAt {α : Type} (l : List α) (i : Nat) (f : α → α) :
    (modAt l i f).length = l.length := by
  induction l generalizing i with
  | nil => rfl
  | cons x xs ih => cases i <;> simp [modAt, ih]

theorem mem_of_getElem? {α : Type} {l : List α} {i : Nat} {u : α} (h : l[i]? = some u) : u ∈ l :=
  List.mem_of_getElem? h

theorem mem_modAt {α : Type} {l : List α} {i : Nat} {f : α → α} {t : α}
    (h : t ∈ modAt l i f) : t ∈ l ∨ ∃ u, u ∈ l ∧ t = f u := by
  induction l generalizing i with
  | nil => simp [modAt] at h
  | cons x xs ih =>
    cases i with
    | zero =>
      simp only [modAt, List.mem_cons] at h
      rcases h with h | h
      · exact Or.inr ⟨x, List.mem_cons_self, h⟩
      · exact Or.inl (List.mem_cons_of_mem _ h)
    | succ n =>
      simp only [modAt, List.mem_cons] at h
      rcases h with h | h
      · exact Or.inl (h ▸ List.mem_cons_self)
      · rcases ih h with h | ⟨u, hu, e⟩
        · exact Or.inl (List.mem_cons_of_mem _ h)
        · exact Or.inr ⟨u, List.mem_cons_of_mem _ hu, e⟩

/-- A property every element has, and the update preserves, still holds. -/
theorem forall_modAt {α : Type} {P : α → Prop} {l : List α} {i : Nat} {f : α → α}
    (hf : ∀ t, P t → P (f t)) (hl : ∀ t ∈ l, P t) : ∀ t ∈ modAt l i f, P t := by
  intro t ht
  rcases mem_modAt ht with h | ⟨u, hu, e⟩
  · exact hl t h
  · exact e ▸ hf u (hl u hu)

/-- Changing the property along with the element: `Q` after, `P` before. -/
theorem forall_modAt' {α : Type} {P Q : α → Prop} {l : List α} {i : Nat} {f : α → α}
    (hpq : ∀ t, P t → Q t) (hf : ∀ t, P t → Q (f t)) (hl : ∀ t ∈ l, P t) :
    ∀ t ∈ modAt l i f, Q t := by
  intro t ht
  rcases mem_modAt ht with h | ⟨u, hu, e⟩
  · exact hpq t (hl t h)
  · exact e ▸ hf u (hl u hu)

theorem getElem?_modAt_ne {α : Type} (l : List α) (i j : Nat) (f : α → α) (h : i ≠ j) :
    (modAt l i f)[j]? = l[j]? := by
  induction l generalizing i j with
  | nil => rfl
  | cons x xs ih =>
    cases i with
    | zero =>
      cases j with
      | zero => exact absurd rfl h
      | succ m => simp [modAt]
    | succ n =>
      cases j with
      | zero => simp [modAt]
      | succ m =>
        simp only [modAt, List.getElem?_cons_succ]
        exact ih n m (fun e => h (by omega))

theorem getElem?_modAt_eq {α : Type} (l : List α) (i : Nat) (f : α → α) :
    (modAt l i f)[i]? = (l[i]?).map f := by
  induction l generalizing i with
  | nil => rfl
  | cons x xs ih =>
    cases i with
    | zero => simp [modAt]
    | succ n => simp only [modAt, List.getElem?_cons_succ]; exact ih n

/-- Updating one element changes a count by at most one. -/
theorem countP_modAt_le {α : Type} (p : α → Bool) (l : List α) (i : Nat) (f : α → α) :
    (modAt l i f).countP p ≤ l.countP p + 1 := by
  induction l generalizing i with
  | nil => simp [modAt]
  | cons x xs ih =>
    cases i with
    | zero =>
      simp only [modAt, List.countP_cons]
      split <;> split <;> omega
    | succ n =>
      simp only [modAt, List.countP_cons]
      have := ih n
      split <;> omega

/-- An update that does not make `p` true of the element it changes does not
    raise the count. -/
theorem countP_modAt_mono {α : Type} (p : α → Bool) (l : List α) (i : Nat) (f : α → α)
    (hf : ∀ u, l[i]? = some u → p (f u) = true → p u = true) :
    (modAt l i f).countP p ≤ l.countP p := by
  induction l generalizing i with
  | nil => simp [modAt]
  | cons x xs ih =>
    cases i with
    | zero =>
      simp only [modAt, List.countP_cons]
      have := hf x (by simp)
      split <;> split <;> simp_all
    | succ n =>
      simp only [modAt, List.countP_cons]
      have := ih n (fun u hu => hf u (by simpa using hu))
      split <;> omega

/-! ### Sums of a per-element measure -/

/-- Proof-side kit: the sum of `g` over a list. -/
def sumOf {α : Type} (g : α → Nat) : List α → Nat
  | [] => 0
  | x :: xs => g x + sumOf g xs

@[simp] theorem sumOf_nil {α : Type} (g : α → Nat) : sumOf g [] = 0 := rfl
@[simp] theorem sumOf_cons {α : Type} (g : α → Nat) (x : α) (xs : List α) :
    sumOf g (x :: xs) = g x + sumOf g xs := rfl

theorem sumOf_append {α : Type} (g : α → Nat) (xs ys : List α) :
    sumOf g (xs ++ ys) = sumOf g xs + sumOf g ys := by
  induction xs with
  | nil => simp
  | cons x xs ih => simp [ih]; omega

theorem sumOf_map_le {α : Type} (g : α → Nat) (l : List α) (f : α → α)
    (h : ∀ u, g (f u) ≤ g u) : sumOf g (l.map f) ≤ sumOf g l := by
  induction l with
  | nil => simp
  | cons x xs ih => simp only [List.map_cons, sumOf_cons]; have := h x; omega

theorem sumOf_modAt_le {α : Type} (g : α → Nat) (l : List α) (i : Nat) (f : α → α)
    (h : ∀ u, l[i]? = some u → g (f u) ≤ g u) : sumOf g (modAt l i f) ≤ sumOf g l := by
  induction l generalizing i with
  | nil => simp [modAt]
  | cons x xs ih =>
    cases i with
    | zero => simp only [modAt, sumOf_cons]; have := h x (by simp); omega
    | succ n =>
      simp only [modAt, sumOf_cons]
      have := ih n (fun u hu => h u (by simpa using hu))
      omega

theorem sumOf_modAt_lt {α : Type} (g : α → Nat) (l : List α) (i : Nat) (f : α → α) (u : α)
    (hu : l[i]? = some u) (h : g (f u) < g u) : sumOf g (modAt l i f) < sumOf g l := by
  induction l generalizing i with
  | nil => simp at hu
  | cons x xs ih =>
    cases i with
    | zero =>
      simp at hu
      subst hu
      simp only [modAt, sumOf_cons]; omega
    | succ n =>
      simp only [modAt, sumOf_cons]
      have := ih n (by simpa using hu)
      omega

theorem sumOf_eq_zero {α : Type} (g : α → Nat) (l : List α) (h : sumOf g l = 0) :
    ∀ t ∈ l, g t = 0 := by
  induction l with
  | nil => intro t ht; simp at ht
  | cons x xs ih =>
    intro t ht
    simp only [sumOf_cons] at h
    simp only [List.mem_cons] at ht
    rcases ht with ht | ht
    · subst ht; omega
    · exact ih (by omega) t ht

theorem exists_pos_of_sumOf_pos {α : Type} (g : α → Nat) (l : List α) (h : 0 < sumOf g l) :
    ∃ (i : Nat) (u : α), l[i]? = some u ∧ 0 < g u := by
  induction l with
  | nil => simp at h
  | cons x xs ih =>
    by_cases hx : 0 < g x
    · exact ⟨0, x, by simp, hx⟩
    · have : 0 < sumOf g xs := by simp only [sumOf_cons] at h; omega
      obtain ⟨i, u, hu, hp⟩ := ih this
      exact ⟨i + 1, u, by simpa using hu, hp⟩

/-- Mapping with a function that never makes `p` true does not raise the count. -/
theorem countP_map_mono {α : Type} (p : α → Bool) (l : List α) (f : α → α)
    (hf : ∀ t, p (f t) = true → p t = true) :
    (l.map f).countP p ≤ l.countP p := by
  induction l with
  | nil => simp
  | cons x xs ih =>
    simp only [List.map_cons, List.countP_cons]
    have := hf x
    split <;> split <;> simp_all <;> omega

/-- If the first `n` elements all satisfy `p`, at least `n` elements do. -/
theorem le_countP_of_prefix {α : Type} (p : α → Bool) :
    ∀ (n : Nat) (l : List α), (∀ i, i < n → ∃ t, l[i]? = some t ∧ p t = true) → n ≤ l.countP p := by
  intro n
  induction n with
  | zero => intro l _; exact Nat.zero_le _
  | succ n ih =>
    intro l h
    cases l with
    | nil =>
      obtain ⟨t, ht, _⟩ := h 0 (Nat.succ_pos n)
      simp at ht
    | cons x xs =>
      have hx : p x = true := by
        obtain ⟨t, ht, hp⟩ := h 0 (Nat.succ_pos n)
        simp at ht
        exact ht ▸ hp
      have hxs : n ≤ xs.countP p := by
        apply ih
        intro i hi
        obtain ⟨t, ht, hp⟩ := h (i + 1) (Nat.succ_lt_succ hi)
        exact ⟨t, by simpa using ht, hp⟩
      simp only [List.countP_cons, hx, ite_true]
      omega

/-! ### Termination under fairness, by a measure

  The only liveness argument the lifecycle needs: once an owner is closed, the
  work left (`m`) never grows, and while any is left some *helpful* step is
  enabled. If the scheduler is fair to helpful steps, the work reaches zero. -/

/-- Proof-side kit: an infinite execution, each state following from the
    previous by some action. -/
def IsRun {σ α : Type} (apply : σ → α → σ) (r : Nat → σ) : Prop :=
  ∀ n, ∃ a, r (n + 1) = apply (r n) a

/-- Proof-side kit: fairness to progress. While work is left, some later step
    reduces it.
    (Weak fairness to the helpful actions implies this when a helpful action
    stays enabled until taken, which is what each model proves.) -/
def FairTo {σ : Type} (m : σ → Nat) (r : Nat → σ) : Prop :=
  ∀ n, 0 < m (r n) → ∃ k, n ≤ k ∧ m (r (k + 1)) < m (r k)

theorem eventually_zero {σ : Type} (m : σ → Nat) (r : Nat → σ)
    (mono : ∀ n, m (r (n + 1)) ≤ m (r n)) (fair : FairTo m r) :
    ∃ n, m (r n) = 0 := by
  have mono' : ∀ k n, n ≤ k → m (r k) ≤ m (r n) := by
    intro k
    induction k with
    | zero => intro n hn; have : n = 0 := by omega
              subst this; exact Nat.le_refl _
    | succ k ih =>
      intro n hn
      by_cases h : n = k + 1
      · subst h; exact Nat.le_refl _
      · exact Nat.le_trans (mono k) (ih n (by omega))
  have key : ∀ b n, m (r n) ≤ b → ∃ j, m (r j) = 0 := by
    intro b
    induction b with
    | zero => intro n h; exact ⟨n, by omega⟩
    | succ b ih =>
      intro n h
      by_cases hz : m (r n) = 0
      · exact ⟨n, hz⟩
      · obtain ⟨k, hk, hlt⟩ := fair n (by omega)
        have := mono' k n hk
        exact ih (k + 1) (by omega)
  exact key (m (r 0)) 0 (Nat.le_refl _)

end Bruh.Lifecycle
