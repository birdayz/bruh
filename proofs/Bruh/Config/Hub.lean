/-!
# The configuration hub: acceptance, last-known-good, convergence

Model of the hub driver (`crates/config/src/hub.rs:270-417`: `drive`, `refresh`,
`apply`) reading one source through a `ConfigLoader` (`config/src/hub.rs:117-121`; the file
loader is `crates/config/src/file.rs:97-205`).

Abstraction:

* `V` is everything a load can produce: a decoded value, or an unreadable /
  undecodable / invalid one. `valid v` holds when the load of `v` succeeds *and*
  the validator accepts it (config/src/hub.rs:391-404); the two failure paths behave the
  same (a diagnostic, nothing else).
* The source is one cell `file`. A load reads it at one instant (`read`): the
  file loader's bounded stable read (config/src/file.rs:97-139) returns the content of one
  inode, and bruh's own writers replace the file by `rename` (config/src/schema.rs:2451-2468).
* Assumption `W` (watcher): every change of the source is followed by an
  `Invalidated` edge on the loader's stream (config/src/file.rs:39; inotify on Linux, kqueue
  plus a 5 s comparison on macOS). Edges coalesce, so one Boolean suffices.
  Spurious edges are `edit` with the same content.
-/

namespace Bruh.Config.Hub

/-- Where the driver is: waiting in `drive` (`config/src/hub.rs:270-312`) or
inside `refresh` (`config/src/hub.rs:316-369`). -/
inductive Phase (V : Type) where
  /-- `drive` waits for an edge or a command (config/src/hub.rs:275-307). -/
  | idle
  /-- `refresh` started a load that has not read the source yet (config/src/hub.rs:323-328). -/
  | reading
  /-- The load has read `v`; `apply` has not run (the load future is pending). -/
  | loaded (v : V)

/-- The source, the loader's edge, the driver (`config/src/hub.rs:260-268`) and
the accepted snapshot (`config/src/hub.rs:124-130`). -/
structure State (V : Type) where
  /-- The source's content. -/
  file : V
  /-- Ghost: number of writes to the source so far. -/
  writes : Nat
  /-- An `Invalidated` edge is queued on the change stream (config/src/hub.rs:262). -/
  pending : Bool
  phase : Phase V
  /-- `dirty` of `refresh` (config/src/hub.rs:320-343). -/
  dirty : Bool
  /-- Ghost: `writes` when the load in flight read the source. -/
  readW : Nat
  /-- `current.value` (config/src/hub.rs:155). -/
  current : V
  /-- `current.revision` (config/src/hub.rs:126). -/
  rev : Nat
  /-- Ghost: the value most recently handed to `apply` (config/src/hub.rs:387). -/
  last : V
  /-- Ghost: `writes` when `last` was read. -/
  lastW : Nat
  /-- Ghost: a `settle` waiter (config/src/hub.rs:274, 300-302, 340-343) and `writes` when
  the driver received its command. With several waiters this is the latest
  command's count, which bounds the earlier ones: all are released together
  (config/src/hub.rs:365-367). -/
  waiter : Option Nat

variable {V : Type}

/-- What `apply` does with a loaded value (config/src/hub.rs:387-417), then how `refresh`
goes on (config/src/hub.rs:352-369). `again = true`: an edge arrived during the load
(`dirty`) or is ready now (the `now_or_never` drain), so read once more;
`again = false`: return to `drive` and release the settle waiters. -/
def finish (s : State V) (v : V) (again : Bool) (accepted : Bool) : State V :=
  { s with
    current := if accepted then v else s.current
    rev := if accepted then s.rev + 1 else s.rev
    last := v
    lastW := s.readW
    phase := if again then .reading else .idle
    pending := if again then false else s.pending
    dirty := false
    waiter := if again then s.waiter else none }

