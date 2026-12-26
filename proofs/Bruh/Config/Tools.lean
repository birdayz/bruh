import Bruh.Config.Basic

/-!
# The tool registry: sources, catalog snapshots, exposure

Model of `crates/core/src/tool.rs:2428-2926` (`Inner`, `Definitions`,
`Registry`, `rebuild`, `advertisement`) and of the request boundary in
`crates/core/src/agent.rs:1992-2008, 2261` and
`crates/core/src/execution.rs:242, 660-668`.

Three parts:

* `Exposure`: the pure function from a snapshot to what the provider is told
  and what a direct call may reach.
* `Reg`: publication, revocation and selection of sources.
* `Loop`: one snapshot per model step.

Not modelled: executors themselves (`Arc<dyn Tool>`), schemas, the lazily
computed advertisement text (`advertised: OnceLock`, core/src/tool.rs:2249), built-in
reconfiguration (including the read cap, `BuiltinSettings`, core/src/tool.rs:2061-2073;
`Tool::configure`, core/src/tool.rs:2791-2811; assumed to keep names),
and the producers a child agent's registry mounts instead of copying their
tools (`inherited`, core/src/tool.rs:2433-2434, 2628-2646): for the one there is, see
`Bruh.Config.Mcp.Mounts`.
-/

namespace Bruh.Config.Tools

open Bruh.Config (upd upd_same upd_other)

/-! ## Exposure -/

/-- One catalog entry as `rebuild` sees it (core/src/tool.rs:2849-2872). -/
structure Entry where
  /-- `Tool::coordinator().is_some()` (core/src/tool.rs:1927): it can carry nested tools. -/
  coord : Bool
  /-- `Tool::supports_nested()` (core/src/tool.rs:1933). -/
  nestable : Bool
  /-- The publishing source asked for `Exposure::Nested` (core/src/tool.rs:2854, 2858). -/
  srcNested : Bool
  /-- The application policy is `DirectOnly(names)` and `names` does not list
  this tool (core/src/tool.rs:2864). -/
  policyNested : Bool

/-- Effective nested exposure (core/src/tool.rs:2863-2869). -/
def Entry.nested (e : Entry) : Bool :=
  (e.srcNested || e.policyNested) && !e.coord && e.nestable

/-- A coordinator that carries the nested tools: not nested itself
(core/src/tool.rs:2873-2877). -/
def Entry.carrier (e : Entry) : Bool := !e.nested && e.coord

/-- A snapshot's tools: named entries. Models `CatalogSnapshot.tools`
(core/src/tool.rs:2239). -/
abbrev Catalog := List (Nat × Entry)

/-- `!coordinators.is_empty()` (core/src/tool.rs:2245, 2309, 2345). -/
def carried (c : Catalog) : Bool := c.any (fun p => p.2.carrier)

/-- Whether the provider advertisement lists the entry (core/src/tool.rs:2890-2926):
`advertisement` returns every tool when nothing is carried or nothing is nested,
and otherwise the tools that are not nested. That is: an entry is left out
exactly when it is nested and some coordinator carries it. -/
def advertised (c : Catalog) (e : Entry) : Bool := !(carried c && e.nested)

/-- Whether a direct call reaches the entry. `Invocation::admit` refuses a
direct call exactly when `nested_only` answers (core/src/execution.rs:668; core/src/tool.rs:2344-2347:
`nested.contains(name) && !coordinators.is_empty()`). -/
def directCallable (c : Catalog) (e : Entry) : Bool := !(e.nested && carried c)

/-- **A coordinator is never nested**, whatever its source or the application
policy asks for (core/src/tool.rs:2861-2866). -/
theorem coordinator_never_nested (e : Entry) (h : e.coord = true) : e.nested = false := by
  simp [Entry.nested, h]

/-- **An executor that refuses nesting stays direct** (core/src/tool.rs:2866). -/
theorem non_nestable_never_nested (e : Entry) (h : e.nestable = false) : e.nested = false := by
  simp [Entry.nested, h]

/-- **What is advertised is what a direct call reaches**, and conversely: the
provider is never offered a tool whose direct call is refused, and no tool is
refused that was offered. -/
theorem advertised_iff_direct_callable (c : Catalog) (e : Entry) :
    advertised c e = directCallable c e := by
  simp [advertised, directCallable, Bool.and_comm]

