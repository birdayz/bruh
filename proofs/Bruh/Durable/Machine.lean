/-
# Durable execution: the executor state machine

The journal fold of `Bruh.Durable.Fold`, driven by an executor that may exit at
any point. This is the Lean port of the parts of
`docs/rfcs/0035-durable-execution/DurableExecution.tla` that concern calls and
turns, with the transitions the code takes.

Where an agent's calls run is journaled (`Fact::Attached`), every replay
restores it, and a rerun's `CallsStarted` is not progress.

Code modelled:

* `crates/core/src/agent.rs:3461-3588` `Agent::commit_state` (commit, then install), with
  `crates/core/src/agent.rs:3520-3545`, the `Attached` fact when the routed tools
  report another target than the journal
* `crates/core/src/agent.rs:3019-3199` `Agent::accept_inbox`
* `crates/core/src/agent.rs:2284-2462` `Agent::run_calls`, `commit_result`
* `crates/core/src/agent.rs:1572-1574` `Agent::interrupt`, `crates/core/src/agent.rs:1620-1644`
  `repair_interrupt`, `crates/core/src/agent.rs:3450-3458` the end of a turn
* `crates/core/src/agent.rs:772-826` `Agent::recover`
* `crates/core/src/agent.rs:1203-1245` `Agent::replay_ending`
* `crates/core/src/agent.rs:1251-1315` `Agent::replay_continuing`
* `crates/core/src/agent.rs:878-893` `Agent::restore_attachment`, called by every replay
* `crates/core/src/agent.rs:1008-1023` `Agent::suspend` (a graceful hand-off writes `Suspended`)
* `crates/core/src/durable.rs:274-281` `Recover::of(started, effect, spooled)`
* `crates/computers/src/lib.rs:1371-1428` `Routed::target`, `crates/computers/src/lib.rs:1490-1503`
  `Routed::{effect, attached_computer, restore_attachment}`,
  `crates/computers/src/lib.rs:701-732` `Attachment::restore`
* `crates/core/src/tools/bash.rs:471-526` a supervised command and its spool;
  `spawn` models only the spooled path, not calls whose output is withheld
* `crates/core/src/spool.rs:266-277` `spool::found`
-/
import Bruh.Durable.Fold

namespace Bruh.Durable

/-- Models `tool::Effect` (`crates/core/src/tool.rs:1111-1126`). -/
inductive Effect where
  | readOnly | idempotent | effectful | detached
  deriving DecidableEq, Repr

/-- What a supervised command's spool says (`spool::Found`,
`crates/core/src/spool.rs:149-158`): no spool, a live supervisor, a recorded
exit, or neither (cut off). A call has one spool here; in the code it is the
call's own directory or its task's (`spool::task_spools`,
`crates/core/src/spool.rs:143`). -/
inductive Spool where
  | none | running | exited | cutOff
  deriving DecidableEq, Repr

/-- What is fixed about each call's tool.

* `routed`: it is a machine tool that runs on the agent's computer (`bash`,
  `read`, `write`, `edit`: `Routed::target`, `crates/computers/src/lib.rs:1371-1428`).
  `Routed` also wraps tools that run only on `local` and refuses them while a
  computer is attached, connected or not. They count as routed here, and the
  model hides that refusal: on a connected computer it has a start there in
  its place, which the code never makes.
* `loc`: the tool's own effect class, the one it has on the controller
  (`Tool::effect` of the local tool).
* `attaches`: the call can change the agent's attachment (`compute.attach` and
  `compute.detach` run inside `script`). -/
structure Tools where
  routed : Id → Bool
  loc : Id → Effect
  attaches : Id → Bool

/-- Proof-side. A call that can attach is a script: effectful, and not a machine tool. -/
def Tools.WF (T : Tools) : Prop :=
  ∀ c, T.attaches c = true → T.loc c = .effectful ∧ T.routed c = false

