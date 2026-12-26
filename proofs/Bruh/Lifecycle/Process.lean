/-
  Bruh.Lifecycle.Process — process groups, scopes and the graceful stop.

  Models `bruh_core::process` (crates/core/src/process.rs): one `Scope` being
  torn down by one `Scope::terminate` while commands are adopted into it,
  released, dropped and killed concurrently, and while other stops and
  `suspend_detached` happen around it. Each action is one critical section
  (one lock, or one atomic load/store) of the code.

  Proved:
  * `no_group_outlives_teardown` — the adopt-versus-close race
    (`Group::adopt_with` inserts then reads `closed`, process.rs:549-585;
    `Scope::terminate_with` writes `closed` then reads the groups,
    process.rs:325-328): whatever the interleaving, a group that is still
    owned when the stop returns is dead or has been sent `SIGKILL`.
  * `suspended_detached_is_left_alone` — after `suspend_detached`, no teardown
    path signals a detached group that no stop had already taken.
  * `one_live_graceful_signal` — the `STOPPING` registry (process.rs:455-489):
    at most one unfinished stop has sent a group its graceful signal.
  * `grace_loop_bound` — `terminate_groups` (process.rs:495-513) returns
    within `grace + POLL` and at most `grace / POLL + 2` iterations, whatever
    the processes do.
-/
import Bruh.Lifecycle.Basic

namespace Bruh.Lifecycle.Process

open Bruh.Lifecycle

/-- Where a `Group::adopt_with` call is (process.rs:549-585). -/
inductive APc where
  /-- The child is spawned; `adopt` has not inserted it yet. -/
  | spawned
  /-- `root.insert` / `scope.insert` done (process.rs:560-565); `closed` not read yet. -/
  | inserted
  /-- `closed` read (process.rs:577-579): the guard exists. -/
  | adopted
  deriving DecidableEq, Repr

/-- Where the `Scope::terminate_with` call is (process.rs:325-328, 495-513). -/
inductive TPc where
  | idle
  /-- `self.close()` done. -/
  | closed
  /-- `self.teardown_groups()` read. -/
  | snapped
  /-- `Stopping::signal` done (process.rs:464-479). -/
  | signalled
  /-- Returned: every group it waited on is gone, or the deadline passed and
      the rest were sent `SIGKILL` (process.rs:501-510). -/
  | done
  deriving DecidableEq, Repr

/-- The snapshot has been taken (`teardown_groups`, process.rs:283-289, read
    by `terminate_with`, process.rs:325-328). -/
def TPc.snapped? : TPc → Bool
  | .snapped | .signalled | .done => true
  | _ => false

/-- `Stopping::signal` has run (process.rs:464-479). -/
def TPc.signalled? : TPc → Bool
  | .signalled | .done => true
  | _ => false

/-- One process group (an entry of `ScopeInner::groups`, process.rs:235) and
    what this scope and this stop know of it. -/
structure Group where
  apc : APc := .spawned
  /-- In the scope's `groups` map: a `Group` guard owns it (process.rs:296-308). -/
  member : Bool := false
  /-- Adopted with `adopt_detached` (a supervised command with a durable spool). -/
  detached : Bool
  /-- `group_exists` (process.rs:443-445): some member process is left. -/
  alive : Bool := true
  /-- Graceful signals (`SIGTERM`/`SIGINT`) teardown sent it. -/
  grace : Nat := 0
  /-- `SIGKILL` was sent to the group. -/
  killed : Bool := false
  /-- Listed in `STOPPING` by some other stop that signalled it. -/
  listedOther : Bool := false
  /-- In this stop's snapshot (`teardown_groups`, process.rs:283-289). -/
  inSnap : Bool := false
  /-- In this stop's `alive` list: it waits for it and kills it at the deadline. -/
  waiting : Bool := false
  /-- Ghost: inserted after the snapshot was taken. -/
  late : Bool := false
  deriving DecidableEq, Repr

/-- One scope (`ScopeInner`, process.rs:232-238), the process-wide `SUSPENDED`
    flag (process.rs:153) and one stop of that scope. -/
structure State where
  /-- `ScopeInner::closed` (process.rs:237). -/
  closed : Bool := false
  /-- `SUSPENDED` (process.rs:153): `suspend_detached` was called. -/
  suspended : Bool := false
  tpc : TPc := .idle
  groups : List Group := []
  deriving DecidableEq, Repr

