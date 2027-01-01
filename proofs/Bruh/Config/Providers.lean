/-!
# Reconciling provider instances

Model of `LiveProviders::follow`
(`crates/cli/src/configuration/providers/live.rs:138-191`): the process's one
provider reconciler, which follows the `providers` section of the hub.

```rust
loop {
    let section = updates.borrow_and_update().value.clone();
    let (next, pending) = self.effective(&section); /* report pending moves */
    let applied = self.applied.current();
    if next.providers == applied.providers { failed = None; }
    else if failed.as_ref() != Some(&next.providers) {
        let result = /* build `next` on the blocking pool, 30 s deadline */;
        match result {
            Ok(staged) => {
                let retired = config.with_current(|latest| {
                    let (latest, _) = self.effective(&latest.value);
                    if latest.providers != staged.config.providers {
                        return Err(staged);
                    }
                    Ok(self.publish(staged))
                });
                drop(retired);
                failed = None;
            }
            Err(error) => { notice(..); failed = Some(next.providers.clone()); }
        }
    }
    /* until `updates.changed()`, or a pass is asked for */
}
```

`V` is the effective `providers` section, not the snapshot revision. Both reads
include stored keys and hold back pending server moves (docs/specs/setup.md).
The pinned loop cites the comparison and publication steps; how a section is
computed is outside this model. Setup installing a local key decision is an
`accept` too: it changes that value and asks for a pass. An
unrelated edit need not invalidate a build. The check and the swap are one
step with respect to acceptance: `ConfigHandle::with_current` takes the same
lock as the hub's update (`config/src/hub.rs:173-175, 418-429`). Readers of the
separate settings, bindings and registry are outside this model.
-/

namespace Bruh.Config.Providers

/-- The reconciler's view of itself and of the hub
(`cli/src/configuration/providers/live.rs:44-56`, locals at
`cli/src/configuration/providers/live.rs:144-145`). -/
structure State (V : Type) where
  /-- The effective `providers` section of the hub's current snapshot. -/
  hub : V
  /-- The task has taken the watch's current value (`borrow_and_update`,
  cli/src/configuration/providers/live.rs:147) and nothing was accepted since. -/
  seen : Bool
  /-- `AppliedConfig` and the registry built from it (cli/src/configuration/providers/live.rs:26-36, 124-133). -/
  applied : V
  /-- The candidate under construction (cli/src/configuration/providers/live.rs:152-161). -/
  building : Option V
  /-- `failed` (cli/src/configuration/providers/live.rs:145): settings whose construction failed. -/
  failed : Option V

variable {V : Type}

/-- One pass of the loop in `follow`
(`cli/src/configuration/providers/live.rs:146-188`), split at its await, and the
hub accepting a snapshot. -/
inductive Step : State V → State V → Prop where
  /-- The hub accepts a snapshot whose `providers` section is `v`. -/
  | accept {s : State V} (v : V) : Step s { s with hub := v, seen := false }
  /-- The section is what is applied: clear a remembered failure (cli/src/configuration/providers/live.rs:149-150). -/
  | observeSame {s : State V} (hb : s.building = none) (hs : s.seen = false)
      (h : s.hub = s.applied) : Step s { s with seen := true, failed := none }
  /-- The section is the one that failed: do not retry (cli/src/configuration/providers/live.rs:151). -/
  | observeFailed {s : State V} (hb : s.building = none) (hs : s.seen = false)
      (h1 : s.hub ≠ s.applied) (h2 : s.failed = some s.hub) : Step s { s with seen := true }
  /-- Otherwise build it (cli/src/configuration/providers/live.rs:152-161). -/
  | observeBuild {s : State V} (hb : s.building = none) (hs : s.seen = false)
      (h1 : s.hub ≠ s.applied) (h2 : s.failed ≠ some s.hub) :
      Step s { s with seen := true, building := some s.hub }
  /-- Publish a successful build only under the hub's acceptance lock and only
  for the current section (`cli/src/configuration/providers/live.rs:167-176`). -/
  | built {s : State V} {v : V} (hb : s.building = some v) (hc : v = s.hub) :
      Step s { s with applied := v, building := none, failed := none }
  /-- A newer section won the lock. Discard the candidate and clear any old
  failure (`cli/src/configuration/providers/live.rs:168-175`). -/
  | superseded {s : State V} {v : V} (hb : s.building = some v) (hc : v ≠ s.hub) :
      Step s { s with building := none, failed := none }
  /-- The build failed, panicked or timed out: remember it (cli/src/configuration/providers/live.rs:177-182). -/
  | buildFailed {s : State V} {v : V} (hb : s.building = some v) :
      Step s { s with building := none, failed := some v }

/-- `LiveProviders::start` built the startup section
(`cli/src/configuration/providers/live.rs:60-83`); `follow` has not looked at the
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
    | built _ hc =>
      refine ⟨?_, ?_⟩
      · intro _ _ hv; cases hv
      · intro _ _; exact Or.inl hc
    | @superseded v hb hc =>
      refine ⟨?_, ?_⟩
      · intro _ _ hv; cases hv
      · intro hsn _; exact absurd (ih.1 hsn v hb) hc
    | @buildFailed v hb =>
      refine ⟨?_, ?_⟩
      · intro _ v' hv'; cases hv'
      · intro hsn _
        have hsn' : s.seen = true := hsn
        right
        show some v = some s.hub
        rw [ih.1 hsn' v hb]

/-- **The registry converges.** Once the task has observed the current effective
section and nothing is being built, that section is applied, or these
very settings failed and the previous instances remain. -/
theorem quiescent_converged {s : State V} (h : Reachable s) (hs : s.seen = true)
    (hb : s.building = none) : s.applied = s.hub ∨ s.failed = some s.hub :=
  (inv h).2 hs hb

/-- **A failed build keeps the active instances** (cli/src/configuration/providers/live.rs:177-182). -/
theorem failed_build_keeps_applied {s s' : State V} (hs : Step s s')
    (hf : s'.failed ≠ none) (hch : s'.failed ≠ s.failed) : s'.applied = s.applied := by
  cases hs with
  | accept v => rfl
  | observeSame _ _ _ => rfl
  | observeFailed _ _ _ _ => rfl
  | observeBuild _ _ _ _ => rfl
  | built _ _ => exact absurd rfl hf
  | superseded _ _ => rfl
  | buildFailed _ => rfl

/-- **A superseded candidate is never published.** Every change of the active
section installs the build in flight, and that section is still current at the
swap. A later acceptance may of course leave the registry behind again. -/
theorem publish_only_current {s s' : State V} (hs : Step s s') (h : s'.applied ≠ s.applied) :
    s.building = some s'.applied ∧ s'.applied = s'.hub := by
  cases hs with
  | built hb hc => exact ⟨hb, hc⟩
  | _ => exact absurd rfl h

end Bruh.Config.Providers