/-- The effect class the catalog reports for a call when the agent's target is
`remote` (`Routed::effect`, `crates/computers/src/lib.rs:1490-1495`): a machine
tool on a computer is effectful, connected or not; anything else has its own
class. -/
def effOf (T : Tools) (remote : Bool) (c : Id) : Effect :=
  if T.routed c = true ∧ remote = true then .effectful else T.loc c

/-- What an executor holds in memory and loses when it exits.

* `att`: the target the agent's routed tools report is a computer, not `local`.
* `conn`: that computer is connected. A restored attachment is not
  (`Tool::restore_attachment`, `crates/core/src/tool.rs:1957`;
  `Attachment::restore`, `crates/computers/src/lib.rs:701-732`).
* `own`: this executor's attachment was set by the agent itself, by attaching
  or detaching since the journal was opened (a ghost).
* `fresh`: the group last started here consists of calls that had not started
  before. `Step.attachBg` reads it: it is true once this executor has started
  such a group, which is when a background script of this executor can exist.
* `todo`: calls this executor still has to start: the calls a model step
  returned, or the calls recovery decided to run again (`Agent::recovering`).
* `flying`: the group being run: its `CallsStarted` is committed, its results
  are not.
* `launched`: the tool of this call was invoked by this executor; `sup`: as a
  supervised local command.
* `ret`: the result the tool returned, in memory until it is committed, which
  is at once: a group's results are committed in the order its calls return. -/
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

/-- Proof-side. No executor. -/
def Vol.dead : Vol :=
  ⟨false, false, false, false, false, fun _ => false, fun _ => false, fun _ => false,
    fun _ => false, fun _ => none⟩

/-- An executor that has just opened a journal recording `remote` as the
agent's target: attached there if so, never connected, and on `local` if not
(a journal that records no target leaves a live agent where it is unless a turn
is continued; an executor that starts is on `local` either way)
(`Agent::restore_attachment`, `crates/core/src/agent.rs:878-893`, called at
`agent.rs:852`, `agent.rs:1155` and `agent.rs:1275`). An agent spawned pinned to
a computer is outside this: it starts attached and connected with no script,
which the model has as an attach (`Step.attachBg`) at most. -/
def Vol.restored (remote : Bool) : Vol :=
  ⟨true, remote, false, false, false, fun _ => false, fun _ => false, fun _ => false,
    fun _ => false, fun _ => none⟩

/-- The world outside the journal: how often each call's effect was started
(`runs`), how many of those starts were on the attached computer (`remote`) and
how many were starts of a machine tool on the controller (`here`), whether the
agent's target changed while the call was in flight (`moved`, a ghost), and the
spools of supervised commands (`<journal>.calls/<call id>/`,
`crates/core/src/spool.rs:87`). -/
structure World where
  runs : Id → Nat
  remote : Id → Nat
  here : Id → Nat
  moved : Id → Bool
  spool : Id → Spool

/-- The whole state. `d` is the fold of `journal` (theorem `Reach.refines`):
every guard below that reads `d` reads the journal (`crates/core/src/agent.rs:3461-3588`). -/
structure St where
  journal : List Rec
  d : D
  v : Vol
  w : World

/-- Commit one atomic batch (`SessionWriter::append_records`; atomic by
`Journal.replay_whole_batches`), and with it the state it folds to. This is
`commit_replayed`, what recovery uses (`crates/core/src/agent.rs:1313`). -/
def St.commit (s : St) (b : List Rec) : St :=
  { s with journal := s.journal ++ b, d := s.d.run b }

/-- The fact `commit_state` adds to a batch when the agent's routed tools
report another target than the journal last recorded
(`crates/core/src/agent.rs:3520-3545`). -/
def targetFact (s : St) : List Rec :=
  if s.v.att = s.d.computer then [] else [.fact (.attached s.v.att)]

