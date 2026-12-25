/-!
# Reconciling provider instances

Model of `LiveProviders::follow`
(`crates/cli/src/configuration/providers/live.rs:123-168`): the process's one
provider reconciler, which follows the `providers` section of the hub.

```rust
loop {
    let next = updates.borrow_and_update().value.clone();
    let applied = self.applied.current();
    if next.providers == applied.providers { failed = None; }
    else if failed.as_ref() != Some(&next.providers) {
        let result = /* build `next` on the blocking pool, 30 s deadline */;
        match result {
            Ok(staged) => { self.publish(staged); failed = None; }
            Err(error) => { notice(..); failed = Some(next.providers.clone()); }
        }
    }
    if updates.changed().await.is_err() { break; }
}
```

`V` is the value of the `providers` section. Unlike a managed section
(`Bruh.Config.Runtime`, `config/src/runtime.rs:209-218`), `publish` is not preceded by a
check against the hub's current snapshot.
-/

namespace Bruh.Config.Providers

/-- The reconciler's view of itself and of the hub
(`cli/src/configuration/providers/live.rs:44-54`, locals at
`cli/src/configuration/providers/live.rs:129-130`). -/
structure State (V : Type) where
  /-- The `providers` section of the hub's current snapshot. -/
  hub : V
  /-- The task has taken the watch's current value (`borrow_and_update`,
  cli/src/configuration/providers/live.rs:132) and nothing was accepted since. -/
  seen : Bool
  /-- `AppliedConfig` and the registry built from it (cli/src/configuration/providers/live.rs:26-36, 114-118). -/
  applied : V
  /-- The candidate under construction (cli/src/configuration/providers/live.rs:137-146). -/
  building : Option V
  /-- `failed` (cli/src/configuration/providers/live.rs:130): settings whose construction failed. -/
  failed : Option V

variable {V : Type}

/-- One pass of the loop in `follow`
(`cli/src/configuration/providers/live.rs:131-165`), split at its await, and the
hub accepting a snapshot. -/
inductive Step : State V → State V → Prop where
  /-- The hub accepts a snapshot whose `providers` section is `v`. -/
  | accept {s : State V} (v : V) : Step s { s with hub := v, seen := false }
  /-- The section is what is applied: clear a remembered failure (cli/src/configuration/providers/live.rs:134-135). -/
  | observeSame {s : State V} (hb : s.building = none) (hs : s.seen = false)
      (h : s.hub = s.applied) : Step s { s with seen := true, failed := none }
  /-- The section is the one that failed: do not retry (cli/src/configuration/providers/live.rs:136). -/
  | observeFailed {s : State V} (hb : s.building = none) (hs : s.seen = false)
      (h1 : s.hub ≠ s.applied) (h2 : s.failed = some s.hub) : Step s { s with seen := true }
  /-- Otherwise build it (cli/src/configuration/providers/live.rs:137-146). -/
  | observeBuild {s : State V} (hb : s.building = none) (hs : s.seen = false)
      (h1 : s.hub ≠ s.applied) (h2 : s.failed ≠ some s.hub) :
      Step s { s with seen := true, building := some s.hub }
  /-- The build succeeded: publish it, whatever the hub holds now (cli/src/configuration/providers/live.rs:150-152). -/
  | built {s : State V} {v : V} (hb : s.building = some v) :
      Step s { s with applied := v, building := none, failed := none }
  /-- The build failed, panicked or timed out: remember it (cli/src/configuration/providers/live.rs:154-159). -/
  | buildFailed {s : State V} {v : V} (hb : s.building = some v) :
      Step s { s with building := none, failed := some v }

/-- `LiveProviders::start` built the startup section
(`cli/src/configuration/providers/live.rs:58-79`); `follow` has not looked at the
hub yet. -/
structure Init (s : State V) : Prop where
  seen0 : s.seen = false
  building0 : s.building = none
  failed0 : s.failed = none