/-- What can happen to a scope and its groups: adoption (process.rs:549-585),
    release and drop of a guard (process.rs:611-613, 629-641),
    `suspend_detached` (process.rs:163-170), the stop (process.rs:325-328,
    495-513) and `Scope::kill` (process.rs:331-336). -/
inductive Act where
  /-- A command is spawned in its own process group (`isolate`). -/
  | spawn (detached : Bool)
  /-- `adopt_with`, first half: insert into the scope (and the root). -/
  | insert (i : Nat)
  /-- `adopt_with`, second half: read `closed`; a closed scope kills at once. -/
  | check (i : Nat)
  /-- `Group::release` (process.rs:611-613): the leader exited on its own. -/
  | release (i : Nat)
  /-- `Drop for Group` (process.rs:629-641). -/
  | dropGuard (i : Nat)
  /-- Every process of the group is gone (it exited, or died of a signal). -/
  | die (i : Nat)
  /-- `suspend_detached` (process.rs:163-170). -/
  | suspend
  /-- Another stop lists (or unlists) the group in `STOPPING`. -/
  | otherStop (i : Nat) (listed : Bool)
  /-- An explicit kill that is not teardown: a timeout, an output cap. -/
  | explicitKill (i : Nat)
  | tClose
  | tSnapshot
  | tSignal
  | tFinish
  /-- `Scope::kill` (process.rs:331-336): the path that cannot wait. -/
  | scopeKill
  deriving DecidableEq, Repr

/-- Teardown leaves a detached group alone once the process is suspending
    (`teardown_groups`, process.rs:283-289; `Drop for Group`, process.rs:631-633). -/
def Group.exempt (suspended : Bool) (g : Group) : Bool := suspended && g.detached

/-- `adopt_with`, first half (process.rs:560-565): the group is inserted into
    the scope and the root. `late`: after this stop took its snapshot. -/
def Group.insert (snapped : Bool) (g : Group) : Group :=
  if g.apc == .spawned then { g with apc := .inserted, member := true, late := snapped } else g

/-- `adopt_with`, second half (process.rs:577-579): `closed` is read, and a
    closed scope kills the group at once. -/
def Group.check (closed : Bool) (g : Group) : Group :=
  if g.apc == .inserted then { g with apc := .adopted, killed := g.killed || closed } else g

/-- `Group::release` (process.rs:611-613): the guard goes, no signal is sent. -/
def Group.release (g : Group) : Group :=
  if g.apc == .adopted then { g with member := false } else g

/-- `Drop for Group` (process.rs:629-641): the group leaves the scope and is
    sent `SIGKILL`, unless it is exempt. -/
def Group.dropGuard (suspended : Bool) (g : Group) : Group :=
  if g.apc == .adopted && g.member then
    { g with member := false, killed := g.killed || !g.exempt suspended }
  else g

/-- `teardown_groups` (process.rs:283-289): the groups this stop will signal. -/
def Group.snapshot (suspended : Bool) (g : Group) : Group :=
  { g with inSnap := g.member && !g.exempt suspended }

/-- `Stopping::signal` on one group (process.rs:467-477): one already listed
    by another stop is only waited on; otherwise it is signalled, and waited
    on if the signal reached anything. -/
def Group.signal (g : Group) : Group :=
  if g.inSnap then
    if g.listedOther then { g with waiting := g.alive }
    else if g.alive then { g with grace := g.grace + 1, waiting := true }
    else g
  else g

/-- The stop returns (process.rs:501-510): what it still waits on gets `SIGKILL`. -/
def Group.finish (g : Group) : Group :=
  if g.waiting && g.alive then { g with killed := true } else g

/-- `Scope::kill` on one group (process.rs:331-336). -/
def Group.scopeKill (suspended : Bool) (g : Group) : Group :=
  if g.member && !g.exempt suspended then { g with killed := true } else g

/-- The scope's step function: one case per lock or atomic access of
    process.rs. `tClose`, `tSnapshot`, `tSignal` and `tFinish` are the steps
    of `Scope::terminate_with` (process.rs:325-328) and of the
    `terminate_groups` it calls (process.rs:495-513); the other cases delegate
    to the operations above. -/