/-- Commit a batch through `Agent::commit_state` (`crates/core/src/agent.rs:3461-3588`):
the batch, and after it the `Attached` fact when the target changed
(`crates/core/src/agent.rs:3535-3540`: last, so a turn's input stays right after
`TurnStarted`). The state it folds to is written as the fold of the batch from
the new target; `commitT_fold` shows that this is the fold of what the journal
holds. -/
def St.commitT (s : St) (b : List Rec) : St :=
  { s with journal := s.journal ++ b ++ targetFact s,
           d := ({ s.d with computer := s.v.att } : D).run b }

theorem St.commitT_d (s : St) (b : List Rec) :
    (s.commitT b).d = ({ s.d with computer := s.v.att } : D).run b := rfl

/-- The state `commitT` installs is the fold of the journal it leaves, for a
batch that holds no `Attached` fact of its own. -/
theorem commitT_fold (s : St) (b : List Rec) (hb : b.all Rec.plain = true)
    (ih : s.d = fold s.journal) :
    ({ s.d with computer := s.v.att } : D).run b = fold (s.journal ++ b ++ targetFact s) := by
  rw [fold_append, fold_append, ← ih]
  unfold targetFact
  by_cases h : s.v.att = s.d.computer
  · simp only [h, ↓reduceIte] <;> rfl
  · simp only [h, ↓reduceIte]
    rw [D.run_computer _ _ _ hb]
    rfl

@[simp] theorem St.commitT_v (s : St) (b : List Rec) : (s.commitT b).v = s.v := rfl

@[simp] theorem St.commitT_w (s : St) (b : List Rec) : (s.commitT b).w = s.w := rfl

/-- No call is unanswered: history is complete (`State::is_well_formed`,
`crates/core/src/state.rs:480-482`). -/
def D.noPending (d : D) : Prop := ∀ c, d.called c = true → d.answer c ≠ none

/-- Models `Recover::of(started, effect, spooled) == Lost` for an open call
(`crates/core/src/durable.rs:274-281`), with the effect class the catalog
reports on the restored target: a started effectful call, or a started
supervised command whose spool is not there (`crates/core/src/agent.rs:1285-1289`,
`spool::ran_here`, `crates/core/src/spool.rs:124-129`). -/
def lostNow (T : Tools) (d : D) (sp : Id → Spool) (c : Id) : Bool :=
  d.started c && (decide (effOf T d.computer c = .effectful)
    || (decide (effOf T d.computer c = .detached) && decide (sp c = .none)))

/-- The open calls recovery runs again: every one `Recover::of` does not answer
as lost (`crates/core/src/agent.rs:1293-1294`). -/
def rerun (T : Tools) (d : D) (sp : Id → Spool) (c : Id) : Bool :=
  d.called c && (d.answer c).isNone && !lostNow T d sp c

/-- What an exit does to supervised commands: a hand-off leaves them running,
any other exit kills the running ones (their spools then show neither a live
supervisor nor an exit). (`crates/core/src/process.rs:200-207`). -/
def exitSpools (handoff : Bool) (sp : Id → Spool) (c : Id) : Spool :=
  if handoff = false ∧ sp c = .running then .cutOff else sp c

/-- Proof-side. The state before anything happened: an empty journal, a live
executor on `local`. -/
def St.init : St :=
  ⟨[], D.init, Vol.restored false, ⟨fun _ => 0, fun _ => 0, fun _ => 0, fun _ => false, fun _ => .none⟩⟩

