/-
# Durable execution: the executor state machine

The journal fold of `Bruh.Durable.Fold`, driven by an executor that may exit at
any point. This is the Lean port of the parts of
`docs/rfcs/0035-durable-execution/DurableExecution.tla` that concern calls and
turns, with the transitions the code takes.

The model is of the code *with the fixes for #96 and #97*: where an agent's
calls run is journaled (`Fact::Attached`), recovery restores it, and a rerun's
`CallsStarted` is not progress. The model of the code before those fixes, with
the two counterexamples, is at commit `860010b7` of this branch.

Code modelled:

* `crates/core/src/agent.rs` `Agent::commit_state` (commit, then install; the
  `Attached` fact when the routed tools report another target)
* `crates/core/src/agent.rs` `Agent::accept_inbox`, the model step's commit,
  `Agent::run_calls`, `Agent::interrupt`, the end of a turn
* `crates/core/src/agent.rs` `Agent::recover`, `replay_ending`,
  `replay_continuing`, `install_replayed` (restores the attachment)
* `crates/core/src/durable.rs` `Recover::of(started, effect, spooled)`
* `crates/computers/src/lib.rs` `Routed::{target, effect, run}`,
  `Tool::restore_attachment`
* `crates/core/src/tools/bash.rs` a supervised command and its spool
* `crates/core/src/spool.rs` `spool::found`

(Line numbers are omitted here until the fixes are merged; the pre-fix model
cites `origin/main` at `05f323f7` line by line.)
-/
import Bruh.Durable.Fold

namespace Bruh.Durable

/-- Models `tool::Effect` (`crates/core/src/tool.rs`). -/
inductive Effect where
  | readOnly | idempotent | effectful | detached
  deriving DecidableEq, Repr

/-- What a supervised command's spool says (`spool::Found`): no spool, a live
supervisor, a recorded exit, or neither (cut off). -/
inductive Spool where
  | none | running | exited | cutOff
  deriving DecidableEq, Repr

/-- What is fixed about each call's tool.

* `routed`: it is a machine tool that runs on the agent's computer (`bash`,
  `read`, `write`, `edit`: `Routed`, `crates/computers/src/lib.rs`).
* `loc`: the tool's own effect class, the one it has on the controller
  (`Tool::effect` of the local tool).
* `attaches`: the call can change the agent's attachment (`compute.attach` and
  `compute.detach` run inside `script`). -/
structure Tools where
  routed : Id → Bool
  loc : Id → Effect
  attaches : Id → Bool

/-- A call that can attach is a script: effectful, and not a machine tool. -/
def Tools.WF (T : Tools) : Prop :=
  ∀ c, T.attaches c = true → T.loc c = .effectful ∧ T.routed c = false

/-- The effect class the catalog reports for a call when the agent's target is
`remote` (`Routed::effect`): a machine tool on a computer is effectful, connected
or not; anything else has its own class. -/
def effOf (T : Tools) (remote : Bool) (c : Id) : Effect :=
  if T.routed c = true ∧ remote = true then .effectful else T.loc c

/-- What an executor holds in memory and loses when it exits.

* `att`: the target the agent's routed tools report is a computer, not `local`.
* `conn`: that computer is connected. A restored attachment is not
  (`Tool::restore_attachment`: "attached, not connected; never connects").
* `own`: this executor's attachment was set by the agent itself, by attaching
  or detaching since the journal was opened (a ghost).
* `fresh`: the group last started here consists of calls that had not started
  before (a ghost).
* `todo`: calls this executor still has to start: the calls a model step
  returned, or the calls recovery decided to run again (`Agent::recovering`).
* `flying`: the group being run: its `CallsStarted` is committed, its results
  are not.
* `launched`: the tool of this call was invoked by this executor; `sup`: as a
  supervised local command.
* `ret`: the result the tool returned, in memory until the whole group has
  returned and its results are committed in order. -/
structure Vol where
  alive : Bool
  att : Bool
  conn : Bool
  own : Bool
  fresh : Bool
  todo : Id → Bool
  flying : Id → Bool
  launched : Id → Bool
  sup : Id → Bool
  ret : Id → Option Res

/-- No executor. -/
def Vol.dead : Vol :=
  ⟨false, false, false, false, false, fun _ => false, fun _ => false, fun _ => false,
    fun _ => false, fun _ => none⟩

/-- An executor that has just opened a journal recording `remote` as the
agent's target: attached there if so, never connected (`install_replayed`). -/
def Vol.restored (remote : Bool) : Vol :=
  ⟨true, remote, false, false, false, fun _ => false, fun _ => false, fun _ => false,
    fun _ => false, fun _ => none⟩