def apply (s : State) : Act → State
  | .spawn d => { s with groups := s.groups ++ [{ detached := d }] }
  | .insert i => { s with groups := modAt s.groups i (Group.insert s.tpc.snapped?) }
  | .check i => { s with groups := modAt s.groups i (Group.check s.closed) }
  | .release i => { s with groups := modAt s.groups i Group.release }
  | .dropGuard i => { s with groups := modAt s.groups i (Group.dropGuard s.suspended) }
  | .die i => { s with groups := modAt s.groups i (fun g => { g with alive := false }) }
  | .suspend => { s with suspended := true }
  | .otherStop i b => { s with groups := modAt s.groups i (fun g => { g with listedOther := b }) }
  | .explicitKill i => { s with groups := modAt s.groups i (fun g => { g with killed := true }) }
  | .tClose => if s.tpc == .idle then { s with tpc := .closed, closed := true } else s
  | .tSnapshot =>
    if s.tpc == .closed then
      { s with tpc := .snapped, groups := s.groups.map (Group.snapshot s.suspended) }
    else s
  | .tSignal =>
    if s.tpc == .snapped then { s with tpc := .signalled, groups := s.groups.map Group.signal }
    else s
  | .tFinish =>
    if s.tpc == .signalled then { s with tpc := .done, groups := s.groups.map Group.finish }
    else s
  | .scopeKill => { s with closed := true, groups := s.groups.map (Group.scopeKill s.suspended) }

/-- A fresh scope: no group, not closed (`Scope::new`, process.rs:243-245). -/
def init : State := {}

/-! ## The invariant -/

/-- Proof-side: what holds of every group, given the scope's and the stop's
    state. -/
structure Inv (closed suspended : Bool) (tpc : TPc) (g : Group) : Prop where
  /-- A group inserted after the snapshot was inserted into a closed scope… -/
  late_closed : g.late = true → closed = true
  /-- …so its adoption killed it. -/
  late_killed : g.late = true → g.apc = .adopted → g.killed = true
  /-- An owned group the snapshot could have missed is one inserted after it. -/
  snapped : tpc.snapped? = true → g.member = true → g.exempt suspended = false →
    (g.inSnap = true ∨ g.late = true)
  /-- A group of the snapshot is waited on, or was already gone. -/
  signalled : tpc.signalled? = true → g.inSnap = true → (g.waiting = true ∨ g.alive = false)
  /-- When the stop returns, what it waited on is gone or killed. -/
  finished : tpc = .done → g.waiting = true → (g.alive = false ∨ g.killed = true)
  member_inserted : g.member = true → g.apc ≠ .spawned
  snap_before : tpc.snapped? = false → (g.inSnap = false ∧ g.late = false)
  wait_snap : g.waiting = true → (g.inSnap = true ∧ tpc.signalled? = true)

/-- Proof-side: `Inv` for every group; a stop under way has closed the scope. -/
def InvAll (s : State) : Prop :=
  (s.tpc ≠ .idle → s.closed = true) ∧ ∀ g ∈ s.groups, Inv s.closed s.suspended s.tpc g

/-! ### Each step preserves it -/

theorem inv_spawn (c sus : Bool) (tpc : TPc) (d : Bool) : Inv c sus tpc { detached := d } := by
  cases tpc <;> constructor <;> simp [TPc.snapped?, TPc.signalled?]