/-- The transitions (`crates/core/src/agent.rs:2284-2462` for a group of calls,
`agent.rs:1251-1315` for a recovery that continues). -/
inductive Step (T : Tools) : St → St → Prop
  /-- Input is accepted at a boundary; the first commit that leaves rest carries
  `TurnStarted` in the same batch (`commit_state`,
  `crates/core/src/agent.rs:3492-3544`). -/
  | accept (s : St) (ha : s.v.alive = true) (hp : s.d.noPending) :
      Step T s (s.commitT ((if s.d.working then [] else [.fact .turnStarted]) ++ [.user]))
  /-- The provider answered: its items are committed, and the calls it asked
  for are to be run (`crates/core/src/agent.rs:2218-2236`, `agent.rs:2271`).
  Call ids are new. -/
  | step (s : St) (cs : List Id) (ha : s.v.alive = true) (hw : s.d.working = true)
      (hp : s.d.noPending) (hm : s.d.mustAnswer = true)
      (hf : ∀ c, c ∈ cs → s.d.called c = false) :
      Step T s { s.commitT [.assistant cs] with v := { s.v with todo := fun c => cs.contains c } }
  /-- `CallsStarted` for a group is committed before any call of it runs
  (`run_calls`, `crates/core/src/agent.rs:2295-2301`). A recovered turn runs its
  open calls first and in history order (`drive_inner`, `agent.rs:1890-1895`),
  and `batches` (`agent.rs:4249-4268`) never joins a call that had started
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
  /-- A tool that runs inside bruh, on the controller, is invoked
  (`crates/core/src/agent.rs:2322-2347`). From here on
  its effect may have happened. A machine tool takes this path only when the
  agent's target is `local`. -/
  | launch (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c ≠ .detached) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1),
                        here := if T.routed c then upd s.w.here c (s.w.here c + 1) else s.w.here } }
  /-- A machine tool is invoked on the connected computer (`Routed::run`,
  `crates/computers/src/lib.rs:1560-1571`: `remote_bash`, `lib.rs:1665-1768`, or
  the tool's `run_on_computer`). It leaves no spool. -/
  | launchRemote (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hr : T.routed c = true) (hat : s.v.att = true)
      (hcn : s.v.conn = true) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1), remote := upd s.w.remote c (s.w.remote c + 1) } }
  /-- A machine tool of an agent whose computer is not connected is refused by
  the router (`Routed::target`, `crates/computers/src/lib.rs:1371-1428`): "this
  call did not run; no local fallback". Nothing runs. -/
  | refuse (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hr : T.routed c = true) (hat : s.v.att = true)
      (hcn : s.v.conn = false) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, ret := upd s.v.ret c (some .refused) } }
  /-- A supervised command with no spool is started on the controller: bruh
  creates the spool first (`Spool::prepare`, `crates/core/src/tools/bash.rs:495-498`),
  then the supervisor. -/
  | spawn (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c = .detached) (hs : s.w.spool c = .none) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, sup := upd s.v.sup c true },
        w := { s.w with runs := upd s.w.runs c (s.w.runs c + 1),
                        here := if T.routed c then upd s.w.here c (s.w.here c + 1) else s.w.here,
                        spool := upd s.w.spool c .running } }
  /-- A supervised command whose spool shows a live supervisor or a recorded
  exit is adopted, not started (`crates/core/src/tools/bash.rs:532-567`). -/
  | reattach (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c = .detached) (hs : s.w.spool c = .running ∨ s.w.spool c = .exited) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, sup := upd s.v.sup c true } }
  /-- A supervised command whose spool has neither is reported cut off, and is
  not started (`crates/core/src/tools/bash.rs:518-519`, `bash.rs:1038-1046`). -/
  | foundCutOff (s : St) (c : Id) (ha : s.v.alive = true) (hf : s.v.flying c = true)
      (hl : s.v.launched c = false) (hloc : ¬ (T.routed c = true ∧ s.v.att = true))
      (he : T.loc c = .detached) (hs : s.w.spool c = .cutOff) :
      Step T s { s with
        v := { s.v with launched := upd s.v.launched c true, ret := upd s.v.ret c (some .cutOff) } }
  /-- A supervised command ends and records its exit (`supervised_script`,
  `crates/core/src/tools/bash.rs:993-1000`). It needs no executor. -/
  | procExit (s : St) (c : Id) (hs : s.w.spool c = .running) :
      Step T s { s with w := { s.w with spool := upd s.w.spool c .exited } }
  /-- A tool returns; a supervised one only once its exit is recorded
  (`crates/core/src/agent.rs:2322-2351`). -/
  | ret (s : St) (c : Id) (ha : s.v.alive = true) (hl : s.v.launched c = true)
      (hr : s.v.ret c = none) (hd : s.v.sup c = true → s.w.spool c = .exited) :
      Step T s { s with v := { s.v with ret := upd s.v.ret c (some .real) } }
  /-- A result is committed in its own batch the moment its call returns,
  while the other calls of its group still run (`run_calls`,
  `crates/core/src/agent.rs:2349-2351`; `commit_result`,
  `agent.rs:2358-2462`). -/
  | commitResult (s : St) (c : Id) (k : Res) (ha : s.v.alive = true)
      (hf : s.v.flying c = true) (hr : s.v.ret c = some k) :
      Step T s { s.commitT [.results [c] k] with
        v := { s.v with flying := upd s.v.flying c false, launched := upd s.v.launched c false,
                        sup := upd s.v.sup c false, ret := upd s.v.ret c none } }
  /-- The spool of a call whose result is journaled is removed
  (`spool::collect`, `crates/core/src/agent.rs:2451-2459`). -/
  | collect (s : St) (c : Id) (ha : s.v.alive = true) (hr : s.d.answer c ≠ none) :
      Step T s { s with w := { s.w with spool := upd s.w.spool c .none } }
  /-- The model answered and nothing is queued: the turn ends
  (`crates/core/src/agent.rs:1928-1942`, `agent.rs:3450-3458`). -/
  | endTurn (s : St) (ha : s.v.alive = true) (hw : s.d.working = true) (hp : s.d.noPending)
      (hm : s.d.mustAnswer = false) :
      Step T s (s.commitT [.fact (.turnEnded .done)])
  /-- A stop (or a failure): every open call is answered and the turn ends, in
  one batch (`repair_interrupt`, `crates/core/src/agent.rs:1620-1644`). -/
  | stop (s : St) (ids : List Id) (o : Outcome) (ha : s.v.alive = true) (hw : s.d.working = true)
      (hi : ∀ c, c ∈ ids ↔ (s.d.called c = true ∧ s.d.answer c = none)) :
      Step T s { s.commitT [.results ids .interrupted, .fact (.turnEnded o)] with
        v := { s.v with todo := fun _ => false, flying := fun _ => false, launched := fun _ => false,
                        sup := fun _ => false, ret := fun _ => none } }
  /-- The executor exits: crash, kill, quit, upgrade. Memory is gone, the
  attachment with it. A supervised command survives a hand-off
  (`process::suspend_detached`, `crates/core/src/process.rs:200-207`, only the
  daemon); any other exit kills it
  through the reaper, unless the reaper died too, which `handoff` also covers. -/
  | crash (s : St) (handoff : Bool) (ha : s.v.alive = true) :
      Step T s { s with v := Vol.dead, w := { s.w with spool := exitSpools handoff s.w.spool } }
  /-- A graceful shutdown hands the running turn over (`Agent::suspend`,
  `crates/core/src/agent.rs:1008-1023`): one record, `Suspended`, committed outside
  `commit_state`, and the executor is gone. With no turn running it writes
  nothing and is the exit above. -/
  | suspend (s : St) (handoff : Bool) (ha : s.v.alive = true) (hw : s.d.working = true) :
      Step T s { s.commit [.fact .suspended] with
        v := Vol.dead, w := { s.w with spool := exitSpools handoff s.w.spool } }
  /-- Recovery of a journal with no running turn. The attachment the journal
  records is restored, not connected (also on a plain `resume`;
  `crates/core/src/agent.rs:775-782`, `agent.rs:846-867`). -/
  | recoverIdle (s : St) (ha : s.v.alive = false) (hw : s.d.working = false) :
      Step T s { s with v := Vol.restored s.d.computer }
  /-- Recovery gives up: too many resumes without progress
  (`crates/core/src/agent.rs:783-806`). -/
  | recoverFail (s : St) (ids : List Id) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : maxAttempts ≤ s.d.attempts)
      (hi : ∀ c, c ∈ ids ↔ (s.d.called c = true ∧ s.d.answer c = none)) :
      Step T s { s.commit [.results ids .interrupted, .fact (.turnEnded .failed)] with
        v := Vol.restored s.d.computer }
  /-- Recovery finds the model had answered: only the end of the turn was lost
  (`crates/core/src/agent.rs:1304-1309`). -/
  | recoverEnd (s : St) (ha : s.v.alive = false) (hw : s.d.working = true)
      (hn : s.d.attempts < maxAttempts) (hp : s.d.noPending) (hm : s.d.mustAnswer = false) :
      Step T s { s.commit [.fact (.turnEnded .done)] with v := Vol.restored s.d.computer }
  /-- Recovery continues the turn (`replay_continuing`,
  `crates/core/src/agent.rs:1251-1315`): the attachment is restored first; then
  every open call `Recover::of` (`crates/core/src/durable.rs:274-281`) calls
  lost is answered so,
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
  restored attachment) or detaches (`b = false`): `attach`,
  `crates/computers/src/lib.rs:976-1060`, and `detach`, `lib.rs:1063-1068`. It
  takes effect at once, for calls already in flight too. This is the in-flight
  case of `attachBg` below (a launched call that can attach was started in a
  fresh group, `Inv.g2`), kept apart to name that path of the code. -/
  | attach (s : St) (b : Bool) (x : Id) (ha : s.v.alive = true) (hx : s.v.launched x = true)
      (hax : T.attaches x = true) (hrx : s.v.ret x = none) :
      Step T s { s with
        v := { s.v with att := b, conn := true, own := true },
        w := { s.w with moved := fun c => s.w.moved c || s.v.flying c } }
  /-- A script that is no longer in flight attaches or detaches (`attach`,
  `crates/computers/src/lib.rs:976-1060`; `detach`, `lib.rs:1063-1068`): one
  sent to the background (`background: true`, or after its foreground wait:
  `Tasks::promote`, `crates/core/src/task.rs:1690-1742`,
  `crates/core/src/scheduling.rs:113-124`) has returned a receipt and keeps
  running. This executor started it: a script is effectful (the default,
  `crates/core/src/tool.rs:1922-1924`), so recovery never runs one again, and a
  task that only lived in the process is reported lost by the next one, not
  taken back (`Agent::reattach_tasks`, `crates/core/src/agent.rs:901-979`). It
  started it in a group of calls that had not started before (`Inv.g2`); and
  once such a group has run here, no call that had started before is left to
  run (`Inv.ft`), so `fresh` stays true while this executor lives
  (`fresh_stays`, in `Target`). That is the guard `hfr`. -/
  | attachBg (s : St) (b : Bool) (ha : s.v.alive = true) (hfr : s.v.fresh = true) :
      Step T s { s with
        v := { s.v with att := b, conn := true, own := true },
        w := { s.w with moved := fun c => s.w.moved c || s.v.flying c } }
  /-- The attached computer is lost: revoked, or its connection gone. The agent
  stays attached to it (a link with no computer, as `Routed::target` finds it,
  `crates/computers/src/lib.rs:1371-1428`). -/
  | disconnect (s : St) (ha : s.v.alive = true) :
      Step T s { s with v := { s.v with conn := false } }

/-- Proof-side. The states an execution can reach. -/
inductive Reach (T : Tools) : St → Prop
  | init : Reach T St.init
  | step {s s' : St} : Reach T s → Step T s s' → Reach T s'

/-- **The journal is the state.** In every reachable state the durable state
the transitions read is the fold of the journal. -/
theorem Reach.refines {T : Tools} {s : St} (h : Reach T s) :
    s.d = fold s.journal := by
  induction h with
  | init => rfl
  | @step s s' _ st ih =>
    cases st <;>
      first
        | exact commitT_fold s _ (by first | rfl | (split <;> rfl)) ih
        | simp [St.commit, fold_append, ih]

end Bruh.Durable