/-- The world outside the journal: how often each call's effect was started
(`runs`), how many of those starts were on the attached computer (`remote`) and
how many were starts of a machine tool on the controller (`here`), whether the
agent's target changed while the call was in flight (`moved`, a ghost), and the
spools of supervised commands (`<journal>.calls/<call id>/`). -/
structure World where
  runs : Id → Nat
  remote : Id → Nat
  here : Id → Nat
  moved : Id → Bool
  spool : Id → Spool

/-- The whole state. `d` is the fold of `journal` (theorem `Reach.refines`):
every guard below that reads `d` reads the journal. -/
structure St where
  journal : List Rec
  d : D
  v : Vol
  w : World

/-- Commit one atomic batch (`SessionWriter::append_records`; atomic by
`Journal.replay_whole_batches`), and with it the state it folds to. This is
`commit_replayed`: what recovery uses. -/
def St.commit (s : St) (b : List Rec) : St :=
  { s with journal := s.journal ++ b, d := s.d.run b }

/-- The fact `commit_state` adds to a batch when the agent's routed tools
report another target than the journal last recorded. -/
def targetFact (s : St) : List Rec :=
  if s.v.att = s.d.computer then [] else [.fact (.attached s.v.att)]

/-- Commit a batch through `Agent::commit_state`: the batch, preceded by the
`Attached` fact when the target changed. -/
def St.commitT (s : St) (b : List Rec) : St := s.commit (targetFact s ++ b)

theorem St.commitT_d (s : St) (b : List Rec) :
    (s.commitT b).d = ({ s.d with computer := s.v.att } : D).run b := by
  unfold St.commitT St.commit targetFact
  by_cases h : s.v.att = s.d.computer
  · simp only [h, ↓reduceIte, List.nil_append]
  · simp only [h, ↓reduceIte, D.run, List.foldl_append, List.foldl, D.apply]

@[simp] theorem St.commitT_v (s : St) (b : List Rec) : (s.commitT b).v = s.v := rfl

@[simp] theorem St.commitT_w (s : St) (b : List Rec) : (s.commitT b).w = s.w := rfl

/-- No call is unanswered: history is complete (`State::is_well_formed`). -/
def D.noPending (d : D) : Prop := ∀ c, d.called c = true → d.answer c ≠ none

/-- Models `Recover::of(started, effect, spooled) == Lost` for an open call,
with the effect class the catalog reports on the restored target: a started
effectful call, or a started supervised command whose spool is not there. -/
def lostNow (T : Tools) (d : D) (sp : Id → Spool) (c : Id) : Bool :=
  d.started c && (decide (effOf T d.computer c = .effectful)
    || (decide (effOf T d.computer c = .detached) && decide (sp c = .none)))

/-- The open calls recovery runs again: every one `Recover::of` does not answer
as lost. -/
def rerun (T : Tools) (d : D) (sp : Id → Spool) (c : Id) : Bool :=
  d.called c && (d.answer c).isNone && !lostNow T d sp c

/-- What an exit does to supervised commands: a hand-off leaves them running,
any other exit kills the running ones (their spools then show neither a live
supervisor nor an exit). -/
def exitSpools (handoff : Bool) (sp : Id → Spool) (c : Id) : Spool :=
  if handoff = false ∧ sp c = .running then .cutOff else sp c

def St.init : St :=
  ⟨[], D.init, Vol.restored false, ⟨fun _ => 0, fun _ => 0, fun _ => 0, fun _ => false, fun _ => .none⟩⟩