/-- **The no-coordinator fallback**: with no carrier in the snapshot every tool
is advertised and directly callable. -/
theorem no_coordinator_fallback (c : Catalog) (h : carried c = false) (e : Entry) :
    advertised c e = true := by
  simp [advertised, h]

/-- A carrier is always advertised. -/
theorem carrier_advertised (c : Catalog) (e : Entry) (h : e.carrier = true) :
    advertised c e = true := by
  have hn : e.nested = false := by
    cases hn : e.nested with
    | false => rfl
    | true => simp [Entry.carrier, hn] at h
  simp [advertised, hn]

/-- **No tool is stranded.** Every tool of a snapshot is either advertised to
the provider, or nested under a coordinator that is itself in the snapshot and
advertised. Selection, source exposure and application policy cannot combine
into a catalog that hides a tool with nothing to reach it through. -/
theorem no_stranded_tool (c : Catalog) (p : Nat × Entry) (_hp : p ∈ c) :
    advertised c p.2 = true ∨
      (p.2.nested = true ∧ ∃ q, q ∈ c ∧ q.2.carrier = true ∧ advertised c q.2 = true) := by
  cases hadv : advertised c p.2 with
  | true => exact Or.inl rfl
  | false =>
    right
    have h : carried c = true ∧ p.2.nested = true := by
      simpa [advertised] using hadv
    refine ⟨h.2, ?_⟩
    have hc : c.any (fun q => q.2.carrier) = true := h.1
    obtain ⟨q, hq, hcar⟩ := List.any_eq_true.mp hc
    exact ⟨q, hq, hcar, carrier_advertised c q.2 hcar⟩

/-! ## Sources -/

/-- The registry's sources. Models `Inner` (core/src/tool.rs:2429-2444) without
exposure, which the previous section covers. A source's set is a set of names:
a `ToolSet` that repeats a name is refused before anything else
(`entries`, core/src/tool.rs:2746-2755), so it never reaches this state. -/
structure Reg where
  /-- `next_source` (core/src/tool.rs:2430). -/
  next : Nat
  /-- `sources` (core/src/tool.rs:2435): a live source and the names it publishes. -/
  src : Nat → Option (Nat → Bool)
  /-- `keep` (core/src/tool.rs:2438): the selection installed by `retain`. -/
  keep : Option (Nat → Bool)
  /-- `catalog.revision` (core/src/tool.rs:2238, 2879). -/
  revision : Nat

/-- Source `i` currently publishes name `n`: an entry of `sources`
(`core/src/tool.rs:2435`). -/
def Owns (r : Reg) (i n : Nat) : Prop := ∃ U, r.src i = some U ∧ U n = true

/-- `reject_collisions` passes (core/src/tool.rs:2813-2828): no source other than
`replacing` publishes a name of `T`. -/
def NoCollision (r : Reg) (replacing : Option Nat) (T : Nat → Bool) : Prop :=
  ∀ n, T n = true → ∀ j, replacing ≠ some j → ¬ Owns r j n

/-- The name is in the catalog `rebuild` produces (core/src/tool.rs:2849-2857): some
source publishes it and the selection, if any, keeps it. -/
def InCatalog (r : Reg) (n : Nat) : Prop :=
  (∃ i, Owns r i n) ∧ ∀ K, r.keep = some K → K n = true

/-- Registry operations that are accepted. A rejected operation
(`Rejected::DuplicateName`, `SourceClosed`, core/src/tool.rs:2000-2008) is the absence of
a transition: every check precedes the first mutation (core/src/tool.rs:2499-2509,
2559-2562). -/
inductive Step : Reg → Reg → Prop where
  /-- `Registry::register_set` (core/src/tool.rs:2558-2573). -/
  | register {r : Reg} (T : Nat → Bool) (h : NoCollision r none T) :
      Step r { r with next := r.next + 1, src := upd r.src r.next (some T), revision := r.revision + 1 }
  /-- `Definitions::set` (core/src/tool.rs:2498-2514). -/
  | set {r : Reg} (i : Nat) (T : Nat → Bool) {U : Nat → Bool} (hl : r.src i = some U)
      (h : NoCollision r (some i) T) :
      Step r { r with src := upd r.src i (some T), revision := r.revision + 1 }
  /-- `Definitions::close` on a live source (core/src/tool.rs:2465-2474). -/
  | close {r : Reg} (i : Nat) {U : Nat → Bool} (hl : r.src i = some U) :
      Step r { r with src := upd r.src i none, revision := r.revision + 1 }
  /-- `Registry::retain` (core/src/tool.rs:2695-2710). -/
  | retain {r : Reg} (K : Nat → Bool) :
      Step r { r with keep := some K, revision := r.revision + 1 }
  /-- `Registry::include_in_retain` (core/src/tool.rs:2717-2723). -/
  | includeName {r : Reg} (n : Nat) {K : Nat → Bool} (hk : r.keep = some K) :
      Step r { r with keep := some (fun x => K x || decide (x = n)), revision := r.revision + 1 }