theorem inv_insert (c sus : Bool) (tpc : TPc) (hc : tpc ≠ .idle → c = true) (g : Group)
    (h : Inv c sus tpc g) : Inv c sus tpc (g.insert tpc.snapped?) := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.insert
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_check (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv c sus tpc (g.check c) := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.check
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_release (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv c sus tpc g.release := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.release
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_dropGuard (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv c sus tpc (g.dropGuard sus) := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.dropGuard
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_die (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv c sus tpc { g with alive := false } := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_otherStop (c sus : Bool) (tpc : TPc) (b : Bool) (g : Group) (h : Inv c sus tpc g) :
    Inv c sus tpc { g with listedOther := b } := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_explicitKill (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv c sus tpc { g with killed := true } := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

/-- `suspend_detached`: more groups become exempt, none less. -/
theorem inv_suspend (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv c true tpc g := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  cases tpc <;> cases sus <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_tClose (c sus : Bool) (g : Group) (h : Inv c sus .idle g) : Inv true sus .closed g := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_tSnapshot (c sus : Bool) (g : Group) (h : Inv c sus .closed g) :
    Inv c sus .snapped (g.snapshot sus) := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.snapshot
  constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_tSignal (c sus : Bool) (g : Group) (h : Inv c sus .snapped g) :
    Inv c sus .signalled g.signal := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.signal
  constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_tFinish (c sus : Bool) (g : Group) (h : Inv c sus .signalled g) :
    Inv c sus .done g.finish := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.finish
  constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem inv_scopeKill (c sus : Bool) (tpc : TPc) (g : Group) (h : Inv c sus tpc g) :
    Inv true sus tpc (g.scopeKill sus) := by
  obtain ⟨i1, i2, i3, i4, i5, i6, i7, i8⟩ := h
  unfold Group.scopeKill
  cases tpc <;> constructor <;> grind [TPc.snapped?, TPc.signalled?, Group.exempt]

theorem invAll_step (s : State) (a : Act) (inv : InvAll s) : InvAll (apply s a) := by
  obtain ⟨hc, hg⟩ := inv
  have per : ∀ (i : Nat) (f : Group → Group),
      (∀ g, Inv s.closed s.suspended s.tpc g → Inv s.closed s.suspended s.tpc (f g)) →
      InvAll { s with groups := modAt s.groups i f } :=
    fun i f hf => ⟨hc, forall_modAt hf hg⟩
  cases a with
  | spawn d =>
    refine ⟨hc, ?_⟩
    intro g h
    simp only [apply, List.mem_append, List.mem_singleton] at h
    rcases h with h | h
    · exact hg g h
    · exact h ▸ inv_spawn _ _ _ d
  | insert i => exact per i _ (fun g h => inv_insert _ _ _ hc g h)
  | check i => exact per i _ (fun g h => inv_check _ _ _ g h)
  | release i => exact per i _ (fun g h => inv_release _ _ _ g h)
  | dropGuard i => exact per i _ (fun g h => inv_dropGuard _ _ _ g h)
  | die i => exact per i _ (fun g h => inv_die _ _ _ g h)
  | suspend => exact ⟨hc, fun g h => inv_suspend _ _ _ g (hg g h)⟩
  | otherStop i b => exact per i _ (fun g h => inv_otherStop _ _ _ b g h)
  | explicitKill i => exact per i _ (fun g h => inv_explicitKill _ _ _ g h)
  | tClose =>
    by_cases ht : s.tpc = .idle
    · simp only [apply, ht, beq_self_eq_true, ite_true]
      refine ⟨fun _ => rfl, ?_⟩
      intro g h
      have := hg g h
      rw [ht] at this
      exact inv_tClose _ _ g this
    · have : (s.tpc == TPc.idle) = false := by simpa using ht
      simp only [apply, this]
      exact ⟨hc, hg⟩
  | tSnapshot =>
    by_cases ht : s.tpc = .closed
    · simp only [apply, ht, beq_self_eq_true, ite_true]
      refine ⟨fun _ => hc (by simp [ht]), ?_⟩
      intro g h
      simp only [List.mem_map] at h
      obtain ⟨u, hu, rfl⟩ := h
      have := hg u hu
      rw [ht] at this
      exact inv_tSnapshot _ _ u this
    · have : (s.tpc == TPc.closed) = false := by simpa using ht
      simp only [apply, this]
      exact ⟨hc, hg⟩
  | tSignal =>
    by_cases ht : s.tpc = .snapped
    · simp only [apply, ht, beq_self_eq_true, ite_true]
      refine ⟨fun _ => hc (by simp [ht]), ?_⟩
      intro g h
      simp only [List.mem_map] at h
      obtain ⟨u, hu, rfl⟩ := h
      have := hg u hu
      rw [ht] at this
      exact inv_tSignal _ _ u this
    · have : (s.tpc == TPc.snapped) = false := by simpa using ht
      simp only [apply, this]
      exact ⟨hc, hg⟩
  | tFinish =>
    by_cases ht : s.tpc = .signalled
    · simp only [apply, ht, beq_self_eq_true, ite_true]
      refine ⟨fun _ => hc (by simp [ht]), ?_⟩
      intro g h
      simp only [List.mem_map] at h
      obtain ⟨u, hu, rfl⟩ := h
      have := hg u hu
      rw [ht] at this
      exact inv_tFinish _ _ u this
    · have : (s.tpc == TPc.signalled) = false := by simpa using ht
      simp only [apply, this]
      exact ⟨hc, hg⟩
  | scopeKill =>
    refine ⟨fun _ => rfl, ?_⟩
    intro g h
    simp only [apply, List.mem_map] at h
    obtain ⟨u, hu, rfl⟩ := h
    exact inv_scopeKill _ _ _ u (hg u hu)

theorem inv_reachable (acts : List Act) : InvAll (run apply init acts) :=
  invariant_run apply InvAll invAll_step acts init
    ⟨by simp [init], by intro g h; simp [init] at h⟩

/-- **`no_group_outlives_teardown`.** When `Scope::terminate` has returned,
    every group whose adoption into that scope has completed and that is still
    owned (its guard neither released nor dropped) is gone or has been sent
    `SIGKILL` — whichever way the adoption and the stop interleaved, and
    whatever other stops, explicit kills and exits happened meanwhile. The one
    exception is deliberate: a detached group once the process is suspending. -/
theorem no_group_outlives_teardown (acts : List Act) (g : Group)
    (hg : g ∈ (run apply init acts).groups)
    (hdone : (run apply init acts).tpc = .done)
    (hadopted : g.apc = .adopted) (howned : g.member = true)
    (hex : g.exempt (run apply init acts).suspended = false) :
    g.alive = false ∨ g.killed = true := by
  have inv := (inv_reachable acts).2 g hg
  rw [hdone] at inv
  rcases inv.snapped rfl howned hex with h | h
  · rcases inv.signalled rfl h with h | h
    · exact inv.finished rfl h
    · exact Or.inl h
  · exact Or.inr (inv.late_killed h hadopted)

/-- **`waited_group_is_gone_or_killed`.** A group the stop signalled and found
    alive is tracked until the stop returns, whether or not its guard was
    released meanwhile (its leader exited on the signal): members that outlive
    a signalled leader still get the `SIGKILL`. -/
theorem waited_group_is_gone_or_killed (acts : List Act) (g : Group)
    (hg : g ∈ (run apply init acts).groups)
    (hdone : (run apply init acts).tpc = .done) (hw : g.waiting = true) :
    g.alive = false ∨ g.killed = true := by
  have inv := (inv_reachable acts).2 g hg
  rw [hdone] at inv
  exact inv.finished rfl hw

/-- **`closed_scope_admits_nothing`.** A group whose adoption starts after the
    stop took its snapshot is killed by the adoption itself (process.rs:577). -/
theorem closed_scope_admits_nothing (acts : List Act) (g : Group)
    (hg : g ∈ (run apply init acts).groups) (hlate : g.late = true)
    (hadopted : g.apc = .adopted) : g.killed = true :=
  ((inv_reachable acts).2 g hg).late_killed hlate hadopted

/-! ## Suspended detached groups -/

/-- The actions of teardown: the stop's own steps (process.rs:325-328),
    `Scope::kill` (process.rs:331-336), and a guard dropped with its owner
    (process.rs:629-641). -/
def Act.teardown : Act → Bool
  | .tClose | .tSnapshot | .tSignal | .tFinish | .scopeKill | .dropGuard _ => true
  | _ => false

theorem getElem?_modAt_some {α : Type} (l : List α) (i j : Nat) (f : α → α) (t : α)
    (h : l[j]? = some t) : (modAt l i f)[j]? = some (if i = j then f t else t) := by
  by_cases e : i = j
  · subst e
    simp [getElem?_modAt_eq, h]
  · simp [getElem?_modAt_ne l i j f e, h, e]

/-- **`suspended_detached_is_left_alone`.** Once `suspend_detached` has been
    called, no teardown action sends anything to a detached group that no stop
    had already taken into its snapshot: not the graceful signal, not the
    `SIGKILL` at the deadline, not `Scope::kill`, not the drop of its guard.
    (An adoption into a closed scope and an explicit kill still do, as
    lifecycle.md says.) -/
theorem suspended_detached_is_left_alone (acts : List Act) (a : Act) (j : Nat) (g : Group)
    (hj : (run apply init acts).groups[j]? = some g)
    (hs : (run apply init acts).suspended = true) (hd : g.detached = true)
    (hsnap : g.inSnap = false) (ha : a.teardown = true) :
    ∃ g', (apply (run apply init acts) a).groups[j]? = some g' ∧
      g'.killed = g.killed ∧ g'.grace = g.grace ∧ g'.inSnap = false ∧ g'.detached = true := by
  have inv := (inv_reachable acts).2 g (List.mem_of_getElem? hj)
  have hw : g.waiting = false := by
    have := inv.wait_snap
    cases h : g.waiting <;> simp_all
  generalize run apply init acts = s at hj hs inv
  cases a with
  | tClose =>
    refine ⟨g, ?_, rfl, rfl, hsnap, hd⟩
    simp only [apply]
    split <;> exact hj
  | tSnapshot =>
    simp only [apply]
    split
    · refine ⟨Group.snapshot s.suspended g, by simp [hj], ?_⟩
      simp [Group.snapshot, Group.exempt, hs, hd]
    · exact ⟨g, hj, rfl, rfl, hsnap, hd⟩
  | tSignal =>
    simp only [apply]
    split
    · refine ⟨Group.signal g, by simp [hj], ?_⟩
      simp [Group.signal, hsnap, hd]
    · exact ⟨g, hj, rfl, rfl, hsnap, hd⟩
  | tFinish =>
    simp only [apply]
    split
    · refine ⟨Group.finish g, by simp [hj], ?_⟩
      simp [Group.finish, hw, hsnap, hd]
    · exact ⟨g, hj, rfl, rfl, hsnap, hd⟩
  | scopeKill =>
    refine ⟨Group.scopeKill s.suspended g, by simp [apply, hj], ?_⟩
    simp [Group.scopeKill, Group.exempt, hs, hd, hsnap]
  | dropGuard i =>
    refine ⟨_, getElem?_modAt_some s.groups i j _ g hj, ?_⟩
    split
    · unfold Group.dropGuard
      split <;> simp [Group.exempt, hs, hd, hsnap]
    · exact ⟨rfl, rfl, hsnap, hd⟩
  | spawn d => simp [Act.teardown] at ha
  | insert i => simp [Act.teardown] at ha
  | check i => simp [Act.teardown] at ha
  | release i => simp [Act.teardown] at ha
  | die i => simp [Act.teardown] at ha
  | suspend => simp [Act.teardown] at ha
  | otherStop i b => simp [Act.teardown] at ha
  | explicitKill i => simp [Act.teardown] at ha

/-! ## The hard phase -/

/-- **`hard_kill_reaches_every_owned_group`.** `Scope::kill` — `kill_all` on
    the root scope, the last thing every exit path runs (crates/cli/src/lib.rs:1274;
    crates/cli/src/lifecycle.rs:165, 180) — sends `SIGKILL` to every group the scope owns,
    except detached ones once the process is suspending. -/
theorem hard_kill_reaches_every_owned_group (s : State) (g : Group)
    (hg : g ∈ (apply s .scopeKill).groups) (howned : g.member = true)
    (hex : g.exempt s.suspended = false) : g.killed = true := by
  simp only [apply, List.mem_map] at hg
  obtain ⟨u, _, rfl⟩ := hg
  unfold Group.scopeKill at howned hex ⊢
  split
  · rfl
  · rename_i hne
    split at howned <;> split at hex <;> simp_all [Group.exempt]

/-- **`closed_scope_kills_on_adoption`.** A group whose adoption reads a closed
    scope is sent `SIGKILL` by the adoption (process.rs:577-579), detached or
    not: nothing started during teardown outlives it. -/
theorem closed_scope_kills_on_adoption (s : State) (i : Nat) (g : Group)
    (hi : s.groups[i]? = some g) (hpc : g.apc = .inserted) (hc : s.closed = true) :
    ∃ g', (apply s (.check i)).groups[i]? = some g' ∧ g'.killed = true ∧ g'.apc = .adopted := by
  refine ⟨Group.check s.closed g, ?_, ?_, ?_⟩
  · simp [apply, getElem?_modAt_eq, hi]
  · simp [Group.check, hpc, hc]
  · simp [Group.check, hpc]

/-! ## The `STOPPING` registry: one graceful signal at a time -/

namespace Registry

/-- One group as the registry sees it (process.rs:455). -/
structure G where
  /-- Listed in `STOPPING`, by the stop with this id. -/
  listed : Option Nat := none
  alive : Bool := true
  /-- Graceful signals sent by stops that have not ended yet. -/
  live : Nat := 0
  /-- Every graceful signal it ever got. -/
  total : Nat := 0
  deriving DecidableEq, Repr

/-- What happens to the registry (`STOPPING`, process.rs:455-489). -/
inductive Act where
  | spawn
  | die (i : Nat)
  /-- Stop `k` runs `Stopping::signal` on group `i` (process.rs:467-477). -/
  | signal (k i : Nat)
  /-- Stop `k` ends, however it ends (`Drop for Stopping`, process.rs:482-489). -/
  | endStop (k : Nat)
  deriving DecidableEq, Repr

/-- `Stopping::signal` on one group (process.rs:467-477): a group some stop
    already listed is left to that stop. -/
def G.signal (k : Nat) (g : G) : G :=
  if g.listed.isSome then g
  else if g.alive then { g with listed := some k, live := g.live + 1, total := g.total + 1 }
  else g

/-- `Drop for Stopping` (process.rs:482-489): the stop's groups leave the
    registry. -/
def G.endStop (k : Nat) (g : G) : G :=
  if g.listed = some k then { g with listed := none, live := g.live - 1 } else g

/-- The registry's step function (`STOPPING`, process.rs:455-489). -/
def apply (s : List G) : Act → List G
  | .spawn => s ++ [{}]
  | .die i => modAt s i (fun g => { g with alive := false })
  | .signal k i => modAt s i (G.signal k)
  | .endStop k => s.map (G.endStop k)

/-- Proof-side: listed exactly when one unfinished stop has signalled it. -/
def Ok (g : G) : Prop := g.live = if g.listed.isSome then 1 else 0

theorem ok_step (s : List G) (a : Act) (h : ∀ g ∈ s, Ok g) : ∀ g ∈ apply s a, Ok g := by
  cases a with
  | spawn =>
    intro g hg
    simp only [apply, List.mem_append, List.mem_singleton] at hg
    rcases hg with hg | hg
    · exact h g hg
    · subst hg; simp [Ok]
  | die i => exact forall_modAt (by intro g hg; unfold Ok at *; simpa using hg) h
  | signal k i =>
    exact forall_modAt (by intro g hg; unfold Ok G.signal at *; grind) h
  | endStop k =>
    intro g hg
    simp only [apply, List.mem_map] at hg
    obtain ⟨u, hu, rfl⟩ := hg
    have := h u hu
    unfold Ok G.endStop at *
    grind

/-- **`one_live_graceful_signal`.** At any time at most one unfinished stop
    has sent a group its graceful signal: a later stop that overlaps finds it
    listed and only waits. A second `SIGTERM` can reach a group only after the
    stop that sent the first has ended (returned, or was dropped mid-grace). -/
theorem one_live_graceful_signal (acts : List Act) (g : G)
    (hg : g ∈ run apply [] acts) : g.live ≤ 1 := by
  have := invariant_run apply (fun s => ∀ g ∈ s, Ok g) ok_step acts []
    (by intro g h; simp at h) g hg
  unfold Ok at this
  split at this <;> omega

end Registry

/-! ## The grace loop is bounded -/

namespace GraceLoop

/-- `terminate_groups` after its signal (process.rs:497-512), with time in
    units of the caller's choosing. `now` counts from the signal. -/
structure L where
  now : Nat := 0
  done : Bool := false
  /-- `SIGKILL` was sent to what was left. -/
  killed : Bool := false
  /-- Ghost: iterations run. -/
  iters : Nat := 0
  deriving DecidableEq, Repr

/-- One iteration (process.rs:497-512): `anyAlive` is what
    `alive.retain(group_exists)` leaves. -/
def step (grace poll : Nat) (l : L) (anyAlive : Bool) : L :=
  if l.done then l
  else if !anyAlive then { l with done := true, iters := l.iters + 1 }
  else if l.now ≥ grace then { l with done := true, killed := true, iters := l.iters + 1 }
  else { l with now := l.now + poll, iters := l.iters + 1 }

/-- Run the loop (`terminate_groups`, process.rs:495-513) against any
    behaviour of the processes. -/
def runLoop (grace poll : Nat) : L → List Bool → L
  | l, [] => l
  | l, o :: os => runLoop grace poll (step grace poll l o) os

/-- Proof-side: the loop's invariant. -/
structure LInv (grace poll : Nat) (l : L) : Prop where
  time : l.now < grace + poll
  running : l.done = false → l.now = l.iters * poll
  kill : l.killed = true → l.done = true

theorem linv_step (grace poll : Nat) (l : L) (o : Bool)
    (h : LInv grace poll l) : LInv grace poll (step grace poll l o) := by
  obtain ⟨h1, h2, h3⟩ := h
  unfold step
  constructor
  · grind
  · intro hd
    split at hd
    · simp_all
    · split at hd
      · simp at hd
      · split at hd
        · simp at hd
        · rename_i a b c
          simp only [a, b, c, Bool.false_eq_true, ite_false]
          have := h2 (by simpa using a)
          simp [this, Nat.add_mul]
  · grind

theorem linv_run (grace poll : Nat) (obs : List Bool) (l : L)
    (h : LInv grace poll l) : LInv grace poll (runLoop grace poll l obs) := by
  induction obs generalizing l with
  | nil => exact h
  | cons o os ih => exact ih _ (linv_step grace poll l o h)

/-- The loop never un-finishes. -/
theorem done_stable (grace poll : Nat) (obs : List Bool) (l : L) (h : l.done = true) :
    (runLoop grace poll l obs).done = true := by
  induction obs generalizing l with
  | nil => exact h
  | cons o os ih => exact ih _ (by simp [step, h])

theorem iters_run (grace poll : Nat) (obs : List Bool) (l : L)
    (h : (runLoop grace poll l obs).done = false) :
    (runLoop grace poll l obs).iters = l.iters + obs.length := by
  induction obs generalizing l with
  | nil => simp [runLoop]
  | cons o os ih =>
    have hl : (step grace poll l o).done = false := by
      cases hd : (step grace poll l o).done
      · rfl
      · have := done_stable grace poll os _ hd
        simp [runLoop] at h
        rw [this] at h
        exact absurd h (by simp)
    have := ih (step grace poll l o) (by simpa [runLoop] using h)
    simp only [runLoop, List.length_cons]
    rw [this]
    have : (step grace poll l o).iters = l.iters + 1 := by
      unfold step at hl ⊢
      grind
    omega

/-- **`grace_loop_bound`.** Whatever the processes do (`obs` is what each
    poll finds), `terminate_groups` has returned after at most
    `grace / poll + 2` iterations, at a time below `grace + poll` after its
    signal; and it returns only with nothing left alive or with `SIGKILL`
    sent. With `GRACE` = 2 s and `POLL` = 20 ms: within 2.02 s. -/
theorem grace_loop_bound (grace poll : Nat) (hp : 0 < poll) (obs : List Bool)
    (hlen : grace / poll + 2 ≤ obs.length) :
    (runLoop grace poll {} obs).done = true ∧
    (runLoop grace poll {} obs).now < grace + poll := by
  have inv := linv_run grace poll obs {} ⟨by simp; omega, by simp, by simp⟩
  refine ⟨?_, inv.time⟩
  cases hd : (runLoop grace poll {} obs).done
  · have hi := iters_run grace poll obs {} hd
    have hn := inv.running hd
    have ht := inv.time
    simp only [] at hi
    rw [hn, hi] at ht
    have h1 : (0 + obs.length) * poll ≥ (grace / poll + 2) * poll := by
      apply Nat.mul_le_mul_right
      omega
    have h2 : grace < (grace / poll + 1) * poll := by
      have := Nat.lt_div_mul_add hp (a := grace)
      rw [Nat.add_mul]
      simpa [Nat.mul_comm] using this
    have h3 : (grace / poll + 2) * poll = (grace / poll + 1) * poll + poll := by
      rw [show grace / poll + 2 = (grace / poll + 1) + 1 from rfl, Nat.add_mul]
      simp
    omega
  · rfl

end GraceLoop

end Bruh.Lifecycle.Process