/-- One step. `valid` is load success plus the validator (config/src/hub.rs:391-404). -/
inductive Step (valid : V → Prop) : State V → State V → Prop where
  /-- Anyone writes the source; the watcher will report it (assumption `W`). -/
  | edit {s : State V} (v : V) :
      Step valid s { s with file := v, writes := s.writes + 1, pending := true }
  /-- `drive` takes an `Invalidated` edge and enters `refresh` (config/src/hub.rs:277-279). -/
  | wake {s : State V} (hp : s.phase = .idle) (he : s.pending = true) :
      Step valid s { s with pending := false, phase := .reading, dirty := false }
  /-- `drive` takes a `Settle` command and enters `refresh` (config/src/hub.rs:300-302). -/
  | settle {s : State V} (hp : s.phase = .idle) :
      Step valid s { s with phase := .reading, dirty := false, waiter := some s.writes }
  /-- The load reads the source (config/src/file.rs:163-164). -/
  | read {s : State V} (hp : s.phase = .reading) :
      Step valid s { s with phase := .loaded s.file, readW := s.writes }
  /-- An edge arrives while a load is in flight: `dirty = true` (config/src/hub.rs:332-333). -/
  | edgeDuring {s : State V} (hp : s.phase ≠ .idle) (he : s.pending = true) :
      Step valid s { s with pending := false, dirty := true }
  /-- A `Settle` command arrives while a load is in flight: it joins the
  barrier and forces another read (config/src/hub.rs:339-343). -/
  | settleDuring {s : State V} (hp : s.phase ≠ .idle) :
      Step valid s { s with dirty := true, waiter := some s.writes }
  /-- The load resolves with a valid value that differs from `current`: a new
  revision (config/src/hub.rs:405-416). -/
  | applyAccept {s : State V} {v : V} (again : Bool) (hp : s.phase = .loaded v)
      (hv : valid v) (hne : v ≠ s.current)
      (ha : again = true → s.dirty = true ∨ s.pending = true) (hi : again = false → s.dirty = false) :
      Step valid s (finish s v again true)
  /-- The load resolves with the value already current: no revision (config/src/hub.rs:406-408). -/
  | applySame {s : State V} {v : V} (again : Bool) (hp : s.phase = .loaded v)
      (he : v = s.current)
      (ha : again = true → s.dirty = true ∨ s.pending = true) (hi : again = false → s.dirty = false) :
      Step valid s (finish s v again false)
  /-- The load failed or the validator refused the value: a diagnostic and
  nothing else (config/src/hub.rs:391-404). -/
  | applyReject {s : State V} {v : V} (again : Bool) (hp : s.phase = .loaded v)
      (hv : ¬ valid v)
      (ha : again = true → s.dirty = true ∨ s.pending = true) (hi : again = false → s.dirty = false) :
      Step valid s (finish s v again false)

/-- `ConfigHub::start_validated` (config/src/hub.rs:206-245): the stream is armed first,
then one load is validated and becomes revision 1. Edits during that first
load leave an edge (`pending` is arbitrary). -/
structure Init (valid : V → Prop) (s : State V) : Prop where
  phase0 : s.phase = .idle
  dirty0 : s.dirty = false
  valid0 : valid s.current
  rev0 : s.rev = 1
  last0 : s.last = s.current
  /-- Either the first load read the present content, or an edge is queued. -/
  armed : s.pending = true ∨ (s.last = s.file ∧ s.lastW = s.writes)
  lastW_le : s.lastW ≤ s.writes
  readW_le : s.readW ≤ s.writes
  waiter0 : s.waiter = none

