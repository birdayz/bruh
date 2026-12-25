/-
# Durable execution: the executor state machine

The journal fold of `Bruh.Durable.Fold`, driven by an executor that may exit at
any point. This is the Lean port of the parts of
`docs/rfcs/0035-durable-execution/DurableExecution.tla` that concern calls and
turns, with the transitions the code actually takes (see the report for the
places where the TLA+ model and the code differ).

Code modelled:

* `crates/core/src/agent.rs:3139-3192`  `Agent::commit_state` (commit, then install)
* `crates/core/src/agent.rs:2825-2934`  `Agent::accept_inbox`
* `crates/core/src/agent.rs:2023-2041`  the model step's commit
* `crates/core/src/agent.rs:2083-2271`  `Agent::run_calls`
* `crates/core/src/agent.rs:1428-1475`  `Agent::interrupt` / `repair_interrupt`
* `crates/core/src/agent.rs:1750-1764`, `agent.rs:3128-3136` the end of a turn
* `crates/core/src/agent.rs:716-775`    `Agent::recover`
* `crates/core/src/agent.rs:1073-1115`  `Agent::replay_ending`
* `crates/core/src/agent.rs:1121-1172`  `Agent::replay_continuing`
* `crates/core/src/durable.rs:216-224`  `Recover::of`
* `crates/core/src/tools/bash.rs:462-552` a supervised command and its spool
* `crates/core/src/spool.rs:248-259`    `spool::found`
-/
import Bruh.Durable.Fold

namespace Bruh.Durable

/-- Models `tool::Effect` (`crates/core/src/tool.rs:1109-1122`). -/
inductive Effect where
  | readOnly | idempotent | effectful | detached
  deriving DecidableEq, Repr

/-- What a supervised command's spool says (`spool::Found`, `crates/core/src/spool.rs:131-140`):
no spool, a live supervisor, a recorded exit, or neither (cut off). -/
inductive Spool where
  | none | running | exited | cutOff
  deriving DecidableEq, Repr

/-- What an executor holds in memory and loses when it exits.

* `att`: the agent is attached to a remote computer. "Attachment lives in the
  session's process. Nothing about it is persisted" (`docs/specs/computers.md`).
* `todo`: calls this executor still has to start: the calls a model step
  returned (`crates/core/src/agent.rs:2077`) or the calls recovery decided to run again
  (`Agent::recovering`, `crates/core/src/agent.rs:770`, `agent.rs:1712-1717`).
* `flying`: the group being run: its `CallsStarted` is committed, its results
  are not (`crates/core/src/agent.rs:2089-2166`).
* `launched`: the tool of this call was invoked by this executor.
* `ret`: the result the tool returned, in memory until the whole group has
  returned and its results are committed in order (`crates/core/src/agent.rs:2147-2166`). -/
structure Vol where
  alive : Bool
  att : Bool
  todo : Id → Bool
  flying : Id → Bool
  launched : Id → Bool
  ret : Id → Option Res

/-- Proof-side. No executor. -/
def Vol.dead : Vol := ⟨false, false, fun _ => false, fun _ => false, fun _ => false, fun _ => none⟩

/-- An executor that has just opened the journal. (`crates/core/src/agent.rs:778`). -/
def Vol.fresh : Vol := ⟨true, false, fun _ => false, fun _ => false, fun _ => false, fun _ => none⟩

/-- The world outside the journal: how often each call's effect was started
(`runs`), how many of those starts were on an attached computer (`remote`, a
ghost), and the spools of supervised commands (`<journal>.calls/<call id>/`). (`crates/core/src/spool.rs:81`). -/
structure World where
  runs : Id → Nat
  remote : Id → Nat
  spool : Id → Spool

/-- The whole state. `d` is the fold of `journal` (theorem `Reach.refines`):
every guard below that reads `d` reads the journal. (`crates/core/src/agent.rs:3139`). -/
structure St where
  journal : List Rec
  d : D
  v : Vol
  w : World

/-- Commit one atomic batch (`SessionWriter::append_records`; atomic by
`Journal.replay_whole_batches`), and with it the state it folds to. (`crates/core/src/session.rs:272`). -/
def St.commit (s : St) (b : List Rec) : St :=
  { s with journal := s.journal ++ b, d := s.d.run b }

/-- No call is unanswered: history is complete (`State::is_well_formed`,
`crates/core/src/state.rs:476-478`). -/
def D.noPending (d : D) : Prop := ∀ c, d.called c = true → d.answer c ≠ none

/-- The open calls recovery runs again: every one that `Recover::of`
(`crates/core/src/durable.rs:216-224`) does not answer as lost, by the effect class the catalog
reports when nothing is attached. -/
def rerun (eff : Bool → Id → Effect) (d : D) (c : Id) : Bool :=
  d.called c && (d.answer c).isNone && !(d.started c && decide (eff false c = .effectful))