/-- Proof-side: states reachable from an `Init` state. -/
inductive Reachable : State V → Prop where
  | init {s : State V} : Init s → Reachable s
  | step {s s' : State V} : Reachable s → Step s s' → Reachable s'

theorem inv {s : State V} (h : Reachable s) :
    (s.seen = true → ∀ v, s.building = some v → v = s.hub) ∧
      (s.seen = true → s.building = none → s.applied = s.hub ∨ s.failed = some s.hub) := by
  induction h with
  | init hi =>
    refine ⟨?_, ?_⟩
    · intro hs; rw [hi.seen0] at hs; cases hs
    · intro hs; rw [hi.seen0] at hs; cases hs
  | @step s s' _ hs ih =>
    cases hs with
    | accept v =>
      refine ⟨?_, ?_⟩
      · intro h; cases h
      · intro h; cases h
    | observeSame hb hsn h =>
      refine ⟨?_, ?_⟩
      · intro _ v hv
        have hv' : s.building = some v := hv
        rw [hb] at hv'; cases hv'
      · intro _ _; exact Or.inl h.symm
    | observeFailed hb hsn h1 h2 =>
      refine ⟨?_, ?_⟩
      · intro _ v hv
        have hv' : s.building = some v := hv
        rw [hb] at hv'; cases hv'
      · intro _ _; exact Or.inr h2
    | observeBuild hb hsn h1 h2 =>
      refine ⟨?_, ?_⟩
      · intro _ v hv
        have hv' : some s.hub = some v := hv
        cases hv'; rfl
      · intro _ hn
        have hn' : some s.hub = (none : Option V) := hn
        cases hn'
    | @built v hb =>
      refine ⟨?_, ?_⟩
      · intro _ v' hv'; cases hv'
      · intro hsn _
        have hsn' : s.seen = true := hsn
        exact Or.inl (ih.1 hsn' v hb)
    | @buildFailed v hb =>
      refine ⟨?_, ?_⟩
      · intro _ v' hv'; cases hv'
      · intro hsn _
        have hsn' : s.seen = true := hsn
        right
        show some v = some s.hub
        rw [ih.1 hsn' v hb]

/-- **The registry converges.** Once the task has observed the hub's current
section and nothing is being built, the applied section is the hub's, or these
very settings failed and the previous instances remain. -/
theorem quiescent_converged {s : State V} (h : Reachable s) (hs : s.seen = true)
    (hb : s.building = none) : s.applied = s.hub ∨ s.failed = some s.hub :=
  (inv h).2 hs hb

/-- **A failed build keeps the active instances** (cli/src/configuration/providers/live.rs:154-159). -/
theorem failed_build_keeps_applied {s s' : State V} (hs : Step s s')
    (hf : s'.failed ≠ none) (hch : s'.failed ≠ s.failed) : s'.applied = s.applied := by
  cases hs with
  | accept v => rfl
  | observeSame _ _ _ => rfl
  | observeFailed _ _ _ _ => rfl
  | observeBuild _ _ _ _ => rfl
  | built _ => exact absurd rfl hf
  | buildFailed _ => rfl

/-- **Refuted for providers: "a superseded candidate is never published".** A
build that the hub has overtaken is published all the same; the registry then
holds a section that is not the latest accepted one until the next build
completes. Trace over `Nat`: applied `0`; accept `1`; observe (build `1`);
accept `2`; built. Reproduction against the code:
`audit/config/repro/in-crate/cli_daemon_tests_providers.rs`. -/
theorem superseded_build_is_published :
    ∃ s s' : State Nat, Reachable s ∧ Step s s' ∧ s'.applied ≠ s.applied ∧ s'.applied ≠ s'.hub := by
  let s0 : State Nat := { hub := 0, seen := false, applied := 0, building := none, failed := none }
  have r0 : Reachable s0 := Reachable.init ⟨rfl, rfl, rfl⟩
  have r1 := Reachable.step r0 (Step.accept (s := s0) 1)
  have r2 := Reachable.step r1 (Step.observeBuild rfl rfl (by decide) (by decide))
  have r3 := Reachable.step r2 (Step.accept 2)
  exact ⟨_, _, r3, Step.built (v := 1) rfl, by decide, by decide⟩

end Bruh.Config.Providers
