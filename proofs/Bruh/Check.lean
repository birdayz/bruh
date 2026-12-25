/-
# Bruh.Check: what the proofs rest on

Imports every area and walks every declaration of the `Bruh.*` modules. Building this module
fails when one of them depends on an axiom other than the three Lean's own library uses:
`propext`, `Classical.choice` and `Quot.sound`. A `sorry` is the axiom `sorryAx`, and
`native_decide` adds an axiom per use, so both fail here, as does an `axiom` of our own.

`#print axioms` on a list of theorems checks the theorems somebody listed. This checks all of
them. A new area is imported here; `proofs/citations.py check` refuses a module under `Bruh/`
that this file does not reach.
-/
import Lean
import Bruh.Config
import Bruh.Durable
import Bruh.Lifecycle
import Bruh.Loop

open Lean Elab Command

namespace Bruh.Check

/-- Proof-side: the axioms a declaration may depend on. -/
def standard : List Name := [``propext, ``Classical.choice, ``Quot.sound]

/-- Proof-side: the axioms outside `standard` that `name` depends on. The state remembers every
    constant already walked, so one check walks each constant once. -/
partial def foreign (env : Environment) (name : Name) :
    StateM (Std.HashMap Name (Array Name)) (Array Name) := do
  if let some known := (← get)[name]? then
    return known
  -- Entered before its dependencies: an `unsafe` or `partial` definition may refer to itself.
  modify (·.insert name #[])
  let some info := env.find? name | return #[]
  let mut found : Array Name := #[]
  if info matches .axiomInfo _ then
    unless standard.contains name do
      found := found.push name
  for used in info.getUsedConstantsAsSet.toList do
    for ax in ← foreign env used do
      unless found.contains ax do
        found := found.push ax
  modify (·.insert name found)
  return found

/-- Proof-side: fails unless every declaration of the `Bruh.*` modules rests on `standard`. -/
elab "#bruh_axioms" : command => do
  let env ← getEnv
  let modules := env.header.moduleNames
  let declared : Array Name := env.constants.fold (init := #[]) fun acc name _ =>
    match env.getModuleIdxFor? name with
    | some idx => if (`Bruh).isPrefixOf modules[idx.toNat]! then acc.push name else acc
    | none => acc
  let walk : StateM (Std.HashMap Name (Array Name)) (Array (Name × Array Name)) :=
    declared.foldlM (init := #[]) fun bad name => do
      let found ← foreign env name
      return if found.isEmpty then bad else bad.push (name, found)
  let bad := (walk.run' {}).run.qsort fun a b => a.1.toString < b.1.toString
  unless bad.isEmpty do
    -- The declarations somebody wrote; the auxiliary ones Lean made for them only if alone.
    let written := bad.filter fun (name, _) => !(privateToUserName name).isInternalDetail
    let lines := (if written.isEmpty then bad else written).toList.map fun (name, found) =>
      m!"{privateToUserName name}: {found}"
    throwError "{bad.size} of {declared.size} declarations depend on an axiom other than \
      {standard}:{indentD (MessageData.joinSep lines Format.line)}"
  logInfo m!"{declared.size} declarations of the Bruh modules depend on no axiom other than \
    {standard}"

#bruh_axioms

end Bruh.Check