/-- The transitions. -/
inductive Step (T : Tools) : St → St → Prop
  /-- Input is accepted at a boundary; the first commit that leaves rest carries
  `TurnStarted` in the same batch (`commit_state`). -/
  | accept (s : St) (ha : s.v.alive = true) (hp : s.d.noPending) :
      Step T s (s.commitT ((if s.d.working then [] else [.fact .turnStarted]) ++ [.user]))
  /-- The provider answered: its items are committed, and the calls it asked
  for are to be run. Call ids are new. -/
  | step (s : St) (cs : List Id) (ha : s.v.alive = true) (hw : s.d.working = true)
      (hp : s.d.noPending) (hm : s.d.mustAnswer = true)
      (hf : ∀ c, c ∈ cs → s.d.called c = false) :
      Step T s { s.commitT [.assistant cs] with v := { s.v with todo := fun c => cs.contains c } }
  /-- `CallsStarted` for a group is committed before any call of it runs
  (`run_calls`). A recovered turn runs its open calls first and in history
  order (`drive_inner`), and `batches` never joins a call that had started
  with one that had not: the started ones are what is left of the one group
  that was in flight, and the call after that group is exclusive or follows an
  exclusive one. So a group is all started calls, or all unstarted ones with
  no started call still waiting (`hmix`; `b` says which). -/
  | startGroup (s : St) (g : List Id) (b : Bool) (ha : s.v.alive = true) (hne : g ≠ [])
      (hg : ∀ c, c ∈ g → s.v.todo c = true) (hf : ∀ c, s.v.flying c = false)
      (hmix : (b = false ∧ ∀ c, c ∈ g → s.d.started c = true) ∨
        (b = true ∧ (∀ c, c ∈ g → s.d.started c = false) ∧
          ∀ x, s.v.todo x = true → s.d.started x = false)) :
      Step T s { s.commitT [.fact (.callsStarted g)] with
        v := { s.v with todo := fun c => s.v.todo c && !g.contains c, flying := fun c => g.contains c, fresh := b } }
  /-- A tool that runs inside bruh, on the controller, is invoked. From here on
  its effect may have happened. A machine tool takes this path only when the
  agent's target is `local`. -/
  | launch (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c ≠ .detached) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1),
                        here := if T.routed c then upd s.w.here c (s.w.here c + 1) else s.w.here } }
  /-- A machine tool is invoked on the connected computer (`remote_bash`,
  `run_on_computer`). It leaves no spool. -/
  | launchRemote (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hr : T.routed c = true) (hat : s.v.att = true)
      (hcn : s.v.conn = true) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1), remote := upd s.w.remote c (s.w.remote c + 1) } }
  /-- A machine tool of an agent whose computer is not connected is refused by
  the router: "this call did not run; no local fallback". Nothing runs. -/
  | refuse (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hr : T.routed c = true) (hat : s.v.att = true)
      (hcn : s.v.conn = false) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, ret := upd s.v.ret c (some .refused) } }
  /-- A supervised command with no spool is started on the controller: bruh
  creates the spool first (`Spool::prepare`), then the supervisor. -/
  | spawn (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c = .detached) (hs : s.w.spool c = .none) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, sup := upd s.v.sup c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1),
                        here := if T.routed c then upd s.w.here c (s.w.here c + 1) else s.w.here,
                        spool := upd s.w.spool c .running } }
  /-- A supervised command whose spool shows a live supervisor or a recorded
  exit is adopted, not started. -/
  | reattach (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c = .detached) (hs : s.w.spool c = .running ∨ s.w.spool c = .exited) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, sup := upd s.v.sup c true } }
  /-- A supervised command whose spool has neither is reported cut off, and is
  not started. -/
  | foundCutOff (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c = .detached) (hs : s.w.spool c = .cutOff) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, ret := upd s.v.ret c (some .cutOff) } }
  /-- A supervised command ends and records its exit (`supervised_script`). It
  needs no executor. -/
  | procExit (s : St) (c : Id) (hs : s.w.spool c = .running) :
      Step T s { s with w := { s.w with spool := upd s.w.spool c .exited } }
  /-- A tool returns; a supervised one only once its exit is recorded. -/
  | ret (s : St) (c : Id) (ha : s.v.alive = true) (hl : s.v.launched c = true)
      (hr : s.v.ret c = none) (hd : s.v.sup c = true → s.w.spool c = .exited) :
      Step T s { s with v := { s.v with ret := upd s.v.ret c (some .real) } }
  /-- Once every call of the group has returned, each result is committed in
  its own batch (`run_calls`). -/
  | commitResult (s : St) (c : Id) (k : Res) (ha : s.v.alive = true)
      (hf : s.v.flying c = true) (hall : ∀ x, s.v.flying x = true → s.v.ret x ≠ none)
      (hr : s.v.ret c = some k) :
      Step T s { s.commitT [.results [c] k] with
        v := { s.v with flying := upd s.v.flying c false, launched := upd s.v.launched c false,
                        sup := upd s.v.sup c false, ret := upd s.v.ret c none } }
  /-- The spool of a call whose result is journaled is removed
  (`spool::collect`). -/
  | collect (s : St) (c : Id) (ha : s.v.alive = true) (hr : s.d.answer c ≠ none) :
      Step T s { s with w := { s.w with spool := upd s.w.spool c .none } }
  /-- The model answered and nothing is queued: the turn ends. -/
  | endTurn (s : St) (ha : s.v.alive = true) (hw : s.d.working = true) (hp : s.d.noPending)
      (hm : s.d.mustAnswer = false) :
      Step T s (s.commitT [.fact (.turnEnded .done)])
  /-- A stop (or a failure): every open call is answered and the turn ends, in
  one batch (`repair_interrupt`). -/
  | stop (s : St) (ids : List Id) (o : Outcome) (ha : s.v.alive = true) (hw : s.d.working = true)
      (hi : ∀ c, c ∈ ids ↔ (s.d.called c = true ∧ s.d.answer c = none)) :
      Step T s { s.commitT [.results ids .interrupted, .fact (.turnEnded o)] with
        v := { s.v with todo := fun _ => false, flying := fun _ => false, launched := fun _ => false,
                        sup := fun _ => false, ret := fun _ => none } }
  /-- The executor exits: crash, kill, quit, upgrade. Memory is gone, the
  attachment with it. A supervised command survives a hand-off
  (`process::suspend_detached`, only the daemon); any other exit kills it
  through the reaper, unless the reaper died too, which `handoff` also covers. -/
  | crash (s : St) (handoff : Bool) (ha : s.v.alive = true) :
      Step T s { s with v := Vol.dead, w := { s.w with spool := exitSpools handoff s.w.spool } }
  /-- Recovery of a journal with no running turn. The attachment the journal
  records is restored, not connected (also on a plain `resume`). -/
  | recoverIdle (s : St) (ha : s.v.alive = false) (hw : s.d.working = false) :
      Step T s { s with v := Vol.restored s.d.computer }
  /-- Recovery gives up: too many resumes without progress. -/
  | recoverFail (s : St) (ids : List Id) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : maxAttempts ≤ s.d.attempts)
      (hi : ∀ c, c ∈ ids ↔ (s.d.called c = true ∧ s.d.answer c = none)) :
      Step T s { s.commit [.results ids .interrupted, .fact (.turnEnded .failed)] with
        v := Vol.restored s.d.computer }
  /-- Recovery finds the model had answered: only the end of the turn was lost. -/
  | recoverEnd (s : St) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : s.d.attempts < maxAttempts) (hp : s.d.noPending) (hm : s.d.mustAnswer = false) :
      Step T s { s.commit [.fact (.turnEnded .done)] with v := Vol.restored s.d.computer }
  /-- Recovery continues the turn (`replay_continuing`): the attachment is
  restored first; then every open call `Recover::of` calls lost is answered so,
  every other open call is to run again, and the attempt is recorded in the
  same batch. -/
  | recoverContinue (s : St) (lost : List Id) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : s.d.attempts < maxAttempts)
      (hc : ¬ (s.d.noPending ∧ s.d.mustAnswer = false))
      (hl : ∀ c, c ∈ lost ↔ (s.d.called c = true ∧ s.d.answer c = none
                              ∧ lostNow T s.d s.w.spool c = true)) :
      Step T s { s.commit [.fact (.resumed (s.d.attempts + 1)), .results lost .lost] with
        v := { Vol.restored s.d.computer with todo := rerun T s.d s.w.spool } }
  /-- A running script attaches a computer (`b = true`; this also reconnects a
  restored attachment) or detaches (`b = false`). It takes effect at once, for
  calls already in flight too. -/
  | attach (s : St) (b : Bool) (x : Id) (ha : s.v.alive = true) (hx : s.v.launched x = true)
      (hax : T.attaches x = true) (hrx : s.v.ret x = none) :
      Step T s { s with
        v := { s.v with att := b, conn := true, own := true },
        w := { s.w with moved := fun c => s.w.moved c || s.v.flying c } }
  /-- The attached computer is lost: revoked, or its connection gone. The agent
  stays attached to it. -/
  | disconnect (s : St) (ha : s.v.alive = true) :
      Step T s { s with v := { s.v with conn := false } }

/-- The states an execution can reach. -/
inductive Reach (T : Tools) : St → Prop
  | init : Reach T St.init
  | step {s s' : St} : Reach T s → Step T s s' → Reach T s'

/-- **The journal is the state.** In every reachable state the durable state
the transitions read is the fold of the journal. -/
theorem Reach.refines {T : Tools} {s : St} (h : Reach T s) :
    s.d = fold s.journal := by
  induction h with
  | init => rfl
  | step _ st ih =>
    cases st <;> simp [St.commit, St.commitT, fold_append, ih]

end Bruh.Durable