/-- What an exit does to supervised commands: a hand-off leaves them running,
any other exit kills the running ones (their spools then show neither a live
supervisor nor an exit). (`crates/core/src/process.rs:163`). -/
def exitSpools (handoff : Bool) (sp : Id → Spool) (c : Id) : Spool :=
  if handoff = false ∧ sp c = .running then .cutOff else sp c

/-- Proof-side. The state before anything happened: an empty journal, a live executor. -/
def St.init : St :=
  ⟨[], D.init, Vol.fresh, ⟨fun _ => 0, fun _ => 0, fun _ => .none⟩⟩

/-- The transitions. `eff att c` is the effect class the catalog reports for
call `c` while the agent's attachment is `att` (`CatalogSnapshot::effect`,
`crates/core/src/tool.rs:2229-2233`; `Routed::effect`, `crates/computers/src/lib.rs:1453-1458`). -/
inductive Step (eff : Bool → Id → Effect) : St → St → Prop
  /-- Input is accepted at a boundary; the first commit that leaves rest carries
  `TurnStarted` in the same batch (`crates/core/src/agent.rs:3144-3166`). -/
  | accept (s : St) (ha : s.v.alive = true) (hp : s.d.noPending) :
      Step eff s (s.commit ((if s.d.working then [] else [.fact .turnStarted]) ++ [.user]))
  /-- The provider answered: its items are committed, and the calls it asked
  for are to be run (`crates/core/src/agent.rs:2023-2041`, `agent.rs:2077`). Call ids are new. -/
  | step (s : St) (cs : List Id) (ha : s.v.alive = true) (hw : s.d.working = true)
      (hp : s.d.noPending) (hm : s.d.mustAnswer = true)
      (hf : ∀ c, c ∈ cs → s.d.called c = false) :
      Step eff s { s.commit [.assistant cs] with v := { s.v with todo := fun c => cs.contains c } }
  /-- `CallsStarted` for a group is committed before any call of it runs
  (`crates/core/src/agent.rs:2089-2095`). -/
  | startGroup (s : St) (g : List Id) (ha : s.v.alive = true) (hne : g ≠ [])
      (hg : ∀ c, c ∈ g → s.v.todo c = true) (hf : ∀ c, s.v.flying c = false) :
      Step eff s { s.commit [.fact (.callsStarted g)] with
        v := { s.v with todo := fun c => s.v.todo c && !g.contains c, flying := fun c => g.contains c } }
  /-- A tool that runs inside bruh is invoked (`crates/core/src/agent.rs:2120-2145`). From here
  on its effect may have happened. -/
  | launch (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c ≠ .detached) :
      Step eff s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1),
                        remote := if s.v.att then upd s.w.remote c (s.w.remote c + 1) else s.w.remote } }
  /-- A supervised command with no spool is started: bruh creates the spool
  first (`Spool::prepare`, `crates/core/src/tools/bash.rs:490-493`), then the supervisor. -/
  | spawn (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c = .detached)
      (hs : s.w.spool c = .none) :
      Step eff s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1), spool := upd s.w.spool c .running } }
  /-- A supervised command whose spool shows a live supervisor or a recorded
  exit is adopted, not started (`crates/core/src/tools/bash.rs:516-551`). -/
  | reattach (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c = .detached)
      (hs : s.w.spool c = .running ∨ s.w.spool c = .exited) :
      Step eff s { s with v := { s.v with launched := upd s.v.launched c true } }
  /-- A supervised command whose spool has neither is reported cut off, and is
  not started (`crates/core/src/tools/bash.rs:502-503`, `bash.rs:930-938`). -/
  | foundCutOff (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (he : eff s.v.att c = .detached)
      (hs : s.w.spool c = .cutOff) :
      Step eff s { s with
        v := { s.v with launched := upd s.v.launched c true, ret := upd s.v.ret c (some .cutOff) } }
  /-- A supervised command ends and records its exit (`supervised_script`,
  `crates/core/src/tools/bash.rs:894-901`). It needs no executor. -/
  | procExit (s : St) (c : Id) (hs : s.w.spool c = .running) :
      Step eff s { s with w := { s.w with spool := upd s.w.spool c .exited } }
  /-- A tool returns; a supervised one only once its exit is recorded. -/
  | ret (s : St) (c : Id) (ha : s.v.alive = true) (hl : s.v.launched c = true)
      (hr : s.v.ret c = none) (hd : eff s.v.att c = .detached → s.w.spool c = .exited) :
      Step eff s { s with v := { s.v with ret := upd s.v.ret c (some .real) } }
  /-- Once every call of the group has returned, each result is committed in
  its own batch (`crates/core/src/agent.rs:2147-2223`). -/
  | commitResult (s : St) (c : Id) (k : Res) (ha : s.v.alive = true)
      (hf : s.v.flying c = true) (hall : ∀ x, s.v.flying x = true → s.v.ret x ≠ none)
      (hr : s.v.ret c = some k) :
      Step eff s { s.commit [.results [c] k] with
        v := { s.v with flying := upd s.v.flying c false, launched := upd s.v.launched c false,
                        ret := upd s.v.ret c none } }
  /-- The spool of a call whose result is journaled is removed
  (`spool::collect`, `crates/core/src/agent.rs:2258-2266`). -/
  | collect (s : St) (c : Id) (ha : s.v.alive = true) (hr : s.d.answer c ≠ none) :
      Step eff s { s with w := { s.w with spool := upd s.w.spool c .none } }
  /-- The model answered and nothing is queued: the turn ends
  (`crates/core/src/agent.rs:1750-1764`, `agent.rs:3128-3136`). -/
  | endTurn (s : St) (ha : s.v.alive = true) (hw : s.d.working = true) (hp : s.d.noPending)
      (hm : s.d.mustAnswer = false) :
      Step eff s (s.commit [.fact (.turnEnded .done)])
  /-- A stop (or a failure): every open call is answered and the turn ends, in
  one batch (`repair_interrupt`, `crates/core/src/agent.rs:1451-1475`). -/
  | stop (s : St) (ids : List Id) (o : Outcome) (ha : s.v.alive = true) (hw : s.d.working = true)
      (hi : ∀ c, c ∈ ids ↔ (s.d.called c = true ∧ s.d.answer c = none)) :
      Step eff s { s.commit [.results ids .interrupted, .fact (.turnEnded o)] with
        v := { s.v with todo := fun _ => false, flying := fun _ => false,
                        launched := fun _ => false, ret := fun _ => none } }
  /-- The executor exits: crash, kill, quit, upgrade. Memory is gone. A
  supervised command survives a hand-off (`process::suspend_detached`, only the
  daemon); any other exit kills it through the reaper, unless the reaper died
  too (`docs/specs/lifecycle.md`), which `handoff` also covers. -/
  | crash (s : St) (handoff : Bool) (ha : s.v.alive = true) :
      Step eff s { s with v := Vol.dead, w := { s.w with spool := exitSpools handoff s.w.spool } }
  /-- Recovery of a journal with no running turn (`crates/core/src/agent.rs:719-726`). -/
  | recoverIdle (s : St) (ha : s.v.alive = false) (hw : s.d.working = false) :
      Step eff s { s with v := Vol.fresh }
  /-- Recovery gives up: too many resumes without progress (`crates/core/src/agent.rs:727-750`). -/
  | recoverFail (s : St) (ids : List Id) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : maxAttempts ≤ s.d.attempts)
      (hi : ∀ c, c ∈ ids ↔ (s.d.called c = true ∧ s.d.answer c = none)) :
      Step eff s { s.commit [.results ids .interrupted, .fact (.turnEnded .failed)] with v := Vol.fresh }
  /-- Recovery finds the model had answered: only the end of the turn was lost
  (`crates/core/src/agent.rs:1161-1166`). -/
  | recoverEnd (s : St) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : s.d.attempts < maxAttempts) (hp : s.d.noPending) (hm : s.d.mustAnswer = false) :
      Step eff s { s.commit [.fact (.turnEnded .done)] with v := Vol.fresh }
  /-- Recovery continues the turn (`replay_continuing`, `crates/core/src/agent.rs:1121-1172`):
  a started effectful call is answered lost, every other open call is to run
  again, and the attempt is recorded in the same batch. The effect class is
  the catalog's at recovery, when nothing is attached. -/
  | recoverContinue (s : St) (lost : List Id) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : s.d.attempts < maxAttempts)
      (hc : ¬ (s.d.noPending ∧ s.d.mustAnswer = false))
      (hl : ∀ c, c ∈ lost ↔ (s.d.called c = true ∧ s.d.answer c = none ∧ s.d.started c = true
                              ∧ eff false c = .effectful)) :
      Step eff s { s.commit [.fact (.resumed (s.d.attempts + 1)), .results lost .lost] with
        v := { Vol.fresh with todo := rerun eff s.d } }
  /-- The agent attaches or detaches a computer (`compute.attach`), between
  groups. -/
  | attach (s : St) (b : Bool) (ha : s.v.alive = true) (hf : ∀ c, s.v.flying c = false) :
      Step eff s { s with v := { s.v with att := b } }

/-- Proof-side. The states an execution can reach. -/
inductive Reach (eff : Bool → Id → Effect) : St → Prop
  | init : Reach eff St.init
  | step {s s' : St} : Reach eff s → Step eff s s' → Reach eff s'

/-- **The journal is the state.** In every reachable state the durable state
the transitions read is the fold of the journal. -/
theorem Reach.refines {eff : Bool → Id → Effect} {s : St} (h : Reach eff s) :
    s.d = fold s.journal := by
  induction h with
  | init => rfl
  | step _ st ih =>
    cases st <;> simp [St.commit, fold_append, ih]

end Bruh.Durable