/-- `Registry::new()` (core/src/tool.rs:2544-2546). -/
def empty : Reg := { next := 0, src := fun _ => none, keep := none, revision := 0 }

/-- Proof-side: states reachable from `empty`. -/
inductive Reachable : Reg → Prop where
  | init : Reachable empty
  | step {r r' : Reg} : Reachable r → Step r r' → Reachable r'

/-- Proof-side: the invariant. Source identifiers are fresh, and no name has two
owners. -/
structure Inv (r : Reg) : Prop where
  fresh : ∀ i, r.next ≤ i → r.src i = none
  unique : ∀ i j n, Owns r i n → Owns r j n → i = j

theorem owns_upd_same {r : Reg} {i n : Nat} {T : Nat → Bool} {o : Option (Nat → Bool)}
    (h : ∃ U, upd r.src i o i = some U ∧ U n = true) (ho : o = some T) : T n = true := by
  obtain ⟨U, hU, hn⟩ := h
  rw [upd_same, ho] at hU
  cases hU
  exact hn

theorem inv_step {r r' : Reg} (hi : Inv r) (hs : Step r r') : Inv r' := by
  cases hs with
  | register T h =>
    refine ⟨?_, ?_⟩
    · intro i hle
      have hle' : r.next + 1 ≤ i := hle
      show upd r.src r.next (some T) i = none
      rw [upd_other _ _ _ _ (by omega)]
      exact hi.fresh i (by omega)
    · intro i j n hio hjo
      have hio' : ∃ U, upd r.src r.next (some T) i = some U ∧ U n = true := hio
      have hjo' : ∃ U, upd r.src r.next (some T) j = some U ∧ U n = true := hjo
      by_cases hin : i = r.next
      · by_cases hjn : j = r.next
        · rw [hin, hjn]
        · exfalso
          subst hin
          have hT := owns_upd_same hio' rfl
          rw [upd_other _ _ _ _ hjn] at hjo'
          exact h n hT j (by intro e; cases e) hjo'
      · by_cases hjn : j = r.next
        · exfalso
          subst hjn
          have hT := owns_upd_same hjo' rfl
          rw [upd_other _ _ _ _ hin] at hio'
          exact h n hT i (by intro e; cases e) hio'
        · rw [upd_other _ _ _ _ hin] at hio'
          rw [upd_other _ _ _ _ hjn] at hjo'
          exact hi.unique i j n hio' hjo'
  | @set k T U hl h =>
    refine ⟨?_, ?_⟩
    · intro i hle
      have hle' : r.next ≤ i := hle
      show upd r.src k (some T) i = none
      have hne : i ≠ k := by
        intro e; subst e
        rw [hi.fresh i hle'] at hl; cases hl
      rw [upd_other _ _ _ _ hne]
      exact hi.fresh i hle'
    · intro i j n hio hjo
      have hio' : ∃ U, upd r.src k (some T) i = some U ∧ U n = true := hio
      have hjo' : ∃ U, upd r.src k (some T) j = some U ∧ U n = true := hjo
      by_cases hik : i = k
      · by_cases hjk : j = k
        · rw [hik, hjk]
        · exfalso
          subst hik
          have hT := owns_upd_same hio' rfl
          rw [upd_other _ _ _ _ hjk] at hjo'
          exact h n hT j (by intro e; cases e; exact hjk rfl) hjo'
      · by_cases hjk : j = k
        · exfalso
          subst hjk
          have hT := owns_upd_same hjo' rfl
          rw [upd_other _ _ _ _ hik] at hio'
          exact h n hT i (by intro e; cases e; exact hik rfl) hio'
        · rw [upd_other _ _ _ _ hik] at hio'
          rw [upd_other _ _ _ _ hjk] at hjo'
          exact hi.unique i j n hio' hjo'
  | @close k U hl =>
    refine ⟨?_, ?_⟩
    · intro i hle
      have hle' : r.next ≤ i := hle
      show upd r.src k none i = none
      by_cases hik : i = k
      · subst hik; exact upd_same _ _ _
      · rw [upd_other _ _ _ _ hik]; exact hi.fresh i hle'
    · intro i j n hio hjo
      have hio' : ∃ U, upd r.src k none i = some U ∧ U n = true := hio
      have hjo' : ∃ U, upd r.src k none j = some U ∧ U n = true := hjo
      by_cases hik : i = k
      · subst hik
        obtain ⟨U', hU', _⟩ := hio'
        rw [upd_same] at hU'; cases hU'
      · by_cases hjk : j = k
        · subst hjk
          obtain ⟨U', hU', _⟩ := hjo'
          rw [upd_same] at hU'; cases hU'
        · rw [upd_other _ _ _ _ hik] at hio'
          rw [upd_other _ _ _ _ hjk] at hjo'
          exact hi.unique i j n hio' hjo'
  | retain K => exact ⟨hi.fresh, hi.unique⟩
  | includeName n hk => exact ⟨hi.fresh, hi.unique⟩

theorem inv_of_reachable {r : Reg} (h : Reachable r) : Inv r := by
  induction h with
  | init =>
    refine ⟨fun _ _ => rfl, ?_⟩
    intro i j n hio _
    obtain ⟨U, hU, _⟩ := hio
    cases hU
  | step _ hs ih => exact inv_step ih hs

/-- **A model-visible name has exactly one owner.** However sources publish,
republish and close, no two live sources publish the same name, so a snapshot
maps each name to one definition and one executor (core/src/tool.rs:2813-2828). -/
theorem name_has_one_owner {r : Reg} (h : Reachable r) {i j n : Nat} (hi : Owns r i n)
    (hj : Owns r j n) : i = j :=
  (inv_of_reachable h).unique i j n hi hj

/-- **A closed source stays closed.** Once a source identifier that was handed
out has no set, no operation gives it one again: `set` on it is refused
(`SourceClosed`, core/src/tool.rs:2506-2508) and identifiers are never reused
(core/src/tool.rs:2561-2563). A stale `Definitions` clone cannot resurrect it. -/
theorem closed_source_stays_closed {r r' : Reg} (hs : Step r r') {i : Nat} (hlt : i < r.next)
    (hc : r.src i = none) : r'.src i = none := by
  cases hs with
  | register T h =>
    show upd r.src r.next (some T) i = none
    rw [upd_other _ _ _ _ (by omega)]; exact hc
  | @set k T U hl h =>
    show upd r.src k (some T) i = none
    have hne : i ≠ k := by
      intro e; subst e; rw [hc] at hl; cases hl
    rw [upd_other _ _ _ _ hne]; exact hc
  | @close k U hl =>
    show upd r.src k none i = none
    by_cases hik : i = k
    · subst hik; exact upd_same _ _ _
    · rw [upd_other _ _ _ _ hik]; exact hc
  | retain K => exact hc
  | includeName n hk => exact hc

/-- Source identifiers only grow. -/
theorem next_mono {r r' : Reg} (hs : Step r r') : r.next ≤ r'.next := by
  cases hs with
  | register T h => exact Nat.le_succ _
  | set i T hl h => exact Nat.le_refl _
  | close i hl => exact Nat.le_refl _
  | retain K => exact Nat.le_refl _
  | includeName n hk => exact Nat.le_refl _

/-- **Selection is persistent policy.** A name that the selection does not keep
is in no catalog, whatever is published afterwards: only `retain` and
`include_in_retain` change what is kept (core/src/tool.rs:2693-2694, 2856). -/
theorem selection_filters_every_publication {r : Reg} {K : Nat → Bool} (hk : r.keep = some K)
    {n : Nat} (hn : K n = false) : ¬ InCatalog r n := by
  intro h
  have := h.2 K hk
  rw [hn] at this; cases this

/-- Publishing or closing a source never changes the selection. -/
theorem publication_keeps_selection {r r' : Reg} (hs : Step r r')
    (hpub : r'.keep ≠ r.keep) : ∃ K, r'.keep = some K := by
  cases hs with
  | register T h => exact absurd rfl hpub
  | set i T hl h => exact absurd rfl hpub
  | close i hl => exact absurd rfl hpub
  | retain K => exact ⟨K, rfl⟩
  | includeName n hk => exact ⟨_, rfl⟩

/-! ## One snapshot per model step -/

/-- The agent loop's view of the registry during one model step. `C` is a whole
`CatalogSnapshot` value (core/src/tool.rs:2236-2250), which is immutable: `Arc`s of maps
that `rebuild` replaces rather than mutates (core/src/tool.rs:2878-2885). -/
structure Loop (C : Type) where
  /-- The registry's current catalog (`inner.catalog`, core/src/tool.rs:2443). -/
  live : C
  /-- The snapshot of the step in progress (`let catalog = self.tools.snapshot()`,
  core/src/agent.rs:1995), kept until its calls are settled (core/src/agent.rs:2261). -/
  pinned : Option C
  /-- Ghost: the catalog whose `specs()` went into the provider request
  (core/src/agent.rs:2005-2007). -/
  advertised : Option C
  /-- Ghost: the catalog the most recent call was routed through
  (`Invocation.catalog`, core/src/agent.rs:2645; core/src/execution.rs:660). -/
  routed : Option C

/-- Steps of the loop (`core/src/agent.rs:1995-2008`, `core/src/agent.rs:2261`)
and of everything that publishes concurrently. -/
inductive LStep {C : Type} : Loop C → Loop C → Prop where
  /-- Any source publishes, or the policy changes, at any time (core/src/tool.rs:2498, 2830). -/
  | publish {l : Loop C} (c : C) : LStep l { l with live := c }
  /-- The step takes its snapshot and builds the request from it (core/src/agent.rs:1995-2008). -/
  | begin {l : Loop C} (h : l.pinned = none) :
      LStep l { l with pinned := some l.live, advertised := some l.live, routed := none }
  /-- A call of the response, direct or nested, is routed (core/src/agent.rs:2316-2323, 2645). -/
  | call {l : Loop C} {c : C} (h : l.pinned = some c) : LStep l { l with routed := some c }
  /-- Every call is settled; the snapshot is dropped (core/src/agent.rs:2261-2262). -/
  | finish {l : Loop C} : LStep l { l with pinned := none, advertised := none, routed := none }

/-- Between steps, before `core/src/agent.rs:1995`: nothing pinned. -/
def LInit {C : Type} (l : Loop C) : Prop :=
  l.pinned = none ∧ l.advertised = none ∧ l.routed = none

/-- Proof-side: states reachable from an `LInit` state. -/
inductive LReachable {C : Type} : Loop C → Prop where
  | init {l : Loop C} : LInit l → LReachable l
  | step {l l' : Loop C} : LReachable l → LStep l l' → LReachable l'

/-- **Calls resolve against the catalog that was advertised.** Whatever is
published while a request is in flight, every call of that step is routed
through the very snapshot whose specs the provider was sent. -/
theorem calls_resolve_against_advertised {C : Type} {l : Loop C} (h : LReachable l) :
    l.advertised = l.pinned ∧ (∀ c, l.routed = some c → l.advertised = some c) := by
  induction h with
  | init hi =>
    refine ⟨by rw [hi.1, hi.2.1], ?_⟩
    intro c hc; rw [hi.2.2] at hc; cases hc
  | step _ hs ih =>
    cases hs with
    | publish c => exact ih
    | begin h => exact ⟨rfl, fun c hc => by cases hc⟩
    | @call c h =>
      refine ⟨ih.1, ?_⟩
      intro c' hc'
      have hc'' : some c = some c' := hc'
      cases hc''
      show _ = some c
      rw [ih.1]; exact h
    | finish => exact ⟨rfl, fun c hc => by cases hc⟩

/-- A publication during a step does not touch the step's snapshot. -/
theorem publication_leaves_snapshot {C : Type} {l : Loop C} (c : C) :
    ({ l with live := c } : Loop C).pinned = l.pinned := rfl

end Bruh.Config.Tools