/-- Proof-side: states reachable from an `Init` state. -/
inductive Reachable (valid : V → Prop) : State V → Prop where
  | init {s : State V} : Init valid s → Reachable valid s
  | step {s s' : State V} : Reachable valid s → Step valid s s' → Reachable valid s'

/-- Proof-side: the inductive invariant. -/
structure Inv (valid : V → Prop) (s : State V) : Prop where
  /-- Last-known-good: the accepted snapshot always passed validation. -/
  current_valid : valid s.current
  rev_pos : 1 ≤ s.rev
  idle_clean : s.phase = .idle → s.dirty = false ∧ s.waiter = none
  /-- A valid value handed to `apply` is the current one until the next apply. -/
  last_current : valid s.last → s.current = s.last
  /-- No lost update: unless an edge or a re-read is pending, the value in
  flight, or else the last applied value, is the source's present content. -/
  fresh : s.pending = true ∨ s.dirty = true ∨ s.phase = .reading
    ∨ (∃ v, s.phase = .loaded v ∧ v = s.file ∧ s.readW = s.writes)
    ∨ (s.phase = .idle ∧ s.last = s.file ∧ s.lastW = s.writes)
  readW_le : s.readW ≤ s.writes
  lastW_le : s.lastW ≤ s.writes
  /-- A settle waiter is always followed by a read that postdates its command. -/
  barrier : ∀ w, s.waiter = some w → w ≤ s.writes ∧
    (s.dirty = true ∨ s.phase = .reading ∨ (∃ v, s.phase = .loaded v ∧ w ≤ s.readW))

theorem inv_init {valid : V → Prop} {s : State V} (h : Init valid s) : Inv valid s := by
  refine ⟨h.valid0, ?_, ?_, ?_, ?_, h.readW_le, h.lastW_le, ?_⟩
  · rw [h.rev0]; exact Nat.le_refl _
  · intro _; exact ⟨h.dirty0, h.waiter0⟩
  · intro _; exact h.last0.symm
  · rcases h.armed with hp | ⟨hl, hw⟩
    · exact Or.inl hp
    · exact Or.inr (Or.inr (Or.inr (Or.inr ⟨h.phase0, hl, hw⟩)))
  · intro w hw; rw [h.waiter0] at hw; cases hw

/-- The common part of the three `apply` steps. -/
theorem inv_finish {valid : V → Prop} {s : State V} (hi : Inv valid s) {v : V} (again : Bool)
    (accepted : Bool) (hp : s.phase = .loaded v)
    (hacc : accepted = true → valid v)
    (hrej : accepted = false → valid v → v = s.current)
    (ha : again = true → s.dirty = true ∨ s.pending = true)
    (hd : again = false → s.dirty = false) :
    Inv valid (finish s v again accepted) := by
  refine ⟨?_, ?_, ?_, ?_, ?_, hi.readW_le, hi.readW_le, ?_⟩
  · cases accepted with
    | true => exact hacc rfl
    | false => exact hi.current_valid
  · have := hi.rev_pos
    cases accepted with
    | true => show 1 ≤ s.rev + 1; omega
    | false => exact this
  · intro hph
    cases again with
    | true => cases hph
    | false => exact ⟨rfl, rfl⟩
  · intro hv
    have hv' : valid v := hv
    cases accepted with
    | true => rfl
    | false => exact (hrej rfl hv').symm
  · cases again with
    | true => exact Or.inr (Or.inr (Or.inl rfl))
    | false =>
      have hdf := hd rfl
      rcases hi.fresh with h | h | h | ⟨v', h1, h2, h3⟩ | ⟨h1, _, _⟩
      · exact Or.inl h
      · rw [hdf] at h; cases h
      · rw [hp] at h; cases h
      · rw [hp] at h1
        cases h1
        exact Or.inr (Or.inr (Or.inr (Or.inr ⟨rfl, h2, h3⟩)))
      · rw [hp] at h1; cases h1
  · intro w hw
    cases again with
    | true =>
      have hw' : s.waiter = some w := hw
      exact ⟨(hi.barrier w hw').1, Or.inr (Or.inl rfl)⟩
    | false => cases hw

theorem inv_step {valid : V → Prop} {s s' : State V} (hi : Inv valid s) (hs : Step valid s s') :
    Inv valid s' := by
  have hr := hi.readW_le
  have hl := hi.lastW_le
  cases hs with
  | edit v =>
    refine ⟨hi.current_valid, hi.rev_pos, hi.idle_clean, hi.last_current, Or.inl rfl, ?_, ?_, ?_⟩
    · show s.readW ≤ s.writes + 1; omega
    · show s.lastW ≤ s.writes + 1; omega
    · intro w hw
      have := hi.barrier w hw
      refine ⟨?_, this.2⟩
      show w ≤ s.writes + 1
      omega
  | wake hp he =>
    refine ⟨hi.current_valid, hi.rev_pos, ?_, hi.last_current, Or.inr (Or.inr (Or.inl rfl)), hr, hl,
      ?_⟩
    · intro h; cases h
    · intro w hw
      have hw' : s.waiter = some w := hw
      rw [(hi.idle_clean hp).2] at hw'; cases hw'
  | settle hp =>
    refine ⟨hi.current_valid, hi.rev_pos, ?_, hi.last_current, Or.inr (Or.inr (Or.inl rfl)), hr, hl,
      ?_⟩
    · intro h; cases h
    · intro w hw
      have hw' : some s.writes = some w := hw
      cases hw'
      exact ⟨Nat.le_refl _, Or.inr (Or.inl rfl)⟩
  | read hp =>
    refine ⟨hi.current_valid, hi.rev_pos, ?_, hi.last_current,
      Or.inr (Or.inr (Or.inr (Or.inl ⟨s.file, rfl, rfl, rfl⟩))), Nat.le_refl _, hl, ?_⟩
    · intro h; cases h
    · intro w hw
      have := hi.barrier w hw
      exact ⟨this.1, Or.inr (Or.inr ⟨s.file, rfl, this.1⟩)⟩
  | edgeDuring hp he =>
    refine ⟨hi.current_valid, hi.rev_pos, ?_, hi.last_current, Or.inr (Or.inl rfl), hr, hl, ?_⟩
    · intro h; exact absurd h hp
    · intro w hw
      exact ⟨(hi.barrier w hw).1, Or.inl rfl⟩
  | settleDuring hp =>
    refine ⟨hi.current_valid, hi.rev_pos, ?_, hi.last_current, Or.inr (Or.inl rfl), hr, hl, ?_⟩
    · intro h; exact absurd h hp
    · intro w hw
      have hw' : some s.writes = some w := hw
      cases hw'
      exact ⟨Nat.le_refl _, Or.inl rfl⟩
  | applyAccept again hp hv hne ha hd =>
    exact inv_finish hi again true hp (fun _ => hv) (fun h => by cases h) ha hd
  | applySame again hp he ha hd =>
    exact inv_finish hi again false hp (fun h => by cases h) (fun _ _ => he) ha hd
  | applyReject again hp hv ha hd =>
    exact inv_finish hi again false hp (fun h => by cases h) (fun _ h => absurd h hv) ha hd

theorem inv_of_reachable {valid : V → Prop} {s : State V} (h : Reachable valid s) :
    Inv valid s := by
  induction h with
  | init hi => exact inv_init hi
  | step _ hs ih => exact inv_step ih hs

/-! ## Safety theorems -/

/-- **Last-known-good.** Whatever the source holds, the accepted snapshot is a
value the validator accepted (config/src/hub.rs:214, 398-404). -/
theorem current_always_valid {valid : V → Prop} {s : State V} (h : Reachable valid s) :
    valid s.current :=
  (inv_of_reachable h).current_valid

/-- **A revision is a change of value, and only a valid load makes one.** Every
step either leaves the accepted value and revision alone, or installs a
different, valid value under the next revision (config/src/hub.rs:405-416). -/
theorem revision_tracks_value {valid : V → Prop} {s s' : State V} (hs : Step valid s s') :
    (s'.current = s.current ∧ s'.rev = s.rev) ∨
      (s'.current ≠ s.current ∧ s'.rev = s.rev + 1 ∧ valid s'.current) := by
  cases hs with
  | edit v => exact Or.inl ⟨rfl, rfl⟩
  | wake _ _ => exact Or.inl ⟨rfl, rfl⟩
  | settle _ => exact Or.inl ⟨rfl, rfl⟩
  | read _ => exact Or.inl ⟨rfl, rfl⟩
  | edgeDuring _ _ => exact Or.inl ⟨rfl, rfl⟩
  | settleDuring _ => exact Or.inl ⟨rfl, rfl⟩
  | applyAccept again hp hv hne ha hd => exact Or.inr ⟨hne, rfl, hv⟩
  | applySame again hp he ha hd => exact Or.inl ⟨rfl, rfl⟩
  | applyReject again hp hv ha hd => exact Or.inl ⟨rfl, rfl⟩

/-- **A rejected candidate has no effect.** While the load in flight carries a
value that fails to load or validate, no step changes the accepted snapshot: a
rejected edit is never applied, in whole or in part (config/src/hub.rs:391-404). -/
theorem rejected_candidate_is_noop {valid : V → Prop} {s s' : State V} (hs : Step valid s s')
    {v : V} (hp : s.phase = .loaded v) (hv : ¬ valid v) :
    s'.current = s.current ∧ s'.rev = s.rev := by
  cases hs with
  | edit v => exact ⟨rfl, rfl⟩
  | wake _ _ => exact ⟨rfl, rfl⟩
  | settle _ => exact ⟨rfl, rfl⟩
  | read _ => exact ⟨rfl, rfl⟩
  | edgeDuring _ _ => exact ⟨rfl, rfl⟩
  | settleDuring _ => exact ⟨rfl, rfl⟩
  | applyAccept again hp' hv' hne ha hd =>
    rw [hp] at hp'; cases hp'; exact absurd hv' hv
  | applySame again hp' he ha hd => exact ⟨rfl, rfl⟩
  | applyReject again hp' hv' ha hd => exact ⟨rfl, rfl⟩

/-- The driver is at rest in `drive` (`config/src/hub.rs:275-307`) and no edge
is queued. -/
def Quiescent (s : State V) : Prop := s.phase = .idle ∧ s.pending = false

/-- **Convergence (safety half).** At rest, the last value the hub examined is
the source's present content; if that content is valid it *is* the accepted
snapshot, and otherwise the snapshot is the last valid one. No edit is lost,
however edits and loads interleave. -/
theorem quiescent_matches_source {valid : V → Prop} {s : State V} (h : Reachable valid s)
    (hq : Quiescent s) :
    s.last = s.file ∧ (valid s.file → s.current = s.file) ∧ valid s.current := by
  have hi := inv_of_reachable h
  have hd := (hi.idle_clean hq.1).1
  have hlast : s.last = s.file := by
    rcases hi.fresh with h | h | h | ⟨v, h1, _, _⟩ | ⟨_, h2, _⟩
    · rw [hq.2] at h; cases h
    · rw [hd] at h; cases h
    · rw [hq.1] at h; cases h
    · rw [hq.1] at h1; cases h1
    · exact h2
  refine ⟨hlast, ?_, hi.current_valid⟩
  intro hv
  rw [← hlast] at hv
  rw [hi.last_current hv, hlast]

/-- **`settle` is a causal barrier** (config/src/hub.rs:179-189, 314-369). When the driver
releases a settle waiter, the value it examined last was read from the source
no earlier than the moment the driver received that command: every write made
before `settle()` was called has been accepted or rejected. -/
theorem settle_is_causal {valid : V → Prop} {s s' : State V} (h : Reachable valid s)
    (hs : Step valid s s') {w : Nat} (hw : s.waiter = some w) (hrel : s'.waiter = none) :
    w ≤ s'.lastW := by
  have hi := inv_of_reachable h
  have hb := hi.barrier w hw
  have key : ∀ (v : V) (again acc : Bool), s.phase = .loaded v →
      (again = false → s.dirty = false) → (finish s v again acc).waiter = none →
      w ≤ (finish s v again acc).lastW := by
    intro v again acc hp hd hnone
    show w ≤ s.readW
    cases again with
    | true =>
      have : s.waiter = none := hnone
      rw [hw] at this; cases this
    | false =>
      rcases hb.2 with h | h | ⟨v', _, h2⟩
      · rw [hd rfl] at h; cases h
      · rw [hp] at h; cases h
      · exact h2
  cases hs with
  | edit v => have : s.waiter = none := hrel; rw [hw] at this; cases this
  | wake _ _ => have : s.waiter = none := hrel; rw [hw] at this; cases this
  | settle _ => cases hrel
  | read _ => have : s.waiter = none := hrel; rw [hw] at this; cases this
  | edgeDuring _ _ => have : s.waiter = none := hrel; rw [hw] at this; cases this
  | settleDuring _ => cases hrel
  | applyAccept again hp hv hne ha hd => exact key _ again true hp hd hrel
  | applySame again hp he ha hd => exact key _ again false hp hd hrel
  | applyReject again hp hv ha hd => exact key _ again false hp hd hrel

/-! ## Convergence (progress half)

The driver's own steps, with no further writes and no further `settle`
commands, terminate at rest after at most nine of them.
-/

/-- The driver's own steps (`config/src/hub.rs:270-417`): everything except a
write to the source and the arrival of a `settle` command. -/
inductive Driver (valid : V → Prop) : State V → State V → Prop where
  | wake {s : State V} (hp : s.phase = .idle) (he : s.pending = true) :
      Driver valid s { s with pending := false, phase := .reading, dirty := false }
  | read {s : State V} (hp : s.phase = .reading) :
      Driver valid s { s with phase := .loaded s.file, readW := s.writes }
  | edgeDuring {s : State V} (hp : s.phase ≠ .idle) (he : s.pending = true) :
      Driver valid s { s with pending := false, dirty := true }
  | apply {s : State V} {v : V} (again accepted : Bool) (hp : s.phase = .loaded v)
      (ha : again = true → s.dirty = true ∨ s.pending = true) (hi : again = false → s.dirty = false) :
      Driver valid s (finish s v again accepted)

/-- Proof-side: work left for the driver in each phase. -/
def phaseRank : Phase V → Nat
  | .idle => 0
  | .reading => 2
  | .loaded _ => 1

/-- Proof-side: work left for the driver: a queued edge (4), a pending re-read
(3), the phase of the load. -/
def rank (s : State V) : Nat :=
  (if s.pending = true then 4 else 0) + (if s.dirty = true then 3 else 0) + phaseRank s.phase

/-- Every driver step strictly decreases `rank`, in every state the hub can be in. -/
theorem driver_rank_decreases {valid : V → Prop} {s s' : State V} (hinv : Inv valid s)
    (hs : Driver valid s s') : rank s' < rank s := by
  cases hs with
  | wake hp he =>
    have hd := (hinv.idle_clean hp).1
    show (if false = true then 4 else 0) + (if false = true then 3 else 0)
      + phaseRank (Phase.reading : Phase V) < rank s
    unfold rank
    simp [he, hd, hp, phaseRank]
  | read hp =>
    show (if s.pending = true then 4 else 0) + (if s.dirty = true then 3 else 0)
      + phaseRank (Phase.loaded s.file) < rank s
    unfold rank
    simp [hp, phaseRank]
  | edgeDuring hp he =>
    show (if false = true then 4 else 0) + (if true = true then 3 else 0)
      + phaseRank s.phase < rank s
    unfold rank
    simp [he]
    split <;> omega
  | @apply v again accepted hp ha hi =>
    cases again with
    | true =>
      show (if false = true then 4 else 0) + (if false = true then 3 else 0)
        + phaseRank (Phase.reading : Phase V) < rank s
      unfold rank
      rcases ha rfl with h | h
      · simp [h, hp, phaseRank] <;> (try split) <;> omega
      · simp [h, hp, phaseRank] <;> (try split) <;> omega
    | false =>
      show (if s.pending = true then 4 else 0) + (if false = true then 3 else 0)
        + phaseRank (Phase.idle : Phase V) < rank s
      unfold rank
      simp [hi rfl, hp, phaseRank]

/-- **No stuck state short of rest.** Unless the hub is quiescent, the driver
has a step. -/
theorem quiescent_or_enabled (valid : V → Prop) (s : State V) :
    Quiescent s ∨ ∃ s', Driver valid s s' := by
  cases hp : s.phase with
  | idle =>
    cases he : s.pending with
    | false => exact Or.inl ⟨hp, he⟩
    | true => exact Or.inr ⟨_, Driver.wake hp he⟩
  | reading => exact Or.inr ⟨_, Driver.read hp⟩
  | loaded v =>
    cases hd : s.dirty with
    | false =>
      exact Or.inr ⟨_, Driver.apply false false hp (fun h => by cases h) (fun _ => hd)⟩
    | true =>
      exact Or.inr ⟨_, Driver.apply true false hp (fun _ => Or.inl hd) (fun h => by cases h)⟩

end Bruh.Config.Hub
